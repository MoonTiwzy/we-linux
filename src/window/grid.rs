//! The grid: the tiles of the list shown, their previews (the ones in view
//! play when animated), the selection and what is picked besides it.
//!
//! The selection is an index into the tiles and lasts while the list does;
//! what is picked is kept by id, since the tiles are made anew whenever the
//! list is sorted or filtered. What a click does to them is `selection.rs`;
//! picking.rs puts it to the grid.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Image, Model, Rgba8Pixel, SharedPixelBuffer, TimerMode, VecModel};
use we_linux_ui::Item;

use super::card::Card;
use super::tags::has_tag;
use super::{App, slot};
use crate::previews::{Decoded, Job, Previews, trim_heap};
use crate::selection;

/// Minimum interval between unified animation ticks (~20 FPS cap when the side panel plays).
pub(super) const MIN_ANIM_TICK: Duration = Duration::from_millis(50);
/// Minimum interval between grid-cell animation ticks (~15 FPS cap).
const MIN_CELL_TICK: Duration = Duration::from_millis(66);
/// Coalesce frames due within this horizon into the same Slint redraw pass.
const COALESCE_WINDOW: Duration = Duration::from_millis(12);
/// Total decoded RGB8 frame budget across all concurrently animating grid cells.
const MAX_GRID_ANIMATION_BYTES: usize = 12 << 20;

/// A grid cell that plays: its frames with their delays, the one shown,
/// when the next is due, and total decoded RGB8 frame bytes retained.
struct Cell {
    frames: Vec<(Image, u32)>,
    frame: usize,
    due: Instant,
    bytes: usize,
}

pub(super) struct Grid {
    cards: Vec<Card>,
    /// The installed tab: every card the filters leave, sorted, before it is
    /// cut into pages (what Shift and Ctrl+A go through, as the original's do).
    listed: Vec<Card>,
    model: Rc<VecModel<Item>>,
    selected: Option<usize>,
    /// Picked besides the selection with Ctrl or Shift, by id.
    picked: Vec<u64>,
    /// Of the cells' previews asked for; older ones are dropped.
    picture_generation: u64,
    /// Grid cells whose animated preview plays, by id; the rows in view; the
    /// ids whose previews were asked for.
    cells: HashMap<u64, Cell>,
    visible: (usize, usize),
    /// True on paginated grids that emit `visible_changed`; false on Explore strips.
    lazy: bool,
    animations_asked: HashSet<u64>,
    static_asked: HashSet<u64>,
    /// Ids known to be static (non-GIF) so scrolling back into view never re-decodes them.
    non_animated: HashSet<u64>,
    /// The grid's tiles: 0 small, 1 medium, 2 large (the grid's menu, "Вид").
    icon_size: i32,
    /// Preview pixel size that currently loaded tiles were decoded for.
    decoded_size: u32,
    /// The tile whose menu is open.
    context: Option<usize>,
}

/// A decoded RGBA picture as the window shows it (e.g. Steam avatars).
pub(super) fn image_of(rgba: &[u8], width: u32, height: u32) -> Image {
    Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba, width, height))
}

/// Preview decode size matching the active grid tile size setting (`ui/app.slint` `tile-max`).
fn tile_size(icon_size: i32) -> u32 {
    match icon_size {
        0 => 148,
        2 => 260,
        _ => 200,
    }
}

fn needs_sharper_decode(decoded_size: u32, target_size: u32) -> bool {
    target_size > decoded_size
}

/// Compute the visible (`[first, last)`) and keep/preload
/// (`visible ± (viewport / 2).clamp(10, 20)`) ranges for a list of `len` cards.
fn window_ranges(visible: (usize, usize), len: usize, lazy: bool) -> ((usize, usize), (usize, usize)) {
    if len == 0 {
        return ((0, 0), (0, 0));
    }
    if !lazy {
        return ((0, len.min(40)), (0, len));
    }
    let first = visible.0.min(len);
    let last = visible.1.min(len);
    let (first, last) = if last > first { (first, last) } else { (0, len.min(40)) };
    let viewport = last.saturating_sub(first);
    let pad = (viewport / 2).clamp(10, 20);
    let keep_first = first.saturating_sub(pad);
    let keep_last = last.saturating_add(pad).min(len);
    ((first, last), (keep_first, keep_last))
}

fn decoded_frame_bytes(picture: &Decoded) -> usize {
    picture
        .buffer
        .as_bytes()
        .len()
        .saturating_add(picture.frames.iter().map(|(buf, _)| buf.as_bytes().len()).sum::<usize>())
}

fn fits_grid_animation_budget(used_bytes: usize, add_bytes: usize) -> bool {
    used_bytes.saturating_add(add_bytes) <= MAX_GRID_ANIMATION_BYTES
}

/// Next unified timer wait for grid cells and/or the side panel.
/// Uses [`MIN_ANIM_TICK`] (20 FPS) when the side panel is animating and
/// [`MIN_CELL_TICK`] (15 FPS) when only grid cells animate.
fn next_anim_delay(
    grid_due: Option<Instant>,
    details_due: Option<Instant>,
    now: Instant,
) -> Option<Duration> {
    let (min_due, floor) = match (grid_due, details_due) {
        (Some(g), Some(d)) => (g.min(d), MIN_ANIM_TICK),
        (None, Some(d)) => (d, MIN_ANIM_TICK),
        (Some(g), None) => (g, MIN_CELL_TICK),
        (None, None) => return None,
    };
    Some(min_due.saturating_duration_since(now).max(floor))
}

impl Grid {
    pub(super) fn new(model: Rc<VecModel<Item>>) -> Self {
        Self {
            cards: Vec::new(),
            listed: Vec::new(),
            model,
            selected: None,
            picked: Vec::new(),
            picture_generation: 0,
            cells: HashMap::new(),
            visible: (0, 40),
            lazy: true,
            animations_asked: HashSet::new(),
            static_asked: HashSet::new(),
            non_animated: HashSet::new(),
            icon_size: 1,
            decoded_size: tile_size(1),
            context: None,
        }
    }

    pub(super) fn set_lazy(&mut self, lazy: bool) {
        self.lazy = lazy;
    }

    // ------------------------------------------------------------- the tiles

    pub(super) fn cards(&self) -> &[Card] {
        &self.cards
    }

    pub(super) fn card(&self, index: usize) -> Option<&Card> {
        self.cards.get(index)
    }

    /// A card of the page or of the whole installed list, by id.
    pub(super) fn find(&self, id: u64) -> Option<&Card> {
        self.cards.iter().chain(&self.listed).find(|c| c.id == id)
    }

    /// Every card the filters leave on the installed tab (all its pages).
    pub(super) fn set_listed(&mut self, cards: Vec<Card>) {
        self.listed = cards;
    }

    /// Another list: what was picked in this one is not.
    pub(super) fn forget_list(&mut self) {
        self.picked.clear();
        self.listed.clear();
    }

    /// What the original's `We()` is: every item shown, in order, all pages of
    /// the installed tab.
    pub(super) fn shown_ids(&self, installed_tab: bool) -> Vec<u64> {
        let list = if installed_tab { &self.listed } else { &self.cards };
        list.iter().map(|c| c.id).collect()
    }

    /// An item's files are gone: its tiles are no longer installed.
    pub(super) fn not_installed(&mut self, id: u64) {
        for card in &mut self.cards {
            if card.id == id {
                card.dir = None;
            }
        }
    }

    /// Items have come on the disk: the tiles that were not there learn where they are.
    pub(super) fn found_on_disk(&mut self, dir_of: impl Fn(u64) -> Option<std::path::PathBuf>) {
        for card in &mut self.cards {
            if card.dir.is_none() {
                card.dir = dir_of(card.id);
            }
        }
    }

    pub(super) fn icon_size(&self) -> i32 {
        self.icon_size
    }

    pub(super) fn set_icon_size(&mut self, size: i32) {
        self.icon_size = size;
    }

    pub(super) fn context_card(&self) -> Option<Card> {
        self.context.and_then(|i| self.cards.get(i)).cloned()
    }

    pub(super) fn set_context(&mut self, index: usize) {
        self.context = Some(index);
    }

    // ------------------------------------------------------------- the selection

    pub(super) fn selected(&self) -> Option<usize> {
        self.selected
    }

    pub(super) fn selected_card(&self) -> Option<Card> {
        self.selected.and_then(|i| self.cards.get(i)).cloned()
    }

    pub(super) fn selected_id(&self) -> Option<u64> {
        self.selected.and_then(|i| self.cards.get(i)).map(|c| c.id)
    }

    /// Select a tile (or none), and nothing else: showing it is the caller's.
    pub(super) fn select(&mut self, index: Option<usize>) {
        self.selected = index;
    }

    pub(super) fn has_picks(&self) -> bool {
        !self.picked.is_empty()
    }

    pub(super) fn picked(&self) -> &[u64] {
        &self.picked
    }

    pub(super) fn clear_picks(&mut self) {
        self.picked.clear();
    }

    pub(super) fn unpick(&mut self, id: u64) {
        self.picked.retain(|p| *p != id);
    }

    pub(super) fn add_picks(&mut self, ids: &[u64]) {
        selection::add_all(&mut self.picked, ids);
    }

    /// Ctrl and a click on `id`; returns whether the selection was let go of.
    pub(super) fn toggle_pick(&mut self, id: u64) -> bool {
        let current = self.selected_id();
        let after = selection::toggle(&mut self.picked, current, id);
        self.let_go_unless(after, current)
    }

    /// Shift and a click on `id`: the run up to it, through `shown`.
    pub(super) fn extend_picks(&mut self, id: u64, shown: &[u64]) {
        let current = self.selected_id();
        selection::extend(&mut self.picked, current, id, shown);
    }

    /// A rectangle let go of over `ids`; returns whether the selection was let go of.
    pub(super) fn band_picks(&mut self, ids: &[u64], ctrl: bool, shift: bool) -> bool {
        let current = self.selected_id();
        let after = selection::band(&mut self.picked, current, ids, ctrl, shift);
        self.let_go_unless(after, current)
    }

    fn let_go_unless(&mut self, after: Option<u64>, current: Option<u64>) -> bool {
        if after != current {
            self.selected = None;
        }
        after != current
    }

    // ------------------------------------------------------------- previews

    /// Keep previews loaded for the visible window plus its preload band,
    /// animate only cells in view (when not paused), and evict far off-screen tiles.
    fn sync_visible(&mut self, previews: &Previews, paused: bool) {
        let len = self.cards.len();
        if len == 0 {
            return;
        }
        let ((first, last), (keep_first, keep_last)) = window_ranges(self.visible, len, self.lazy);
        let shown: HashSet<u64> = self.cards[first..last].iter().map(|c| c.id).collect();
        let kept: HashSet<u64> = self.cards[keep_first..keep_last].iter().map(|c| c.id).collect();

        let cells_before = self.cells.len();
        if paused {
            self.cells.clear();
            self.animations_asked.clear();
        } else {
            self.cells.retain(|id, _| shown.contains(id));
            // A cell out of view asks again when it comes back.
            self.animations_asked.retain(|id| shown.contains(id));
        }

        let mut evicted = false;
        if self.lazy {
            for row in (0..keep_first).chain(keep_last..len) {
                if let Some(mut item) = self.model.row_data(row)
                    && item.loaded
                {
                    item.image = Image::default();
                    item.loaded = false;
                    self.model.set_row_data(row, item);
                    evicted = true;
                }
            }
            self.static_asked.retain(|id| kept.contains(id));
        }

        if self.cells.len() < cells_before || evicted {
            trim_heap();
        }

        let size = tile_size(self.icon_size);
        let grew = needs_sharper_decode(self.decoded_size, size);
        self.decoded_size = size;
        if grew {
            self.picture_generation = previews.next_generation();
            let had_cells = !self.cells.is_empty();
            self.cells.clear();
            self.animations_asked.clear();
            self.static_asked.clear();
            if had_cells {
                trim_heap();
            }
        }
        let generation = self.picture_generation;

        if paused {
            for card in &self.cards[keep_first..keep_last] {
                if !self.static_asked.insert(card.id) {
                    continue;
                }
                let Some(source) = card.picture.source() else {
                    continue;
                };
                previews.request(Job { id: card.id, source, size, generation, large: false, animate: false });
            }
            return;
        }

        // Visible cells are requested ONCE with `animate: true`: static images return
        // a single RGB8 frame while GIFs return stream-decimated animation frames.
        for card in &self.cards[first..last] {
            if self.non_animated.contains(&card.id) && self.static_asked.contains(&card.id) {
                continue;
            }
            if !self.animations_asked.insert(card.id) {
                continue;
            }
            self.static_asked.insert(card.id);
            let Some(source) = card.picture.source() else {
                continue;
            };
            previews.request(Job { id: card.id, source, size, generation, large: false, animate: true });
        }

        // Buffer band (outside visible): static thumbnail only.
        for row in (keep_first..first).chain(last..keep_last) {
            let card = &self.cards[row];
            if !self.static_asked.insert(card.id) {
                continue;
            }
            let Some(source) = card.picture.source() else {
                continue;
            };
            previews.request(Job { id: card.id, source, size, generation, large: false, animate: false });
        }
    }

    /// Evict multi-frame cell buffers while keeping frame 0 on loaded tiles.
    /// Cancels in-flight animated decodes if any were queued before pausing.
    fn evict_animations(&mut self, previews: &Previews) -> bool {
        let had_cells = !self.cells.is_empty();
        let had_asked = !self.animations_asked.is_empty();
        self.cells.clear();
        self.animations_asked.clear();
        if had_asked {
            self.picture_generation = previews.next_generation();
            let loaded_ids: HashSet<u64> = self
                .cards
                .iter()
                .enumerate()
                .filter(|(row, _)| self.model.row_data(*row).is_some_and(|item| item.loaded))
                .map(|(_, card)| card.id)
                .collect();
            self.static_asked.retain(|id| loaded_ids.contains(id));
        }
        had_cells
    }

    /// Whether any visible or buffer-band card needs static or animated preview decoding.
    fn needs_visible_sync(&self) -> bool {
        let len = self.cards.len();
        if len == 0 {
            return false;
        }
        let ((first, last), (keep_first, keep_last)) = window_ranges(self.visible, len, self.lazy);
        let need_anim = self.cards[first..last].iter().any(|card| {
            !(self.non_animated.contains(&card.id) && self.static_asked.contains(&card.id))
                && !self.animations_asked.contains(&card.id)
        });
        if need_anim {
            return true;
        }
        (keep_first..first).chain(last..keep_last).any(|row| !self.static_asked.contains(&self.cards[row].id))
    }

    fn earliest_due(&self) -> Option<Instant> {
        self.cells.values().map(|c| c.due).min()
    }

    fn turn_due(&mut self, now: Instant, horizon: Instant) {
        if self.cells.is_empty() {
            return;
        }
        let mut turned = Vec::new();
        for (id, cell) in &mut self.cells {
            if cell.due > horizon {
                continue;
            }
            cell.frame = (cell.frame + 1) % cell.frames.len();
            let (image, delay) = cell.frames[cell.frame].clone();
            cell.due = now + Duration::from_millis(u64::from(delay)).max(MIN_CELL_TICK);
            turned.push((*id, image));
        }
        for (id, image) in turned {
            for (row, card) in self.cards.iter().enumerate() {
                if card.id == id
                    && let Some(mut item) = self.model.row_data(row)
                {
                    item.image = image.clone();
                    self.model.set_row_data(row, item);
                }
            }
        }
    }

    /// A cell's preview: shown, and played when it is animated, in view, and within budget.
    fn picture_arrived(&mut self, picture: Decoded, image: Image, paused: bool) -> bool {
        if picture.generation != self.picture_generation {
            return false;
        }
        if self.lazy && !self.static_asked.contains(&picture.id) {
            return false;
        }
        if !self.cards.iter().any(|c| c.id == picture.id) {
            return false;
        }
        if !picture.animated_source {
            self.non_animated.insert(picture.id);
        }
        let mut armed = false;
        // An animated preview of a cell in view plays, as the original's do,
        // capped at MAX_GRID_ANIMATION_BYTES across all active cells.
        if !picture.frames.is_empty() {
            if paused {
                self.animations_asked.remove(&picture.id);
            } else if self.animations_asked.contains(&picture.id) {
                let cell_bytes = decoded_frame_bytes(&picture);
                let used_bytes: usize =
                    self.cells.iter().filter(|(id, _)| **id != picture.id).map(|(_, c)| c.bytes).sum();
                if fits_grid_animation_budget(used_bytes, cell_bytes) {
                    let frames: Vec<(Image, u32)> = std::iter::once((image.clone(), picture.delay))
                        .chain(picture.frames.into_iter().map(|(buf, delay)| (Image::from_rgb8(buf), delay)))
                        .collect();
                    let due =
                        Instant::now() + Duration::from_millis(u64::from(picture.delay)).max(MIN_CELL_TICK);
                    self.cells.insert(picture.id, Cell { frames, frame: 0, due, bytes: cell_bytes });
                    armed = true;
                }
            }
        } else if self.cells.contains_key(&picture.id) {
            // An earlier static decode arrived after animation already started.
            return false;
        }
        for (row, card) in self.cards.iter().enumerate() {
            if card.id == picture.id
                && let Some(mut item) = self.model.row_data(row)
            {
                item.image = image.clone();
                item.loaded = true;
                self.model.set_row_data(row, item);
            }
        }
        armed
    }
}

impl App {
    /// Whether grid and side-panel preview animations should pause (covered by an
    /// overlay or window minimized/hidden).
    pub(super) fn animations_paused(&self) -> bool {
        self.ui().is_none_or(|ui| {
            ui.get_settings_open()
                || ui.get_monitors_open()
                || ui.get_device_editor_open()
                || ui.get_dialog() != 0
                || ui.window().is_minimized()
                || !ui.window().is_visible()
        })
    }

    /// Pause and evict or resume grid and side-panel preview animations according
    /// to overlay and window visibility state.
    pub(super) fn sync_animations(&mut self) {
        if self.animations_paused() {
            let sel_loaded = self.ui().is_some_and(|ui| ui.get_sel_loaded());
            let evicted_grid = self.grid.evict_animations(&self.previews);
            let evicted_details = self.details.evict_frames(&self.previews, sel_loaded);
            self.stop_animations();
            if evicted_grid || evicted_details {
                trim_heap();
            }
        } else {
            if self.grid.needs_visible_sync() {
                self.grid.sync_visible(&self.previews, false);
            }
            self.resume_details_animation();
            self.arm_animations();
        }
    }

    /// Schedule the single coalesced animation timer across grid cells and the side panel.
    pub(super) fn arm_animations(&mut self) {
        if self.animations_paused() {
            self.stop_animations();
            return;
        }
        let grid_due = self.grid.earliest_due();
        let details_due = self.details.earliest_due();
        let Some(earliest) = grid_due.into_iter().chain(details_due).min() else {
            self.stop_animations();
            return;
        };
        if self.anim_timer.running() && self.anim_next_due.is_some_and(|due| due <= earliest) {
            return;
        }
        let now = Instant::now();
        let Some(wait) = next_anim_delay(grid_due, details_due, now) else {
            self.stop_animations();
            return;
        };
        self.anim_next_due = Some(now + wait);
        self.anim_timer.start(TimerMode::SingleShot, wait, || {
            slot::try_with(App::turn_animations);
        });
    }

    fn stop_animations(&mut self) {
        self.anim_timer.stop();
        self.anim_next_due = None;
    }

    fn turn_animations(&mut self) {
        self.anim_next_due = None;
        if self.animations_paused() {
            self.sync_animations();
            return;
        }
        let now = Instant::now();
        let horizon = now + COALESCE_WINDOW;
        self.grid.turn_due(now, horizon);
        if let Some(image) = self.details.turn_if_due(now, horizon, MIN_ANIM_TICK)
            && let Some(ui) = self.ui()
        {
            ui.set_sel_image(image);
        }
        self.arm_animations();
    }

    /// A tile as the grid shows it: the card and the marks the catalogue
    /// and the picking give it.
    fn item_of(&self, card: &Card) -> Item {
        let (state, state_text) = self.tile_state(self.dir_of(card).as_deref());
        Item {
            title: card.title.as_str().into(),
            image: Image::default(),
            loaded: false,
            kind: card.kind.as_str().into(),
            approved: has_tag(&card.tags, "Approved"),
            subscribed: self.browse.online() && self.catalog.is_subscribed(card.id),
            favorite: self.catalog.is_favorite(card.id),
            progress: self.catalog.progress(card.id),
            picked: self.grid.picked.contains(&card.id),
            state,
            state_text: state_text.into(),
        }
    }

    /// A new list in the grid. The selection stays with its card when the
    /// card is still in it.
    pub(super) fn set_cards(&mut self, cards: Vec<Card>) {
        let keep = self.grid.selected_id();
        let had_data = !self.grid.cells.is_empty() || !self.grid.cards.is_empty();
        self.grid.cards = cards;
        self.grid.picture_generation = self.previews.next_generation();
        self.grid.decoded_size = tile_size(self.grid.icon_size);
        self.grid.cells.clear();
        self.grid.animations_asked.clear();
        self.grid.static_asked.clear();
        self.grid.non_animated.clear();
        self.arm_animations();
        let items: Vec<Item> = self.grid.cards.iter().map(|c| self.item_of(c)).collect();
        self.grid.model.set_vec(items);
        if had_data {
            trim_heap();
        }
        let len = self.grid.cards.len();
        if self.grid.visible.0 >= len || self.grid.visible.1 <= self.grid.visible.0 {
            self.grid.visible = (0, len.min(40));
        } else {
            self.grid.visible.1 = self.grid.visible.1.min(len);
        }
        let paused = self.animations_paused();
        self.grid.sync_visible(&self.previews, paused);
        self.arm_animations();
        let selected = keep.and_then(|id| self.grid.cards.iter().position(|c| c.id == id));
        let same = selected.is_some();
        self.grid.selected = selected;
        self.show_selection(same);
    }

    /// Append a newly arrived Explore row without discarding or re-decoding
    /// earlier rows. Returns the starting index in `grid.cards` / `items`.
    pub(super) fn append_cards(&mut self, cards: Vec<Card>, animate_limit: usize) -> usize {
        let first = self.grid.cards.len();
        let size = tile_size(self.grid.icon_size);
        let generation = self.grid.picture_generation;
        let paused = self.animations_paused();
        for (offset, card) in cards.into_iter().enumerate() {
            let mut item = self.item_of(&card);
            // Reuse an already-decoded image if this wallpaper appeared in an earlier row.
            if let Some(prev) = self.grid.cards[..first].iter().position(|c| c.id == card.id)
                && let Some(existing) = self.grid.model.row_data(prev)
                && existing.loaded
            {
                item.image = existing.image;
                item.loaded = true;
            }
            let want_animate = !paused && offset < animate_limit;
            let need_request = if want_animate {
                !(self.grid.non_animated.contains(&card.id) && self.grid.static_asked.contains(&card.id))
                    && self.grid.animations_asked.insert(card.id)
            } else {
                !self.grid.static_asked.contains(&card.id)
            };
            if need_request {
                self.grid.static_asked.insert(card.id);
                if let Some(source) = card.picture.source() {
                    self.previews.request(Job {
                        id: card.id,
                        source,
                        size,
                        generation,
                        large: false,
                        animate: want_animate,
                    });
                }
            }
            self.grid.model.push(item);
            self.grid.cards.push(card);
        }
        first
    }

    /// A preview decoded: the side panel's, the playlist's or a cell's.
    pub(super) fn picture_arrived(&mut self, picture: Decoded) {
        let image = Image::from_rgb8(picture.buffer.clone());
        if picture.large {
            self.large_preview_arrived(picture, image);
        } else if picture.generation == 0 {
            // The playlist strip's thumbnails are asked for with generation 0.
            self.playlist_thumbnail(picture.id, image);
        } else {
            let paused = self.animations_paused();
            if self.grid.picture_arrived(picture, image, paused) {
                self.arm_animations();
            }
        }
    }

    /// The rows of the grid in view changed (it was scrolled or resized).
    pub(super) fn visible_changed(&mut self, first: usize, last: usize) {
        self.grid.visible = (first, last.min(self.grid.cards.len()));
        let paused = self.animations_paused();
        self.grid.sync_visible(&self.previews, paused);
        self.arm_animations();
    }

    /// Bring the marks of every cell (subscribed, on the desktop, progress) up to date.
    pub(super) fn refresh_marks(&mut self) {
        for (row, card) in self.grid.cards.iter().enumerate() {
            let Some(mut item) = self.grid.model.row_data(row) else {
                continue;
            };
            let fresh = self.item_of(card);
            if item.subscribed != fresh.subscribed
                || item.progress != fresh.progress
                || item.favorite != fresh.favorite
                || item.picked != fresh.picked
                || item.state != fresh.state
                || item.state_text != fresh.state_text
            {
                item.subscribed = fresh.subscribed;
                item.progress = fresh.progress;
                item.favorite = fresh.favorite;
                item.picked = fresh.picked;
                item.state = fresh.state;
                item.state_text = fresh.state_text;
                self.grid.model.set_row_data(row, item);
            }
        }
        self.show_selection(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tile_size_matches_icon_size_setting() {
        assert_eq!(tile_size(0), 148);
        assert_eq!(tile_size(1), 200);
        assert_eq!(tile_size(2), 260);
        assert!(needs_sharper_decode(148, 260));
        assert!(!needs_sharper_decode(260, 148));
        assert!(!needs_sharper_decode(200, 200));
    }

    #[test]
    fn lazy_window_keeps_visible_plus_clamped_half_viewport() {
        assert_eq!(window_ranges((60, 90), 200, true), ((60, 90), (45, 105)));
        assert_eq!(window_ranges((0, 12), 200, true), ((0, 12), (0, 22)));
        assert_eq!(window_ranges((50, 110), 200, true), ((50, 110), (30, 130)));
        assert_eq!(window_ranges((180, 200), 200, true), ((180, 200), (170, 200)));
        // Non-lazy (Explore) keeps all rows loaded.
        assert_eq!(window_ranges((0, 20), 140, false), ((0, 40), (0, 140)));
    }

    #[test]
    fn next_anim_delay_respects_grid_15fps_and_details_20fps_floors() {
        let now = Instant::now();
        assert_eq!(next_anim_delay(None, None, now), None);
        // Grid-only animations floor at MIN_CELL_TICK (66ms / 15 FPS).
        assert_eq!(next_anim_delay(Some(now + Duration::from_millis(10)), None, now), Some(MIN_CELL_TICK));
        assert_eq!(
            next_anim_delay(Some(now + Duration::from_millis(120)), None, now),
            Some(Duration::from_millis(120))
        );
        // Side-panel animations floor at MIN_ANIM_TICK (50ms / 20 FPS).
        assert_eq!(next_anim_delay(None, Some(now + Duration::from_millis(10)), now), Some(MIN_ANIM_TICK));
        // Coalesced: picks the earliest of grid and details.
        assert_eq!(
            next_anim_delay(
                Some(now + Duration::from_millis(150)),
                Some(now + Duration::from_millis(80)),
                now
            ),
            Some(Duration::from_millis(80))
        );
    }

    #[test]
    fn grid_animation_budget_caps_total_bytes() {
        assert!(fits_grid_animation_budget(0, MAX_GRID_ANIMATION_BYTES));
        assert!(!fits_grid_animation_budget(MAX_GRID_ANIMATION_BYTES, 1));
        assert!(fits_grid_animation_budget(11 << 20, 512 << 10));
        assert!(!fits_grid_animation_budget(12 << 20, 512 << 10));
    }
}
