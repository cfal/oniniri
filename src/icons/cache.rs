//! Bounded in-memory icon cache keyed by name, size, scale and theme (or by
//! RGBA tray pixel identity).

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use gpui::RenderImage;

pub(crate) const DEFAULT_MAX_ENTRIES: usize = 256;
pub(crate) const DEFAULT_MAX_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone)]
pub(crate) enum CacheKey {
    Name {
        name: String,
        size_bits: u32,
        scale_bits: u32,
        theme: String,
        generation: u64,
    },
    Rgba {
        pixels: Arc<[u8]>,
        width: u32,
        height: u32,
        size_bits: u32,
        scale_bits: u32,
    },
}

impl CacheKey {
    pub(crate) fn is_name(&self) -> bool {
        matches!(self, CacheKey::Name { .. })
    }

    pub(crate) fn name_generation(&self) -> Option<u64> {
        match self {
            CacheKey::Name { generation, .. } => Some(*generation),
            CacheKey::Rgba { .. } => None,
        }
    }

    pub(crate) fn size_bits(&self) -> u32 {
        match self {
            CacheKey::Name { size_bits, .. } | CacheKey::Rgba { size_bits, .. } => *size_bits,
        }
    }

    pub(crate) fn scale_bits(&self) -> u32 {
        match self {
            CacheKey::Name { scale_bits, .. } | CacheKey::Rgba { scale_bits, .. } => *scale_bits,
        }
    }
}

impl std::fmt::Debug for CacheKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CacheKey::Name {
                name,
                size_bits,
                scale_bits,
                theme,
                generation,
            } => f
                .debug_struct("Name")
                .field("name", name)
                .field("size_bits", size_bits)
                .field("scale_bits", scale_bits)
                .field("theme", theme)
                .field("generation", generation)
                .finish(),
            CacheKey::Rgba {
                pixels,
                width,
                height,
                size_bits,
                scale_bits,
            } => f
                .debug_struct("Rgba")
                .field("ptr", &(Arc::as_ptr(pixels) as *const u8 as usize))
                .field("len", &pixels.len())
                .field("width", width)
                .field("height", height)
                .field("size_bits", size_bits)
                .field("scale_bits", scale_bits)
                .finish(),
        }
    }
}

impl PartialEq for CacheKey {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                CacheKey::Name {
                    name: left_name,
                    size_bits: left_size,
                    scale_bits: left_scale,
                    theme: left_theme,
                    generation: left_generation,
                },
                CacheKey::Name {
                    name: right_name,
                    size_bits: right_size,
                    scale_bits: right_scale,
                    theme: right_theme,
                    generation: right_generation,
                },
            ) => {
                left_name == right_name
                    && left_size == right_size
                    && left_scale == right_scale
                    && left_theme == right_theme
                    && left_generation == right_generation
            }
            (
                CacheKey::Rgba {
                    pixels: left_pixels,
                    width: left_width,
                    height: left_height,
                    size_bits: left_size,
                    scale_bits: left_scale,
                },
                CacheKey::Rgba {
                    pixels: right_pixels,
                    width: right_width,
                    height: right_height,
                    size_bits: right_size,
                    scale_bits: right_scale,
                },
            ) => {
                Arc::ptr_eq(left_pixels, right_pixels)
                    && left_width == right_width
                    && left_height == right_height
                    && left_size == right_size
                    && left_scale == right_scale
            }
            _ => false,
        }
    }
}

impl Eq for CacheKey {}

impl Hash for CacheKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            CacheKey::Name {
                name,
                size_bits,
                scale_bits,
                theme,
                generation,
            } => {
                0u8.hash(state);
                name.hash(state);
                size_bits.hash(state);
                scale_bits.hash(state);
                theme.hash(state);
                generation.hash(state);
            }
            CacheKey::Rgba {
                pixels,
                width,
                height,
                size_bits,
                scale_bits,
            } => {
                1u8.hash(state);
                // Equality compares allocation identity and the cache key keeps
                // the allocation alive, so the data pointer is stable and unique.
                (Arc::as_ptr(pixels) as *const u8 as usize).hash(state);
                pixels.len().hash(state);
                width.hash(state);
                height.hash(state);
                size_bits.hash(state);
                scale_bits.hash(state);
            }
        }
    }
}

struct Entry {
    image: Option<Arc<RenderImage>>,
    bytes: usize,
    last_used: u64,
}

pub(crate) struct IconCache {
    entries: HashMap<CacheKey, Entry>,
    bytes: usize,
    tick: u64,
    max_entries: usize,
    max_bytes: usize,
}

impl Default for IconCache {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_ENTRIES, DEFAULT_MAX_BYTES)
    }
}

impl IconCache {
    pub(crate) fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            bytes: 0,
            tick: 0,
            max_entries,
            max_bytes,
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    /// Returns `Some(None)` for a cached miss, `Some(Some(image))` for a hit.
    pub(crate) fn get(&mut self, key: &CacheKey) -> Option<Option<Arc<RenderImage>>> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let entry = self.entries.get_mut(key)?;
        entry.last_used = tick;
        Some(entry.image.clone())
    }

    pub(crate) fn insert(&mut self, key: CacheKey, image: Option<Arc<RenderImage>>) {
        if self.max_entries == 0 {
            return;
        }
        let bytes = image
            .as_ref()
            .map_or(0, |image| image.as_bytes(0).map_or(0, <[u8]>::len));
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some(previous) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(previous.bytes);
        }
        if bytes > self.max_bytes {
            return;
        }
        self.entries.insert(
            key.clone(),
            Entry {
                image,
                bytes,
                last_used: tick,
            },
        );
        self.bytes += bytes;
        while self.entries.len() > self.max_entries || self.bytes > self.max_bytes {
            let victim = self
                .entries
                .iter()
                .filter(|(candidate, _)| **candidate != key)
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(candidate, _)| candidate.clone());
            match victim {
                Some(victim) => {
                    if let Some(removed) = self.entries.remove(&victim) {
                        self.bytes = self.bytes.saturating_sub(removed.bytes);
                    }
                }
                None => {
                    if (self.bytes > self.max_bytes || self.entries.len() > self.max_entries)
                        && let Some(removed) = self.entries.remove(&key)
                    {
                        self.bytes = self.bytes.saturating_sub(removed.bytes);
                    }
                    break;
                }
            }
        }
    }

    pub(crate) fn clear_names(&mut self) {
        let mut removed = 0usize;
        self.entries.retain(|key, entry| {
            if key.is_name() {
                removed += entry.bytes;
                false
            } else {
                true
            }
        });
        self.bytes = self.bytes.saturating_sub(removed);
    }

    #[cfg(test)]
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Frame, RgbaImage};

    fn key(name: &str) -> CacheKey {
        CacheKey::Name {
            name: name.to_string(),
            size_bits: 16.0f32.to_bits(),
            scale_bits: 2.0f32.to_bits(),
            theme: "Test".to_string(),
            generation: 0,
        }
    }

    fn rgba_key(bytes: &Arc<[u8]>) -> CacheKey {
        CacheKey::Rgba {
            pixels: bytes.clone(),
            width: 2,
            height: 2,
            size_bits: 16.0f32.to_bits(),
            scale_bits: 2.0f32.to_bits(),
        }
    }

    fn image(width: u32, height: u32) -> Arc<RenderImage> {
        let buffer = RgbaImage::new(width, height);
        Arc::new(RenderImage::new(vec![Frame::new(buffer)]))
    }

    #[test]
    fn key_equality_tracks_name_size_scale_theme_and_generation() {
        assert_eq!(key("a"), key("a"));
        assert_ne!(key("a"), key("b"));
        let mut different_size = key("a");
        if let CacheKey::Name { size_bits, .. } = &mut different_size {
            *size_bits = 24.0f32.to_bits();
        }
        assert_ne!(key("a"), different_size);
        let mut different_theme = key("a");
        if let CacheKey::Name { theme, .. } = &mut different_theme {
            *theme = "Other".to_string();
        }
        assert_ne!(key("a"), different_theme);
        let mut different_generation = key("a");
        if let CacheKey::Name { generation, .. } = &mut different_generation {
            *generation = 1;
        }
        assert_ne!(key("a"), different_generation);
    }

    #[test]
    fn rgba_keys_compare_allocation_identity_not_contents() {
        let first: Arc<[u8]> = Arc::from([1u8, 2, 3, 4].as_slice());
        let same = first.clone();
        let separate: Arc<[u8]> = Arc::from([1u8, 2, 3, 4].as_slice());
        assert_eq!(rgba_key(&first), rgba_key(&same));
        assert_ne!(rgba_key(&first), rgba_key(&separate));
    }

    #[test]
    fn cache_evicts_least_recently_used_by_entry_count() {
        let mut cache = IconCache::new(2, 1024 * 1024);
        cache.insert(key("a"), Some(image(2, 2)));
        cache.insert(key("b"), None);
        assert!(cache.get(&key("a")).is_some());
        cache.insert(key("c"), Some(image(2, 2)));
        assert!(cache.get(&key("a")).is_some());
        assert!(cache.get(&key("b")).is_none());
        assert!(cache.get(&key("c")).is_some());
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn cache_evicts_by_byte_budget_and_skips_oversized_images() {
        let mut cache = IconCache::new(16, 2 * 2 * 4 * 2);
        cache.insert(key("a"), Some(image(2, 2)));
        assert_eq!(cache.bytes(), 16);
        cache.insert(key("b"), Some(image(2, 2)));
        assert_eq!(cache.bytes(), 32);
        cache.get(&key("a"));
        cache.insert(key("c"), Some(image(2, 2)));
        assert_eq!(cache.bytes(), 32);
        assert!(cache.get(&key("b")).is_none());
        assert!(cache.get(&key("a")).is_some());
        assert!(cache.get(&key("c")).is_some());

        let mut tiny = IconCache::new(16, 8);
        tiny.insert(key("big"), Some(image(4, 4)));
        assert_eq!(tiny.len(), 0);
        assert_eq!(tiny.bytes(), 0);
    }

    #[test]
    fn negative_entries_are_cached_and_count_toward_entries() {
        let mut cache = IconCache::new(2, 1024);
        cache.insert(key("missing"), None);
        assert_eq!(cache.get(&key("missing")), Some(None));
        cache.insert(key("also"), None);
        cache.insert(key("third"), None);
        assert!(cache.get(&key("missing")).is_none());
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn clear_names_keeps_rgba_entries_and_accounts_bytes() {
        let mut cache = IconCache::new(16, 1024 * 1024);
        cache.insert(key("named"), Some(image(2, 2)));
        let pixels: Arc<[u8]> = Arc::from([0u8; 16].as_slice());
        cache.insert(rgba_key(&pixels), Some(image(2, 2)));
        assert_eq!(cache.bytes(), 32);
        cache.clear_names();
        assert!(cache.get(&key("named")).is_none());
        assert!(cache.get(&rgba_key(&pixels)).is_some());
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.bytes(), 16);
        cache.clear();
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn zero_entry_cache_stores_nothing() {
        let mut cache = IconCache::new(0, 1024);
        cache.insert(key("a"), Some(image(1, 1)));
        assert_eq!(cache.len(), 0);
        assert!(cache.get(&key("a")).is_none());
    }
}
