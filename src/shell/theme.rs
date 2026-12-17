//! Config color lookup with the current dark palette as fallback.

use crate::model::{Config, Item};

pub const DEFAULT_BAR_BG: u32 = 0x10141b;
pub const DEFAULT_TEXT: u32 = 0xffffff;
pub const DEFAULT_ERROR_FG: u32 = 0xff3333;
pub const DEFAULT_ERROR_BG: u32 = 0x000000;
pub const INDICATOR_ON_GREEN: u32 = 0x63e1a2;
/// Default active idle-inhibitor row: dark teal keeps the light symbolic icon
/// and green On indicator readable.
pub const IDLE_ACTIVE_BG: u32 = 0x164b43;
pub const IDLE_ACTIVE_FG: u32 = 0xffffff;

fn module_defaults(module: &str) -> (u32, u32) {
    match module {
        "sound" => (0xc19d0c, 0xffffff),
        "network" => (0x23435b, 0xffffff),
        "bluetooth" => (0x263d59, 0xdeecff),
        "brightness" => (0x35494b, 0xffffff),
        "tray" => (0x23435b, 0xffffff),
        "power" => (0x216694, 0xffffff),
        "clock" => (0x000000, 0xffffff),
        "speed" => (0x142836, 0xffffff),
        _ => (0x171b22, 0xffffff),
    }
}

pub fn bar_background(config: &Config) -> u32 {
    config
        .colors
        .get("bar")
        .or_else(|| config.colors.get("background"))
        .or_else(|| config.colors.get("bar_bg"))
        .copied()
        .unwrap_or(DEFAULT_BAR_BG)
}

pub fn default_text(config: &Config) -> u32 {
    config
        .colors
        .get("foreground")
        .or_else(|| config.colors.get("text"))
        .copied()
        .unwrap_or(DEFAULT_TEXT)
}

pub fn item_background(config: &Config, module: &str, item: &Item) -> u32 {
    if let Some(color) = item.background {
        return color;
    }
    if let Some(color) = config
        .colors
        .get(module)
        .or_else(|| config.colors.get(&item.id))
    {
        return *color;
    }
    module_defaults(module).0
}

pub fn item_foreground(config: &Config, module: &str, item: &Item) -> u32 {
    if let Some(color) = item.foreground {
        return color;
    }
    let module_fg = format!("{module}_fg");
    let item_fg = format!("{}_fg", item.id);
    if let Some(color) = config
        .colors
        .get(&module_fg)
        .or_else(|| config.colors.get(&item_fg))
        .or_else(|| config.colors.get("foreground"))
        .or_else(|| config.colors.get("text"))
    {
        return *color;
    }
    module_defaults(module).1
}

pub fn idle_colors(config: &Config, enabled: bool) -> (u32, u32) {
    if enabled {
        (
            config
                .colors
                .get("idle_active")
                .or_else(|| config.colors.get("idle_on"))
                .copied()
                .unwrap_or(IDLE_ACTIVE_BG),
            config
                .colors
                .get("idle_active_fg")
                .or_else(|| config.colors.get("idle_on_fg"))
                .copied()
                .unwrap_or(IDLE_ACTIVE_FG),
        )
    } else {
        (
            config.colors.get("idle").copied().unwrap_or(0x2d3436),
            config
                .colors
                .get("idle_fg")
                .copied()
                .unwrap_or(DEFAULT_TEXT),
        )
    }
}

pub fn error_colors(config: &Config) -> (u32, u32) {
    let bg = config
        .colors
        .get("error_bg")
        .copied()
        .unwrap_or(DEFAULT_ERROR_BG);
    let fg = config
        .colors
        .get("error")
        .or_else(|| config.colors.get("error_fg"))
        .copied()
        .unwrap_or(DEFAULT_ERROR_FG);
    (bg, fg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_colors_override_defaults_and_item_fields_win() {
        let mut config = Config::default();
        config.colors.insert("bar".into(), 0x112233);
        config.colors.insert("clock".into(), 0x445566);
        config.colors.insert("clock_fg".into(), 0xaabbcc);
        config.colors.insert("foreground".into(), 0x010203);
        config.colors.insert("tray".into(), 0x778899);

        assert_eq!(bar_background(&config), 0x112233);
        assert_eq!(default_text(&config), 0x010203);

        let clock = Item {
            id: "clock".into(),
            ..Default::default()
        };
        assert_eq!(item_background(&config, "clock", &clock), 0x445566);
        assert_eq!(item_foreground(&config, "clock", &clock), 0xaabbcc);

        let overridden = Item {
            id: "clock".into(),
            background: Some(0x000001),
            foreground: Some(0x000002),
            ..Default::default()
        };
        assert_eq!(item_background(&config, "clock", &overridden), 0x000001);
        assert_eq!(item_foreground(&config, "clock", &overridden), 0x000002);

        let tray_item = Item {
            id: "tray-app".into(),
            ..Default::default()
        };
        assert_eq!(item_background(&config, "tray", &tray_item), 0x778899);
        assert_eq!(item_foreground(&config, "tray", &tray_item), 0x010203);

        config.colors.insert("power".into(), 0x203040);
        config.colors.insert("power_fg".into(), 0xddeeff);
        let power = Item {
            id: "power".into(),
            ..Default::default()
        };
        assert_eq!(item_background(&config, "power", &power), 0x203040);
        assert_eq!(item_foreground(&config, "power", &power), 0xddeeff);
        let defaults = Config::default();
        assert_ne!(
            item_background(&defaults, "power", &power),
            module_defaults("unknown").0
        );
    }

    fn relative_luminance(rgb: u32) -> f32 {
        let channel = |shift: u32| {
            let value = ((rgb >> shift) & 0xff) as f32 / 255.0;
            if value <= 0.04045 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
    }

    fn contrast_ratio(a: u32, b: u32) -> f32 {
        let (a, b) = (relative_luminance(a), relative_luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn idle_and_error_colors_have_distinct_states() {
        let mut config = Config::default();
        let (off_bg, off_fg) = idle_colors(&config, false);
        let (on_bg, on_fg) = idle_colors(&config, true);
        assert_ne!(off_bg, on_bg);
        assert_ne!(off_fg, off_bg);
        assert_ne!(on_fg, on_bg);
        assert_eq!(on_bg, IDLE_ACTIVE_BG);
        assert_eq!(on_fg, IDLE_ACTIVE_FG);
        // Foreground remains readable in both states; the active fill also
        // keeps the light symbolic icon and green On dot visible.
        assert!(contrast_ratio(off_bg, off_fg) >= 4.5);
        assert!(contrast_ratio(on_bg, on_fg) >= 4.5);
        assert!(contrast_ratio(on_bg, INDICATOR_ON_GREEN) >= 3.0);
        assert!(contrast_ratio(on_bg, 0xe6e9ef) >= 4.5);
        config.colors.insert("idle".into(), 0x123456);
        config.colors.insert("idle_active".into(), 0x654321);
        config.colors.insert("idle_active_fg".into(), 0xabcdef);
        assert_eq!(idle_colors(&config, false).0, 0x123456);
        assert_eq!(idle_colors(&config, true).0, 0x654321);
        assert_eq!(idle_colors(&config, true).1, 0xabcdef);
        // Alternate override aliases stay supported too.
        let mut alias = Config::default();
        alias.colors.insert("idle_on".into(), 0x111213);
        alias.colors.insert("idle_on_fg".into(), 0x141516);
        assert_eq!(idle_colors(&alias, true), (0x111213, 0x141516));

        config.colors.insert("error".into(), 0xff00ff);
        assert_eq!(error_colors(&config).1, 0xff00ff);
    }
}
