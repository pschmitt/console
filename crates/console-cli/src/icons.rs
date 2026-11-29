use std::env;

use console_core::Kind;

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
