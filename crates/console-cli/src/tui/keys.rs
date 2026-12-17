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
    Commands,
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
    (Refresh, "refresh", &["r", "ctrl-r", "f5"]),
    (GlobalSearch, "global_search", &["ctrl-o"]),
    (Open, "open", &["enter"]),
    (Graphical, "graphical", &["v"]),
    (Text, "text", &["s"]),
    (Help, "help", &["?"]),
    (Detach, "detach", &["ctrl-]", "ctrl-5"]),
    (ToggleInput, "toggle_input", &["ctrl-t"]),
    (Restart, "restart", &["f5"]),
    (Next, "next_view", &["f6"]),
    (Commands, "commands", &["ctrl-k"]),
];

struct Binding {
    label: String,
    code: KeyCode,
    modifiers: KeyModifiers,
}

pub struct Keys(Vec<(Action, Vec<Binding>)>);

/// KEY as the chords are written: a letter's case carries Shift.
fn normalize(key: KeyEvent) -> (KeyCode, KeyModifiers) {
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
    (code, modifiers)
}

/// A key written like the ones in `[tui.keys]` (`ctrl-o`, `alt-p`, `P`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chord {
    code: KeyCode,
    modifiers: KeyModifiers,
}

impl Chord {
    pub fn parse(text: &str) -> Result<Self> {
        let (code, modifiers) = chord(text).with_context(|| format!("invalid key {text:?}"))?;
        Ok(Self { code, modifiers })
    }

    pub fn matches(self, key: KeyEvent) -> bool {
        normalize(key) == (self.code, self.modifiers)
    }

    /// Whether the picker needs the chord for itself: an action's key, Tab,
    /// Backspace or a bare Left or Right.
    pub fn reserved(self, keys: &Keys) -> bool {
        keys.in_picker(KeyEvent::new(self.code, self.modifiers))
            || matches!(
                self.code,
                KeyCode::Tab | KeyCode::BackTab | KeyCode::Backspace
            )
            || (matches!(self.code, KeyCode::Left | KeyCode::Right) && self.modifiers.is_empty())
    }

    /// Whether the chord types text: a character without Ctrl or Alt.
    pub fn is_text(self) -> bool {
        matches!(self.code, KeyCode::Char(_))
            && !self
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    }
}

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

    /// Whether KEY belongs to an action of the picker.
    pub fn in_picker(&self, key: KeyEvent) -> bool {
        const PICKER: &[Action] = &[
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
            Commands,
        ];
        PICKER.iter().any(|&action| self.is(action, key))
    }

    pub fn is(&self, action: Action, key: KeyEvent) -> bool {
        let (code, modifiers) = normalize(key);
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

    /// The hint for ACTION while a text field has the keys.
    pub fn hint_beside_text(&self, action: Action) -> &str {
        self.0
            .iter()
            .find(|(candidate, _)| *candidate == action)
            .and_then(|(_, keys)| {
                keys.iter().find(|binding| {
                    !Chord {
                        code: binding.code,
                        modifiers: binding.modifiers,
                    }
                    .is_text()
                })
            })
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
