use crate::cache::Pool;
#[path = "cull_tone.rs"]
mod cull_tone;
use anyhow::Result;
use eframe::egui::{self, Color32, Key, Pos2, Rect, Stroke, TextureHandle, TextureOptions, Vec2};
#[cfg(test)]
use fastcull::xmp;
use fastcull::{
    arw::ArwInfo,
    imaging::Level,
    session::Session,
    state,
    xmp::{Updates, Values},
};
use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    sync::Arc,
    time::Instant,
};

const RED: Color32 = Color32::from_rgb(201, 79, 79);
const ROTATION_PENDING: &str = "正在读取 Lightroom 的裁切和旋转信息，请稍后再试。";
const COLORS: [(&str, Color32); 5] = [
    ("Red", Color32::from_rgb(206, 75, 66)),
    ("Yellow", Color32::from_rgb(226, 185, 55)),
    ("Green", Color32::from_rgb(119, 171, 79)),
    ("Blue", Color32::from_rgb(90, 121, 165)),
    ("Purple", Color32::from_rgb(162, 127, 165)),
];

struct Texture {
    handle: TextureHandle,
    packed_source: Option<[usize; 2]>,
    bytes: usize,
    used: u64,
}
struct TextureCache {
    pinned: Option<usize>,
    items: HashMap<usize, Texture>,
    budget: usize,
    limit: usize,
    clock: u64,
}
impl TextureCache {
    fn new(budget: usize, limit: usize) -> Self {
        Self {
            pinned: None,
            items: HashMap::new(),
            budget,
            limit,
            clock: 0,
        }
    }
    fn get(&mut self, i: usize) -> Option<TextureHandle> {
        self.clock += 1;
        let t = self.items.get_mut(&i)?;
        t.used = self.clock;
        Some(t.handle.clone())
    }
    fn insert(&mut self, i: usize, t: TextureHandle, protected: usize) {
        self.insert_with_priority(i, t, protected, false);
    }
    fn insert_near(&mut self, i: usize, t: TextureHandle, protected: usize) {
        self.insert_with_priority(i, t, protected, true);
    }
    fn insert_with_priority(&mut self, i: usize, t: TextureHandle, protected: usize, near: bool) {
        self.clock += 1;
        let bytes = t.size()[0] * t.size()[1] * 4;
        self.items.insert(
            i,
            Texture {
                handle: t,
                packed_source: None,
                bytes,
                used: self.clock,
            },
        );
        while self.items.len() > self.limit
            || self.items.values().map(|t| t.bytes).sum::<usize>() > self.budget
        {
            let victim = self
                .items
                .iter()
                .filter(|(k, _)| **k != protected && Some(**k) != self.pinned)
                .max_by_key(|(k, t)| {
                    (
                        if near { k.abs_diff(protected) } else { 0 },
                        u64::MAX - t.used,
                    )
                })
                .map(|(k, _)| *k);
            if let Some(k) = victim {
                self.items.remove(&k);
            } else {
                break;
            }
        }
    }
}
#[derive(Default)]
struct Photo {
    develop_loaded: bool,
    crop_edited: bool,
    orientation_edited: bool,
    rating_edited: bool,
    full_size: Option<Vec2>,
    exposure_base: Option<i32>,
    exposure_delta: f64,
    local_tone: crate::exposure::ToneEdits,
    balance_edited: bool,
    info: Option<ArwInfo>,
    values: Values,
    loaded: bool,
    image_errors: HashMap<Level, String>,
    metadata_error: Option<String>,
    capture_indexed: bool,
    capture_error: Option<String>,
    fit_edge_loaded: u32,
    ms: f64,
}
impl Photo {
    fn filter_row<'a>(&'a self, path: &'a std::path::Path) -> fastcull::filtering::Row<'a> {
        fastcull::filtering::Row {
            path,
            values: &self.values,
            capture: self.info.as_ref().map(|info| &info.capture),
            indexed: self.capture_indexed || self.info.is_some(),
        }
    }
    fn apply_raw_saved(&mut self, values: Values, updates: Updates) {
        self.local_tone.record(&updates);
        if updates.exposure.is_some() {
            self.values.exposure = values.exposure;
            self.exposure_base = values.exposure;
            self.exposure_delta = 0.;
        }
        if updates.rating.is_some() {
            self.values.rating = values.rating;
        }
        if updates.white_balance.is_some() {
            self.balance_edited = true;
            self.values.white_balance = values.white_balance;
        }
        if updates.crop.is_some() {
            self.values.crop = values.crop;
            self.crop_edited = true;
        }
        if updates.orientation.is_some() {
            self.values.orientation = values.orientation;
            self.orientation_edited = true;
        }
        for control in fastcull::xmp::BasicControl::ALL {
            if updates.basic.get(control).is_some() {
                self.values.basic.set(control, values.basic.get(control));
            }
        }
        self.develop_loaded = true;
    }
    fn apply_develop_baseline(&mut self, baseline: crate::exposure::Baseline) {
        if self.local_tone.highlights.is_none() && baseline.highlights.is_some() {
            self.values.basic.highlights = baseline.highlights;
        }
        if self.local_tone.shadows.is_none() && baseline.shadows.is_some() {
            self.values.basic.shadows = baseline.shadows;
        }
        if !self.balance_edited
            && let Some(wb) = baseline.white_balance
        {
            self.values.white_balance = Some(wb.into());
        }
        if self.exposure_base.is_none() {
            self.exposure_base = baseline.exposure;
            if let Some(e) = baseline.exposure {
                self.values.exposure = Some(e);
            }
        }
        if !self.crop_edited
            && let Some(crop) = baseline.crop
        {
            self.values.crop = Some(crop);
        }
        if !self.orientation_edited
            && let Some(o) = baseline.orientation
        {
            self.values.orientation = Some(o);
        }
        self.develop_loaded = true;
    }
    fn orientation(&self) -> u16 {
        self.values
            .orientation
            .unwrap_or_else(|| self.info.as_ref().map_or(1, |i| i.orientation))
    }
}
struct PreviewDraw {
    renderer: Arc<crate::exposure_preview::Preview>,
    display: crate::raw_preview::DisplayState,
    #[cfg(any(windows, target_os = "macos"))]
    linear: Option<Arc<crate::raw_preview::LinearTexture>>,
}
pub struct App {
    settings: crate::settings::Settings,
    viewed: std::collections::HashSet<usize>,
    pending_focus: Option<usize>,
    focus_overlay: crate::focus_overlay::Overlay,
    raw_windows: Arc<crate::raw_window::Windows>,
    raw_parent_lock: crate::focus::ParentLock,
    raw_smoke_started: bool,
    raw_smoke_at: Option<Instant>,
    raw_prewarmed: bool,
    raw_device_started: bool,
    raw_candidate: Option<usize>,
    raw_prewarm_at: Option<Instant>,
    crop_editor: Option<crate::crop_ui::Editor>,
    crop_requested: bool,
    baselines: crate::exposure::Baselines,
    exposure_preview: Option<Arc<crate::exposure_preview::Preview>>,
    #[cfg(any(windows, target_os = "macos"))]
    scenes: crate::cull_raw::Scenes,
    compare: Option<Compare>,
    compare_sizes: [Vec2; 2],
    compare_ppp: f32,
    close_dialog: bool,
    allow_close: bool,
    paths: Arc<Vec<PathBuf>>,
    photos: Vec<Photo>,
    pool: Pool,
    full: TextureCache,
    fit: TextureCache,
    fit_edge: u32,
    thumbs: TextureCache,
    fast_thumbs: TextureCache,
    current: usize,
    // Facets need the folder's photos before each field applies its own filter.
    folder_scope: Vec<usize>,
    visible: Vec<usize>,
    filters: fastcull::filtering::Filters,
    filter_editor: crate::filter_ui::Editor,
    folder_editor: crate::folder_ui::Editor,
    mover: Option<crate::move_jobs::Mover>,
    close_after_moves: Option<CloseChoice>,
    photo_job: Option<crate::photo_jobs::Job>,
    pending_deletions: BTreeSet<usize>,
    photo_status: String,
    filter_dirty: bool,
    grid: bool,
    zoom: bool,
    // Fraction of the oriented image dimensions, independent of resolution/DPI.
    pan: Vec2,
    // Photo indices stay stable when files move; retain image-relative loupe anchors.
    loupe_positions: std::collections::HashMap<usize, Vec2>,
    canvas_size: Vec2,
    error: Option<String>,
    started: Instant,
    first_draw: bool,
    grid_scroll: bool,
    grid_columns: usize,
    smoke: Option<Smoke>,
    prefetched: std::collections::HashSet<(usize, Level)>,
    direction: isize,
    film_wheel: f32,
    stress_remaining: usize,
    session: Option<Arc<Session>>,
    first_frame: bool,
    navigation_at: Instant,
    startup_focus: crate::focus::StartupFocus,
    zoom_started: Option<Instant>,
}
#[derive(Clone, Copy, Default)]
struct View {
    zoom: f32,
    pan: Vec2,
}
struct Compare {
    indices: [usize; 2],
    views: [View; 2],
    active: usize,
    linked: bool,
}
impl Compare {
    fn scale(&mut self, side: usize, target: f32, fit: [f32; 2]) {
        if target <= 0. {
            self.views[side].zoom = 0.;
            if self.linked {
                self.views[1 - side].zoom = 0.;
            }
            return;
        }
        let effective = self.views.map(|v| v.zoom);
        let effective = std::array::from_fn::<_, 2, _>(|i| {
            if effective[i] > 0. {
                effective[i]
            } else {
                fit[i].clamp(0.02, 8.)
            }
        });
        let mut lower: f32 = 0.;
        let mut upper: f32 = f32::INFINITY;
        for (i, scale) in effective.iter().enumerate() {
            if i == side || self.linked {
                lower = lower.max(0.02 / scale);
                upper = upper.min(8. / scale);
            }
        }
        let ratio = (target / effective[side]).clamp(lower, upper);
        for (i, scale) in effective.iter().enumerate() {
            if i == side || self.linked {
                // Pan is an image-relative anchor, so scaling must not replace it.
                self.views[i].zoom = scale * ratio;
            }
        }
    }
    fn translate(&mut self, side: usize, delta: Vec2, limits: [Vec2; 2]) {
        let mut lower = Vec2::splat(f32::NEG_INFINITY);
        let mut upper = Vec2::splat(f32::INFINITY);
        for (i, limit) in limits.iter().enumerate() {
            if i == side || self.linked {
                // Stop BOTH at the first edge. Independent clamping would lose alignment.
                lower = lower.max((-*limit - self.views[i].pan).min(Vec2::ZERO));
                upper = upper.min((*limit - self.views[i].pan).max(Vec2::ZERO));
            }
        }
        let delta = delta.max(lower).min(upper);
        for (i, v) in self.views.iter_mut().enumerate() {
            if i == side || self.linked {
                v.pan += delta;
            }
        }
    }
}
struct Smoke {
    dir: PathBuf,
    step: usize,
    waiting: bool,
    last: Instant,
    prepared: bool,
    cached_zoom_tested: bool,
    relative_link_tested: bool,
}
fn clockwise(o: u16) -> u16 {
    match o {
        1 => 6,
        2 => 7,
        3 => 8,
        4 => 5,
        5 => 2,
        6 => 3,
        7 => 4,
        8 => 1,
        _ => 1,
    }
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, paths: Vec<PathBuf>) -> Self {
        Self::new_session(cc, paths, None)
    }
    fn new_session(
        cc: &eframe::CreationContext<'_>,
        paths: Vec<PathBuf>,
        session: Option<Arc<Session>>,
    ) -> Self {
        configure(&cc.egui_ctx);
        Self::from_context(
            &cc.egui_ctx,
            crate::graphics::exposure_preview(cc),
            paths,
            session,
        )
    }
    fn from_context(
        ctx: &egui::Context,
        exposure_preview: Option<Arc<crate::exposure_preview::Preview>>,
        paths: Vec<PathBuf>,
        session: Option<Arc<Session>>,
    ) -> Self {
        let app_started = Instant::now();
        log::info!("startup app-builder begin");
        log::info!(
            "startup font-config elapsed_ms={:.1}",
            app_started.elapsed().as_secs_f64() * 1000.
        );
        let paths = Arc::new(paths);
        let baselines = crate::exposure::Baselines::new(
            session.as_ref().and_then(|s| s.exposure_file()),
            ctx.clone(),
        );
        let pool = Pool::new(paths.clone(), ctx.clone(), session.clone());
        log::info!(
            "startup worker-pool elapsed_ms={:.1}",
            app_started.elapsed().as_secs_f64() * 1000.
        );
        let count = paths.len();
        let mut folder_editor = crate::folder_ui::Editor::new(&paths, session.as_ref());
        let test_tree = std::env::var_os("FASTCULL_SMOKE_DIR").is_some()
            && std::env::var_os("FASTCULL_TREE_SMOKE").is_some();
        folder_editor.open = test_tree;
        let smoke = std::env::var_os("FASTCULL_SMOKE_DIR").map(|d| Smoke {
            dir: PathBuf::from(d),
            step: 0,
            waiting: false,
            last: Instant::now(),
            prepared: false,
            cached_zoom_tested: false,
            relative_link_tested: false,
        });
        let stress_remaining = if std::env::var_os("FASTCULL_STRESS").is_some() {
            180
        } else {
            0
        };
        Self {
            folder_editor,
            settings: crate::settings::Settings::load(),
            viewed: Default::default(),
            pending_focus: None,
            focus_overlay: Default::default(),
            raw_windows: crate::raw_window::Windows::new(session.clone()),
            raw_parent_lock: Default::default(),
            raw_smoke_started: false,
            raw_smoke_at: None,
            raw_prewarmed: false,
            raw_device_started: false,
            raw_candidate: None,
            raw_prewarm_at: None,
            crop_editor: None,
            crop_requested: false,
            mover: None,
            close_after_moves: None,
            photo_job: None,
            pending_deletions: BTreeSet::new(),
            photo_status: String::new(),
            baselines,
            exposure_preview,
            #[cfg(any(windows, target_os = "macos"))]
            scenes: Default::default(),
            compare: None,
            compare_sizes: [Vec2::ZERO; 2],
            compare_ppp: 1.,
            close_dialog: false,
            allow_close: false,
            paths,
            photos: (0..count)
                .map(|i| Photo {
                    values: session
                        .as_ref()
                        .map_or_else(Values::default, |s| s.initial_values(i)),
                    ..Default::default()
                })
                .collect(),
            pool,
            full: TextureCache::new(300 * 1024 * 1024, 4),
            fit: TextureCache::new(96 * 1024 * 1024, 8),
            fit_edge: 2560,
            thumbs: TextureCache::new(64 * 1024 * 1024, 4096),
            // Camera thumbnails are ~76 KB each; this only ever needs to cover
            // the cells on screen until the 200 px previews arrive.
            fast_thumbs: TextureCache::new(8 * 1024 * 1024, 1024),
            current: 0,
            folder_scope: (0..count).collect(),
            visible: (0..count).collect(),
            filters: Default::default(),
            filter_editor: if test_tree {
                Default::default()
            } else {
                crate::filter_ui::Editor::opened()
            },
            filter_dirty: false,
            grid: false,
            zoom: false,
            pan: Vec2::ZERO,
            loupe_positions: Default::default(),
            canvas_size: Vec2::ZERO,
            error: None,
            started: Instant::now(),
            first_draw: false,
            grid_scroll: false,
            grid_columns: 6,
            smoke,
            prefetched: Default::default(),
            direction: 1,
            film_wheel: 0.,
            stress_remaining,
            session,
            first_frame: false,
            navigation_at: Instant::now(),
            startup_focus: crate::focus::StartupFocus::new(),
            zoom_started: None,
        }
    }
    fn enable_bridge_moves(&mut self, ctx: &egui::Context, directory: PathBuf) {
        self.folder_editor.direct = true;
        self.mover = Some(crate::move_jobs::Mover::new(
            self.pool.locations(),
            ctx.clone(),
            directory,
        ));
    }
    fn moving(&self, index: usize) -> bool {
        self.mover
            .as_ref()
            .is_some_and(|m| m.pending.contains(&index))
    }
    fn submit_moves(&mut self) {
        let requests = self.folder_editor.take_requests();
        let has_requests = !requests.is_empty();
        for request in requests {
            let result = (|| -> Result<()> {
                anyhow::ensure!(self.close_after_moves.is_none(), "已请求完成移动后关闭");
                anyhow::ensure!(self.photo_job.is_none(), "请先完成当前照片操作");
                let mover = self
                    .mover
                    .as_mut()
                    .ok_or_else(|| anyhow::anyhow!("实际移动仅用于 Bridge 或独立模式"))?;
                anyhow::ensure!(
                    request.indices.iter().all(|i| !mover.pending.contains(i)),
                    "所选照片已在移动队列中"
                );
                let items =
                    fastcull::relocating::prepare(&self.paths, &request.indices, &request.target)?;
                mover.enqueue(items)?;
                Ok(())
            })();
            match result {
                Ok(()) => {
                    self.folder_editor.last_target = Some(request.target);
                    self.folder_editor.photos.clear();
                    self.error = None;
                    if request.advance && request.indices.contains(&self.current) {
                        let position = self
                            .visible
                            .iter()
                            .position(|&i| i == self.current)
                            .unwrap_or(0);
                        let next = self
                            .visible
                            .iter()
                            .skip(position + 1)
                            .chain(self.visible.iter().take(position))
                            .find(|&&i| {
                                !self.moving(i)
                                    && self
                                        .compare
                                        .as_ref()
                                        .is_none_or(|c| c.indices[1 - c.active] != i)
                            })
                            .copied();
                        if let Some(i) = next {
                            self.go(i);
                            self.folder_editor
                                .select(i, &self.visible, egui::Modifiers::NONE);
                        }
                    }
                }
                Err(e) => {
                    self.error = Some(format!("无法移动：{e:#}"));
                }
            }
        }
        if let Some(mover) = &self.mover {
            self.folder_editor.move_busy = mover.pending.len();
            if has_requests {
                self.folder_editor.queued.clone_from(&mover.pending);
            }
        }
    }
    fn receive_moves(&mut self, ctx: &egui::Context) {
        let mut changed_paths = Vec::new();
        let events = self.mover.as_mut().map(|m| m.take()).unwrap_or_default();
        let has_events = !events.is_empty();
        for event in events {
            match event {
                crate::move_jobs::Event::Photo { index, path } => {
                    Arc::make_mut(&mut self.paths)[index] = path.clone();
                    changed_paths.push((index, path));
                    self.filter_dirty = true;
                }
                crate::move_jobs::Event::Finished { error: Some(e), .. } => {
                    log::error!("Bridge move: {e}");
                    self.error = Some(format!("移动未全部完成：{e}"));
                    self.close_after_moves = None;
                }
                _ => {}
            }
        }
        self.folder_editor.relocated(changed_paths);
        if let Some(mover) = &self.mover {
            self.folder_editor.move_busy = mover.pending.len();
            if has_events {
                self.folder_editor.queued.clone_from(&mover.pending);
            }
            self.folder_editor.move_status.clone_from(&mover.status);
        }
        if self.mover.as_ref().is_none_or(|m| m.jobs == 0)
            && let Some(choice) = self.close_after_moves.take()
        {
            self.finish_close(ctx, choice);
        }
    }
    fn go(&mut self, i: usize) {
        if self.crop_editor.is_some() {
            return;
        }
        self.crop_requested = false;
        if !self.visible.contains(&i) {
            return;
        }
        let i = i.min(self.paths.len() - 1);
        if i == self.current {
            return;
        }
        if let Some(c) = &self.compare
            && c.indices[1 - c.active] == i
        {
            self.activate_compare(1 - c.active);
            return;
        }
        if let Some(c) = &mut self.compare {
            if self.settings.focus_on_unviewed && c.views[c.active].zoom > 0. {
                self.loupe_positions
                    .insert(self.current, c.views[c.active].pan);
                if let Some(pan) = self.loupe_positions.get(&i) {
                    c.views[c.active].pan = *pan;
                }
            }
            c.indices[c.active] = i;
        }
        if i != self.current {
            if !self.grid {
                self.viewed.insert(self.current);
            }
            let at_100 = self
                .compare
                .as_ref()
                .map_or(self.zoom, |c| (c.views[c.active].zoom - 1.).abs() < 0.0001);
            self.pending_focus = (self.settings.focus_on_unviewed
                && at_100
                && !self.grid
                && !self.viewed.contains(&i)
                && !self.loupe_positions.contains_key(&i))
            .then_some(i);
            if self.compare.is_none() && self.zoom {
                self.loupe_positions.insert(self.current, self.pan);
                if let Some(pan) = self.loupe_positions.get(&i) {
                    self.pan = *pan;
                }
            }
            self.direction = if i > self.current { 1 } else { -1 };
            self.current = i;
            self.navigation_at = Instant::now();
            self.pool.navigate(i);
            self.prefetched.clear();
            if !self.zoom {
                self.pan = Vec2::ZERO;
            }
            self.grid_scroll = true;
            self.zoom_started = self.zoom.then(Instant::now);
        }
    }
    fn navigation_target(&self, d: isize) -> Option<usize> {
        let step = |i, delta| fastcull::filtering::step_visible(&self.visible, i, delta);
        let mut target = step(self.current, d)?;
        if let Some(c) = &self.compare
            && target == c.indices[1 - c.active]
        {
            // A clamped step at an edge must not select the reference.
            let beyond = step(target, d.signum())?;
            if beyond == target {
                return None;
            }
            target = beyond;
        }
        (target != self.current).then_some(target)
    }
    fn navigate_to(&mut self, target: usize) {
        self.folder_editor
            .select(target, &self.visible, egui::Modifiers::NONE);
        self.go(target);
    }
    fn next(&mut self, d: isize) {
        if let Some(target) = self.navigation_target(d) {
            self.navigate_to(target);
        }
    }
    fn enter_grid(&mut self) {
        self.crop_requested = false;
        self.compare = None;
        self.pending_focus = None;
        self.grid = true;
        self.grid_scroll = true;
    }
    fn refilter(&mut self) {
        self.filter_editor.invalidate();
        self.folder_scope.clear();
        let mut visible = Vec::new();
        for (i, photo) in self.photos.iter().enumerate() {
            if !self.folder_editor.allows(i) {
                continue;
            }
            self.folder_scope.push(i);
            if self
                .filters
                .matches(&photo.filter_row(&self.paths[i]), None)
            {
                visible.push(i);
            }
        }
        let changed = visible != self.visible;
        self.visible = visible;
        if self
            .compare
            .as_ref()
            .is_some_and(|c| c.indices.iter().any(|i| !self.visible.contains(i)))
        {
            self.compare = None;
        }
        if let Some(i) = fastcull::filtering::reconcile_visible(&self.visible, self.current) {
            self.go(i);
        }
        self.filter_dirty = false;
        self.grid_scroll |= changed;
    }
    fn set_zoom(&mut self, zoom: bool) {
        self.pending_focus = None;
        if let Some(c) = &self.compare {
            self.zoom_compare(c.active, if zoom { 1. } else { 0. });
        }
        self.zoom = zoom;
        self.pan = Vec2::ZERO;
        self.zoom_started = zoom.then(Instant::now);
        if zoom {
            log::info!(
                "100% requested image={} cached={}",
                self.current,
                self.has_detail(self.current)
            );
        }
    }
    fn save(&mut self, u: Updates) {
        if self.visible.is_empty() || !self.photos[self.current].loaded || self.moving(self.current)
        {
            return;
        }
        let saved_updates = u.clone();
        #[cfg(any(windows, target_os = "macos"))]
        let editing_scene =
            (u.exposure.is_some() || !u.basic.empty()) && self.scenes.get(self.current).is_some();
        #[cfg(any(windows, target_os = "macos"))]
        let scene = self
            .scenes
            .before_save(self.current, &self.paths[self.current], &u);
        #[cfg(any(windows, target_os = "macos"))]
        if editing_scene && scene.is_none() {
            // Re-read the baseline if an external editor saved during the click.
            self.retry_current();
            self.error = Some("原片或 XMP 已更改，本次快调未保存。重新加载后请再调整。".into());
            return;
        }
        match self.pool.write_xmp(self.current, &u) {
            Ok(_) => {
                #[cfg(any(windows, target_os = "macos"))]
                if let Some(scene) = scene {
                    scene.saved_metadata(&self.paths[self.current], &u);
                }
                let photo = &mut self.photos[self.current];
                photo.crop_edited |= u.crop.is_some();
                photo.orientation_edited |= u.orientation.is_some();
                photo.local_tone.record(&u);
                let v = &mut photo.values;
                if let Some(r) = u.rating {
                    v.rating = Some(r);
                    photo.rating_edited = true;
                }
                if let Some(l) = u.label {
                    v.label = Some(l);
                }
                if let Some(f) = u.flag {
                    v.flag = Some(f);
                }
                if let Some(o) = u.orientation {
                    v.orientation = Some(o);
                }
                v.exposure = u.exposure.or(v.exposure);
                v.basic.highlights = u.basic.highlights.or(v.basic.highlights);
                v.basic.shadows = u.basic.shadows.or(v.basic.shadows);
                if let Some(crop) = u.crop {
                    v.crop = Some(crop);
                }
                self.error = None;
                self.filter_dirty = true;
                if let Some(session) = &self.session
                    && let Err(e) = session.record(self.current, &saved_updates)
                {
                    self.error = Some(format!(
                        "旁车已保存，但会话同步记录保存失败：{e:#}。请重试保存，详情见日志。"
                    ));
                    log::error!("session record: {e:#}");
                }
            }
            Err(e) => {
                let msg = format!("无法保存 {}：{e:#}", self.paths[self.current].display());
                log::error!("{msg}");
                self.error = Some(msg);
            }
        }
    }
    fn rating(&mut self, r: u8) {
        self.photo_status.clear();
        self.save(Updates {
            rating: Some(r),
            ..Default::default()
        });
    }
    fn rate_selected(&mut self, ctx: &egui::Context, rating: u8) {
        let indices = self
            .folder_editor
            .visible_selection(self.current, &self.visible);
        if indices.is_empty() || self.photo_job.is_some() {
            return;
        }
        if indices.iter().any(|&i| self.moving(i)) {
            self.error = Some("等待所选照片移动完成后再修改星级".into());
            return;
        }
        if indices == [self.current] && self.photos[self.current].loaded {
            self.rating(rating);
            return;
        }
        let job = crate::photo_jobs::rate(
            ctx,
            indices,
            rating,
            self.pool.locations(),
            self.session.clone(),
        );
        self.start_photo_job(job);
    }
    fn start_photo_job(&mut self, job: std::io::Result<crate::photo_jobs::Job>) {
        self.photo_status.clear();
        self.error = None;
        match job {
            Ok(job) => self.photo_job = Some(job),
            Err(error) => self.error = Some(format!("无法开始照片操作：{error}")),
        }
    }
    fn toggle_pending_deletion(&mut self) {
        if self.session.is_some() {
            self.error = Some("请在 Lightroom Classic 中删除目录照片".into());
            return;
        }
        let indices = self
            .folder_editor
            .visible_selection(self.current, &self.visible);
        if indices.iter().all(|i| self.pending_deletions.contains(i)) {
            for i in indices {
                self.pending_deletions.remove(&i);
            }
        } else {
            self.pending_deletions.extend(indices);
        }
    }
    fn photo_dialogs(&mut self, ctx: &egui::Context) {
        let title = self
            .photo_job
            .as_ref()
            .map(|job| job.title.as_str())
            .or_else(|| {
                self.close_after_moves
                    .is_some()
                    .then_some("正在等待移动完成")
            });
        if let Some(title) = title {
            egui::Modal::new(egui::Id::new("photo-operation")).show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(title);
                });
            });
        }
    }
    fn receive_photo_job(&mut self, ctx: &egui::Context) {
        use crate::photo_jobs::Result as Operation;
        let Some(job) = &self.photo_job else { return };
        let result = job.result.try_recv();
        if matches!(result, Err(std::sync::mpsc::TryRecvError::Empty)) {
            return;
        }
        self.photo_job = None;
        match result {
            Ok(Operation::Rated {
                rating,
                saved,
                failed,
                error,
            }) => {
                for &i in &saved {
                    self.photos[i].values.rating = Some(rating);
                    self.photos[i].rating_edited = true;
                }
                self.filter_dirty = true;
                self.photo_status = format!("已将 {} 张照片设为 {rating} 星", saved.len());
                self.error = error.map(|error| format!("{failed} 张照片未完整保存。{error}"));
            }
            Ok(Operation::Recycled { removed, error }) => {
                for &i in &removed {
                    self.pool.cancel(i);
                    self.pending_deletions.remove(&i);
                }
                self.folder_editor.remove_photos(&removed);
                self.filter_dirty = true;
                self.photo_status = format!("已将 {} 张照片移到回收站", removed.len());
                if let Some(error) = error {
                    self.error = Some(format!("删除未全部完成。{error}"));
                } else {
                    self.finish_close(ctx, CloseChoice::Direct);
                }
            }
            Err(_) => self.error = Some("照片操作意外结束，请检查文件状态".into()),
        }
    }
    fn flag(&mut self, f: &str) {
        self.save(Updates {
            flag: Some(f.to_owned()),
            ..Default::default()
        });
    }
    fn toggle_reject(&mut self) {
        let rejected = self.photos[self.current].values.flag.as_deref() == Some("reject");
        self.flag(if rejected { "" } else { "reject" });
    }
    fn label(&mut self, l: &str) {
        let value = if self.photos[self.current]
            .values
            .label
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case(l))
        {
            ""
        } else {
            l
        };
        self.save(Updates {
            label: Some(value.to_owned()),
            ..Default::default()
        });
    }
    fn rotate(&mut self, d: i32) {
        self.pending_focus = None;
        if self.develop_pending(self.current) {
            self.error = Some(ROTATION_PENDING.into());
            return;
        }
        let p = &self.photos[self.current];
        if p.info.is_some() {
            let mut o = p.orientation();
            for _ in 0..d.rem_euclid(4) {
                o = clockwise(o);
            }
            self.save(Updates {
                orientation: Some(o),
                ..Default::default()
            });
            if self.error.is_none() {
                self.pan = Vec2::ZERO;
            }
        }
    }
    fn keyboard(&mut self, ctx: &egui::Context) {
        if self.crop_editor.is_some() {
            if ctx.wants_keyboard_input() || egui::Popup::is_any_open(ctx) {
                return;
            }
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
                self.crop_editor = None;
            } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Enter)) {
                self.apply_crop();
            } else if ctx.input_mut(|i| {
                i.consume_key(
                    egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
                    Key::Z,
                )
            }) {
                self.crop_editor.as_mut().unwrap().redo();
            } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::Z)) {
                self.crop_editor.as_mut().unwrap().undo();
            } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::Y)) {
                self.crop_editor.as_mut().unwrap().redo();
            }
            return;
        }
        if self.close_dialog
            || self.photo_job.is_some()
            || self.close_after_moves.is_some()
            || egui::Popup::is_any_open(ctx)
        {
            return;
        }
        if ctx.input_mut(|i| {
            let pressed = i.events.iter().any(|event| {
                matches!(event, egui::Event::Key {
                key: Key::F, pressed: true, repeat: false, modifiers, ..
            } if modifiers.command)
            });
            i.consume_key(egui::Modifiers::COMMAND, Key::F) && pressed
        }) {
            self.filter_editor.open = !self.filter_editor.open;
            if self.filter_editor.open {
                self.folder_editor.open = false;
            }
        }
        if self.filter_editor.editing(ctx) || self.folder_editor.editing(ctx) {
            return;
        }
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::A)) {
            self.folder_editor.photos = self.visible.iter().copied().collect();
            return;
        }
        // Preserve physical event order, including repeated keys in one frame.
        // Otherwise "5, right" grades the next photo instead of the original.
        let keys = ctx.input_mut(|input| {
            let mut keys = Vec::new();
            input.events.retain(|event| {
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    repeat,
                    ..
                } = event
                    && *modifiers == egui::Modifiers::NONE
                    && matches!(
                        key,
                        Key::Escape
                            | Key::Q
                            | Key::G
                            | Key::C
                            | Key::D
                            | Key::E
                            | Key::Enter
                            | Key::F
                            | Key::R
                            | Key::Home
                            | Key::End
                            | Key::PageDown
                            | Key::Space
                            | Key::PageUp
                            | Key::ArrowRight
                            | Key::ArrowLeft
                            | Key::ArrowDown
                            | Key::ArrowUp
                            | Key::P
                            | Key::X
                            | Key::U
                            | Key::Num0
                            | Key::Num1
                            | Key::Num2
                            | Key::Num3
                            | Key::Num4
                            | Key::Num5
                            | Key::Delete
                            | Key::Backspace
                            | Key::Num6
                            | Key::Num7
                            | Key::Num8
                            | Key::Num9
                            | Key::OpenBracket
                            | Key::CloseBracket
                            | Key::L
                            | Key::M
                            | Key::T
                    )
                {
                    // Holding an arrow scrolls. Holding M, F, T or a rating
                    // key must never apply another action to the next photo.
                    if !repeat
                        || matches!(
                            key,
                            Key::ArrowUp
                                | Key::ArrowDown
                                | Key::ArrowLeft
                                | Key::ArrowRight
                                | Key::PageUp
                                | Key::PageDown
                                | Key::Space
                        )
                    {
                        keys.push(*key);
                    }
                    false
                } else {
                    true
                }
            });
            keys
        });
        for key in keys {
            if self.photo_job.is_some() || self.close_after_moves.is_some() {
                break;
            }
            if key == Key::Escape && self.crop_requested {
                self.crop_requested = false;
                break;
            }
            if matches!(key, Key::Escape | Key::Q) {
                self.crop_requested = false;
                self.close_dialog = true;
                break;
            }
            if self.visible.is_empty() {
                continue;
            }
            match key {
                Key::G => self.enter_grid(),
                Key::D | Key::E | Key::Enter => {
                    self.grid = false;
                    self.compare = None;
                }
                Key::C => self.enter_compare(),
                Key::F if !self.grid => self.set_zoom(!self.zoom),
                Key::R => self.retry_current(),
                Key::T => {
                    self.toggle_crop_request();
                    if self.crop_editor.is_some() || self.crop_requested {
                        break;
                    }
                }
                Key::M if self.folder_editor.direct => {
                    self.folder_editor.repeat_move(self.current, &self.visible);
                    self.submit_moves();
                }
                Key::Home => {
                    if let Some(&i) = self.visible.first() {
                        self.navigate_to(i);
                    }
                }
                Key::End => {
                    if let Some(&i) = self.visible.last() {
                        self.navigate_to(i);
                    }
                }
                Key::PageDown | Key::Space | Key::ArrowRight => self.next(1),
                Key::PageUp | Key::ArrowLeft => self.next(-1),
                Key::ArrowDown if self.grid => self.next(self.grid_columns as isize),
                Key::ArrowUp if self.grid => self.next(-(self.grid_columns as isize)),
                Key::ArrowDown if self.zoom => {
                    self.move_view(Vec2::new(0., -100.), ctx.pixels_per_point())
                }
                Key::ArrowUp if self.zoom => {
                    self.move_view(Vec2::new(0., 100.), ctx.pixels_per_point())
                }
                Key::P => self.flag("pick"),
                Key::X => self.toggle_reject(),
                Key::U => self.flag(""),
                Key::Num0 => self.rate_selected(ctx, 0),
                Key::Num1 => self.rate_selected(ctx, 1),
                Key::Num2 => self.rate_selected(ctx, 2),
                Key::Num3 => self.rate_selected(ctx, 3),
                Key::Num4 => self.rate_selected(ctx, 4),
                Key::Num5 => self.rate_selected(ctx, 5),
                Key::Delete => self.toggle_pending_deletion(),
                Key::Backspace if cfg!(target_os = "macos") => self.toggle_pending_deletion(),
                Key::Num6 => self.label("Red"),
                Key::Num7 => self.label("Yellow"),
                Key::Num8 => self.label("Green"),
                Key::Num9 => self.label("Blue"),
                Key::OpenBracket => self.rotate(-1),
                Key::CloseBracket => self.rotate(1),
                Key::L => {
                    let _ = fastcull::platform::open_directory(&crate::logger::directory());
                }
                _ => {}
            }
        }
    }
    fn move_view(&mut self, delta: Vec2, ppp: f32) {
        // A late metadata response must never override the user's own pan.
        self.pending_focus = None;
        let Some(c) = &self.compare else {
            if let Some(size) = self.native_size(self.current) {
                let shown = self.displayed_size(self.current, size) / ppp;
                let limits = (shown - self.canvas_size).max(Vec2::ZERO) * 0.5 / shown;
                self.pan = (self.pan + delta / shown).clamp(-limits, limits);
            }
            return;
        };
        let side = c.active;
        let geometry = self.compare_geometry(ppp);
        let Some(shown) = geometry[side] else {
            return;
        };
        if c.linked && geometry[1 - side].is_none() {
            return;
        }
        let limits = std::array::from_fn(|i| {
            geometry[i].map_or(Vec2::ZERO, |shown| {
                ((shown - self.compare_sizes[i]).max(Vec2::ZERO) * 0.5) / shown
            })
        });
        self.compare
            .as_mut()
            .unwrap()
            .translate(side, delta / shown, limits);
    }
    fn apply_auto_focus(&mut self, i: usize, viewport: Vec2, ctx: &egui::Context) {
        if self.pending_focus != Some(i) {
            return;
        }
        let side = self
            .compare
            .as_ref()
            .and_then(|c| c.indices.iter().position(|j| *j == i));
        let at_100 = side.map_or(self.zoom, |side| {
            (self.compare.as_ref().unwrap().views[side].zoom - 1.).abs() < 0.0001
        });
        if !self.settings.focus_on_unviewed || !at_100 || self.grid {
            self.pending_focus = None;
            return;
        }
        // Start metadata I/O independently of the overlay toggle.
        self.focus_overlay.lookup(&self.paths[i], ctx);
        let photo = &self.photos[i];
        if !photo.loaded || photo.info.is_none() || self.develop_pending(i) {
            return;
        }
        let Some(size) = self.native_size(i) else {
            return;
        };
        let crop = photo.values.crop.unwrap_or_default();
        let orientation = photo.orientation();
        let info = match self.focus_overlay.lookup(&self.paths[i], ctx) {
            crate::focus_overlay::Lookup::Loading => return,
            crate::focus_overlay::Lookup::Unavailable => {
                self.pending_focus = None;
                return;
            }
            crate::focus_overlay::Lookup::Ready(info) => info,
        };
        let anchor = crate::focus_overlay::focus_anchor(info, size, orientation, crop);
        self.pending_focus = None;
        if let Some(anchor) = anchor {
            let shown = self.displayed_size(i, size) / ctx.pixels_per_point();
            let limits = (shown - viewport).max(Vec2::ZERO) * 0.5 / shown;
            let pan = anchor.clamp(-limits, limits);
            if let Some(side) = side {
                // Replacing a candidate must leave the reference photo where the user put it.
                self.compare.as_mut().unwrap().views[side].pan = pan;
            } else {
                self.pan = pan;
            }
        }
    }
    fn compare_geometry(&self, ppp: f32) -> [Option<Vec2>; 2] {
        let c = self.compare.as_ref().unwrap();
        std::array::from_fn(|side| {
            let i = c.indices[side];
            let size = self.displayed_size(i, self.native_size(i)?);
            (c.views[side].zoom > 0.).then_some(size * c.views[side].zoom / ppp)
        })
    }
    fn zoom_compare(&mut self, side: usize, target: f32) {
        self.pending_focus = None;
        let c = self.compare.as_ref().unwrap();
        let fit = std::array::from_fn(|side| {
            let i = c.indices[side];
            self.native_size(i).map_or(1., |size| {
                let size = self.displayed_size(i, size);
                let area = self.compare_sizes[side];
                if area.x <= 0. || area.y <= 0. {
                    return 1.;
                }
                (area.x / size.x).min(area.y / size.y) * self.compare_ppp
            })
        });
        self.compare.as_mut().unwrap().scale(side, target, fit);
        self.zoom = self.compare.as_ref().unwrap().views[side].zoom > 0.;
    }
    fn develop_pending(&self, i: usize) -> bool {
        self.photos.get(i).is_some_and(|p| !p.develop_loaded)
            && self
                .session
                .as_ref()
                .is_some_and(|s| s.exposure_file().is_some())
    }
    fn receive_develop(&mut self) {
        for i in 0..self.photos.len() {
            let photo = &mut self.photos[i];
            if !photo.loaded || (i == self.current && self.crop_editor.is_some()) {
                continue;
            }
            if self.session.is_none() {
                photo
                    .exposure_base
                    .get_or_insert(photo.values.exposure.unwrap_or(0));
            } else if !photo.develop_loaded
                && let Some(baseline) = self.baselines.get(&self.paths[i])
            {
                photo.apply_develop_baseline(baseline);
            }
        }
        if self.error.as_deref() == Some(ROTATION_PENDING) && !self.develop_pending(self.current) {
            self.error = None;
        }
    }
    fn receive_metadata(&mut self) {
        for message in self.pool.take_metadata() {
            self.filter_dirty = true;
            let photo = &mut self.photos[message.index];
            match message.result {
                Ok(values) => {
                    if !photo.loaded {
                        let rating = photo.values.rating;
                        photo.values = values;
                        if photo.rating_edited {
                            photo.values.rating = rating;
                        }
                        photo.develop_loaded = false;
                    }
                    photo.loaded = true;
                    photo.metadata_error = None;
                }
                Err(e) => {
                    log::error!("metadata {}: {e}", self.paths[message.index].display());
                    photo.metadata_error = Some(e);
                    photo.loaded = false;
                }
            }
        }
    }
    fn receive_index(&mut self) {
        for message in self.pool.take_indexed() {
            let photo = &mut self.photos[message.index];
            photo.capture_indexed = true;
            match message.result {
                Ok(info) => {
                    photo.info = Some(info);
                    photo.capture_error = None;
                }
                Err(error) => photo.capture_error = Some(error),
            }
            self.filter_dirty = true;
        }
    }
    fn receive(&mut self, ctx: &egui::Context) {
        for (i, size) in self.pool.take_full_sizes() {
            self.photos[i].full_size = Some(Vec2::new(size[0] as f32, size[1] as f32));
        }
        // Drain small parallel previews in batches, with a short UI time budget.
        // Full-size uploads still stop the batch after one texture.
        let uploads_started = Instant::now();
        let mut full_indices = Vec::with_capacity(2);
        if let Some(c) = &self.compare {
            for side in 0..2 {
                if c.views[side].zoom > 0. {
                    full_indices.push(c.indices[side]);
                }
            }
        } else if self.zoom || self.crop_requested || self.crop_editor.is_some() {
            full_indices.push(self.current);
        }
        // Leave warmed JPEGs in the bounded CPU queue when the RAW texture
        // already supplies native pixels, including both comparison panes.
        full_indices.retain(|&i| !self.cached_full_raw(i));
        for slot in 0..16 {
            if slot > 0 && uploads_started.elapsed() >= std::time::Duration::from_millis(5) {
                ctx.request_repaint();
                break;
            }
            let Some(message) = self.pool.take_decoded_for(&full_indices) else {
                break;
            };
            let i = message.task.index;
            if let Level::Fit(edge) = message.task.level
                && self.fit.items.contains_key(&i)
                && self.photos[i].fit_edge_loaded > edge
            {
                continue;
            }
            match message.result {
                Ok((info, mut p)) => {
                    let photo = &mut self.photos[i];
                    self.filter_dirty |= photo.info.is_none();
                    photo.info = Some(info);
                    photo.ms = message.ms;
                    photo.image_errors.remove(&message.task.level);
                    let size = p.size;
                    let limit = ctx.input(|input| input.max_texture_side);
                    let packed = size.iter().any(|&n| n > limit);
                    if packed {
                        let layout = crate::raw_preview::texture_extent(size, limit).filter(|_| {
                            message.task.level == Level::Full
                                && cfg!(any(windows, target_os = "macos"))
                                && self.exposure_preview.is_some()
                        });
                        let Some(layout) = layout else {
                            photo.image_errors.insert(
                                message.task.level,
                                "原图尺寸超出显卡纹理上限，可继续查看适屏预览".into(),
                            );
                            continue;
                        };
                        let capacity = layout[0] * layout[1];
                        if p.pixels
                            .try_reserve_exact(capacity - p.pixels.len())
                            .is_err()
                        {
                            photo.image_errors.insert(
                                message.task.level,
                                "可用内存不足，无法显示全尺寸照片".into(),
                            );
                            continue;
                        }
                        p.pixels.resize(capacity, Color32::TRANSPARENT);
                        p.size = layout;
                    }
                    let t = ctx.load_texture(
                        format!("{}-{:?}", i, message.task.level),
                        p,
                        TextureOptions::LINEAR,
                    );
                    if message.task.level == Level::Full {
                        self.photos[i].full_size = Some(Vec2::new(size[0] as f32, size[1] as f32));
                        self.full.insert_near(i, t, self.current);
                        if packed && let Some(texture) = self.full.items.get_mut(&i) {
                            texture.packed_source = Some(size);
                        }
                        ctx.request_repaint();
                        break;
                    } else if let Level::Fit(edge) = message.task.level {
                        self.photos[i].fit_edge_loaded = edge;
                        self.fit.insert_near(i, t, self.current);
                    } else if message.task.level == Level::FastThumb {
                        self.fast_thumbs.insert(i, t, self.current);
                    } else {
                        self.thumbs.insert(i, t, self.current);
                    }
                }
                Err(e) => {
                    log::error!("decode {}: {e}", self.paths[i].display());
                    self.photos[i].image_errors.insert(message.task.level, e);
                }
            }
        }
    }
    fn request(&mut self, i: usize, level: Level) {
        if self.photos[i].image_errors.contains_key(&level) {
            return;
        }
        let cached = match level {
            Level::Full => self.full.items.contains_key(&i) || self.cached_full_raw(i),
            Level::Fit(edge) => {
                self.raw_size(i, false).is_some()
                    || self.full.items.contains_key(&i)
                    || (self.fit.items.contains_key(&i) && self.photos[i].fit_edge_loaded >= edge)
            }
            Level::FastThumb => self.fast_thumbs.items.contains_key(&i),
            Level::Thumb => self.thumbs.items.contains_key(&i),
        };
        if !cached {
            self.pool.request(i, level);
        }
    }
    fn fast_thumb_available(&self, i: usize) -> bool {
        self.photos[i]
            .info
            .as_ref()
            .is_some_and(|info| info.has_fast_thumb())
    }
    fn retry_current(&mut self) {
        #[cfg(any(windows, target_os = "macos"))]
        self.scenes.invalidate(self.current);
        if self.session.is_none() {
            self.photos[self.current].exposure_base = None;
            self.photos[self.current].exposure_delta = 0.;
        }
        self.photos[self.current].image_errors.clear();
        self.photos[self.current].metadata_error = None;
        self.photos[self.current].loaded = false;
        self.pool.retry_metadata(self.current);
        self.pool.cancel(self.current);
        self.pool.navigate(self.current);
        self.prefetched.clear();
        self.error = None;
    }
    fn cull_raw_enabled(&self) -> bool {
        cfg!(any(windows, target_os = "macos"))
            && !self.settings.disable_cull_raw
            && self.exposure_preview.is_some()
    }
    // receive() runs before update_scenes() on a navigation frame. Check
    // hidden full-resolution results as well, but only for this exact key.
    fn cached_full_raw(&self, _i: usize) -> bool {
        #[cfg(any(windows, target_os = "macos"))]
        if self.cull_raw_enabled() && self.photos[_i].loaded {
            return self.scenes.ready(&self.cull_target(_i, 0));
        }
        false
    }
    #[cfg(any(windows, target_os = "macos"))]
    fn cull_target(&self, index: usize, edge: u32) -> crate::cull_raw::Target {
        crate::cull_raw::Target {
            index,
            path: self.paths[index].clone(),
            balance: self.photos[index]
                .values
                .white_balance
                .as_ref()
                .and_then(|w| w.edit()),
            edge,
        }
    }
    #[cfg(any(windows, target_os = "macos"))]
    fn update_scenes(&mut self, ctx: &egui::Context) {
        let Some(renderer) = &self.exposure_preview else {
            return;
        };
        let enabled =
            self.cull_raw_enabled() && !self.raw_windows.busy() && self.close_after_moves.is_none();
        let cache_bytes = if enabled {
            self.pool.raw_cache_budget(renderer.discrete_gpu())
        } else {
            0
        };
        let mut wanted = Vec::new();
        let mut neighbors = Vec::new();
        if enabled && !self.grid && !self.visible.is_empty() {
            let other = self.compare.as_ref().map(|c| c.indices[1 - c.active]);
            let target = |i: usize, speculative: bool| {
                let photo = &self.photos[i];
                if self.moving(i)
                    || !photo.loaded
                    || photo.metadata_error.is_some()
                    || !crate::raw_editor::supported(&self.paths[i])
                {
                    return None;
                }
                let pixels = photo
                    .info
                    .as_ref()
                    .and_then(|m| m.image_size.or(m.raw_size))
                    .map(|(w, h)| u64::from(w) * u64::from(h))
                    .unwrap_or(0);
                let zoomed = self.compare.as_ref().map_or(self.zoom, |c| {
                    c.indices
                        .iter()
                        .zip(c.views.iter())
                        .any(|(&index, view)| index == i && view.zoom > 0.)
                });
                let limit = if other.is_some() {
                    36_000_000
                } else {
                    crate::cull_raw::FULL_LIMIT
                };
                let edge = if zoomed || (1..=limit).contains(&pixels) {
                    0
                } else {
                    4096
                };
                let frame = self.cull_target(i, edge);
                // Start a cold decode after the quick preview. A cached or
                // in-flight RAW is independent of the JPEG cache lifetime.
                (speculative
                    || self.fit.items.contains_key(&i)
                    || self.full.items.contains_key(&i)
                    || self.scenes.ready(&frame)
                    || self.scenes.running(&frame))
                .then_some((frame, pixels))
            };
            let mut can_prefetch = false;
            for i in std::iter::once(self.current).chain(other) {
                if let Some((frame, pixels)) = target(i, false) {
                    can_prefetch = frame.estimated_bytes(pixels).is_some();
                    wanted.push(frame);
                }
            }
            if other.is_none()
                && can_prefetch
                && cache_bytes > 0
                && self.photo_job.is_none()
                && !self.close_dialog
                && !std::env::var("FASTCULL_CULL_PREFETCH").is_ok_and(|v| v == "0")
            {
                neighbors = crate::cull_raw::preload_targets(
                    &self.visible,
                    self.current,
                    self.direction,
                    cache_bytes,
                    |i| target(i, true),
                );
            }
        }
        self.scenes
            .update(ctx, renderer, &wanted, &neighbors, cache_bytes, |i| {
                self.fit
                    .items
                    .get(&i)
                    .or_else(|| self.full.items.get(&i))
                    .filter(|t| t.packed_source.is_none())
                    .map(|t| t.handle.clone())
            });
        for i in self.scenes.take_changed() {
            // Reload standalone metadata before recomputing the scene. An old
            // exposure or WB would otherwise override the new XMP. Lightroom
            // sessions keep their explicit catalog and local edit priority.
            if self.session.is_none() {
                let photo = &mut self.photos[i];
                photo.loaded = false;
                photo.exposure_base = None;
                photo.exposure_delta = 0.;
                self.pool.retry_metadata(i);
            }
        }
    }
    fn loupe_full(&mut self, i: usize) -> Option<TextureHandle> {
        // A DNG with only a small, lens-corrected preview may get an
        // intermediate LibRaw rendering at 100%. Keep the original framing
        // until the aligned RAW is ready. An error still allows the fallback.
        #[cfg(any(windows, target_os = "macos"))]
        if self.cull_raw_enabled()
            && fastcull::formats::is_dng(&self.paths[i])
            && self.fit.items.contains_key(&i)
            && self.scenes.pending(i)
        {
            return None;
        }
        self.full.get(i)
    }
    fn has_detail(&self, i: usize) -> bool {
        self.full.items.contains_key(&i) || self.raw_full_size(i).is_some()
    }
    fn raw_full_size(&self, _index: usize) -> Option<Vec2> {
        self.raw_size(_index, true)
    }
    fn raw_size(&self, _index: usize, _zoomed: bool) -> Option<Vec2> {
        #[cfg(any(windows, target_os = "macos"))]
        if self.cull_raw_enabled()
            && let Some(scene) = self.scenes.get(_index)
            && (!_zoomed || scene.full)
        {
            return Some(scene.texture.size_vec2());
        }
        None
    }
    fn preview_for(
        &self,
        i: usize,
        _zoomed: bool,
        shown: Option<egui::TextureId>,
    ) -> Option<PreviewDraw> {
        let p = &self.photos[i];
        let renderer = self.exposure_preview.as_ref()?.clone();
        #[cfg(any(windows, target_os = "macos"))]
        if self.cull_raw_enabled()
            && let Some(scene) = self.scenes.get(i)
            && (!_zoomed || scene.full)
        {
            return Some(PreviewDraw {
                renderer,
                linear: Some(scene.texture.clone()),
                display: scene.display(p.values.exposure, p.values.basic).into(),
            });
        }
        // A camera preview is already tone-mapped. It is for navigation
        // only, never a substitute for a RAW exposure or tone preview.
        let ev = if fastcull::formats::is_jpeg(&self.paths[i]) {
            p.exposure_base.and(p.values.exposure).unwrap_or(0)
        } else {
            0
        };
        // A full-size panorama can be cached while the fitted DNG is still
        // on screen. Only undo packing on the texture it belongs to.
        let packed_source = self
            .full
            .items
            .get(&i)
            .filter(|t| Some(t.handle.id()) == shown)
            .and_then(|t| t.packed_source);
        if ev == 0 && packed_source.is_none() {
            return None;
        }
        Some(PreviewDraw {
            renderer,
            #[cfg(any(windows, target_os = "macos"))]
            linear: None,
            display: crate::raw_preview::DisplayState {
                settings: crate::raw_preview::Settings {
                    exposure: (f64::from(ev) / 1_000_000.) as f32,
                    ..Default::default()
                },
                provenance: None,
                packed_source,
            },
        })
    }
    fn finish_close(&mut self, ctx: &egui::Context, choice: CloseChoice) {
        self.finish_close_with(ctx, choice, crate::photo_jobs::recycle);
    }
    fn finish_close_with(
        &mut self,
        ctx: &egui::Context,
        choice: CloseChoice,
        recycle: impl FnOnce(
            &egui::Context,
            Vec<(usize, PathBuf)>,
        ) -> std::io::Result<crate::photo_jobs::Job>,
    ) {
        if matches!(choice, CloseChoice::Cancel) {
            self.close_dialog = false;
            return;
        }
        if self.photo_job.is_some() {
            return;
        }
        if self.mover.as_ref().is_some_and(|m| m.jobs > 0) {
            self.close_after_moves = Some(choice);
            self.close_dialog = false;
            return;
        }
        if matches!(choice, CloseChoice::Recycle) && !self.pending_deletions.is_empty() {
            let items = self
                .pending_deletions
                .iter()
                .map(|&i| (i, self.paths[i].clone()))
                .collect();
            let job = recycle(ctx, items);
            self.close_dialog = false;
            self.start_photo_job(job);
            return;
        }
        let sync = matches!(choice, CloseChoice::Sync);
        let result = (|| -> Result<()> {
            if sync || !self.folder_editor.blocked {
                self.folder_editor.persist()?;
            }
            if let Some(s) = &self.session {
                s.record(self.current, &Updates::default())?;
                s.sync_on_exit
                    .store(sync, std::sync::atomic::Ordering::Relaxed);
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.allow_close = true;
                self.close_dialog = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Err(e) => self.error = Some(format!("会话保存失败，请重试：{e:#}")),
        }
    }
    fn activate_compare(&mut self, side: usize) {
        self.pending_focus = None;
        let c = self.compare.as_mut().unwrap();
        if c.active == side && self.current == c.indices[side] {
            return;
        }
        c.active = side;
        self.current = c.indices[side];
        self.folder_editor
            .select(self.current, &self.visible, egui::Modifiers::NONE);
        self.navigation_at = Instant::now();
        self.zoom = c.views[side].zoom > 0.;
        self.pool.navigate(self.current);
        self.prefetched.clear();
    }
    fn adjust_exposure(&mut self, thirds: i32) {
        let p = &self.photos[self.current];
        let Some(base) = p.exposure_base else {
            return;
        };
        let delta = if thirds == 0 {
            -f64::from(base) / 1_000_000.
        } else {
            p.exposure_delta + f64::from(thirds) / 3.
        };
        let limit = self.exposure_limit().unwrap_or(5_000_000);
        let target = ((base as f64 + delta * 1_000_000.).round() as i32).clamp(-limit, limit);
        self.save(Updates {
            exposure: Some(target),
            ..Default::default()
        });
        if self.photos[self.current].values.exposure == Some(target) {
            self.photos[self.current].exposure_delta = if target.abs() == limit {
                (target - base) as f64 / 1_000_000.
            } else {
                delta
            };
        }
    }
    fn compare_canvas(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.compare_ppp = ctx.pixels_per_point();
        ui.columns(2, |columns| {
            for (side, ui) in columns.iter_mut().enumerate() {
                let i = self.compare.as_ref().unwrap().indices[side];
                let active = self.compare.as_ref().unwrap().active == side;
                ui.horizontal(|ui| {
                    if ui
                        .selectable_label(
                            active,
                            if side == 0 {
                                "A · 参考"
                            } else {
                                "B · 候选"
                            },
                        )
                        .on_hover_text("点击图片切换适配 / 100%；滚轮缩放，拖动平移")
                        .clicked()
                    {
                        self.activate_compare(side);
                    }
                    #[cfg(any(windows, target_os = "macos"))]
                    if let Some(status) = self
                        .scenes
                        .status(i, self.compare.as_ref().unwrap().views[side].zoom > 0.)
                    {
                        ui.weak(status);
                    }
                    ui.add(
                        egui::Label::new(
                            self.paths[i]
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy(),
                        )
                        .truncate(),
                    );
                });
                ui.horizontal(|ui| {
                    for (label, zoom) in [("适配", 0.), ("100%", 1.)] {
                        let selected =
                            (self.compare.as_ref().unwrap().views[side].zoom - zoom).abs() < 0.0001;
                        if ui
                            .add(egui::Button::new(label).small().selected(selected))
                            .clicked()
                        {
                            self.activate_compare(side);
                            self.zoom_compare(side, zoom);
                        }
                    }
                    let zoom = self.compare.as_ref().unwrap().views[side].zoom;
                    if zoom > 0. && (zoom - 1.).abs() > 0.0001 {
                        ui.label(format!("{:.0}%", zoom * 100.));
                    }
                });
                let (area, response) =
                    ui.allocate_exact_size(ui.available_size(), egui::Sense::click_and_drag());
                self.compare_sizes[side] = area.size();
                self.fit_edge = preview_edge(area.size(), ctx.pixels_per_point());
                let painter = ui.painter_at(area);
                painter.rect_filled(area, 0., crate::appearance::palette(ctx).canvas);
                self.request(i, Level::Fit(self.fit_edge));
                let mut view = self.compare.as_ref().unwrap().views[side];
                if view.zoom > 0. {
                    self.request(i, Level::Full);
                }
                let full = self.loupe_full(i);
                let loaded_full = full.is_some() || self.raw_full_size(i).is_some();
                let native = self.native_size(i);
                let source = self.source_size(i, view.zoom > 0.);
                let texture = full
                    .or_else(|| self.fit.get(i))
                    .or_else(|| self.thumbs.get(i))
                    .filter(|_| view.zoom <= 0. || native.is_some());
                let t = texture.as_ref();
                if let Some(pixels) = self
                    .raw_size(i, view.zoom > 0.)
                    .or_else(|| t.map(TextureHandle::size_vec2))
                {
                    self.viewed.insert(i);
                    if response.clicked()
                        || response.drag_started()
                        || response.dragged()
                        || (response.hovered()
                            && ctx.input(|input| input.smooth_scroll_delta.y != 0.))
                    {
                        self.pending_focus = None;
                    }
                    self.apply_auto_focus(i, area.size(), ctx);
                    view = self.compare.as_ref().unwrap().views[side];
                    let size = self.displayed_size(i, source.unwrap_or(pixels));
                    let native_size = size;
                    let fit_zoom = (area.width() / native_size.x)
                        .min(area.height() / native_size.y)
                        * ctx.pixels_per_point();
                    let wheel = if response.hovered() {
                        ctx.input(|input| input.smooth_scroll_delta.y)
                    } else {
                        0.
                    };
                    if response.clicked() || response.drag_started() || wheel != 0. {
                        self.activate_compare(side);
                    }
                    if response.clicked() {
                        self.zoom_compare(side, if view.zoom > 0. { 0. } else { 1. });
                        if view.zoom == 0.
                            && let Some(pos) = response.interact_pointer_pos()
                        {
                            let screen = Rect::from_center_size(
                                area.center(),
                                native_size * fit_zoom / ctx.pixels_per_point(),
                            );
                            if screen.contains(pos) {
                                let anchor = (screen.center() - pos) / screen.size();
                                let c = self.compare.as_mut().unwrap();
                                let delta = anchor - c.views[side].pan;
                                c.views[side].pan = anchor;
                                if c.linked {
                                    c.views[1 - side].pan += delta;
                                }
                            }
                        }
                    }
                    if wheel != 0. {
                        let target = if native.is_some() {
                            (if view.zoom > 0. { view.zoom } else { fit_zoom }
                                * (wheel * 0.002).exp())
                            .clamp(0.02, 8.)
                        } else {
                            1.
                        };
                        self.zoom_compare(side, target);
                    }
                    if native.is_some() && response.dragged() {
                        self.move_view(response.drag_delta(), ctx.pixels_per_point());
                    }
                    if response.clicked() || response.dragged() || wheel != 0. {
                        ctx.request_repaint();
                    }
                    view = self.compare.as_ref().unwrap().views[side];
                    let actual_zoom = view.zoom;
                    let screen = paint_adjusted(
                        &painter,
                        t,
                        area,
                        self.photos[i].orientation(),
                        actual_zoom,
                        view.pan * native_size * actual_zoom / ctx.pixels_per_point(),
                        ctx.pixels_per_point(),
                        self.source_size(i, actual_zoom > 0.).unwrap_or(pixels),
                        self.preview_for(i, actual_zoom > 0., t.map(TextureHandle::id)),
                        self.photos[i].values.crop,
                        fastcull::formats::is_dng(&self.paths[i]),
                    );
                    self.focus_overlay.paint(
                        &painter,
                        &self.paths[i],
                        area,
                        screen,
                        source.unwrap_or(pixels),
                        self.photos[i].orientation(),
                        self.photos[i].values.crop.unwrap_or_default(),
                    );
                    if view.zoom > 0. && !loaded_full {
                        painter.text(
                            area.left_top() + Vec2::splat(12.),
                            egui::Align2::LEFT_TOP,
                            "正在加载大图…",
                            egui::FontId::proportional(14.),
                            Color32::WHITE,
                        );
                    }
                } else {
                    let error = self.photos[i].image_errors.get(&Level::Fit(self.fit_edge));
                    painter.text(
                        area.center(),
                        egui::Align2::CENTER_CENTER,
                        error.map_or("正在加载预览…", String::as_str),
                        egui::FontId::proportional(16.),
                        crate::appearance::palette(ctx).muted,
                    );
                }
                if self.compare.as_ref().unwrap().active == side {
                    painter.rect_stroke(
                        area,
                        0.,
                        Stroke::new(2., crate::appearance::palette(ctx).accent),
                        egui::StrokeKind::Inside,
                    );
                }
            }
        });
    }
    fn enter_compare(&mut self) {
        if self.visible.len() < 2 {
            return;
        }
        self.crop_requested = false;
        if self.compare.is_none() {
            let selected = self
                .folder_editor
                .visible_selection(self.current, &self.visible);
            let other = if selected.len() == 2 && selected.contains(&self.current) {
                selected.into_iter().find(|i| *i != self.current).unwrap()
            } else {
                self.visible
                    .iter()
                    .copied()
                    .find(|i| *i > self.current)
                    .or_else(|| self.visible.iter().copied().find(|i| *i != self.current))
                    .unwrap()
            };
            self.compare = Some(Compare {
                indices: [self.current, other],
                views: [View::default(); 2],
                active: 1,
                linked: true,
            });
            self.navigate_to(other);
            self.zoom = false;
        }
        self.grid = false;
    }
    fn toolbar(&mut self, ui: &mut egui::Ui) {
        // Keep navigation and adjustments within reach on wide displays.
        let toolbar_width = ui.available_width().min(964.);
        let inset = (ui.available_width() - toolbar_width) * 0.5;
        // Keep the photo canvas usable when the sidebar leaves a narrow viewport.
        if ui.available_width() < 600. {
            ui.spacing_mut().button_padding = Vec2::new(4., 2.);
            ui.spacing_mut().item_spacing = Vec2::new(4., 2.);
            ui.spacing_mut().interact_size.y = 20.;
        } else if toolbar_width < 960. {
            ui.spacing_mut().button_padding.x = 5.;
            ui.spacing_mut().item_spacing = Vec2::new(4., 5.);
            ui.spacing_mut().interact_size.y = 26.;
        }
        let enabled = !self.visible.is_empty()
            && self.photos[self.current].loaded
            && !self.moving(self.current);
        let selection = self
            .folder_editor
            .visible_selection(self.current, &self.visible);
        let batch = selection.len() > 1;
        ui.horizontal_wrapped(|ui| {
            // Reserve enough room for all view and navigation buttons.
            let navigation_width = if (730.0..820.0).contains(&toolbar_width) {
                ui.spacing_mut().button_padding.x = 3.;
                ui.spacing_mut().item_spacing.x = 2.;
                296.
            } else if toolbar_width < 960. {
                334.
            } else {
                405.
            };
            ui.add_space(inset);
            for (label, value, hint) in [
                ("拾取", "pick", "拾取（P）"),
                ("拒绝", "reject", "拒绝 / 取消拒绝（X）"),
                ("未标记", "", "清除旗标（U）"),
            ] {
                let selected = self.photos[self.current]
                    .values
                    .flag
                    .as_deref()
                    .unwrap_or("")
                    == value;
                if ui
                    .add_enabled(enabled, egui::Button::new(label).selected(selected))
                    .on_hover_text(hint)
                    .clicked()
                {
                    if value == "reject" {
                        self.toggle_reject();
                    } else {
                        self.flag(value);
                    }
                }
            }
            ui.separator();
            control_group(ui, 126., |ui| {
                let rating = selection
                    .first()
                    .map(|&i| self.photos[i].values.rating.unwrap_or(0));
                let rating = rating.filter(|&r| {
                    selection
                        .iter()
                        .all(|&i| self.photos[i].values.rating.unwrap_or(0) == r)
                });
                let can_rate = !selection.is_empty() && selection.iter().all(|&i| !self.moving(i));
                if let Some(rating) = rating_buttons(ui, rating, can_rate, !batch) {
                    self.rate_selected(ui.ctx(), rating);
                }
            });
            let marked = !selection.is_empty()
                && selection.iter().all(|i| self.pending_deletions.contains(i));
            if self.session.is_none()
                && ui
                    .add_enabled(
                        !selection.is_empty(),
                        egui::Button::new(if marked {
                            "取消删除"
                        } else {
                            "标记删除"
                        })
                        .selected(marked),
                    )
                    .on_hover_text(if marked {
                        "取消所选照片的待删除标记（Delete）"
                    } else {
                        "标记所选照片（Delete），退出时确认删除"
                    })
                    .clicked()
            {
                self.toggle_pending_deletion();
            }
            control_group(ui, 168., |ui| {
                ui.separator();
                ui.horizontal(|ui| {
                    for ((label, color), name) in COLORS.into_iter().zip([
                        "红色（6）",
                        "黄色（7）",
                        "绿色（8）",
                        "蓝色（9）",
                        "紫色",
                    ]) {
                        let selected = self.photos[self.current]
                            .values
                            .label
                            .as_deref()
                            .is_some_and(|v| v.eq_ignore_ascii_case(label));
                        if ui
                            .add_enabled_ui(enabled, |ui| {
                                let (rect, response) =
                                    ui.allocate_exact_size(Vec2::splat(20.), egui::Sense::click());
                                let painter = ui.painter();
                                painter.circle_filled(
                                    rect.center(),
                                    6.,
                                    color.gamma_multiply(if enabled { 1. } else { 0.4 }),
                                );
                                if selected || response.hovered() {
                                    painter.circle_stroke(
                                        rect.center(),
                                        9.,
                                        Stroke::new(
                                            1.5,
                                            if selected {
                                                crate::appearance::palette(ui.ctx()).accent
                                            } else {
                                                crate::appearance::palette(ui.ctx()).muted
                                            },
                                        ),
                                    );
                                }
                                response.on_hover_cursor(egui::CursorIcon::PointingHand)
                            })
                            .inner
                            .on_hover_text(if batch {
                                format!("{name} · 仅当前照片")
                            } else {
                                name.into()
                            })
                            .clicked()
                        {
                            self.label(label);
                        }
                    }
                });
                ui.menu_button("更多", |ui| {
                    let old_recovery = fastcull::recycle::legacy_directory();
                    if self.session.is_none()
                        && old_recovery.is_dir()
                        && ui.button("打开旧恢复目录").clicked()
                    {
                        if let Err(e) = fastcull::platform::open_directory(&old_recovery) {
                            self.error = Some(format!("无法打开恢复目录（{e}）"));
                        }
                        ui.close();
                    }
                    let rotate_ready = enabled
                        && self.photos[self.current].info.is_some()
                        && !self.develop_pending(self.current);
                    if ui
                        .add_enabled(rotate_ready, egui::Button::new("向左旋转  ["))
                        .on_disabled_hover_text("等待读取照片和旋转信息")
                        .clicked()
                    {
                        self.rotate(-1);
                        ui.close();
                    }
                    if ui
                        .add_enabled(rotate_ready, egui::Button::new("向右旋转  ]"))
                        .on_disabled_hover_text("等待读取照片和旋转信息")
                        .clicked()
                    {
                        self.rotate(1);
                        ui.close();
                    }
                    ui.separator();
                    if ui
                        .add_enabled(
                            !self.visible.is_empty(),
                            egui::Button::new("重试当前照片  R"),
                        )
                        .clicked()
                    {
                        self.retry_current();
                        ui.close();
                    }
                    if ui.button("打开日志  L").clicked() {
                        let _ = fastcull::platform::open_directory(&crate::logger::directory());
                        ui.close();
                    }
                });
            });
            if ui.available_size_before_wrap().x < navigation_width {
                ui.end_row();
            } else {
                ui.separator();
            }
            if ui
                .add(egui::Button::new("单图 E").selected(!self.grid && self.compare.is_none()))
                .on_hover_text("单图浏览（E）")
                .clicked()
            {
                self.grid = false;
                self.compare = None;
            }
            if ui
                .add(egui::Button::new("网格 G").selected(self.grid))
                .on_hover_text("网格浏览（G）")
                .clicked()
            {
                self.enter_grid();
            }
            if ui
                .add_enabled(
                    self.visible.len() >= 2,
                    egui::Button::new("对比 C").selected(!self.grid && self.compare.is_some()),
                )
                .on_hover_text("对比两张所选照片；只选一张时与相邻照片对比（C）")
                .clicked()
            {
                self.enter_compare();
            }
            ui.separator();
            if ui
                .add_enabled(self.navigation_target(-1).is_some(), egui::Button::new("◀"))
                .on_hover_text("上一张（←）")
                .clicked()
            {
                self.next(-1);
            }
            if ui
                .add_enabled(self.navigation_target(1).is_some(), egui::Button::new("▶"))
                .on_hover_text("下一张（→）")
                .clicked()
            {
                self.next(1);
            }
            if !self.grid {
                self.focus_overlay.control(ui);
                if let Some(c) = &mut self.compare {
                    ui.checkbox(&mut c.linked, "联动").on_hover_text(
                        "保留各自对准的位置，按相同比例缩放和移动；取消后可分别对准主体",
                    );
                } else if ui
                    .add_enabled(
                        !self.visible.is_empty(),
                        egui::Button::new(if self.zoom { "适配" } else { "100%" }),
                    )
                    .on_hover_text(if self.zoom {
                        "返回适配窗口（F）"
                    } else {
                        "按原始像素显示（F）"
                    })
                    .clicked()
                {
                    self.set_zoom(!self.zoom);
                }
            }
        });
        self.tone_controls(ui, enabled, toolbar_width);
    }
    fn cell(&mut self, ui: &mut egui::Ui, i: usize, size: Vec2, film: bool) {
        self.request(i, Level::Thumb);
        // The 200 px preview can take 20–30 ms per cell on Canon/Nikon/JPEG
        // sources. Show the camera JPEG (sub-millisecond) first and let the
        // preview replace it in the same slot when it arrives.
        if !self.thumbs.items.contains_key(&i) && self.fast_thumb_available(i) {
            self.request(i, Level::FastThumb);
        }
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click_and_drag());
        let painter = ui.painter_at(rect);
        painter.rect_filled(
            rect,
            5.,
            if self.folder_editor.photos.contains(&i)
                || (i == self.current && self.folder_editor.photos.is_empty())
            {
                crate::appearance::palette(ui.ctx()).selected
            } else {
                crate::appearance::palette(ui.ctx()).rail
            },
        );
        if i == self.current {
            painter.rect_stroke(
                rect.shrink(1.),
                5.,
                Stroke::new(2., crate::appearance::palette(ui.ctx()).accent),
                egui::StrokeKind::Inside,
            );
        }
        let image_rect = Rect::from_min_max(
            rect.min + Vec2::splat(5.),
            Pos2::new(rect.max.x - 5., rect.max.y - if film { 18. } else { 48. }),
        );
        let thumb = self.thumbs.get(i).or_else(|| self.fast_thumbs.get(i));
        if let Some(t) = thumb {
            paint_image(
                &painter,
                &t,
                image_rect,
                self.photos[i].orientation(),
                self.photos[i].values.crop,
                // The thumbnail's image plane must stay stable as full images
                // arrive/leave the cache (their aspect ratios may differ).
                None,
            );
        } else {
            painter.text(
                image_rect.center(),
                egui::Align2::CENTER_CENTER,
                if self.photos[i].image_errors.contains_key(&Level::Thumb) {
                    "错误"
                } else {
                    "…"
                },
                egui::FontId::proportional(13.),
                crate::appearance::palette(ui.ctx()).muted,
            );
        }
        if self.photos[i].values.flag.as_deref() == Some("reject") {
            painter.line_segment(
                [image_rect.left_top(), image_rect.right_bottom()],
                Stroke::new(2., RED),
            );
            painter.line_segment(
                [image_rect.right_top(), image_rect.left_bottom()],
                Stroke::new(2., RED),
            );
        }
        if self.pending_deletions.contains(&i) {
            let text = painter.layout_no_wrap(
                "待删除".into(),
                egui::FontId::proportional(11.),
                Color32::WHITE,
            );
            let size = text.size() + Vec2::new(8., 2.);
            let pos = Pos2::new(image_rect.max.x - size.x, image_rect.min.y);
            painter.rect_filled(
                Rect::from_min_size(pos, size),
                3.,
                Color32::from_rgb(138, 46, 49),
            );
            painter.galley(pos + Vec2::new(4., 1.), text, Color32::WHITE);
        }
        let photo = &self.photos[i];
        let flag = match photo.values.flag.as_deref() {
            Some("pick") => "P ",
            Some("reject") => "X ",
            _ => "",
        };
        let stars = "★".repeat(photo.values.rating.unwrap_or(0) as usize);
        painter.text(
            Pos2::new(rect.min.x + 5., rect.max.y - if film { 14. } else { 39. }),
            egui::Align2::LEFT_TOP,
            format!("{flag}{stars}"),
            egui::FontId::proportional(11.),
            crate::appearance::palette(ui.ctx()).text,
        );
        if let Some((_, color)) = COLORS.iter().find(|(l, _)| {
            photo
                .values
                .label
                .as_deref()
                .is_some_and(|v| v.eq_ignore_ascii_case(l))
        }) {
            painter.rect_filled(
                Rect::from_min_size(
                    Pos2::new(rect.max.x - 10., rect.max.y - 13.),
                    Vec2::splat(6.),
                ),
                0.,
                *color,
            );
        }
        if !film {
            let name = self.paths[i]
                .file_name()
                .unwrap_or_default()
                .to_string_lossy();
            let color = crate::appearance::palette(ui.ctx()).text;
            let mut layout = egui::text::LayoutJob::simple_singleline(
                name.into_owned(),
                egui::FontId::proportional(12.),
                color,
            );
            layout.wrap = egui::text::TextWrapping::truncate_at_width((rect.width() - 10.).max(1.));
            let text = painter.layout_job(layout);
            painter.galley(Pos2::new(rect.min.x + 5., rect.max.y - 20.), text, color);
            response
                .clone()
                .on_hover_text(self.paths[i].display().to_string());
        }
        if response.clicked() {
            self.folder_editor
                .select(i, &self.visible, ui.input(|input| input.modifiers));
            self.go(i);
        }
        if response.drag_started() {
            if !self.folder_editor.photos.contains(&i) {
                self.folder_editor
                    .select(i, &self.visible, egui::Modifiers::NONE);
                self.go(i);
            }
            response.dnd_set_drag_payload(self.folder_editor.selection(i, &self.visible));
        }
        if response.double_clicked() {
            self.go(i);
            self.grid = false;
            self.compare = None;
        }
        if self.moving(i) {
            painter.text(
                rect.center_top() + Vec2::new(0., 5.),
                egui::Align2::CENTER_TOP,
                "移动中",
                egui::FontId::proportional(12.),
                crate::appearance::palette(ui.ctx()).accent,
            );
        }
    }
    fn film_panel(&mut self, ctx: &egui::Context) -> Rect {
        let initial_height = self
            .smoke
            .as_ref()
            .and_then(|_| std::env::var("FASTCULL_SMOKE_FILM_HEIGHT").ok())
            .and_then(|value| value.parse::<f32>().ok())
            .unwrap_or(94.);
        egui::TopBottomPanel::bottom("film")
            .frame(
                egui::Frame::new()
                    .fill(crate::appearance::palette(ctx).panel)
                    .inner_margin(egui::Margin::symmetric(10, 7)),
            )
            .resizable(true)
            .default_height(initial_height)
            .height_range(76. ..=(ctx.content_rect().height() * 0.35).clamp(94., 260.))
            .show(ctx, |ui| self.film(ui))
            .response
            .rect
    }
    fn film(&mut self, ui: &mut egui::Ui) {
        let active = ui.rect_contains_pointer(ui.max_rect())
            && !self.close_dialog
            && !self.folder_editor.editing(ui.ctx())
            && !egui::Popup::is_any_open(ui.ctx())
            && !ui.input(|i| i.pointer.any_down());
        if active {
            let delta = ui.input_mut(|input| {
                let mut steps = 0.;
                input.events.retain(|event| {
                    if let egui::Event::MouseWheel {
                        unit,
                        delta,
                        modifiers,
                    } = event
                    {
                        if modifiers.ctrl || modifiers.command || modifiers.alt {
                            return true;
                        }
                        let amount = if delta.y != 0. { delta.y } else { delta.x };
                        steps -= amount
                            / match unit {
                                egui::MouseWheelUnit::Point => 40.,
                                egui::MouseWheelUnit::Line | egui::MouseWheelUnit::Page => 1.,
                            };
                        return false;
                    }
                    true
                });
                if steps != 0. {
                    input.raw_scroll_delta = Vec2::ZERO;
                    input.smooth_scroll_delta = Vec2::ZERO;
                }
                steps
            });
            if delta != 0. && self.film_wheel.signum() != delta.signum() {
                self.film_wheel = 0.;
            }
            self.film_wheel += delta;
            let steps = self.film_wheel.trunc().clamp(-8., 8.) as isize;
            if steps != 0 {
                self.film_wheel = self.film_wheel.fract();
                for _ in 0..steps.unsigned_abs() {
                    self.next(steps.signum());
                }
            }
        } else {
            self.film_wheel = 0.;
        }
        let height = ui.available_height().clamp(64., 248.);
        let width = (height * 1.15)
            .max(76.)
            .min((ui.available_width() - 64.).max(40.));
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.;
            let count = ((ui.available_width() - 56.) / (width + 4.))
                .floor()
                .max(1.) as usize;
            if ui
                .add_enabled(
                    self.navigation_target(-(count as isize)).is_some(),
                    egui::Button::new("◀")
                        .min_size(Vec2::new(24., height))
                        .frame(false),
                )
                .on_hover_text("上一页缩略图")
                .clicked()
            {
                self.next(-(count as isize));
            }
            let position = self
                .visible
                .iter()
                .position(|i| *i == self.current)
                .unwrap_or(0);
            let start = position
                .saturating_sub(count / 2)
                .min(self.visible.len().saturating_sub(count));
            for position in start..(start + count).min(self.visible.len()) {
                let i = self.visible[position];
                self.cell(ui, i, Vec2::new(width, height), true);
            }
            if ui
                .add_enabled(
                    self.navigation_target(count as isize).is_some(),
                    egui::Button::new("▶")
                        .min_size(Vec2::new(24., height))
                        .frame(false),
                )
                .on_hover_text("下一页缩略图")
                .clicked()
            {
                self.next(count as isize);
            }
        });
    }
    fn zoom_at(&mut self, screen: Rect, pos: Option<Pos2>) {
        let anchor = pos
            .filter(|p| screen.contains(*p))
            .map(|p| (screen.center() - p) / screen.size());
        let entering = !self.zoom;
        self.set_zoom(!self.zoom);
        if entering && let Some(anchor) = anchor {
            self.pan = anchor;
        }
    }
    fn native_size(&self, i: usize) -> Option<Vec2> {
        self.full
            .items
            .get(&i)
            .map(|t| {
                t.packed_source.map_or_else(
                    || t.handle.size_vec2(),
                    |s| Vec2::new(s[0] as f32, s[1] as f32),
                )
            })
            .or(self.photos[i].full_size)
            .or_else(|| self.raw_full_size(i))
    }
    fn source_size(&self, i: usize, zoomed: bool) -> Option<Vec2> {
        if zoomed {
            // At 100%, actual decoded pixels remain authoritative.
            return self.native_size(i);
        }
        self.photos[i]
            .info
            .as_ref()
            .and_then(|info| info.image_size)
            .map(|(w, h)| Vec2::new(w as f32, h as f32))
            .or_else(|| self.native_size(i))
    }
    fn displayed_size(&self, i: usize, size: Vec2) -> Vec2 {
        self.photos[i]
            .values
            .crop
            .unwrap_or_default()
            .geometry(size, self.photos[i].orientation())
            .rect
            .size()
    }
    fn toggle_crop_request(&mut self) {
        if self.crop_requested {
            self.crop_requested = false;
        } else {
            self.begin_crop();
        }
    }
    fn begin_crop(&mut self) {
        self.pending_focus = None;
        if self.visible.is_empty() || !self.photos[self.current].loaded || self.moving(self.current)
        {
            return;
        }
        if self.develop_pending(self.current) {
            self.crop_requested = true;
            return;
        }
        if let Some(size) = self.native_size(self.current) {
            let geometry = self.photos[self.current]
                .values
                .crop
                .unwrap_or_default()
                .geometry(size, self.photos[self.current].orientation());
            if geometry.rect.width() <= 0. || geometry.rect.height() <= 0. {
                self.error =
                    Some("现有裁切坐标无效，已保留原 XMP。请先在 Camera Raw 中检查。".into());
                self.crop_requested = false;
                return;
            }
            self.crop_editor = Some(crate::crop_ui::Editor::new(
                self.photos[self.current].values.crop.unwrap_or_default(),
                size,
                self.photos[self.current].orientation(),
            ));
            self.crop_requested = false;
            self.close_dialog = false;
            self.grid = false;
            self.compare = None;
            self.zoom = false;
            self.pan = Vec2::ZERO;
        } else {
            self.crop_requested = true;
            self.request(self.current, Level::Full);
        }
    }
    fn begin_raw(&mut self, ctx: &egui::Context) {
        if self.visible.is_empty() || self.moving(self.current) {
            return;
        }
        self.crop_requested = false;
        self.raw_windows.open(
            self.paths[self.current].clone(),
            self.current,
            self.session.as_ref().and_then(|s| s.raw_settings_source()),
            self.photos[self.current].local_tone,
            ctx,
        );
        if self.raw_windows.busy() {
            self.raw_candidate = Some(self.current);
            self.raw_device_started = true;
            self.raw_prewarmed = true;
        }
    }
    fn receive_raw(&mut self) {
        for event in self.raw_windows.poll() {
            match event {
                crate::raw_window::Event::Saved(path, saved) => {
                    let (values, updates) = *saved;
                    if let Some(index) = self.paths.iter().position(|p| p == &path) {
                        #[cfg(any(windows, target_os = "macos"))]
                        self.scenes.invalidate(index);
                        self.photos[index].apply_raw_saved(values, updates);
                        self.pool.retry_metadata(index);
                        self.filter_dirty = true;
                    }
                }
                crate::raw_window::Event::Error(error) => self.error = Some(error),
            }
        }
    }
    fn apply_crop(&mut self) {
        let Some(editor) = &self.crop_editor else {
            return;
        };
        let value = editor.value();
        let full = fastcull::crop::Geometry::full(editor.display());
        let reset = editor.geometry.angle == 0. && editor.geometry.rect == full.rect;
        self.save(Updates {
            crop: Some(if reset { Default::default() } else { value }),
            orientation: Some(editor.orientation),
            ..Default::default()
        });
        if self.error.is_none() {
            self.crop_editor = None;
            self.pan = Vec2::ZERO;
        }
    }
    fn crop_workspace(&mut self, ctx: &egui::Context) {
        use crate::crop_ui::Action;
        let mut editor = self.crop_editor.take().unwrap();
        let mut action = Action::None;
        egui::TopBottomPanel::top("crop-title").show(ctx, |ui| {
            ui.horizontal(|ui| {
                crate::appearance::control(ui);
                ui.strong("裁切照片");
                let path = &self.paths[self.current];
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                ui.allocate_ui_with_layout(
                    Vec2::new((ui.available_width() * 0.48).max(40.), 22.),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.add(egui::Label::new(name).truncate())
                            .on_hover_text(path.display().to_string());
                    },
                );
                ui.add(
                    egui::Label::new(
                        egui::RichText::new("应用后保存到 XMP，可随时重新裁切").weak(),
                    )
                    .truncate(),
                );
            });
            if let Some(e) = &self.error {
                ui.colored_label(RED, e);
            }
        });
        egui::SidePanel::right("crop-controls")
            .exact_width(280.)
            .show(ctx, |ui| {
                action = editor.controls(ui);
            });
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(crate::appearance::palette(ctx).canvas)
                    .inner_margin(16.),
            )
            .show(ctx, |ui| {
                let (area, response) =
                    ui.allocate_exact_size(ui.available_size(), egui::Sense::click_and_drag());
                self.fit_edge = preview_edge(area.size(), ctx.pixels_per_point());
                self.request(self.current, Level::Fit(self.fit_edge));
                let texture = self
                    .full
                    .get(self.current)
                    .or_else(|| self.fit.get(self.current));
                let t = texture.as_ref();
                if t.is_some() || self.raw_size(self.current, false).is_some() {
                    let display = editor.display();
                    let (s, c) = editor.geometry.angle.to_radians().sin_cos();
                    let bounds = Vec2::new(
                        c.abs() * display.x + s.abs() * display.y,
                        s.abs() * display.x + c.abs() * display.y,
                    );
                    let scale = (area.width() / bounds.x).min(area.height() / bounds.y) * 0.94;
                    let rect = Rect::from_center_size(area.center(), display * scale);
                    let g = fastcull::crop::Geometry {
                        rect: Rect::from_center_size((display * 0.5).to_pos2(), bounds),
                        angle: editor.geometry.angle,
                    };
                    let backdrop = Rect::from_center_size(area.center(), bounds * scale);
                    let uv = g.uvs(editor.size, editor.orientation);
                    let painter = ui.painter_at(area);
                    paint_preview(
                        &painter,
                        t,
                        area,
                        backdrop,
                        uv,
                        self.preview_for(self.current, false, t.map(TextureHandle::id)),
                    );
                    editor.overlay(ui, &response, rect);
                }
            });
        self.crop_editor = Some(editor);
        match action {
            Action::Apply => self.apply_crop(),
            Action::Cancel => self.crop_editor = None,
            Action::None => {}
        }
    }
    fn central(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.compare.is_some() && !self.visible.is_empty() && !self.grid {
            self.compare_canvas(ui, ctx);
            return;
        }
        if self.visible.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label("没有符合当前条件的照片。可以清除或调整筛选条件。");
            });
            return;
        }
        if self.grid {
            self.pending_focus = None;
            let gap = ui.spacing().item_spacing;
            // Reserve the scrollbar gutter, account for all inter-cell gaps
            // and avoid six narrow, nearly empty columns beside a sidebar.
            let available = (ui.available_width() - 14.).max(1.);
            let cols = ((available + gap.x) / (144. + gap.x)).floor().max(1.) as usize;
            let width = ((available + gap.x) / cols as f32 - gap.x)
                .floor()
                .min(232.);
            let height = (width * 0.76 + 52.).clamp(124., 230.);
            if self.grid_columns != cols {
                self.grid_columns = cols;
                self.grid_scroll = true;
            }
            let mut area = egui::ScrollArea::vertical().id_salt("grid");
            if self.grid_scroll {
                let position = self
                    .visible
                    .iter()
                    .position(|i| *i == self.current)
                    .unwrap_or(0);
                area = area.vertical_scroll_offset((position / cols) as f32 * (height + gap.y));
                self.grid_scroll = false;
            }
            area.show_rows(ui, height, self.visible.len().div_ceil(cols), |ui, rows| {
                for row in rows {
                    ui.horizontal(|ui| {
                        for position in row * cols..((row + 1) * cols).min(self.visible.len()) {
                            let i = self.visible[position];
                            self.cell(ui, i, Vec2::new(width, height), false);
                        }
                    });
                }
            });
            return;
        }
        let (rect, response) =
            ui.allocate_exact_size(ui.available_size(), egui::Sense::click_and_drag());
        self.canvas_size = rect.size();
        self.fit_edge = preview_edge(rect.size(), ctx.pixels_per_point());
        self.request(self.current, Level::Fit(self.fit_edge));
        if self.zoom {
            self.request(self.current, Level::Full);
        }
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0., crate::appearance::palette(ctx).canvas);
        let full = self.loupe_full(self.current);
        let actual_full = full.is_some() || self.raw_full_size(self.current).is_some();
        let native = self.source_size(self.current, self.zoom);
        let texture = full
            .or_else(|| self.fit.get(self.current))
            .or_else(|| self.thumbs.get(self.current))
            .filter(|_| !self.zoom || native.is_some());
        let t = texture.as_ref();
        if let Some(size) = self
            .raw_size(self.current, self.zoom)
            .or_else(|| t.map(TextureHandle::size_vec2))
        {
            self.viewed.insert(self.current);
            if response.clicked() || response.drag_started() || response.dragged() {
                self.pending_focus = None;
            }
            self.apply_auto_focus(self.current, rect.size(), ctx);
            if self.zoom && response.dragged() {
                self.move_view(response.drag_delta(), ctx.pixels_per_point());
            }
            let shown =
                self.displayed_size(self.current, native.unwrap_or(size)) / ctx.pixels_per_point();
            let screen = paint_adjusted(
                &painter,
                t,
                rect,
                self.photos[self.current].orientation(),
                if self.zoom { 1. } else { 0. },
                self.pan * shown,
                ctx.pixels_per_point(),
                native.unwrap_or(size),
                self.preview_for(self.current, self.zoom, t.map(TextureHandle::id)),
                self.photos[self.current].values.crop,
                fastcull::formats::is_dng(&self.paths[self.current]),
            );
            self.focus_overlay.paint(
                &painter,
                &self.paths[self.current],
                rect,
                screen,
                native.unwrap_or(size),
                self.photos[self.current].orientation(),
                self.photos[self.current].values.crop.unwrap_or_default(),
            );
            if !self.first_draw {
                log::info!(
                    "first loupe {:.1}ms canvas={}x{} image={}x{}",
                    self.started.elapsed().as_secs_f64() * 1000.,
                    rect.width(),
                    rect.height(),
                    screen.width(),
                    screen.height()
                );
                self.first_draw = rect.width() > 100.
                    && rect.height() > 100.
                    && screen.width() > 100.
                    && screen.height() > 100.;
            }
            if response.clicked() {
                self.zoom_at(screen, response.interact_pointer_pos());
            }
            if self.zoom
                && actual_full
                && let Some(start) = self.zoom_started.take()
            {
                let extent = native.unwrap_or(size);
                log::info!(
                    "100% ready image={} latency_ms={:.1} texture={}x{}",
                    self.current,
                    start.elapsed().as_secs_f64() * 1000.,
                    extent.x,
                    extent.y
                );
            }
        } else if let Some(e) = self.photos[self.current]
            .image_errors
            .get(&Level::Fit(self.fit_edge))
            .cloned()
        {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                format!("预览加载失败：{e}\n按 R 重试，或按右箭头继续选片"),
                egui::FontId::proportional(16.),
                RED,
            );
        } else {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "正在加载内嵌 JPEG…",
                egui::FontId::proportional(16.),
                crate::appearance::palette(ctx).muted,
            );
        }
        if (self.zoom || self.crop_requested) && !actual_full {
            let message = self.photos[self.current]
                .image_errors
                .get(&Level::Full)
                .map_or(
                    if self.crop_requested {
                        "正在准备裁切…"
                    } else {
                        "正在加载 100% 清晰图…"
                    }
                    .to_owned(),
                    |e| format!("100% 加载失败：{e}；按 R 重试"),
                );
            painter.text(
                rect.left_top() + Vec2::splat(12.),
                egui::Align2::LEFT_TOP,
                message,
                egui::FontId::proportional(14.),
                Color32::YELLOW,
            );
        }
        if !actual_full
            && !self.fit.items.contains_key(&self.current)
            && let Some(e) = self.photos[self.current]
                .image_errors
                .get(&Level::Fit(self.fit_edge))
        {
            painter.text(
                rect.left_bottom() - Vec2::new(-12., 24.),
                egui::Align2::LEFT_BOTTOM,
                format!("适屏预览失败：{e}；按 R 重试"),
                egui::FontId::proportional(14.),
                Color32::YELLOW,
            );
        }
    }
    /// Native regression on two disposable RAW copies. Exercise the same save,
    /// paint, zoom and comparison paths as the production controls.
    #[cfg(any(windows, target_os = "macos"))]
    fn cull_raw_smoke(&mut self, ctx: &egui::Context) {
        let s = self.smoke.as_ref().unwrap();
        let step = s.step;
        let dir = s.dir.clone();
        ctx.request_repaint_after(std::time::Duration::from_millis(30));
        if self.started.elapsed().as_secs() > 45 || self.error.is_some() {
            std::fs::write(
                dir.join("result.txt"),
                format!("failed step={step} error={:?}", self.error),
            )
            .unwrap();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if s.waiting || !self.first_draw || self.photos[0].exposure_base.is_none() {
            return;
        }
        if !s.prepared {
            match step {
                0 => (),
                1 => self.adjust_exposure(3),
                2 => self.adjust_exposure(-3),
                3 => self.adjust_exposure(3),
                4 => self.set_zoom(true),
                5 => {
                    self.set_zoom(false);
                    self.enter_compare();
                }
                6 => self.settings.disable_cull_raw = true,
                _ => {
                    let ev = self.photos[0].values.exposure.unwrap();
                    let saved = fastcull::xmp::read(&self.paths[0]).unwrap();
                    assert_eq!(saved.exposure, Some(ev));
                    assert!(self.scenes.get(0).is_none() && self.scenes.get(1).is_none());
                    std::fs::write(dir.join("result.txt"), format!("ok ev={ev} frames={step}"))
                        .unwrap();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
            }
            self.smoke.as_mut().unwrap().prepared = true;
            ctx.request_repaint();
            return;
        }
        if step == 0 && !self.fit.items.contains_key(&0) {
            return;
        }
        if (1..=5).contains(&step) {
            let Some(scene) = self.scenes.get(0) else {
                return;
            };
            if step == 5 && self.scenes.get(1).is_none() {
                return;
            }
            let expected =
                self.photos[0].exposure_base.unwrap() + if step == 2 { 0 } else { 1_000_000 };
            let draw = self.preview_for(0, self.zoom, None).unwrap();
            assert!(draw.linear.is_some() && scene.texture.ready_for_display());
            assert_eq!(
                draw.display.settings.exposure,
                (f64::from(expected) / 1e6) as f32
            );
        }
        if step == 0 {
            assert!(self.scenes.get(0).is_none());
        }
        self.smoke.as_mut().unwrap().waiting = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
        ctx.request_repaint();
    }
    fn smoke(&mut self, ctx: &egui::Context) {
        let events = ctx.input(|i| i.events.clone());
        for ev in events {
            if let egui::Event::Screenshot { image, .. } = ev
                && let Some(s) = &mut self.smoke
            {
                let path = s.dir.join(format!("{:02}.png", s.step));
                let bytes: Vec<u8> = image.pixels.iter().flat_map(|p| p.to_array()).collect();
                if let Err(e) = save_png(&path, image.size, &bytes) {
                    log::error!("screenshot: {e}");
                }
                s.step += 1;
                s.waiting = false;
                s.prepared = false;
                s.last = Instant::now();
            }
        }
        let Some(s) = &self.smoke else {
            return;
        };
        #[cfg(any(windows, target_os = "macos"))]
        if std::env::var_os("FASTCULL_CULL_NEXT_SMOKE").is_some() {
            // Record the next frame after a completed speculative decode.
            // No screenshot encoding or forced GPU readback in the timing.
            ctx.request_repaint_after(std::time::Duration::from_millis(20));
            if self.started.elapsed().as_secs() > 20 || self.error.is_some() {
                std::fs::write(
                    s.dir.join("result.txt"),
                    format!("failed step={} error={:?}", s.step, self.error),
                )
                .unwrap();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else if s.step == 0 && self.scenes.neighbor_ready(1) {
                assert!(self.scenes.get(0).is_some() && self.scenes.get(1).is_none());
                let s = self.smoke.as_mut().unwrap();
                s.step = 1;
                s.last = Instant::now();
                self.navigate_to(1);
                ctx.request_repaint();
            } else if s.step == 1
                && self.current == 1
                && let Some(scene) = self.scenes.get(1)
            {
                assert!(scene.full && scene.texture.ready_for_display());
                std::fs::write(
                    s.dir.join("result.txt"),
                    format!("ok next_ms={:.3}", s.last.elapsed().as_secs_f64() * 1000.),
                )
                .unwrap();
                self.smoke.as_mut().unwrap().step = 2;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            return;
        }
        #[cfg(any(windows, target_os = "macos"))]
        if std::env::var_os("FASTCULL_CULL_RAW_SMOKE").is_some() {
            self.cull_raw_smoke(ctx);
            return;
        }
        if std::env::var_os("FASTCULL_SETTINGS_SMOKE").is_some() {
            let step = s.step;
            if step >= 5 {
                std::fs::write(s.dir.join("settings-ok.txt"), "Settings menus, first-visit AF positioning, remembered pan and missing-AF fallback passed").unwrap();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
            assert!(
                self.started.elapsed().as_secs() < 45,
                "settings smoke timeout at {step}"
            );
            if s.waiting || s.last.elapsed().as_millis() < 500 {
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
                return;
            }
            if !s.prepared {
                match step {
                    0 => {
                        ctx.set_theme(egui::ThemePreference::Light);
                        egui::Popup::open_id(ctx, egui::Id::new("culling-settings"));
                    }
                    1 => {
                        ctx.set_theme(egui::ThemePreference::Dark);
                        egui::Popup::open_id(ctx, egui::Id::new("culling-settings"));
                    }
                    2 => {
                        egui::Popup::close_id(ctx, egui::Id::new("culling-settings"));
                        ctx.set_theme(egui::ThemePreference::Light);
                        self.settings.focus_on_unviewed = true;
                        self.set_zoom(true);
                        self.pan = Vec2::new(0.05, -0.05);
                        self.go(1);
                    }
                    3 => {
                        self.move_view(Vec2::new(60., 30.), ctx.pixels_per_point());
                        let manual = self.pan;
                        self.go(0);
                        self.go(1);
                        assert_eq!(self.pan, manual);
                        assert!(self.pending_focus.is_none());
                    }
                    4 => {
                        let pan = self.pan;
                        self.go(2);
                        assert_eq!(self.pan, pan);
                    }
                    _ => unreachable!(),
                }
                let s = self.smoke.as_mut().unwrap();
                s.prepared = true;
                s.last = Instant::now();
                ctx.request_repaint();
                return;
            }
            if self.pending_focus.is_some()
                || !self.photos[self.current].loaded
                || self.native_size(self.current).is_none()
            {
                self.request(self.current, Level::Full);
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
                return;
            }
            if step == 2 {
                let unit = Vec2::new(-0.25, 0.25);
                let shown = self
                    .displayed_size(self.current, self.native_size(self.current).unwrap())
                    / ctx.pixels_per_point();
                let limits = (shown - self.canvas_size).max(Vec2::ZERO) * 0.5 / shown;
                assert!((self.pan - unit.clamp(-limits, limits)).length() < 0.0001);
                assert!(!self.focus_overlay.enabled);
            }
            if step == 4 {
                assert_eq!(self.pan, *self.loupe_positions.get(&1).unwrap());
            }
            self.smoke.as_mut().unwrap().waiting = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
            return;
        }
        if std::env::var_os("FASTCULL_CROP_SMOKE").is_some() {
            let step = s.step;
            let waiting = s.waiting;
            let prepared = s.prepared;
            let elapsed = s.last.elapsed();
            if self.started.elapsed().as_secs() > 60 {
                panic!("crop smoke timeout at {step}");
            }
            if step >= 8 {
                assert!(self.error.is_none(), "{:?}", self.error);
                std::fs::write(
                    s.dir.join("crop-ok.txt"),
                    "Crop editor, rotation, XMP roundtrip and preview passed",
                )
                .unwrap();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
            if waiting || elapsed.as_millis() < 500 {
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
                return;
            }
            if self.native_size(self.current).is_none()
                || !self.photos[self.current].loaded
                || self.develop_pending(self.current)
            {
                self.request(self.current, Level::Full);
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
                return;
            }
            if !prepared {
                match step {
                    0 => {
                        if std::env::var_os("FASTCULL_IMPORT_CROP_SMOKE").is_some() {
                            let p = &self.photos[self.current];
                            assert_eq!(p.orientation(), 6);
                            assert_eq!(
                                p.values.crop,
                                Some(fastcull::crop::Crop {
                                    enabled: true,
                                    left: 200000,
                                    top: 100000,
                                    right: 800000,
                                    bottom: 900000,
                                    angle: 0,
                                })
                            );
                            if self.session.is_some() {
                                // Catalog-only crop must not be persisted just by viewing.
                                assert!(
                                    fastcull::xmp::read(&self.paths[self.current])
                                        .unwrap()
                                        .crop
                                        .is_none()
                                );
                            }
                        }
                    }
                    1 => self.begin_crop(),
                    2 => {
                        let e = self.crop_editor.as_mut().unwrap();
                        e.select_ratio("16 : 9".into(), Some(16. / 9.));
                        e.geometry.angle = 12.;
                        e.geometry.constrain(e.display());
                    }
                    3 => {
                        let e = self.crop_editor.as_mut().unwrap();
                        e.rotate(crate::crop_ui::clockwise(e.orientation));
                    }
                    4 => {
                        self.apply_crop();
                        assert!(self.crop_editor.is_none(), "{:?}", self.error);
                        assert_eq!(
                            fastcull::xmp::read(&self.paths[self.current]).unwrap().crop,
                            self.photos[self.current].values.crop
                        );
                    }
                    5 => self.begin_crop(),
                    6 => {
                        self.crop_editor = None;
                        self.grid = true;
                    }
                    7 => {
                        self.grid = false;
                        self.set_zoom(true);
                    }
                    _ => unreachable!(),
                }
                let s = self.smoke.as_mut().unwrap();
                s.prepared = true;
                s.last = Instant::now();
                ctx.request_repaint();
                return;
            }
            self.smoke.as_mut().unwrap().waiting = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
            ctx.request_repaint();
            return;
        }
        if self.started.elapsed().as_secs() > 60 {
            log::error!("smoke timeout");
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if s.step == 5 && self.stress_remaining > 0 {
            self.stress_remaining -= 1;
            self.zoom = self.stress_remaining > 90;
            self.go((self.stress_remaining * 37) % self.paths.len());
            self.grid = self.stress_remaining.is_multiple_of(9);
            log::info!(
                "stress remaining={} current={}",
                self.stress_remaining,
                self.current
            );
            ctx.request_repaint();
            return;
        }
        if s.waiting
            || s.last.elapsed().as_millis() < 500
            || !(if self.zoom {
                self.has_detail(self.current)
            } else {
                self.fit.items.contains_key(&self.current)
                    || self.full.items.contains_key(&self.current)
            })
            || !(self.photos[self.current].loaded
                || self.photos[self.current].metadata_error.is_some())
        {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
            return;
        }
        let step = s.step;
        let prepared = s.prepared;
        let features = std::env::var_os("FASTCULL_FEATURE_SMOKE").is_some();
        let folders = std::env::var_os("FASTCULL_FOLDER_SMOKE").is_some();
        let bridge_moves = std::env::var_os("FASTCULL_BRIDGE_MOVE_SMOKE").is_some();
        if bridge_moves && step >= 14 && self.mover.as_ref().is_some_and(|m| m.jobs > 0) {
            ctx.request_repaint_after(std::time::Duration::from_millis(40));
            return;
        }
        if features && prepared {
            let ready = self.compare.as_ref().is_none_or(|c| {
                c.indices.iter().enumerate().all(|(side, i)| {
                    if c.views[side].zoom > 0. {
                        self.has_detail(*i)
                    } else {
                        self.fit.items.contains_key(i) || self.full.items.contains_key(i)
                    }
                })
            });
            if !ready || (step == 10 && self.photos.iter().any(|p| !p.capture_indexed)) {
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
                return;
            }
            if step == 9 && !self.smoke.as_ref().unwrap().relative_link_tested {
                let c = self.compare.as_ref().unwrap();
                let offset = c.views[0].pan - c.views[1].pan;
                let ratio = c.views[0].zoom / c.views[1].zoom;
                self.zoom_compare(1, 1.25);
                self.move_view(Vec2::new(40., 20.), ctx.pixels_per_point());
                let c = self.compare.as_ref().unwrap();
                assert!((c.views[0].pan - c.views[1].pan - offset).length() < 0.00001);
                assert!((c.views[0].zoom / c.views[1].zoom - ratio).abs() < 0.00001);
                let views = c.views;
                self.compare.as_mut().unwrap().linked = false;
                self.move_view(Vec2::new(-20., 0.), ctx.pixels_per_point());
                assert_eq!(self.compare.as_ref().unwrap().views[0].pan, views[0].pan);
                self.compare.as_mut().unwrap().views = views;
                self.compare.as_mut().unwrap().linked = true;
                let s = self.smoke.as_mut().unwrap();
                std::fs::write(s.dir.join("relative-link.json"), format!(
                    "{{\"verified\":true,\"a\":{{\"zoom\":{},\"pan\":[{},{}]}},\"b\":{{\"zoom\":{},\"pan\":[{},{}]}},\"offset\":[{},{}]}}",
                    views[0].zoom, views[0].pan.x, views[0].pan.y,
                    views[1].zoom, views[1].pan.x, views[1].pan.y, offset.x, offset.y,
                )).unwrap();
                s.relative_link_tested = true;
                ctx.request_repaint();
                return;
            }
        }
        if step == 1 && self.zoom && self.zoom_started.is_none() && !s.cached_zoom_tested {
            self.set_zoom(false);
            self.set_zoom(true);
            self.smoke.as_mut().unwrap().cached_zoom_tested = true;
            ctx.request_repaint();
            return;
        }
        if step
            >= if bridge_moves {
                21
            } else if folders {
                19
            } else if features {
                13
            } else {
                5
            }
        {
            let dir = s.dir.clone();
            if bridge_moves {
                std::fs::write(
                    dir.join("moved-paths.txt"),
                    self.paths
                        .iter()
                        .enumerate()
                        .map(|(i, p)| {
                            format!("{i}\t{}\n", fastcull::handoff::encode(&p.to_string_lossy()))
                        })
                        .collect::<String>(),
                )
                .unwrap();
                assert!(self.error.is_none(), "{:?}", self.error);
                assert!(self.folder_editor.plan.moves.is_empty());
            }
            let _ = std::fs::write(
                dir.join("result.txt"),
                format!(
                    "first_draw={} current={} photos={} full={} fit={} thumbs={} fast_thumbs={} error={:?} stress_remaining={} elapsed_ms={:.0}",
                    self.first_draw,
                    self.current,
                    self.paths.len(),
                    self.full.items.len(),
                    self.fit.items.len(),
                    self.thumbs.items.len(),
                    self.fast_thumbs.items.len(),
                    self.error,
                    self.stress_remaining,
                    self.started.elapsed().as_secs_f64() * 1000.
                ),
            );
            if features {
                self.finish_close(
                    ctx,
                    if self.session.is_some() {
                        CloseChoice::Sync
                    } else {
                        CloseChoice::Direct
                    },
                );
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            return;
        }
        if !prepared {
            match step {
                1 => {
                    self.set_zoom(true);
                    self.pan = Vec2::new(0.09, 0.03);
                    if self.paths.len() > 1 {
                        let before = self.current;
                        for (key, expected) in [
                            (Key::ArrowRight, (before + 1).min(self.paths.len() - 1)),
                            (Key::ArrowLeft, before),
                        ] {
                            ctx.input_mut(|i| {
                                i.events.push(egui::Event::Key {
                                    key,
                                    physical_key: None,
                                    pressed: true,
                                    repeat: false,
                                    modifiers: egui::Modifiers::NONE,
                                })
                            });
                            self.keyboard(ctx);
                            assert_eq!(self.current, expected, "native 100% arrow navigation");
                            assert!(self.zoom, "navigation must preserve 100% zoom");
                            assert_eq!(
                                self.pan,
                                Vec2::new(0.09, 0.03),
                                "navigation must preserve relative anchor"
                            );
                        }
                        log::info!("native 100% arrow navigation verified");
                    }
                }
                2 => {
                    self.zoom = false;
                    self.grid = true;
                }
                3 => {
                    self.grid = false;
                    self.go(self.paths.len() - 1);
                }
                4 => {
                    self.rating(4);
                    self.label("Purple");
                    self.flag("reject");
                    self.rotate(1);
                }
                5 if features => {
                    self.zoom = false;
                    self.compare = None;
                    // Stress navigation ends on the first image in the grid.
                    // Continue on the rated photo, distinct from reference A.
                    self.grid = false;
                    self.go(self.paths.len() - 1);
                }
                6 if features => {
                    // The legacy LR pipe has no develop mailbox. Exercise the
                    // same guarded operation as the +1 button, including no-op.
                    self.adjust_exposure(3);
                }
                7 if features => {
                    let current = self.current;
                    self.compare = Some(Compare {
                        indices: [0, current],
                        views: [View::default(); 2],
                        active: 1,
                        linked: false,
                    });
                    self.grid = false;
                    self.zoom = false;
                }
                8 if features => {
                    let c = self.compare.as_mut().unwrap();
                    c.views[0] = View {
                        zoom: 1.,
                        pan: Vec2::new(0.05, 0.02),
                    };
                }
                9 if features => {
                    let c = self.compare.as_mut().unwrap();
                    c.views[1] = View {
                        zoom: 1.,
                        pan: Vec2::new(-0.06, 0.08),
                    };
                    // Alignment belongs to each photo. Enabling linking leaves it intact.
                    c.linked = true;
                    self.zoom = true;
                }
                10 if features => {
                    self.compare = None;
                    self.zoom = false;
                    self.filter_editor.open = true;
                    self.pool.start_index();
                    self.filters.selected.insert(
                        fastcull::filtering::Field::Rating,
                        [Some("4".into())].into(),
                    );
                    self.filter_dirty = true;
                }
                11 if features => {
                    self.filters.selected.insert(
                        fastcull::filtering::Field::Rating,
                        [Some("5".into())].into(),
                    );
                    self.filter_dirty = true;
                }
                12 if features => {
                    self.close_dialog = true;
                }
                13 if bridge_moves => {
                    assert!(self.folder_editor.direct && self.paths.len() >= 4);
                    self.close_dialog = false;
                    self.filter_editor.clear(&mut self.filters);
                    self.filter_editor.open = false;
                    self.folder_editor.open = true;
                    self.folder_editor.selected = None;
                    self.refilter();
                    self.go(0);
                    let root = self.paths[0].parent().unwrap().parent().unwrap().to_owned();
                    let target = self.folder_editor.create_folder(&root, "精选").unwrap();
                    self.folder_editor.stage(&[0], &target);
                    self.submit_moves();
                    assert_eq!(self.current, 1);
                }
                14 if bridge_moves => {
                    assert_eq!(
                        self.paths[0].parent(),
                        self.folder_editor.last_target.as_deref()
                    );
                    self.folder_editor.repeat_move(self.current, &self.visible);
                    self.submit_moves();
                    assert_eq!(self.current, 2);
                }
                15 if bridge_moves => {
                    let root = self.paths[0].parent().unwrap().parent().unwrap().to_owned();
                    let target = self.folder_editor.create_folder(&root, "批量").unwrap();
                    self.folder_editor.photos = [2, 3].into();
                    self.folder_editor.stage(&[2, 3], &target);
                    self.submit_moves();
                }
                16 if bridge_moves => {
                    self.go(0);
                    self.folder_editor.advance = false;
                    self.compare = Some(Compare {
                        indices: [0, 3],
                        views: [
                            View {
                                zoom: 1.,
                                pan: Vec2::new(0.05, 0.02),
                            },
                            View {
                                zoom: 1.,
                                pan: Vec2::new(-0.06, 0.08),
                            },
                        ],
                        active: 0,
                        linked: true,
                    });
                    let root = self.paths[0].parent().unwrap().parent().unwrap().to_owned();
                    let target = self.folder_editor.create_folder(&root, "再次移动").unwrap();
                    self.folder_editor.stage(&[0], &target);
                    self.submit_moves();
                }
                17 if bridge_moves => {
                    assert_eq!(self.compare.as_ref().unwrap().indices, [0, 3]);
                    assert_eq!(
                        self.compare.as_ref().unwrap().views[0].pan,
                        Vec2::new(0.05, 0.02)
                    );
                    self.rating(5);
                    self.adjust_exposure(1);
                    assert_eq!(fastcull::xmp::read(&self.paths[0]).unwrap().rating, Some(5));
                    assert!(self.paths[0].with_extension("xmp").is_file());
                    self.folder_editor.selected = self.paths[0].parent().map(PathBuf::from);
                    self.refilter();
                    assert_eq!(self.visible, [0]);
                }
                18 if bridge_moves => {
                    self.folder_editor.selected = None;
                    self.refilter();
                    self.folder_editor
                        .move_dialog(vec![2, 3], self.folder_editor.last_target.clone().unwrap());
                }
                19 if bridge_moves => {
                    self.folder_editor.dismiss_dialog();
                    if let Some(target) = std::env::var_os("FASTCULL_MOVE_SMOKE_CROSS") {
                        self.compare = None;
                        self.go(1);
                        self.rating(3);
                        self.go(0);
                        let target = PathBuf::from(target);
                        std::fs::create_dir_all(&target).unwrap();
                        self.folder_editor.stage(&[1], &target);
                        self.submit_moves();
                    }
                }
                20 if bridge_moves => {
                    self.compare = None;
                    self.go(1);
                    self.zoom = false;
                    if let Some(target) = std::env::var_os("FASTCULL_MOVE_SMOKE_CROSS") {
                        assert_eq!(
                            self.paths[1].parent(),
                            Some(PathBuf::from(target).as_path())
                        );
                    }
                    self.close_dialog = true;
                }
                13 if folders => {
                    self.close_dialog = false;
                    self.filter_editor.clear(&mut self.filters);
                    self.folder_editor.open = true;
                    self.folder_editor.selected = None;
                    let root = self.paths[0].parent().unwrap().parent().unwrap().to_owned();
                    let target = self.folder_editor.create_folder(&root, "精选").unwrap();
                    let indices = vec![0, self.paths.len() - 1];
                    self.folder_editor.photos = indices.iter().copied().collect();
                    assert!(self.folder_editor.stage(&indices, &target));
                    self.filter_dirty = true;
                    self.zoom = false;
                }
                14 if folders => {
                    let parent = self.paths[0].parent().unwrap().parent().unwrap().to_owned();
                    self.folder_editor.new_dialog(parent);
                }
                15 if folders => {
                    self.folder_editor.dismiss_dialog();
                    let target = self
                        .folder_editor
                        .plan
                        .moves
                        .values()
                        .next()
                        .unwrap()
                        .parent()
                        .unwrap()
                        .to_owned();
                    self.folder_editor.move_dialog(
                        self.folder_editor.selection(self.current, &self.visible),
                        target,
                    );
                }
                16 if folders => {
                    self.folder_editor.dismiss_dialog();
                    self.folder_editor.pending_dialog();
                }
                17 if folders => {
                    self.folder_editor.dismiss_dialog();
                    self.folder_editor.selected = Some(
                        self.folder_editor
                            .plan
                            .moves
                            .values()
                            .next()
                            .unwrap()
                            .parent()
                            .unwrap()
                            .to_owned(),
                    );
                    self.filter_dirty = true;
                }
                18 if folders => {
                    assert_eq!(self.visible.len(), 2);
                    self.close_dialog = true;
                }
                _ => {}
            }
            let s = self.smoke.as_mut().unwrap();
            s.prepared = true;
            s.last = Instant::now();
            ctx.request_repaint();
            return;
        }
        // Capture the next rendered frame after these state changes.
        if std::env::var_os("FASTCULL_TREE_SMOKE").is_some() && (step == 1 || step == 2) {
            let cursor = ctx.output(|o| o.cursor_icon);
            assert_eq!(
                cursor,
                if step == 1 {
                    egui::CursorIcon::Move
                } else {
                    egui::CursorIcon::NotAllowed
                }
            );
            assert!(self.folder_editor.take_requests().is_empty());
            log::info!("native folder-tree drag step={step} cursor={cursor:?}; no move submitted");
        }
        let s = self.smoke.as_mut().unwrap();
        s.waiting = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
        ctx.request_repaint();
    }
}
fn control_group(ui: &mut egui::Ui, width: f32, controls: impl FnOnce(&mut egui::Ui)) {
    ui.allocate_ui_with_layout(
        Vec2::new(width, ui.spacing().interact_size.y),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 4.;
            controls(ui);
        },
    );
}
pub(crate) fn rating_control(ui: &mut egui::Ui, rating: &mut u8, enabled: bool) -> bool {
    if let Some(new) = rating_buttons(ui, Some(*rating), enabled, true)
        && new != *rating
    {
        *rating = new;
        return true;
    }
    false
}
fn rating_buttons(
    ui: &mut egui::Ui,
    rating: Option<u8>,
    enabled: bool,
    toggle: bool,
) -> Option<u8> {
    let mut requested = None;
    for r in 1..=5 {
        if ui
            .add_enabled(
                enabled,
                egui::Button::new(if rating.is_some_and(|value| r <= value) {
                    "★"
                } else {
                    "☆"
                })
                .frame(false),
            )
            .on_hover_text(format!("设为 {r} 星（{r}）"))
            .clicked()
        {
            requested = Some(if toggle && rating == Some(r) { 0 } else { r });
        }
    }
    if ui
        .add_enabled(enabled, egui::Button::new("0").small())
        .on_hover_text("清除星级（0）")
        .clicked()
    {
        requested = Some(0);
    }
    requested
}
#[derive(Clone, Copy)]
enum CloseChoice {
    Sync,
    Direct,
    Recycle,
    Cancel,
}
fn close_confirmation<'a>(
    ctx: &egui::Context,
    session: bool,
    organizing: bool,
    pending_files: impl ExactSizeIterator<Item = &'a PathBuf>,
    error: Option<&str>,
) -> Option<CloseChoice> {
    let mut choice = None;
    let pending = pending_files.len();
    let modal = egui::Modal::new(egui::Id::new("close-confirmation"))
        .frame(egui::Frame::popup(&ctx.style()).inner_margin(22.))
        .show(ctx, |ui| {
            ui.set_width(440_f32.min((ctx.content_rect().width() - 88.).max(240.)));
            ui.spacing_mut().item_spacing = Vec2::new(12., 10.);
            ui.label(egui::RichText::new("关闭选片器").size(24.).strong());
            ui.add_space(4.);
            if pending > 0 {
                ui.label(egui::RichText::new(format!("退出时删除 {pending} 张已标记照片？")).size(18.));
                ui.label("照片和独有的 XMP／ACR 旁车会移到系统回收站。");
                for path in pending_files.take(5) {
                    if let Some(name) = path.file_name() {
                        ui.add(egui::Label::new(name.to_string_lossy()).truncate())
                            .on_hover_text(path.display().to_string());
                    }
                }
                if pending > 5 {
                    ui.weak(format!("另有 {} 张", pending - 5));
                }
            } else {
                ui.label(egui::RichText::new(if !session {
                "星级、旗标、颜色、曝光、高光、阴影、裁切与旋转已保存到照片元数据。"
            } else if organizing {
                "是否同步本次修改及文件整理计划到 Lightroom？"
            } else { "退出后自动同步本次全部修改到 Lightroom。" }).size(18.));
                ui.label(
                egui::RichText::new(if !session { "关闭后修改仍会保留。\n在其他软件中查看时，请刷新或重新读取照片元数据。" }
                    else if organizing { "同步星级、旗标、颜色、曝光、高光、阴影、裁切与旋转，并建立待整理分组。\n实际移动请在 LR 文件夹面板完成，保留原照片记录。" }
                    else { "包含星级、旗标、颜色、曝光、高光、阴影、裁切与旋转。\n只同步本次修改的字段，保留其他 LR 显影设置。" })
                    .size(14.)
                    .color(crate::appearance::palette(ctx).muted),
                );
            }
            ui.add_space(10.);
            ui.horizontal_wrapped(|ui| {
                for (text, action, width, enabled) in [
                    ("删除并关闭", CloseChoice::Recycle, 136., pending > 0),
                    (if organizing { "同步并整理后关闭" } else { "同步全部并关闭" }, CloseChoice::Sync, 176., session && pending == 0),
                    (if pending > 0 { "保留照片并关闭" } else if session { "仅关闭，稍后同步" } else { "直接关闭" }, CloseChoice::Direct, 152., true),
                    ("取消", CloseChoice::Cancel, 88., true),
                ] {
                    if !enabled { continue; }
                    let button = egui::Button::new(egui::RichText::new(text).size(16.))
                        .min_size(Vec2::new(width, 40.));
                    if ui.add(button).clicked() {
                        choice = Some(action);
                    }
                }
            });
            if let Some(e) = error {
                ui.colored_label(RED, egui::RichText::new(e).size(14.));
            }
        });
    choice.or_else(|| modal.should_close().then_some(CloseChoice::Cancel))
}
#[cfg(test)]
fn shortcut(ctx: &egui::Context, key: Key) -> bool {
    ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, key))
}
impl eframe::App for App {
    fn raw_input_hook(&mut self, ctx: &egui::Context, input: &mut egui::RawInput) {
        // Native visual regression on private fixtures only; no actual drop.
        if std::env::var_os("FASTCULL_TREE_SMOKE").is_none() {
            return;
        }
        let Some(smoke) = &self.smoke else {
            return;
        };
        let step = smoke.step;
        let Some(source) = self.paths.first().and_then(|p| p.parent()) else {
            return;
        };
        let parent = if step == 1 {
            let Some(target) = self
                .paths
                .iter()
                .filter_map(|p| p.parent())
                .find(|p| *p != source)
            else {
                return;
            };
            target
        } else {
            source
        };
        let Some(row) = ctx.read_response(egui::Id::new(("folder-row", &parent.to_path_buf())))
        else {
            return;
        };
        if step == 1 || step == 2 {
            if !egui::DragAndDrop::has_payload_of_type::<Vec<usize>>(ctx) {
                egui::DragAndDrop::set_payload(ctx, vec![0usize]);
                input.events.push(egui::Event::PointerButton {
                    pos: row.rect.center(),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            input
                .events
                .push(egui::Event::PointerMoved(row.rect.center()));
        } else {
            egui::DragAndDrop::clear_payload(ctx);
            input.events.push(egui::Event::PointerMoved(if step == 0 {
                row.rect.right_center() + Vec2::new(10., 0.)
            } else {
                egui::pos2(500., 30.)
            }));
            if step == 3 {
                input.events.push(egui::Event::PointerButton {
                    pos: egui::pos2(500., 30.),
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                });
            }
        }
    }
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if self.allow_close {
            self.settings.updates.on_exit();
        }
        if let Some(p) = &self.exposure_preview {
            p.destroy();
        }
    }
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        crate::appearance::sync_native_theme(ctx);
        self.settings.poll(ctx);
        self.folder_editor.drop_cursor = None;
        if ctx.input(|i| i.viewport().close_requested())
            && !self.allow_close
            && self.smoke.is_none()
            && std::env::var_os("FASTCULL_RAW_EDIT_SMOKE_DIR").is_none()
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.close_dialog = self.photo_job.is_none() && self.close_after_moves.is_none();
        }
        self.full.pinned = self.compare.as_ref().map(|c| c.indices[1 - c.active]);
        self.pool.reference(self.full.pinned);
        self.fit.pinned = self.full.pinned;
        self.startup_focus.update(ctx, frame);
        if !self.first_frame {
            log::info!(
                "first UI frame {:.1}ms",
                self.started.elapsed().as_secs_f64() * 1000.
            );
            self.first_frame = true;
            ctx.request_repaint();
        }
        self.receive_moves(ctx);
        self.receive_metadata();
        self.receive_photo_job(ctx);
        self.receive_develop();
        self.receive_index();
        // Start the session editor while the user is still examining the frame.
        // Its window/device/pipeline initialization is the dominant cold-open
        // cost; the open itself then reuses the same private stdin pipe.
        let prewarm_eligible = !self.raw_windows.busy()
            && !self.settings.disable_cull_raw
            && self.photo_job.is_none()
            && self.close_after_moves.is_none()
            && !self.grid
            && self.compare.is_none()
            && self.crop_editor.is_none()
            && !self.close_dialog
            && !self.visible.is_empty()
            && !self.moving(self.current)
            && self
                .photos
                .get(self.current)
                .is_some_and(|photo| photo.loaded && photo.metadata_error.is_none())
            && self
                .paths
                .get(self.current)
                .is_some_and(|path| crate::raw_editor::supported(path));
        let candidate = if self.raw_windows.busy() {
            // Closed editors release their buffers. Don't immediately run a
            // second speculative decode for the same photo after a save.
            self.raw_candidate
        } else {
            prewarm_eligible.then_some(self.current)
        };
        if candidate != self.raw_candidate {
            if self.raw_prewarmed {
                self.raw_windows.release_prime();
            }
            self.raw_prewarmed = false;
            self.raw_prewarm_at = None;
            self.raw_candidate = candidate;
        }
        if prewarm_eligible && !self.raw_prewarmed {
            let override_ms = std::env::var("FASTCULL_RAW_PREWARM_DELAY_MS")
                .ok()
                .and_then(|value| value.parse::<u64>().ok());
            let delay = override_ms.unwrap_or(500);
            let started = *self.raw_prewarm_at.get_or_insert_with(Instant::now);
            let elapsed = started.elapsed();
            if elapsed >= std::time::Duration::from_millis(delay) {
                self.raw_device_started = true;
                self.raw_prewarmed = true;
                // The culler is already developing this photo on its own GPU.
                // Only prewarm the editor device, never a second full scene.
                self.raw_windows.prewarm(None);
            } else {
                // Start just the hidden window, device and shaders once per
                // session. No image is read until the selection settles.
                if !self.raw_device_started
                    && override_ms.is_none()
                    && elapsed >= std::time::Duration::from_millis(100)
                {
                    self.raw_device_started = true;
                    self.raw_windows.prewarm(None);
                }
                let next = if !self.raw_device_started && override_ms.is_none() {
                    100
                } else {
                    delay
                };
                ctx.request_repaint_after(
                    std::time::Duration::from_millis(next).saturating_sub(elapsed),
                );
            }
        }
        if std::env::var_os("FASTCULL_RAW_EDIT_SMOKE_DIR").is_some()
            && !self.raw_smoke_started
            && self.photos[self.current].loaded
        {
            let delay = std::env::var("FASTCULL_RAW_SMOKE_DELAY_MS")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0);
            let started = *self.raw_smoke_at.get_or_insert_with(Instant::now);
            if started.elapsed() >= std::time::Duration::from_millis(delay) {
                self.raw_smoke_started = true;
                self.begin_raw(ctx);
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
            }
        }
        self.receive_raw();
        let raw_busy = self.raw_windows.busy();
        self.raw_parent_lock.update(frame, raw_busy);
        if raw_busy {
            #[cfg(any(windows, target_os = "macos"))]
            self.update_scenes(ctx);
            self.close_dialog = false;
            ctx.input_mut(|i| i.events.clear());
            if ctx.input(|i| i.viewport().close_requested()) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            }
            egui::CentralPanel::default().frame(egui::Frame::new().fill(crate::appearance::palette(ctx).canvas)).show(ctx, |ui| {
                ui.centered_and_justified(|ui| {
                    ui.label("RAW 编辑中 · 请在独立编辑窗口完成操作\n关闭编辑窗口时自动保存 XMP，之后恢复选片器");
                });
            });
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
            return;
        }
        if self.filter_dirty {
            self.refilter();
        }
        if !self.grid
            && !self.close_dialog
            && self.photo_job.is_none()
            && self.close_after_moves.is_none()
            && !egui::Popup::is_any_open(ctx)
            && !self.folder_editor.editing(ctx)
            && !self.filter_editor.editing(ctx)
        {
            self.focus_overlay.shortcut(ctx);
        }
        self.keyboard(ctx);
        self.receive(ctx);
        #[cfg(any(windows, target_os = "macos"))]
        self.update_scenes(ctx);
        if self.crop_requested && !self.close_dialog && self.photo_job.is_none() {
            self.begin_crop();
        }
        if self.crop_editor.is_some() {
            self.crop_workspace(ctx);
            self.smoke(ctx);
            return;
        }
        if self.filter_dirty {
            self.refilter();
        }
        egui::SidePanel::left("activity-rail")
            .exact_width(68.)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(crate::appearance::palette(ctx).rail)
                    .inner_margin(6.),
            )
            .show(ctx, |ui| {
                ui.add_space(8.);
                if navigation_button(
                    ui,
                    "文件夹",
                    self.folder_editor.open,
                    NavigationIcon::Folder,
                )
                .on_hover_text("文件夹树与照片整理")
                .clicked()
                {
                    self.folder_editor.open = !self.folder_editor.open;
                    if self.folder_editor.open {
                        self.filter_editor.open = false;
                    }
                }
                ui.add_space(6.);
                if navigation_button(ui, "筛选", self.filter_editor.open, NavigationIcon::Filter)
                    .on_hover_text("照片筛选 · Ctrl/Cmd+F")
                    .clicked()
                {
                    self.filter_editor.open = !self.filter_editor.open;
                    if self.filter_editor.open {
                        self.folder_editor.open = false;
                    }
                }
                ui.add_space(6.);
                let crop_enabled = !self.visible.is_empty()
                    && self.photos[self.current].loaded
                    && self.photos[self.current].metadata_error.is_none()
                    && !self.moving(self.current);
                if ui
                    .add_enabled_ui(crop_enabled, |ui| {
                        navigation_button(ui, "裁切", self.crop_requested, NavigationIcon::Crop)
                            .on_hover_text(if self.crop_requested {
                                "取消准备裁切 · Esc 或 T"
                            } else {
                                "裁切 · T\n自由裁切、锁定比例与旋转"
                            })
                    })
                    .inner
                    .clicked()
                {
                    self.toggle_crop_request();
                }
                if self.filters.active() {
                    ui.add_space(8.);
                    ui.colored_label(crate::appearance::palette(ctx).accent, "已筛选");
                }
                ui.add_space(6.);
                let raw_enabled =
                    crop_enabled && crate::raw_editor::supported(&self.paths[self.current]);
                if ui
                    .add_enabled_ui(raw_enabled, |ui| {
                        navigation_button(ui, "RAW 编辑", false, NavigationIcon::Raw).on_hover_text(
                            "独立 RAW 窗口 · 本地 LibRaw · 曝光、白平衡与色调 · sRGB",
                        )
                    })
                    .inner
                    .on_disabled_hover_text("当前照片暂不能编辑")
                    .clicked()
                {
                    self.begin_raw(ctx);
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    let id = egui::Id::new("culling-settings");
                    let response = navigation_button(
                        ui,
                        self.settings.updates.badge().unwrap_or("设置"),
                        egui::Popup::is_id_open(ctx, id),
                        NavigationIcon::Settings,
                    )
                    .on_hover_text("设置 · 外观、放大浏览与软件更新");
                    egui::Popup::menu(&response)
                        .id(id)
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                        .align(egui::RectAlign::RIGHT_END)
                        .show(|ui| {
                            egui::ScrollArea::vertical()
                                .max_height(ctx.content_rect().height() - 24.)
                                .show(ui, |ui| self.settings.menu(ui));
                        });
                });
            });
        egui::TopBottomPanel::top("hud")
            .frame(
                egui::Frame::new()
                    .fill(crate::appearance::palette(ctx).panel)
                    .inner_margin(egui::Margin::symmetric(16, 10)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("FastCull").strong().size(16.));
                            ui.label(
                                egui::RichText::new("/  选片工作台")
                                    .color(crate::appearance::palette(ctx).muted)
                                    .size(12.),
                            );
                        });
                        let position = self
                            .visible
                            .iter()
                            .position(|i| *i == self.current)
                            .map_or(0, |i| i + 1);
                        let mut summary = format!(
                            "{position} / {} 张  ·  全部 {} 张",
                            self.visible.len(),
                            self.paths.len()
                        );
                        if self.folder_editor.photos.len() > 1 {
                            let selected = self
                                .folder_editor
                                .visible_selection(self.current, &self.visible)
                                .len();
                            if selected > 1 {
                                summary.push_str(&format!("  ·  已选 {selected} 张"));
                            }
                        }
                        if !self.pending_deletions.is_empty() {
                            summary.push_str(&format!(
                                "  ·  待删除 {} 张",
                                self.pending_deletions.len()
                            ));
                        }
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(summary)
                                    .size(12.)
                                    .color(crate::appearance::palette(ctx).muted),
                            )
                            .truncate(),
                        );
                    });
                    ui.add_space(12.);
                    ui.separator();
                    let reserved = if self.session.is_none() { 90. } else { 0. };
                    let width = (ui.available_width() - reserved).max(20.);
                    ui.allocate_ui_with_layout(
                        Vec2::new(width, 44.),
                        egui::Layout::top_down(egui::Align::LEFT),
                        |ui| {
                            if !self.visible.is_empty() {
                                let name = self.paths[self.current]
                                    .file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy();
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(name.as_ref()).size(16.).strong(),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(self.paths[self.current].display().to_string());
                                if let Some(info) = &self.photos[self.current].info {
                                    let capture = &info.capture;
                                    let mut details = Vec::new();
                                    #[cfg(any(windows, target_os = "macos"))]
                                    if let Some(status) =
                                        self.scenes.status(self.current, self.zoom)
                                    {
                                        details.push(status.to_owned());
                                    }
                                    if let Some(iso) = capture.iso {
                                        details.push(format!("ISO {iso}"));
                                    }
                                    if let Some(aperture) = capture.aperture {
                                        details.push(format!("f/{aperture:.1}"));
                                    }
                                    if let Some(shutter) = capture.shutter.filter(|v| *v > 0.) {
                                        details.push(if shutter < 1. {
                                            format!("1/{:.0} s", 1. / shutter)
                                        } else {
                                            format!("{shutter:.1} s")
                                        });
                                    }
                                    if let Some(focal) = capture.focal {
                                        details.push(format!("{focal:.0} mm"));
                                    }
                                    let summary = if details.is_empty() {
                                        "未记录拍摄参数".to_owned()
                                    } else {
                                        details.join("  ·  ")
                                    };
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(summary)
                                                .size(12.)
                                                .color(crate::appearance::palette(ctx).muted),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(format!(
                                        "{}\n{}\n{}",
                                        capture.camera.as_deref().unwrap_or(""),
                                        capture.lens.as_deref().unwrap_or(""),
                                        capture.captured_at.as_deref().unwrap_or("")
                                    ));
                                } else {
                                    ui.weak("正在读取拍摄信息…");
                                }
                            }
                        },
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.session.is_none()
                            && ui
                                .button("新窗口")
                                .on_hover_text("打开另一批照片或文件夹")
                                .clicked()
                        {
                            match std::env::current_exe().and_then(|exe| {
                                std::process::Command::new(exe)
                                    .stdin(std::process::Stdio::null())
                                    .stdout(std::process::Stdio::null())
                                    .stderr(std::process::Stdio::null())
                                    .spawn()
                            }) {
                                Ok(_) => {}
                                Err(e) => self.error = Some(format!("打开新窗口失败：{e}")),
                            }
                        }
                    });
                });
                if let Some(e) = &self.error {
                    ui.colored_label(RED, e);
                }
                if self.crop_requested && self.develop_pending(self.current) {
                    ui.weak("正在等待 Lightroom 裁切和旋转信息，按 Esc 取消");
                }
                if !self.photo_status.is_empty() {
                    ui.label(&self.photo_status);
                }
                if !self.visible.is_empty()
                    && let Some(e) = &self.photos[self.current].metadata_error
                {
                    ui.colored_label(
                        RED,
                        format!(
                            "元数据读取/初始化失败，当前图片仍可浏览；评分暂不可用。按 R 重试：{e}"
                        ),
                    );
                }
                if let Some(session) = &self.session {
                    let stats = session.stats();
                    let done = stats.wrote + stats.kept + stats.error;
                    if stats.error > 0 {
                        ui.colored_label(
                            RED,
                            format!("{} 张照片未能读入 LR 评分，详情见日志", stats.error),
                        );
                    } else if done < session.len() {
                        ui.label(format!("后台读取 LR 评分：{done}/{}", session.len()));
                    }
                }
            });
        if self.filter_editor.open || self.folder_editor.open {
            egui::SidePanel::left("filters")
                .default_width(260.)
                .width_range(220.0..=360.0)
                .frame(
                    egui::Frame::new()
                        .fill(crate::appearance::palette(ctx).panel)
                        .inner_margin(12.),
                )
                .show(ctx, |ui| {
                    if self.folder_editor.open {
                        let height = if self.filter_editor.open {
                            ui.available_height() * 0.35
                        } else {
                            ui.available_height() - 220.
                        };
                        if self
                            .folder_editor
                            .show(ui, self.current, &self.visible, height)
                        {
                            self.refilter();
                        }
                        if self.filter_editor.open {
                            ui.separator();
                        }
                    }
                    if self.filter_editor.open {
                        self.pool.start_index();
                        let rows: Vec<_> = self
                            .folder_scope
                            .iter()
                            .map(|&i| self.photos[i].filter_row(&self.paths[i]))
                            .collect();
                        egui::ScrollArea::vertical()
                            .id_salt("metadata-filters")
                            .show(ui, |ui| {
                                if self.filter_editor.show(ui, &mut self.filters, &rows) {
                                    self.filter_dirty = true;
                                }
                            });
                    }
                });
        }
        if self.filter_dirty {
            self.refilter();
        }
        self.film_panel(ctx);
        egui::TopBottomPanel::bottom("toolbar")
            .frame(
                egui::Frame::new()
                    .fill(crate::appearance::palette(ctx).panel)
                    .inner_margin(egui::Margin::symmetric(10, 7)),
            )
            .show(ctx, |ui| self.toolbar(ui));
        if self.filter_dirty {
            self.refilter();
        }
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(crate::appearance::palette(ctx).canvas)
                    .inner_margin(4.),
            )
            .show(ctx, |ui| self.central(ui, ctx));
        if let Some(e) = self.exposure_preview.as_ref().and_then(|p| p.error()) {
            self.error = Some(format!("GPU 调光预览不可用：{e}"));
        }
        if self.folder_editor.dialogs(ctx) {
            self.filter_dirty = true;
        }
        self.submit_moves();
        self.photo_dialogs(ctx);
        if self.close_dialog
            && let Some(choice) = close_confirmation(
                ctx,
                self.session.is_some(),
                !self.folder_editor.plan.moves.is_empty(),
                self.pending_deletions.iter().map(|&i| &self.paths[i]),
                self.error.as_deref(),
            )
        {
            self.finish_close(ctx, choice);
        }
        // Foreground first; small preview work for visible cells; full prefetch only while loupe is active.
        if !self.grid && !self.visible.is_empty() {
            self.request(self.current, Level::Fit(self.fit_edge));
            if self.zoom {
                self.request(self.current, Level::Full);
            }
            // A brief pause on an already visible photo warms 100% on the
            // background worker. The foreground decoder remains available for
            // the next photo, even when this RAW needs sensor rendering.
            if !self.zoom
                && self.compare.is_none()
                && self.fit.items.contains_key(&self.current)
                && !self.has_detail(self.current)
                && !self.photos[self.current]
                    .image_errors
                    .contains_key(&Level::Full)
            {
                let idle = self.navigation_at.elapsed();
                let delay = self.pool.warm_delay(
                    &self.paths[self.current],
                    self.photos[self.current].info.as_ref(),
                );
                if idle >= delay {
                    self.pool.warm_full(self.current);
                } else {
                    ctx.request_repaint_after(delay - idle);
                }
            }
            let level = if self.zoom {
                Level::Full
            } else {
                Level::Fit(self.fit_edge)
            };
            let offsets: &[isize] = if self.compare.is_some() {
                &[]
            } else if self.zoom {
                self.pool
                    .loupe_offsets(self.full.items.get(&self.current).map(|t| t.bytes))
            } else {
                &[1, -1, 2, 3]
            };
            for &step in offsets {
                if let Some(i) = fastcull::filtering::step_visible(
                    &self.visible,
                    self.current,
                    self.direction * step,
                ) && i != self.current
                    && self.prefetched.insert((i, level))
                {
                    self.request(i, level);
                }
            }
        }
        if egui::DragAndDrop::has_payload_of_type::<Vec<usize>>(ctx) {
            ctx.set_cursor_icon(
                self.folder_editor
                    .drop_cursor
                    .unwrap_or(egui::CursorIcon::NotAllowed),
            );
        }
        // Opt-in end-to-end probe: lets the test observe input processing while
        // the independent RAW process is decoding, without timing GUI screenshots.
        if let Some(path) = std::env::var_os("FASTCULL_RAW_WINDOW_QA_FILE") {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            let _ = std::fs::write(path, format!("{stamp}\t{}\t{}", self.current, self.grid));
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
        self.smoke(ctx);
    }
}
fn paint_image(
    painter: &egui::Painter,
    t: &TextureHandle,
    area: Rect,
    orientation: u16,
    crop: Option<fastcull::crop::Crop>,
    native_size: Option<Vec2>,
) -> Rect {
    paint_adjusted(
        painter,
        Some(t),
        area,
        orientation,
        0.,
        Vec2::ZERO,
        1.,
        native_size.unwrap_or_else(|| t.size_vec2()),
        None,
        crop,
        false,
    )
}
fn preview_edge(size: Vec2, pixels_per_point: f32) -> u32 {
    // Keep 25% headroom over physical display pixels, with stable buckets so
    // resizing does not schedule a new decode for every single pixel change.
    let pixels = size.x.max(size.y) * pixels_per_point * 1.25;
    ((pixels / 256.).ceil() as u32 * 256).clamp(1024, 4096)
}
#[allow(clippy::too_many_arguments)]
fn paint_adjusted(
    painter: &egui::Painter,
    t: Option<&TextureHandle>,
    area: Rect,
    orientation: u16,
    zoom: f32,
    pan: Vec2,
    ppp: f32,
    original: Vec2,
    preview: Option<PreviewDraw>,
    crop: Option<fastcull::crop::Crop>,
    dng: bool,
) -> Rect {
    let crop = crop.unwrap_or_default();
    let size = crop.geometry(original, orientation).rect.size();
    let scale = if zoom > 0. {
        zoom / ppp
    } else {
        (area.width() / size.x).min(area.height() / size.y)
    };
    let extent = (size * scale - area.size()).max(Vec2::ZERO) * 0.5;
    let pan = Vec2::new(
        pan.x.clamp(-extent.x, extent.x),
        pan.y.clamp(-extent.y, extent.y),
    );
    let rect = Rect::from_center_size(area.center() + pan, size * scale);
    #[cfg(any(windows, target_os = "macos"))]
    let linear = preview.as_ref().is_some_and(|p| p.linear.is_some());
    #[cfg(not(any(windows, target_os = "macos")))]
    let linear = false;
    let logical = preview
        .as_ref()
        .and_then(|p| p.display.packed_source)
        .map_or_else(
            || t.map_or(original, TextureHandle::size_vec2),
            |[w, h]| Vec2::new(w as f32, h as f32),
        );
    let source = if dng && !linear && crop.matches_rendered_preview(original, logical) {
        fastcull::crop::Crop::default().raw_uvs(original)
    } else {
        crop.raw_uvs(original)
    };
    let uvs = fastcull::crop::order(orientation).map(|i| source[i]);
    paint_preview(painter, t, area, rect, uvs, preview);
    rect
}
fn paint_preview(
    painter: &egui::Painter,
    t: Option<&TextureHandle>,
    area: Rect,
    rect: Rect,
    uvs: [Pos2; 4],
    preview: Option<PreviewDraw>,
) {
    #[cfg(any(windows, target_os = "macos"))]
    if let Some(draw) = &preview
        && let Some(scene) = &draw.linear
    {
        draw.renderer
            .paint_linear(painter, area, rect, scene.clone(), uvs, draw.display);
        return;
    }
    let Some(t) = t else { return };
    if preview
        .as_ref()
        .is_none_or(|draw| draw.display.packed_source.is_none())
    {
        paint_uv(painter, t, rect, uvs);
    }
    if let Some(draw) = preview {
        draw.renderer
            .paint(painter, area, rect, t.id(), uvs, draw.display);
    }
}
pub(crate) fn paint_uv(painter: &egui::Painter, t: &TextureHandle, rect: Rect, uvs: [Pos2; 4]) {
    let mut mesh = egui::Mesh::with_texture(t.id());
    for (pos, uv) in fastcull::crop::corners(rect).into_iter().zip(uvs) {
        mesh.vertices.push(egui::epaint::Vertex {
            pos,
            uv,
            color: Color32::WHITE,
        });
    }
    mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    painter.add(egui::Shape::mesh(mesh));
}
fn save_png(path: &std::path::Path, size: [usize; 2], rgba: &[u8]) -> Result<()> {
    let file = std::fs::File::create(path)?;
    let mut encoder = png::Encoder::new(file, size[0] as u32, size[1] as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(rgba)?;
    Ok(())
}
enum NavigationIcon {
    Folder,
    Filter,
    Crop,
    Raw,
    Settings,
}
fn navigation_button(
    ui: &mut egui::Ui,
    label: &str,
    selected: bool,
    icon: NavigationIcon,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(56., 66.), egui::Sense::click());
    let painter = ui.painter();
    let palette = crate::appearance::palette(ui.ctx());
    let accent = palette.accent;
    let color = if selected { accent } else { palette.muted };
    if selected || response.hovered() {
        painter.rect_filled(
            rect.shrink(2.),
            8.,
            if selected {
                palette.selected
            } else {
                palette.hover
            },
        );
    }
    if selected {
        painter.rect_filled(
            Rect::from_min_size(rect.left_top() + Vec2::new(0., 12.), Vec2::new(2., 34.)),
            1.,
            accent,
        );
    }
    let origin = rect.center_top() + Vec2::new(-11., 13.);
    let points = match icon {
        NavigationIcon::Settings => {
            let center = origin + Vec2::splat(11.);
            painter.circle_stroke(center, 4., Stroke::new(1.6, color));
            (0..=32)
                .map(|step| {
                    let angle = std::f32::consts::TAU * step as f32 / 32.;
                    let radius = if matches!(step % 4, 1 | 2) { 11. } else { 8.5 };
                    center + Vec2::angled(angle) * radius
                })
                .collect()
        }
        NavigationIcon::Raw => vec![
            origin + Vec2::new(0., 22.),
            origin + Vec2::new(0., 2.),
            origin + Vec2::new(0., 22.),
            origin + Vec2::new(22., 22.),
            origin + Vec2::new(2., 20.),
            origin + Vec2::new(7., 17.),
            origin + Vec2::new(13., 7.),
            origin + Vec2::new(22., 3.),
        ],
        NavigationIcon::Filter => vec![
            origin,
            origin + Vec2::new(22., 0.),
            origin + Vec2::new(13., 10.),
            origin + Vec2::new(13., 19.),
            origin + Vec2::new(9., 21.),
            origin + Vec2::new(9., 10.),
            origin,
        ],
        NavigationIcon::Folder => vec![
            origin + Vec2::new(0., 3.),
            origin + Vec2::new(8., 3.),
            origin + Vec2::new(11., 7.),
            origin + Vec2::new(23., 7.),
            origin + Vec2::new(23., 21.),
            origin + Vec2::new(0., 21.),
            origin + Vec2::new(0., 3.),
        ],
        NavigationIcon::Crop => {
            painter.add(egui::Shape::line(
                vec![
                    origin + Vec2::new(0., 5.),
                    origin + Vec2::new(17., 5.),
                    origin + Vec2::new(17., 24.),
                ],
                Stroke::new(1.6, color),
            ));
            vec![
                origin + Vec2::new(5., 0.),
                origin + Vec2::new(5., 19.),
                origin + Vec2::new(24., 19.),
            ]
        }
    };
    painter.add(egui::Shape::line(points, Stroke::new(1.6, color)));
    painter.text(
        rect.center_bottom() - Vec2::new(0., 10.),
        egui::Align2::CENTER_BOTTOM,
        label,
        egui::FontId::proportional(12.),
        color,
    );
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}
pub(crate) fn configure(ctx: &egui::Context) {
    crate::appearance::configure(ctx);
    if let Some(font) = cjk_font() {
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert("cjk".into(), font.clone());
        fonts
            .families
            .get_mut(&egui::FontFamily::Proportional)
            .unwrap()
            .push("cjk".into());
        ctx.set_fonts(fonts);
    }
}
fn cjk_font() -> &'static Option<Arc<egui::FontData>> {
    static FONT: std::sync::OnceLock<Option<Arc<egui::FontData>>> = std::sync::OnceLock::new();
    FONT.get_or_init(|| {
        fastcull::platform::cjk_font_paths()
            .iter()
            .find_map(|path| std::fs::read(path).ok())
            .map(|bytes| Arc::new(egui::FontData::from_owned(bytes)))
    })
}
fn preload_fonts() {
    // Overlap font I/O with native window and graphics-driver initialization.
    std::thread::spawn(cjk_font);
}

// Create the window before filesystem enumeration. The same shell is also the
// standalone entry point, so a double click does not require command-line input.
struct Shell {
    settings: crate::settings::Settings,
    app: Option<App>,
    preview: Option<Arc<crate::exposure_preview::Preview>>,
    pending: Option<(Option<PathBuf>, Vec<PathBuf>)>,
    receiver: Option<std::sync::mpsc::Receiver<Result<Option<Vec<PathBuf>>>>>,
    error: Option<String>,
    frames: usize,
    focus: crate::focus::StartupFocus,
}
impl Shell {
    fn load(
        &mut self,
        ctx: &egui::Context,
        request: Option<PathBuf>,
        roots: Vec<PathBuf>,
        picker: Option<bool>,
    ) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.receiver = Some(rx);
        self.error = None;
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let started = Instant::now();
            let result = (|| -> Result<Option<Vec<PathBuf>>> {
                let roots = if let Some(file) = request {
                    let roots = crate::bridge_list::read(&file)?;
                    let _ = std::fs::remove_file(file);
                    roots
                } else if let Some(folder) = picker {
                    #[cfg(any(windows, target_os = "macos"))]
                    {
                        let dialog =
                            rfd::FileDialog::new().set_title("FastCull · 选择照片或文件夹");
                        let selected = if folder {
                            dialog.pick_folders()
                        } else {
                            dialog
                                .add_filter("RAW / JPEG", fastcull::formats::EXTENSIONS)
                                .pick_files()
                        };
                        let Some(paths) = selected else {
                            return Ok(None);
                        };
                        paths
                    }
                    #[cfg(not(any(windows, target_os = "macos")))]
                    {
                        let _ = folder;
                        anyhow::bail!("请将照片或文件夹拖入窗口");
                    }
                } else {
                    roots
                };
                crate::bridge_list::expand(roots).map(Some)
            })();
            log::info!(
                "startup discovery elapsed_ms={:.1}",
                started.elapsed().as_secs_f64() * 1000.
            );
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }
}
impl eframe::App for Shell {
    fn raw_input_hook(&mut self, ctx: &egui::Context, input: &mut egui::RawInput) {
        if let Some(app) = &mut self.app {
            app.raw_input_hook(ctx, input);
        }
    }
    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        if let Some(app) = &mut self.app {
            app.on_exit(gl);
        } else {
            self.settings.updates.on_exit();
        }
    }
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        crate::appearance::sync_native_theme(ctx);
        if let Some(app) = &mut self.app {
            app.update(ctx, frame);
            return;
        }
        self.settings.poll(ctx);
        self.focus.update(ctx, frame);
        self.frames += 1;
        if self.frames == 1 {
            log::info!("startup shell-first-frame");
        }
        if let Some((request, roots)) = self.pending.take() {
            self.load(ctx, request, roots, None);
        }
        if let Some(result) = self.receiver.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.receiver = None;
            match result {
                Ok(Some(paths)) => {
                    let mut app = App::from_context(ctx, self.preview.clone(), paths, None);
                    // Loading must not start another foreground-stealing window.
                    std::mem::swap(&mut app.startup_focus, &mut self.focus);
                    app.settings = std::mem::take(&mut self.settings);
                    app.enable_bridge_moves(ctx, crate::logger::directory().join("moves"));
                    self.app = Some(app);
                    ctx.request_repaint();
                    return;
                }
                Ok(None) => {}
                Err(e) => self.error = Some(format!("{e:#}")),
            }
        }
        egui::TopBottomPanel::top("welcome-header")
            .frame(
                egui::Frame::new()
                    .fill(crate::appearance::palette(ctx).panel)
                    .inner_margin(egui::Margin::symmetric(24, 14)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.strong("FastCull");
                    let update = ui.button(self.settings.updates.badge().unwrap_or("软件更新"));
                    egui::Popup::menu(&update)
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                        .show(|ui| self.settings.update_menu(ui));
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        crate::appearance::control,
                    );
                });
            });
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space((ui.available_height() * 0.23).max(30.));
                ui.label(egui::RichText::new("让好照片，脱颖而出").size(32.).strong());
                ui.add_space(14.);
                ui.label(
                    egui::RichText::new("快速浏览、标记与对比，专注每一次选择")
                        .size(15.)
                        .color(crate::appearance::palette(ctx).muted),
                );
                ui.add_space(30.);
                if self.receiver.is_some() || self.pending.is_some() || self.app.is_some() {
                    ui.spinner();
                    ui.label("正在整理照片列表…");
                } else {
                    let size = egui::vec2(180., 44.);
                    if ui
                        .add_sized(
                            size,
                            egui::Button::new(
                                egui::RichText::new("打开照片").color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(49, 102, 211)),
                        )
                        .clicked()
                    {
                        self.load(ctx, None, Vec::new(), Some(false));
                    }
                    ui.add_space(12.);
                    if ui
                        .add_sized(size, egui::Button::new("打开文件夹"))
                        .clicked()
                    {
                        self.load(ctx, None, Vec::new(), Some(true));
                    }
                    ui.add_space(22.);
                    ui.weak("也可以将照片或文件夹拖到这里");
                    ui.weak("ARW · CR2 · NEF · DNG · JPG / JPEG");
                    if let Some(error) = &self.error {
                        ui.add_space(16.);
                        ui.colored_label(RED, error);
                    }
                }
            });
        });
        if self.receiver.is_none() && self.app.is_none() {
            let dropped = ctx.input(|i| {
                i.raw
                    .dropped_files
                    .iter()
                    .filter_map(|f| f.path.clone())
                    .collect::<Vec<_>>()
            });
            if !dropped.is_empty() {
                self.load(ctx, None, dropped, None);
            }
        }
        if self.frames == 1 {
            ctx.request_repaint();
        }
        if std::env::var_os("FASTCULL_LAUNCHER_SMOKE").is_some() {
            for event in ctx.input(|i| i.raw.events.clone()) {
                if let egui::Event::Screenshot { image, .. } = event {
                    if let Some(dir) = std::env::var_os("FASTCULL_SMOKE_DIR") {
                        let bytes: Vec<u8> =
                            image.pixels.iter().flat_map(|p| p.to_array()).collect();
                        let _ =
                            save_png(&PathBuf::from(dir).join("launcher.png"), image.size, &bytes);
                    }
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            if self.frames == 2 {
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
            }
        }
    }
}
fn initial_window_size() -> [f32; 2] {
    if std::env::var_os("FASTCULL_SMOKE_DIR").is_some() {
        std::env::var("FASTCULL_SMOKE_SIZE")
            .ok()
            .and_then(|s| {
                s.split_once('x')
                    .and_then(|(w, h)| Some([w.parse::<f32>().ok()?, h.parse::<f32>().ok()?]))
            })
            .filter(|s| s.iter().all(|v| v.is_finite() && *v >= 480. && *v <= 4096.))
            .unwrap_or([1280., 850.])
    } else {
        [1280., 850.]
    }
}
fn run_shell(request: Option<PathBuf>, paths: Vec<PathBuf>) -> Result<()> {
    preload_fonts();
    if let Some(dir) = std::env::var_os("FASTCULL_SMOKE_DIR") {
        std::fs::create_dir_all(dir)?;
    }
    let pending = (request.is_some() || !paths.is_empty()).then_some((request, paths));
    log::info!("startup native-window begin");
    eframe::run_native(
        "FastCull",
        crate::graphics::native_options(
            egui::ViewportBuilder::default()
                .with_active(true)
                .with_inner_size(initial_window_size())
                .with_min_inner_size([640., 480.]),
        ),
        Box::new(move |cc| {
            configure(&cc.egui_ctx);
            let mut shell = Shell {
                settings: crate::settings::Settings::load(),
                app: None,
                preview: crate::graphics::exposure_preview(cc),
                pending,
                receiver: None,
                error: None,
                frames: 0,
                focus: crate::focus::StartupFocus::new(),
            };
            if let Some((request, roots)) = shell.pending.take() {
                shell.load(&cc.egui_ctx, request, roots, None);
            }
            Ok(Box::new(shell))
        }),
    )
    .map_err(|e| anyhow::anyhow!("GUI: {e}"))
}

pub fn run(paths: Vec<PathBuf>) -> Result<()> {
    run_standalone(paths)
}
pub fn run_bridge_request(file: PathBuf) -> Result<()> {
    run_shell(Some(file), Vec::new())
}
pub fn run_standalone(paths: Vec<PathBuf>) -> Result<()> {
    run_shell(None, paths)
}
pub fn run_state(items: Vec<state::Item>, manifest: Option<PathBuf>) -> Result<()> {
    preload_fonts();
    let started = Instant::now();
    let paths = items.iter().map(|i| i.path.clone()).collect();
    let session = Arc::new(Session::new(items));
    if let Some(path) = manifest {
        session.attach_manifest(path)?;
    }
    log::info!(
        "startup session-attached elapsed_ms={:.1}",
        started.elapsed().as_secs_f64() * 1000.
    );
    let result = run_session(paths, Some(session.clone()), false);
    session.close()?;
    if result.is_ok()
        && session
            .sync_on_exit
            .load(std::sync::atomic::Ordering::Relaxed)
    {
        session.request_sync()?;
    }
    result
}
fn run_session(paths: Vec<PathBuf>, session: Option<Arc<Session>>, bridge: bool) -> Result<()> {
    anyhow::ensure!(!paths.is_empty(), "empty photo list");
    if let Some(dir) = std::env::var_os("FASTCULL_SMOKE_DIR") {
        std::fs::create_dir_all(dir)?;
    }
    let keep_session = session.is_some();
    let windows = crate::raw_window::Windows::new(session.clone());
    let render_windows = windows.clone();
    let options = crate::graphics::native_options(
        egui::ViewportBuilder::default()
            .with_active(true)
            .with_inner_size(initial_window_size())
            .with_min_inner_size([640., 480.]),
    );
    log::info!("startup native-window begin");
    let result = eframe::run_native(
        "FastCull · RAW/JPEG",
        options,
        Box::new(move |cc| {
            let mut app = match session {
                Some(session) => App::new_session(cc, paths, Some(session)),
                None => App::new(cc, paths),
            };
            app.raw_windows = render_windows;
            if bridge {
                app.enable_bridge_moves(&cc.egui_ctx, crate::logger::directory().join("moves"));
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("GUI: {e}"));
    if keep_session {
        windows.finish()?;
    }
    result
}

#[cfg(all(test, windows))]
#[path = "cull_cache_tests.rs"]
mod cull_cache_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dng_baked_and_uncropped_previews_show_the_same_area() {
        let ctx = egui::Context::default();
        let crop = fastcull::crop::Crop {
            enabled: true,
            left: 100_000,
            top: 200_000,
            right: 900_000,
            bottom: 800_000,
            angle: 0,
        };
        let original = Vec2::new(6000., 4000.);
        for orientation in [1, 6, 8] {
            for zoom in [0., 1.] {
                let frame = |size, dng| {
                    let image = ctx.load_texture(
                        "dng",
                        egui::ColorImage::filled(size, Color32::WHITE),
                        TextureOptions::LINEAR,
                    );
                    let out = ctx.run(Default::default(), |ctx| {
                        let area = Rect::from_min_size(Pos2::ZERO, Vec2::new(600., 400.));
                        paint_adjusted(
                            &ctx.debug_painter(),
                            Some(&image),
                            area,
                            orientation,
                            zoom,
                            Vec2::new(20., -5.),
                            1.5,
                            original,
                            None,
                            Some(crop),
                            dng,
                        );
                    });
                    out.shapes
                        .iter()
                        .find_map(|s| match &s.shape {
                            egui::Shape::Mesh(m) if m.texture_id == image.id() => {
                                Some(m.vertices.clone())
                            }
                            _ => None,
                        })
                        .unwrap()
                };
                let baked = frame([640, 320], true);
                let full = frame([600, 400], true);
                let jpeg = frame([640, 320], false);
                let indices = fastcull::crop::order(orientation);
                for (j, i) in indices.into_iter().enumerate() {
                    assert_eq!(baked[j].pos, full[j].pos);
                    assert_eq!(
                        baked[j].uv,
                        fastcull::crop::Crop::default().raw_uvs(original)[i]
                    );
                    assert_eq!(full[j].uv, crop.raw_uvs(original)[i]);
                    assert_eq!(jpeg[j].uv, full[j].uv);
                }
            }
        }
    }
    #[test]
    fn catalog_crop_overrides_stale_xmp_but_never_later_user_edits() {
        let catalog = crate::exposure::Baseline {
            white_balance: None,
            exposure: None, // Older process version must not disable crop import.
            crop: Some(fastcull::crop::Crop {
                enabled: true,
                left: 100000,
                top: 200000,
                right: 900000,
                bottom: 800000,
                angle: 3000000,
            }),
            orientation: Some(6),
            ..Default::default()
        };
        let mut photo = Photo::default();
        photo.apply_develop_baseline(catalog);
        assert_eq!(photo.values.crop, catalog.crop);
        assert_eq!(photo.orientation(), 6);
        assert!(photo.develop_loaded);
        photo.crop_edited = true;
        photo.values.crop = Some(Default::default());
        photo.orientation_edited = true;
        photo.values.orientation = Some(8);
        photo.apply_develop_baseline(catalog);
        assert_eq!(photo.values.crop, Some(Default::default()));
        assert_eq!(photo.orientation(), 8);
        photo.crop_edited = false;
        photo.apply_develop_baseline(crate::exposure::Baseline {
            crop: Some(Default::default()),
            ..Default::default()
        });
        assert_eq!(photo.values.crop, Some(Default::default()));
    }
    #[test]
    fn cull_tone_catalog_baselines_and_reset_sync_only_edited_controls() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("catalog.ARW");
        std::fs::write(&raw, b"original RAW").unwrap();
        let paths = vec![raw.clone()];
        let manifest = dir.path().join("session.txt");
        fastcull::handoff::Manifest::new("tone-import".into(), &paths)
            .unwrap()
            .write(&manifest)
            .unwrap();
        let session = Arc::new(Session::new(vec![state::Item {
            path: raw.clone(),
            updates: Updates::default(),
        }]));
        session.attach_manifest(manifest.clone()).unwrap();
        std::fs::write(
            manifest.with_extension("exposure"),
            format!(
                "{}\t500000\t1\t0\t0\t0\t1000000\t1000000\t0\t-\t-\t-\t-43\t32\nEND\n",
                fastcull::handoff::encode(raw.to_str().unwrap())
            ),
        )
        .unwrap();
        let cc = eframe::CreationContext::_new_kittest(egui::Context::default());
        let mut app = App::new_session(&cc, paths, Some(session));
        app.photos[0].loaded = true;
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while app.baselines.get(&raw).is_none() && Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        app.receive_develop();
        let v = &app.photos[0].values;
        assert_eq!(
            (v.exposure, v.basic.highlights, v.basic.shadows),
            (Some(500000), Some(-43), Some(32))
        );
        assert!(!raw.with_extension("xmp").exists());
        let mut high = Updates::default();
        high.basic.highlights = Some(0);
        app.save(high);
        assert!(app.error.is_none());
        let disk = xmp::read(&raw).unwrap();
        assert_eq!(disk.basic.highlights, Some(0));
        assert_eq!(disk.basic.shadows, None);
        assert_eq!(
            fastcull::handoff::Manifest::read(&manifest)
                .unwrap()
                .entries[0]
                .basic_revisions,
            [0, 1, 0, 0, 0, 0, 0]
        );
        app.photos[0].apply_develop_baseline(app.baselines.get(&raw).unwrap());
        let values = &app.photos[0].values;
        assert_eq!(
            (values.basic.highlights, values.basic.shadows),
            (Some(0), Some(32))
        );
        let mut shadow = Updates::default();
        shadow.basic.shadows = Some(61);
        app.save(shadow);
        let entry = fastcull::handoff::Manifest::read(&manifest)
            .unwrap()
            .entries
            .remove(0);
        assert_eq!(entry.basic_revisions, [0, 1, 2, 0, 0, 0, 0]);
        assert_eq!(entry.revisions[3], 0);
        assert_eq!(std::fs::read(raw).unwrap(), b"original RAW");
    }
    #[test]
    fn asynchronous_catalog_crop_waits_for_metadata_and_does_not_create_an_edit() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("catalog.ARW");
        std::fs::write(&raw, b"original RAW").unwrap();
        let paths = vec![raw.clone()];
        let manifest = dir.path().join("session.txt");
        fastcull::handoff::Manifest::new("crop-import".into(), &paths)
            .unwrap()
            .write(&manifest)
            .unwrap();
        let session = Arc::new(Session::new(vec![state::Item {
            path: raw.clone(),
            updates: Updates::default(),
        }]));
        session.attach_manifest(manifest.clone()).unwrap();
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new_session(&cc, paths, Some(session));
        app.photos[0].full_size = Some(Vec2::new(6000., 4000.));
        app.photos[0].loaded = true;
        app.begin_crop();
        assert!(app.crop_requested && app.crop_editor.is_none());
        let _ = ctx.run(key_input(&[Key::Escape]), |ctx| app.keyboard(ctx));
        assert!(!app.crop_requested && !app.close_dialog);
        app.toggle_crop_request();
        assert!(app.crop_requested);
        app.toggle_crop_request();
        assert!(!app.crop_requested);
        app.rotate(1);
        assert_eq!(app.error.as_deref(), Some(ROTATION_PENDING));
        app.photos[0].loaded = false;
        std::fs::write(
            manifest.with_extension("exposure"),
            format!(
                "{}\t-\t6\t1\t100000\t200000\t900000\t800000\t0\nEND\n",
                fastcull::handoff::encode(raw.to_str().unwrap())
            ),
        )
        .unwrap();
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while app.baselines.get(&raw).is_none() && Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(app.baselines.get(&raw).is_some());
        app.receive_develop();
        assert!(app.photos[0].values.crop.is_none());
        app.photos[0].loaded = true;
        app.receive_develop();
        assert!(app.error.is_none() && app.crop_editor.is_none() && !app.crop_requested);
        let crop = app.photos[0].values.crop.unwrap();
        assert_eq!((crop.left, crop.bottom), (100000, 800000));
        app.begin_crop();
        let editor = app.crop_editor.as_ref().unwrap();
        assert_eq!(editor.orientation, 6);
        assert_eq!(editor.value(), crop);
        assert_eq!(
            fastcull::handoff::Manifest::read(&manifest)
                .unwrap()
                .revision,
            0
        );
        assert!(!raw.with_extension("xmp").exists());
        assert_eq!(std::fs::read(raw).unwrap(), b"original RAW");
    }
    #[test]
    fn thumbnail_bounds_do_not_change_when_full_geometry_arrives() {
        for film in [false, true] {
            for orientation in [1, 6] {
                for crop in [
                    None,
                    Some(fastcull::crop::Crop {
                        enabled: true,
                        left: 200_000,
                        top: 100_000,
                        right: 800_000,
                        bottom: 900_000,
                        angle: 12_000_000,
                    }),
                ] {
                    let ctx = egui::Context::default();
                    let cc = eframe::CreationContext::_new_kittest(ctx.clone());
                    let mut app = App::new(&cc, vec![PathBuf::from("fixture.ARW")]);
                    app.photos[0].values.orientation = Some(orientation);
                    app.photos[0].values.crop = crop;
                    let thumb = ctx.load_texture(
                        "thumb",
                        egui::ColorImage::filled([160, 120], Color32::WHITE),
                        TextureOptions::LINEAR,
                    );
                    let id = thumb.id();
                    app.thumbs.insert(0, thumb, 0);
                    let mut vertices = Vec::new();
                    for full_size in [None, Some(Vec2::new(6192., 4128.))] {
                        app.photos[0].full_size = full_size;
                        let output = ctx.run(egui::RawInput::default(), |ctx| {
                            egui::CentralPanel::default()
                                .show(ctx, |ui| app.cell(ui, 0, Vec2::new(200., 180.), film));
                        });
                        let mesh = output
                            .shapes
                            .iter()
                            .find_map(|s| match &s.shape {
                                egui::Shape::Mesh(m) if m.texture_id == id => Some(m),
                                _ => None,
                            })
                            .unwrap();
                        vertices.push(
                            mesh.vertices
                                .iter()
                                .map(|v| (v.pos, v.uv))
                                .collect::<Vec<_>>(),
                        );
                    }
                    assert_eq!(
                        vertices[0], vertices[1],
                        "film={film}, orientation={orientation}, crop={crop:?}"
                    );
                }
            }
        }
    }
    #[test]
    fn fit_preview_tracks_physical_canvas_with_headroom_and_stable_buckets() {
        assert_eq!(preview_edge(Vec2::new(944., 612.), 1.), 1280);
        assert_eq!(preview_edge(Vec2::new(945., 613.), 1.), 1280);
        assert_eq!(preview_edge(Vec2::new(944., 612.), 2.), 2560);
        assert_eq!(preview_edge(Vec2::new(3800., 2100.), 1.), 4096);
    }
    fn wait_moves(app: &mut App, ctx: &egui::Context) {
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while app.mover.as_ref().unwrap().jobs > 0 {
            app.receive_moves(ctx);
            assert!(Instant::now() < deadline, "move queue stalled");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        app.refilter();
        assert!(app.error.is_none(), "{:?}", app.error);
    }
    #[test]
    fn crop_draft_cancel_save_failure_and_relocated_edit_keep_correct_identity() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("a.ARW");
        std::fs::write(&raw, b"original RAW").unwrap();
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(&cc, vec![raw.clone()]);
        app.enable_bridge_moves(&ctx, dir.path().join("journal"));
        app.photos[0].loaded = true;
        app.photos[0].full_size = Some(Vec2::new(6000., 4000.));
        app.begin_crop();
        app.crop_editor
            .as_mut()
            .unwrap()
            .select_ratio("1:1".into(), Some(1.));
        assert!(!raw.with_extension("xmp").exists());
        app.crop_editor = None; // Cancel discards the draft, preserving original bytes.
        assert!(!raw.with_extension("xmp").exists());
        app.begin_crop();
        app.crop_editor
            .as_mut()
            .unwrap()
            .select_ratio("16:9".into(), Some(16. / 9.));
        let expected = app.crop_editor.as_ref().unwrap().value();
        app.apply_crop();
        assert!(app.crop_editor.is_none());
        assert_eq!(xmp::read(&raw).unwrap().crop, Some(expected));
        let dest = dir.path().join("精选");
        std::fs::create_dir(&dest).unwrap();
        app.folder_editor.stage(&[0], &dest);
        app.submit_moves();
        wait_moves(&mut app, &ctx);
        let moved = dest.join("a.ARW");
        assert_eq!(app.paths[0], moved);
        app.begin_crop();
        assert_eq!(app.crop_editor.as_ref().unwrap().value(), expected);
        app.crop_editor
            .as_mut()
            .unwrap()
            .select_ratio("1:1".into(), Some(1.));
        app.apply_crop();
        let saved = xmp::read(&moved).unwrap().crop;
        assert_ne!(saved, Some(expected));
        assert!(!raw.with_extension("xmp").exists());
        assert_eq!(app.photos[0].values.crop, saved);
        std::fs::write(moved.with_extension("xmp"), "<broken>").unwrap();
        app.begin_crop();
        app.apply_crop();
        assert!(app.crop_editor.is_some());
        assert!(app.error.is_some());
        assert_eq!(app.photos[0].values.crop, saved);
        assert_eq!(
            std::fs::read_to_string(moved.with_extension("xmp")).unwrap(),
            "<broken>"
        );
    }
    #[test]
    fn bridge_continuous_batch_and_second_move_keep_photo_identity_and_new_xmp_path() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        std::fs::create_dir(&source).unwrap();
        let paths: Vec<_> = (0..4).map(|i| source.join(format!("{i}.ARW"))).collect();
        for p in &paths {
            std::fs::write(p, "unchanged raw").unwrap();
        }
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(&cc, paths.clone());
        app.enable_bridge_moves(&ctx, dir.path().join("journal"));
        for p in &mut app.photos {
            p.loaded = true;
            p.exposure_base = Some(0);
        }
        app.rating(2);
        let dest = app.folder_editor.create_folder(dir.path(), "精选").unwrap();
        app.folder_editor.stage(&[0], &dest);
        app.submit_moves();
        assert_eq!(app.current, 1);
        app.folder_editor.repeat_move(1, &app.visible);
        app.submit_moves();
        assert_eq!(app.current, 2);
        app.go(0);
        app.rating(5); // queued photos cannot write at their old path.
        {
            let locations = app.pool.locations();
            let location = locations[0].read().unwrap();
            assert_eq!(xmp::read(&location).unwrap().rating, Some(2));
        }
        wait_moves(&mut app, &ctx);
        assert_eq!(app.paths[0], dest.join("0.ARW"));
        assert_eq!(app.paths[1], dest.join("1.ARW"));
        app.go(0);
        app.rating(4);
        assert_eq!(xmp::read(&app.paths[0]).unwrap().rating, Some(4));
        assert!(!paths[0].with_extension("xmp").exists());
        let batch = app.folder_editor.create_folder(dir.path(), "批量").unwrap();
        app.folder_editor.stage(&[2, 3], &batch);
        app.submit_moves();
        wait_moves(&mut app, &ctx);
        app.folder_editor.selected = Some(dest.clone());
        app.refilter();
        assert_eq!(app.visible, [0, 1]);
        app.folder_editor.selected = None;
        app.refilter();
        app.go(0);
        app.compare = Some(Compare {
            indices: [0, 3],
            views: [
                View {
                    zoom: 1.,
                    pan: Vec2::new(30., 40.),
                },
                View {
                    zoom: 1.,
                    pan: Vec2::new(10., 20.),
                },
            ],
            active: 0,
            linked: true,
        });
        let again = app
            .folder_editor
            .create_folder(dir.path(), "再移动")
            .unwrap();
        app.folder_editor.advance = false;
        app.folder_editor.stage(&[0], &again);
        app.submit_moves();
        wait_moves(&mut app, &ctx);
        assert_eq!(app.compare.as_ref().unwrap().indices, [0, 3]);
        assert_eq!(
            app.compare.as_ref().unwrap().views[0].pan,
            Vec2::new(30., 40.)
        );
        app.rating(5);
        assert_eq!(xmp::read(&app.paths[0]).unwrap().rating, Some(5));
        assert!(!dest.join("0.ARW").exists());
        for p in app.paths.iter() {
            assert_eq!(std::fs::read(p).unwrap(), b"unchanged raw");
        }
    }
    #[test]
    fn bridge_close_waits_for_pending_jobs_and_text_focus_keeps_m_for_typing() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("one.ARW");
        std::fs::write(&raw, "raw").unwrap();
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(&cc, vec![raw]);
        app.enable_bridge_moves(&ctx, dir.path().join("journal"));
        let target = app
            .folder_editor
            .create_folder(dir.path(), "target")
            .unwrap();
        let locations = app.pool.locations();
        let held = locations[0].read().unwrap(); // deterministic in-flight job.
        ctx.begin_pass(egui::RawInput::default());
        ctx.memory_mut(|m| m.request_focus(egui::Id::new("folder-search")));
        app.folder_editor.last_target = Some(target.clone());
        ctx.input_mut(|i| {
            i.events.push(egui::Event::Key {
                key: Key::M,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            })
        });
        app.keyboard(&ctx);
        assert_eq!(app.mover.as_ref().unwrap().jobs, 0);
        ctx.memory_mut(|m| m.surrender_focus(egui::Id::new("folder-search")));
        app.folder_editor.stage(&[0], &target);
        app.submit_moves();
        app.finish_close(&ctx, CloseChoice::Direct);
        assert!(!app.allow_close);
        assert!(matches!(app.close_after_moves, Some(CloseChoice::Direct)));
        drop(held);
        wait_moves(&mut app, &ctx);
        assert!(app.allow_close);
        let _ = ctx.end_pass();
    }
    #[test]
    fn folder_plan_filtering_and_grading_keep_original_photo_identity() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("上午");
        let b = dir.path().join("下午");
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let paths = vec![a.join("a.ARW"), b.join("b.ARW")];
        for p in &paths {
            std::fs::write(p, "unchanged raw").unwrap();
        }
        let manifest = dir.path().join("session.txt");
        fastcull::handoff::Manifest::new("folder-test".into(), &paths)
            .unwrap()
            .write(&manifest)
            .unwrap();
        let session = Arc::new(Session::new(
            paths
                .iter()
                .map(|p| state::Item {
                    path: p.clone(),
                    updates: Updates {
                        rating: Some(4),
                        ..Default::default()
                    },
                })
                .collect(),
        ));
        session.attach_manifest(manifest.clone()).unwrap();
        for i in 0..2 {
            session.initialize(i).unwrap();
        }
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx);
        let mut app = App::new_session(&cc, paths.clone(), Some(session));
        assert!(app.filter_editor.open);
        assert!(!app.folder_editor.open);
        for p in &mut app.photos {
            p.loaded = true;
            p.exposure_base = Some(100000);
        }
        let dest = app.folder_editor.create_folder(dir.path(), "精选").unwrap();
        assert!(app.folder_editor.stage(&[1], &dest));
        app.folder_editor.selected = Some(dest.clone());
        app.filters.selected.insert(
            fastcull::filtering::Field::Rating,
            [Some("4".into())].into(),
        );
        app.refilter();
        assert_eq!(app.visible, [1]);
        assert_eq!(app.current, 1);
        app.rating(5);
        app.adjust_exposure(1);
        assert_eq!(xmp::read(&paths[0]).unwrap().rating, Some(4));
        assert_eq!(xmp::read(&paths[1]).unwrap().rating, Some(5));
        assert_eq!(xmp::read(&paths[1]).unwrap().exposure, Some(433333));
        assert!(!dest.join("b.ARW").exists());
        let rows = fastcull::handoff::Manifest::read(&manifest)
            .unwrap()
            .rows_since(0);
        assert_eq!(rows[0].0, paths[1]);
        assert_eq!(std::fs::read(&paths[1]).unwrap(), b"unchanged raw");
        app.folder_editor.selected = None;
        app.filters = Default::default();
        app.refilter();
        assert_eq!(app.visible, [0, 1]);
    }
    #[test]
    fn rating_counts_follow_folder_selection_with_an_active_threshold() {
        let dir = tempfile::tempdir().unwrap();
        for (name, rating, flag) in [
            ("上午/a.jpg", 0, None),
            ("上午/b.jpg", 1, None),
            ("上午/湖边/c.jpg", 5, Some("pick")),
            ("下午/d.jpg", 3, None),
        ] {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, include_bytes!("../tests/fixtures/tiny.jpg")).unwrap();
            xmp::write(
                &path,
                &Updates {
                    rating: Some(rating),
                    flag: flag.map(str::to_owned),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let paths = crate::bridge_list::expand(vec![dir.path().to_owned()]).unwrap();
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(&cc, paths);
        app.filters.comparison = fastcull::filtering::Comparison::AtLeast;
        ctx.style_mut(|style| style.animation_time = 0.);
        let mut frame = eframe::Frame::_new_kittest();
        let mut draw = |app: &mut App, events| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280., 900.))),
                events,
                ..Default::default()
            };
            ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut frame))
                .shapes
                .into_iter()
                .filter_map(|shape| match shape.shape {
                    egui::Shape::Text(t) => {
                        Some((t.galley.text().to_owned(), t.pos + t.galley.size() / 2.))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while app.photos.iter().any(|p| !p.loaded || !p.capture_indexed) {
            assert!(Instant::now() < deadline, "photo metadata did not load");
            draw(&mut app, vec![]);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let mut click = |app: &mut App, label: &str| {
            let (_, pos) = draw(app, vec![])
                .into_iter()
                .find(|(text, _)| text == label)
                .unwrap_or_else(|| panic!("missing control {label}"));
            let mut events = vec![egui::Event::PointerMoved(pos)];
            for pressed in [true, false] {
                events.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            draw(app, events);
            draw(app, vec![])
        };
        let count = |texts: &[(String, Pos2)], label: &str| {
            let i = texts
                .iter()
                .position(|(text, _)| text == label)
                .unwrap_or_else(|| panic!("missing filter {label}"));
            texts[i + 1].0.parse::<usize>().unwrap()
        };
        let counts = |texts: &[(String, Pos2)]| {
            ["未评级 (0)", "1 星", "2 星", "3 星", "4 星", "5 星"].map(|label| count(texts, label))
        };

        assert_eq!(counts(&click(&mut app, "1 星")), [1, 1, 0, 1, 0, 1]);
        click(&mut app, "文件夹");
        click(&mut app, "上午");
        assert_eq!(app.visible, [1, 2]);
        assert_eq!(counts(&click(&mut app, "筛选")), [1, 1, 0, 0, 0, 1]);
        let flags = click(&mut app, "旗标");
        assert_eq!(count(&flags, "未标记"), 1);
        assert_eq!(count(&flags, "拾取"), 1);
        click(&mut app, "文件夹");
        click(&mut app, "包含子文件夹");
        let direct = click(&mut app, "筛选");
        assert_eq!(counts(&direct), [1, 1, 0, 0, 0, 0]);
        assert_eq!(count(&direct, "拾取"), 0);
        click(&mut app, "文件夹");
        click(&mut app, "下午");
        assert_eq!(counts(&click(&mut app, "筛选")), [0, 0, 0, 1, 0, 0]);
        click(&mut app, "文件夹");
        click(&mut app, "全部照片   4");
        assert_eq!(counts(&click(&mut app, "筛选")), [1, 1, 0, 1, 0, 1]);
        assert_eq!(app.visible, [1, 2, 3]);
    }
    #[test]
    fn folder_search_and_multiple_selection_do_not_grade_or_close_photos() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(&cc, vec![PathBuf::from("a.ARW"), PathBuf::from("b.ARW")]);
        ctx.begin_pass(key_input(&[Key::Q, Key::Num5]));
        ctx.memory_mut(|m| m.request_focus(egui::Id::new("folder-search")));
        app.keyboard(&ctx);
        assert!(!app.close_dialog);
        assert_eq!(app.current, 0);
        let _ = ctx.end_pass();
        app.visible = vec![1];
        ctx.begin_pass(egui::RawInput::default());
        ctx.memory_mut(|m| m.surrender_focus(egui::Id::new("folder-search")));
        ctx.input_mut(|i| {
            i.events.push(egui::Event::Key {
                key: Key::A,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            })
        });
        app.keyboard(&ctx);
        assert_eq!(
            app.folder_editor.photos.iter().copied().collect::<Vec<_>>(),
            [1]
        );
        let _ = ctx.end_pass();
    }
    #[test]
    fn minimum_window_with_filters_keeps_toolbar_bounded() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(&cc, vec![PathBuf::from("photo.ARW")]);
        app.photos[0].loaded = true;
        app.photos[0].exposure_base = Some(100000);
        let mut height = 0.;
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640., 480.))),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::SidePanel::left("review-filters")
                .exact_width(242.)
                .show(ctx, |_| {});
            height = egui::TopBottomPanel::bottom("review-controls")
                .show(ctx, |ui| app.toolbar(ui))
                .response
                .rect
                .height();
        });
        assert!(
            height <= 112.,
            "Toolbar takes {height} px and crowds the image"
        );
    }
    #[test]
    fn marking_for_deletion_does_not_resize_the_loupe() {
        let fixture = tempfile::tempdir().unwrap();
        for size in [
            Vec2::new(640., 480.),
            Vec2::new(720., 540.),
            Vec2::new(1280., 850.),
        ] {
            let ctx = egui::Context::default();
            let cc = eframe::CreationContext::_new_kittest(ctx.clone());
            let mut app = App::new(&cc, vec![fixture.path().join("photo.ARW")]);
            app.photos[0].loaded = true;
            app.photos[0].full_size = Some(Vec2::new(32., 128.));
            let texture = ctx.load_texture(
                "portrait-fixture",
                egui::ColorImage::filled([32, 128], Color32::WHITE),
                TextureOptions::LINEAR,
            );
            let id = texture.id();
            app.full.insert(0, texture, 0);
            let mut frame = eframe::Frame::_new_kittest();
            let mut draw = |app: &mut App, delete_pressed: Option<bool>| {
                let mut input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
                    ..Default::default()
                };
                if let Some(pressed) = delete_pressed {
                    input.events.push(egui::Event::Key {
                        key: Key::Delete,
                        physical_key: None,
                        pressed,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
                let output = ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut frame));
                let image = output
                    .shapes
                    .iter()
                    .find_map(|shape| match &shape.shape {
                        egui::Shape::Mesh(mesh) if mesh.texture_id == id => {
                            Some(mesh.calc_bounds())
                        }
                        _ => None,
                    })
                    .expect("portrait is drawn");
                (app.canvas_size, image)
            };
            let _ = draw(&mut app, None);
            let before = draw(&mut app, None);
            let marked = draw(&mut app, Some(true));
            assert_eq!(app.pending_deletions, [0].into());
            assert_eq!(
                before, marked,
                "marking at {size:?} changed the canvas or image"
            );
            assert_eq!(before, draw(&mut app, Some(false)));
            assert_eq!(
                before,
                draw(&mut app, Some(true)),
                "clearing the mark at {size:?}"
            );
            assert!(app.pending_deletions.is_empty());
        }
    }

    #[test]
    fn filmstrip_wheel_respects_hover_drag_dialog_filter_and_comparison() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(
            &cc,
            (0..8)
                .map(|i| PathBuf::from(format!("film-{i}.ARW")))
                .collect(),
        );
        app.visible = vec![0, 2, 4, 6];
        let frame = |app: &mut App, pos: Pos2, extra: Vec<egui::Event>| {
            let mut input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800., 600.))),
                ..Default::default()
            };
            input.events.push(egui::Event::PointerMoved(pos));
            input.events.extend(extra);
            let _ = ctx.run(input, |ctx| {
                app.film_panel(ctx);
            });
        };
        let wheel = |delta| egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: Vec2::new(0., delta),
            modifiers: egui::Modifiers::NONE,
        };
        let inside = Pos2::new(400., 560.);
        frame(&mut app, inside, vec![]);
        frame(&mut app, inside, vec![wheel(-1.)]);
        assert_eq!(app.current, 2);
        frame(&mut app, Pos2::new(400., 100.), vec![wheel(-1.)]);
        assert_eq!(app.current, 2);
        app.close_dialog = true;
        frame(&mut app, inside, vec![wheel(-1.)]);
        assert_eq!(app.current, 2);
        app.close_dialog = false;
        frame(
            &mut app,
            inside,
            vec![
                egui::Event::PointerButton {
                    pos: inside,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                wheel(-1.),
            ],
        );
        assert_eq!(app.current, 2);
        frame(
            &mut app,
            inside,
            vec![egui::Event::PointerButton {
                pos: inside,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        app.go(2);
        app.compare = Some(Compare {
            indices: [2, 4],
            views: [View::default(); 2],
            active: 0,
            linked: true,
        });
        frame(&mut app, inside, vec![wheel(-1.)]);
        assert_eq!(app.current, 6);
        assert_eq!(app.compare.as_ref().unwrap().indices, [6, 4]);
        frame(&mut app, inside, vec![wheel(-1.)]);
        assert_eq!(app.current, 6);
    }

    #[test]
    fn filmstrip_border_drag_resizes_and_keeps_current_photo() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(&cc, vec![PathBuf::from("resize.ARW")]);
        let mut frame = |events| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800., 600.))),
                events,
                ..Default::default()
            };
            let mut rect = Rect::NOTHING;
            let _ = ctx.run(input, |ctx| {
                rect = app.film_panel(ctx);
            });
            rect
        };
        let original = frame(vec![]);
        let edge = Pos2::new(400., original.top());
        frame(vec![egui::Event::PointerMoved(edge)]);
        frame(vec![egui::Event::PointerButton {
            pos: edge,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }]);
        let moved = edge - Vec2::new(0., 80.);
        let resized = frame(vec![egui::Event::PointerMoved(moved)]);
        frame(vec![egui::Event::PointerButton {
            pos: moved,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert!(
            resized.height() > original.height() + 50.,
            "{original:?} -> {resized:?}"
        );
        assert_eq!(app.current, 0);
    }

    #[test]
    fn compare_single_click_zooms_and_drag_does_not_toggle() {
        for side in [0, 1] {
            let ctx = egui::Context::default();
            let cc = eframe::CreationContext::_new_kittest(ctx.clone());
            let mut app = App::new(&cc, vec![PathBuf::from("a.ARW"), PathBuf::from("b.ARW")]);
            app.enter_compare();
            app.compare.as_mut().unwrap().linked = false;
            for i in 0..2 {
                app.photos[i].full_size = Some(Vec2::new(2400., 1600.));
                let t = ctx.load_texture(
                    format!("photo-{i}"),
                    egui::ColorImage::filled([120, 80], Color32::WHITE),
                    TextureOptions::LINEAR,
                );
                app.fit.insert(i, t, 0);
            }
            let mut time = 0.;
            let mut draw = |app: &mut App, events| {
                time += 0.1;
                ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1200., 800.))),
                        time: Some(time),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| app.compare_canvas(ui, ctx));
                    },
                )
            };
            draw(&mut app, vec![]);
            draw(&mut app, vec![]);
            let pos = Pos2::new(200. + side as f32 * 600., 300.);
            let button = |pos, pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            draw(
                &mut app,
                vec![egui::Event::PointerMoved(pos), button(pos, true)],
            );
            draw(&mut app, vec![button(pos, false)]);
            assert_eq!(app.compare.as_ref().unwrap().active, side);
            assert!(
                (app.compare.as_ref().unwrap().views[side].zoom - 1.).abs() < 0.00001,
                "one click must enter 100% in either compare pane"
            );
            assert_eq!(app.compare.as_ref().unwrap().views[1 - side].zoom, 0.);
            let anchor = app.compare.as_ref().unwrap().views[side].pan;
            assert_ne!(
                anchor,
                Vec2::ZERO,
                "zoom must center the clicked image point"
            );
            draw(&mut app, vec![button(pos, true)]);
            let moved = pos + Vec2::new(40., 20.);
            draw(&mut app, vec![egui::Event::PointerMoved(moved)]);
            draw(&mut app, vec![button(moved, false)]);
            assert!(
                (app.compare.as_ref().unwrap().views[side].zoom - 1.).abs() < 0.00001,
                "drag release must not toggle zoom"
            );
            draw(&mut app, vec![]);
            draw(&mut app, vec![]);
            draw(&mut app, vec![button(moved, true)]);
            draw(&mut app, vec![button(moved, false)]);
            assert_eq!(app.compare.as_ref().unwrap().views[side].zoom, 0.);
            assert!(
                app.fit_edge <= 1280,
                "compare previews must follow the pane size instead of the 2560px startup default"
            );
            for (label, expected) in [("100%", 1.), ("适配", 0.)] {
                let output = draw(&mut app, vec![]);
                let pos = output
                    .shapes
                    .iter()
                    .find_map(|s| match &s.shape {
                        egui::Shape::Text(t)
                            if t.galley.job.text == label && (t.pos.x >= 600.) == (side == 1) =>
                        {
                            Some(t.pos + Vec2::splat(3.))
                        }
                        _ => None,
                    })
                    .expect("each pane must render a zoom control");
                draw(
                    &mut app,
                    vec![egui::Event::PointerMoved(pos), button(pos, true)],
                );
                draw(&mut app, vec![button(pos, false)]);
                assert!(
                    (app.compare.as_ref().unwrap().views[side].zoom - expected).abs() < 0.00001,
                    "{label} button must work on side {side}"
                );
            }
        }
    }

    #[test]
    fn click_zoom_centers_clicked_image_point_and_modes_are_consistent() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(&cc, vec![PathBuf::from("a.jpg"), PathBuf::from("b.jpg")]);
        assert!(app.filter_editor.open);
        let image = Rect::from_min_size(Pos2::new(200., 50.), Vec2::new(600., 400.));
        app.zoom_at(image, Some(Pos2::new(650., 150.)));
        assert!(app.zoom);
        assert_eq!(app.pan, Vec2::new(-0.25, 0.25));
        app.next(1);
        assert_eq!(app.pan, Vec2::new(-0.25, 0.25));
        app.zoom_at(image, Some(image.center()));
        assert!(!app.zoom);
        app.zoom_at(image, Some(Pos2::ZERO));
        assert_eq!(app.pan, Vec2::ZERO); // Letterbox click has no image coordinate.
        for key in [Key::C, Key::G, Key::E] {
            ctx.begin_pass(key_input(&[key]));
            app.keyboard(&ctx);
            match key {
                Key::C => {
                    assert!(app.compare.is_some());
                    assert!(!app.grid);
                }
                Key::G => assert!(app.grid),
                Key::E => {
                    assert!(app.compare.is_none());
                    assert!(!app.grid);
                }
                _ => unreachable!(),
            }
            let _ = ctx.end_pass();
        }
    }

    #[test]
    fn zoom_navigation_never_flashes_fit_before_full_geometry_is_known() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(&cc, vec![PathBuf::from("a.jpg"), PathBuf::from("b.jpg")]);
        let preview = ctx.load_texture(
            "pending-preview",
            egui::ColorImage::filled([600, 400], Color32::WHITE),
            TextureOptions::LINEAR,
        );
        let id = preview.id();
        app.fit.insert(1, preview, 1);
        app.zoom = true;
        app.pan = Vec2::new(0.1, -0.1);
        app.next(1);
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800., 600.))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app.central(ui, ctx));
            },
        );
        assert!(app.zoom);
        assert_eq!(app.pan, Vec2::new(0.1, -0.1));
        assert!(
            !output.shapes.iter().any(
                |shape| matches!(&shape.shape, egui::Shape::Mesh(mesh) if mesh.texture_id == id)
            ),
            "100% navigation must not briefly draw the next photo fitted to the window"
        );
    }

    #[test]
    fn fit_navigation_geometry_stays_fixed_across_thumb_fit_and_full() {
        for orientation in [1, 6] {
            for compare in [false, true] {
                for cropped in [false, true] {
                    for ppp in [1., 1.5, 2.] {
                        let ctx = egui::Context::default();
                        ctx.set_pixels_per_point(ppp);
                        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
                        let mut app =
                            App::new(&cc, vec![PathBuf::from("a.ARW"), PathBuf::from("b.ARW")]);
                        app.next(1);
                        // Decoded previews carry source metadata before their first frame.
                        let mut info = fastcull::arw::ArwInfo::read(std::path::Path::new(
                            "tests/fixtures/preview-3x2.jpg",
                        ))
                        .unwrap();
                        info.image_size = Some((1200, 800));
                        app.photos[1].info = Some(info);
                        app.photos[1].values.orientation = Some(orientation);
                        if cropped {
                            app.photos[1].values.crop = Some(fastcull::crop::Crop {
                                enabled: true,
                                left: 200_000,
                                top: 100_000,
                                right: 800_000,
                                bottom: 900_000,
                                angle: 12_000_000,
                            });
                        }
                        if compare {
                            app.compare = Some(Compare {
                                indices: [0, 1],
                                active: 1,
                                linked: false,
                                views: [View {
                                    zoom: 0.,
                                    pan: Vec2::ZERO,
                                }; 2],
                            });
                        }
                        let mut vertices = Vec::new();
                        // Real Sony preview proportions, including resize rounding.
                        for (stage, size) in
                            [[200, 134], [808, 540], [808, 540], [1200, 800], [808, 540]]
                                .into_iter()
                                .enumerate()
                        {
                            let t = ctx.load_texture(
                                format!("stage-{stage}"),
                                egui::ColorImage::filled(size, Color32::WHITE),
                                TextureOptions::LINEAR,
                            );
                            let id = t.id();
                            match stage {
                                0 => app.thumbs.insert(1, t, 1),
                                1 => app.fit.insert(1, t, 1),
                                2 => {
                                    app.photos[1].full_size = Some(Vec2::new(1200., 800.));
                                    app.fit.insert(1, t, 1);
                                }
                                3 => app.full.insert(1, t, 1),
                                _ => {
                                    app.full.items.remove(&1);
                                    app.fit.insert(1, t, 1);
                                }
                            }
                            let input = egui::RawInput {
                                screen_rect: Some(Rect::from_min_size(
                                    Pos2::ZERO,
                                    Vec2::new(1600., 900.),
                                )),
                                ..Default::default()
                            };
                            // Apply pending DPI/layout changes before measuring.
                            let _ = ctx.run(input.clone(), |ctx| {
                                egui::CentralPanel::default().show(ctx, |ui| app.central(ui, ctx));
                            });
                            let output = ctx.run(input, |ctx| {
                                egui::CentralPanel::default().show(ctx, |ui| app.central(ui, ctx));
                            });
                            let mesh = output
                                .shapes
                                .iter()
                                .find_map(|shape| match &shape.shape {
                                    egui::Shape::Mesh(mesh) if mesh.texture_id == id => Some(mesh),
                                    _ => None,
                                })
                                .expect("current photo is rendered");
                            vertices.push(
                                mesh.vertices
                                    .iter()
                                    .map(|v| (v.pos, v.uv))
                                    .collect::<Vec<_>>(),
                            );
                        }
                        assert!(
                            vertices.iter().all(|v| *v == vertices[0]),
                            "main photo shifts: orientation={orientation} compare={compare} cropped={cropped} ppp={ppp}: {vertices:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn zoom_preview_to_full_keeps_crop_for_each_resolution_rotation_and_dpi() {
        for size in [[1200, 800], [1800, 1200]] {
            for orientation in [1, 6] {
                for ppp in [1., 1.5, 2.] {
                    for compare in [false, true] {
                        let ctx = egui::Context::default();
                        ctx.set_pixels_per_point(ppp);
                        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
                        let mut app =
                            App::new(&cc, vec![PathBuf::from("a.jpg"), PathBuf::from("b.jpg")]);
                        app.zoom = true;
                        app.next(1);
                        app.pan = Vec2::new(0.13, -0.09);
                        app.photos[1].full_size = Some(Vec2::new(size[0] as f32, size[1] as f32));
                        app.photos[1].values.orientation = Some(orientation);
                        if compare {
                            app.compare = Some(Compare {
                                indices: [0, 1],
                                active: 1,
                                linked: false,
                                views: [View {
                                    zoom: 1.,
                                    pan: app.pan,
                                }; 2],
                            });
                        }
                        let frame = |app: &mut App, id| {
                            // Apply the pending DPI/viewport change before measuring.
                            let _ = ctx.run(
                                egui::RawInput {
                                    screen_rect: Some(Rect::from_min_size(
                                        Pos2::ZERO,
                                        Vec2::new(800., 600.),
                                    )),
                                    ..Default::default()
                                },
                                |ctx| {
                                    egui::CentralPanel::default()
                                        .show(ctx, |ui| app.central(ui, ctx));
                                },
                            );
                            let output = ctx.run(
                                egui::RawInput {
                                    screen_rect: Some(Rect::from_min_size(
                                        Pos2::ZERO,
                                        Vec2::new(800., 600.),
                                    )),
                                    ..Default::default()
                                },
                                |ctx| {
                                    egui::CentralPanel::default()
                                        .show(ctx, |ui| app.central(ui, ctx));
                                },
                            );
                            output
                                .shapes
                                .iter()
                                .find_map(|shape| match &shape.shape {
                                    egui::Shape::Mesh(mesh) if mesh.texture_id == id => {
                                        Some(Rect::from_min_max(
                                            mesh.vertices[0].pos,
                                            mesh.vertices[2].pos,
                                        ))
                                    }
                                    _ => None,
                                })
                                .expect("current photo is rendered")
                        };
                        let thumb = ctx.load_texture(
                            "small",
                            egui::ColorImage::filled([120, 80], Color32::WHITE),
                            TextureOptions::LINEAR,
                        );
                        let id = thumb.id();
                        app.thumbs.insert(1, thumb, 1);
                        let initial = frame(&mut app, id);
                        let fit = ctx.load_texture(
                            "fit",
                            egui::ColorImage::filled([600, 400], Color32::WHITE),
                            TextureOptions::LINEAR,
                        );
                        let id = fit.id();
                        app.fit.insert(1, fit, 1);
                        let middle = frame(&mut app, id);
                        let full = ctx.load_texture(
                            "full",
                            egui::ColorImage::filled(size, Color32::WHITE),
                            TextureOptions::LINEAR,
                        );
                        let id = full.id();
                        app.full.insert(1, full, 1);
                        let final_rect = frame(&mut app, id);
                        assert_eq!(
                            initial, middle,
                            "thumbnail and fit must use full-image geometry"
                        );
                        assert_eq!(
                            middle, final_rect,
                            "full upload must only change sharpness: {size:?}, orientation={orientation}, ppp={ppp}, compare={compare}"
                        );
                        let expected = if orientation >= 5 {
                            Vec2::new(size[1] as f32, size[0] as f32)
                        } else {
                            Vec2::new(size[0] as f32, size[1] as f32)
                        } / ppp;
                        assert!((final_rect.size() - expected).length() < 0.01);
                    }
                }
            }
        }
    }
    pub(super) fn key_input(keys: &[Key]) -> egui::RawInput {
        let mut input = egui::RawInput::default();
        for &key in keys {
            input.events.push(egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            });
        }
        input
    }
    #[test]
    fn batch_rating_keys_target_only_visible_selected_photos() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..4)
            .map(|i| dir.path().join(format!("{i}.ARW")))
            .collect();
        for (i, path) in paths.iter().enumerate() {
            std::fs::write(path, b"rating fixture").unwrap();
            xmp::write(
                path,
                &Updates {
                    rating: Some(i as u8 + 1),
                    flag: (i == 2).then(|| "reject".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(&cc, paths.clone());
        app.visible = vec![0, 2, 3];
        app.folder_editor.photos = [0, 1, 2].into();
        for (key, expected) in [(Key::Num5, 5), (Key::Num0, 0)] {
            ctx.begin_pass(key_input(&[key]));
            app.keyboard(&ctx);
            let _ = ctx.end_pass();
            assert!(app.photo_job.is_some());
            let until = Instant::now() + std::time::Duration::from_secs(5);
            while app.photo_job.is_some() && Instant::now() < until {
                app.receive_metadata();
                app.receive_photo_job(&ctx);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(app.photo_job.is_none());
            assert!(app.error.is_none(), "{:?}", app.error);
            for (path, rating) in paths.iter().zip([expected, 2, expected, 4]) {
                assert_eq!(xmp::read(path).unwrap().rating, Some(rating));
            }
            assert_eq!(
                xmp::read(&paths[2]).unwrap().flag.as_deref(),
                Some("reject")
            );
            assert_eq!(app.photos[0].values.rating, Some(expected));
            assert_eq!(app.photos[2].values.rating, Some(expected));
        }
    }

    #[test]
    fn delete_marks_then_recycles_only_at_confirmed_exit() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..4)
            .map(|i| dir.path().join(format!("{i}.ARW")))
            .collect();
        for path in &paths {
            std::fs::write(path, b"delete fixture").unwrap();
        }
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(&cc, paths.clone());
        app.visible = vec![0, 2, 3];
        app.folder_editor.photos = [0, 1, 2].into();
        let key = |app: &mut App, key| {
            ctx.begin_pass(key_input(&[key]));
            app.keyboard(&ctx);
            let _ = ctx.end_pass();
            ctx.begin_pass(egui::RawInput {
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            });
            let _ = ctx.end_pass();
        };
        key(&mut app, Key::Delete);
        assert_eq!(app.pending_deletions, [0, 2].into());
        assert!(!app.close_dialog);
        app.folder_editor.photos = [0].into();
        key(&mut app, Key::Delete);
        assert_eq!(app.pending_deletions, [2].into());
        app.visible = vec![0, 3]; // The queued photo can be hidden by filters.
        key(&mut app, Key::Q);
        assert!(app.close_dialog);
        app.finish_close(&ctx, CloseChoice::Cancel);
        assert_eq!(app.pending_deletions, [2].into());
        assert!(app.photo_job.is_none());
        assert!(paths.iter().all(|path| path.exists()));
        key(&mut app, Key::Q);
        assert!(app.close_dialog);
        app.finish_close_with(&ctx, CloseChoice::Recycle, |_, items| {
            let (tx, rx) = std::sync::mpsc::channel();
            assert_eq!(items, [(2, paths[2].clone())]);
            tx.send(crate::photo_jobs::Result::Recycled {
                removed: vec![2],
                error: None,
            })
            .unwrap();
            Ok(crate::photo_jobs::Job {
                title: "recycle fixture".into(),
                result: rx,
            })
        });
        assert!(!app.allow_close);
        assert!(app.photo_job.is_some());
        app.receive_photo_job(&ctx);
        assert!(app.pending_deletions.is_empty());
        assert!(app.allow_close);
    }

    #[test]
    fn partial_recycle_keeps_failed_photos_marked_and_window_open() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(
            &cc,
            vec![dir.path().join("one.ARW"), dir.path().join("two.ARW")],
        );
        app.pending_deletions = [0, 1].into();
        app.finish_close_with(&ctx, CloseChoice::Recycle, |_, _| {
            let (tx, rx) = std::sync::mpsc::channel();
            tx.send(crate::photo_jobs::Result::Recycled {
                removed: vec![0],
                error: Some("回收站拒绝了第二张".into()),
            })
            .unwrap();
            Ok(crate::photo_jobs::Job {
                title: "recycle fixture".into(),
                result: rx,
            })
        });
        app.receive_photo_job(&ctx);
        app.refilter();
        assert_eq!(app.pending_deletions, [1].into());
        assert_eq!(app.visible, [1]);
        assert!(!app.allow_close);
        assert!(app.error.unwrap().contains("回收站拒绝了第二张"));
    }

    #[test]
    fn reject_key_toggles_and_writes_bridge_rating() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.ARW");
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(&cc, vec![path.clone()]);
        app.photos[0].loaded = true;
        app.photos[0].values.rating = Some(3);
        xmp::write(
            &path,
            &Updates {
                rating: Some(3),
                ..Default::default()
            },
        )
        .unwrap();

        for (pressed, rating, flag) in [
            (true, -1, "reject"),
            (true, -1, "reject"),
            (false, -1, "reject"),
            (true, 3, ""),
        ] {
            let mut input = key_input(&[Key::X]);
            if let egui::Event::Key { pressed: down, .. } = &mut input.events[0] {
                *down = pressed;
            }
            ctx.begin_pass(input);
            app.keyboard(&ctx);
            let _ = ctx.end_pass();
            assert_eq!(app.photos[0].values.flag.as_deref(), Some(flag));
            let packet = xmp::packet(&path).unwrap().unwrap();
            assert!(
                packet.contains(&format!("xmp:Rating=\"{rating}\"")),
                "{packet}"
            );
            assert_eq!(xmp::read(&path).unwrap().rating, Some(3));
        }
    }
    #[test]
    fn rapid_rating_and_navigation_keep_original_event_order() {
        for (keys, ratings) in [
            ([Key::Num5, Key::ArrowRight], [5, 2]),
            ([Key::ArrowRight, Key::Num5], [1, 5]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let paths: Vec<_> = (0..2)
                .map(|i| dir.path().join(format!("{i}.ARW")))
                .collect();
            for (i, p) in paths.iter().enumerate() {
                xmp::write(
                    p,
                    &Updates {
                        rating: Some(i as u8 + 1),
                        ..Default::default()
                    },
                )
                .unwrap();
            }
            let ctx = egui::Context::default();
            let cc = eframe::CreationContext::_new_kittest(ctx.clone());
            let mut app = App::new(&cc, paths.clone());
            // Drain the background sidecar reads before writing again: on a slow
            // CI machine the metadata worker can otherwise hold the same file
            // while this test replaces it, and Windows drops that write.
            let deadline = Instant::now() + std::time::Duration::from_secs(5);
            let mut drained = 0;
            while drained < paths.len() && Instant::now() < deadline {
                drained += app.pool.take_metadata().len();
                if drained < paths.len() {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
            for (i, p) in paths.iter().enumerate() {
                app.photos[i].loaded = true;
                app.photos[i].values = xmp::read(p).unwrap();
            }
            ctx.begin_pass(key_input(&keys));
            app.keyboard(&ctx);
            let _ = ctx.end_pass();
            for (p, rating) in paths.iter().zip(ratings) {
                assert_eq!(xmp::read(p).unwrap().rating, Some(rating), "{keys:?}");
            }
            assert_eq!(app.current, 1);
        }
    }
    #[test]
    fn open_menu_keeps_keys_for_the_menu_instead_of_grading_or_navigating() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(&cc, vec![PathBuf::from("a.ARW"), PathBuf::from("b.ARW")]);
        ctx.begin_pass(key_input(&[Key::ArrowRight, Key::Q]));
        egui::Popup::open_id(&ctx, egui::Id::new("review-menu"));
        app.keyboard(&ctx);
        assert_eq!(app.current, 0);
        assert!(!app.close_dialog);
        assert!(ctx.input(|i| i.key_pressed(Key::ArrowRight)));
        let _ = ctx.end_pass();
    }
    #[test]
    fn filtering_comparison_grading_and_exposure_keep_correct_photo_and_session_fields() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..2)
            .map(|i| dir.path().join(format!("{i}.ARW")))
            .collect();
        let session = Arc::new(Session::new(
            paths
                .iter()
                .map(|p| state::Item {
                    path: p.clone(),
                    updates: Updates {
                        rating: Some(4),
                        ..Default::default()
                    },
                })
                .collect(),
        ));
        for (i, p) in paths.iter().enumerate() {
            session.initialize(i).unwrap();
            xmp::write(
                p,
                &Updates {
                    exposure: Some(100000),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let manifest = dir.path().join("session.txt");
        fastcull::handoff::Manifest::new("combined-test".into(), &paths)
            .unwrap()
            .write(&manifest)
            .unwrap();
        session.attach_manifest(manifest.clone()).unwrap();
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx);
        let mut app = App::new_session(&cc, paths.clone(), Some(session));
        for (i, p) in paths.iter().enumerate() {
            app.photos[i].loaded = true;
            app.photos[i].values = xmp::read(p).unwrap();
            app.photos[i].exposure_base = Some(100000);
        }
        app.current = 1;
        app.compare = Some(Compare {
            indices: [0, 1],
            views: [View {
                zoom: 1.,
                pan: Vec2::new(0.1, 0.2),
            }; 2],
            active: 1,
            linked: false,
        });
        app.filters.selected.insert(
            fastcull::filtering::Field::Rating,
            [Some("4".into())].into(),
        );
        app.adjust_exposure(1);
        app.refilter();
        assert_eq!(
            app.compare.as_ref().unwrap().views[0].pan,
            Vec2::new(0.1, 0.2)
        );
        assert_eq!(xmp::read(&paths[0]).unwrap().exposure, Some(100000));
        assert_eq!(xmp::read(&paths[1]).unwrap().exposure, Some(433333));
        app.rating(5);
        app.refilter();
        assert_eq!(app.visible, [0]);
        assert!(app.compare.is_none());
        assert_eq!(app.current, 0);
        let rows = fastcull::handoff::Manifest::read(&manifest)
            .unwrap()
            .rows_since(0);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, paths[1]);
        assert_eq!(rows[0].1.as_ref().unwrap().rating, Some(5));
        assert_eq!(rows[0].1.as_ref().unwrap().exposure, Some(433333));
        app.filters.selected.insert(
            fastcull::filtering::Field::Rating,
            [Some("3".into())].into(),
        );
        app.refilter();
        app.rating(1);
        app.adjust_exposure(3);
        assert_eq!(xmp::read(&paths[0]).unwrap().rating, Some(4));
        assert_eq!(xmp::read(&paths[0]).unwrap().exposure, Some(100000));
    }
    #[test]
    fn selecting_other_compared_photo_activates_it_without_replacing_either() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx);
        let mut app = App::new(&cc, vec![PathBuf::from("a.ARW"), PathBuf::from("b.ARW")]);
        app.current = 1;
        app.compare = Some(Compare {
            indices: [0, 1],
            views: [View::default(); 2],
            active: 1,
            linked: false,
        });
        app.go(0);
        assert_eq!(app.current, 0);
        assert_eq!(app.compare.as_ref().unwrap().active, 0);
        assert_eq!(app.compare.as_ref().unwrap().indices, [0, 1]);
    }
    #[test]
    fn relative_pan_stops_both_at_first_edge_and_preserves_offset() {
        let mut c = Compare {
            indices: [0, 1],
            active: 1,
            linked: true,
            views: [
                View {
                    zoom: 1.,
                    pan: Vec2::new(0.29, -0.1),
                },
                View {
                    zoom: 2.,
                    pan: Vec2::new(-0.1, 0.08),
                },
            ],
        };
        let offset = c.views[0].pan - c.views[1].pan;
        c.translate(
            1,
            Vec2::new(0.1, 0.03),
            [Vec2::splat(0.3), Vec2::splat(0.4)],
        );
        assert!((c.views[0].pan.x - 0.3).abs() < 0.00001);
        assert!((c.views[1].pan.x + 0.09).abs() < 0.00001);
        assert!((c.views[0].pan - c.views[1].pan - offset).length() < 0.00001);
        c.translate(
            0,
            Vec2::new(-0.02, 0.),
            [Vec2::splat(0.3), Vec2::splat(0.4)],
        );
        assert!((c.views[0].pan.x - 0.28).abs() < 0.00001);
        assert!((c.views[0].pan - c.views[1].pan - offset).length() < 0.00001);
    }
    #[test]
    fn linked_zoom_limits_keep_ratio_and_fit_keeps_subject_anchors() {
        let mut c = Compare {
            indices: [0, 1],
            active: 0,
            linked: true,
            views: [
                View {
                    zoom: 2.,
                    pan: Vec2::new(0.1, 0.2),
                },
                View {
                    zoom: 4.,
                    pan: Vec2::new(-0.05, 0.08),
                },
            ],
        };
        c.scale(0, 8., [0.2, 0.4]);
        assert_eq!(c.views[0].zoom, 4.);
        assert_eq!(c.views[1].zoom, 8.);
        let anchors = c.views.map(|v| v.pan);
        c.scale(0, 0., [0.2, 0.4]);
        assert_eq!(c.views.map(|v| v.zoom), [0., 0.]);
        c.scale(0, 1., [0.2, 0.4]);
        assert_eq!(c.views.map(|v| v.zoom), [1., 2.]);
        assert_eq!(c.views.map(|v| v.pan), anchors);
    }
    #[test]
    fn linked_navigation_does_not_reset_reference_alignment() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx);
        let mut app = App::new(
            &cc,
            (0..3).map(|i| PathBuf::from(format!("{i}.ARW"))).collect(),
        );
        app.current = 1;
        app.compare = Some(Compare {
            indices: [0, 1],
            active: 1,
            linked: true,
            views: [
                View {
                    zoom: 2.,
                    pan: Vec2::new(0.12, -0.08),
                },
                View {
                    zoom: 1.,
                    pan: Vec2::new(-0.06, 0.15),
                },
            ],
        });
        app.go(2);
        let c = app.compare.as_ref().unwrap();
        assert_eq!(c.indices, [0, 2]);
        assert_eq!(c.views[0].zoom, 2.);
        assert_eq!(c.views[0].pan, Vec2::new(0.12, -0.08));
        assert_eq!(c.views[1].pan, Vec2::new(-0.06, 0.15));
    }
    #[test]
    fn linked_zoom_preserves_separately_aligned_subjects_and_scale_ratio() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx);
        let mut app = App::new(&cc, vec![PathBuf::from("a.ARW"), PathBuf::from("b.ARW")]);
        app.compare = Some(Compare {
            indices: [0, 1],
            views: [
                View {
                    zoom: 0.5,
                    pan: Vec2::new(0.12, -0.08),
                },
                View {
                    zoom: 1.,
                    pan: Vec2::new(-0.06, 0.15),
                },
            ],
            active: 0,
            linked: true,
        });
        app.set_zoom(true);
        let c = app.compare.as_ref().unwrap();
        assert_eq!(c.views[0].zoom, 1.);
        assert_eq!(
            c.views[1].zoom, 2.,
            "linked zoom must apply a ratio, not copy absolute scale"
        );
        assert_eq!(c.views[0].pan, Vec2::new(0.12, -0.08));
        assert_eq!(c.views[1].pan, Vec2::new(-0.06, 0.15));
    }
    #[test]
    fn comparison_keyboard_pan_moves_active_view_and_respects_linking() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(&cc, vec![PathBuf::from("a.ARW"), PathBuf::from("b.ARW")]);
        app.current = 1;
        app.zoom = true;
        app.compare = Some(Compare {
            indices: [0, 1],
            views: [
                View {
                    zoom: 1.,
                    pan: Vec2::new(0.12, -0.08),
                },
                View {
                    zoom: 1.,
                    pan: Vec2::new(-0.06, 0.15),
                },
            ],
            active: 1,
            linked: true,
        });
        app.full.insert(
            1,
            ctx.load_texture(
                "pan",
                egui::ColorImage::filled([100, 100], Color32::WHITE),
                TextureOptions::LINEAR,
            ),
            1,
        );
        let reference = app.full.items.get(&1).unwrap().handle.clone();
        app.full.insert(0, reference, 1);
        let offset =
            app.compare.as_ref().unwrap().views[0].pan - app.compare.as_ref().unwrap().views[1].pan;
        ctx.begin_pass(key_input(&[Key::ArrowUp]));
        app.keyboard(&ctx);
        let _ = ctx.end_pass();
        let c = app.compare.as_ref().unwrap();
        assert!(c.views[1].pan.y > 0.);
        assert!((c.views[0].pan - c.views[1].pan - offset).length() < 0.00001);
        let previous = c.views[0].pan;
        app.compare.as_mut().unwrap().linked = false;
        ctx.begin_pass(key_input(&[Key::ArrowDown]));
        app.keyboard(&ctx);
        let _ = ctx.end_pass();
        assert_eq!(app.compare.as_ref().unwrap().views[0].pan, previous);
        assert!(app.compare.as_ref().unwrap().views[1].pan.y < previous.y);
    }
    #[test]
    fn exposure_thirds_accumulate_to_a_stop_and_keep_other_develop_settings() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("exposure.ARW");
        std::fs::write(raw.with_extension("xmp"),r#"<rdf:Description xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/" crs:Contrast2012="23"/>"#).unwrap();
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx);
        let mut app = App::new(&cc, vec![raw.clone()]);
        app.photos[0].loaded = true;
        let previous = std::fs::read(raw.with_extension("xmp")).unwrap();
        app.adjust_exposure(3);
        assert_eq!(std::fs::read(raw.with_extension("xmp")).unwrap(), previous);
        assert_eq!(app.photos[0].exposure_delta, 0.);
        app.photos[0].exposure_base = Some(100000);
        app.photos[0].values.exposure = Some(100000);
        for target in [433333, 766667, 1100000] {
            app.adjust_exposure(1);
            assert_eq!(xmp::read(&raw).unwrap().exposure, Some(target));
        }
        app.adjust_exposure(-3);
        assert_eq!(xmp::read(&raw).unwrap().exposure, Some(100000));
        for _ in 0..8 {
            app.adjust_exposure(3);
        }
        assert_eq!(xmp::read(&raw).unwrap().exposure, Some(5_000_000));
        app.adjust_exposure(-3);
        assert_eq!(
            xmp::read(&raw).unwrap().exposure,
            Some(4_000_000),
            "{:?}",
            app.error
        );
        assert!(
            std::fs::read_to_string(raw.with_extension("xmp"))
                .unwrap()
                .contains("crs:Contrast2012=\"23\"")
        );
    }
    #[test]
    fn held_actions_do_not_propagate_to_the_next_photo_but_held_arrows_navigate() {
        let ctx = egui::Context::default();
        let mut app = auto_focus_fixture(&ctx);
        let held = [Key::ArrowRight, Key::F, Key::M, Key::T, Key::Delete, Key::G];
        // egui computes repeat from the preceding pass's held keys.
        ctx.begin_pass(key_input(&held));
        let _ = ctx.end_pass();
        ctx.begin_pass(key_input(&held));
        assert!(ctx.input(|i| {
            i.events
                .iter()
                .all(|event| !matches!(event, egui::Event::Key { repeat: false, .. }))
        }));
        app.keyboard(&ctx);
        assert_eq!(app.current, 1);
        assert!(app.zoom && !app.grid);
        assert!(
            app.pending_deletions.is_empty() && app.crop_editor.is_none() && !app.crop_requested
        );
        let _ = ctx.end_pass();
    }
    #[test]
    fn mixed_review_shortcuts_keep_the_current_photo_and_selection_in_sync() {
        let ctx = egui::Context::default();
        let mut app = auto_focus_fixture(&ctx);
        let keys = [
            Key::Home,
            Key::End,
            Key::ArrowLeft,
            Key::ArrowRight,
            Key::ArrowUp,
            Key::ArrowDown,
            Key::PageUp,
            Key::PageDown,
            Key::Space,
            Key::E,
            Key::Enter,
            Key::D,
            Key::G,
            Key::C,
            Key::F,
        ];
        let mut seed = 0x125a83u32;
        for round in 0..2048 {
            app.grid_columns = 1 + round % 6;
            let mut input = egui::RawInput::default();
            for _ in 0..4 {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let key = keys[(seed >> 8) as usize % keys.len()];
                for pressed in [true, false] {
                    input.events.push(egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
            }
            ctx.begin_pass(input);
            app.keyboard(&ctx);
            let _ = ctx.end_pass();
            assert!(app.visible.contains(&app.current));
            if let Some(c) = &app.compare {
                assert!(!app.grid);
                assert_ne!(c.indices[0], c.indices[1]);
                assert_eq!(app.current, c.indices[c.active]);
                assert!(c.indices.iter().all(|i| app.visible.contains(i)));
            }
            assert_eq!(
                app.folder_editor
                    .visible_selection(app.current, &app.visible),
                [app.current]
            );
            app.toggle_pending_deletion();
            assert_eq!(app.pending_deletions, BTreeSet::from([app.current]));
            app.toggle_pending_deletion();
            assert!(app.pending_deletions.is_empty());
        }
    }
    #[test]
    fn grid_after_compare_can_navigate_back_to_reference() {
        let ctx = egui::Context::default();
        let mut app = auto_focus_fixture(&ctx);
        ctx.begin_pass(key_input(&[Key::C, Key::G, Key::ArrowLeft]));
        app.keyboard(&ctx);
        assert!(app.grid && app.compare.is_none());
        assert_eq!(app.current, 0);
        let _ = ctx.end_pass();
    }
    #[test]
    fn activating_compare_or_jumping_to_end_targets_the_visible_photo_for_delete() {
        let ctx = egui::Context::default();
        let mut app = auto_focus_fixture(&ctx);
        app.folder_editor
            .select(0, &app.visible, egui::Modifiers::NONE);
        app.enter_compare();
        assert_eq!(app.current, 1);
        app.toggle_pending_deletion();
        assert_eq!(app.pending_deletions, BTreeSet::from([1]));
        app.activate_compare(0);
        app.toggle_pending_deletion();
        assert_eq!(app.pending_deletions, BTreeSet::from([0, 1]));
        app.pending_deletions.clear();
        ctx.begin_pass(key_input(&[Key::E, Key::End, Key::Delete]));
        app.keyboard(&ctx);
        assert_eq!(app.current, 2);
        assert_eq!(app.pending_deletions, BTreeSet::from([2]));
        let _ = ctx.end_pass();
    }
    #[test]
    fn compare_boundary_does_not_switch_active_pane_or_clear_selection() {
        let ctx = egui::Context::default();
        let mut app = auto_focus_fixture(&ctx);
        app.enter_compare();
        app.folder_editor.photos = BTreeSet::from([1, 2]);
        app.next(-1);
        assert_eq!(app.current, 1);
        assert_eq!(app.compare.unwrap().active, 1);
        assert_eq!(app.folder_editor.photos, BTreeSet::from([1, 2]));
    }
    #[test]
    fn crop_shortcut_stops_later_main_window_commands_in_same_frame() {
        let ctx = egui::Context::default();
        let mut app = auto_focus_fixture(&ctx);
        ctx.begin_pass(key_input(&[Key::T, Key::Delete, Key::G]));
        app.keyboard(&ctx);
        assert!(app.crop_editor.is_some() || app.crop_requested);
        assert!(app.pending_deletions.is_empty());
        assert!(!app.grid);
        let _ = ctx.end_pass();
    }
    #[test]
    fn comparing_keeps_two_distinct_photos_and_keyboard_navigation_skips_reference() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(
            &cc,
            (0..4)
                .map(|i| PathBuf::from(format!("missing-{i}.ARW")))
                .collect(),
        );
        app.current = 2;
        app.zoom = true;
        app.compare = Some(Compare {
            indices: [1, 2],
            views: [
                View {
                    zoom: 1.,
                    pan: Vec2::new(0.1, 0.2),
                },
                View {
                    zoom: 2.,
                    pan: Vec2::ZERO,
                },
            ],
            active: 1,
            linked: false,
        });
        app.next(-1);
        assert_eq!(app.current, 0);
        assert_eq!(app.compare.as_ref().unwrap().indices, [1, 0]);
        assert_eq!(
            app.compare.as_ref().unwrap().views[0].pan,
            Vec2::new(0.1, 0.2)
        );
        app.activate_compare(0);
        app.set_zoom(false);
        assert_eq!(app.compare.as_ref().unwrap().views[1].zoom, 2.);
        app.compare.as_mut().unwrap().linked = true;
        app.set_zoom(true);
        assert_eq!(app.compare.as_ref().unwrap().views[1].zoom, 2.);
        // Editing a filter cannot turn numeric/star keys into grading actions.
        ctx.begin_pass(egui::RawInput::default());
        ctx.memory_mut(|m| m.request_focus(egui::Id::new(("fastcull-filter-input", "query"))));
        ctx.input_mut(|i| {
            i.events.push(egui::Event::Key {
                key: Key::ArrowRight,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            })
        });
        app.keyboard(&ctx);
        assert_eq!(app.current, 1);
        let _ = ctx.end_pass();
    }
    #[test]
    fn close_keyboard_opens_confirmation_without_writing_a_sync_request() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(&cc, vec![PathBuf::from("missing.ARW")]);
        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Key {
            key: Key::Q,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        ctx.begin_pass(input);
        app.keyboard(&ctx);
        assert!(app.close_dialog);
        assert!(!app.allow_close);
        let _ = ctx.end_pass();
    }
    #[test]
    fn comparison_cache_retains_both_large_images_when_neighbors_arrive() {
        let ctx = egui::Context::default();
        let mut cache = TextureCache::new(2 * 64 * 64 * 4, 4);
        cache.pinned = Some(1);
        for i in 0..8 {
            cache.insert_near(
                i,
                ctx.load_texture(
                    format!("compare{i}"),
                    egui::ColorImage::filled([64, 64], Color32::WHITE),
                    TextureOptions::LINEAR,
                ),
                0,
            );
        }
        assert_eq!(cache.items.len(), 2);
        assert!(cache.items.contains_key(&0));
        assert!(cache.items.contains_key(&1));
    }
    #[test]
    fn fit_canvas_does_not_request_full_synchronously_and_thumbnail_error_is_independent() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(&cc, vec![PathBuf::from("missing.ARW")]);
        app.photos[0]
            .image_errors
            .insert(Level::Thumb, "bad thumbnail".into());
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| app.central(ui, ctx));
        });
        assert!(app.pool.requested(0, Level::Fit(app.fit_edge)));
        assert!(!app.pool.requested(0, Level::Full));
        app.zoom = true;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| app.central(ui, ctx));
        });
        assert!(app.pool.requested(0, Level::Full));
    }
    #[test]
    fn arrows_select_photos_even_at_one_hundred_percent() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(&cc, vec![PathBuf::from("a.ARW"), PathBuf::from("b.ARW")]);
        app.zoom = true;
        app.pan = Vec2::new(0.1, 0.2);
        for (key, expected) in [(Key::ArrowRight, 1), (Key::ArrowLeft, 0)] {
            let mut input = egui::RawInput::default();
            input.events.push(egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            });
            ctx.begin_pass(input);
            app.keyboard(&ctx);
            assert_eq!(
                app.current, expected,
                "100% arrow navigation changed pan instead of photo"
            );
            assert!(app.zoom);
            assert_eq!(app.pan, Vec2::new(0.1, 0.2));
            let _ = ctx.end_pass();
        }
    }
    #[test]
    fn zoom_navigation_keeps_relative_anchor_across_sizes_and_orientations() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(&cc, vec![PathBuf::from("a.jpg"), PathBuf::from("b.jpg")]);
        for (i, size) in [[600, 400], [800, 1200]].into_iter().enumerate() {
            let texture = ctx.load_texture(
                format!("anchor-{i}"),
                egui::ColorImage::filled(size, Color32::WHITE),
                TextureOptions::LINEAR,
            );
            app.full.insert(i, texture, 0);
        }
        app.photos[1].values.orientation = Some(6);
        app.zoom = true;
        app.canvas_size = Vec2::splat(100.);
        app.move_view(Vec2::new(30., -20.), 2.);
        let anchor = Vec2::new(0.1, -0.1);
        assert_eq!(app.pan, anchor);
        app.next(1);
        assert_eq!(app.pan, anchor);
        // Rotated second photo displays as 600 x 400 logical pixels at 200% DPI.
        app.move_view(Vec2::new(60., -40.), 2.);
        assert_eq!(app.pan, anchor * 2.);
        app.next(-1);
        assert_eq!(
            app.pan, anchor,
            "returning to a visited photo must restore its own anchor"
        );
        app.next(1);
        assert_eq!(app.pan, anchor * 2., "each photo remembers its last anchor");
        app.next(-1);
        app.compare = Some(Compare {
            indices: [0, 1],
            views: [View {
                zoom: 1.,
                pan: anchor,
            }; 2],
            active: 0,
            linked: true,
        });
        // Direct selection of the reference activates it without resetting either view.
        app.go(1);
        assert_eq!(
            app.compare.as_ref().unwrap().views.map(|v| v.pan),
            [anchor; 2]
        );
    }
    fn auto_focus_fixture(ctx: &egui::Context) -> App {
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(&cc, ["a.jpg", "b.jpg", "c.jpg"].map(PathBuf::from).into());
        app.settings.focus_on_unviewed = true;
        app.zoom = true;
        for i in 0..3 {
            app.photos[i].loaded = true;
            app.photos[i].info = Some(
                ArwInfo::read(std::path::Path::new("tests/fixtures/preview-3x2.jpg")).unwrap(),
            );
            app.photos[i].full_size = Some(Vec2::new(6000., 4000.));
            app.focus_overlay.insert_fixture(
                app.paths[i].clone(),
                fastcull::photo_focus::Info {
                    source: "fixture",
                    areas: vec![fastcull::photo_focus::Area {
                        center: Pos2::new(0.75, 0.25),
                        size: None,
                    }],
                },
            );
        }
        app
    }
    #[test]
    fn auto_focus_only_on_first_zoomed_visit_and_restores_manual_position() {
        let ctx = egui::Context::default();
        let mut app = auto_focus_fixture(&ctx);
        let viewport = Vec2::new(800., 600.);
        app.canvas_size = viewport;
        app.pan = Vec2::new(0.1, 0.1);
        app.next(1);
        assert_eq!(app.pending_focus, Some(1));
        app.apply_auto_focus(1, viewport, &ctx);
        assert_eq!(app.pan, Vec2::new(-0.25, 0.25));
        assert!(
            !app.focus_overlay.enabled,
            "automatic positioning must not force the overlay on"
        );
        app.move_view(Vec2::new(300., -200.), ctx.pixels_per_point());
        let manual = app.pan;
        app.next(-1);
        assert_eq!(app.pan, Vec2::new(0.1, 0.1));
        app.next(1);
        assert_eq!(app.pending_focus, None);
        app.apply_auto_focus(1, viewport, &ctx);
        assert_eq!(app.pan, manual);
        app.next(1);
        app.photos[2].values.orientation = Some(6);
        app.apply_auto_focus(2, viewport, &ctx);
        assert_eq!(app.pan, Vec2::new(-0.25, -0.25));
    }
    #[test]
    fn auto_focus_respects_disabled_fit_visited_and_grid_navigation() {
        let ctx = egui::Context::default();
        for case in 0..4 {
            let mut app = auto_focus_fixture(&ctx);
            app.pan = Vec2::new(0.1, 0.2);
            match case {
                0 => app.settings.focus_on_unviewed = false,
                1 => app.zoom = false,
                2 => {
                    app.viewed.insert(1);
                }
                _ => app.grid = true,
            }
            app.next(1);
            assert_eq!(app.pending_focus, None, "case {case}");
            app.apply_auto_focus(1, Vec2::new(800., 600.), &ctx);
            assert_eq!(
                app.pan,
                if case == 1 {
                    Vec2::ZERO
                } else {
                    Vec2::new(0.1, 0.2)
                }
            );
        }
    }
    #[test]
    fn auto_focus_waits_for_geometry_cancels_on_input_and_handles_missing_points() {
        let ctx = egui::Context::default();
        let mut app = auto_focus_fixture(&ctx);
        let viewport = Vec2::new(800., 600.);
        app.canvas_size = viewport;
        app.next(1);
        app.photos[1].full_size = None;
        app.apply_auto_focus(1, viewport, &ctx);
        assert_eq!(app.pending_focus, Some(1));
        app.move_view(Vec2::new(20., 0.), 1.);
        app.photos[1].full_size = Some(Vec2::new(6000., 4000.));
        app.apply_auto_focus(1, viewport, &ctx);
        assert_eq!(
            app.pan,
            Vec2::ZERO,
            "late data must not override a manual gesture"
        );
        app.next(1);
        app.next(-1);
        app.apply_auto_focus(2, viewport, &ctx);
        assert_eq!(
            app.pan,
            Vec2::ZERO,
            "a stale response must not move a different photo"
        );
        app.focus_overlay
            .insert_fixture(app.paths[2].clone(), Default::default());
        app.viewed.remove(&2);
        app.loupe_positions.remove(&2);
        app.next(1);
        app.pan = Vec2::new(0.1, -0.1);
        app.apply_auto_focus(2, viewport, &ctx);
        assert_eq!(app.pan, Vec2::new(0.1, -0.1));
        assert_eq!(app.pending_focus, None);
    }
    #[test]
    fn auto_focus_compare_centers_only_the_new_candidate_and_clamps_to_photo_edges() {
        let ctx = egui::Context::default();
        let mut app = auto_focus_fixture(&ctx);
        let reference = Vec2::new(0.1, 0.2);
        app.compare = Some(Compare {
            indices: [0, 1],
            views: [View {
                zoom: 1.,
                pan: reference,
            }; 2],
            active: 1,
            linked: true,
        });
        app.current = 1;
        app.go(2);
        app.photos[2].full_size = Some(Vec2::new(1000., 800.));
        app.apply_auto_focus(2, Vec2::new(800., 600.), &ctx);
        let c = app.compare.as_ref().unwrap();
        assert_eq!(c.views[0].pan, reference);
        assert_eq!(c.views[1].pan, Vec2::new(-0.1, 0.125));
        assert_eq!(c.views.map(|v| v.zoom), [1., 1.]);
    }
    #[test]
    fn rotation_returns_to_original() {
        for base in 1..=8 {
            let mut o = base;
            for _ in 0..4 {
                o = clockwise(o);
            }
            assert_eq!(base, o);
        }
    }
    #[test]
    fn toolbar_focus_does_not_steal_or_duplicate_navigation() {
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Key {
            key: Key::Space,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        ctx.begin_pass(input);
        ctx.memory_mut(|m| m.request_focus(egui::Id::new("toolbar-button")));
        assert!(ctx.wants_keyboard_input());
        assert!(shortcut(&ctx, Key::Space));
        assert!(!shortcut(&ctx, Key::Space));
        assert!(!ctx.input(|i| i.key_pressed(Key::Space)));
        let _ = ctx.end_pass();
    }
    #[test]
    fn texture_budget_protects_current() {
        let ctx = egui::Context::default();
        let mut c = TextureCache::new(2 * 64 * 64 * 4, 4);
        for i in 0..8 {
            c.insert(
                i,
                ctx.load_texture(
                    format!("test{i}"),
                    egui::ColorImage::filled([64, 64], Color32::WHITE),
                    TextureOptions::LINEAR,
                ),
                0,
            );
        }
        assert!(c.items.contains_key(&0));
        assert!(c.items.len() <= 2);
    }
    #[test]
    fn far_prefetch_cannot_evict_the_next_photo_on_a_small_preview_budget() {
        let ctx = egui::Context::default();
        let mut c = TextureCache::new(2 * 64 * 64 * 4, 4);
        for i in 0..3 {
            c.insert_near(
                i,
                ctx.load_texture(
                    format!("preview{i}"),
                    egui::ColorImage::filled([64, 64], Color32::WHITE),
                    TextureOptions::LINEAR,
                ),
                0,
            );
        }
        assert!(c.items.contains_key(&0));
        assert!(c.items.contains_key(&1));
        assert!(!c.items.contains_key(&2));
    }
    #[test]
    fn raw_modal_gate_blocks_main_frame_navigation_and_grading_then_recovers() {
        let ctx = egui::Context::default();
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = App::new(&cc, vec![PathBuf::from("a.jpg"), PathBuf::from("b.jpg")]);
        let mut frame = eframe::Frame::_new_kittest();
        app.raw_windows.set_busy_for_test(true);
        let input = |keys: Vec<Key>| egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280., 850.))),
            events: keys
                .into_iter()
                .map(|key| egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Default::default(),
                })
                .collect(),
            ..Default::default()
        };
        let _ = ctx.run(input(vec![Key::ArrowRight, Key::Num5]), |ctx| {
            eframe::App::update(&mut app, ctx, &mut frame)
        });
        assert_eq!(app.current, 0);
        assert_eq!(app.photos[0].values.rating, None);
        assert_eq!(app.photos[1].values.rating, None);
        app.raw_windows.set_busy_for_test(false);
        let _ = ctx.run(input(vec![Key::ArrowRight]), |ctx| {
            eframe::App::update(&mut app, ctx, &mut frame)
        });
        assert_eq!(app.current, 1);
    }
    #[test]
    fn raw_save_becomes_the_new_main_exposure_anchor_and_protects_crop_from_stale_lr_data() {
        let crop = fastcull::crop::Crop {
            enabled: true,
            left: 100000,
            right: 900000,
            top: 200000,
            bottom: 800000,
            angle: 0,
        };
        let mut photo = Photo {
            exposure_base: Some(0),
            exposure_delta: 1.,
            ..Default::default()
        };
        let values = Values {
            exposure: Some(350000),
            rating: Some(4),
            crop: Some(crop),
            orientation: Some(6),
            ..Default::default()
        };
        let updates = Updates {
            exposure: Some(350000),
            rating: Some(4),
            crop: Some(crop),
            orientation: Some(6),
            ..Default::default()
        };
        photo.apply_raw_saved(values, updates);
        photo.apply_develop_baseline(crate::exposure::Baseline {
            exposure: Some(0),
            crop: Some(Default::default()),
            orientation: Some(1),
            ..Default::default()
        });
        assert_eq!(photo.exposure_base, Some(350000));
        assert_eq!(photo.exposure_delta, 0.);
        assert_eq!(photo.values.crop, Some(crop));
        assert_eq!(photo.values.orientation, Some(6));
        assert_eq!(photo.values.rating, Some(4));
    }
}
