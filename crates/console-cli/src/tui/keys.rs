use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Quit,
    Back,
    Up,
    Down,
    First,
    Last,
    Filter,
    NewConnection,
    Refresh,
    GlobalSearch,
    Open,
    Graphical,
    Text,
    Help,
    Detach,
    ToggleInput,
    Restart,
    Next,
}

use Action::*;

const DEFAULTS: &[(Action, &str, &[&str])] = &[
    (Quit, "quit", &["shift-alt-q"]),
    (Back, "back", &["q", "esc"]),
    (Up, "up", &["up", "k"]),
    (Down, "down", &["down", "j"]),
    (First, "first", &["home", "g"]),
    (Last, "last", &["end", "G"]),
    (Filter, "filter", &["ctrl-p"]),
    (NewConnection, "new_connection", &["ctrl-n"]),
    (Refresh, "refresh", &["ctrl-r", "f5"]),
    (GlobalSearch, "global_search", &["ctrl-o"]),
    (Open, "open", &["enter"]),
    (Graphical, "graphical", &["v"]),
    (Text, "text", &["s"]),
    (Help, "help", &["?"]),
    (Detach, "detach", &["ctrl-]", "ctrl-5"]),
    (ToggleInput, "toggle_input", &["ctrl-t"]),
    (Restart, "restart", &["ctrl-r", "f5"]),
    (Next, "next_view", &["f6"]),
];

struct Binding {
    label: String,
    code: KeyCode,
    modifiers: KeyModifiers,
}

pub struct Keys(Vec<(Action, Vec<Binding>)>);

fn chord(text: &str) -> Option<(KeyCode, KeyModifiers)> {
    let mut rest = text;
    let mut mods = KeyModifiers::NONE;
    while let Some((modifier, key)) = rest.split_once('-') {
        let flag = match modifier.to_ascii_lowercase().as_str() {
            "ctrl" => KeyModifiers::CONTROL,
            "alt" => KeyModifiers::ALT,
            "shift" => KeyModifiers::SHIFT,
            _ if rest == "-" => break,
            _ => return None,
        };
        if mods.contains(flag) {
            return None;
        }
        mods |= flag;
        rest = key;
    }
    let code = match rest.to_ascii_lowercase().as_str() {
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "enter" => KeyCode::Enter,
        "esc" | "escape" => KeyCode::Esc,
        "tab" => KeyCode::Tab,
        "pageup" => KeyCode::PageUp,
        "pagedown" => KeyCode::PageDown,
        "space" => KeyCode::Char(' '),
        key if key.len() > 1 && key.starts_with('f') => KeyCode::F(
            key[1..]
                .parse::<u8>()
                .ok()
                .filter(|n| (1..=24).contains(n))?,
        ),
        _ => {
            let mut chars = rest.chars();
            let mut c = chars.next()?;
            if c.is_control() || chars.next().is_some() {
                return None;
            }
            if mods.contains(KeyModifiers::SHIFT) {
                c = c.to_ascii_uppercase();
                mods.remove(KeyModifiers::SHIFT);
            }
            KeyCode::Char(c)
        }
    };
    Some((code, mods))
}

impl Keys {
    pub fn new(overrides: &BTreeMap<String, Vec<String>>) -> Result<Self> {
        for key in overrides.keys() {
            if !DEFAULTS.iter().any(|(_, name, _)| name == key) {
                bail!("unknown TUI action {key}");
            }
        }
        let mut all = Vec::new();
        for &(action, name, defaults) in DEFAULTS {
            let bindings: Vec<&str> = overrides.get(name).map_or_else(
                || defaults.to_vec(),
                |keys| keys.iter().map(String::as_str).collect(),
            );
            let mut parsed = Vec::new();
            for key in bindings {
                let (code, mods) =
                    chord(key).with_context(|| format!("invalid key {key:?} for {name}"))?;
                parsed.push(Binding {
                    label: key.into(),
                    code,
                    modifiers: mods,
                });
            }
            all.push((action, parsed));
        }
        Ok(Self(all))
    }

    pub fn is(&self, action: Action, key: KeyEvent) -> bool {
        let mut modifiers = key.modifiers;
        let code = if let KeyCode::Char(c) = key.code {
            let c = if modifiers.contains(KeyModifiers::SHIFT) {
                c.to_ascii_uppercase()
            } else {
                c
            };
            modifiers.remove(KeyModifiers::SHIFT);
            KeyCode::Char(c)
        } else {
            key.code
        };
        if action == Quit && code == KeyCode::Char('Q') && modifiers == KeyModifiers::ALT {
            return true;
        }
        self.0.iter().any(|(candidate, chords)| {
            *candidate == action
                && chords
                    .iter()
                    .any(|binding| binding.code == code && binding.modifiers == modifiers)
        })
    }

    pub fn hint(&self, action: Action) -> &str {
        self.0
            .iter()
            .find(|(candidate, _)| *candidate == action)
            .and_then(|(_, keys)| keys.first())
            .map_or("", |binding| binding.label.as_str())
    }

    pub fn help(&self) -> impl Iterator<Item = (&'static str, String)> + '_ {
        DEFAULTS
            .iter()
            .zip(&self.0)
            .map(|((_, name, _), (_, keys))| {
                (
                    *name,
                    keys.iter()
                        .map(|binding| binding.label.as_str())
                        .collect::<Vec<_>>()
                        .join(" / "),
                )
            })
    }
}
