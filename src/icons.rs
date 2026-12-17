//! Icon resolution and rendering.
//!
//! [`renderer`] returns the [`IconView`] callback consumed by the strip and
//! panels. [`configure`] applies explicit icon overrides from the loaded
//! configuration. Rendering only consults the in-memory cache and the built-in
//! fallback; resolution, file reads and decoding run on bounded background
//! workers, and completed loads refresh all windows.

mod cache;
mod decode;
mod resolve;

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{AnyElement, AsyncApp, RenderImage, SvgRenderer};

use crate::model::*;
use cache::{CacheKey, IconCache};
use resolve::IconEnv;

/// The `IconView` callback has no window, so render at 2x to stay crisp on
/// fractional/HiDPI outputs. The cache key includes this scale.
const RENDER_SCALE: f32 = 2.0;
const DEFAULT_SIZE: f32 = 16.0;
const MAX_LOGICAL_SIZE: f32 = 256.0;
const MAX_RUNNING_JOBS: usize = 4;
const MAX_PENDING_JOBS: usize = 96;

struct Job {
    key: CacheKey,
    overrides: Option<Arc<BTreeMap<String, String>>>,
    desktop_cache: Arc<resolve::DesktopIndexCache>,
}

struct IconState {
    overrides: Arc<BTreeMap<String, String>>,
    theme: String,
    theme_ready: bool,
    theme_task_started: bool,
    generation: u64,
    cache: IconCache,
    pending: HashSet<CacheKey>,
    running: HashSet<CacheKey>,
    queue: VecDeque<Job>,
    desktop_cache: Arc<resolve::DesktopIndexCache>,
}

impl gpui::Global for IconState {}

impl Default for IconState {
    fn default() -> Self {
        Self {
            overrides: Arc::new(BTreeMap::new()),
            theme: "hicolor".to_string(),
            theme_ready: false,
            theme_task_started: false,
            generation: 0,
            cache: IconCache::default(),
            pending: HashSet::new(),
            running: HashSet::new(),
            queue: VecDeque::new(),
            desktop_cache: Arc::new(resolve::DesktopIndexCache::new()),
        }
    }
}

impl IconState {
    #[cfg(test)]
    fn with_limits(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            cache: IconCache::new(max_entries, max_bytes),
            ..Self::default()
        }
    }

    fn configure(&mut self, icons: &BTreeMap<String, String>) -> bool {
        if self.overrides.as_ref() == icons {
            return false;
        }
        self.overrides = Arc::new(icons.clone());
        self.bump_generation();
        true
    }

    fn set_theme(&mut self, theme: String) -> bool {
        let theme = theme.trim();
        let theme = if theme.is_empty() {
            "hicolor".to_string()
        } else {
            theme.to_string()
        };
        if self.theme_ready && self.theme == theme {
            return false;
        }
        self.theme = theme;
        self.theme_ready = true;
        self.bump_generation();
        true
    }

    fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.invalidate_names();
    }

    fn invalidate_names(&mut self) {
        self.cache.clear_names();
        let mut kept = VecDeque::with_capacity(self.queue.len());
        while let Some(job) = self.queue.pop_front() {
            if job.key.is_name() {
                self.pending.remove(&job.key);
            } else {
                kept.push_back(job);
            }
        }
        self.queue = kept;
    }

    fn enqueue(&mut self, job: Job) -> Vec<Job> {
        if self.pending.len() >= MAX_PENDING_JOBS {
            return Vec::new();
        }
        if !self.pending.insert(job.key.clone()) {
            return Vec::new();
        }
        if self.running.len() < MAX_RUNNING_JOBS {
            self.running.insert(job.key.clone());
            vec![job]
        } else {
            self.queue.push_back(job);
            Vec::new()
        }
    }

    fn complete(
        &mut self,
        key: &CacheKey,
        result: Result<Arc<RenderImage>, ()>,
    ) -> (Vec<Job>, bool) {
        self.pending.remove(key);
        let was_running = self.running.remove(key);
        let mut changed = false;
        if was_running {
            let current = match key {
                CacheKey::Name { generation, .. } => *generation == self.generation,
                CacheKey::Rgba { .. } => true,
            };
            if current {
                self.cache.insert(key.clone(), result.ok());
                changed = true;
            }
        }
        let mut next = Vec::new();
        while self.running.len() < MAX_RUNNING_JOBS {
            let Some(job) = self.queue.pop_front() else {
                break;
            };
            if let Some(generation) = job.key.name_generation()
                && generation != self.generation
            {
                self.pending.remove(&job.key);
                continue;
            }
            if !self.pending.contains(&job.key) {
                continue;
            }
            if self.running.insert(job.key.clone()) {
                next.push(job);
            }
        }
        (next, changed)
    }
}

fn normalize_size(size: f32) -> f32 {
    if size.is_finite() && size > 0.0 {
        size.min(MAX_LOGICAL_SIZE)
    } else {
        DEFAULT_SIZE
    }
}

fn target_pixels(size_bits: u32, scale_bits: u32) -> u32 {
    let size = f32::from_bits(size_bits);
    let scale = f32::from_bits(scale_bits);
    let target = (size * scale).round();
    if !target.is_finite() || target < 1.0 {
        1
    } else {
        (target as u32).min(decode::MAX_RENDER_PX)
    }
}

fn valid_rgba_shape(width: u32, height: u32, len: usize) -> bool {
    if width == 0 || height == 0 || width > decode::MAX_RGBA_DIM || height > decode::MAX_RGBA_DIM {
        return false;
    }
    let Some(expected) = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
    else {
        return false;
    };
    expected == len && expected <= decode::MAX_RGBA_BYTES
}

/// Build the icon renderer callback. Call once per application, before
/// rendering views that use icons.
pub fn renderer(cx: &mut gpui::App) -> IconView {
    let mut start_theme_detection = false;
    if !cx.has_global::<IconState>() {
        cx.set_global(IconState::default());
    }
    {
        let state = cx.global_mut::<IconState>();
        if !state.theme_task_started {
            state.theme_task_started = true;
            if let Some(theme) = resolve::explicit_theme_override() {
                state.theme = theme;
                state.theme_ready = true;
            } else {
                start_theme_detection = true;
            }
        }
    }
    if start_theme_detection {
        let async_cx = cx.to_async();
        async_cx
            .spawn(async move |cx| {
                let theme = cx
                    .background_executor()
                    .spawn(async move {
                        let env = IconEnv::from_env();
                        resolve::detect_theme(&env)
                    })
                    .await;
                let changed = cx.update(|app| app.global_mut::<IconState>().set_theme(theme));
                if changed {
                    cx.refresh();
                }
            })
            .detach();
    }
    Rc::new(render_icon)
}

/// Apply explicit icon overrides from configuration. Unchanged overrides leave
/// the cache untouched; a change invalidates named icons while keeping RGBA
/// tray icons.
pub fn configure(config: &crate::model::Config, cx: &mut gpui::App) {
    if !cx.has_global::<IconState>() {
        cx.set_global(IconState::default());
    }
    let changed = {
        let state = cx.global_mut::<IconState>();
        state.configure(&config.icons)
    };
    if changed {
        cx.refresh_windows();
    }
}

fn spawn_job(cx: &AsyncApp, svg: SvgRenderer, job: Job) {
    cx.spawn(async move |cx| {
        let key = job.key.clone();
        let result = cx
            .background_executor()
            .spawn(async move { execute_job(&job, &svg) })
            .await;
        let (next, changed) = cx.update(|app| {
            let state = app.global_mut::<IconState>();
            state.complete(&key, result)
        });
        if changed {
            cx.refresh();
        }
        if !next.is_empty() {
            let svg = cx.update(|app| app.svg_renderer());
            for job in next {
                spawn_job(cx, svg.clone(), job);
            }
        }
    })
    .detach();
}

fn execute_job(job: &Job, svg: &SvgRenderer) -> Result<Arc<RenderImage>, ()> {
    let target_px = target_pixels(job.key.size_bits(), job.key.scale_bits());
    match &job.key {
        CacheKey::Rgba {
            pixels,
            width,
            height,
            ..
        } => decode::decode_rgba(*width, *height, pixels, target_px),
        CacheKey::Name { name, theme, .. } => {
            let empty = BTreeMap::new();
            let overrides = job.overrides.as_deref().unwrap_or(&empty);
            let env = IconEnv::from_env();
            let Some(file) = resolve::resolve_name_cached(
                name,
                theme,
                overrides,
                &env,
                target_px,
                &job.desktop_cache,
            ) else {
                return Err(());
            };
            decode::decode_file(&file.path, file.kind, target_px, file.symbolic, svg)
        }
    }
}

fn render_icon(icon: &Icon, size: f32, cx: &mut gpui::App) -> AnyElement {
    if !cx.has_global::<IconState>() {
        let _ = renderer(cx);
    }
    let size = normalize_size(size);
    let size_bits = size.to_bits();
    let scale_bits = RENDER_SCALE.to_bits();

    let (key, overrides) = match icon {
        Icon::Rgba {
            width,
            height,
            pixels,
        } => {
            if !valid_rgba_shape(*width, *height, pixels.len()) {
                return fallback(size);
            }
            (
                CacheKey::Rgba {
                    pixels: pixels.clone(),
                    width: *width,
                    height: *height,
                    size_bits,
                    scale_bits,
                },
                None,
            )
        }
        Icon::Name(name) => {
            let (theme, generation, overrides, ready) = {
                let state = cx.global::<IconState>();
                (
                    state.theme.clone(),
                    state.generation,
                    state.overrides.clone(),
                    state.theme_ready,
                )
            };
            if !ready {
                return fallback(size);
            }
            (
                CacheKey::Name {
                    name: name.clone(),
                    size_bits,
                    scale_bits,
                    theme,
                    generation,
                },
                Some(overrides),
            )
        }
    };

    let jobs = {
        let state = cx.global_mut::<IconState>();
        if let Some(cached) = state.cache.get(&key) {
            return match cached {
                Some(image) => image_element(image, size),
                None => fallback(size),
            };
        }
        if state.pending.contains(&key) {
            return fallback(size);
        }
        let desktop_cache = state.desktop_cache.clone();
        state.enqueue(Job {
            key,
            overrides,
            desktop_cache,
        })
    };
    if !jobs.is_empty() {
        let async_cx = cx.to_async();
        let svg = cx.svg_renderer();
        for job in jobs {
            spawn_job(&async_cx, svg.clone(), job);
        }
    }
    fallback(size)
}

fn image_element(image: Arc<RenderImage>, size: f32) -> AnyElement {
    gpui::img(image)
        .w(gpui::px(size))
        .h(gpui::px(size))
        .object_fit(gpui::ObjectFit::Contain)
        .into_any_element()
}

fn fallback(size: f32) -> AnyElement {
    let size = normalize_size(size);
    let dot = (size * 0.42).clamp(2.0, size);
    let radius = (size * 0.16).max(1.0);
    gpui::div()
        .w(gpui::px(size))
        .h(gpui::px(size))
        .flex()
        .items_center()
        .justify_center()
        .child(
            gpui::div()
                .w(gpui::px(dot))
                .h(gpui::px(dot))
                .rounded(gpui::px(radius))
                .bg(gpui::rgb(0x5a6272)),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Frame, RgbaImage};

    fn name_key(name: &str, size: f32, theme: &str, generation: u64) -> CacheKey {
        CacheKey::Name {
            name: name.to_string(),
            size_bits: size.to_bits(),
            scale_bits: RENDER_SCALE.to_bits(),
            theme: theme.to_string(),
            generation,
        }
    }

    fn job(key: CacheKey) -> Job {
        let overrides = if key.is_name() {
            Some(Arc::new(BTreeMap::new()))
        } else {
            None
        };
        Job {
            key,
            overrides,
            desktop_cache: Arc::new(resolve::DesktopIndexCache::new()),
        }
    }

    fn image(width: u32, height: u32) -> Arc<RenderImage> {
        let buffer = RgbaImage::new(width, height);
        Arc::new(RenderImage::new(vec![Frame::new(buffer)]))
    }

    #[test]
    fn public_contract_signatures_match() {
        let _: fn(&mut gpui::App) -> IconView = renderer;
        let _: fn(&Config, &mut gpui::App) = configure;
    }

    #[test]
    fn size_normalization_and_target_pixels_are_bounded() {
        assert_eq!(normalize_size(16.0), 16.0);
        assert_eq!(normalize_size(0.0), DEFAULT_SIZE);
        assert_eq!(normalize_size(-3.0), DEFAULT_SIZE);
        assert_eq!(normalize_size(f32::NAN), DEFAULT_SIZE);
        assert_eq!(normalize_size(10_000.0), MAX_LOGICAL_SIZE);
        let bits = normalize_size(16.0).to_bits();
        assert_eq!(target_pixels(bits, RENDER_SCALE.to_bits()), 32);
        assert_eq!(target_pixels(f32::NAN.to_bits(), RENDER_SCALE.to_bits()), 1);
        assert_eq!(
            target_pixels(MAX_LOGICAL_SIZE.to_bits(), RENDER_SCALE.to_bits()),
            decode::MAX_RENDER_PX
        );
    }

    #[test]
    fn rgba_shape_validation_rejects_bad_dimensions_and_lengths() {
        assert!(valid_rgba_shape(16, 16, 16 * 16 * 4));
        assert!(!valid_rgba_shape(16, 16, 16 * 16 * 4 - 1));
        assert!(!valid_rgba_shape(0, 16, 0));
        assert!(!valid_rgba_shape(u32::MAX, u32::MAX, 0));
        assert!(!valid_rgba_shape(decode::MAX_RGBA_DIM + 1, 1, 0));
    }

    #[test]
    fn state_dedupes_pending_requests_and_limits_running_jobs() {
        let mut state = IconState::with_limits(32, 1024 * 1024);
        let mut started = Vec::new();
        for index in 0..MAX_RUNNING_JOBS {
            let key = name_key(&format!("icon-{index}"), 16.0, "Test", 0);
            started.extend(state.enqueue(job(key)));
        }
        assert_eq!(started.len(), MAX_RUNNING_JOBS);
        assert_eq!(state.running.len(), MAX_RUNNING_JOBS);
        assert_eq!(state.queue.len(), 0);

        // Duplicate request while running does not enqueue another job.
        let duplicate = name_key("icon-0", 16.0, "Test", 0);
        assert!(state.enqueue(job(duplicate)).is_empty());
        assert_eq!(state.pending.len(), MAX_RUNNING_JOBS);

        // Fifth unique request waits in the bounded queue.
        let queued_key = name_key("queued", 16.0, "Test", 0);
        assert!(state.enqueue(job(queued_key.clone())).is_empty());
        assert_eq!(state.queue.len(), 1);

        // Completing a running job stores its result and starts the queued one.
        let finished_key = name_key("icon-0", 16.0, "Test", 0);
        let (next, changed) = state.complete(&finished_key, Ok(image(4, 4)));
        assert!(changed);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].key, queued_key);
        assert!(state.running.contains(&queued_key));
        assert_eq!(state.queue.len(), 0);
        assert!(state.cache.get(&finished_key).unwrap().is_some());
    }

    #[test]
    fn state_rejects_requests_at_pending_limit() {
        let mut state = IconState::with_limits(256, 1024 * 1024);
        // Fill running and queue to the pending limit.
        for index in 0..MAX_PENDING_JOBS {
            let key = name_key(&format!("icon-{index}"), 16.0, "Test", 0);
            state.enqueue(job(key));
        }
        assert_eq!(state.pending.len(), MAX_PENDING_JOBS);
        let extra = name_key("extra", 16.0, "Test", 0);
        assert!(state.enqueue(job(extra.clone())).is_empty());
        assert!(!state.pending.contains(&extra));
    }

    #[test]
    fn state_caches_misses_and_ignores_stale_generation_results() {
        let mut state = IconState::with_limits(32, 1024 * 1024);
        assert!(state.set_theme("Test".to_string()));
        assert!(!state.set_theme("Test".to_string()));
        let generation = state.generation;

        let stale = name_key("stale", 16.0, "Test", generation);
        state.enqueue(job(stale.clone()));
        // Change overrides: invalidates named entries and generation.
        let mut overrides = BTreeMap::new();
        overrides.insert("app".to_string(), "other".to_string());
        assert!(state.configure(&overrides));
        assert!(!state.configure(&overrides));
        let (next, changed) = state.complete(&stale, Ok(image(4, 4)));
        assert!(!changed);
        assert!(next.is_empty());
        assert!(state.cache.get(&stale).is_none());
        assert!(state.pending.is_empty());

        let fresh = name_key("missing", 16.0, "Test", state.generation);
        let started = state.enqueue(job(fresh.clone()));
        assert_eq!(started.len(), 1);
        let (_, changed) = state.complete(&fresh, Err(()));
        assert!(changed);
        assert_eq!(state.cache.get(&fresh), Some(None));
    }

    #[test]
    fn theme_change_purges_queued_names_but_keeps_rgba_jobs() {
        let mut state = IconState::with_limits(32, 1024 * 1024);
        state.set_theme("Test".to_string());
        for index in 0..MAX_RUNNING_JOBS {
            state.enqueue(job(name_key(
                &format!("run-{index}"),
                16.0,
                "Test",
                state.generation,
            )));
        }
        let pixels: Arc<[u8]> = Arc::from([0u8; 16].as_slice());
        let rgba_key = CacheKey::Rgba {
            pixels: pixels.clone(),
            width: 2,
            height: 2,
            size_bits: 16.0f32.to_bits(),
            scale_bits: RENDER_SCALE.to_bits(),
        };
        let queued_name = name_key("queued", 16.0, "Test", state.generation);
        state.enqueue(job(queued_name.clone()));
        state.enqueue(job(rgba_key.clone()));
        assert_eq!(state.queue.len(), 2);

        assert!(state.set_theme("Other".to_string()));
        assert_eq!(state.queue.len(), 1);
        assert_eq!(state.queue[0].key, rgba_key);
        assert!(!state.pending.contains(&queued_name));
        assert!(state.pending.contains(&rgba_key));
        // Old running name jobs still finish (and are discarded).
        let old = name_key("run-0", 16.0, "Test", 1);
        let (next, changed) = state.complete(&old, Ok(image(4, 4)));
        assert!(!changed);
        // One slot opens and the retained RGBA job starts.
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].key, rgba_key);
        assert!(state.cache.get(&old).is_none());
    }
}
