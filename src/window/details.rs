//! The panel at the right: the selected wallpaper, its picture (played when
//! it is animated), what the workshop says of it, and its buttons. Its
//! properties and presets are properties.rs.

use std::time::{Duration, Instant};

use slint::{Image, ModelRc, SharedString, VecModel};

use super::App;
use super::card::Card;
use super::grid::MIN_ANIM_TICK;
use super::listing::votes;
use super::tags::{TYPES, label_of, tag_label};
use crate::desktop;
use crate::lang::t;
use crate::previews::{Decoded, Job, Previews, trim_heap};
use crate::steam::Command;
use crate::units::megabytes;

/// The selected item's animated preview: frames with their delays, the one
/// showing, and when the next frame is due (driven by `App::anim_timer`).
#[derive(Default)]
pub(super) struct Details {
    frames: Vec<(Image, u32)>,
    frame: usize,
    due: Option<Instant>,
    generation: u64,
    /// True while a `large: true, animate: true` decode is in flight.
    animate_pending: bool,
    /// True when animated frames were evicted or deferred while paused, so
    /// unpausing re-requests animation without flickering frame 0.
    animated_evicted: bool,
}

/// The tags that say what an item is rather than what it shows: the panel
/// has them elsewhere, or not at all.
const NOT_SHOWN: [&str; 11] = [
    "Wallpaper",
    "Preset",
    "Web",
    "Video",
    "Scene",
    "Application",
    "Approved",
    "Multi-monitor optimized",
    "Workshop",
    "Official",
    "Local",
];

/// The tags shown as pills, in the workshop's order: genres, the box's tags
/// and the ratings translated.
fn pills(tags: &[String]) -> Vec<String> {
    tags.iter()
        .filter(|t| !NOT_SHOWN.contains(&t.as_str()))
        .map(|t| tag_label(t).map_or_else(|| t.clone(), str::to_owned))
        .collect()
}

/// Pills in rows of what fits `room` across: a letter is about seven wide, a
/// pill has twelve of padding and four between it and the next.
fn pill_rows(pills: Vec<String>, room: usize) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut used = 0usize;
    for pill in pills {
        let width = pill.chars().count() * 7 + 16;
        if rows.is_empty() || used + width > room {
            rows.push(Vec::new());
            used = 0;
        }
        used += width;
        if let Some(row) = rows.last_mut() {
            row.push(pill);
        }
    }
    rows
}

impl Details {
    /// No picture plays.
    fn stop(&mut self) {
        self.due = None;
        self.animate_pending = false;
        self.animated_evicted = false;
        if !self.frames.is_empty() {
            self.frames.clear();
            trim_heap();
        }
    }

    pub(super) fn earliest_due(&self) -> Option<Instant> {
        self.due
    }

    /// Drop buffered animation frames while paused, preserving frame 0 on `ui.sel_image`.
    /// Returns true if frame buffers were released.
    pub(super) fn evict_frames(&mut self, previews: &Previews, sel_loaded: bool) -> bool {
        self.due = None;
        let had_frames = !self.frames.is_empty();
        if self.frames.len() > 1 {
            self.animated_evicted = true;
        }
        self.frames.clear();
        if self.animate_pending {
            self.animate_pending = false;
            self.animated_evicted = true;
            if sel_loaded {
                self.generation = previews.next_large_generation();
            }
        }
        had_frames
    }

    pub(super) fn take_evicted(&mut self) -> bool {
        std::mem::take(&mut self.animated_evicted)
    }

    /// Advance the side-panel frame when due within `horizon`, returning the
    /// next image to display.
    pub(super) fn turn_if_due(
        &mut self,
        now: Instant,
        horizon: Instant,
        min_tick: Duration,
    ) -> Option<Image> {
        if self.frames.len() <= 1 || !self.due.is_some_and(|due| due <= horizon) {
            return None;
        }
        self.frame = (self.frame + 1) % self.frames.len();
        let (image, delay) = self.frames[self.frame].clone();
        self.due = Some(now + Duration::from_millis(u64::from(delay)).max(min_tick));
        Some(image)
    }
}

impl App {
    /// Fill the side panel from the selected card. `same` keeps its picture
    /// and its properties (only the marks changed).
    pub(super) fn show_selection(&mut self, same: bool) {
        let Some(ui) = self.ui() else { return };
        ui.set_selected(self.grid.selected().map_or(-1, |i| i as i32));
        let Some(card) = self.grid.selected_card() else {
            ui.set_has_selection(false);
            ui.set_sel_installed(false);
            ui.set_sel_loaded(false);
            ui.set_sel_image(Image::default());
            self.details.generation = self.previews.next_large_generation();
            self.details.stop();
            self.arm_animations();
            return;
        };
        let dir = self.dir_of(&card);
        self.show_selected_state(dir.as_deref());
        ui.set_has_selection(true);
        ui.set_sel_title(card.title.as_str().into());
        ui.set_sel_subscribed(self.catalog.is_subscribed(card.id));
        ui.set_sel_installed(dir.is_some());
        ui.set_sel_current(dir.is_some() && dir.as_ref() == self.desk.current());
        ui.set_sel_favorite(self.catalog.is_favorite(card.id));
        ui.set_sel_busy(self.catalog.is_busy(card.id));
        ui.set_sel_progress(self.catalog.progress(card.id));
        // The workshop's word on it: from the page it came with, or (installed)
        // asked for by id.
        let info = self.catalog.info(card.id);
        let (up, down) = info.map_or((card.up, card.down), |e| (e.up, e.down));
        let size = info.map_or(card.size, |e| e.size);
        let mut tags: Vec<String> = info.map_or_else(|| card.tags.clone(), |e| e.tags.clone());
        if info.is_none() && !card.rating.is_empty() && !tags.contains(&card.rating) {
            tags.push(card.rating.clone());
        }
        ui.set_sel_stars(votes(up, down).round() as i32);
        ui.set_sel_vote(self.catalog.vote(card.id));
        let owner = self.catalog.owner_of(&card);
        match self.catalog.persona(owner) {
            Some((name, avatar)) => {
                ui.set_sel_author(name.as_str().into());
                ui.set_sel_avatar(avatar.clone().unwrap_or_default());
            }
            None => {
                ui.set_sel_author("".into());
                ui.set_sel_avatar(Image::default());
                if owner != 0 && self.catalog.first_ask_for_persona(owner) {
                    let _ = self.steam.send(Command::Persona(owner));
                }
            }
        }
        if card.id != 0 && !same && !self.catalog.knows_vote(card.id) {
            let _ = self.steam.send(Command::Vote(card.id));
        }

        // The kind and the size on one line, the tags as pills below: as the
        // original has them.
        let mut facts = Vec::new();
        if let Some(kind) = label_of(&TYPES, &card.kind) {
            facts.push(kind.to_owned());
        }
        if size > 0 {
            facts.push(megabytes(size));
        }
        ui.set_sel_facts(facts.join("  ").into());
        let room = if ui.get_mini() { 280 } else { 300 };
        let rows: Vec<ModelRc<SharedString>> = pill_rows(pills(&tags), room)
            .into_iter()
            .map(|row| {
                ModelRc::new(VecModel::from(row.into_iter().map(SharedString::from).collect::<Vec<_>>()))
            })
            .collect();
        ui.set_sel_tags(ModelRc::new(VecModel::from(rows)));
        self.mark_playlist();
        ui.set_sel_workshop(card.id != 0);

        if same {
            return;
        }
        self.load_properties(&card, dir.as_deref());
        let generation = self.previews.next_large_generation();
        self.details.generation = generation;
        self.details.stop();
        self.arm_animations();
        ui.set_sel_image(Image::default());
        ui.set_sel_loaded(false);
        let Some(source) = card.picture.source() else {
            return;
        };
        let animate = !self.animations_paused();
        self.details.animate_pending = animate;
        self.details.animated_evicted = !animate;
        self.previews.request(Job { id: card.id, source, size: 260, generation, large: true, animate });
    }

    /// The selected wallpaper's picture; an animated one plays, as in the
    /// Windows client.
    pub(super) fn large_preview_arrived(&mut self, picture: Decoded, image: Image) {
        if picture.generation != self.details.generation {
            return;
        }
        self.details.animate_pending = false;
        let (Some(ui), Some(card)) = (self.ui(), self.grid.selected_card()) else {
            return;
        };
        if card.id != picture.id {
            return;
        }
        ui.set_sel_image(image.clone());
        ui.set_sel_loaded(true);
        let paused = self.animations_paused();
        let details = &mut self.details;
        if paused {
            details.frames.clear();
            details.due = None;
            details.animated_evicted = picture.animated_source || !picture.frames.is_empty();
            trim_heap();
            return;
        }
        let upgrade_static = details.take_evicted() && picture.frames.is_empty() && picture.animated_source;
        if !picture.frames.is_empty() {
            details.frames = std::iter::once((image, picture.delay))
                .chain(picture.frames.into_iter().map(|(buf, delay)| (Image::from_rgb8(buf), delay)))
                .collect();
            details.frame = 0;
            details.due =
                Some(Instant::now() + Duration::from_millis(u64::from(picture.delay)).max(MIN_ANIM_TICK));
            // The frames of the preview shown before go back to the system.
            trim_heap();
            self.arm_animations();
        } else {
            details.frames.clear();
            details.due = None;
            trim_heap();
            if upgrade_static {
                details.animated_evicted = true;
                self.resume_details_animation();
            }
            self.arm_animations();
        }
    }

    /// Re-request animation frames for the selected wallpaper after an overlay
    /// closes, keeping frame 0 visible on `ui.sel_image` in the meantime.
    pub(super) fn resume_details_animation(&mut self) {
        if !self.details.take_evicted() {
            return;
        }
        let Some(card) = self.grid.selected_card() else {
            return;
        };
        let Some(source) = card.picture.source() else {
            return;
        };
        let generation = self.previews.next_large_generation();
        self.details.generation = generation;
        self.details.animate_pending = true;
        self.previews.request(Job { id: card.id, source, size: 260, generation, large: true, animate: true });
    }

    /// The thumbs under the rating.
    pub(super) fn vote(&mut self, up: bool) {
        if let Some(card) = self.selected_card()
            && card.id != 0
        {
            let _ = self.steam.send(Command::SetVote { id: card.id, up });
        }
    }

    /// The author's other wallpapers, in the workshop.
    pub(super) fn browse_selected_author(&mut self) {
        if let Some(card) = self.selected_card() {
            let owner = self.catalog.owner_of(&card);
            self.browse_author(owner);
        }
    }

    /// The author's page in Steam.
    pub(super) fn open_author(&mut self) {
        if let Some(card) = self.selected_card() {
            let owner = self.catalog.owner_of(&card);
            let result = desktop::open_steam(&format!("steam://url/SteamIDPage/{owner}"));
            self.report(result, t("The author's page is open in Steam", "Страница автора открыта в Steam"));
        }
    }

    pub(super) fn open_steam(&mut self) {
        if let Some(card) = self.selected_card() {
            self.open_workshop_page(&card);
        }
    }

    /// The wallpaper's page in Steam.
    pub(super) fn open_workshop_page(&mut self, card: &Card) {
        let result = desktop::open_steam(&format!("steam://url/CommunityFilePage/{}", card.id));
        self.report(result, t("The page is open in Steam", "Страница открыта в Steam"));
    }

    pub(super) fn copy_link(&mut self) {
        if let Some(card) = self.selected_card() {
            let link = format!("https://steamcommunity.com/sharedfiles/filedetails/?id={}", card.id);
            self.report(desktop::copy(&link), t("The link is on the clipboard", "Ссылка в буфере обмена"));
        }
    }

    /// Reports are Steam's: its page of the wallpaper.
    pub(super) fn report_selected(&mut self) {
        if let Some(card) = self.selected_card() {
            let result = desktop::open_steam(&format!("steam://url/CommunityFilePage/{}", card.id));
            self.report(
                result,
                t(
                    "Reports are filed on the wallpaper's page in Steam: it is open",
                    "Жалобы подаются на странице обоев в Steam: она открыта",
                ),
            );
        }
    }

    pub(super) fn open_folder(&mut self) {
        if let Some(dir) = self.selected_card().and_then(|card| self.dir_of(&card)) {
            self.open_wallpaper_folder(&dir);
        }
    }

    pub(super) fn open_wallpaper_folder(&mut self, dir: &std::path::Path) {
        let result = desktop::open(&dir.to_string_lossy());
        self.report(result, t("The wallpaper folder is open", "Папка обоев открыта"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn what_says_what_an_item_is_is_not_a_pill() {
        let shown = pills(&strings(&["Scene", "1920 x 1080", "Approved", "HDR", "Workshop"]));
        assert_eq!(shown, ["1920 x 1080", "HDR"]);
    }

    #[test]
    fn pills_go_on_the_next_row_when_they_do_not_fit() {
        // "HDR" is 3 * 7 + 16 = 37 wide, "Landscape" 79.
        assert_eq!(pill_rows(strings(&["HDR", "HDR"]), 80), [strings(&["HDR", "HDR"])]);
        assert_eq!(
            pill_rows(strings(&["HDR", "HDR", "HDR"]), 80),
            [strings(&["HDR", "HDR"]), strings(&["HDR"])]
        );
        // One too wide for a row still gets one of its own.
        assert_eq!(
            pill_rows(strings(&["Landscape", "HDR"]), 50),
            [strings(&["Landscape"]), strings(&["HDR"])]
        );
        assert!(pill_rows(Vec::new(), 300).is_empty());
    }

    #[test]
    fn details_eviction_clears_frames_and_marks_resume() {
        let previews = Previews::new(|_| {});
        let now = Instant::now();
        let mut details = Details {
            frames: vec![(Image::default(), 50), (Image::default(), 50)],
            frame: 0,
            due: Some(now),
            generation: 1,
            animate_pending: false,
            animated_evicted: false,
        };
        // Turning within horizon advances frame and schedules next due floored at min_tick.
        assert!(
            details.turn_if_due(now, now + Duration::from_millis(12), Duration::from_millis(50)).is_some()
        );
        assert_eq!(details.frame, 1);
        assert!(details.earliest_due().unwrap() >= now + Duration::from_millis(50));

        // Eviction drops buffered frames, clears due, and marks resume once.
        assert!(details.evict_frames(&previews, true));
        assert!(details.frames.is_empty());
        assert!(details.earliest_due().is_none());
        assert!(details.take_evicted());
        assert!(!details.take_evicted());
        // Calling evict again while empty is a no-op.
        assert!(!details.evict_frames(&previews, true));
    }
}
