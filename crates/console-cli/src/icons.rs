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
        Kind::Ssh => "\u{f08c0}",      // nf-md-ssh
        Kind::Ipmi => "\u{f048b}",     // nf-md-server
        Kind::Scrcpy => "\u{f011b}",   // nf-md-android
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
        Kind::Openstack => (Color::Rgb(236, 25, 68), "38;2;236;25;68"),
        Kind::Oci => (Color::Rgb(199, 70, 52), "38;2;199;70;52"),
        Kind::Pikvm => (Color::Reset, "39"), // PiKVM uses a monochrome mark.
        Kind::Rdp => (Color::Rgb(0, 120, 212), "38;2;0;120;212"),
        Kind::Vnc => (Color::Cyan, "36"),
        Kind::Command => (Color::LightGreen, "92"),
        Kind::Ssh => (Color::LightYellow, "93"),
        Kind::Ipmi => (Color::LightMagenta, "95"),
        Kind::Scrcpy => (Color::LightGreen, "32"),
    }
}
