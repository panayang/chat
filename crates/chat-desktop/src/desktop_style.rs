//! Theme-aware frosted-glass-inspired surfaces, shadows, and controls for the desktop & Android shell.
use iced::{
    Border, Color, Shadow, Theme, Vector,
    widget::{button, container},
};

fn surface_shadow(is_dark: bool, radius: f32) -> Shadow {
    Shadow {
        color: Color {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: if is_dark { 0.32 } else { 0.09 },
        },
        offset: Vector::new(0.0, 4.0),
        blur_radius: radius,
    }
}

fn translucent(mut color: Color, alpha: f32) -> Color {
    color.a = alpha;
    color
}

pub fn sidebar(theme: &Theme) -> container::Style {
    let palette = theme.extended_palette();
    let is_dark = palette.is_dark;
    container::Style {
        background: Some(translucent(palette.background.weak.color, 0.86).into()),
        text_color: Some(palette.background.weak.text),
        border: Border {
            color: translucent(palette.background.strong.color, if is_dark { 0.35 } else { 0.5 }),
            width: 1.0,
            radius: 16.0.into(),
        },
        shadow: surface_shadow(is_dark, 18.0),
        ..container::Style::default()
    }
}

pub fn header_bar(theme: &Theme) -> container::Style {
    let palette = theme.extended_palette();
    let is_dark = palette.is_dark;
    container::Style {
        background: Some(translucent(palette.background.weakest.color, 0.84).into()),
        text_color: Some(palette.background.base.text),
        border: Border {
            color: translucent(palette.background.strong.color, if is_dark { 0.3 } else { 0.45 }),
            width: 1.0,
            radius: 14.0.into(),
        },
        shadow: surface_shadow(is_dark, 12.0),
        ..container::Style::default()
    }
}

pub fn card(theme: &Theme) -> container::Style {
    let palette = theme.extended_palette();
    let is_dark = palette.is_dark;
    container::Style {
        background: Some(translucent(palette.background.weakest.color, 0.88).into()),
        text_color: Some(palette.background.weakest.text),
        border: Border {
            color: translucent(palette.background.strong.color, if is_dark { 0.28 } else { 0.4 }),
            width: 1.0,
            radius: 16.0.into(),
        },
        shadow: surface_shadow(is_dark, 14.0),
        ..container::Style::default()
    }
}

pub fn composer_card(theme: &Theme) -> container::Style {
    let palette = theme.extended_palette();
    let is_dark = palette.is_dark;
    container::Style {
        background: Some(translucent(palette.background.weakest.color, 0.92).into()),
        text_color: Some(palette.background.weakest.text),
        border: Border {
            color: translucent(palette.primary.base.color, if is_dark { 0.28 } else { 0.25 }),
            width: 1.0,
            radius: 18.0.into(),
        },
        shadow: surface_shadow(is_dark, 20.0),
        ..container::Style::default()
    }
}

pub fn user_message(theme: &Theme) -> container::Style {
    let palette = theme.extended_palette();
    let is_dark = palette.is_dark;
    container::Style {
        background: Some(translucent(palette.primary.weak.color, 0.88).into()),
        text_color: Some(palette.primary.weak.text),
        border: Border {
            color: translucent(palette.primary.base.color, 0.24),
            width: 1.0,
            radius: 16.0.into(),
        },
        shadow: surface_shadow(is_dark, 12.0),
        ..container::Style::default()
    }
}

pub fn quiet_button(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = button::text(theme, status);
    style.border.radius = 10.0.into();
    style
}

pub fn primary_button(theme: &Theme, status: button::Status) -> button::Style {
    let mut style = button::primary(theme, status);
    style.border.radius = 12.0.into();
    style.shadow = surface_shadow(theme.extended_palette().is_dark, 10.0);
    style
}

pub fn tab_button(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |theme, status| {
        if active {
            primary_button(theme, status)
        } else {
            let mut style = button::secondary(theme, status);
            style.border.radius = 12.0.into();
            style
        }
    }
}
