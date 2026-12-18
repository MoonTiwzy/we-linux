//! Stills behind the live renderer, restoring the user's earlier static
//! wallpapers, the user's hook command, and local video wrapper folders.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::ipc::{ENGINE, bin, cache_dir, fnv, output, outputs, run, runtime_dir};
use super::watch::restack;
use crate::compositor;
use crate::desktop::{self, Settings};
use crate::log;

/// The size of the largest monitor (the compositor's, else the renderer's),
/// else 4K: stills are rendered at it.
fn largest_monitor() -> (u32, u32) {
    compositor::current()
        .monitors()
        .and_then(|monitors| {
            monitors.into_iter().map(|m| m.pixels).filter(|(w, h)| w * h > 0).max_by_key(|(w, h)| w * h)
        })
        .or_else(|| {
            outputs()
                .into_iter()
                .map(|(_, w, h)| (w, h))
                .filter(|(w, h)| w * h > 0)
                .max_by_key(|(w, h)| w * h)
        })
        .unwrap_or((3840, 2160))
}

pub(super) fn project(dir: &Path) -> serde_json::Value {
    std::fs::read(dir.join("project.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(serde_json::Value::Null)
}

/// A still of a wallpaper, for the static wallpaper under the renderer and for
/// the hook: a frame the renderer draws of a scene, the first frame of a
/// video, else the wallpaper's own preview. Cached.
fn still(wallpaper: &Path, cpu: bool) -> Option<PathBuf> {
    let json = project(wallpaper);
    let kind = json["type"].as_str().unwrap_or("scene").to_lowercase();
    let dir = cache_dir().join("stills");
    std::fs::create_dir_all(&dir).ok()?;
    let name = format!("{:016x}", fnv(&wallpaper.to_string_lossy()));
    let fresh = |out: &Path| {
        let made = std::fs::metadata(out).and_then(|m| m.modified()).ok();
        let source = std::fs::metadata(wallpaper.join("project.json")).and_then(|m| m.modified()).ok();
        made.is_some() && made >= source
    };
    if kind == "scene"
        && let (Some(engine), Some(assets)) = (bin(ENGINE), crate::library::assets())
    {
        let (w, h) = largest_monitor();
        let out = dir.join(format!("{name}-{w}x{h}.png"));
        if fresh(&out) {
            return Some(out);
        }
        let part = dir.join(format!("{name}.{}.part.png", std::process::id()));
        let mut command = Command::new("timeout");
        command.arg("30").arg(engine).arg("render").arg(wallpaper).arg("--assets").arg(assets);
        if cpu {
            command.args(["--renderer", "cpu"]);
        }
        command.args(["--size", &format!("{w}x{h}"), "--time", "2", "--frames", "4", "--output"]).arg(&part);
        let done = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
        if done.is_ok_and(|s| s.success()) && std::fs::rename(&part, &out).is_ok() {
            return Some(out);
        }
        let _ = std::fs::remove_file(&part);
    }
    if kind == "video"
        && let Some(file) = json["file"].as_str()
    {
        let out = dir.join(format!("{name}.jpg"));
        if fresh(&out) {
            return Some(out);
        }
        let part = dir.join(format!("{name}.{}.part.jpg", std::process::id()));
        let video = wallpaper.join(file);
        let done = run(
            "ffmpeg",
            &[
                "-v",
                "error",
                "-y",
                "-i",
                &video.to_string_lossy(),
                "-frames:v",
                "1",
                "-q:v",
                "2",
                &part.to_string_lossy(),
            ],
        );
        if done && std::fs::rename(&part, &out).is_ok() {
            return Some(out);
        }
        let _ = std::fs::remove_file(&part);
    }
    // The preview: a GIF's first frame, as a picture any wallpaper setter takes.
    let preview = wallpaper.join(json["preview"].as_str()?);
    let out = dir.join(format!("{name}-preview.png"));
    if !fresh(&out) {
        image::open(&preview).ok()?.save(&out).ok()?;
    }
    Some(out)
}

/// Hand a picture to the static wallpaper program that runs: awww, swww or
/// the desktop's own. False when there is none.
pub fn show_image(image: &Path) -> bool {
    show_image_on(image, None)
}

/// The same on one monitor, or on all.
fn show_image_on(image: &Path, monitor: Option<&str>) -> bool {
    let path = image.to_string_lossy();
    let mut args = vec!["img"];
    if let Some(monitor) = monitor {
        args.extend(["-o", monitor]);
    }
    args.push(&path);
    if run("awww", &args) || run("swww", &args) {
        return true;
    }
    let desktop = compositor::current();
    let shown = desktop.show_picture(image, monitor);
    // Its program started anew for the picture and is over the renderer now.
    if shown && desktop.picture_covers() {
        restack();
    }
    shown
}

/// Where the pictures the static setter showed before our still are kept.
pub(super) fn before_file() -> PathBuf {
    desktop::config_dir().join("we-linux/before.json")
}

/// What awww, swww or the desktop's own program shows: monitor and picture,
/// and whether that is what is on the monitors now (not what a config gives
/// the program when it starts).
fn shown_images() -> (Vec<(String, PathBuf)>, bool) {
    // ": DP-1: 2560x1440, scale: 1, currently displaying: image: /a/b.png"
    let daemon = |text: String| -> Vec<(String, PathBuf)> {
        text.lines()
            .filter_map(|line| {
                let (head, image) = line.split_once("currently displaying: image: ")?;
                let head = head.split_once(", scale").map_or(head, |(h, _)| h);
                let monitor = head.rsplit_once(": ")?.0.rsplit(':').next()?.trim();
                (!monitor.is_empty()).then(|| (monitor.to_owned(), PathBuf::from(image.trim())))
            })
            .collect()
    };
    if let Some(text) = output("awww", &["query"]).or_else(|| output("swww", &["query"])) {
        return (daemon(text), true);
    }
    let desktop = compositor::current();
    (desktop.pictures(), desktop.pictures_are_shown())
}

/// Whether `file` is in `dir`, by any path to either: a program may name a
/// picture by its path with the links in it resolved (/home a link to
/// /var/home).
fn within(file: &Path, dir: &Path) -> bool {
    let paths = |path: &Path| [Some(path.to_owned()), path.canonicalize().ok()];
    paths(file)
        .into_iter()
        .flatten()
        .any(|file| paths(dir).into_iter().flatten().any(|dir| file.starts_with(dir)))
}

/// What the static setter shows that is no still of ours, and whether that is
/// what is on the monitors now (see [`shown_images`]).
fn shown_pictures() -> (Vec<(String, PathBuf)>, bool) {
    let stills = cache_dir().join("stills");
    let (shown, now) = shown_images();
    (shown.into_iter().filter(|(_, image)| !within(image, &stills)).collect(), now)
}

/// The pictures the user gave the monitors since those of `kept` were kept:
/// of what the monitors show now (`shown`, no still of ours among it), those
/// that are none of the kept ones. A monitor that shows a kept one (its
/// program started anew with it, or the still never went over it) was given
/// nothing.
fn given_since(kept: &[(String, PathBuf)], shown: &[(String, PathBuf)]) -> Vec<(String, PathBuf)> {
    shown.iter().filter(|(_, image)| !kept.iter().any(|(_, picture)| picture == image)).cloned().collect()
}

/// Whether the picture kept for `monitor` is not to come back, as it would go
/// over one the user gave it since (`given`): one kept for every monitor
/// ("*") would go over all of them.
fn superseded(monitor: &str, given: &[(String, PathBuf)]) -> bool {
    !given.is_empty() && (monitor == "*" || given.iter().any(|(other, _)| other == monitor))
}

/// What is to be kept from before a still goes over the monitors: with
/// nothing `kept` yet, what the static setter shows (`shown`, no still of
/// ours among it); else what is kept, but for the monitors the user gave a
/// picture of their own since (only what is on the monitors `now` tells),
/// whose pictures come after it and so go over it.
fn renewed(kept: &[(String, PathBuf)], shown: Vec<(String, PathBuf)>, now: bool) -> Vec<(String, PathBuf)> {
    if kept.is_empty() {
        return shown.into_iter().filter(|(_, image)| image.is_file()).collect();
    }
    if !now {
        return kept.to_vec();
    }
    let given = given_since(kept, &shown);
    let left = kept.iter().filter(|(monitor, _)| !superseded(monitor, &given)).cloned();
    left.chain(given.iter().filter(|(_, image)| image.is_file()).cloned()).collect()
}

/// Keep what the static setter shows before a still goes over it. What is
/// kept already (a still is over the monitors, or the pictures were not taken
/// back when it went) stays, but not over a picture the user gave a monitor
/// since: that one is kept instead.
fn remember_images() {
    let kept: Vec<(String, PathBuf)> = std::fs::read_to_string(before_file())
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let (shown, now) = shown_pictures();
    let images = renewed(&kept, shown, now);
    // Written only when it changes: the daemon restores it anew when it does.
    if images == kept {
        return;
    }
    if images.is_empty() {
        forget_images();
    } else if let Ok(text) = serde_json::to_string(&images) {
        let _ = std::fs::write(before_file(), text);
    }
}

/// The user's own picture: nothing of before is to come back over it.
pub fn forget_images() {
    let _ = std::fs::remove_file(before_file());
}

/// Put back the pictures that were there before the live wallpaper.
pub(super) fn restore_images() {
    // Nothing kept: nothing to ask anyone.
    if !before_file().exists() {
        return;
    }
    let desktop = compositor::current();
    // The monitors there are, when the compositor says (not when it went).
    let monitors = desktop.monitors();
    // What a config gives the program says nothing of what the user gave since.
    let (shown, now) = shown_pictures();
    let shown = if now { shown } else { Vec::new() };
    restore_from(
        &before_file(),
        |name| monitor_here(desktop, monitors.as_deref(), name),
        &shown,
        show_image_on,
    );
}

/// Whether the monitor `name` that a picture is kept for is one of
/// `monitors`, the monitors there are, as `desktop` names them; when they are
/// not known (None or none), it may be. "*" is every monitor.
fn monitor_here(
    desktop: &dyn compositor::Compositor,
    monitors: Option<&[compositor::Monitor]>,
    name: &str,
) -> bool {
    name == "*"
        || monitors
            .filter(|monitors| !monitors.is_empty())
            .is_none_or(|monitors| desktop.has_monitor(name, monitors))
}

/// Show the pictures `file` keeps with `show` (picture, monitor or all), on
/// the monitors `here` says there are. They are forgotten once one of them is
/// back, or when none of them can come back: gone from the disk, of a monitor
/// that is not there any more (a laptop taken off its dock), which would stay
/// kept for as long as it is away, or of a monitor the user gave a picture
/// of their own since (`shown`: what the monitors show now, no still of ours
/// among it), which they would go over. While nothing takes them (the static
/// wallpaper program is not running yet, or went with the compositor), they
/// are kept for the next time.
fn restore_from(
    file: &Path,
    here: impl Fn(&str) -> bool,
    shown: &[(String, PathBuf)],
    mut show: impl FnMut(&Path, Option<&str>) -> bool,
) {
    let Ok(text) = std::fs::read_to_string(file) else {
        return;
    };
    let images: Vec<(String, PathBuf)> = serde_json::from_str(&text).unwrap_or_default();
    let given = given_since(&images, shown);
    let mut there = false;
    let mut back = false;
    for (monitor, image) in images
        .iter()
        .filter(|(monitor, image)| here(monitor) && !superseded(monitor, &given) && image.is_file())
    {
        there = true;
        back |= show(image, (monitor != "*").then_some(monitor.as_str()));
    }
    if back || !there {
        let _ = std::fs::remove_file(file);
    }
}

/// Where the output of the user's hook goes: the hook of the last change.
pub fn hook_log() -> PathBuf {
    runtime_dir().join("hook.log")
}

/// The user's hook: a shell command told what is on the desktop now.
fn hook(settings: &Settings, wallpaper: &Path, still: Option<&Path>) {
    if settings.hook.trim().is_empty() {
        return;
    }
    let title = project(wallpaper)["title"].as_str().unwrap_or("").to_owned();
    let _ = std::fs::create_dir_all(runtime_dir());
    let environment = compositor::current().environment();
    match run_hook(&settings.hook, wallpaper, still, &title, &environment, &hook_log()) {
        Ok(status) if status.success() => log::info("the hook ran"),
        Ok(status) => log::warn(format!("the hook ended with {status}: what it said is in hook.log")),
        Err(why) => log::warn(format!("the hook did not start: {why}")),
    }
}

/// Run a hook with its output in `log`, started anew: what it says is not for
/// the terminal the daemon was started from, where it would land at every
/// change of the wallpaper. `environment` is what the compositor has it find
/// there (see [`compositor::Compositor::environment`]).
fn run_hook(
    command: &str,
    wallpaper: &Path,
    still: Option<&Path>,
    title: &str,
    environment: &[(&str, std::ffi::OsString)],
    log: &Path,
) -> std::io::Result<std::process::ExitStatus> {
    let out = std::fs::File::create(log)?;
    Command::new("sh")
        .arg("-c")
        .arg(command)
        .envs(environment.iter().map(|(name, value)| (name, value)))
        .env("WE_LINUX_WALLPAPER", wallpaper)
        .env("WE_LINUX_STILL", still.unwrap_or(Path::new("")))
        .env("WE_LINUX_TITLE", title)
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out)
        // Waited for (this runs on a thread of its own): no leftover process.
        .status()
}

/// A wallpaper is on the desktop: the still under it, then the hook.
pub fn announce(wallpaper: PathBuf) {
    std::thread::spawn(move || {
        let settings = Settings::load();
        let needs_still = settings.still || !settings.hook.trim().is_empty();
        let still = if !needs_still {
            None
        } else if wallpaper.is_dir() {
            still(&wallpaper, settings.renderer_mode() == "cpu")
        } else {
            Some(wallpaper.clone())
        };
        if settings.still
            && wallpaper.is_dir()
            && let Some(still) = &still
        {
            remember_images();
            if !show_image(still) {
                log::info("no static wallpaper program took the still (awww, swww or the desktop's own)");
            }
        }
        hook(&settings, &wallpaper, still.as_deref());
    });
}

/// A video file as a wallpaper the engine plays: a folder with a
/// project.json of the "video" type next to a link to the file.
pub fn video_item(video: &Path) -> Result<PathBuf, String> {
    let video = video.canonicalize().map_err(|e| e.to_string())?;
    let dir = cache_dir().join("local").join(format!("{:016x}", fnv(&video.to_string_lossy())));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let extension = video.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    let link = dir.join(format!("video.{extension}"));
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&video, &link).map_err(|e| e.to_string())?;
    let title = video.file_stem().and_then(|s| s.to_str()).unwrap_or("video");
    let json = serde_json::json!({ "type": "video", "file": format!("video.{extension}"), "title": title });
    // Written when it changes only: a still is as new as its project.json,
    // and the same video set again has the same still.
    let (project, json) = (dir.join("project.json"), json.to_string());
    if std::fs::read_to_string(&project).ok().as_deref() != Some(json.as_str()) {
        std::fs::write(&project, json).map_err(|e| e.to_string())?;
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::scratch;

    #[test]
    fn the_hook_says_its_piece_to_its_log() {
        let dir = scratch("hook");
        let log = dir.join("hook.log");
        std::fs::write(&log, "what the hook of before said\n").unwrap();
        let status =
            run_hook(r#"echo "$WE_LINUX_TITLE"; echo oops >&2"#, &dir, None, "Rain", &[], &log).unwrap();
        assert!(status.success());
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "Rain\noops\n");
    }

    #[test]
    fn the_hook_talks_to_the_compositor_the_daemon_found() {
        let dir = scratch("hook-environment");
        let log = dir.join("hook.log");
        let environment = [("HYPRLAND_INSTANCE_SIGNATURE", "d_4".into())];
        let status =
            run_hook(r#"echo "$HYPRLAND_INSTANCE_SIGNATURE""#, &dir, None, "", &environment, &log).unwrap();
        assert!(status.success());
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "d_4\n");
    }

    /// Monitors of these names there are, as a compositor that names them
    /// by their connectors says.
    fn on<'a>(names: &'a [&str]) -> impl Fn(&str) -> bool + 'a {
        move |monitor| monitor == "*" || names.contains(&monitor)
    }

    #[test]
    fn the_pictures_of_before_are_kept_until_one_is_back() {
        let dir = scratch("before");
        let (a, b) = (dir.join("a.png"), dir.join("b.png"));
        std::fs::write(&a, "").unwrap();
        std::fs::write(&b, "").unwrap();
        let file = dir.join("before.json");
        let kept = serde_json::to_string(&[("DP-1", &a), ("*", &b)]).unwrap();
        std::fs::write(&file, &kept).unwrap();
        // Nothing takes them (the compositor went, and its wallpaper program;
        // the monitors are not known then).
        let mut asked = Vec::new();
        restore_from(
            &file,
            |_| true,
            &[],
            |image, monitor| {
                asked.push((image.to_owned(), monitor.map(str::to_owned)));
                false
            },
        );
        assert_eq!(asked, vec![(a.clone(), Some("DP-1".to_owned())), (b.clone(), None)]);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), kept, "kept for the next time");
        // One of them is back: they are forgotten.
        restore_from(&file, on(&["DP-1"]), &[], |image, _| image == b);
        assert!(!file.exists());
    }

    #[test]
    fn pictures_that_cannot_come_back_are_forgotten() {
        let dir = scratch("before-gone");
        let file = dir.join("before.json");
        std::fs::write(&file, serde_json::to_string(&[("DP-1", dir.join("deleted.png"))]).unwrap()).unwrap();
        restore_from(&file, |_| true, &[], |_, _| panic!("a picture that is not there is not shown"));
        assert!(!file.exists());
        std::fs::write(&file, "not json").unwrap();
        restore_from(&file, |_| true, &[], |_, _| true);
        assert!(!file.exists());
    }

    #[test]
    fn pictures_of_a_monitor_that_is_not_there_any_more_are_forgotten() {
        let dir = scratch("before-undocked");
        let (home, laptop) = (dir.join("home.png"), dir.join("laptop.png"));
        std::fs::write(&home, "").unwrap();
        std::fs::write(&laptop, "").unwrap();
        let file = dir.join("before.json");
        // Off the dock: the docked monitor's picture cannot come back, and would
        // stay kept for as long as it is away.
        std::fs::write(&file, serde_json::to_string(&[("HDMI-A-1", &home)]).unwrap()).unwrap();
        restore_from(&file, on(&["eDP-1"]), &[], |_, _| panic!("no monitor to show it on"));
        assert!(!file.exists());
        // With one that is there, which nothing takes now: kept, the docked
        // monitor's too.
        let kept = serde_json::to_string(&[("HDMI-A-1", &home), ("eDP-1", &laptop)]).unwrap();
        std::fs::write(&file, &kept).unwrap();
        let mut asked = Vec::new();
        restore_from(&file, on(&["eDP-1"]), &[], |image, monitor| {
            asked.push((image.to_owned(), monitor.map(str::to_owned)));
            false
        });
        assert_eq!(asked, vec![(laptop.clone(), Some("eDP-1".to_owned()))]);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), kept);
        // One for every monitor goes on the monitors there are.
        std::fs::write(&file, serde_json::to_string(&[("*", &laptop)]).unwrap()).unwrap();
        restore_from(&file, on(&["eDP-1"]), &[], |image, monitor| image == laptop && monitor.is_none());
        assert!(!file.exists());
    }

    #[test]
    fn plasmas_pictures_are_of_its_screens_by_number() {
        let plasma = compositor::plasma();
        let monitors = [compositor::monitor("DP-1")];
        let here = |name: &str| monitor_here(&*plasma, Some(&monitors), name);
        assert!(here("0") && here("DP-1") && here("*"));
        assert!(!here("1") && !here("HDMI-A-1"));
        // Monitors not known: any may be there.
        assert!(monitor_here(&*plasma, None, "HDMI-A-1"));
        assert!(monitor_here(&*plasma, Some(&[]), "HDMI-A-1"));

        // Plasma's own picture, kept by its screen's number on a monitor
        // Wayland names DP-1, comes back there; kept while nothing takes it.
        let dir = scratch("before-plasma");
        let picture = dir.join("plasma.jpg");
        std::fs::write(&picture, "").unwrap();
        let file = dir.join("before.json");
        std::fs::write(&file, serde_json::to_string(&[("0", &picture)]).unwrap()).unwrap();
        let mut asked = Vec::new();
        restore_from(&file, here, &[], |image, monitor| {
            asked.push((image.to_owned(), monitor.map(str::to_owned)));
            false
        });
        assert_eq!(asked, vec![(picture.clone(), Some("0".to_owned()))]);
        assert!(file.exists(), "kept for the next time");
        restore_from(&file, here, &[], |image, monitor| image == picture && monitor == Some("0"));
        assert!(!file.exists());
    }

    #[test]
    fn a_picture_the_user_gave_a_monitor_since_is_not_gone_over() {
        let dir = scratch("before-given");
        let (a, a2, own, still) =
            (dir.join("a.png"), dir.join("a2.png"), dir.join("own.png"), dir.join("still.png"));
        for picture in [&a, &a2, &own, &still] {
            std::fs::write(picture, "").unwrap();
        }
        let file = dir.join("before.json");
        let pair = |monitor: &str, picture: &Path| (monitor.to_owned(), picture.to_owned());
        // Kept when nothing took them; the user set a picture on DP-1 since.
        std::fs::write(&file, serde_json::to_string(&[("DP-1", &a)]).unwrap()).unwrap();
        restore_from(&file, |_| true, &[pair("DP-1", &own)], |_, _| panic!("not over the user's own"));
        assert!(!file.exists(), "it cannot come back");
        // On DP-1 only: DP-2's comes back.
        std::fs::write(&file, serde_json::to_string(&[("DP-1", &a), ("DP-2", &a2)]).unwrap()).unwrap();
        let mut asked = Vec::new();
        restore_from(
            &file,
            |_| true,
            &[pair("DP-1", &own)],
            |image, monitor| {
                asked.push((image.to_owned(), monitor.map(str::to_owned)));
                true
            },
        );
        assert_eq!(asked, vec![(a2.clone(), Some("DP-2".to_owned()))]);
        assert!(!file.exists());
        // One for every monitor would go over it too.
        std::fs::write(&file, serde_json::to_string(&[("*", &a)]).unwrap()).unwrap();
        restore_from(&file, |_| true, &[pair("DP-1", &own)], |_, _| panic!("not over the user's own"));
        assert!(!file.exists());
        // A monitor that shows a kept picture was given nothing: its program
        // started anew with it.
        std::fs::write(&file, serde_json::to_string(&[("DP-1", &a)]).unwrap()).unwrap();
        let mut asked = 0;
        restore_from(
            &file,
            |_| true,
            &[pair("DP-1", &a)],
            |_, _| {
                asked += 1;
                true
            },
        );
        assert_eq!(asked, 1);
        assert!(!file.exists());

        // Remembering: nothing kept yet, what is shown (and on the disk) is.
        let gone = dir.join("deleted.png");
        assert_eq!(renewed(&[], vec![pair("DP-1", &a), pair("DP-2", &gone)], true), vec![pair("DP-1", &a)]);
        let kept = vec![pair("DP-1", &a), pair("DP-2", &a2)];
        // What is kept stays while the still is over the monitors (nothing
        // else is shown), or while only a config says what they show.
        assert_eq!(renewed(&kept, Vec::new(), true), kept);
        assert_eq!(renewed(&kept, vec![pair("DP-1", &own)], false), kept);
        assert_eq!(renewed(&kept, vec![pair("DP-1", &a)], true), kept);
        // A picture the user gave since takes the place of the kept one, and
        // comes after one kept for every monitor.
        assert_eq!(
            renewed(&kept, vec![pair("DP-1", &own)], true),
            vec![pair("DP-2", &a2), pair("DP-1", &own)]
        );
        assert_eq!(
            renewed(&[pair("*", &a)], vec![pair("DP-1", &own), pair("DP-2", &a)], true),
            vec![pair("DP-1", &own)]
        );
    }

    #[test]
    fn a_still_is_known_by_any_path_to_it() {
        let dir = scratch("within");
        let stills = dir.join("cache/stills");
        std::fs::create_dir_all(&stills).unwrap();
        std::fs::write(stills.join("a.png"), "").unwrap();
        // /home a link to /var/home.
        std::os::unix::fs::symlink(dir.join("cache"), dir.join("link")).unwrap();
        assert!(within(&stills.join("a.png"), &stills));
        assert!(within(&dir.join("link/stills/a.png"), &stills));
        assert!(within(&stills.join("a.png"), &dir.join("link/stills")));
        assert!(!within(&dir.join("cache/a.png"), &stills));
        assert!(!within(Path::new("/nowhere/stills/a.png"), &stills));
    }
}
