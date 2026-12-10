use std::sync::Arc;

use eframe::egui::epaint::text::VariationCoords;
use eframe::egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, FontTweak, Margin,
    RichText, Shadow, Stroke, TextStyle, Vec2,
};

pub const BG_BASE: Color32 = rgba(0x0A0C12FF);
pub const SURFACE_GLASS: Color32 = rgba(0xFFFFFF08);
pub const SURFACE_PANEL: Color32 = rgba(0xFFFFFF05);
pub const BORDER_GLASS: Color32 = rgba(0xFFFFFF14);
pub const BORDER_SOFT: Color32 = rgba(0xFFFFFF0A);
pub const TEXT_PRIMARY: Color32 = rgba(0xF2F6FBFF);
pub const TEXT_SECONDARY: Color32 = rgba(0x93A1B3FF);
pub const TEXT_DIM: Color32 = rgba(0x5C6878FF);
pub const ACCENT_PRIMARY: Color32 = rgba(0x5CC8FFFF);
pub const ACCENT_SOFT: Color32 = rgba(0x5CC8FF1F);
pub const STATUS_GREEN: Color32 = rgba(0x45D98AFF);
pub const STATUS_RED: Color32 = rgba(0xFF6B6BFF);
pub const STATUS_AMBER: Color32 = rgba(0xFFC24BFF);
pub const STATUS_VIOLET: Color32 = rgba(0xA78BFAFF);
pub const INK_ON_ACCENT: Color32 = rgba(0x081018FF);
pub const ACCENT_GRADIENT_START: Color32 = rgba(0x7BD4FFFF);
pub const ACCENT_GRADIENT_END: Color32 = rgba(0x3FB0F0FF);
pub const SURFACE_DIALOG: Color32 = rgba(0x151B28F2);
pub const SURFACE_APP: Color32 = rgba(0x0E131CCC);
pub const SURFACE_CARD: Color32 = rgba(0x11161FFF);
pub const SHADOW_ACCENT: Color32 = rgba(0x5CC8FF33);
pub const GLOW_TEAL: Color32 = rgba(0x1F6E7A66);
pub const GLOW_TEAL_END: Color32 = rgba(0x1F6E7A00);
pub const GLOW_INDIGO: Color32 = rgba(0x3D327859);
pub const GLOW_INDIGO_END: Color32 = rgba(0x3D327800);

pub const SPACING_XS: f32 = 4.0;
pub const SPACING_SM: f32 = 8.0;
pub const SPACING_MD: f32 = 12.0;
pub const SPACING_LG: f32 = 16.0;
pub const SPACING_XL: f32 = 20.0;
pub const SPACING_2XL: f32 = 24.0;
pub const SPACING_3XL: f32 = 32.0;
pub const SPACING_4XL: f32 = 40.0;
pub const CONTROL_HEIGHT: f32 = 44.0;
pub const BADGE_HEIGHT: f32 = 28.0;
pub const CONTROL_RADIUS: f32 = 12.0;
pub const CARD_RADIUS: f32 = 20.0;
pub const BADGE_RADIUS: f32 = 14.0;
pub const CHECK_RADIUS: f32 = 6.0;
pub const PROGRESS_HEIGHT: f32 = 6.0;

pub const MANROPE: &str = "Manrope";
pub const MANROPE_MEDIUM: &str = "Manrope-Medium";
pub const MANROPE_SEMIBOLD: &str = "Manrope-SemiBold";
pub const MANROPE_BOLD: &str = "Manrope-Bold";
pub const MANROPE_EXTRABOLD: &str = "Manrope-ExtraBold";
pub const JETBRAINS_MONO: &str = "JetBrainsMono";
pub const JETBRAINS_MONO_MEDIUM: &str = "JetBrainsMono-Medium";
pub const JETBRAINS_MONO_SEMIBOLD: &str = "JetBrainsMono-SemiBold";
pub const FONT_AWESOME: &str = "FontAwesome";

pub const fn rgba(hex: u32) -> Color32 {
    let r = (hex >> 24) & 0xFF;
    let g = (hex >> 16) & 0xFF;
    let b = (hex >> 8) & 0xFF;
    let a = hex & 0xFF;
    Color32::from_rgba_premultiplied(
        ((r * a) / 255) as u8,
        ((g * a) / 255) as u8,
        ((b * a) / 255) as u8,
        a as u8,
    )
}

pub fn manrope(weight: u16) -> FontFamily {
    let name = match weight {
        0..=400 => MANROPE,
        401..=500 => MANROPE_MEDIUM,
        501..=600 => MANROPE_SEMIBOLD,
        601..=700 => MANROPE_BOLD,
        _ => MANROPE_EXTRABOLD,
    };
    FontFamily::Name(name.into())
}

pub fn jetbrains(weight: u16) -> FontFamily {
    let name = match weight {
        0..=400 => JETBRAINS_MONO,
        401..=500 => JETBRAINS_MONO_MEDIUM,
        _ => JETBRAINS_MONO_SEMIBOLD,
    };
    FontFamily::Name(name.into())
}

pub fn text(content: impl Into<String>, size: f32, weight: u16, color: Color32) -> RichText {
    RichText::new(content.into())
        .family(manrope(weight))
        .size(size)
        .color(color)
}

pub fn mono(content: impl Into<String>, size: f32, weight: u16, color: Color32) -> RichText {
    RichText::new(content.into())
        .family(jetbrains(weight))
        .size(size)
        .color(color)
}

pub fn heading(content: impl Into<String>) -> RichText {
    text(content, 24.0, 800, TEXT_PRIMARY)
}

pub fn section_heading(content: impl Into<String>) -> RichText {
    text(content, 18.0, 700, TEXT_PRIMARY)
}

pub fn body(content: impl Into<String>) -> RichText {
    text(content, 14.0, 500, TEXT_PRIMARY)
}

pub fn caption(content: impl Into<String>) -> RichText {
    text(content, 12.0, 400, TEXT_SECONDARY)
}

fn variable_font(bytes: &'static [u8], weight: f32) -> FontData {
    FontData::from_static(bytes).tweak(FontTweak {
        coords: VariationCoords::new([(b"wght", weight)]),
        ..Default::default()
    })
}

pub fn font_definitions() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    let manrope = include_bytes!("../../assets/fonts/Manrope-Variable.ttf");
    let jetbrains = include_bytes!("../../assets/fonts/JetBrainsMono-Variable.ttf");
    for (name, weight) in [
        (MANROPE, 400.0),
        (MANROPE_MEDIUM, 500.0),
        (MANROPE_SEMIBOLD, 600.0),
        (MANROPE_BOLD, 700.0),
        (MANROPE_EXTRABOLD, 800.0),
    ] {
        fonts
            .font_data
            .insert(name.into(), Arc::new(variable_font(manrope, weight)));
    }
    for (name, weight) in [
        (JETBRAINS_MONO, 400.0),
        (JETBRAINS_MONO_MEDIUM, 500.0),
        (JETBRAINS_MONO_SEMIBOLD, 600.0),
    ] {
        fonts
            .font_data
            .insert(name.into(), Arc::new(variable_font(jetbrains, weight)));
    }
    fonts.font_data.insert(
        FONT_AWESOME.into(),
        Arc::new(FontData::from_static(include_bytes!(
            "../../assets/fonts/FontAwesome-Solid.ttf"
        ))),
    );
    fonts.families.insert(
        FontFamily::Name(FONT_AWESOME.into()),
        vec![FONT_AWESOME.into()],
    );
    fonts.families.insert(
        FontFamily::Proportional,
        vec![MANROPE.into(), "Ubuntu-Light".into(), "egui-icons".into()],
    );
    fonts.families.insert(
        FontFamily::Monospace,
        vec![
            JETBRAINS_MONO.into(),
            "Hack".into(),
            "Ubuntu-Light".into(),
            "egui-icons".into(),
        ],
    );
    for name in [
        MANROPE,
        MANROPE_MEDIUM,
        MANROPE_SEMIBOLD,
        MANROPE_BOLD,
        MANROPE_EXTRABOLD,
    ] {
        fonts.families.insert(
            FontFamily::Name(name.into()),
            vec![
                name.into(),
                MANROPE.into(),
                "Ubuntu-Light".into(),
                "egui-icons".into(),
            ],
        );
    }
    for name in [
        JETBRAINS_MONO,
        JETBRAINS_MONO_MEDIUM,
        JETBRAINS_MONO_SEMIBOLD,
    ] {
        fonts.families.insert(
            FontFamily::Name(name.into()),
            vec![
                name.into(),
                JETBRAINS_MONO.into(),
                "Hack".into(),
                "Ubuntu-Light".into(),
                "egui-icons".into(),
            ],
        );
    }
    fonts
}

pub fn apply(ctx: &eframe::egui::Context) {
    ctx.set_theme(eframe::egui::Theme::Dark);
    ctx.set_fonts(font_definitions());
    let mut style = (*ctx.style_of(eframe::egui::Theme::Dark)).clone();
    style.text_styles = [
        (TextStyle::Small, FontId::new(11.0, manrope(400))),
        (TextStyle::Body, FontId::new(14.0, manrope(500))),
        (TextStyle::Button, FontId::new(14.0, manrope(700))),
        (TextStyle::Heading, FontId::new(18.0, manrope(700))),
        (TextStyle::Monospace, FontId::new(13.0, jetbrains(500))),
    ]
    .into();
    style.visuals = eframe::egui::Visuals::dark();
    style.visuals.panel_fill = BG_BASE;
    style.visuals.window_fill = SURFACE_DIALOG;
    style.visuals.window_corner_radius = CornerRadius::same(20);
    style.visuals.window_stroke = Stroke::new(1.0, BORDER_GLASS);
    style.visuals.window_shadow = Shadow {
        offset: [0, 24],
        blur: 64,
        spread: 0,
        color: rgba(0x00000099),
    };
    style.visuals.menu_corner_radius = CornerRadius::same(12);
    style.visuals.extreme_bg_color = BG_BASE;
    style.visuals.text_edit_bg_color = Some(SURFACE_PANEL);
    style.visuals.faint_bg_color = SURFACE_CARD;
    style.visuals.hyperlink_color = ACCENT_PRIMARY;
    style.visuals.warn_fg_color = STATUS_AMBER;
    style.visuals.error_fg_color = STATUS_RED;
    style.visuals.weak_text_color = Some(TEXT_DIM);
    style.visuals.selection.bg_fill = ACCENT_SOFT;
    style.visuals.selection.stroke = Stroke::new(1.0, ACCENT_PRIMARY);
    style.visuals.widgets.noninteractive.bg_fill = SURFACE_PANEL;
    style.visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SOFT);
    style.visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_SECONDARY);
    style.visuals.widgets.noninteractive.corner_radius = CornerRadius::same(12);
    style.visuals.widgets.inactive.bg_fill = SURFACE_GLASS;
    style.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_GLASS);
    style.visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    style.visuals.widgets.inactive.corner_radius = CornerRadius::same(12);
    style.visuals.widgets.hovered.bg_fill = ACCENT_SOFT;
    style.visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT_PRIMARY);
    style.visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    style.visuals.widgets.hovered.corner_radius = CornerRadius::same(12);
    style.visuals.widgets.active.bg_fill = ACCENT_PRIMARY;
    style.visuals.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT_PRIMARY);
    style.visuals.widgets.active.fg_stroke = Stroke::new(1.0, INK_ON_ACCENT);
    style.visuals.widgets.active.corner_radius = CornerRadius::same(12);
    style.visuals.widgets.open.bg_fill = SURFACE_GLASS;
    style.visuals.widgets.open.bg_stroke = Stroke::new(1.0, ACCENT_PRIMARY);
    style.visuals.widgets.open.corner_radius = CornerRadius::same(12);
    style.spacing.item_spacing = Vec2::new(SPACING_MD, SPACING_SM);
    style.spacing.button_padding = Vec2::new(SPACING_LG, SPACING_MD);
    style.spacing.window_margin = Margin::same(20);
    style.spacing.menu_margin = Margin::same(12);
    style.spacing.interact_size.y = CONTROL_HEIGHT;
    style.spacing.icon_width = 18.0;
    style.spacing.icon_width_inner = 12.0;
    style.spacing.icon_spacing = 8.0;
    style.spacing.indent = 20.0;
    ctx.set_style_of(eframe::egui::Theme::Dark, style);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpha_channels_match_kui() {
        assert_eq!(SURFACE_GLASS.a(), 0x08);
        assert_eq!(SURFACE_GLASS.r(), 0x08);
        assert_eq!(SURFACE_GLASS.g(), 0x08);
        assert_eq!(SURFACE_GLASS.b(), 0x08);
        assert_eq!(SURFACE_DIALOG.a(), 0xF2);
        assert_eq!(GLOW_TEAL_END.a(), 0);
        assert_eq!(STATUS_VIOLET, Color32::from_rgb(0xA7, 0x8B, 0xFA));
    }

    #[test]
    fn variable_fonts_cover_ui_kit_weights() {
        let fonts = font_definitions();
        for name in [
            MANROPE,
            MANROPE_MEDIUM,
            MANROPE_SEMIBOLD,
            MANROPE_BOLD,
            MANROPE_EXTRABOLD,
            JETBRAINS_MONO,
            JETBRAINS_MONO_MEDIUM,
            JETBRAINS_MONO_SEMIBOLD,
        ] {
            let data = fonts.font_data[name].as_ref();
            assert!(
                data.variation_axes()
                    .iter()
                    .any(|axis| axis.tag.to_string() == "wght"),
                "{name}"
            );
        }
        assert!(fonts.families.contains_key(&manrope(800)));
        assert!(fonts.families.contains_key(&jetbrains(600)));
    }
}
