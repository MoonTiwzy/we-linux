//! Renderer discovery, cache paths, plugin enumeration, and JSON-line IPC over
//! `wepaper.sock`.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::sys::{SIGKILL, SIGTERM, SO_PEERCRED, SOL_SOCKET, getsockopt, getuid, kill};
use crate::desktop::Desktop;

/// The renderer's binary.
pub(super) const ENGINE: &str = "wepaper";

/// Where the daemon's lock, the engines' sockets and their logs are
/// (WE_LINUX_RUNTIME_DIR names another place: a second daemon for a test).
pub fn runtime_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("WE_LINUX_RUNTIME_DIR") {
        return PathBuf::from(dir);
    }
    // Without a runtime directory: in the user's own cache, not in /tmp,
    // where anyone could have made the folder first.
    std::env::var_os("XDG_RUNTIME_DIR")
        .map_or_else(|| cache_dir().join("run"), |dir| PathBuf::from(dir).join("we-linux"))
}

/// How many bytes the files under `dir` take.
fn size_of_dir(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => size_of_dir(&entry.path()),
            Ok(kind) if kind.is_file() => entry.metadata().map_or(0, |m| m.len()),
            _ => 0,
        })
        .sum()
}

/// What may be thrown away at any time: our previews, stills and stand-ins
/// for videos, and the renderer's copies of videos and compiled shaders.
fn caches() -> Vec<PathBuf> {
    let renderer = cache_dir().parent().map(|parent| parent.join("wepaper"));
    std::iter::once(cache_dir()).chain(renderer).collect()
}

/// How much the caches hold.
pub fn cache_size() -> u64 {
    caches().iter().map(|dir| size_of_dir(dir)).sum()
}

/// Empty the caches. The stand-in of a video that is on the desktop stays:
/// it is what the renderer plays. Returns how many bytes went.
pub fn clear_cache() -> u64 {
    let before = cache_size();
    let shown: Vec<PathBuf> = crate::desktop::current()
        .into_iter()
        .chain(crate::desktop::outputs().into_iter().map(|(_, dir)| dir))
        .collect();
    for dir in caches() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            // The runtime folder, when there is no XDG_RUNTIME_DIR, lives here.
            if path.file_name().is_some_and(|name| name == "run") {
                continue;
            }
            if path.file_name().is_some_and(|name| name == "local") {
                for item in std::fs::read_dir(&path).into_iter().flatten().flatten() {
                    if !shown.contains(&item.path()) {
                        let _ = std::fs::remove_dir_all(item.path());
                    }
                }
                continue;
            }
            let _ = if path.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
        }
    }
    before.saturating_sub(cache_size())
}

pub(super) fn cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache"))
        .join("we-linux")
}

/// A program of the renderer (`wepaper`): in $WE_LINUX_ENGINE_DIR, next to
/// this binary, or on the PATH.
pub fn bin(name: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(dir) = std::env::var_os("WE_LINUX_ENGINE_DIR") {
        dirs.push(PathBuf::from(dir));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        dirs.push(dir.to_owned());
    }
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    dirs.into_iter().map(|d| d.join(name)).find(|p| p.is_file())
}

/// The renderer's control socket.
pub(super) fn socket() -> PathBuf {
    runtime_dir().join("wepaper.sock")
}

/// A plugin of the renderer, as its folder describes it.
pub struct Plugin {
    pub name: String,
    pub kind: String,
    pub path: PathBuf,
    pub enabled: bool,
}

/// The renderer's plugins: every folder with a `plugin.json` in the places the
/// renderer looks, a later place winning over an earlier one.
pub fn plugins() -> Vec<Plugin> {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let var = |name: &str, fallback: PathBuf| {
        std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or(fallback)
    };
    let mut places: Vec<PathBuf> = Vec::new();
    if let Some(prefix) = bin(ENGINE).as_deref().and_then(Path::parent).and_then(Path::parent) {
        places.push(prefix.join("share/wepaper/plugins"));
    }
    places.extend(["/usr/share", "/usr/local/share"].map(|dir| PathBuf::from(dir).join("wepaper/plugins")));
    places.push(var("XDG_DATA_HOME", home.join(".local/share")).join("wepaper/plugins"));
    places.push(var("XDG_CONFIG_HOME", home.join(".config")).join("wepaper/plugins"));
    let mut found: Vec<(String, Plugin)> = Vec::new();
    for place in places {
        for entry in std::fs::read_dir(place).into_iter().flatten().flatten() {
            let path = entry.path();
            let Some(manifest) = std::fs::read(path.join("plugin.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            else {
                continue;
            };
            let folder = entry.file_name().to_string_lossy().into_owned();
            let id = manifest["id"].as_str().map_or(folder.clone(), str::to_owned);
            let plugin = Plugin {
                name: manifest["name"].as_str().map_or(folder, str::to_owned),
                kind: manifest["kind"].as_str().unwrap_or("").to_owned(),
                path,
                enabled: manifest["enabled"].as_bool().unwrap_or(true),
            };
            found.retain(|(known, _)| *known != id);
            found.push((id, plugin));
        }
    }
    found.into_iter().map(|(_, plugin)| plugin).collect()
}

/// How a request to the renderer went wrong.
#[derive(Debug, PartialEq)]
pub(super) enum Failure {
    /// Nothing listens on its socket.
    Absent,
    /// It took the request and gave no answer in time: it hangs.
    Silent,
    /// It said no (its own words), or went without a word.
    Said(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(match self {
            Failure::Absent => "the renderer is not running",
            Failure::Silent => "the renderer does not answer",
            Failure::Said(words) => words,
        })
    }
}

/// How long the renderer may take over a request. It answers between two
/// frames; only loading a wallpaper (`show`) and drawing one to a file
/// (`snapshot`) are seconds of work.
pub(super) fn patience(request: &Value) -> Duration {
    match request["cmd"].as_str() {
        Some("show" | "snapshot") => Duration::from_secs(30),
        _ => Duration::from_secs(5),
    }
}

thread_local! {
    /// Whether a request of this thread found the renderer hanging. The
    /// daemon's loop looks at it: a renderer that does not answer it is killed.
    pub(super) static SILENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// One request to the renderer listening on `socket`, waiting for its answer
/// no longer than `patience`.
pub(super) fn ask(socket: &Path, request: &Value, patience: Duration) -> Result<Value, Failure> {
    let stream = UnixStream::connect(socket).map_err(|_| Failure::Absent)?;
    let _ = stream.set_read_timeout(Some(patience));
    let _ = stream.set_write_timeout(Some(patience));
    let timed_out = |e: &std::io::Error| {
        matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
    };
    let silent = || {
        SILENT.set(true);
        Failure::Silent
    };
    let mut line = request.to_string();
    line.push('\n');
    if let Err(e) = (&stream).write_all(line.as_bytes()) {
        return Err(if timed_out(&e) { silent() } else { Failure::Said(e.to_string()) });
    }
    let mut answer = String::new();
    if let Err(e) = BufReader::new(&stream).read_line(&mut answer) {
        return Err(if timed_out(&e) { silent() } else { Failure::Said(e.to_string()) });
    }
    let answer: Value =
        serde_json::from_str(&answer).map_err(|_| Failure::Said("the renderer gave no answer".to_owned()))?;
    if answer["ok"].as_bool() == Some(true) {
        Ok(answer["value"].clone())
    } else {
        Err(Failure::Said(answer["error"].as_str().unwrap_or("the renderer refused").to_owned()))
    }
}

/// One request to the renderer and its answer: a line of JSON each way.
/// The error is the renderer's own words, or that it is not there or hangs.
pub fn call(request: Value) -> Result<Value, String> {
    ask(&socket(), &request, patience(&request)).map_err(|failure| failure.to_string())
}

/// The process listening on a socket, from the kernel (`SO_PEERCRED`): the
/// renderer, whoever started it. None when nothing listens, or when what
/// listens is not the user's own.
pub(super) fn listener(socket: &Path) -> Option<i32> {
    use std::os::fd::AsRawFd;
    #[repr(C)]
    struct Credentials {
        pid: i32,
        uid: u32,
        gid: u32,
    }
    let stream = UnixStream::connect(socket).ok()?;
    let mut credentials = Credentials { pid: 0, uid: 0, gid: 0 };
    let mut length = std::mem::size_of::<Credentials>() as u32;
    let got = unsafe {
        getsockopt(
            stream.as_raw_fd(),
            SOL_SOCKET,
            SO_PEERCRED,
            (&raw mut credentials).cast(),
            &raw mut length,
        )
    };
    (got == 0 && credentials.pid > 0 && credentials.uid == unsafe { getuid() }).then_some(credentials.pid)
}

/// Whether anything still listens on a socket.
fn listening(socket: &Path) -> bool {
    UnixStream::connect(socket).is_ok()
}

/// Waits up to `limit` for nothing to listen on `socket`; whether that came.
fn gone_within(socket: &Path, limit: Duration) -> bool {
    let since = Instant::now();
    loop {
        if !listening(socket) {
            return true;
        }
        if since.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// SIGTERM, then SIGKILL, `step` apart, to what listens on `socket`.
/// Whether nothing listens after.
fn signal_out(socket: &Path, step: Duration) -> bool {
    for signal in [SIGTERM, SIGKILL] {
        let Some(pid) = listener(socket) else {
            return !listening(socket);
        };
        unsafe {
            kill(pid, signal);
        }
        if gone_within(socket, step) {
            return true;
        }
    }
    false
}

/// Stop the renderer listening on `socket`, whoever started it and whatever
/// it is doing: asked to quit, then SIGTERM, then SIGKILL, `step` apart. A
/// renderer that hangs answers nothing and an old one does not even go on
/// SIGTERM, and two renderers must never draw and play at once. Whether it
/// is gone.
pub(super) fn put_down(socket: &Path, step: Duration) -> bool {
    if !listening(socket) {
        return true;
    }
    let _ = ask(socket, &json!({ "cmd": "quit" }), step);
    gone_within(socket, step) || signal_out(socket, step)
}

/// The wallpaper was taken off: the renderer is to go within about three
/// seconds, whatever the daemon and the renderer are doing. When all is well
/// the daemon stops it in a moment; when it does not, it is stopped here.
pub fn see_off() {
    let socket = socket();
    if gone_within(&socket, Duration::from_millis(1200)) {
        return;
    }
    // Set again meanwhile: the daemon is to show that, not to lose it.
    let desktop = Desktop::load();
    if desktop.wallpaper.is_none() && desktop.outputs.is_empty() {
        signal_out(&socket, Duration::from_millis(700));
    }
}

/// Whether the renderer answers.
pub(super) fn running() -> bool {
    call(json!({ "cmd": "version" })).is_ok()
}

/// Active renderer mode ("gpu" or "cpu") reported by the running renderer.
pub fn renderer_kind() -> Option<String> {
    call(json!({ "cmd": "version" })).ok()?["renderer"].as_str().map(str::to_owned)
}

/// Features advertised by the running renderer's `version` reply, or `None` if it did not answer yet.
pub(super) fn query_renderer_features() -> Option<HashSet<String>> {
    let version = call(json!({ "cmd": "version" })).ok()?;
    Some(
        version["features"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
    )
}

/// Extract output names and currently shown wallpaper paths from a single `outputs` node.
pub(super) fn parse_outputs(outputs: &Value) -> Vec<(String, Option<PathBuf>)> {
    outputs
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, output)| (name.clone(), output["wallpaper"]["path"].as_str().map(PathBuf::from)))
        .collect()
}

/// Fetch all outputs and what each currently shows in a single IPC call.
pub(super) fn fetch_outputs() -> Option<Vec<(String, Option<PathBuf>)>> {
    let outputs = call(json!({ "cmd": "get", "path": "outputs" })).ok()?;
    Some(parse_outputs(&outputs))
}

/// What the renderer shows: monitor and wallpaper folder.
pub(super) fn shown() -> Vec<(String, PathBuf)> {
    let Ok(outputs) = call(json!({ "cmd": "get", "path": "outputs" })) else {
        return Vec::new();
    };
    outputs
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, output)| {
            Some((name.clone(), PathBuf::from(output["wallpaper"]["path"].as_str()?)))
        })
        .collect()
}

/// The monitors the renderer draws on, with their size: what tells the
/// monitors apart where the compositor does not.
pub fn outputs() -> Vec<(String, u32, u32)> {
    let Ok(outputs) = call(json!({ "cmd": "get", "path": "outputs" })) else {
        return Vec::new();
    };
    outputs
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, output)| {
            (
                name.clone(),
                output["size"][0].as_u64().unwrap_or(0) as u32,
                output["size"][1].as_u64().unwrap_or(0) as u32,
            )
        })
        .collect()
}

/// The user's values of a wallpaper's properties, as the renderer takes them.
pub(super) fn properties(wallpaper: &Path) -> Value {
    let id = wallpaper.file_name().and_then(|n| n.to_str()).and_then(|n| n.parse::<u64>().ok());
    Value::Object(id.map(crate::props::overrides).unwrap_or_default().into_iter().collect())
}

/// The same as a map, for what reads single values of it.
pub(super) fn properties_of(wallpaper: &Path) -> serde_json::Map<String, Value> {
    match properties(wallpaper) {
        Value::Object(map) => map,
        _ => serde_json::Map::new(),
    }
}

/// Tell the renderer the new value of a property of `wallpaper`, on every
/// monitor that shows it: another monitor has a wallpaper of its own, and a
/// property of the same name there (every wallpaper has a `schemecolor`) is
/// not this one.
pub fn tell_property(wallpaper: &Path, name: &str, value: &Value) {
    let (wallpaper, name, value) = (wallpaper.to_owned(), name.to_owned(), value.clone());
    // Off the interface's thread: a socket is quick, but never instant.
    std::thread::spawn(move || {
        for (output, _) in shown().into_iter().filter(|(_, path)| *path == wallpaper) {
            // The alignment of a video is how the renderer fills the monitor.
            if name == "alignment" {
                let fill = crate::props::fill_of(&value).map_or(Value::Null, Value::from);
                let _ =
                    call(json!({ "cmd": "set", "path": format!("outputs/{output}/fill"), "value": fill }));
                continue;
            }
            // The built-in ones are the monitor's look. Switching the colour
            // options changes what four of them mean: all are told again.
            let own = crate::props::own_names(&wallpaper);
            if !own.contains(&name)
                && (crate::props::look_of(&name, &value, true).is_some() || name == "wec_e")
            {
                // The value told may not be saved yet.
                let mut values = properties_of(&wallpaper);
                values.insert(name.clone(), value.clone());
                values.retain(|name, _| !own.contains(name));
                for (key, value) in crate::props::look(&values) {
                    let _ = call(
                        json!({ "cmd": "set", "path": format!("outputs/{output}/look/{key}"), "value": value }),
                    );
                }
                continue;
            }
            let path = format!("outputs/{output}/wallpaper/properties/{name}");
            let _ = call(json!({ "cmd": "set", "path": path, "value": value }));
        }
    });
}

pub fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3))
}

pub(super) fn run(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub(super) fn output(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;
    use std::process::Child;

    use super::*;
    use crate::engine::scratch;
    use crate::engine::sys::signal;

    /// Set by the test that runs this binary as a renderer that hangs: the
    /// socket it listens on without ever answering.
    const HANG_ON: &str = "WE_LINUX_TEST_HANG_ON";
    /// And whether it shrugs off SIGTERM, as an old renderer stuck in a call does.
    const DEAF: &str = "WE_LINUX_TEST_DEAF";

    /// Not a test: the renderer that hangs, run by the tests below.
    #[test]
    #[ignore]
    fn hanging_renderer() {
        let Some(socket) = std::env::var_os(HANG_ON) else {
            return;
        };
        if std::env::var_os(DEAF).is_some() {
            extern "C" fn ignore(_: i32) {}
            unsafe {
                signal(SIGTERM, Some(ignore));
            }
        }
        let listener = UnixListener::bind(socket).unwrap();
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            held.push(stream);
        }
    }

    fn start_hanging(socket: &Path, deaf: bool) -> Child {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "engine::ipc::tests::hanging_renderer", "--ignored", "--nocapture"])
            .env(HANG_ON, socket);
        if deaf {
            command.env(DEAF, "1");
        }
        let child = command.stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let since = Instant::now();
        while !listening(socket) {
            assert!(since.elapsed() < Duration::from_secs(10), "the hanging renderer did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        child
    }

    #[test]
    fn questions_wait_seconds_and_loading_waits_longer() {
        assert_eq!(patience(&json!({ "cmd": "version" })), Duration::from_secs(5));
        assert_eq!(
            patience(&json!({ "cmd": "set", "path": "config/fps", "value": 60 })),
            Duration::from_secs(5)
        );
        assert_eq!(patience(&json!({ "cmd": "quit" })), Duration::from_secs(5));
        assert_eq!(patience(&json!({ "cmd": "show", "wallpaper": "/w" })), Duration::from_secs(30));
        assert_eq!(patience(&json!({ "cmd": "snapshot" })), Duration::from_secs(30));
    }

    #[test]
    fn nothing_listening_is_absent_at_once() {
        let socket = scratch("absent").join("none.sock");
        let since = Instant::now();
        assert_eq!(ask(&socket, &json!({ "cmd": "version" }), Duration::from_secs(5)), Err(Failure::Absent));
        assert!(since.elapsed() < Duration::from_secs(1));
        assert!(!SILENT.get());
    }

    #[test]
    fn a_renderer_that_does_not_answer_is_silent_in_time() {
        let socket = scratch("silent").join("wepaper.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let held = std::thread::spawn(move || listener.accept().map(|(stream, _)| stream));
        let since = Instant::now();
        assert_eq!(
            ask(&socket, &json!({ "cmd": "version" }), Duration::from_millis(300)),
            Err(Failure::Silent)
        );
        assert!(since.elapsed() < Duration::from_secs(2));
        assert!(SILENT.get(), "the daemon's loop is told the renderer hangs");
        drop(held.join());
    }

    #[test]
    fn an_answer_and_a_refusal() {
        let socket = scratch("answer").join("wepaper.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            for answer in
                [r#"{"ok":true,"value":{"version":"1"}}"#, r#"{"ok":false,"error":"no such output"}"#, ""]
            {
                let (stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                (&stream).write_all(format!("{answer}\n").as_bytes()).unwrap();
            }
        });
        let patience = Duration::from_secs(5);
        assert_eq!(ask(&socket, &json!({ "cmd": "version" }), patience), Ok(json!({ "version": "1" })));
        assert_eq!(
            ask(&socket, &json!({ "cmd": "hide" }), patience),
            Err(Failure::Said("no such output".to_owned()))
        );
        assert_eq!(
            ask(&socket, &json!({ "cmd": "hide" }), patience),
            Err(Failure::Said("the renderer gave no answer".to_owned()))
        );
        server.join().unwrap();
        assert!(!SILENT.get());
    }

    #[test]
    fn the_listener_is_known_by_its_socket() {
        let socket = scratch("listener").join("wepaper.sock");
        assert_eq!(listener(&socket), None);
        let _bound = UnixListener::bind(&socket).unwrap();
        assert_eq!(listener(&socket), Some(std::process::id() as i32));
    }

    #[test]
    fn a_hanging_renderer_is_put_down() {
        let socket = scratch("put-down").join("wepaper.sock");
        let mut child = start_hanging(&socket, false);
        let since = Instant::now();
        assert!(put_down(&socket, Duration::from_millis(500)));
        assert!(since.elapsed() < Duration::from_secs(3));
        assert!(!listening(&socket));
        let _ = child.wait();
    }

    #[test]
    fn a_renderer_deaf_to_sigterm_is_killed() {
        let socket = scratch("deaf").join("wepaper.sock");
        let mut child = start_hanging(&socket, true);
        let since = Instant::now();
        assert!(put_down(&socket, Duration::from_millis(500)));
        assert!(since.elapsed() < Duration::from_secs(3));
        let status = child.wait().unwrap();
        assert_eq!(std::os::unix::process::ExitStatusExt::signal(&status), Some(SIGKILL));
    }

    #[test]
    fn parse_outputs_extracts_names_and_wallpapers() {
        let tree = json!({
            "DP-1": { "size": [2560, 1440], "wallpaper": { "path": "/w/rain" } },
            "DP-2": { "size": [1920, 1080], "wallpaper": null }
        });
        let mut parsed = parse_outputs(&tree);
        parsed.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(parsed, vec![("DP-1".into(), Some(PathBuf::from("/w/rain"))), ("DP-2".into(), None)]);
    }
}
