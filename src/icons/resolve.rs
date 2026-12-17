//! Icon name resolution: explicit overrides, desktop entries, icon themes and
//! the legacy pixmap directories. All filesystem work here runs on background
//! workers.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub(crate) const MAX_ICON_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub(crate) const MAX_THEME_INDEX_BYTES: u64 = 512 * 1024;
pub(crate) const MAX_DESKTOP_FILE_BYTES: u64 = 64 * 1024;
pub(crate) const MAX_GTK_SETTINGS_BYTES: u64 = 64 * 1024;
pub(crate) const MAX_DESKTOP_ENTRIES: usize = 4096;
pub(crate) const MAX_DESKTOP_VISITED: usize = 8192;
pub(crate) const MAX_DESKTOP_TOTAL_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const MAX_DESKTOP_DEPTH: usize = 2;
pub(crate) const MAX_CACHED_DESKTOP_ENVS: usize = 4;
pub(crate) const MAX_THEME_DIRS: usize = 2048;
pub(crate) const MAX_THEMES: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileKind {
    Svg,
    Png,
    Ico,
    Auto,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedFile {
    pub path: PathBuf,
    pub kind: FileKind,
    pub symbolic: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IconEnv {
    pub home: Option<PathBuf>,
    pub config_home: Option<PathBuf>,
    pub icon_base_dirs: Vec<PathBuf>,
    pub pixmap_dirs: Vec<PathBuf>,
    pub application_dirs: Vec<PathBuf>,
}

fn non_empty_env(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}

impl IconEnv {
    /// Search locations from the XDG base directory specification. This reads
    /// environment variables only, never the filesystem.
    pub fn from_env() -> Self {
        let home = non_empty_env("HOME").map(PathBuf::from);
        let data_home = non_empty_env("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|home| home.join(".local/share")));
        let data_dirs: Vec<PathBuf> = non_empty_env("XDG_DATA_DIRS")
            .map(|value| std::env::split_paths(&value).collect())
            .filter(|dirs: &Vec<PathBuf>| !dirs.is_empty())
            .unwrap_or_else(|| {
                vec![
                    PathBuf::from("/usr/local/share"),
                    PathBuf::from("/usr/share"),
                ]
            });
        let config_home = non_empty_env("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|home| home.join(".config")));

        let mut icon_base_dirs = Vec::new();
        if let Some(home) = &home {
            icon_base_dirs.push(home.join(".icons"));
        }
        if let Some(data_home) = &data_home {
            icon_base_dirs.push(data_home.join("icons"));
        }
        for dir in &data_dirs {
            icon_base_dirs.push(dir.join("icons"));
        }
        dedupe(&mut icon_base_dirs);

        let mut pixmap_dirs = Vec::new();
        if let Some(data_home) = &data_home {
            pixmap_dirs.push(data_home.join("pixmaps"));
        }
        for dir in &data_dirs {
            pixmap_dirs.push(dir.join("pixmaps"));
        }
        let system_pixmaps = PathBuf::from("/usr/share/pixmaps");
        if !pixmap_dirs.contains(&system_pixmaps) {
            pixmap_dirs.push(system_pixmaps);
        }
        dedupe(&mut pixmap_dirs);

        let mut application_dirs = Vec::new();
        if let Some(data_home) = &data_home {
            application_dirs.push(data_home.join("applications"));
        }
        for dir in &data_dirs {
            application_dirs.push(dir.join("applications"));
        }
        dedupe(&mut application_dirs);

        Self {
            home,
            config_home,
            icon_base_dirs,
            pixmap_dirs,
            application_dirs,
        }
    }
}

fn dedupe(paths: &mut Vec<PathBuf>) {
    let mut seen = HashSet::new();
    paths.retain(|path| seen.insert(path.clone()));
}

pub(crate) fn read_file_capped(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    #[cfg(unix)]
    let options = {
        use std::os::unix::fs::OpenOptionsExt;
        // Linux/Android O_NONBLOCK. Opening a FIFO without a writer would block
        // forever; the regular-file check below rejects it immediately.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        const O_NONBLOCK: i32 = 0;
        let mut options = fs::OpenOptions::new();
        options.read(true).custom_flags(O_NONBLOCK);
        options
    };
    #[cfg(not(unix))]
    let options = {
        let mut options = fs::OpenOptions::new();
        options.read(true);
        options
    };
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    if metadata.len() > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file exceeds size limit",
        ));
    }
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file exceeds size limit",
        ));
    }
    Ok(bytes)
}

pub(crate) fn explicit_theme_override() -> Option<String> {
    std::env::var("ONINIRI_ICON_THEME")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Reads the GTK icon theme name from the user's settings, falling back to
/// `hicolor`. Runs on a background worker.
pub(crate) fn detect_theme(env: &IconEnv) -> String {
    if let Some(theme) = explicit_theme_override() {
        return theme;
    }
    if let Some(config_home) = &env.config_home {
        for relative in ["gtk-3.0/settings.ini", "gtk-4.0/settings.ini"] {
            let path = config_home.join(relative);
            let Ok(bytes) = read_file_capped(&path, MAX_GTK_SETTINGS_BYTES) else {
                continue;
            };
            let text = String::from_utf8_lossy(&bytes);
            if let Some(theme) = parse_gtk_icon_theme(&text) {
                return theme;
            }
        }
    }
    "hicolor".to_string()
}

fn parse_gtk_icon_theme(text: &str) -> Option<String> {
    let mut in_settings = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            let section = rest.split(']').next().unwrap_or_default().trim();
            in_settings = section == "Settings";
            continue;
        }
        if !in_settings {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() == "gtk-icon-theme-name" {
            let value = value.trim().trim_matches(|ch| ch == '"' || ch == '\'');
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn path_from_user(value: &str, env: &IconEnv) -> Option<PathBuf> {
    if let Some(rest) = value.strip_prefix("~/") {
        let home = env.home.as_ref()?;
        return Some(home.join(rest));
    }
    if value == "~" {
        return env.home.clone();
    }
    let path = Path::new(value);
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        None
    }
}

fn kind_for_name(name: &str) -> FileKind {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".svg") {
        FileKind::Svg
    } else if lower.ends_with(".png") {
        FileKind::Png
    } else if lower.ends_with(".ico") {
        FileKind::Ico
    } else {
        FileKind::Auto
    }
}

fn has_known_extension(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".svg") || lower.ends_with(".png") || lower.ends_with(".ico")
}

fn strip_known_extension(name: &str) -> Option<&str> {
    let lower = name.to_ascii_lowercase();
    for ext in [".svg", ".png", ".ico"] {
        if lower.ends_with(ext) && name.len() > ext.len() {
            return Some(&name[..name.len() - ext.len()]);
        }
    }
    None
}

fn safe_icon_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.starts_with('.')
        && name != "."
        && name != ".."
        && !name.chars().any(|ch| ch.is_control())
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
}

fn path_is_symbolic(path: &Path, requested_symbolic: bool) -> bool {
    if requested_symbolic {
        return true;
    }
    if path
        .file_stem()
        .and_then(OsStr::to_str)
        .is_some_and(|stem| stem.ends_with("-symbolic"))
    {
        return true;
    }
    path.components().any(|component| match component {
        Component::Normal(part) => part
            .to_str()
            .is_some_and(|part| part.eq_ignore_ascii_case("symbolic")),
        _ => false,
    })
}

fn resolved_from_path(path: PathBuf, requested_symbolic: bool) -> ResolvedFile {
    let file_name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
    ResolvedFile {
        kind: kind_for_name(file_name),
        symbolic: path_is_symbolic(&path, requested_symbolic),
        path,
    }
}

fn resolve_file_path(path: PathBuf, requested_symbolic: bool) -> Option<ResolvedFile> {
    let metadata = fs::metadata(&path).ok()?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_ICON_FILE_BYTES {
        return None;
    }
    Some(resolved_from_path(path, requested_symbolic))
}

fn resolve_path_or_reference(
    value: &str,
    theme: &str,
    env: &IconEnv,
    target_px: u32,
) -> Option<ResolvedFile> {
    if let Some(path) = path_from_user(value, env) {
        return resolve_file_path(path, false);
    }
    lookup_theme_or_pixmap_variants(value, theme, env, target_px)
}

fn resolve_override(
    value: &str,
    theme: &str,
    env: &IconEnv,
    target_px: u32,
) -> Option<ResolvedFile> {
    resolve_path_or_reference(value, theme, env, target_px)
}

fn name_variants(name: &str) -> Vec<&str> {
    let mut variants = Vec::with_capacity(3);
    variants.push(name);
    if let Some(stripped) = name.strip_suffix("-symbolic")
        && !stripped.is_empty()
    {
        variants.push(stripped);
    }
    if let Some(without_extension) = strip_known_extension(name)
        && without_extension != name
        && !without_extension.is_empty()
    {
        variants.push(without_extension);
    }
    variants
}

fn lookup_theme_or_pixmap_variants(
    name: &str,
    theme: &str,
    env: &IconEnv,
    target_px: u32,
) -> Option<ResolvedFile> {
    let mut owned = name_variants(name)
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
    if let Some(base) = strip_known_extension(name) {
        if !base.ends_with("-symbolic") && !base.is_empty() {
            owned.push(format!("{base}-symbolic"));
        }
    } else if !name.ends_with("-symbolic") && !name.is_empty() {
        owned.push(format!("{name}-symbolic"));
    }
    for variant in owned {
        let requested_symbolic = variant.ends_with("-symbolic");
        if !safe_icon_name(&variant) {
            continue;
        }
        if let Some(path) = lookup_theme_exact(&variant, theme, env, target_px) {
            return Some(resolved_from_path(path, requested_symbolic));
        }
        if let Some(path) = lookup_pixmap_exact(&variant, env) {
            return Some(resolved_from_path(path, requested_symbolic));
        }
    }
    None
}

fn lookup_pixmap_exact(name: &str, env: &IconEnv) -> Option<PathBuf> {
    if !safe_icon_name(name) {
        return None;
    }
    let names = candidate_filenames(name);
    for directory in &env.pixmap_dirs {
        for file_name in &names {
            let path = directory.join(file_name);
            if fs::metadata(&path).is_ok_and(|metadata| {
                metadata.is_file() && metadata.len() > 0 && metadata.len() <= MAX_ICON_FILE_BYTES
            }) {
                return Some(path);
            }
        }
    }
    None
}

fn candidate_filenames(name: &str) -> Vec<String> {
    if has_known_extension(name) {
        vec![name.to_string()]
    } else {
        vec![
            format!("{name}.svg"),
            format!("{name}.png"),
            format!("{name}.ico"),
        ]
    }
}

#[derive(Clone, Debug)]
struct ThemeDirSpec {
    relative: PathBuf,
    size: u32,
    scale: u32,
    scalable: bool,
}

#[derive(Clone, Debug)]
struct ThemeDir {
    path: PathBuf,
    size: u32,
    scale: u32,
    scalable: bool,
    tier: usize,
}

#[derive(Clone, Debug)]
struct Theme {
    dirs: Vec<ThemeDir>,
    inherits: Vec<String>,
}

fn sanitize_relative_dir(value: &str) -> Option<PathBuf> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let mut result = PathBuf::new();
    for part in value.split('/') {
        let part = part.trim();
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.contains('\\')
            || part.contains('\0')
        {
            return None;
        }
        result.push(part);
    }
    if result.as_os_str().is_empty() {
        None
    } else {
        Some(result)
    }
}

fn parse_u32(value: Option<&str>) -> Option<u32> {
    value.and_then(|text| text.trim().parse::<u32>().ok())
}

fn parse_inferred_scale_and_size(relative: &str) -> (Option<u32>, Option<u32>) {
    let mut inferred_size = None;
    let mut inferred_scale = None;
    for part in relative.split('/') {
        let part = part.trim();
        let (base, scale) = match part.split_once('@') {
            Some((base, scale_part)) => {
                let scale = scale_part
                    .trim_end_matches(['x', 'X'])
                    .parse::<u32>()
                    .ok()
                    .filter(|scale| *scale > 0);
                (base, scale)
            }
            None => (part, None),
        };
        if let Some(scale) = scale {
            inferred_scale.get_or_insert(scale);
        }
        let size = if let Some((width, _height)) = base.split_once('x') {
            width.parse::<u32>().ok()
        } else {
            base.parse::<u32>().ok()
        };
        if let Some(size) = size.filter(|size| *size > 0) {
            inferred_size.get_or_insert(size);
        }
    }
    (inferred_size, inferred_scale)
}

fn parse_theme_index(text: &str) -> (Vec<ThemeDirSpec>, Vec<String>) {
    let mut sections: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut current = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            let Some(end) = rest.find(']') else {
                continue;
            };
            current = rest[..end].trim().to_string();
            sections.entry(current.clone()).or_default();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if current.is_empty() {
            continue;
        }
        sections
            .entry(current.clone())
            .or_default()
            .insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
    }

    let main = sections.get("Icon Theme");
    let mut inherits = Vec::new();
    if let Some(value) = main.and_then(|keys| keys.get("inherits")) {
        for name in value
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            if inherits.len() < MAX_THEMES && !inherits.iter().any(|existing| existing == name) {
                inherits.push(name.to_string());
            }
        }
    }

    let mut dirs = Vec::new();
    let mut seen = HashSet::new();
    for key in ["directories", "scaleddirectories"] {
        let Some(list) = main.and_then(|keys| keys.get(key)) else {
            continue;
        };
        for entry in list
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
        {
            if dirs.len() >= MAX_THEME_DIRS {
                break;
            }
            if !seen.insert(entry.to_string()) {
                continue;
            }
            let Some(relative) = sanitize_relative_dir(entry) else {
                continue;
            };
            let section = sections.get(entry);
            let (inferred_size, inferred_scale) = parse_inferred_scale_and_size(entry);
            let size = parse_u32(
                section
                    .and_then(|keys| keys.get("size"))
                    .map(String::as_str),
            )
            .or(inferred_size)
            .unwrap_or(0);
            let scale = parse_u32(
                section
                    .and_then(|keys| keys.get("scale"))
                    .map(String::as_str),
            )
            .or(inferred_scale)
            .unwrap_or(1)
            .max(1);
            let declared_scalable = section
                .and_then(|keys| keys.get("type"))
                .map(String::as_str)
                .is_some_and(|kind| kind.eq_ignore_ascii_case("scalable"));
            let directory_scalable = entry.split('/').any(|part| {
                part.eq_ignore_ascii_case("scalable") || part.eq_ignore_ascii_case("symbolic")
            });
            dirs.push(ThemeDirSpec {
                relative,
                size,
                scale,
                scalable: declared_scalable || directory_scalable,
            });
        }
    }

    (dirs, inherits)
}

fn load_theme(name: &str, env: &IconEnv) -> Option<Theme> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains('\0') {
        return None;
    }
    // Theme directories with the same name may exist in several XDG data
    // directories (for example flatpak exports and /usr/share). Merge them
    // using the first readable index.theme for metadata and inheritance.
    let mut specs: Option<Vec<ThemeDirSpec>> = None;
    let mut inherits = Vec::new();
    for base in &env.icon_base_dirs {
        let directory = base.join(name);
        if !directory.is_dir() {
            continue;
        }
        let index = directory.join("index.theme");
        let Ok(bytes) = read_file_capped(&index, MAX_THEME_INDEX_BYTES) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let (parsed_specs, parsed_inherits) = parse_theme_index(&text);
        specs = Some(parsed_specs);
        inherits = parsed_inherits;
        break;
    }
    let specs = specs?;
    let mut dirs = Vec::new();
    let max_dirs = MAX_THEME_DIRS * 2;
    for (tier, base) in env.icon_base_dirs.iter().enumerate() {
        let directory = base.join(name);
        if !directory.is_dir() {
            continue;
        }
        for spec in &specs {
            if dirs.len() >= max_dirs {
                break;
            }
            let path = directory.join(&spec.relative);
            if !path.is_dir() {
                continue;
            }
            dirs.push(ThemeDir {
                path,
                size: spec.size,
                scale: spec.scale,
                scalable: spec.scalable,
                tier,
            });
        }
        if dirs.len() >= max_dirs {
            break;
        }
    }
    Some(Theme { dirs, inherits })
}

fn theme_chain(theme: &str, env: &IconEnv) -> Vec<Theme> {
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut queue = VecDeque::new();
    let primary = if theme.trim().is_empty() {
        "hicolor"
    } else {
        theme.trim()
    };
    queue.push_back(primary.to_string());
    while let Some(name) = queue.pop_front() {
        if chain.len() >= MAX_THEMES {
            break;
        }
        if !seen.insert(name.clone()) {
            continue;
        }
        let Some(loaded) = load_theme(&name, env) else {
            continue;
        };
        for parent in &loaded.inherits {
            if !seen.contains(parent) && queue.len() < MAX_THEMES * 2 {
                queue.push_back(parent.clone());
            }
        }
        chain.push(loaded);
    }
    if seen.insert("hicolor".to_string())
        && chain.len() < MAX_THEMES
        && let Some(loaded) = load_theme("hicolor", env)
    {
        chain.push(loaded);
    }
    // Some standard symbolic icon names are only shipped by Adwaita even when
    // the selected theme inherits hicolor. Use it as a last-resort source.
    if seen.insert("Adwaita".to_string())
        && chain.len() < MAX_THEMES
        && let Some(loaded) = load_theme("Adwaita", env)
    {
        chain.push(loaded);
    }
    chain
}

fn extension_rank(file_name: &str) -> u8 {
    match kind_for_name(file_name) {
        FileKind::Svg => 0,
        FileKind::Png => 1,
        FileKind::Ico => 2,
        FileKind::Auto => 3,
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct ThemeScore {
    category: u8,
    difference: u64,
    extension: u8,
    tier: usize,
    path: String,
}

fn lookup_theme_exact(name: &str, theme: &str, env: &IconEnv, target_px: u32) -> Option<PathBuf> {
    if !safe_icon_name(name) {
        return None;
    }
    let filenames = candidate_filenames(name);
    let chain = theme_chain(theme, env);
    for loaded in &chain {
        let mut best: Option<(ThemeScore, PathBuf)> = None;
        for dir in &loaded.dirs {
            let effective = dir.size.saturating_mul(dir.scale);
            let category = if dir.scalable {
                1u8
            } else if effective == target_px {
                0
            } else if effective > target_px {
                2
            } else {
                3
            };
            let difference = u64::from(effective.abs_diff(target_px));
            for file_name in &filenames {
                let path = dir.path.join(file_name);
                let Ok(metadata) = fs::metadata(&path) else {
                    continue;
                };
                if !metadata.is_file()
                    || metadata.len() == 0
                    || metadata.len() > MAX_ICON_FILE_BYTES
                {
                    continue;
                }
                let score = ThemeScore {
                    category,
                    difference,
                    extension: extension_rank(file_name),
                    tier: dir.tier,
                    path: path.to_string_lossy().into_owned(),
                };
                if best.as_ref().is_none_or(|(existing, _)| score < *existing) {
                    best = Some((score, path));
                }
            }
        }
        if let Some((_, path)) = best {
            return Some(path);
        }
    }
    None
}

#[derive(Clone, Debug)]
struct ParsedDesktop {
    icon: Option<String>,
    startup_wm_class: Option<String>,
    hidden: bool,
}

enum DesktopIcon {
    Icon(String),
    None,
    Hidden,
}

fn unescape_desktop(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn parse_desktop_entry(bytes: &[u8]) -> Option<ParsedDesktop> {
    let text = String::from_utf8_lossy(bytes);
    let mut in_main = false;
    let mut saw_section = false;
    let mut icon = None;
    let mut startup_wm_class = None;
    let mut hidden = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            let section = rest.split(']').next().unwrap_or_default().trim();
            in_main = section == "Desktop Entry";
            saw_section = true;
            continue;
        }
        if !in_main {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "Icon" => {
                let value = unescape_desktop(value);
                icon = if value.is_empty() { None } else { Some(value) };
            }
            "StartupWMClass" => {
                let value = unescape_desktop(value);
                startup_wm_class = if value.is_empty() { None } else { Some(value) };
            }
            "Hidden" => hidden = value.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }
    if !saw_section {
        return None;
    }
    Some(ParsedDesktop {
        icon,
        startup_wm_class,
        hidden,
    })
}

fn desktop_file_id(relative: &Path) -> Option<String> {
    let text = relative.to_str()?;
    let text = text.strip_suffix(".desktop")?;
    if text.is_empty() {
        return None;
    }
    Some(text.replace('/', "-"))
}

#[derive(Clone, Debug)]
struct DesktopRecord {
    icon: Option<String>,
    hidden: bool,
    tier: usize,
}

#[derive(Default)]
struct DesktopIndex {
    by_id: HashMap<String, DesktopRecord>,
    by_wm_class: HashMap<String, DesktopRecord>,
}

impl DesktopIndex {
    fn insert(&mut self, file_id: String, parsed: ParsedDesktop, tier: usize) {
        let ParsedDesktop {
            icon,
            startup_wm_class,
            hidden,
        } = parsed;
        let record = DesktopRecord {
            icon: icon.clone(),
            hidden,
            tier,
        };
        self.by_id
            .entry(file_id.to_ascii_lowercase())
            .or_insert_with(|| record.clone());
        if let Some(class) = startup_wm_class {
            self.by_wm_class
                .entry(class.to_ascii_lowercase())
                .or_insert(record);
        }
    }

    fn lookup(&self, app_id: &str) -> DesktopIcon {
        let stripped = app_id.strip_suffix(".desktop").filter(|id| !id.is_empty());
        for id in std::iter::once(app_id).chain(stripped) {
            let key = id.to_ascii_lowercase();
            let id_record = self.by_id.get(&key);
            let wm_record = self.by_wm_class.get(&key);
            let record = match (id_record, wm_record) {
                (Some(id_record), Some(wm_record)) => {
                    if (wm_record.tier, 1u8) < (id_record.tier, 0u8) {
                        Some(wm_record)
                    } else {
                        Some(id_record)
                    }
                }
                (Some(record), None) | (None, Some(record)) => Some(record),
                (None, None) => None,
            };
            if let Some(record) = record {
                return if record.hidden {
                    DesktopIcon::Hidden
                } else if let Some(icon) = &record.icon {
                    DesktopIcon::Icon(icon.clone())
                } else {
                    DesktopIcon::None
                };
            }
        }
        DesktopIcon::None
    }
}

#[derive(Default)]
struct DesktopBudget {
    visited: usize,
    files: usize,
    bytes: usize,
}

impl DesktopBudget {
    fn exhausted(&self) -> bool {
        self.visited >= MAX_DESKTOP_VISITED
            || self.files >= MAX_DESKTOP_ENTRIES
            || self.bytes >= MAX_DESKTOP_TOTAL_BYTES
    }
}

fn scan_desktop_dir(
    root: &Path,
    directory: &Path,
    depth: usize,
    tier: usize,
    budget: &mut DesktopBudget,
    index: &mut DesktopIndex,
) {
    if depth > MAX_DESKTOP_DEPTH || budget.exhausted() {
        return;
    }
    let Ok(mut entries) = fs::read_dir(directory) else {
        return;
    };
    while !budget.exhausted() {
        let Some(entry) = entries.next() else {
            break;
        };
        let Ok(entry) = entry else {
            continue;
        };
        budget.visited = budget.visited.saturating_add(1);
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if depth < MAX_DESKTOP_DEPTH {
                let path = entry.path();
                scan_desktop_dir(root, &path, depth + 1, tier, budget, index);
            }
            continue;
        }
        // Only regular files are safe to open. FIFOs, sockets, devices and
        // symlinks are skipped before any blocking syscall can occur.
        if !file_type.is_file() {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !name.ends_with(".desktop") {
            continue;
        }
        let path = entry.path();
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        let Some(file_id) = desktop_file_id(relative) else {
            continue;
        };
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file()
            || metadata.len() == 0
            || metadata.len() > MAX_DESKTOP_FILE_BYTES
            || budget.bytes.saturating_add(metadata.len() as usize) > MAX_DESKTOP_TOTAL_BYTES
        {
            continue;
        }
        let Ok(bytes) = read_file_capped(&path, MAX_DESKTOP_FILE_BYTES) else {
            continue;
        };
        budget.files = budget.files.saturating_add(1);
        budget.bytes = budget.bytes.saturating_add(bytes.len());
        if let Some(parsed) = parse_desktop_entry(&bytes) {
            index.insert(file_id, parsed, tier);
        }
    }
}

fn build_desktop_index(env: &IconEnv) -> DesktopIndex {
    let mut index = DesktopIndex::default();
    let mut budget = DesktopBudget::default();
    for (tier, directory) in env.application_dirs.iter().enumerate() {
        if budget.exhausted() {
            break;
        }
        scan_desktop_dir(directory, directory, 0, tier, &mut budget, &mut index);
    }
    index
}

/// Bounded cache of desktop-entry indexes shared by all icon loader jobs.
pub(crate) struct DesktopIndexCache {
    entries: Mutex<Vec<(Vec<PathBuf>, Arc<DesktopIndex>)>>,
    builds: AtomicUsize,
}

impl Default for DesktopIndexCache {
    fn default() -> Self {
        Self::new()
    }
}

impl DesktopIndexCache {
    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::new(Vec::new()),
            builds: AtomicUsize::new(0),
        }
    }

    fn get(&self, env: &IconEnv) -> Arc<DesktopIndex> {
        let key = &env.application_dirs;
        {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(position) = entries.iter().position(|(cached, _)| cached == key) {
                let (cached_key, index) = entries.remove(position);
                entries.push((cached_key, index.clone()));
                return index;
            }
        }
        let index = Arc::new(build_desktop_index(env));
        self.builds.fetch_add(1, Ordering::Relaxed);
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = entries.iter().find(|(cached, _)| cached == key) {
            return existing.1.clone();
        }
        entries.push((key.clone(), index.clone()));
        if entries.len() > MAX_CACHED_DESKTOP_ENVS {
            entries.remove(0);
        }
        index
    }

    #[cfg(test)]
    pub(crate) fn build_count(&self) -> usize {
        self.builds.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn cached_len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

#[cfg(test)]
pub(crate) fn resolve_name(
    request: &str,
    theme: &str,
    overrides: &BTreeMap<String, String>,
    env: &IconEnv,
    target_px: u32,
) -> Option<ResolvedFile> {
    let cache = DesktopIndexCache::new();
    resolve_name_cached(request, theme, overrides, env, target_px, &cache)
}

pub(crate) fn resolve_name_cached(
    request: &str,
    theme: &str,
    overrides: &BTreeMap<String, String>,
    env: &IconEnv,
    target_px: u32,
    desktop_cache: &DesktopIndexCache,
) -> Option<ResolvedFile> {
    let request = request.trim();
    if request.is_empty() {
        return None;
    }

    // 1. Explicit overrides take precedence and are authoritative.
    let override_value = overrides.get(request).or_else(|| {
        request
            .strip_suffix(".desktop")
            .and_then(|stripped| overrides.get(stripped))
    });
    if let Some(value) = override_value {
        let value = value.trim();
        if value.is_empty() {
            return None;
        }
        return resolve_override(value, theme, env, target_px);
    }

    // A direct filesystem path passed as an icon name.
    if request.starts_with('/') || request.starts_with("~/") || request == "~" {
        return path_from_user(request, env).and_then(|path| resolve_file_path(path, false));
    }

    // Symbolic status names are theme icons, not application ids. Resolve them
    // without building or consulting the desktop-entry index.
    let request_base = request.strip_suffix(".desktop").unwrap_or(request);
    if request_base.ends_with("-symbolic") {
        if let Some(found) = lookup_theme_or_pixmap_variants(request, theme, env, target_px) {
            return Some(found);
        }
        if !request_base.is_empty() && request_base != request {
            return lookup_theme_or_pixmap_variants(request_base, theme, env, target_px);
        }
        return None;
    }

    // 2. Desktop entries for application ids.
    match desktop_cache.get(env).lookup(request) {
        DesktopIcon::Hidden => return None,
        DesktopIcon::Icon(value) => {
            if let Some(found) = resolve_path_or_reference(&value, theme, env, target_px) {
                return Some(found);
            }
        }
        DesktopIcon::None => {}
    }

    // 3. Themed icons (with -symbolic fallback) and legacy pixmaps.
    if let Some(found) = lookup_theme_or_pixmap_variants(request, theme, env, target_px) {
        return Some(found);
    }
    if let Some(base) = request.strip_suffix(".desktop")
        && !base.is_empty()
    {
        return lookup_theme_or_pixmap_variants(base, theme, env, target_px);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn env_for(root: &Path) -> IconEnv {
        let icon_base = root.join("icons");
        let app_dir = root.join("applications");
        let pixmap_dir = root.join("pixmaps");
        let config = root.join("config");
        fs::create_dir_all(&icon_base).unwrap();
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&pixmap_dir).unwrap();
        fs::create_dir_all(&config).unwrap();
        IconEnv {
            home: Some(root.to_path_buf()),
            config_home: Some(config),
            icon_base_dirs: vec![icon_base],
            pixmap_dirs: vec![pixmap_dir],
            application_dirs: vec![app_dir],
        }
    }

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::File::create(path).unwrap().write_all(bytes).unwrap();
    }

    fn write_theme(env: &IconEnv, name: &str, index: &str, dirs: &[(&str, &str, &[u8])]) {
        let base = env.icon_base_dirs[0].join(name);
        write_file(&base.join("index.theme"), index.as_bytes());
        for (relative, file, bytes) in dirs {
            write_file(&base.join(relative).join(file), bytes);
        }
    }

    #[test]
    fn explicit_override_path_and_theme_name_win_over_desktop_and_theme() {
        let temp = tempfile::tempdir().unwrap();
        let env = env_for(temp.path());
        write_theme(
            &env,
            "Test",
            "[Icon Theme]\nDirectories=16x16/apps\n[16x16/apps]\nSize=16\nType=Fixed\n",
            &[("16x16/apps", "override-name.svg", b"<svg/>")],
        );
        let explicit = temp.path().join("explicit.png");
        write_file(&explicit, b"png");
        let mut overrides = BTreeMap::new();
        overrides.insert("app".to_string(), explicit.to_string_lossy().into_owned());
        overrides.insert("module".to_string(), "override-name".to_string());
        let found = resolve_name("app", "Test", &overrides, &env, 16).unwrap();
        assert_eq!(found.path, explicit);
        assert_eq!(found.kind, FileKind::Png);
        let found = resolve_name("module", "Test", &overrides, &env, 16).unwrap();
        assert_eq!(
            found.path,
            env.icon_base_dirs[0].join("Test/16x16/apps/override-name.svg")
        );
        assert_eq!(found.kind, FileKind::Svg);
    }

    #[test]
    fn missing_explicit_override_falls_back_instead_of_using_other_sources() {
        let temp = tempfile::tempdir().unwrap();
        let env = env_for(temp.path());
        write_theme(
            &env,
            "Test",
            "[Icon Theme]\nDirectories=16x16/apps\n[16x16/apps]\nSize=16\nType=Fixed\n",
            &[("16x16/apps", "app.svg", b"<svg/>")],
        );
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "app".to_string(),
            "/definitely/missing/icon.png".to_string(),
        );
        assert!(resolve_name("app", "Test", &overrides, &env, 16).is_none());
    }

    #[test]
    fn desktop_entry_filename_and_startup_wm_class_are_resolved() {
        let temp = tempfile::tempdir().unwrap();
        let env = env_for(temp.path());
        write_theme(
            &env,
            "Test",
            "[Icon Theme]\nDirectories=16x16/apps\n[16x16/apps]\nSize=16\nType=Fixed\n",
            &[
                ("16x16/apps", "file-icon.svg", b"<svg/>"),
                ("16x16/apps", "wm-icon.svg", b"<svg/>"),
                ("16x16/apps", "class-icon.svg", b"<svg/>"),
            ],
        );
        let apps = &env.application_dirs[0];
        write_file(
            &apps.join("org.example.App.desktop"),
            b"[Desktop Entry]\nIcon[fr]=wrong\nIcon=file-icon\n[Desktop Action foo]\nIcon=nope\n",
        );
        write_file(
            &apps.join("wm.desktop"),
            b"[Desktop Entry]\nIcon=wm-icon\nStartupWMClass=Example.WM\n",
        );
        write_file(
            &apps.join("class.desktop"),
            b"[Desktop Entry]\nIcon=class-icon\nStartupWMClass=ClassOnly\n",
        );
        let found = resolve_name("org.example.App", "Test", &BTreeMap::new(), &env, 16).unwrap();
        assert!(found.path.ends_with("16x16/apps/file-icon.svg"));
        let found = resolve_name("EXAMPLE.WM", "Test", &BTreeMap::new(), &env, 16).unwrap();
        assert!(found.path.ends_with("16x16/apps/wm-icon.svg"));
        let found = resolve_name("ClassOnly", "Test", &BTreeMap::new(), &env, 16).unwrap();
        assert!(found.path.ends_with("16x16/apps/class-icon.svg"));
    }

    #[test]
    fn hidden_desktop_entry_prefers_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let env = env_for(temp.path());
        write_theme(
            &env,
            "Test",
            "[Icon Theme]\nDirectories=16x16/apps\n[16x16/apps]\nSize=16\nType=Fixed\n",
            &[("16x16/apps", "app.svg", b"<svg/>")],
        );
        write_file(
            &env.application_dirs[0].join("app.desktop"),
            b"[Desktop Entry]\nHidden=true\nIcon=app\n",
        );
        assert!(resolve_name("app", "Test", &BTreeMap::new(), &env, 16).is_none());
    }

    #[test]
    fn local_desktop_entry_shadows_system_entry() {
        let temp = tempfile::tempdir().unwrap();
        let mut env = env_for(temp.path());
        let system_apps = temp.path().join("system-applications");
        fs::create_dir_all(&system_apps).unwrap();
        env.application_dirs.push(system_apps.clone());
        write_theme(
            &env,
            "Test",
            "[Icon Theme]\nDirectories=16x16/apps\n[16x16/apps]\nSize=16\nType=Fixed\n",
            &[
                ("16x16/apps", "local.svg", b"<svg/>"),
                ("16x16/apps", "system.svg", b"<svg/>"),
            ],
        );
        write_file(
            &env.application_dirs[0].join("same.desktop"),
            b"[Desktop Entry]\nIcon=local\n",
        );
        write_file(
            &system_apps.join("same.desktop"),
            b"[Desktop Entry]\nIcon=system\n",
        );
        let found = resolve_name("same", "Test", &BTreeMap::new(), &env, 16).unwrap();
        assert!(found.path.ends_with("local.svg"));
    }

    #[test]
    fn theme_picks_size_closest_to_target_and_inherits() {
        let temp = tempfile::tempdir().unwrap();
        let env = env_for(temp.path());
        write_theme(
            &env,
            "Child",
            "[Icon Theme]\nDirectories=16x16/apps,32x32/apps\nInherits=Parent\n[16x16/apps]\nSize=16\nType=Fixed\n[32x32/apps]\nSize=32\nType=Fixed\n",
            &[
                ("16x16/apps", "app.svg", b"<svg/>"),
                ("32x32/apps", "app.svg", b"<svg/>"),
            ],
        );
        write_theme(
            &env,
            "Parent",
            "[Icon Theme]\nDirectories=24x24/apps\n[24x24/apps]\nSize=24\nType=Fixed\n",
            &[("24x24/apps", "parent-icon.svg", b"<svg/>")],
        );
        let found = resolve_name("app", "Child", &BTreeMap::new(), &env, 32).unwrap();
        assert!(found.path.ends_with("32x32/apps/app.svg"));
        let found = resolve_name("app", "Child", &BTreeMap::new(), &env, 16).unwrap();
        assert!(found.path.ends_with("16x16/apps/app.svg"));
        let found = resolve_name("parent-icon", "Child", &BTreeMap::new(), &env, 24).unwrap();
        assert!(found.path.ends_with("Parent/24x24/apps/parent-icon.svg"));
    }

    #[test]
    fn theme_inheritance_cycle_and_hicolor_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let env = env_for(temp.path());
        write_theme(
            &env,
            "A",
            "[Icon Theme]\nDirectories=16x16/apps\nInherits=B\n[16x16/apps]\nSize=16\nType=Fixed\n",
            &[],
        );
        write_theme(
            &env,
            "B",
            "[Icon Theme]\nDirectories=16x16/apps\nInherits=A\n[16x16/apps]\nSize=16\nType=Fixed\n",
            &[],
        );
        write_theme(
            &env,
            "hicolor",
            "[Icon Theme]\nDirectories=16x16/apps\n[16x16/apps]\nSize=16\nType=Fixed\n",
            &[("16x16/apps", "fallback.svg", b"<svg/>")],
        );
        let found = resolve_name("fallback", "A", &BTreeMap::new(), &env, 16).unwrap();
        assert!(found.path.ends_with("hicolor/16x16/apps/fallback.svg"));
    }

    #[test]
    fn same_theme_is_merged_across_base_directories_with_search_precedence() {
        let temp = tempfile::tempdir().unwrap();
        let mut env = env_for(temp.path());
        let second_base = temp.path().join("icons-second");
        env.icon_base_dirs.push(second_base.clone());
        let index = "[Icon Theme]\nDirectories=16x16/apps\n[16x16/apps]\nSize=16\nType=Fixed\n";
        write_theme(
            &env,
            "Merged",
            index,
            &[
                ("16x16/apps", "first.svg", b"<svg/>"),
                ("16x16/apps", "both.svg", b"<svg/>"),
            ],
        );
        write_file(&second_base.join("Merged/index.theme"), index.as_bytes());
        write_file(&second_base.join("Merged/16x16/apps/second.svg"), b"<svg/>");
        write_file(&second_base.join("Merged/16x16/apps/both.svg"), b"<svg/>");
        let found = resolve_name("second", "Merged", &BTreeMap::new(), &env, 16).unwrap();
        assert!(found.path.starts_with(&second_base));
        let found = resolve_name("both", "Merged", &BTreeMap::new(), &env, 16).unwrap();
        assert!(found.path.starts_with(&env.icon_base_dirs[0]));
    }

    #[test]
    fn scaled_directories_use_effective_pixel_size() {
        let temp = tempfile::tempdir().unwrap();
        let env = env_for(temp.path());
        write_theme(
            &env,
            "Scaled",
            "[Icon Theme]\nDirectories=16x16/apps\nScaledDirectories=16x16@2/apps\n[16x16/apps]\nSize=16\nType=Fixed\n[16x16@2/apps]\nSize=16\nScale=2\nType=Fixed\n",
            &[
                ("16x16/apps", "icon.svg", b"<svg/>"),
                ("16x16@2/apps", "icon.svg", b"<svg/>"),
            ],
        );
        let found = resolve_name("icon", "Scaled", &BTreeMap::new(), &env, 32).unwrap();
        assert!(found.path.ends_with("16x16@2/apps/icon.svg"));
        let found = resolve_name("icon", "Scaled", &BTreeMap::new(), &env, 16).unwrap();
        assert!(found.path.ends_with("16x16/apps/icon.svg"));
    }

    #[test]
    fn adwaita_is_used_as_a_last_resort_for_missing_symbolic_names() {
        let temp = tempfile::tempdir().unwrap();
        let env = env_for(temp.path());
        write_theme(
            &env,
            "Selected",
            "[Icon Theme]\nDirectories=16x16/apps\nInherits=hicolor\n[16x16/apps]\nSize=16\nType=Fixed\n",
            &[],
        );
        write_theme(
            &env,
            "Adwaita",
            "[Icon Theme]\nDirectories=symbolic/status\n[symbolic/status]\nSize=16\nType=Scalable\n",
            &[(
                "symbolic/status",
                "network-cellular-signal-excellent-symbolic.svg",
                b"<svg/>",
            )],
        );
        let found = resolve_name(
            "network-cellular-signal-excellent-symbolic",
            "Selected",
            &BTreeMap::new(),
            &env,
            32,
        )
        .unwrap();
        assert!(
            found.path.ends_with(
                "Adwaita/symbolic/status/network-cellular-signal-excellent-symbolic.svg"
            )
        );
        assert!(found.symbolic);
        assert_eq!(found.kind, FileKind::Svg);
    }

    #[test]
    fn scalable_directory_beats_upscaled_fixed_and_pixmaps_fallback_works() {
        let temp = tempfile::tempdir().unwrap();
        let env = env_for(temp.path());
        write_theme(
            &env,
            "Test",
            "[Icon Theme]\nDirectories=16x16/apps,scalable/apps\n[16x16/apps]\nSize=16\nType=Fixed\n[scalable/apps]\nSize=128\nType=Scalable\n",
            &[
                ("16x16/apps", "vec.svg", b"<svg/>"),
                ("scalable/apps", "vec.svg", b"<svg/>"),
            ],
        );
        write_file(&env.pixmap_dirs[0].join("legacy.png"), b"png");
        let found = resolve_name("vec", "Test", &BTreeMap::new(), &env, 128).unwrap();
        assert!(found.path.to_string_lossy().contains("scalable/apps"));
        let found = resolve_name("legacy", "Test", &BTreeMap::new(), &env, 16).unwrap();
        assert!(found.path.ends_with("pixmaps/legacy.png"));
    }

    #[test]
    fn symbolic_fallback_tints_requested_or_found_symbolic_variant() {
        let temp = tempfile::tempdir().unwrap();
        let env = env_for(temp.path());
        write_theme(
            &env,
            "Test",
            "[Icon Theme]\nDirectories=symbolic/status,16x16/apps\n[symbolic/status]\nSize=16\nType=Scalable\n[16x16/apps]\nSize=16\nType=Fixed\n",
            &[
                ("symbolic/status", "net-symbolic.svg", b"<svg/>"),
                ("16x16/apps", "colored.svg", b"<svg/>"),
            ],
        );
        let found = resolve_name("net", "Test", &BTreeMap::new(), &env, 16).unwrap();
        assert!(found.symbolic);
        assert!(found.path.ends_with("net-symbolic.svg"));
        let found = resolve_name("net-symbolic", "Test", &BTreeMap::new(), &env, 16).unwrap();
        assert!(found.symbolic);
        let found = resolve_name("colored-symbolic", "Test", &BTreeMap::new(), &env, 16).unwrap();
        assert!(!found.symbolic);
        assert!(found.path.ends_with("colored.svg"));
    }

    #[test]
    fn rejects_path_traversal_and_unsafe_names() {
        let temp = tempfile::tempdir().unwrap();
        let env = env_for(temp.path());
        write_theme(
            &env,
            "Test",
            "[Icon Theme]\nDirectories=16x16/apps\n[16x16/apps]\nSize=16\nType=Fixed\n",
            &[("16x16/apps", "secret.svg", b"<svg/>")],
        );
        write_file(&temp.path().join("secret.svg"), b"<svg/>");
        let overrides = BTreeMap::new();
        for name in ["../secret", "a/b", "..", ".hidden", "bad\0name"] {
            assert!(
                resolve_name(name, "Test", &overrides, &env, 16).is_none(),
                "{name}"
            );
        }
        // Invalid entries in index.theme cannot escape the theme directory.
        write_theme(
            &env,
            "Bad",
            "[Icon Theme]\nDirectories=../outside,16x16/apps\n[16x16/apps]\nSize=16\nType=Fixed\n",
            &[],
        );
        assert!(resolve_name("secret", "Bad", &overrides, &env, 16).is_none());
    }

    #[test]
    fn desktop_icon_absolute_path_and_missing_icon_falls_back_to_theme() {
        let temp = tempfile::tempdir().unwrap();
        let env = env_for(temp.path());
        write_theme(
            &env,
            "Test",
            "[Icon Theme]\nDirectories=16x16/apps\n[16x16/apps]\nSize=16\nType=Fixed\n",
            &[("16x16/apps", "fallback-app.svg", b"<svg/>")],
        );
        let explicit = temp.path().join("desktop.png");
        write_file(&explicit, b"png");
        write_file(
            &env.application_dirs[0].join("pathapp.desktop"),
            format!("[Desktop Entry]\nIcon={}\n", explicit.display()).as_bytes(),
        );
        let found = resolve_name("pathapp", "Test", &BTreeMap::new(), &env, 16).unwrap();
        assert_eq!(found.path, explicit);
        write_file(
            &env.application_dirs[0].join("fallback-app.desktop"),
            b"[Desktop Entry]\nIcon=does-not-exist\n",
        );
        let found = resolve_name("fallback-app", "Test", &BTreeMap::new(), &env, 16).unwrap();
        assert!(found.path.ends_with("16x16/apps/fallback-app.svg"));
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) -> bool {
        std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .is_ok_and(|status| status.success())
    }

    #[cfg(unix)]
    #[test]
    fn nonregular_desktop_entries_are_skipped_without_blocking() {
        use std::time::Duration;

        let temp = tempfile::tempdir().unwrap();
        let env = env_for(temp.path());
        write_theme(
            &env,
            "Test",
            "[Icon Theme]\nDirectories=16x16/apps\n[16x16/apps]\nSize=16\nType=Fixed\n",
            &[("16x16/apps", "good-icon.svg", b"<svg/>")],
        );
        let apps = &env.application_dirs[0];
        write_file(
            &apps.join("good.desktop"),
            b"[Desktop Entry]\nIcon=good-icon\n",
        );
        let fifo = apps.join("fifo.desktop");
        assert!(make_fifo(&fifo), "mkfifo must create the test fixture");

        // Reading the FIFO directly must fail without blocking.
        let (sender, receiver) = std::sync::mpsc::channel();
        let fifo_for_thread = fifo.clone();
        let reader = std::thread::spawn(move || {
            let result = read_file_capped(&fifo_for_thread, MAX_DESKTOP_FILE_BYTES);
            let _ = sender.send(result.is_err());
        });
        let rejected = receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or(false);
        if rejected {
            reader.join().unwrap();
        }
        assert!(rejected, "FIFO read must be rejected without blocking");

        // Scanning an application directory containing the FIFO must skip it
        // and still index the regular entry.
        let cache = DesktopIndexCache::new();
        let found = resolve_name_cached("good", "Test", &BTreeMap::new(), &env, 16, &cache)
            .expect("regular desktop entry resolves");
        assert!(found.path.ends_with("good-icon.svg"));
        assert!(resolve_name_cached("fifo", "Test", &BTreeMap::new(), &env, 16, &cache).is_none());
        assert_eq!(cache.build_count(), 1);

        // Directories and symlinks with a .desktop suffix are not regular files.
        fs::create_dir_all(apps.join("dir.desktop")).unwrap();
        std::os::unix::fs::symlink(apps.join("good.desktop"), apps.join("link.desktop")).unwrap();
        let cache = DesktopIndexCache::new();
        assert!(resolve_name_cached("dir", "Test", &BTreeMap::new(), &env, 16, &cache).is_none());
        assert!(resolve_name_cached("link", "Test", &BTreeMap::new(), &env, 16, &cache).is_none());
    }

    #[test]
    fn symbolic_lookups_skip_desktop_index_and_index_is_shared_and_bounded() {
        let temp = tempfile::tempdir().unwrap();
        let env = env_for(temp.path());
        write_theme(
            &env,
            "Test",
            "[Icon Theme]\nDirectories=16x16/apps,symbolic/status\n[16x16/apps]\nSize=16\nType=Fixed\n[symbolic/status]\nSize=16\nType=Scalable\n",
            &[
                ("16x16/apps", "app-icon.svg", b"<svg/>"),
                (
                    "symbolic/status",
                    "network-wireless-symbolic.svg",
                    b"<svg/>",
                ),
            ],
        );
        write_file(
            &env.application_dirs[0].join("sample.desktop"),
            b"[Desktop Entry]\nIcon=app-icon\n",
        );
        let overrides = BTreeMap::new();
        let cache = DesktopIndexCache::new();
        for _ in 0..8 {
            let found = resolve_name_cached(
                "network-wireless-symbolic",
                "Test",
                &overrides,
                &env,
                16,
                &cache,
            )
            .expect("symbolic themed icon resolves");
            assert!(found.symbolic);
            assert!(found.path.ends_with("network-wireless-symbolic.svg"));
        }
        assert_eq!(cache.build_count(), 0);
        assert_eq!(cache.cached_len(), 0);

        let first = resolve_name_cached("sample", "Test", &overrides, &env, 16, &cache)
            .expect("desktop entry resolves");
        let second = resolve_name_cached("sample", "Test", &overrides, &env, 16, &cache)
            .expect("desktop entry resolves from cached index");
        assert_eq!(first.path, second.path);
        assert_eq!(cache.build_count(), 1);
        assert_eq!(cache.cached_len(), 1);

        for index in 0..(MAX_CACHED_DESKTOP_ENVS + 2) {
            let mut other = env.clone();
            let directory = temp.path().join(format!("applications-{index}"));
            fs::create_dir_all(&directory).unwrap();
            other.application_dirs = vec![directory];
            assert!(
                resolve_name_cached("missing", "Test", &overrides, &other, 16, &cache).is_none()
            );
        }
        assert_eq!(cache.cached_len(), MAX_CACHED_DESKTOP_ENVS);
    }

    #[test]
    fn gtk_settings_theme_detection_parses_settings_section() {
        let temp = tempfile::tempdir().unwrap();
        let env = env_for(temp.path());
        write_file(
            &temp.path().join("config/gtk-3.0/settings.ini"),
            b"[Settings]\ngtk-icon-theme-name=breeze-dark\n[Other]\ngtk-icon-theme-name=wrong\n",
        );
        assert_eq!(detect_theme(&env), "breeze-dark");
        write_file(
            &temp.path().join("config/gtk-3.0/settings.ini"),
            b"[Settings]\ngtk-icon-theme-name=\"Adwaita\"\n",
        );
        assert_eq!(detect_theme(&env), "Adwaita");
        fs::remove_dir_all(temp.path().join("config/gtk-3.0")).unwrap();
        assert_eq!(detect_theme(&env), "hicolor");
    }

    #[test]
    fn desktop_entry_unescapes_spaces() {
        assert_eq!(
            unescape_desktop(r"/opt/My\sApp/icon.png"),
            "/opt/My App/icon.png"
        );
        assert_eq!(unescape_desktop(r"a\\b"), r"a\b");
    }
}
