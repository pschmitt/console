use std::env;

use console_core::Kind;
use ratatui::style::Color;

pub fn enabled() -> bool {
    env::var_os("CONSOLE_ICONS").is_none_or(|value| value != "0")
        && env::var_os("NO_NERD_FONTS").is_none_or(|value| value.is_empty())
}

pub fn glyph(kind: Kind) -> &'static str {
    match kind {
        Kind::Vnc => "\u{f0379}",      // nf-md-monitor
        Kind::Rdp => "\u{f08b9}",      // nf-md-remote_desktop
        Kind::Pikvm => "\u{f043f}",    // nf-md-raspberry_pi
        Kind::Openstack => "\u{e856}", // nf-dev-openstack
        Kind::Oci => "\u{f0163}",      // nf-md-cloud_outline
        Kind::Command => "\u{ea85}",   // nf-cod-terminal
    }
}

pub fn label(kind: Kind, enabled: bool) -> String {
    if !enabled {
        return kind.as_str().to_owned();
    }
    format!("{} {}", glyph(kind), kind.as_str())
}

/// Shared provider palette, with its SGR foreground codes for the CLI table.
pub fn palette(kind: Kind) -> (Color, &'static str) {
    match kind {
        Kind::Openstack => (Color::LightBlue, "94"),
        Kind::Oci => (Color::LightRed, "91"),
        Kind::Pikvm => (Color::LightMagenta, "95"),
        Kind::Rdp => (Color::LightGreen, "92"),
        Kind::Vnc => (Color::Cyan, "36"),
        Kind::Command => (Color::LightYellow, "93"),
    }
}
