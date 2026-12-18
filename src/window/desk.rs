//! What is on the desktop: setting the selected wallpaper (on every monitor
//! or on the one chosen; `progress` follows it until the renderer shows it),
//! the monitor chooser and its profiles, a file opened from the disk, and
//! "Отмена", which puts back what was there when the window opened.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use slint::{
    ComponentHandle, Image, ModelRc, Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer,
    TimerMode, VecModel,
};
use we_linux_ui::MonitorEntry;

use super::progress::Applying;
use super::saved::Saved;
use super::{App, slot};
use crate::lang::t;
use crate::previews::{rgba_to_rgb_buffer, trim_heap};
use crate::{desktop, engine, tf};

/// Metadata fingerprint of `desktop.json` (`mtime`, byte length, inode) so the
/// poll skips reading and parsing JSON while the file is unchanged.
type FileStamp = Option<(SystemTime, u64, u64)>;

/// Delay before releasing the blurred backdrop after `MonitorPanel` closes
/// (longer than its 200ms fade-out animation in `ui/monitors.slint`).
const BACKDROP_CLEAR_DELAY: Duration = Duration::from_millis(250);
/// Poll interval for `desktop.json` while an apply toast, overlay, or backdrop is active.
const FOLLOW_ACTIVE_INTERVAL: Duration = Duration::from_millis(700);
/// Slower idle poll interval when no apply or overlay transition is in flight.
const FOLLOW_IDLE_INTERVAL: Duration = Duration::from_millis(1500);

fn follow_interval(active: bool) -> Duration {
    if active { FOLLOW_ACTIVE_INTERVAL } else { FOLLOW_IDLE_INTERVAL }
}

fn file_stamp(path: &Path) -> FileStamp {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len(), meta.ino()))
}

pub(super) struct Desk {
    /// What every monitor shows, and what it showed when the window opened ("Отмена").
    current: Option<PathBuf>,
    opened_with: desktop::Desktop,
    /// Last observed stat fingerprint of `desktop.json`.
    desktop_stamp: FileStamp,
    /// The monitor wallpapers are set on: None is all of them.
    monitor: Option<String>,
    /// "Choose monitor" comes down when the window opens.
    monitors_on_start: bool,
    /// Whether `ui.backdrop` currently holds a blurred window image.
    backdrop_set: bool,
    /// Clears `ui.backdrop` shortly after `monitors_open` turns false.
    backdrop_clear: Timer,
    /// Adaptive single-shot poll for desktop state and overlay animation sync.
    follow_timer: Timer,
}

/// The window behind a panel over it, blurred and downscaled to quarter size in
/// RGB8 (~21x less RAM than full-window RGBA8).
fn blurred_buffer(shot: &SharedPixelBuffer<Rgba8Pixel>) -> Option<SharedPixelBuffer<Rgb8Pixel>> {
    let (width, height) = (shot.width(), shot.height());
    let full = image::RgbaImage::from_raw(width, height, shot.as_bytes().to_vec())?;
    let small = image::imageops::thumbnail(&full, (width / 8).max(1), (height / 8).max(1));
    let soft = image::imageops::blur(&small, 1.5);
    // Scaled smoothly to quarter resolution (already blurred at 1/8 scale),
    // then stretched by the Image item with `image-fit: fill`.
    let soft = image::imageops::resize(
        &soft,
        (width / 4).max(1),
        (height / 4).max(1),
        image::imageops::FilterType::Triangle,
    );
    Some(rgba_to_rgb_buffer(&soft))
}

fn blurred(shot: &SharedPixelBuffer<Rgba8Pixel>) -> Image {
    blurred_buffer(shot).map_or_else(Image::default, Image::from_rgb8)
}

fn should_clear_backdrop(backdrop_set: bool, monitors_open: bool) -> bool {
    backdrop_set && !monitors_open
}

impl Desk {
    /// The desktop as it is when the window opens.
    pub(super) fn now() -> Self {
        let desktop_stamp = file_stamp(&desktop::desktop_file());
        Self {
            current: desktop::current(),
            opened_with: desktop::Desktop::load(),
            desktop_stamp,
            monitor: None,
            monitors_on_start: true,
            backdrop_set: false,
            backdrop_clear: Timer::default(),
            follow_timer: Timer::default(),
        }
    }

    /// What every monitor shows.
    pub(super) fn current(&self) -> Option<&PathBuf> {
        self.current.as_ref()
    }

    /// What the monitor wallpapers are being set on shows now.
    pub(super) fn on_target(&self) -> Option<PathBuf> {
        match &self.monitor {
            Some(name) => desktop::outputs()
                .into_iter()
                .find(|(output, _)| output == name)
                .map(|(_, path)| path)
                .or_else(|| self.current.clone()),
            None => self.current.clone(),
        }
    }

    /// A wallpaper's files are going: it comes off every monitor it is on.
    pub(super) fn let_go_of(&mut self, dir: &Path) {
        if desktop::current().as_deref() == Some(dir) {
            let _ = desktop::off();
            self.current = None;
        }
        for (output, shown) in desktop::outputs() {
            if shown == dir {
                let _ = desktop::remove_from(&output);
            }
        }
    }

    pub(super) fn monitors_on_start(&self) -> bool {
        self.monitors_on_start
    }

    pub(super) fn save_into(&self, saved: &mut Saved) {
        saved.monitors_on_start = Some(self.monitors_on_start);
    }

    pub(super) fn restore(&mut self, saved: &Saved) {
        self.monitors_on_start = saved.monitors_on_start.unwrap_or(true);
    }
}

impl App {
    /// Arm the single-shot desktop-follow poll at 700ms while active (toast,
    /// backdrop, or overlay) and 1500ms while idle.
    pub(super) fn arm_follow(&mut self) {
        let active = self.desk.backdrop_set
            || self.ui().is_some_and(|ui| ui.get_toast_shown())
            || self.animations_paused();
        self.desk.follow_timer.start(TimerMode::SingleShot, follow_interval(active), || {
            slot::try_with(App::follow_desktop);
        });
    }

    /// "Применить", and a click on a wallpaper that is here: on the desktop
    /// (or the monitor chosen) it goes.
    pub(super) fn apply(&mut self) {
        let Some(card) = self.selected_card() else {
            return;
        };
        let Some(dir) = self.dir_of(&card) else {
            self.status(t("This wallpaper is not downloaded yet", "Эти обои ещё не скачаны"));
            return;
        };
        let desk = &mut self.desk;
        // "On the desktop" is said when the renderer shows it (progress.rs).
        let result = match &desk.monitor {
            Some(output) => desktop::apply_to(output, &dir),
            None => desktop::clear_outputs()
                .and_then(|()| desktop::apply(&dir))
                .map(|()| desk.current = Some(dir.clone())),
        };
        match result {
            Ok(()) => {
                let applying = Applying::new(&card.title, &dir, desk.monitor.clone());
                self.follow_applying(applying);
            }
            Err(e) => self.warn(tf!("That did not work: {e}", "Не получилось: {e}")),
        }
        self.desk.desktop_stamp = file_stamp(&desktop::desktop_file());
        self.refresh_marks();
        self.show_monitors();
        self.arm_follow();
    }

    /// The timer of `arm_follow`: what was set is followed until it shows, and
    /// a wallpaper changed from outside is marked.
    fn follow_desktop(&mut self) {
        self.progress_tick();
        self.sync_animations();
        if should_clear_backdrop(self.desk.backdrop_set, self.ui().is_some_and(|ui| ui.get_monitors_open()))
            && !self.desk.backdrop_clear.running()
        {
            self.schedule_backdrop_clear();
        }
        let stamp = file_stamp(&desktop::desktop_file());
        if stamp != self.desk.desktop_stamp {
            self.desk.desktop_stamp = stamp;
            let current = desktop::current();
            if current != self.desk.current {
                self.desk.current = current;
                self.refresh_marks();
                self.show_monitors();
            }
        }
        self.arm_follow();
    }

    /// "Открыть обои": a wallpaper folder, a video or a picture from the disk.
    pub(super) fn open_file(&mut self, picture: bool) {
        match desktop::pick_file(picture) {
            Ok(Some(path)) => {
                // A project.json stands for the wallpaper folder it is in.
                let target = if path.file_name().is_some_and(|n| n == "project.json") {
                    path.parent().map(PathBuf::from).unwrap_or(path)
                } else {
                    path
                };
                let result = desktop::apply(&target);
                if result.is_ok() {
                    self.desk.current = desktop::current();
                }
                // A live one is followed until it shows; a picture is there at once.
                match (&result, self.desk.current.clone()) {
                    (Ok(()), Some(dir)) => {
                        let title =
                            target.file_stem().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                        let title = self.catalog.at(&dir).map_or(title, |i| i.title.clone());
                        self.follow_applying(Applying::new(&title, &dir, None));
                    }
                    _ => self.report(
                        result,
                        &tf!("{} is on the desktop", "{} на рабочем столе", target.display()),
                    ),
                }
                self.refresh_marks();
                self.show_monitors();
                self.arm_follow();
            }
            Ok(None) => {}
            Err(e) => self.warn(tf!("That did not work: {e}", "Не получилось: {e}")),
        }
    }

    /// "Редактор обоев": there is none here.
    pub(super) fn open_editor(&mut self) {
        self.status(t(
            "The editor is a part of Wallpaper Engine for Windows; wallpapers made in it play here",
            "Редактор есть только в Wallpaper Engine для Windows; сделанные в нём обои здесь играют",
        ));
    }

    /// "Отмена": put back what the desktop showed when the window opened.
    pub(super) fn revert(&mut self) {
        let before = self.desk.opened_with.clone();
        if desktop::Desktop::load() == before {
            return;
        }
        let _ = if before.wallpaper.is_some() || !before.outputs.is_empty() {
            // The live wallpapers as they were, every monitor's own too.
            before.save().and_then(|()| engine::ensure_daemon())
        } else {
            // Nothing was live: the engine stops, and the picture set before
            // (if one was) shows again.
            match &before.image {
                Some(picture) => desktop::apply(picture),
                None => desktop::take_off().map(|()| drop(std::thread::spawn(engine::see_off))),
            }
        };
        self.desk.current = desktop::current();
    }

    // ------------------------------------------------------------- the monitor chooser

    pub(super) fn show_monitors(&self) {
        let Some(ui) = self.ui() else { return };
        let overrides = desktop::outputs();
        let title = |path: &PathBuf| {
            self.catalog.at(path).map_or_else(
                || path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                |i| i.title.clone(),
            )
        };
        let monitors = desktop::monitors();
        let apart = desktop::Desktop::load().apart;
        let left = monitors.iter().map(|m| m.x).fold(f32::MAX, f32::min);
        let top = monitors.iter().map(|m| m.y).fold(f32::MAX, f32::min);
        let devices = desktop::Settings::load().devices;
        let rows: Vec<MonitorEntry> = monitors
            .iter()
            .map(|m| MonitorEntry {
                device: devices.iter().position(|d| d.name == m.name).map_or(-1, |i| i as i32),
                round: devices.iter().any(|d| d.name == m.name && d.round()),
                name: m.name.as_str().into(),
                detail: m.detail.as_str().into(),
                wallpaper: overrides
                    .iter()
                    .find(|(name, _)| name == &m.name)
                    .map(|(_, path)| path)
                    .or(self.desk.current.as_ref().filter(|_| !apart.contains(&m.name)))
                    .map(title)
                    .unwrap_or_default()
                    .into(),
                cloned: !apart.contains(&m.name),
                x: m.x - left,
                y: m.y - top,
                w: m.width,
                h: m.height,
                image: Image::default(),
                has_image: false,
            })
            .collect();
        ui.set_desk_width(monitors.iter().map(|m| m.x - left + m.width).fold(1.0, f32::max));
        ui.set_desk_height(monitors.iter().map(|m| m.y - top + m.height).fold(1.0, f32::max));
        let index = self.desk.monitor.as_ref().and_then(|name| monitors.iter().position(|m| &m.name == name));
        ui.set_monitor_index(index.map_or(-1, |i| i as i32));
        // As the original: the row is there when there is a monitor to choose
        // (or one so wide it is likely several), the number when there are more.
        let lone_wide = monitors.len() == 1
            && monitors
                .iter()
                .all(|m| m.width / m.height.max(1.0) > 3.5 || m.height / m.width.max(1.0) > 3.5);
        ui.set_monitor_row(monitors.len() > 1 || lone_wide);
        ui.set_monitor_title(
            if monitors.len() > 1 {
                tf!("Display {}", "Монитор {}", index.unwrap_or(0) + 1)
            } else {
                t("Display", "Монитор").to_owned()
            }
            .into(),
        );
        ui.set_monitors(ModelRc::new(VecModel::from(rows)));
    }

    /// Take the wallpaper off a monitor, or off all of them.
    pub(super) fn clear_monitor(&mut self, index: i32) {
        let name =
            usize::try_from(index).ok().and_then(|i| desktop::monitors().into_iter().nth(i)).map(|m| m.name);
        let result = match &name {
            // Its own wallpaper goes; without one, there is only everybody's to take off.
            Some(name) if desktop::outputs().iter().any(|(output, _)| output == name) => {
                desktop::remove_from(name)
            }
            _ => desktop::take_off().map(|()| drop(std::thread::spawn(engine::see_off))),
        };
        self.desk.current = desktop::current();
        self.report(result, t("The wallpaper is off", "Обои убраны"));
        self.refresh_marks();
        self.show_monitors();
    }

    /// The chooser's "clone here": whether the wallpaper of every monitor is put
    /// on this one too.
    pub(super) fn toggle_clone(&mut self, index: i32) {
        let Some(name) =
            usize::try_from(index).ok().and_then(|i| desktop::monitors().into_iter().nth(i)).map(|m| m.name)
        else {
            return;
        };
        let cloned = !desktop::cloned(&name);
        let result = desktop::set_cloned(&name, cloned).and_then(|()| engine::ensure_daemon());
        let said = if cloned {
            tf!("{name} shows the wallpaper of every monitor", "{name} показывает общие обои")
        } else {
            tf!("{name} is apart: its own wallpaper, or none", "{name} отдельно: свои обои или ничего")
        };
        self.report(result, &said);
        self.show_monitors();
    }

    /// The monitor chooser comes down over the window, the window blurred behind it.
    pub(super) fn open_monitors(&mut self) {
        let Some(ui) = self.ui() else { return };
        if ui.get_monitors_open() {
            ui.set_monitors_open(false);
            self.schedule_backdrop_clear();
            self.sync_animations();
            self.arm_follow();
            return;
        }
        self.blur_backdrop();
    }

    /// Bring the monitor chooser down over a blurred copy of the window.
    pub(super) fn blur_backdrop(&mut self) {
        let Some(ui) = self.ui() else { return };
        self.show_monitors();
        self.desk.backdrop_clear.stop();
        if let Ok(shot) = ui.window().take_snapshot() {
            ui.set_backdrop(blurred(&shot));
            self.desk.backdrop_set = true;
        }
        ui.set_monitors_open(true);
        self.sync_animations();
        self.arm_follow();
    }

    fn schedule_backdrop_clear(&mut self) {
        self.desk.backdrop_clear.start(TimerMode::SingleShot, BACKDROP_CLEAR_DELAY, || {
            slot::try_with(App::clear_backdrop_if_closed);
        });
    }

    fn clear_backdrop_if_closed(&mut self) {
        let monitors_open = self.ui().is_some_and(|ui| ui.get_monitors_open());
        if !should_clear_backdrop(self.desk.backdrop_set, monitors_open) {
            return;
        }
        if let Some(ui) = self.ui() {
            ui.set_backdrop(Image::default());
        }
        self.desk.backdrop_set = false;
        trim_heap();
    }

    pub(super) fn pick_monitor(&mut self, index: i32) {
        self.desk.monitor =
            usize::try_from(index).ok().and_then(|i| desktop::monitors().into_iter().nth(i)).map(|m| m.name);
        self.show_monitors();
    }

    /// The chooser's box "show it when the window opens".
    pub(super) fn monitors_on_start_changed(&mut self, on: bool) {
        self.desk.monitors_on_start = on;
        self.save();
    }

    /// The chooser's profiles: the dialog that loads one (false) or saves the desk as one.
    pub(super) fn monitor_profiles(&mut self, save: bool) {
        if let Some(ui) = self.ui() {
            let names: Vec<SharedString> = desktop::profiles().into_iter().map(SharedString::from).collect();
            ui.set_profiles(ModelRc::new(VecModel::from(names)));
            ui.set_preset_name("".into());
            ui.set_dialog(if save { 11 } else { 10 });
        }
    }

    pub(super) fn profile_save(&mut self, name: &str) {
        let result = desktop::save_profile(name.trim());
        self.report(result, t("The profile is saved", "Профиль сохранён"));
    }

    pub(super) fn profile_load(&mut self, row: i32) {
        if let Some(name) = desktop::profiles().get(row.max(0) as usize) {
            let result = desktop::load_profile(name);
            self.desk.desktop_stamp = file_stamp(&desktop::desktop_file());
            self.desk.current = desktop::current();
            self.report(result, t("The profile is on the desktop", "Профиль на рабочем столе"));
            self.refresh_marks();
            self.show_monitors();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blurred_backdrop_downscales_to_quarter_rgb8() {
        let shot = SharedPixelBuffer::<Rgba8Pixel>::new(1656, 931);
        let out = blurred_buffer(&shot).unwrap();
        assert_eq!((out.width(), out.height()), (414, 232));
        assert_eq!(out.as_bytes().len(), 414 * 232 * 3);
        // More than 20x smaller than the original 1656x931 RGBA8 snapshot.
        assert!(shot.as_bytes().len() / out.as_bytes().len() >= 20);

        // Minimum size clamps to 1x1 without panicking.
        let tiny = SharedPixelBuffer::<Rgba8Pixel>::new(2, 1);
        let tiny_out = blurred_buffer(&tiny).unwrap();
        assert_eq!((tiny_out.width(), tiny_out.height()), (1, 1));
    }

    #[test]
    fn backdrop_clears_only_when_set_and_monitors_panel_closed() {
        assert!(!should_clear_backdrop(false, false));
        assert!(!should_clear_backdrop(false, true));
        assert!(!should_clear_backdrop(true, true));
        assert!(should_clear_backdrop(true, false));
    }

    #[test]
    fn file_stamp_detects_missing_created_and_replaced_files() {
        let dir = std::env::temp_dir().join(format!("we-linux-desk-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("desktop.json");
        let _ = std::fs::remove_file(&file);
        assert!(file_stamp(&file).is_none());

        std::fs::write(&file, b"{}").unwrap();
        let s1 = file_stamp(&file);
        assert!(s1.is_some());
        assert_eq!(file_stamp(&file), s1);

        // Atomic rename replacement (same as Desktop::save) changes inode/size.
        let part = dir.join("desktop.part");
        std::fs::write(&part, b"{\"wallpaper\":\"/a\"}").unwrap();
        std::fs::rename(&part, &file).unwrap();
        let s2 = file_stamp(&file);
        assert_ne!(s1, s2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn follow_interval_slows_down_when_idle() {
        assert_eq!(follow_interval(true), Duration::from_millis(700));
        assert_eq!(follow_interval(false), Duration::from_millis(1500));
    }
}
