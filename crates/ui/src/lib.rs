//! Look and feel: the palette and small presentational elements. Knows
//! nothing about the application's state.

use gpui::{App, Div, Hsla, IntoElement, ParentElement, SharedString, Styled, div, px, relative, rgb};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{Icon, Theme, ThemeMode};

/// A night sky: ink surfaces, moonlight for what matters, green for voice.
pub mod color {
    use super::*;

    macro_rules! palette {
        ($($(#[$doc:meta])* $name:ident = $hex:literal;)+) => {$(
            $(#[$doc])* pub fn $name() -> Hsla { rgb($hex).into() }
        )+};
    }
    palette! {
        /// Messages, and tiles in the house.
        ground = 0x171a24;
        /// The house: the night around its windows.
        panel = 0x0f1118;
        /// Inputs, selected rows.
        raised = 0x232838;
        line = 0x262b3b;
        text = 0xe4e7f1;
        muted = 0x8b93ab;
        faint = 0x8088a0;
        moon = 0xf0cf8a;
        voice = 0x63d2a1;
        danger = 0xf0787a;
    }
}

/// Applies the palette to gpui-component's widgets.
pub fn apply_theme(cx: &mut App) {
    Theme::change(ThemeMode::Dark, None, cx);
    Theme::update(cx, |theme| {
        theme.background = color::ground();
        theme.foreground = color::text();
        theme.border = color::line();
        theme.input = color::line();
        theme.muted_foreground = color::muted();
        theme.primary = color::moon();
        theme.primary_hover = color::moon().opacity(0.9);
        theme.primary_active = color::moon().opacity(0.8);
        theme.primary_foreground = color::panel();
        theme.button_primary = color::moon();
        theme.button_primary_hover = color::moon().opacity(0.9);
        theme.button_primary_active = color::moon().opacity(0.8);
        theme.button_primary_foreground = color::panel();
        theme.ring = color::moon().opacity(0.6);
        theme.caret = color::moon();
    });
}

pub fn icon(name: &str) -> Icon {
    Icon::empty().path(SharedString::from(format!("icons/{name}.svg")))
}

/// Icon-only button; the tooltip doubles as its accessible name.
pub fn icon_button(id: impl Into<gpui::ElementId>, name: &str, tooltip: impl Into<SharedString>) -> Button {
    let tooltip = tooltip.into();
    Button::new(id).ghost().icon(icon(name)).tooltip(tooltip.clone()).accessibility_label(tooltip)
}

/// The hue of somebody, derived from the user id.
fn hue(seed: i64) -> f32 {
    (seed.rem_euclid(360) as f32 * 137.508).rem_euclid(360.0) / 360.0
}

/// Somebody's colour where it has to be read as text or a line.
pub fn person(seed: i64) -> Hsla {
    gpui::hsla(hue(seed), 0.55, 0.74, 1.0)
}

/// Initial on somebody's hue. A green ring means "speaking".
pub fn avatar(name: &str, seed: i64, size: f32, speaking: bool) -> Div {
    let initial = name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default();
    div()
        .flex_none()
        .size(px(size))
        .rounded_full()
        .border_2()
        .border_color(if speaking { color::voice() } else { gpui::transparent_black() })
        .bg(gpui::hsla(hue(seed), 0.35, 0.36, 1.0))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(size * 0.42))
        .line_height(relative(1.0))
        .text_color(color::text())
        .child(initial)
}

pub fn section(title: impl Into<SharedString>) -> Div {
    div().text_xs().font_weight(gpui::FontWeight::SEMIBOLD).text_color(color::faint()).child(title.into())
}

/// Centred explanation for an empty area.
pub fn empty(title: impl Into<SharedString>, hint: impl Into<SharedString>) -> impl IntoElement {
    div()
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_1()
        .px_6()
        .text_center()
        .child(div().text_lg().child(title.into()))
        .child(div().text_sm().text_color(color::muted()).child(hint.into()))
}
