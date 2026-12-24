//! What the hold keys are called in the running keymap. niri and Umbriel bind
//! names, not keys: a name that another key has as well cannot be used.

use std::collections::BTreeMap;

use super::hold::{Combo, HoldKey, Modifier};
use super::proto::{Code, Refused};

/// The name of a symbol that a keymap has as a number: newer versions of
/// xkbcommon write them that way.
pub fn symbol_name(symbol: &str) -> String {
    let hex = symbol
        .strip_prefix("0x")
        .and_then(|h| u32::from_str_radix(h, 16).ok());
    match hex {
        None => symbol.to_owned(),
        Some(n) => match xkeysym::Keysym::new(n).name() {
            Some(name) => match name.strip_prefix("XF86XK_") {
                Some(rest) => format!("XF86{rest}"),
                None => name.strip_prefix("XK_").unwrap_or(name).to_owned(),
            },
            None if n >> 24 == 1 => format!("U{:04X}", n & 0xff_ffff),
            None => symbol.to_owned(),
        },
    }
}

/// Names the hold key can have in a keymap, with the modifier they put on the
/// next key as niri spells it (empty: none).
pub fn hold_names(key: HoldKey) -> Vec<(&'static str, &'static str)> {
    let puts = |name: &str| match key.modifier() {
        Some(Modifier::Control) => "Ctrl",
        Some(Modifier::Shift) => "Shift",
        Some(Modifier::Option) if name == "ISO_Level3_Shift" => "Mod5",
        Some(Modifier::Option) => "Alt",
        None => "",
    };
    key.keysyms().iter().map(|n| (*n, puts(n))).collect()
}

/// The names of each hold key in this session (see [`names_in`]).
pub type Names = BTreeMap<HoldKey, Vec<(&'static str, &'static str)>>;

/// Keymap codes no keyboard sends: they carry the modifiers.
pub const VIRTUAL: [u32; 6] = [92, 203, 204, 205, 206, 207];

/// The names of the hold keys in a keymap (codes and first symbols), without
/// those another key has as well: that key would start a dictation (Caps Lock is
/// AltGr on some layouts).
pub fn names_in(keymap: &[(u32, Vec<String>)]) -> Names {
    let has = |code: u32, name: &str| {
        let on = keymap.iter().filter(move |(c, _)| *c == code);
        on.flat_map(|(_, s)| s).any(|s| symbol_name(s) == name)
    };
    HoldKey::all()
        .map(|key| {
            let own = u32::from(key.code());
            let elsewhere = |name: &str| {
                keymap.iter().any(|(c, s)| {
                    *c != own && !VIRTUAL.contains(c) && s.iter().any(|s| symbol_name(s) == name)
                })
            };
            let names = hold_names(key).into_iter();
            let names = names.filter(|(n, _)| has(own, n) && !elsewhere(n));
            (key, names.collect())
        })
        .collect()
}

pub fn default_names() -> Names {
    HoldKey::all().map(|k| (k, hold_names(k))).collect()
}

/// Why a role cannot have `combo` in a session with these names.
pub fn refusal(names: &Names, combo: &Combo) -> Option<Refused> {
    let odd = |k: &&HoldKey| names.get(k).is_none_or(Vec::is_empty);
    let key = combo.iter().find(odd)?;
    let why = format!(
        "your keyboard layout uses {} for something else, or another key does the same",
        key.label()
    );
    Some(Refused::new(Code::NotOnKeyboard, why))
}
