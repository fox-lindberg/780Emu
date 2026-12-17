//! Redumper-GUI-inspired dark/light theme definitions and custom button helpers.

use egui::{Color32, Rounding, Stroke, Style, Visuals};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppTheme {
    Dark,
    Light,
}

pub struct Palette {
    pub bg: Color32,
    pub panel: Color32,
    pub border: Color32,
    pub muted_text: Color32,
    pub green_fill: Color32,
    pub green_text: Color32,
    pub red_fill: Color32,
    pub red_text: Color32,
    pub amber_fill: Color32,
    pub amber_text: Color32,
    pub accent: Color32,
}

impl Palette {
    pub fn for_theme(theme: AppTheme) -> Self {
        match theme {
            AppTheme::Dark => Self {
                bg: Color32::from_rgb(24, 25, 32),
                panel: Color32::from_rgb(32, 34, 43),
                border: Color32::from_rgb(56, 60, 76),
                muted_text: Color32::from_rgb(130, 136, 152),
                green_fill: Color32::from_rgb(36, 72, 52),
                green_text: Color32::from_rgb(112, 216, 148),
                red_fill: Color32::from_rgb(76, 38, 44),
                red_text: Color32::from_rgb(228, 114, 124),
                amber_fill: Color32::from_rgb(78, 60, 32),
                amber_text: Color32::from_rgb(238, 190, 96),
                accent: Color32::from_rgb(100, 148, 232),
            },
            AppTheme::Light => Self {
                bg: Color32::from_rgb(236, 238, 244),
                panel: Color32::from_rgb(246, 247, 250),
                border: Color32::from_rgb(196, 200, 212),
                muted_text: Color32::from_rgb(104, 110, 124),
                green_fill: Color32::from_rgb(206, 236, 216),
                green_text: Color32::from_rgb(24, 110, 56),
                red_fill: Color32::from_rgb(242, 210, 214),
                red_text: Color32::from_rgb(154, 38, 48),
                amber_fill: Color32::from_rgb(246, 232, 196),
                amber_text: Color32::from_rgb(142, 94, 16),
                accent: Color32::from_rgb(46, 98, 192),
            },
        }
    }
}

pub fn apply_theme(ctx: &egui::Context, theme: AppTheme) {
    let pal = Palette::for_theme(theme);
    let mut style = Style::default();
    let mut visuals = match theme {
        AppTheme::Dark => Visuals::dark(),
        AppTheme::Light => Visuals::light(),
    };
    visuals.panel_fill = pal.bg;
    visuals.window_fill = pal.panel;
    visuals.extreme_bg_color = Color32::from_rgb(18, 19, 24);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, pal.border);
    visuals.widgets.inactive.rounding = Rounding::same(2.0);
    visuals.widgets.active.rounding = Rounding::same(2.0);
    visuals.widgets.hovered.rounding = Rounding::same(2.0);
    style.visuals = visuals;
    ctx.set_style(style);
}
