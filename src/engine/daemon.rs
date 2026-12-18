//! Daemon lifecycle, renderer supervision, playback policy reconciliation, and
//! live settings sync.

use std::collections::{HashMap, HashSet};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::doctor::strip_colours;
use super::ipc::{
    ENGINE, SILENT, ask, bin, call, fetch_outputs, output, outputs, patience, properties, properties_of,
    put_down, query_renderer_features, running, runtime_dir, socket,
};
use super::stills::{announce, before_file, project, restore_images};
use super::sys::{
    GONE, GONE_STATUS, O_CLOEXEC, O_NONBLOCK, SIGINT, SIGTERM, STOP, STOP_WAKE_FD, daemon_program, die_with,
    kill, lock_file, lock_holder, on_stop, outdated, pipe2, signal, take,
};
use super::watch::{RESTACK, WAKE, Wake, watch_compositor, watch_files, watch_stop};
use crate::compositor::{self, Need, Over};
use crate::desktop::{self, Desktop, Settings};
use crate::log;
use crate::stage::{Busy, Seen};

/// What the original's "Воспроизведение" asks of a wallpaper, weakest first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Playback {
    Run,
    Mute,
    Pause,
    PauseAll,
    Stop,
}

impl Playback {
    fn from_name(name: &str) -> Self {
        match name {
            "mute" => Playback::Mute,
            "pause" => Playback::Pause,
            "pauseall" => Playback::PauseAll,
            "stop" => Playback::Stop,
            _ => Playback::Run,
        }
    }
}

/// What a monitor's wallpaper is to do with this over it, and while another
/// application plays sound (`sound`): the strongest of what applies.
fn under(settings: &Settings, over: Over, sound: bool) -> Playback {
    let mut wanted = Playback::Run;
    let mut take = |applies: bool, choice: &str| {
        if applies {
            wanted = wanted.max(Playback::from_name(choice));
        }
    };
    take(over.covered == 2, &settings.playback_fullscreen);
    take(over.covered == 1, &settings.playback_maximized);
    take(over.focused && over.covered == 0, &settings.playback_focus);
    take(over.asleep, &settings.playback_sleep);
    take(sound, &settings.playback_audio);
    wanted
}

/// Whether an application other than the renderer (`renderer`, its pid)
/// plays sound now: a stream of the sound server that is not paused.
fn others_play_sound(renderer: i32) -> bool {
    let Some(text) = output("pactl", &["list", "sink-inputs"]) else {
        return false;
    };
    text.split("Sink Input #").skip(1).any(|stream| {
        let playing = stream.lines().any(|l| l.trim() == "Corked: no");
        let pid = stream
            .lines()
            .find_map(|l| l.trim().strip_prefix("application.process.id = "))
            .map(|v| v.trim_matches('"').to_owned());
        let ours = pid.is_some_and(|p| p == renderer.to_string())
            || stream.contains("application.process.binary = \"wepaper\"");
        playing && !ours
    })
}

/// A wallpaper as the log names it: its title and its folder.
fn describe(wallpaper: &Path) -> String {
    match project(wallpaper)["title"].as_str().filter(|t| !t.is_empty()) {
        Some(title) => format!("\"{title}\" ({})", wallpaper.display()),
        None => wallpaper.display().to_string(),
    }
}

/// What the desktop asks for, as the log says it.
fn describe_desktop(desktop: &Desktop) -> String {
    let mut parts = vec![match &desktop.wallpaper {
        Some(wallpaper) => format!("{} on every monitor", describe(wallpaper)),
        None if desktop.outputs.is_empty() => "nothing".to_owned(),
        None => "nothing on every monitor".to_owned(),
    }];
    let mut own: Vec<_> = desktop.outputs.iter().collect();
    own.sort();
    parts.extend(own.into_iter().map(|(output, wallpaper)| format!("{output}: {}", describe(wallpaper))));
    if !desktop.apart.is_empty() {
        parts.push(format!("not cloned on {}", desktop.apart.join(", ")));
    }
    parts.join("; ")
}

/// Where the daemon says what it waits on the renderer for, while it waits:
/// the renderer answers nothing while it loads, so the window learns it here.
fn busy_file() -> PathBuf {
    runtime_dir().join("busy.json")
}

fn set_busy(busy: Option<&Busy>) {
    let value = match busy {
        None => {
            let _ = std::fs::remove_file(busy_file());
            return;
        }
        Some(Busy::Starting) => json!({ "doing": "start" }),
        Some(Busy::Showing { output, wallpaper }) => {
            json!({ "doing": "show", "output": output, "wallpaper": wallpaper })
        }
    };
    // Whole or not at all: a reader never sees half of it.
    let part = runtime_dir().join("busy.json.part");
    if std::fs::write(&part, value.to_string()).is_ok() {
        let _ = std::fs::rename(&part, busy_file());
    }
}

/// What the daemon waits on the renderer for, and since how long.
fn busy() -> Option<(Busy, Duration)> {
    let text = std::fs::read_to_string(busy_file()).ok()?;
    let since = std::fs::metadata(busy_file()).and_then(|m| m.modified()).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let busy = match value["doing"].as_str()? {
        "start" => Busy::Starting,
        "show" => Busy::Showing {
            output: value["output"].as_str()?.to_owned(),
            wallpaper: PathBuf::from(value["wallpaper"].as_str()?),
        },
        _ => return None,
    };
    Some((busy, since.elapsed().unwrap_or_default()))
}

/// Whether a daemon runs: it holds its lock.
pub fn daemon_running() -> bool {
    lock_file().is_some_and(|lock| take(&lock) == Ok(false))
}

/// What the daemon and the renderer say now, for the window and `we-linux
/// status`. Quick: the renderer is asked only when the daemon is not waiting
/// on it (it answers nothing while it loads), and not for long.
pub fn seen() -> Seen {
    let daemon = daemon_running();
    let busy = if daemon { busy() } else { None };
    let quick = Duration::from_millis(800);
    let (shown, optimising) = if busy.is_none() {
        let outputs = ask(&socket(), &json!({ "cmd": "get", "path": "outputs" }), quick).ok();
        let shown = outputs.map(|outputs| {
            outputs
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(name, output)| {
                    Some((name.clone(), PathBuf::from(output["wallpaper"]["path"].as_str()?)))
                })
                .collect()
        });
        let optimising = ask(&socket(), &json!({ "cmd": "get", "path": "memory/optimising" }), quick)
            .ok()
            .and_then(|n| n.as_u64())
            .unwrap_or(0) as usize;
        (shown, optimising)
    } else {
        (None, 0)
    };
    // Who does not take the wallpaper of every monitor: it is shown when the
    // rest show it.
    let desktop = Desktop::load();
    let mut apart = desktop.apart;
    apart.extend(desktop.outputs.into_keys());
    Seen { daemon, busy, shown, errors: fresh_errors(), optimising, apart }
}

/// The daemon's errors, unless they are older than desktop.json: then they
/// are of what was set before, and the daemon has not looked at the new one yet.
fn fresh_errors() -> Vec<(PathBuf, String)> {
    let modified = |path: PathBuf| std::fs::metadata(path).and_then(|m| m.modified()).ok();
    if modified(errors_file()) >= modified(desktop::desktop_file()) { errors() } else { Vec::new() }
}

/// Start `we-linux daemon` on its own unless one of this program runs already:
/// one of another program is asked to make way first.
pub fn ensure_daemon() -> Result<(), String> {
    let Some(lock) = lock_file() else {
        return Err("no runtime directory".into());
    };
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let own = std::process::id() as i32;
    let since = Instant::now();
    // The daemon asked to make way, and when.
    let mut asked: Option<(i32, Instant)> = None;
    while !take(&lock)? {
        match lock_holder().map(|holder| (holder, daemon_program(holder))) {
            // This process is the daemon: its playlist sets the next wallpaper.
            Some((holder, Some(_))) if holder == own => return Ok(()),
            Some((_, Some(running))) if !outdated(&running, &exe) => return Ok(()),
            Some((holder, Some(running))) if asked.is_none_or(|(pid, _)| pid != holder) => {
                log::info(format!(
                    "the daemon that runs is another program ({}): it makes way for {}",
                    running.display(),
                    exe.display()
                ));
                // It stops its renderer and leaves on SIGTERM; the lock is free when it has.
                unsafe { kill(holder, SIGTERM) };
                asked = Some((holder, Instant::now()));
            }
            // Asked already; or no daemon holds it, but a window or the command
            // line (this process too) looking whether one runs, for a moment; or
            // it went between the two looks.
            _ => {}
        }
        match asked {
            Some((_, when)) if when.elapsed() > Duration::from_secs(8) => {
                return Err("the old daemon does not stop".into());
            }
            // Held, and not by a daemon to replace: one runs (as far as can be told).
            None if since.elapsed() > Duration::from_secs(1) => return Ok(()),
            _ => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    drop(lock);
    Command::new(exe)
        .arg("daemon")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// What a monitor is to show: the wallpaper of its own, else the wallpaper of
/// all, unless the monitor is kept apart from that one.
pub(super) fn wanted(desktop: &Desktop, monitor: &str) -> Option<PathBuf> {
    let cloned = !desktop.apart.iter().any(|name| name == monitor);
    desktop
        .outputs
        .get(monitor)
        .filter(|p| p.is_dir())
        .or(desktop.wallpaper.as_ref().filter(|p| cloned && p.is_dir()))
        .cloned()
}

/// Build the IPC request to show `wallpaper`. Omitting `"output"` targets every
/// output in one command so the renderer can release the previous shared scene
/// across all outputs before loading the replacement.
fn show_request(wallpaper: &Path, output: Option<&str>, props: Value) -> Value {
    match output {
        Some(monitor) => {
            json!({ "cmd": "show", "wallpaper": wallpaper, "output": monitor, "properties": props })
        }
        None => json!({ "cmd": "show", "wallpaper": wallpaper, "properties": props }),
    }
}

/// Returns the shared target wallpaper when every live output (monitors and
/// active devices) is switching to the exact same wallpaper and none already
/// shows it or is marked broken.
fn batch_show_wallpaper(
    current_outputs: &[(String, Option<PathBuf>)],
    desktop: &Desktop,
    broken: &HashMap<(String, PathBuf), String>,
) -> Option<PathBuf> {
    if current_outputs.len() < 2 {
        return None;
    }
    let mut target: Option<PathBuf> = None;
    for (monitor, current) in current_outputs {
        let want = wanted(desktop, monitor)?;
        if current.as_ref() == Some(&want) {
            return None;
        }
        if broken.contains_key(&(monitor.clone(), want.clone())) {
            return None;
        }
        match &target {
            None => target = Some(want),
            Some(first) if first == &want => {}
            Some(_) => return None,
        }
    }
    target
}

/// Whether the renderer's live value for a look `key` already matches what
/// `desired` would set (`Value::Null` resets to the renderer's plain default,
/// and numeric values are clamped to the renderer's accepted ranges).
fn look_value_matches(current: Option<&Value>, desired: &Value, key: &str) -> bool {
    let Some(current) = current else {
        return false;
    };
    if key == "flip" {
        let want = match desired {
            Value::Null => false,
            other => match other.as_bool() {
                Some(flag) => flag,
                None => return false,
            },
        };
        return current.as_bool() == Some(want);
    }
    let (plain, min, max) = match key {
        "rate" => (1.0f64, 0.0, 8.0),
        "volume" => (1.0, 0.0, 1.0),
        "brightness" | "contrast" | "saturation" => (1.0, 0.0, 4.0),
        "hue" => (0.0, -360.0, 360.0),
        _ => return false,
    };
    let want = match desired {
        Value::Null => plain,
        other => match other.as_f64().filter(|n| n.is_finite()) {
            Some(number) => number.clamp(min, max),
            None => return false,
        },
    };
    current.as_f64().is_some_and(|have| (have - want).abs() <= 1e-4)
}

/// Filter `desired` look entries down to the keys that actually differ from
/// `current_look` (`outputs/<monitor>/look`). When `current_look` is
/// unavailable, every entry is kept so older renderers still receive resets.
fn changed_look_entries(
    desired: &[(&'static str, Value)],
    current_look: Option<&Value>,
) -> Vec<(&'static str, Value)> {
    desired
        .iter()
        .filter(|(key, value)| !look_value_matches(current_look.and_then(|look| look.get(*key)), value, key))
        .cloned()
        .collect()
}

/// Filter `desired` look entries for a batched all-outputs switch: keep any key
/// whose live value differs on at least one output in `monitors` (or whose live
/// look could not be read).
fn changed_batch_look_entries(
    desired: &[(&'static str, Value)],
    monitors: &[String],
    outputs_state: Option<&Value>,
) -> Vec<(&'static str, Value)> {
    desired
        .iter()
        .filter(|(key, value)| {
            monitors.iter().any(|monitor| {
                let current = outputs_state
                    .and_then(|outputs| outputs.get(monitor))
                    .and_then(|output| output.get("look"))
                    .and_then(|look| look.get(*key));
                !look_value_matches(current, value, key)
            })
        })
        .cloned()
        .collect()
}

/// Look entries asked for by `wallpaper`'s saved built-in properties.
fn desired_look(wallpaper: &Path) -> Vec<(&'static str, Value)> {
    let own = crate::props::own_names(wallpaper);
    let mut values = properties_of(wallpaper);
    values.retain(|name, _| !own.contains(name));
    crate::props::look(&values)
}

/// Whether `outputs/<monitor>/fill` needs to be updated after `show` to match
/// `desired_fill`. Returns `true` when live state is unavailable or differs.
fn fill_differs(outputs_state: Option<&Value>, monitor: &str, desired_fill: &Value) -> bool {
    outputs_state.and_then(|outputs| outputs.get(monitor)).and_then(|output| output.get("fill"))
        != Some(desired_fill)
}

/// Fetch the full `outputs` tree at most once per reconcile round (only when
/// at least one wallpaper switch is actually taking place).
fn outputs_state_once(cache: &mut Option<Option<Value>>) -> Option<&Value> {
    cache.get_or_insert_with(|| call(json!({ "cmd": "get", "path": "outputs" })).ok()).as_ref()
}

/// Core settings passed at spawn and always supported by the renderer.
fn core_told(settings: &Settings, muted: bool) -> [(&'static str, Value); 5] {
    let cpu = settings.renderer_mode() == "cpu";
    [
        ("fps", json!(settings.fps.clamp(10, 240))),
        ("mute", json!(!settings.audio || muted)),
        ("volume", json!(settings.volume.clamp(0, 100))),
        ("video_hardware", json!(!cpu && settings.video_gpu)),
        ("texture_max_side", json!(if settings.texture_half { 2048 } else { 0 })),
    ]
}

/// Live settings the renderer is told over IPC, gated by its advertised `features`.
fn told(settings: &Settings, muted: bool, features: &HashSet<String>) -> Vec<(&'static str, Value)> {
    let mut out: Vec<(&'static str, Value)> = core_told(settings, muted).into_iter().collect();
    if features.contains("render-scale") {
        out.push(("render_scale", json!(settings.effective_render_scale())));
    }
    if features.contains("pause-vram") {
        out.push(("pause_vram", json!(settings.pause_vram)));
    }
    if features.contains("cpu-renderer") {
        out.push(("cpu_threads", json!(settings.cpu_threads.min(16))));
    }
    out
}

/// Send only settings whose value differs from `sent` and that are not marked
/// `unsupported`. Unknown keys ("there is no setting") are remembered once so
/// an older renderer never triggers repeated retries.
fn send_changed_settings<F>(
    wanted: &[(&'static str, Value)],
    sent: &mut HashMap<&'static str, Value>,
    unsupported: &mut HashSet<&'static str>,
    mut send: F,
) -> (Vec<(&'static str, Value)>, bool)
where
    F: FnMut(&'static str, &Value) -> Result<(), String>,
{
    let mut applied = Vec::new();
    let mut failed = false;
    for (key, value) in wanted {
        if unsupported.contains(key) || sent.get(key) == Some(value) {
            continue;
        }
        match send(key, value) {
            Ok(()) => {
                sent.insert(*key, value.clone());
                applied.push((*key, value.clone()));
            }
            Err(why) if why.contains("there is no setting") => {
                log::info(format!("the renderer does not support setting \"{key}\": skipped"));
                unsupported.insert(*key);
            }
            Err(_) => {
                failed = true;
            }
        }
    }
    (applied, failed)
}

/// Build the IPC request for pausing `monitor`, setting `"covered": true` when
/// the output is fully occluded and the renderer supports `single-pixel-pause`.
fn pause_request(monitor: &str, covered: bool) -> Value {
    if covered {
        json!({ "cmd": "pause", "output": monitor, "covered": true })
    } else {
        json!({ "cmd": "pause", "output": monitor })
    }
}

/// Synchronise per-output pause/resume state with the renderer, including
/// `covered` transitions while paused when `supports_single_pixel` is true.
///
/// `frozen` maps each monitor name to:
/// - `None` (or absent): playing
/// - `Some(false)`: paused, visible (or renderer lacks `single-pixel-pause`)
/// - `Some(true)`: paused and fully occluded (`covered: true`)
fn sync_pause_state<S, F>(
    playbacks: &[(String, Playback, bool)],
    pause_all: bool,
    supports_single_pixel: bool,
    frozen: &mut HashMap<String, Option<bool>>,
    mut stop: S,
    mut send: F,
) where
    S: FnMut() -> bool,
    F: FnMut(Value) -> bool,
{
    // Resume any monitor that was frozen before playback rules were turned off.
    let resume_stale: Vec<String> = frozen
        .iter()
        .filter(|(monitor, was)| was.is_some() && !playbacks.iter().any(|(m, _, _)| m == *monitor))
        .map(|(monitor, _)| monitor.clone())
        .collect();
    for monitor in resume_stale {
        if stop() {
            break;
        }
        if send(json!({ "cmd": "resume", "output": monitor })) {
            log::info(format!("{monitor} plays again"));
            frozen.insert(monitor, None);
        }
    }
    // A monitor under a covering window pauses; if fully occluded (fullscreen
    // or asleep) and the renderer supports `single-pixel-pause`, tell it so.
    for (monitor, playback, occluded) in playbacks {
        if stop() {
            break;
        }
        let freeze = pause_all || *playback >= Playback::Pause;
        let desired = if freeze { Some(*occluded && supports_single_pixel) } else { None };
        let prev = frozen.get(monitor).copied().flatten();
        if prev == desired {
            continue;
        }
        let request = match desired {
            Some(covered) => pause_request(monitor, covered),
            None => json!({ "cmd": "resume", "output": monitor }),
        };
        // A monitor the renderer does not have yet is told on the next round.
        if send(request) {
            match (prev, desired) {
                (None, Some(_)) => {
                    log::info(format!("{monitor} is frozen on its frame: something covers it"));
                }
                (Some(_), Some(true)) => {
                    log::info(format!("{monitor} is fully covered while frozen"));
                }
                (Some(_), Some(false)) => {
                    log::info(format!("{monitor} is visible again while frozen"));
                }
                (_, None) => {
                    log::info(format!("{monitor} plays again"));
                }
            }
            frozen.insert(monitor.clone(), desired);
        }
    }
}

/// Which compositor playback fields the active settings care about.
fn playback_need(settings: &Settings) -> Need {
    Need {
        focus: settings.playback_focus != "run",
        covered: settings.playback_maximized != "run" || settings.playback_fullscreen != "run",
        sleep: settings.playback_sleep != "run",
        monitors: settings.playback_audio != "run" && settings.playback_audio != "mute",
    }
}

/// Whether the running renderer must be restarted because the renderer mode changed.
fn needs_renderer_restart(running_mode: Option<&'static str>, settings: &Settings) -> bool {
    running_mode.is_some_and(|mode| mode != settings.renderer_mode())
}

/// Whether changing settings from `prev` to `next` could recover a failed
/// renderer or wallpaper (switching GPU/CPU or lowering VRAM/decode load).
fn settings_recovery(prev: &Settings, next: &Settings) -> bool {
    prev.renderer_mode() != next.renderer_mode()
        || prev.render_scale != next.render_scale
        || prev.texture_half != next.texture_half
        || prev.video_gpu != next.video_gpu
        || prev.cpu_threads != next.cpu_threads
}

fn spawn(settings: &Settings) -> Result<Child, String> {
    let engine = bin(ENGINE).ok_or("wepaper (the renderer) is not installed")?;
    let assets = crate::library::assets().ok_or("Wallpaper Engine is not installed in Steam: no assets")?;
    let dir = runtime_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // A new file, not the old one emptied: what reads it sees a new renderer.
    // The one before is kept beside it: it may tell why that renderer went.
    retire_engine_log();
    let log = std::fs::File::create(engine_log()).map_err(|e| e.to_string())?;
    // The renderer keeps what it showed last there: ours is in desktop.json,
    // so it starts with nothing and is told.
    let state = dir.join("engine-state.json");
    let _ = std::fs::remove_file(&state);
    let mut command = Command::new(engine);
    command
        .arg("-v")
        .arg("daemon")
        .arg("--socket")
        .arg(socket())
        .arg("--state")
        .arg(state)
        .arg("--assets")
        .arg(assets);
    if settings.renderer_mode() == "cpu" {
        command.args(["--renderer", "cpu"]);
        if settings.cpu_threads > 0 {
            command.arg("--set").arg(format!("cpu_threads={}", settings.cpu_threads.min(16)));
        }
    }
    // Its own config file is not ours to read: the settings are told.
    command.arg("--config").arg(dir.join("engine-config.json"));
    for (key, value) in core_told(settings, false) {
        command.arg("--set").arg(format!("{key}={value}"));
    }
    command.arg("--set").arg(format!("layer={}", compositor::current().layer()));
    command.stdin(Stdio::null()).stdout(log.try_clone().map_err(|e| e.to_string())?).stderr(log);
    die_with(&mut command, std::process::id() as i32);
    command.spawn().map_err(|e| e.to_string())
}

/// The renderer's log: what it says on stderr.
pub fn engine_log() -> PathBuf {
    runtime_dir().join("engine.log")
}

/// The log of the renderer before the one running now.
pub fn engine_log_before() -> PathBuf {
    runtime_dir().join("engine.log.1")
}

fn retire_engine_log() {
    let _ = std::fs::rename(engine_log(), engine_log_before());
}

/// The last lines a renderer wrote, for the line that says it exited.
fn last_words(lines: usize) -> String {
    let log = std::fs::read_to_string(engine_log()).unwrap_or_default();
    let mut last: Vec<String> =
        log.lines().rev().map(strip_colours).filter(|l| !l.trim().is_empty()).take(lines).collect();
    last.reverse();
    last.join(" / ")
}

/// Stop our renderer: asked to quit (no longer than a moment: one that hangs
/// does not answer), then killed if it is still there.
fn stop(child: &mut Child) {
    let _ = ask(&socket(), &json!({ "cmd": "quit" }), Duration::from_secs(1));
    for _ in 0..30 {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// The pid of the renderer the daemon runs, 0 while none: what the watch of
/// [`watch_stop`] kills when the daemon's loop cannot.
pub(super) static RENDERER: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// How long the daemon told to go may take over it before its renderer is
/// killed from outside the loop, and how long after that it exits anyway.
pub(super) const GRACE: Duration = Duration::from_secs(2);

/// Before the daemon goes: nothing is to listen on the renderer's socket, so
/// the lock goes after the renderer and never before. One that hung and is
/// deaf to SIGTERM would draw on next to the next daemon's.
pub(super) fn put_down_renderer() {
    if !put_down(&socket(), Duration::from_millis(500)) {
        log::error("the renderer does not stop");
    }
}

/// The daemon's last step, its renderer gone. Told to go, it hands the desktop
/// its pictures back. Its compositor gone, there is no desktop to take them:
/// they are kept for the next daemon, and the exit says why it left.
pub(super) fn exit_daemon() -> ! {
    let gone = GONE.load(std::sync::atomic::Ordering::Relaxed);
    if !gone {
        restore_images();
        compositor::current().leave();
    }
    let stopped = STOP.load(std::sync::atomic::Ordering::Relaxed);
    std::process::exit(if gone && !stopped { GONE_STATUS } else { 0 });
}

/// Whether a device is on with a wallpaper to show.
pub(super) fn device_shows() -> bool {
    let desktop = Desktop::load();
    desktop::devices().iter().any(|device| device.enabled && wanted(&desktop, &device.name).is_some())
}

/// Waits for a renderer just started to answer and to have found the
/// monitors: the wallpaper then goes up in this round of the daemon and not
/// seconds later, in the next. Returns `Some(status)` if the child exited
/// before becoming ready, or `None` once ready or after the wait expires.
fn await_renderer(child: &mut Child, has_devices: bool) -> Option<std::process::ExitStatus> {
    let since = Instant::now();
    while since.elapsed() < Duration::from_secs(4) {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Err(_) => return None,
            Ok(None) => {}
        }
        if !outputs().is_empty() || (has_devices && running()) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.try_wait().ok().flatten()
}

/// A renderer that goes sooner than this after its start did not get to work.
const SHORT_LIFE: Duration = Duration::from_secs(30);
/// So many short lives in a row and the renderer is not started again.
const SHORT_LIVES: u32 = 3;

fn errors_file() -> PathBuf {
    runtime_dir().join("error")
}

/// What the daemon could not show and why: a wallpaper and a reason a line.
pub fn errors() -> Vec<(PathBuf, String)> {
    std::fs::read_to_string(errors_file())
        .map(|text| {
            text.lines()
                .filter_map(|line| line.split_once('\t'))
                .map(|(wallpaper, why)| (PathBuf::from(wallpaper), why.to_owned()))
                .collect()
        })
        .unwrap_or_default()
}

pub fn run_daemon() {
    log::as_role("daemon");
    let Some(lock) = lock_file() else { return };
    // The daemon of a compositor that went leaves by itself, within seconds;
    // the next compositor's daemon may start before that, and waits for it.
    let since = Instant::now();
    loop {
        match take(&lock) {
            Ok(true) => break,
            Ok(false) if since.elapsed() < Duration::from_secs(5) => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Ok(false) => {
                eprintln!("we-linux: the daemon is running already");
                return;
            }
            Err(why) => {
                eprintln!("we-linux: {why}");
                return;
            }
        }
    }
    // Started anew by systemd when its compositor went, it may be here before
    // the next compositor answers.
    compositor::settle(Duration::from_secs(10));
    let side = compositor::current();
    // The session's display as this compositor has it: a compositor that takes
    // it after this one went is told from this one by its socket.
    let display = compositor::session_display();
    log::info(format!(
        "started: we-linux {} on {}; compositor: {} {}; renderer: {}",
        env!("CARGO_PKG_VERSION"),
        log::today(),
        side.name(),
        side.version().unwrap_or_else(|| "(no version said)".into()),
        bin(ENGINE).map_or_else(|| "NOT FOUND".to_owned(), |p| p.display().to_string())
    ));
    // No compositor came in that time: the daemon leaves as one whose
    // compositor went (see `leave_when_gone`), before it starts anything. It
    // runs no hook and no renderer, and the renderer's log of before stays for
    // `we-linux logs`; systemd starts it again a moment later.
    if side.gone() && !device_shows() {
        log::info("no compositor answers: the daemon leaves for the next compositor's");
        std::process::exit(GONE_STATUS);
    }
    let (wake, woken) = channel::<Wake>();
    let (playlist_tx, playlist_rx) = channel::<()>();
    let mut pipe_fds = [-1i32; 2];
    let stop_read_fd = if unsafe { pipe2(pipe_fds.as_mut_ptr(), O_CLOEXEC | O_NONBLOCK) } == 0 {
        STOP_WAKE_FD.store(pipe_fds[1], std::sync::atomic::Ordering::Relaxed);
        Some(pipe_fds[0])
    } else {
        None
    };
    let _ = WAKE.set(wake.clone());
    watch_compositor(wake.clone(), display);
    watch_stop(wake.clone(), stop_read_fd);
    watch_files(wake.clone(), playlist_tx);
    std::thread::spawn(move || desktop::run_playlist_with(playlist_rx));
    compositor::current().keep_on_top();

    let mut renderer: Option<(Child, Instant)> = None;
    let mut renderer_mode: Option<&'static str> = None;
    let mut renderer_features: Option<HashSet<String>> = None;
    let mut announced: Option<PathBuf> = None;
    // What could not be shown (monitor and wallpaper) and why: not tried
    // again until the user sets something.
    let mut broken: HashMap<(String, PathBuf), String> = HashMap::new();
    // Why the renderer itself does not run, when it does not.
    let mut down: Option<String> = None;
    // That a renderer hung and was killed, until the user sets something.
    let mut hung: Option<String> = None;
    let mut short_lives = 0;
    let mut desktop = Desktop::load();
    let mut settings = Settings::load();
    let mut desktop_stamp: Option<Option<desktop::FileStamp>> = None;
    let mut settings_stamp: Option<Option<desktop::FileStamp>> = None;
    let mut last_need: Option<Need> = None;
    let mut last_covered: Vec<(String, Over)> = Vec::new();
    // What the errors file holds (None: not known, it is written anew). The
    // file is written when this changes only: its time says how new it is.
    let mut reported: Option<String> = None;
    // When the pictures of before were last put back: the desktop and what was
    // kept, as their files' times were then.
    let mut restored = None;
    // What an earlier daemon left: a renderer that outlived it (one that hung
    // does not go with it) is stopped before its socket goes, else it would
    // draw and play next to ours.
    if !put_down(&socket(), Duration::from_secs(1)) {
        log::error("the renderer an earlier daemon left does not stop");
    }
    let _ = std::fs::remove_file(socket());
    retire_engine_log();
    set_busy(None);
    // Videos the renderer re-encodes, as last said: the log tells when it changes.
    let mut optimising = 0;
    let mut check_optimising = false;
    // Per-key settings the running renderer has, keys it does not know, and
    // whether a refusal was logged once.
    let mut settings_sent: HashMap<&'static str, Value> = HashMap::new();
    let mut settings_unsupported: HashSet<&'static str> = HashSet::new();
    let mut settings_refused = false;
    // Monitors whose wallpaper is frozen (`Some(covered)` when paused, `None` when playing).
    let mut frozen: HashMap<String, Option<bool>> = HashMap::new();
    // The devices the running renderer was told (and their names, to take one
    // away again), whether it refused them, and the picture each was told.
    let mut devices_told: Option<String> = None;
    let mut devices_known: Vec<String> = Vec::new();
    let mut devices_refused = false;
    let mut pictures_told: HashMap<String, String> = HashMap::new();
    // Initial round reconciles everything.
    let mut wake_files = true;
    let mut wake_compositor = true;
    let mut wake_reconcile = true;
    unsafe {
        signal(SIGTERM, Some(on_stop));
        signal(SIGINT, Some(on_stop));
    }
    loop {
        // Told to go: the renderer stops and the desktop gets its picture back.
        // The compositor went: the renderer stops, and the next compositor's
        // daemon takes over (see `exit_daemon`).
        let stopped = STOP.load(std::sync::atomic::Ordering::Relaxed);
        if stopped || GONE.load(std::sync::atomic::Ordering::Relaxed) {
            if stopped {
                log::info("told to go: the renderer stops and the desktop gets its picture back");
            }
            set_busy(None);
            if let Some((mut child, _)) = renderer.take() {
                stop(&mut child);
            }
            RENDERER.store(0, std::sync::atomic::Ordering::Relaxed);
            put_down_renderer();
            exit_daemon();
        }
        // Only read and parse desktop.json / settings.json when their stamp changed.
        let d_stamp = desktop::file_stamp(&desktop::desktop_file());
        if desktop_stamp != Some(d_stamp) {
            desktop = Desktop::load();
            desktop_stamp = Some(d_stamp);
            log::info(format!("the desktop: {}", describe_desktop(&desktop)));
            broken.clear();
            short_lives = 0;
            down = None;
            hung = None;
            reported = None;
            wake_reconcile = true;
        }
        let s_stamp = desktop::file_stamp(&desktop::settings_file());
        if settings_stamp != Some(s_stamp) {
            let next = Settings::load();
            if settings_stamp.is_some() && settings_recovery(&settings, &next) {
                broken.clear();
                short_lives = 0;
                down = None;
                hung = None;
                reported = None;
            }
            settings = next;
            settings_stamp = Some(s_stamp);
            wake_reconcile = true;
        }
        let devices = desktop::valid_devices(&settings);
        let live = desktop.wallpaper.as_ref().is_some_and(|p| p.is_dir())
            || desktop.outputs.values().any(|p| p.is_dir());
        if desktop.wallpaper != announced {
            announced = desktop.wallpaper.clone();
            if let Some(wallpaper) = &announced {
                announce(wallpaper.clone());
            }
        }
        // Nothing live any more: what was there before comes back. Once for
        // each change of the desktop or of what is kept: pictures nothing
        // took stay kept for the next time, not handed over every round.
        let kept = desktop::file_stamp(&before_file());
        if desktop.wallpaper.is_none()
            && desktop.outputs.is_empty()
            && kept.is_some()
            && restored != Some((d_stamp, kept))
        {
            restored = Some((d_stamp, kept));
            restore_images();
        }
        // Tell the compositor watcher which events matter and query `over` only
        // when playback rules ask for it (skipping IPC completely when all are "run").
        let need = playback_need(&settings);
        let need_changed = last_need != Some(need);
        if need_changed {
            compositor::current().set_need(need);
            last_need = Some(need);
        }
        if !need.any() {
            last_covered.clear();
        } else if wake_compositor || need_changed || need.sleep {
            last_covered = compositor::current().over_needed(need).unwrap_or_default();
        }
        let sound = settings.playback_audio != "run"
            && others_play_sound(RENDERER.load(std::sync::atomic::Ordering::Relaxed));
        let playbacks: Vec<(String, Playback, bool)> = last_covered
            .iter()
            .map(|(name, over)| {
                (name.clone(), under(&settings, *over, sound), over.covered == 2 || over.asleep)
            })
            .collect();
        // Every monitor is to stop: the renderer goes, and its memory with it.
        // A device is under no window: while one is on, the renderer stays for
        // it, and the covered monitors are frozen instead.
        let hidden = !playbacks.is_empty()
            && playbacks.iter().all(|(_, playback, _)| *playback == Playback::Stop)
            && !devices.iter().any(|device| device.enabled);
        // One monitor pausing all of them, one muting all of them.
        let pause_all = playbacks.iter().any(|(_, playback, _)| *playback == Playback::PauseAll);
        let muted = playbacks.iter().any(|(_, playback, _)| *playback == Playback::Mute)
            || (sound && Playback::from_name(&settings.playback_audio) == Playback::Mute);

        // Switching GPU <-> CPU requires restarting the renderer process cleanly
        // so graphics driver libraries and VRAM are never retained across modes.
        if needs_renderer_restart(renderer_mode, &settings)
            && let Some((mut child, _)) = renderer.take()
        {
            log::info(format!(
                "renderer mode changed ({} -> {}): restarting renderer",
                renderer_mode.unwrap_or("?"),
                settings.renderer_mode()
            ));
            stop(&mut child);
            RENDERER.store(0, std::sync::atomic::Ordering::Relaxed);
            put_down_renderer();
            let _ = std::fs::remove_file(socket());
            retire_engine_log();
            renderer_mode = None;
            renderer_features = None;
            optimising = 0;
            check_optimising = false;
            settings_sent.clear();
            settings_unsupported.clear();
            settings_refused = false;
            short_lives = 0;
            down = None;
            hung = None;
            broken.clear();
            reported = None;
            wake_reconcile = true;
        }

        // A renderer that went on its own is started again (the compositor
        // may have come back), but not one that goes every time.
        if let Some((child, since)) = &mut renderer
            && let Ok(Some(status)) = child.try_wait()
        {
            log::warn(format!(
                "the renderer exited ({status}) after {} s; its last words: {}",
                since.elapsed().as_secs(),
                last_words(3)
            ));
            short_lives = if since.elapsed() < SHORT_LIFE { short_lives + 1 } else { 0 };
            if short_lives >= SHORT_LIVES {
                log::error(format!(
                    "the renderer exited {short_lives} times in a row soon after starting: it is not started again until something is set"
                ));
                down = Some(format!("the renderer keeps exiting ({status}): see `we-linux logs`"));
                // No scene to stand in for: the user's own picture is better
                // than a still of what did not load.
                restore_images();
            }
            renderer = None;
            renderer_mode = None;
            renderer_features = None;
            optimising = 0;
            check_optimising = false;
            settings_sent.clear();
            settings_unsupported.clear();
            RENDERER.store(0, std::sync::atomic::Ordering::Relaxed);
            wake_reconcile = true;
        }
        if !live || hidden {
            if let Some((mut child, _)) = renderer.take() {
                log::info(if hidden {
                    "every monitor is to stop under what covers it: the renderer is stopped, and its memory freed"
                } else {
                    "nothing live to show: the renderer is stopped"
                });
                stop(&mut child);
                RENDERER.store(0, std::sync::atomic::Ordering::Relaxed);
                retire_engine_log();
                renderer_mode = None;
                renderer_features = None;
                optimising = 0;
                check_optimising = false;
                settings_sent.clear();
                settings_unsupported.clear();
            }
        } else if renderer.is_none() && short_lives < SHORT_LIVES {
            set_busy(Some(&Busy::Starting));
            let spawned = spawn(&settings);
            match spawned {
                Ok(mut child) => {
                    let mode = settings.renderer_mode();
                    RENDERER.store(child.id() as i32, std::sync::atomic::Ordering::Relaxed);
                    log::info(format!("the renderer started (pid {}, mode {mode})", child.id()));
                    let exited = await_renderer(&mut child, !devices.is_empty());
                    set_busy(None);
                    if let Some(status) = exited {
                        log::warn(format!(
                            "the renderer exited ({status}) while starting; its last words: {}",
                            last_words(3)
                        ));
                        RENDERER.store(0, std::sync::atomic::Ordering::Relaxed);
                        short_lives += 1;
                        if short_lives >= SHORT_LIVES {
                            log::error(format!(
                                "the renderer exited {short_lives} times in a row soon after starting: it is not started again until something is set"
                            ));
                            down =
                                Some(format!("the renderer keeps exiting ({status}): see `we-linux logs`"));
                            restore_images();
                        }
                    } else {
                        renderer_features = query_renderer_features();
                        renderer_mode = Some(mode);
                        optimising = 0;
                        check_optimising = false;
                        // Its size is not known yet when it has just found a monitor.
                        let monitors: Vec<String> = outputs().into_iter().map(|(name, _, _)| name).collect();
                        if monitors.is_empty() {
                            log::warn("the renderer has not found the monitors yet");
                        } else {
                            log::info(format!("the renderer draws on {}", monitors.join(", ")));
                        }
                        renderer = Some((child, Instant::now()));
                        down = None;
                        // A new renderer plays on every monitor, with these core
                        // settings already passed on its command line, its surfaces
                        // new and on top.
                        frozen.clear();
                        RESTACK.store(false, std::sync::atomic::Ordering::Relaxed);
                        settings_sent = core_told(&settings, false).into_iter().collect();
                        if mode == "cpu" && settings.cpu_threads > 0 {
                            settings_sent.insert("cpu_threads", json!(settings.cpu_threads.min(16)));
                        }
                        settings_unsupported.clear();
                        settings_refused = false;
                        // It knows no devices yet.
                        devices_told = None;
                        devices_known.clear();
                        pictures_told.clear();
                        wake_reconcile = true;
                    }
                }
                Err(e) => {
                    set_busy(None);
                    if down.as_ref() != Some(&e) {
                        log::error(format!("the renderer cannot start: {e}"));
                    }
                    down = Some(e);
                }
            }
        }

        SILENT.set(false);
        // Monitors that were being given a wallpaper when the renderer hung.
        let mut loading: Option<(Vec<String>, PathBuf)> = None;
        let mut reconcile_missed = false;
        if renderer.is_some() {
            // Another program's layer went over the renderer's.
            if RESTACK.swap(false, std::sync::atomic::Ordering::Relaxed) {
                log::info("another program's layer may be over the renderer's: it makes its surfaces anew");
                let layer = compositor::current().layer();
                let _ = call(json!({ "cmd": "set", "path": "config/layer", "value": layer }));
            }
            // Retry feature discovery until the renderer answers `version`.
            if renderer_features.is_none() && !SILENT.get() {
                renderer_features = query_renderer_features();
                if renderer_features.is_none() {
                    reconcile_missed = true;
                }
            }
            // Only settings that actually changed (and are supported) are sent.
            let empty_features = HashSet::new();
            let active_features = renderer_features.as_ref().unwrap_or(&empty_features);
            let wanted_settings = told(&settings, muted, active_features);
            let (applied, failed) = send_changed_settings(
                &wanted_settings,
                &mut settings_sent,
                &mut settings_unsupported,
                |key, value| {
                    call(json!({ "cmd": "set", "path": format!("config/{key}"), "value": value })).map(|_| ())
                },
            );
            if !applied.is_empty() {
                let said: Vec<String> = applied.iter().map(|(key, value)| format!("{key}={value}")).collect();
                log::info(format!("the renderer is told the settings: {}", said.join(", ")));
            }
            if !failed {
                settings_refused = false;
            } else if !settings_refused {
                log::warn("the renderer did not take the settings: they are told again on every round");
                settings_refused = true;
            }
            // The devices: the renderer makes each an output of its own, which
            // is then given its wallpaper like a monitor.
            let now = format!("{devices:?}");
            if !SILENT.get() && devices_told.as_ref() != Some(&now) {
                let mut all = true;
                for name in devices_known.iter().filter(|name| !devices.iter().any(|d| &d.name == *name)) {
                    all &= call(json!({ "cmd": "set", "path": format!("devices/{name}"), "value": null }))
                        .is_ok();
                }
                for device in &devices {
                    all &= call(
                        json!({ "cmd": "set", "path": format!("devices/{}", device.name), "value": device.spec() }),
                    )
                    .is_ok();
                }
                if all {
                    if !(devices.is_empty() && devices_known.is_empty()) {
                        let said: Vec<String> = devices
                            .iter()
                            .map(|d| {
                                format!(
                                    "{} ({}x{}, {} fps{})",
                                    d.name,
                                    d.width,
                                    d.height,
                                    d.fps,
                                    if d.enabled { "" } else { ", off" }
                                )
                            })
                            .collect();
                        log::info(if said.is_empty() {
                            "the renderer is told there are no devices any more".to_owned()
                        } else {
                            format!("the renderer is told the devices: {}", said.join(", "))
                        });
                    }
                    devices_known = devices.iter().map(|d| d.name.clone()).collect();
                    devices_told = Some(now);
                    devices_refused = false;
                    pictures_told.clear();
                    // Its outputs are there on its next round: so is ours.
                    if !devices.is_empty() {
                        let _ = wake.send(Wake::Reconcile);
                    }
                } else if !devices_refused {
                    log::warn(
                        "the renderer did not take the devices: devices need wepaper 0.3 or newer (told again on every round)",
                    );
                    devices_refused = true;
                }
            }
            // Fetch outputs ONCE only when reconciling (file/compositor/device/restart change)
            // instead of polling 4-5 IPC calls every idle round.
            let pictures_pending = devices.iter().any(|device| {
                device.enabled && pictures_told.get(&device.name) != Some(&format!("{:?}", device.picture()))
            });
            if !SILENT.get() && (wake_reconcile || wake_files || wake_compositor || pictures_pending) {
                if let Some(current_outputs) = fetch_outputs() {
                    let mut any_shown = false;
                    let mut outputs_state: Option<Option<Value>> = None;
                    if let Some(wallpaper) = batch_show_wallpaper(&current_outputs, &desktop, &broken) {
                        if !SILENT.get() && desktop::file_stamp(&desktop::desktop_file()) == d_stamp {
                            let monitors: Vec<String> =
                                current_outputs.iter().map(|(monitor, _)| monitor.clone()).collect();
                            let state = outputs_state_once(&mut outputs_state);
                            if !SILENT.get() {
                                // Only send look keys that actually differ on at least one output;
                                // targeting `*` avoids forking a shared scene on rate changes.
                                for (key, value) in
                                    changed_batch_look_entries(&desired_look(&wallpaper), &monitors, state)
                                {
                                    if SILENT.get() {
                                        break;
                                    }
                                    let _ = call(json!({
                                        "cmd": "set",
                                        "path": format!("outputs/*/look/{key}"),
                                        "value": value
                                    }));
                                }
                            }
                            if !SILENT.get() {
                                let props = properties(&wallpaper);
                                let desired_fill = props
                                    .get("alignment")
                                    .and_then(crate::props::fill_of)
                                    .map_or(Value::Null, Value::from);
                                let request = show_request(&wallpaper, None, props);
                                let names = monitors.join(", ");
                                log::info(format!(
                                    "asking the renderer to show {} on {names}",
                                    describe(&wallpaper)
                                ));
                                set_busy(Some(&Busy::Showing {
                                    output: "*".to_owned(),
                                    wallpaper: wallpaper.clone(),
                                }));
                                let began = Instant::now();
                                let answer = call(request);
                                set_busy(None);
                                match answer {
                                    Ok(_) => {
                                        any_shown = true;
                                        log::info(format!(
                                            "{names} show {} (in {:.1} s)",
                                            describe(&wallpaper),
                                            began.elapsed().as_secs_f32()
                                        ));
                                        for (monitor, _) in &current_outputs {
                                            frozen.remove(monitor);
                                            if devices.iter().any(|device| device.name == *monitor) {
                                                // A device's picture is the device's own: told below.
                                                pictures_told.remove(monitor);
                                            } else if !SILENT.get()
                                                && fill_differs(state, monitor, &desired_fill)
                                            {
                                                let _ = call(json!({
                                                    "cmd": "set",
                                                    "path": format!("outputs/{monitor}/fill"),
                                                    "value": desired_fill
                                                }));
                                            }
                                        }
                                    }
                                    Err(_) if SILENT.get() => loading = Some((monitors, wallpaper)),
                                    Err(why) => {
                                        log::warn(format!(
                                            "the renderer did not show {} on {names}: {why}",
                                            describe(&wallpaper)
                                        ));
                                        for (monitor, _) in &current_outputs {
                                            broken.insert((monitor.clone(), wallpaper.clone()), why.clone());
                                        }
                                        if current_outputs.iter().any(|(_, cur)| cur.is_none()) {
                                            restore_images();
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        for (monitor, current_wallpaper) in &current_outputs {
                            // A renderer that hangs answers nothing more this round.
                            if SILENT.get() {
                                break;
                            }
                            // Set again while the renderer was loading: what this round read
                            // is old, and the next round shows what was set last.
                            if desktop::file_stamp(&desktop::desktop_file()) != d_stamp {
                                break;
                            }
                            let want = wanted(&desktop, monitor);
                            if want == *current_wallpaper {
                                continue;
                            }
                            match want {
                                Some(wallpaper) => {
                                    let key = (monitor.clone(), wallpaper.clone());
                                    if broken.contains_key(&key) {
                                        continue;
                                    }
                                    let state = outputs_state_once(&mut outputs_state);
                                    if SILENT.get() {
                                        break;
                                    }
                                    // The monitor's look first: a wallpaper turned down to nothing
                                    // must not be heard for the moment between showing it and
                                    // being told how loud it is. Skip keys already at target so
                                    // switching does not trigger needless no-op updates or scene forks.
                                    let current_look = state
                                        .and_then(|outputs| outputs.get(monitor))
                                        .and_then(|output| output.get("look"));
                                    for (key, value) in
                                        changed_look_entries(&desired_look(&wallpaper), current_look)
                                    {
                                        if SILENT.get() {
                                            break;
                                        }
                                        let _ = call(json!({
                                            "cmd": "set",
                                            "path": format!("outputs/{monitor}/look/{key}"),
                                            "value": value
                                        }));
                                    }
                                    if SILENT.get() {
                                        break;
                                    }
                                    let props = properties(&wallpaper);
                                    let desired_fill = props
                                        .get("alignment")
                                        .and_then(crate::props::fill_of)
                                        .map_or(Value::Null, Value::from);
                                    let request = show_request(&wallpaper, Some(monitor), props);
                                    log::info(format!(
                                        "asking the renderer to show {} on {monitor}",
                                        describe(&wallpaper)
                                    ));
                                    set_busy(Some(&Busy::Showing {
                                        output: monitor.clone(),
                                        wallpaper: wallpaper.clone(),
                                    }));
                                    let began = Instant::now();
                                    let answer = call(request);
                                    set_busy(None);
                                    match answer {
                                        Ok(_) => {
                                            any_shown = true;
                                            log::info(format!(
                                                "{monitor} shows {} (in {:.1} s)",
                                                describe(&wallpaper),
                                                began.elapsed().as_secs_f32()
                                            ));
                                            frozen.remove(monitor);
                                            if devices.iter().any(|device| device.name == *monitor) {
                                                // A device's picture is the device's own: told below.
                                                pictures_told.remove(monitor);
                                            } else if !SILENT.get()
                                                && fill_differs(state, monitor, &desired_fill)
                                            {
                                                // A video's alignment, as the user set it (else the setting).
                                                let _ = call(json!({
                                                    "cmd": "set",
                                                    "path": format!("outputs/{monitor}/fill"),
                                                    "value": desired_fill
                                                }));
                                            }
                                        }
                                        Err(_) if SILENT.get() => {
                                            loading = Some((vec![monitor.clone()], wallpaper));
                                        }
                                        Err(why) => {
                                            log::warn(format!(
                                                "the renderer did not show {} on {monitor}: {why}",
                                                describe(&wallpaper)
                                            ));
                                            broken.insert(key, why);
                                            // The monitor keeps what it showed; with nothing there,
                                            // the user's own picture is better than a still.
                                            if current_wallpaper.is_none() {
                                                restore_images();
                                            }
                                        }
                                    }
                                }
                                None => {
                                    log::info(format!("{monitor} has nothing to show: it is cleared"));
                                    let _ = call(json!({ "cmd": "hide", "output": monitor }));
                                }
                            }
                        }
                    }
                    if any_shown {
                        check_optimising = true;
                    }
                    // How each device shows its wallpaper (fill, zoom, shift): told when
                    // it changed, and again after a wallpaper was put on the device.
                    if !SILENT.get() {
                        for device in devices
                            .iter()
                            .filter(|device| current_outputs.iter().any(|(name, _)| *name == device.name))
                        {
                            let now = format!("{:?}", device.picture());
                            if pictures_told.get(&device.name) == Some(&now) {
                                continue;
                            }
                            let all = device.picture().into_iter().all(|(key, value)| {
                                call(json!({ "cmd": "set", "path": format!("outputs/{}/{key}", device.name), "value": value }))
                                    .is_ok()
                            });
                            if all {
                                pictures_told.insert(device.name.clone(), now);
                            }
                        }
                    }
                    let missing_device = !devices_refused
                        && devices.iter().any(|device| {
                            device.enabled && !current_outputs.iter().any(|(name, _)| *name == device.name)
                        });
                    if current_outputs.is_empty() || missing_device {
                        reconcile_missed = true;
                    }
                } else {
                    reconcile_missed = true;
                }
            }
            sync_pause_state(
                &playbacks,
                pause_all,
                active_features.contains("single-pixel-pause"),
                &mut frozen,
                || SILENT.get(),
                |req| call(req).is_ok(),
            );
            // Videos made lighter: polled only after a `show` or while active.
            if !SILENT.get() && (optimising > 0 || check_optimising) {
                let now = call(json!({ "cmd": "get", "path": "memory/optimising" }))
                    .ok()
                    .and_then(|n| n.as_u64())
                    .unwrap_or(0) as usize;
                if now != optimising {
                    log::info(match now {
                        0 => "the videos are made lighter: they play from their cheaper copies".to_owned(),
                        n => format!("the renderer is re-encoding {n} video(s) into cheaper copies"),
                    });
                    optimising = now;
                }
                if now == 0 {
                    check_optimising = false;
                }
            }
        }

        // A renderer that does not answer in time hangs: it is killed (it would
        // hold the daemon up at every request and may play on) and counts as
        // one that did not get to work. One that hung loading a wallpaper is
        // not given that wallpaper again.
        if SILENT.get()
            && let Some((mut child, _)) = renderer.take()
        {
            let _ = child.kill();
            let _ = child.wait();
            RENDERER.store(0, std::sync::atomic::Ordering::Relaxed);
            let _ = std::fs::remove_file(socket());
            renderer_mode = None;
            renderer_features = None;
            optimising = 0;
            check_optimising = false;
            settings_sent.clear();
            settings_unsupported.clear();
            short_lives += 1;
            set_busy(None);
            let why = "the renderer stopped answering and was killed: see `we-linux logs`".to_owned();
            match &loading {
                Some((monitors, wallpaper)) => log::error(format!(
                    "the renderer did not finish loading {} on {} in {} s and was killed",
                    describe(wallpaper),
                    monitors.join(", "),
                    patience(&json!({ "cmd": "show" })).as_secs()
                )),
                None => log::error("the renderer stopped answering and was killed"),
            }
            match loading {
                Some((monitors, wallpaper)) => {
                    for monitor in monitors {
                        broken.insert(
                            (monitor, wallpaper.clone()),
                            "the renderer hung loading it and was killed".to_owned(),
                        );
                    }
                }
                None => hung = Some(why),
            }
            if short_lives >= SHORT_LIVES {
                log::error(
                    "the renderer hung three times in a row: it is not started again until something is set",
                );
                down = Some("the renderer keeps hanging: see `we-linux logs`".to_owned());
                restore_images();
            }
        }

        // Every failure with its wallpaper: who asks about another wallpaper
        // (another monitor's) is not told this one's.
        let mut errors: Vec<String> =
            broken.iter().map(|((_, wallpaper), why)| format!("{}\t{why}", wallpaper.display())).collect();
        if let Some(why) = down.as_ref().or(hung.as_ref()) {
            let wallpapers = desktop.wallpaper.iter().chain(desktop.outputs.values());
            errors.extend(wallpapers.map(|wallpaper| format!("{}\t{why}", wallpaper.display())));
        }
        errors.sort();
        errors.dedup();
        let report = errors.join("\n");
        if reported.as_ref() != Some(&report) {
            if report.is_empty() {
                let _ = std::fs::remove_file(errors_file());
            } else {
                let _ = std::fs::write(errors_file(), &report);
            }
            reported = Some(report);
        }

        let idle_timeout = if reconcile_missed {
            Duration::from_secs(1)
        } else if settings.playback_audio != "run"
            || optimising > 0
            || (live && !hidden && renderer.is_none() && short_lives < SHORT_LIVES)
        {
            Duration::from_secs(3)
        } else {
            Duration::from_secs(10)
        };
        wake_files = false;
        wake_compositor = false;
        wake_reconcile = reconcile_missed;
        if let Ok(first) = woken.recv_timeout(idle_timeout) {
            let mut apply = |event: Wake| match event {
                Wake::Files => wake_files = true,
                Wake::Compositor => wake_compositor = true,
                Wake::Reconcile => wake_reconcile = true,
                Wake::Stop => {}
            };
            apply(first);
            if first != Wake::Stop {
                // Short coalesce for compositor bursts (120 ms) or paired file writes (30 ms).
                let debounce = if first == Wake::Compositor {
                    Duration::from_millis(120)
                } else {
                    Duration::from_millis(30)
                };
                std::thread::sleep(debounce);
                for more in woken.try_iter() {
                    apply(more);
                }
            }
        } else {
            // Periodic safety reconcile catches late-configuring monitors,
            // hotplugs on non-watching compositors, or out-of-band changes.
            wake_reconcile = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn told_gates_new_keys_by_features_and_disables_hw_video_in_cpu_mode() {
        let settings = Settings {
            renderer: "cpu".into(),
            video_gpu: true,
            render_scale: 75,
            pause_vram: false,
            cpu_threads: 4,
            ..Settings::default()
        };
        let empty = HashSet::new();
        let old_keys = told(&settings, false, &empty);
        assert_eq!(old_keys.len(), 5);
        assert!(old_keys.contains(&("video_hardware", json!(false))));

        let features: HashSet<String> =
            ["cpu-renderer", "render-scale", "pause-vram"].into_iter().map(str::to_owned).collect();
        let full = told(&settings, false, &features);
        assert!(full.contains(&("render_scale", json!(0.75))));
        assert!(full.contains(&("pause_vram", json!(false))));
        assert!(full.contains(&("cpu_threads", json!(4))));
    }

    #[test]
    fn send_changed_settings_diffs_per_key_and_remembers_unsupported() {
        let wanted = vec![("fps", json!(60)), ("render_scale", json!(0.75)), ("pause_vram", json!(true))];
        let mut sent = HashMap::from([("fps", json!(60))]);
        let mut unsupported = HashSet::new();
        let mut calls = Vec::new();
        let (applied, failed) = send_changed_settings(&wanted, &mut sent, &mut unsupported, |k, v| {
            calls.push((k, v.clone()));
            if k == "pause_vram" { Err("there is no setting \"pause_vram\"".into()) } else { Ok(()) }
        });
        assert!(!failed);
        assert_eq!(calls, vec![("render_scale", json!(0.75)), ("pause_vram", json!(true))]);
        assert_eq!(applied, vec![("render_scale", json!(0.75))]);
        assert!(unsupported.contains("pause_vram"));

        // Second pass with identical values sends nothing (neither sent nor unsupported).
        let mut second_calls = 0;
        let (applied2, failed2) = send_changed_settings(&wanted, &mut sent, &mut unsupported, |_, _| {
            second_calls += 1;
            Ok(())
        });
        assert!(!failed2 && applied2.is_empty() && second_calls == 0);
    }

    #[test]
    fn playback_need_and_renderer_restart_match_settings() {
        let mut settings = Settings {
            playback_focus: "run".into(),
            playback_maximized: "run".into(),
            playback_fullscreen: "run".into(),
            playback_sleep: "run".into(),
            ..Settings::default()
        };
        assert_eq!(playback_need(&settings), Need::default());
        assert!(!playback_need(&settings).any());

        settings.playback_fullscreen = "pause".into();
        assert_eq!(
            playback_need(&settings),
            Need { focus: false, covered: true, sleep: false, monitors: false }
        );
        settings.playback_fullscreen = "run".into();
        for mode in ["pause", "pauseall", "stop"] {
            settings.playback_audio = mode.into();
            assert_eq!(
                playback_need(&settings),
                Need { focus: false, covered: false, sleep: false, monitors: true }
            );
            assert!(playback_need(&settings).any());
        }
        settings.playback_audio = "mute".into();
        assert_eq!(playback_need(&settings), Need::default());

        assert!(!needs_renderer_restart(None, &settings));
        assert!(!needs_renderer_restart(Some("gpu"), &settings));
        let mut next = settings.clone();
        assert!(!settings_recovery(&settings, &next));
        next.render_scale = 75;
        assert!(settings_recovery(&settings, &next));
        settings.renderer = "cpu".into();
        assert!(needs_renderer_restart(Some("gpu"), &settings));
        assert!(!needs_renderer_restart(Some("cpu"), &settings));
        assert!(settings_recovery(&next, &settings));
    }

    #[test]
    fn sync_pause_state_sends_covered_flag_and_tracks_transitions() {
        let mut frozen: HashMap<String, Option<bool>> = HashMap::new();
        let mut sent = Vec::new();
        let dp1 = "DP-1".to_owned();

        // Visible pause (maximized, not occluded) omits `covered`.
        sync_pause_state(
            &[(dp1.clone(), Playback::Pause, false)],
            false,
            true,
            &mut frozen,
            || false,
            |r| {
                sent.push(r);
                true
            },
        );
        assert_eq!(sent, vec![json!({ "cmd": "pause", "output": "DP-1" })]);
        assert_eq!(frozen.get("DP-1"), Some(&Some(false)));

        // Transition visible -> occluded while paused re-sends with `covered: true`.
        sent.clear();
        sync_pause_state(
            &[(dp1.clone(), Playback::Pause, true)],
            false,
            true,
            &mut frozen,
            || false,
            |r| {
                sent.push(r);
                true
            },
        );
        assert_eq!(sent, vec![json!({ "cmd": "pause", "output": "DP-1", "covered": true })]);
        assert_eq!(frozen.get("DP-1"), Some(&Some(true)));

        // Unchanged occluded pause sends nothing.
        sent.clear();
        sync_pause_state(
            &[(dp1.clone(), Playback::Pause, true)],
            false,
            true,
            &mut frozen,
            || false,
            |r| {
                sent.push(r);
                true
            },
        );
        assert!(sent.is_empty());

        // Transition occluded -> visible while paused re-sends without `covered` so renderer restores snapshot.
        sent.clear();
        sync_pause_state(
            &[(dp1.clone(), Playback::Pause, false)],
            false,
            true,
            &mut frozen,
            || false,
            |r| {
                sent.push(r);
                true
            },
        );
        assert_eq!(sent, vec![json!({ "cmd": "pause", "output": "DP-1" })]);
        assert_eq!(frozen.get("DP-1"), Some(&Some(false)));

        // Older renderer without `single-pixel-pause` never sends `covered` or re-sends on occlusion change.
        sent.clear();
        sync_pause_state(
            &[(dp1.clone(), Playback::Pause, true)],
            false,
            false,
            &mut frozen,
            || false,
            |r| {
                sent.push(r);
                true
            },
        );
        assert!(sent.is_empty());
        assert_eq!(frozen.get("DP-1"), Some(&Some(false)));

        // Stale frozen monitor (playback rules turned off -> empty `playbacks`) resumes.
        sent.clear();
        sync_pause_state(
            &[],
            false,
            true,
            &mut frozen,
            || false,
            |r| {
                sent.push(r);
                true
            },
        );
        assert_eq!(sent, vec![json!({ "cmd": "resume", "output": "DP-1" })]);
        assert_eq!(frozen.get("DP-1"), Some(&None));
    }

    #[test]
    fn show_request_omits_output_for_batch_and_includes_it_per_output() {
        let wp = Path::new("/tmp/wp-a");
        let batch = show_request(wp, None, json!({ "speed": 1 }));
        assert_eq!(batch["cmd"], json!("show"));
        assert_eq!(batch["wallpaper"], json!("/tmp/wp-a"));
        assert_eq!(batch["properties"], json!({ "speed": 1 }));
        assert!(batch.get("output").is_none());

        let single = show_request(wp, Some("DP-1"), json!({}));
        assert_eq!(single["output"], json!("DP-1"));
        assert_eq!(single["wallpaper"], json!("/tmp/wp-a"));
    }

    #[test]
    fn batch_show_wallpaper_only_batches_uniform_multi_output_switches() {
        let base = std::env::temp_dir().join(format!("we-linux-batch-test-{}", std::process::id()));
        let wp_old = base.join("old");
        let wp_new = base.join("new");
        let wp_other = base.join("other");
        for dir in [&wp_old, &wp_new, &wp_other] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let broken = HashMap::new();

        let cloned_desktop = Desktop { wallpaper: Some(wp_new.clone()), ..Desktop::default() };
        let two_old =
            vec![("DP-1".to_owned(), Some(wp_old.clone())), ("DP-2".to_owned(), Some(wp_old.clone()))];
        assert_eq!(batch_show_wallpaper(&two_old, &cloned_desktop, &broken), Some(wp_new.clone()));

        // Fresh startup (both outputs empty) also batches into one show.
        let two_empty = vec![("DP-1".to_owned(), None), ("DP-2".to_owned(), None)];
        assert_eq!(batch_show_wallpaper(&two_empty, &cloned_desktop, &broken), Some(wp_new.clone()));

        // Single output stays on per-output path.
        let one = vec![("DP-1".to_owned(), Some(wp_old.clone()))];
        assert_eq!(batch_show_wallpaper(&one, &cloned_desktop, &broken), None);

        // If any output already displays the target (e.g. monitor hotplug), do not reload it.
        let hotplug = vec![("DP-1".to_owned(), Some(wp_new.clone())), ("DP-2".to_owned(), None)];
        assert_eq!(batch_show_wallpaper(&hotplug, &cloned_desktop, &broken), None);

        // Per-output override prevents batching.
        let mut hetero = cloned_desktop.clone();
        hetero.outputs.insert("DP-2".to_owned(), wp_other.clone());
        assert_eq!(batch_show_wallpaper(&two_old, &hetero, &broken), None);

        // Monitor kept apart prevents batching.
        let mut apart = cloned_desktop.clone();
        apart.apart.push("DP-2".to_owned());
        assert_eq!(batch_show_wallpaper(&two_old, &apart, &broken), None);

        // Active device cloned to the same wallpaper batches; device with its own does not.
        let with_device = vec![
            ("DP-1".to_owned(), Some(wp_old.clone())),
            ("DP-2".to_owned(), Some(wp_old.clone())),
            ("lc3".to_owned(), Some(wp_old.clone())),
        ];
        assert_eq!(batch_show_wallpaper(&with_device, &cloned_desktop, &broken), Some(wp_new.clone()));
        let mut device_own = cloned_desktop.clone();
        device_own.outputs.insert("lc3".to_owned(), wp_other.clone());
        assert_eq!(batch_show_wallpaper(&with_device, &device_own, &broken), None);

        // Any broken (output, wallpaper) entry prevents batching.
        let broken_one = HashMap::from([(("DP-2".to_owned(), wp_new.clone()), "failed".to_owned())]);
        assert_eq!(batch_show_wallpaper(&two_old, &cloned_desktop, &broken_one), None);

        // Clearing wallpapers does not batch into show.
        let empty_desktop = Desktop::default();
        assert_eq!(batch_show_wallpaper(&two_old, &empty_desktop, &broken), None);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn changed_look_entries_skips_matching_defaults_and_resets_divergent_values() {
        let plain_desired = crate::props::look(&serde_json::Map::new());
        let plain_live = json!({
            "flip": false,
            "rate": 1.0,
            "volume": 1.0,
            "brightness": 1.0,
            "contrast": 1.0,
            "saturation": 1.0,
            "hue": 0.0
        });
        // Plain-to-plain switch sends zero look IPCs (notably no redundant `look/rate = null`).
        assert!(changed_look_entries(&plain_desired, Some(&plain_live)).is_empty());

        // Integer JSON values (1 / 0) also match float defaults.
        let int_live = json!({
            "flip": false,
            "rate": 1,
            "volume": 1,
            "brightness": 1,
            "contrast": 1,
            "saturation": 1,
            "hue": 0
        });
        assert!(changed_look_entries(&plain_desired, Some(&int_live)).is_empty());

        // Divergent live rate is reset back to null, leaving all matching keys untouched.
        let fast_live = json!({
            "flip": false,
            "rate": 1.5,
            "volume": 1.0,
            "brightness": 1.0,
            "contrast": 1.0,
            "saturation": 1.0,
            "hue": 0.0
        });
        assert_eq!(changed_look_entries(&plain_desired, Some(&fast_live)), vec![("rate", Value::Null)]);

        // Custom desired properties only emit the non-matching keys (with f32 rounding tolerance).
        let mut custom = serde_json::Map::new();
        custom.insert("rate".to_owned(), json!(150));
        custom.insert("alignmentfliph".to_owned(), json!(true));
        custom.insert("wec_e".to_owned(), json!(true));
        custom.insert("wec_hue".to_owned(), json!(67.3));
        let custom_desired = crate::props::look(&custom);
        let live_with_hue = json!({
            "flip": false,
            "rate": 1.0,
            "volume": 1.0,
            "brightness": 1.0,
            "contrast": 1.0,
            "saturation": 1.0,
            "hue": 62.279998779296875f64
        });
        assert_eq!(
            changed_look_entries(&custom_desired, Some(&live_with_hue)),
            vec![("flip", json!(true)), ("rate", json!(1.5))]
        );

        // Missing live look (older renderer or failed query) keeps all 7 keys safely.
        assert_eq!(changed_look_entries(&plain_desired, None).len(), 7);
    }

    #[test]
    fn changed_batch_look_entries_and_fill_differs_check_live_outputs() {
        let plain_desired = crate::props::look(&serde_json::Map::new());
        let monitors = vec!["DP-1".to_owned(), "DP-2".to_owned()];
        let plain_outputs = json!({
            "DP-1": {
                "fill": null,
                "look": { "flip": false, "rate": 1.0, "volume": 1.0, "brightness": 1.0, "contrast": 1.0, "saturation": 1.0, "hue": 0.0 }
            },
            "DP-2": {
                "fill": "contain",
                "look": { "flip": false, "rate": 1.0, "volume": 1.0, "brightness": 1.0, "contrast": 1.0, "saturation": 1.0, "hue": 0.0 }
            }
        });
        assert!(changed_batch_look_entries(&plain_desired, &monitors, Some(&plain_outputs)).is_empty());
        assert!(!fill_differs(Some(&plain_outputs), "DP-1", &Value::Null));
        assert!(fill_differs(Some(&plain_outputs), "DP-2", &Value::Null));
        assert!(!fill_differs(Some(&plain_outputs), "DP-2", &json!("contain")));
        assert!(fill_differs(None, "DP-1", &Value::Null));

        // If even one monitor has a non-default look key, the batch emits only that key.
        let skewed_outputs = json!({
            "DP-1": {
                "fill": null,
                "look": { "flip": false, "rate": 1.0, "volume": 1.0, "brightness": 1.0, "contrast": 1.0, "saturation": 1.0, "hue": 0.0 }
            },
            "DP-2": {
                "fill": null,
                "look": { "flip": true, "rate": 1.5, "volume": 1.0, "brightness": 1.0, "contrast": 1.0, "saturation": 1.0, "hue": 0.0 }
            }
        });
        assert_eq!(
            changed_batch_look_entries(&plain_desired, &monitors, Some(&skewed_outputs)),
            vec![("flip", Value::Null), ("rate", Value::Null)]
        );

        // Missing output state falls back to sending all 7 keys.
        assert_eq!(changed_batch_look_entries(&plain_desired, &monitors, None).len(), 7);
    }
}
