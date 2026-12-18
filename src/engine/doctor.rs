//! Diagnostic summary (`we-linux doctor` / `we-linux logs`) and ANSI colour
//! stripping.

use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::json;

use super::daemon::{engine_log, errors};
use super::ipc::{ENGINE, bin, call, plugins, shown};
use super::stills::{hook_log, project};
use super::sys::{lock_file, take};
use crate::compositor;
use crate::desktop::{self, Desktop, Settings};
use crate::log;

/// `we-linux doctor`: what a bug report needs, in one paste: the summary,
/// then the last lines of both logs.
pub fn doctor() -> String {
    let mut out = vec![summary()];
    for (title, path, lines) in [("we-linux log", log::file(), 20), ("renderer log", engine_log(), 40)] {
        if let Ok(text) = std::fs::read_to_string(&path) {
            out.push(String::new());
            out.push(format!("--- {title}, last lines ---"));
            let all: Vec<&str> = text.lines().collect();
            out.extend(all[all.len().saturating_sub(lines)..].iter().map(|l| strip_colours(l)));
        }
    }
    out.join("\n")
}

/// What was found and what runs: the part of `doctor` before the logs, which
/// `we-linux logs` starts with.
pub fn summary() -> String {
    let found =
        |path: Option<PathBuf>| path.map_or_else(|| "NOT FOUND".to_owned(), |p| p.display().to_string());
    let output = |program: &str, args: &[&str]| {
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).lines().next().unwrap_or("").trim().to_owned())
            .filter(|line| !line.is_empty())
    };
    let env = |name: &str| std::env::var(name).unwrap_or_else(|_| "(unset)".into());
    let desktop = Desktop::load();
    let libraries = crate::library::libraries();
    let mut out = Vec::new();
    out.push(format!("we-linux {}", env!("CARGO_PKG_VERSION")));
    out.push(format!(
        "session: {} / {}, WAYLAND_DISPLAY={}",
        env("XDG_CURRENT_DESKTOP"),
        env("XDG_SESSION_TYPE"),
        env("WAYLAND_DISPLAY")
    ));
    let desktop_side = compositor::current();
    out.push(format!(
        "compositor: {} {}",
        desktop_side.name(),
        desktop_side.version().unwrap_or_else(|| "(no version said)".into())
    ));
    let tells = desktop_side.tells();
    let said = [
        ("focus", tells.focus),
        ("maximised", tells.maximized),
        ("fullscreen", tells.fullscreen),
        ("sleep", tells.sleep),
    ];
    let heard: Vec<&str> = said.iter().filter(|(_, told)| *told).map(|(what, _)| *what).collect();
    out.push(format!(
        "  tells: {}",
        if heard.is_empty() { "nothing of what covers the monitors".to_owned() } else { heard.join(", ") }
    ));
    match desktop_side.monitors() {
        Some(monitors) => {
            let monitors: Vec<String> = monitors
                .iter()
                .map(|m| format!("{} {}x{} at {},{}", m.name, m.pixels.0, m.pixels.1, m.x, m.y))
                .collect();
            out.push(format!("monitors: {}", monitors.join(", ")));
        }
        None => out.push("monitors: the compositor does not say".to_owned()),
    }
    if let Some(memory) =
        output("nvidia-smi", &["--query-gpu=name,memory.used,memory.total", "--format=csv,noheader"])
    {
        out.push(format!("gpu: {memory}"));
    }
    out.push(String::new());
    out.push(format!("{ENGINE}: {}", found(bin(ENGINE))));
    if let Some(version) = bin(ENGINE).and_then(|engine| output(&engine.to_string_lossy(), &["--version"])) {
        out.push(format!("  {version}"));
    }
    // Web wallpapers are a plugin's: whether it is there is the first question
    // when one does not show.
    let web = plugins().into_iter().find(|p| p.kind == "renderer" && p.name.to_lowercase().contains("web"));
    out.push(match &web {
        Some(plugin) => format!(
            "  web plugin: {}{}, wepaper-web: {}",
            plugin.path.display(),
            if plugin.enabled { "" } else { " (TURNED OFF)" },
            found(bin("wepaper-web"))
        ),
        None => "  web plugin: NOT FOUND (web wallpapers do not play)".to_owned(),
    });
    out.push(format!(
        "ffmpeg: {}",
        output("ffmpeg", &["-version"]).unwrap_or_else(|| {
            "NOT FOUND (videos are not optimised for the monitor, no stills of videos)".into()
        })
    ));
    out.push(format!(
        "steam libraries: {}",
        if libraries.is_empty() {
            "NONE FOUND".to_owned()
        } else {
            libraries.iter().map(|l| l.display().to_string()).collect::<Vec<_>>().join(", ")
        }
    ));
    out.push(format!("wallpaper engine assets: {}", found(crate::library::assets())));
    out.push(format!("wallpapers on disk: {}", crate::library::installed().len()));
    out.push(String::new());
    out.push(format!(
        "daemon: {}",
        match lock_file().map(|lock| take(&lock)) {
            Some(Ok(false)) => "running".to_owned(),
            Some(Err(why)) => format!("NOT RUNNING ({why})"),
            _ => "NOT RUNNING (start it: we-linux daemon)".to_owned(),
        }
    ));
    out.push(format!(
        "wallpaper: {}",
        desktop.wallpaper.as_ref().map_or_else(|| "none".to_owned(), |p| p.display().to_string())
    ));
    if let Some(wallpaper) = &desktop.wallpaper {
        let json = project(wallpaper);
        out.push(format!(
            "  type: {}, title: {}",
            json["type"].as_str().unwrap_or("scene"),
            json["title"].as_str().unwrap_or("")
        ));
    }
    for (name, path) in &desktop.outputs {
        out.push(format!("  {name}: {}", path.display()));
    }
    match call(json!({ "cmd": "version" })) {
        Ok(version) => {
            let mode = version["renderer"].as_str().map_or_else(String::new, |r| format!(" ({r})"));
            out.push(format!(
                "renderer: running, {}{mode} on {}",
                version["version"].as_str().unwrap_or("?"),
                version["gpu"].as_str().unwrap_or("?")
            ));
            for (monitor, path) in shown() {
                out.push(format!("  {monitor} shows {}", path.display()));
            }
            if let Ok(memory) = call(json!({ "cmd": "get", "path": "memory" })) {
                let mb = |key: &str| memory[key].as_f64().unwrap_or(0.0) / 1048576.0;
                let mut line = format!(
                    "  video memory: textures {:.0} MB, buffers {:.0} MB, video {:.0} MB",
                    mb("textures"),
                    mb("buffers"),
                    mb("video")
                );
                if memory["shm"].is_number() {
                    line.push_str(&format!(", shm {:.0} MB", mb("shm")));
                }
                out.push(line);
            }
        }
        Err(why) => out.push(format!("renderer: {why}")),
    }
    for (wallpaper, why) in errors() {
        out.push(format!("last error: {why} ({})", wallpaper.display()));
    }
    if !Settings::load().hook.trim().is_empty() {
        out.push(format!("hook output: {}", hook_log().display()));
    }
    out.push(format!(
        "settings: {}",
        std::fs::read_to_string(desktop::settings_file())
            .map_or_else(|_| "(defaults)".to_owned(), |s| s.split_whitespace().collect::<Vec<_>>().join(" "))
    ));
    out.push(format!(
        "logs: {} and {}; all of it in order: we-linux logs (-f follows them)",
        log::file().display(),
        engine_log().display()
    ));
    out.join("\n")
}

/// A log line without its terminal colour codes.
pub fn strip_colours(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}
