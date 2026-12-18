//! `we-linux daemon`: what keeps the wallpaper on the desktop.
//!
//! It runs one `wepaper daemon` (the renderer) and tells it over its control
//! socket what desktop.json and settings.json say: which wallpaper on which
//! monitor, with which properties, how loud, how fast. Nothing restarts when a
//! setting changes. It freezes the wallpaper of a monitor that shows a
//! fullscreen window (or, when asked, stops the renderer while every monitor
//! does, so a game gets the video memory), as the compositor tells it
//! (compositor/). It also gives the desktop a still of the wallpaper (awww,
//! swww or the desktop's own wallpaper program), runs the user's hook, keeps
//! the renderer's layer over the static wallpaper's, and steps through the
//! playlist.

mod daemon;
mod doctor;
mod ipc;
mod stills;
mod sys;
mod watch;

pub use daemon::{daemon_running, engine_log, engine_log_before, ensure_daemon, errors, run_daemon, seen};
pub use doctor::{doctor, strip_colours, summary};
pub use ipc::{
    bin, cache_size, call, clear_cache, fnv, outputs, plugins, renderer_kind, runtime_dir, see_off,
    tell_property,
};
pub use stills::{announce, forget_images, hook_log, show_image, video_item};

#[cfg(test)]
pub(super) fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("we-linux-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
