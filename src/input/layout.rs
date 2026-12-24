//! Which key to press for Ctrl+V.
//!
//! Applications go by the keymap our virtual keyboard brings along, so any
//! position works for them. A compositor can look up its own binds by position
//! (Hyprland does): Ctrl+V sent from where V is on a US keyboard runs a user's
//! Ctrl+K bind when the layout is Dvorak. The rule ([`Layouts::paste_key`]) is
//! the same in every bridge.

use std::collections::HashMap;
use std::fs::File;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;

use anyhow::{Context, Result, anyhow, bail};
use wayland_client::protocol::{wl_keyboard, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};

use crate::conn::Conn;

const MAX_KEYMAP: u32 = 4 << 20;

/// The seat's layouts. An error for a keymap that is not a real keyboard's.
pub fn layouts(conn: &Conn) -> Result<Layouts> {
    Ok(Layouts::parse(&real_keymap(conn)?))
}

/// XKB code and first symbol per layout of every key, from the same keymap.
pub fn key_symbols(conn: &Conn) -> Result<Vec<(u32, Vec<String>)>> {
    Ok(keys(&real_keymap(conn)?)
        .into_iter()
        .filter_map(|(code, s)| Some((code?, s.into_iter().map(|(_, s)| s.to_owned()).collect())))
        .collect())
}

fn real_keymap(conn: &Conn) -> Result<String> {
    let map = keymap(conn)?;
    if key_codes(&map).len() < REAL {
        bail!("the keymap is a virtual keyboard's");
    }
    Ok(map)
}

/// A real keyboard's keymap has at least this many keys.
const REAL: usize = 30;
/// XKB key code of V on a standard keyboard (evdev `KEY_V`).
pub const STANDARD_V: u32 = 55;

/// Those of `codes` (XKB) that are no modifier key in some layout, for example a
/// Compose key. An error for a keymap that is not a real keyboard's.
pub fn not_modifiers(conn: &Conn, codes: &[u8]) -> Result<Vec<u8>> {
    Ok(plain_keys(&real_keymap(conn)?, codes))
}

fn plain_keys(keymap: &str, codes: &[u8]) -> Vec<u8> {
    keys(keymap)
        .into_iter()
        .filter(|(_, symbols)| !symbols.iter().all(|(_, s)| is_modifier(s)))
        .filter_map(|(code, _)| u8::try_from(code?).ok())
        .filter(|code| codes.contains(code))
        .collect()
}

/// Shift, Ctrl, Alt, Meta, Super, Hyper and AltGr, by name or number.
fn is_modifier(sym: &str) -> bool {
    let number = sym
        .strip_prefix("0x")
        .and_then(|h| u32::from_str_radix(h, 16).ok());
    match number {
        Some(n) => matches!(n, 0xffe1..=0xffee | 0xfe03 | 0xfe11) && n != 0xffe5 && n != 0xffe6,
        None => {
            matches!(sym, "ISO_Level3_Shift" | "ISO_Level5_Shift")
                || sym
                    .strip_suffix("_L")
                    .or_else(|| sym.strip_suffix("_R"))
                    .is_some_and(|m| {
                        matches!(m, "Shift" | "Control" | "Alt" | "Meta" | "Super" | "Hyper")
                    })
        }
    }
}

// ------------------------------------------------------------ keymap text

/// The first symbol of a key, by layout.
type Symbols<'a> = Vec<(usize, &'a str)>;

/// What one configured layout means for Ctrl+V.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Layout {
    /// XKB code of the key that types `v` without modifiers.
    v: Option<u32>,
    /// Some key types a letter from a to z without modifiers.
    latin: bool,
}

/// The configured layouts, in order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Layouts(Vec<Layout>);

/// Every key of the `xkb_symbols` section, with its code.
fn keys(keymap: &str) -> Vec<(Option<u32>, Symbols<'_>)> {
    let codes = key_codes(keymap);
    let symbols = keymap.find("xkb_symbols").map_or("", |at| &keymap[at..]);
    symbols
        .split("key <")
        .skip(1)
        .filter_map(|part| {
            let (name, rest) = part.split_once('>')?;
            let body = rest.split("};").next().unwrap_or(rest);
            let code = codes.get(name.trim()).copied();
            Some((code, first_symbols(body)))
        })
        .collect()
}

impl Layouts {
    fn parse(keymap: &str) -> Self {
        let keys = keys(keymap);
        let count = keys.iter().flat_map(|(_, s)| s).map(|(g, _)| g + 1).max();
        let mut out = vec![Layout::default(); count.unwrap_or(0)];
        for (code, symbols) in &keys {
            // A key with fewer layouts starts over with its first one.
            let own = symbols.iter().map(|(g, _)| g + 1).max().unwrap_or(1);
            for (n, layout) in out.iter_mut().enumerate() {
                let Some((_, sym)) = symbols.iter().find(|(g, _)| *g == n % own) else {
                    continue;
                };
                layout.latin |= ('a'..='z').any(|l| is_letter(sym, l));
                if layout.v.is_none() && is_letter(sym, 'v') {
                    layout.v = code.filter(|c| (9..=255).contains(c));
                }
            }
        }
        Self(out)
    }

    /// XKB code of the key to press for Ctrl+V while layout `active` is on
    /// (`None`: not known). `Err`: press nothing; why.
    pub fn paste_key(&self, active: Option<usize>) -> std::result::Result<u32, &'static str> {
        const UNSURE: &str = "the configured keyboard layouts have V on different keys";
        if let Some(n) = active {
            let Some(on) = self.0.get(n) else {
                return self.paste_key(None);
            };
            return match on {
                Layout { v: Some(v), .. } => Ok(*v),
                Layout { latin: true, .. } => Err("the keyboard layout has no V"),
                // Cyrillic, Greek ...: shortcuts go by another layout.
                _ => {
                    let mut all = self.0.iter().filter_map(|l| l.v);
                    let first = all.next().unwrap_or(STANDARD_V);
                    all.all(|v| v == first).then_some(first).ok_or(UNSURE)
                }
            };
        }
        let mut all = (0..self.0.len()).map(|n| self.paste_key(Some(n)));
        let first = all.next().unwrap_or(Err("there is no keyboard layout"))?;
        all.all(|k| k == Ok(first)).then_some(first).ok_or(UNSURE)
    }
}

/// Every way xkbcommon writes a letter: `v`, `0x76` (newer versions write
/// numbers), `U0076` or `0x1000076` (Unicode).
fn is_letter(sym: &str, letter: char) -> bool {
    let hex = |s: &str| u32::from_str_radix(s, 16).ok();
    let number = sym
        .strip_prefix("0x")
        .or_else(|| sym.strip_prefix("0X"))
        .or_else(|| sym.strip_prefix('U').filter(|s| s.len() >= 4))
        .and_then(hex);
    match number {
        Some(n) => n & !0x0100_0000 == u32::from(letter),
        None => sym.chars().eq([letter]),
    }
}

/// `<AB04> = 55;` lines of the `xkb_keycodes` section.
fn key_codes(keymap: &str) -> HashMap<&str, u32> {
    let section = keymap.split("xkb_types").next().unwrap_or(keymap);
    section
        .split(';')
        .filter_map(|line| {
            let (name, code) = line.rsplit_once('=')?;
            let name = name.rsplit_once('<')?.1.split_once('>')?.0;
            Some((name, code.trim().parse().ok()?))
        })
        .collect()
}

/// The first symbol of every layout of one key: `[ v, V ]`, or
/// `symbols[1]= [ v, V ], symbols[2]= [ ... ]` (also `symbols[Group1]`).
fn first_symbols(body: &str) -> Vec<(usize, &str)> {
    let first = |list: &'_ str| -> Option<usize> { list.find(']') };
    let name = |list: &'_ str| -> Option<(usize, usize)> {
        let end = first(list)?;
        let one = list[..end].split(',').next()?;
        let start = one.len() - one.trim_start().len();
        Some((start, start + one.trim().len()))
    };
    let mut out = Vec::new();
    if body.contains("symbols[") {
        for part in body.split("symbols[").skip(1) {
            let Some((group, rest)) = part.split_once(']') else {
                continue;
            };
            let digits = group.trim().trim_start_matches("Group");
            let (Ok(n @ 1..), Some(open)) = (digits.parse::<usize>(), rest.find('[')) else {
                continue;
            };
            let list = &rest[open + 1..];
            if let Some((a, b)) = name(list) {
                out.push((n - 1, &list[a..b]));
            }
        }
    } else {
        // `type= "..."` may come first; lists follow each other per layout.
        for (n, list) in body.split('[').skip(1).enumerate() {
            if let Some((a, b)) = name(list) {
                out.push((n, &list[a..b]));
            }
        }
    }
    out
}

// ---------------------------------------------------------------- Wayland

#[derive(Default)]
struct State(Option<(OwnedFd, u32)>);

impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap {
            format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
            fd,
            size,
        } = event
        {
            state.0 = Some((fd, size));
        }
    }
}
wayland_client::delegate_noop!(State: ignore wl_seat::WlSeat);

/// The seat's keymap: every client gets it, also without focus.
fn keymap(conn: &Conn) -> Result<String> {
    let mut queue = conn.conn.new_event_queue::<State>();
    let qh = queue.handle();
    let seat = conn.bind_seat(&qh)?;
    let _keyboard = conn
        .seat_has(wl_seat::Capability::Keyboard)
        .then(|| seat.get_keyboard(&qh, ()));
    let mut state = State::default();
    queue.roundtrip(&mut state).context("keymap roundtrip")?;
    let (fd, size) = state.0.ok_or_else(|| anyhow!("no keymap"))?;
    let mut text = vec![0u8; size.min(MAX_KEYMAP) as usize];
    File::from(fd)
        .read_exact_at(&mut text, 0)
        .context("reading the keymap")?;
    while text.last() == Some(&0) {
        text.pop();
    }
    Ok(String::from_utf8_lossy(&text).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = r#"xkb_keymap {
xkb_keycodes "(unnamed)" {
	minimum = 8;
	maximum = 708;
	<AC05>               = 42;
	<AB04>               = 55;
	<AB09>               = 60;
	indicator 1 = "Caps Lock";
	alias <X>            = <AB04>;
};
xkb_types "(unnamed)" { type "ALPHABETIC" { modifiers= Shift+Lock; }; };
xkb_symbols "(unnamed)" {
	name[1]="English";
"#;

    fn map(keys: &str) -> String {
        // Enough keys to be a real keyboard.
        let more: String = (100..140).map(|c| format!("\t<I{c}> = {c};\n")).collect();
        let head = HEAD.replace("\tindicator", &format!("{more}\tindicator"));
        format!("{head}{keys}}};\n}};\n")
    }

    /// A key of several layouts.
    fn key(name: &str, first: &[&str]) -> String {
        let groups: Vec<String> = first
            .iter()
            .enumerate()
            .map(|(n, s)| format!("symbols[{}]= [ {s}, X ]", n + 1))
            .collect();
        format!("\tkey <{name}> {{ {} }};\n", groups.join(", "))
    }

    fn layouts_of(keys: &[(&str, &[&str])]) -> Layouts {
        Layouts::parse(&map(&keys
            .iter()
            .map(|(n, s)| key(n, s))
            .collect::<String>()))
    }

    #[test]
    fn active_layout_with_a_v() {
        // US and Dvorak: V is where the US keyboard has the full stop.
        let l = layouts_of(&[("AB04", &["v", "k"]), ("AB09", &["period", "0x76"])]);
        assert_eq!(l.paste_key(Some(0)), Ok(55));
        assert_eq!(l.paste_key(Some(1)), Ok(60));
        let one = map("\tkey <AB04>  {\t[   v,   V ] };\n");
        assert_eq!(Layouts::parse(&one).paste_key(Some(0)), Ok(55));
    }

    #[test]
    fn active_layout_is_not_latin() {
        let ru = "Cyrillic_em";
        // The others agree on a key, whether they come before or after.
        let l = layouts_of(&[("AB04", &["v", ru]), ("AC05", &["f", "Cyrillic_a"])]);
        assert_eq!(l.paste_key(Some(1)), Ok(55));
        let l = layouts_of(&[
            ("AB04", &[ru, "k"]),
            ("AB09", &["Cyrillic_yu", "v"]),
            ("AC05", &["Cyrillic_pe", "i"]),
        ]);
        assert_eq!(l.paste_key(Some(0)), Ok(60), "Dvorak's");
        // They do not.
        let l = layouts_of(&[("AB04", &["v", "k", ru]), ("AB09", &["period", "v", ru])]);
        assert!(l.paste_key(Some(2)).is_err());
        // None has a V: the standard position.
        let l = layouts_of(&[("AB04", &[ru]), ("AB09", &["Cyrillic_yu"])]);
        assert_eq!(l.paste_key(Some(0)), Ok(STANDARD_V));
    }

    #[test]
    fn active_latin_layout_without_a_v() {
        let l = layouts_of(&[("AB04", &["w", "v"]), ("AC05", &["g", "g"])]);
        assert!(l.paste_key(Some(0)).is_err());
        assert_eq!(l.paste_key(Some(1)), Ok(55));
    }

    #[test]
    fn active_layout_unknown() {
        let ru = "Cyrillic_em";
        let same = layouts_of(&[
            ("AB04", &["v", ru, "v"]),
            ("AC05", &["g", "Cyrillic_pe", "g"]),
        ]);
        assert_eq!(same.paste_key(None), Ok(55));
        assert_eq!(same.paste_key(Some(7)), Ok(55), "no such layout");
        let differ = layouts_of(&[("AB04", &["v", "k"]), ("AB09", &["period", "v"])]);
        assert!(differ.paste_key(None).is_err());
        let one_without = layouts_of(&[("AB04", &["v", "w"])]);
        assert!(one_without.paste_key(None).is_err());
        assert!(Layouts::default().paste_key(None).is_err());
    }

    #[test]
    fn a_key_with_fewer_layouts_starts_over() {
        let l = layouts_of(&[("AB04", &["v"]), ("AC05", &["f", "u"])]);
        assert_eq!(l.0.len(), 2);
        assert_eq!(l.paste_key(Some(1)), Ok(55));
    }

    #[test]
    fn every_spelling_of_a_letter() {
        for sym in ["v", "0x76", "0x0076", "0X76", "U0076", "0x1000076"] {
            let keys = format!("key <AB04> {{ [ k, K ] }};\nkey <AB09> {{ [ {sym}, V ] }};\n");
            let l = Layouts::parse(&map(&keys));
            assert_eq!(l.paste_key(Some(0)), Ok(60), "{sym}");
        }
        for no in ["V", "0x56", "U0056", "U", "Up", "U76v", "0x", "Cyrillic_ve"] {
            assert!(!is_letter(no, 'v'), "{no}");
        }
    }

    #[test]
    fn a_virtual_keyboards_keymap_is_told_apart() {
        let ours = crate::input::keymap::generate_keymap(&[0x76]).text;
        assert!(key_codes(&ours).len() < REAL);
        assert!(key_codes(&map("")).len() >= REAL);
    }

    #[test]
    fn the_standard_key_is_where_our_own_keymap_has_v() {
        let ours = crate::input::keymap::generate_keymap(&[0x76]);
        assert_eq!(ours.placements[0].evdev_code + 8, STANDARD_V);
    }

    #[test]
    fn keys_that_are_no_modifiers() {
        let map = |ralt: &str| {
            format!(
                "xkb_keycodes \"x\" {{ <RCTL> = 105; <RALT> = 108; }};\nxkb_types \"x\" {{}};\nxkb_symbols \"x\" {{\n\tkey <RCTL> {{\t[ Control_R ] }};\n\tkey <RALT> {{ {ralt} }};\n}};"
            )
        };
        let odd = |ralt: &str| plain_keys(&map(ralt), &[105, 62, 108]);
        for fine in [
            "type= \"ONE_LEVEL\", [ ISO_Level3_Shift ]",
            "[ Alt_R, Meta_R ]",
            "[ 0xfe03 ]",
            "symbols[1]= [ Alt_R ], symbols[2]= [ ISO_Level3_Shift ]",
        ] {
            assert!(odd(fine).is_empty(), "{fine}");
        }
        for other in [
            "[ Multi_key ]",
            "[ 0xff20 ]",
            "[ Caps_Lock ]",
            "symbols[1]= [ Alt_R ], symbols[2]= [ Hangul ]",
        ] {
            assert_eq!(odd(other), [108], "{other}");
        }
    }
}
