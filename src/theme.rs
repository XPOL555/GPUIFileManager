//! Exact 1:1 GPUI color palettes for Dark, Dimmed (with 5 accents), and Light themes,
//! plus `taut::Theme` construction.

use serde::{Deserialize, Serialize};
use taut::{Color, Theme};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeChoice {
    #[default]
    Dark,
    Dimmed,
    Light,
}

impl ThemeChoice {
    pub const ALL: [ThemeChoice; 3] = [ThemeChoice::Dark, ThemeChoice::Dimmed, ThemeChoice::Light];

    pub const fn is_dark(self) -> bool {
        !matches!(self, ThemeChoice::Light)
    }
}

/// The five accents offered by the dimmed theme.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Accent {
    #[default]
    Blue,
    Violet,
    Teal,
    Amber,
    Rose,
}

impl Accent {
    pub const ALL: [Accent; 5] = [Accent::Blue, Accent::Violet, Accent::Teal, Accent::Amber, Accent::Rose];

    /// 0xRRGGBB
    pub fn rgb(self) -> u32 {
        match self {
            Accent::Blue => 0x4C8DFF,
            Accent::Violet => 0x9D7BFF,
            Accent::Teal => 0x2EC4B6,
            Accent::Amber => 0xF5A524,
            Accent::Rose => 0xF25C80,
        }
    }

    pub fn color(self) -> Color {
        Color::rgb(self.rgb())
    }
}

/// Complete semantic color palette matching `GPUIFileManager-gpui` / `gpui-component 0.7.0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub is_dark: bool,

    // Chrome & surfaces
    pub bg: Color,
    pub sidebar: Color,
    pub sidebar_border: Color,
    pub title_bar: Color,
    pub title_bar_top: Color,
    pub title_bar_bottom: Color,
    pub title_bar_border: Color,
    pub status_bar: Color,
    pub status_bar_border: Color,
    pub tab_bar: Color,
    pub popover: Color,
    pub popover_fg: Color,

    // Text & controls
    pub fg: Color,
    pub muted_fg: Color,
    pub muted: Color,
    pub secondary: Color,
    pub secondary_fg: Color,
    pub secondary_hover: Color,
    pub secondary_active: Color,

    // Hover, borders & table rows
    pub accent_bg: Color,
    pub accent_fg: Color,
    pub accent_hover: Color,
    pub border: Color,
    pub input_border: Color,
    pub table_even: Color,
    pub table_head_fg: Color,
    pub table_row_border: Color,
    pub table_active: Color,
    pub table_active_border: Color,

    // Primary & links
    pub primary: Color,
    pub primary_fg: Color,
    pub link: Color,

    // Drag/drop & modal backdrop
    pub drag_border: Color,
    pub drop_target: Color,
    pub overlay: Color,

    // Semantic status colors
    pub danger: Color,
    pub danger_fg: Color,
    pub danger_active: Color,
    pub warning: Color,
    pub success: Color,
    pub info: Color,

    // Cover Flow vertical background gradient
    pub flow_top: Color,
    pub flow_bottom: Color,
}

#[inline]
const fn rgba_hex(rgb: u32, alpha: u8) -> Color {
    Color(((alpha as u32) << 24) | (rgb & 0x00ff_ffff))
}

/// Exact 1:1 GPUI palette for `choice` and `accent`.
pub fn palette(choice: ThemeChoice, accent: Accent) -> Palette {
    match choice {
        ThemeChoice::Dark => Palette {
            is_dark: true,

            bg: Color::rgb(0x0a0a0a),
            sidebar: Color::rgb(0x0a0a0a),
            sidebar_border: Color::rgb(0x262626),
            title_bar: Color::rgb(0x171717),
            title_bar_top: Color::rgb(0x111111),
            title_bar_bottom: Color::rgb(0x171717),
            title_bar_border: Color::rgb(0x262626),
            status_bar: Color::rgb(0x171717),
            status_bar_border: Color::rgb(0x262626),
            tab_bar: Color::rgb(0x171717),
            popover: Color::rgb(0x0a0a0a),
            popover_fg: Color::rgb(0xfafafa),

            fg: Color::rgb(0xfafafa),
            muted_fg: Color::rgb(0xa3a3a3),
            muted: Color::rgb(0x262626),
            secondary: Color::rgb(0x262626),
            secondary_fg: Color::rgb(0xfafafa),
            secondary_hover: Color::rgb(0x292929),
            secondary_active: Color::rgb(0x212121),

            accent_bg: Color::rgb(0x262626),
            accent_fg: Color::rgb(0xfafafa),
            accent_hover: Color::rgb(0x262626).with_alpha(0.6),
            border: Color::rgb(0x262626),
            input_border: Color::rgb(0x2f2f2f),
            table_even: rgba_hex(0x171717, 0x66),
            table_head_fg: Color::rgb(0x525252),
            table_row_border: rgba_hex(0x262626, 0xb3),
            table_active: rgba_hex(0x1e40af, 0x33),
            table_active_border: Color::rgb(0x1d4ed8),

            primary: Color::rgb(0xfafafa),
            primary_fg: Color::rgb(0x171717),
            link: Color::rgb(0xfafafa),

            drag_border: Color::rgb(0x3b82f6),
            drop_target: rgba_hex(0x3b82f6, 0x19),
            overlay: rgba_hex(0x000000, 0x33),

            danger: Color::rgb(0xf87171),
            danger_fg: Color::rgb(0xdc2626),
            danger_active: Color::rgb(0xf52c2c),
            warning: Color::rgb(0xfacc15),
            success: Color::rgb(0x4ade80),
            info: Color::rgb(0x22d3ee),

            flow_top: Color::rgb(0x050505),
            flow_bottom: Color::rgb(0x0a0a0a),
        },
        ThemeChoice::Light => Palette {
            is_dark: false,

            bg: Color::rgb(0xffffff),
            sidebar: Color::rgb(0xfafafa),
            sidebar_border: Color::rgb(0xe5e5e5),
            title_bar: Color::rgb(0xf8f8f8),
            title_bar_top: Color::rgb(0xfbfbfb),
            title_bar_bottom: Color::rgb(0xf8f8f8),
            title_bar_border: Color::rgb(0xe5e5e5),
            status_bar: Color::rgb(0xf8f8f8),
            status_bar_border: Color::rgb(0xe5e5e5),
            tab_bar: Color::rgb(0xf5f5f5),
            popover: Color::rgb(0xffffff),
            popover_fg: Color::rgb(0x0a0a0a),

            fg: Color::rgb(0x0a0a0a),
            muted_fg: Color::rgb(0x737373),
            muted: Color::rgb(0xf5f5f5),
            secondary: Color::rgb(0xe5e5e5),
            secondary_fg: Color::rgb(0x171717),
            secondary_hover: Color::rgb(0xe5e5e5),
            secondary_active: Color::rgb(0xd4d4d4),

            accent_bg: Color::rgb(0xf5f5f5),
            accent_fg: Color::rgb(0x171717),
            accent_hover: Color::rgb(0xf5f5f5).with_alpha(0.6),
            border: Color::rgb(0xe5e5e5),
            input_border: Color::rgb(0xe5e5e5),
            table_even: Color::rgb(0xfafafa),
            table_head_fg: Color::rgb(0x737373),
            table_row_border: rgba_hex(0xe5e5e5, 0xb3),
            table_active: rgba_hex(0xbfdbfe, 0x33),
            table_active_border: Color::rgb(0x60a5fa),

            primary: Color::rgb(0x171717),
            primary_fg: Color::rgb(0xfafafa),
            link: Color::rgb(0x0a0a0a),

            drag_border: Color::rgb(0x3b82f6),
            drop_target: rgba_hex(0x3b82f6, 0x40),
            overlay: rgba_hex(0x000000, 0x0d),

            danger: Color::rgb(0xef4444),
            danger_fg: Color::rgb(0xfafafa),
            danger_active: Color::rgb(0xed2828),
            warning: Color::rgb(0xeab308),
            success: Color::rgb(0x22c55e),
            info: Color::rgb(0x06b6d4),

            flow_top: Color::rgb(0xffffff),
            flow_bottom: Color::rgb(0xf5f5f5),
        },
        ThemeChoice::Dimmed => {
            let rgb = accent.rgb();
            let a = Color::rgb(rgb);
            Palette {
                is_dark: true,

                bg: Color::rgb(0x22272e),
                sidebar: Color::rgb(0x1c2128),
                sidebar_border: Color::rgb(0x373e47),
                title_bar: Color::rgb(0x1c2128),
                title_bar_top: Color::rgb(0x1f242b),
                title_bar_bottom: Color::rgb(0x1c2128),
                title_bar_border: Color::rgb(0x373e47),
                status_bar: Color::rgb(0x1c2128),
                status_bar_border: Color::rgb(0x373e47),
                tab_bar: Color::rgb(0x1c2128),
                popover: Color::rgb(0x2d333b),
                popover_fg: Color::rgb(0xadbac7),

                fg: Color::rgb(0xadbac7),
                muted_fg: Color::rgb(0x768390),
                muted: Color::rgb(0x2d333b),
                secondary: Color::rgb(0x373e47),
                secondary_fg: Color::rgb(0xcdd9e5),
                secondary_hover: Color::rgb(0x444c56),
                secondary_active: Color::rgb(0x2d333b),

                accent_bg: Color::rgb(0x2d333b),
                accent_fg: Color::rgb(0xcdd9e5),
                accent_hover: Color::rgb(0x2d333b).with_alpha(0.6),
                border: Color::rgb(0x444c56),
                input_border: Color::rgb(0x444c56),
                table_even: Color::rgb(0x262c34),
                table_head_fg: Color::rgb(0x768390),
                table_row_border: rgba_hex(0x373e47, 0xb3),
                table_active: rgba_hex(rgb, 0x33),
                table_active_border: a,

                primary: a,
                primary_fg: Color::rgb(0xffffff),
                link: a,

                drag_border: a,
                drop_target: rgba_hex(rgb, 0x26),
                overlay: rgba_hex(0x000000, 0x55),

                danger: Color::rgb(0xe5534b),
                danger_fg: Color::rgb(0xffffff),
                danger_active: Color::rgb(0xd5281f),
                warning: Color::rgb(0xc69026),
                success: Color::rgb(0x57ab5a),
                info: Color::rgb(0x39c5cf),

                flow_top: Color::rgb(0x050505),
                flow_bottom: Color::rgb(0x22272e),
            }
        }
    }
}

/// Builds a `taut::Theme` with every field assigned directly from the exact GPUI palette.
/// Never calls `taut::Theme::accented()`, so accent RGBs, `on_accent`, `hover`, and
/// `selected` are preserved unmutated.
pub fn taut_theme(choice: ThemeChoice, accent: Accent) -> Theme {
    let p = palette(choice, accent);
    let base = if p.is_dark { Theme::dark() } else { Theme::light() };
    let (panel, raised, hover, line, line_strong) = match choice {
        ThemeChoice::Dark => (
            p.title_bar,
            p.secondary,
            p.secondary_hover,
            p.border,
            Color::rgb(0x404040),
        ),
        ThemeChoice::Light => (
            p.sidebar,
            p.muted,
            p.secondary_hover,
            p.border,
            Color::rgb(0xd4d4d4),
        ),
        ThemeChoice::Dimmed => (
            p.sidebar,
            p.popover,
            p.secondary,
            p.sidebar_border,
            p.border,
        ),
    };
    Theme {
        bg: p.bg,
        panel,
        raised,
        hover,
        selected: p.table_active,
        line,
        line_strong,
        text: p.fg,
        text_dim: p.muted_fg,
        text_faint: p.muted_fg.with_alpha(0.7),
        accent: p.primary,
        on_accent: p.primary_fg,
        red: p.danger,
        amber: p.warning,
        green: p.success,
        blue: p.info,
        font: base.font,
        small_font: base.small_font,
        radius: 6.0,
        control_height: 28.0,
        gap: 8.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palettes_keep_exact_unmutated_primaries_and_foregrounds() {
        let dark = taut_theme(ThemeChoice::Dark, Accent::Blue);
        assert_eq!(dark.bg, Color::rgb(0x0a0a0a));
        assert_eq!(dark.accent, Color::rgb(0xfafafa));
        assert_eq!(dark.on_accent, Color::rgb(0x171717));

        let light = taut_theme(ThemeChoice::Light, Accent::Blue);
        assert_eq!(light.bg, Color::rgb(0xffffff));
        assert_eq!(light.accent, Color::rgb(0x171717));
        assert_eq!(light.on_accent, Color::rgb(0xfafafa));

        for accent in Accent::ALL {
            let p = palette(ThemeChoice::Dimmed, accent);
            let t = taut_theme(ThemeChoice::Dimmed, accent);
            assert!(p.is_dark);
            assert_eq!(p.primary, Color::rgb(accent.rgb()));
            assert_eq!(p.primary_fg, Color::rgb(0xffffff));
            assert_eq!(t.accent, Color::rgb(accent.rgb()));
            assert_eq!(t.on_accent, Color::rgb(0xffffff));
        }
    }
}
