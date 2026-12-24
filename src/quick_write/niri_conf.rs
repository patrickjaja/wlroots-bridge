//! What Quick write reads from and writes for niri's configuration.
//!
//! niri takes key bindings and window rules from its configuration files only,
//! so ours are in a file of their own ([`FILE`] in the runtime directory) that
//! the user includes once. The user's own files are read, never written: to see
//! whether that line is there and which keys are taken.
//!
//! The reader knows KDL 1 as far as it is needed and skips what it does not
//! understand: niri itself has judged the files already.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::backend::HudMatch;
use super::hold::{Combo, HoldKey, Roles};
use super::key_names::{Names, VIRTUAL, symbol_name};
use super::proto::SwallowKey;

/// Below `$XDG_RUNTIME_DIR/claude-quick-write`. Not below the home directory: a
/// file that a crashed computer left there would take keys at the next login.
pub const FILE: &str = "niri.kdl";
/// niri's own limit.
const INCLUDE_DEPTH: usize = 10;

// --------------------------------------------------------------------- KDL

#[derive(Debug, Default, PartialEq)]
struct Node {
    name: String,
    args: Vec<String>,
    props: Vec<(String, String)>,
    children: Vec<Node>,
    line: usize,
}

struct Reader<'a> {
    text: &'a str,
    at: usize,
}

impl Reader<'_> {
    fn rest(&self) -> &str {
        &self.text[self.at..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.at += c.len_utf8();
        Some(c)
    }

    fn eat(&mut self, s: &str) -> bool {
        let hit = self.rest().starts_with(s);
        if hit {
            self.at += s.len();
        }
        hit
    }

    fn line_comment(&mut self) {
        while self.peek().is_some_and(|c| c != '\n') {
            self.next();
        }
    }

    /// After `/*`; they nest.
    fn block_comment(&mut self) {
        let mut depth = 1;
        while depth > 0 {
            if self.eat("*/") {
                depth -= 1;
            } else if self.eat("/*") {
                depth += 1;
            } else if self.next().is_none() {
                return;
            }
        }
    }

    /// Space inside a node, with comments and continued lines.
    fn space(&mut self) {
        loop {
            if self.eat("/*") {
                self.block_comment();
            } else if self.eat("\\") {
                while self.peek().is_some_and(|c| c.is_whitespace() && c != '\n') {
                    self.next();
                }
                if self.rest().starts_with("//") {
                    self.line_comment();
                }
                self.eat("\n");
            } else if self.peek().is_some_and(|c| c.is_whitespace() && c != '\n') {
                self.next();
            } else {
                return;
            }
        }
    }

    /// A string, or a bare word.
    fn word(&mut self) -> Option<String> {
        if self.eat("\"") {
            let mut out = String::new();
            loop {
                match self.next()? {
                    '"' => return Some(out),
                    '\\' => match self.next()? {
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        'r' => out.push('\r'),
                        'b' => out.push('\u{8}'),
                        'f' => out.push('\u{c}'),
                        'u' if self.eat("{") => {
                            let end = self.rest().find('}')?;
                            let code = u32::from_str_radix(&self.rest()[..end], 16).ok();
                            out.extend(code.and_then(char::from_u32));
                            self.at += end + 1;
                        }
                        c => out.push(c),
                    },
                    c => out.push(c),
                }
            }
        }
        if let Some(raw) = self.rest().strip_prefix('r') {
            let marks = raw.len() - raw.trim_start_matches('#').len();
            if raw[marks..].starts_with('"') {
                let body = &raw[marks + 1..];
                let close = format!("\"{}", "#".repeat(marks));
                let end = body.find(&close)?;
                let out = body[..end].to_owned();
                self.at += 1 + marks + 1 + end + close.len();
                return Some(out);
            }
        }
        let bare = |c: char| !c.is_whitespace() && !"\\/(){}<>;[]=,\"".contains(c);
        let len = self.rest().find(|c| !bare(c)).unwrap_or(self.rest().len());
        let out = self.rest()[..len].to_owned();
        self.at += len;
        (len > 0).then_some(out)
    }

    /// `(type)` before a name or a value.
    fn annotation(&mut self) {
        if self.eat("(") {
            while self.next().is_some_and(|c| c != ')') {}
        }
    }

    /// The nodes up to `}` or the end.
    fn nodes(&mut self) -> Vec<Node> {
        let mut out = Vec::new();
        loop {
            while self.peek().is_some_and(|c| c.is_whitespace() || c == ';') {
                self.next();
            }
            if self.eat("//") {
                self.line_comment();
                continue;
            }
            if self.eat("/*") {
                self.block_comment();
                continue;
            }
            let dropped = self.eat("/-");
            if dropped {
                while self.peek().is_some_and(char::is_whitespace) {
                    self.next();
                }
            }
            match self.peek() {
                None => return out,
                Some('}') => {
                    self.next();
                    return out;
                }
                _ => {}
            }
            let line = 1 + self.text[..self.at].matches('\n').count();
            self.annotation();
            let Some(name) = self.word() else {
                self.next();
                continue;
            };
            let node = self.node(name, line);
            if !dropped {
                out.push(node);
            }
        }
    }

    fn node(&mut self, name: String, line: usize) -> Node {
        let mut node = Node {
            name,
            line,
            ..Node::default()
        };
        loop {
            self.space();
            if self.rest().starts_with("//") {
                self.line_comment();
            }
            let dropped = self.eat("/-");
            if dropped {
                self.space();
            }
            match self.peek() {
                None | Some('\n' | ';' | '}') => return node,
                Some('{') => {
                    self.next();
                    let children = self.nodes();
                    if !dropped {
                        node.children = children;
                    }
                    continue;
                }
                _ => {}
            }
            self.annotation();
            let Some(word) = self.word() else {
                self.next();
                continue;
            };
            if self.eat("=") {
                self.annotation();
                let value = self.word().unwrap_or_default();
                if !dropped {
                    node.props.push((word, value));
                }
            } else if !dropped {
                node.args.push(word);
            }
        }
    }
}

fn parse(text: &str) -> Vec<Node> {
    let mut r = Reader { text, at: 0 };
    let mut out = r.nodes();
    // A `}` too many ends the list early.
    while r.peek().is_some() {
        out.extend(r.nodes());
    }
    out
}

// -------------------------------------------------------------------- keys

const CTRL: u8 = 1;
const SHIFT: u8 = 1 << 1;
const ALT: u8 = 1 << 2;
const SUPER: u8 = 1 << 3;
const LEVEL3: u8 = 1 << 4;
const LEVEL5: u8 = 1 << 5;

/// A key combination the way niri compares them.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key {
    /// With the one the trigger itself sets.
    mods: u8,
    trigger: String,
    /// The trigger is any key of a modifier (`Ctrl`), not one key.
    generic: bool,
}

fn modifier(name: &str, mod_key: u8) -> Option<u8> {
    Some(match name.to_ascii_lowercase().as_str() {
        "mod" => mod_key,
        "ctrl" | "control" => CTRL,
        "shift" => SHIFT,
        "alt" => ALT,
        "super" | "win" => SUPER,
        "iso_level3_shift" | "mod5" => LEVEL3,
        "iso_level5_shift" | "mod3" => LEVEL5,
        _ => return None,
    })
}

/// The modifier a key sets.
fn implied(trigger: &str) -> u8 {
    match trigger {
        "control_l" | "control_r" => CTRL,
        "shift_l" | "shift_r" => SHIFT,
        "alt_l" | "alt_r" => ALT,
        "super_l" | "super_r" => SUPER,
        "iso_level3_shift" => LEVEL3,
        "iso_level5_shift" => LEVEL5,
        _ => 0,
    }
}

impl Key {
    pub fn parse(text: &str, mod_key: u8) -> Option<Self> {
        let mut parts: Vec<&str> = text.split('+').map(str::trim).collect();
        let last = parts.pop()?;
        let mut mods = 0;
        for p in parts {
            mods |= modifier(p, mod_key)?;
        }
        if let Some(own) = modifier(last, mod_key) {
            return Some(Self {
                mods: mods | own,
                trigger: format!("mod {own}"),
                generic: true,
            });
        }
        let trigger = super::sway::canonical_key(&symbol_name(last));
        Some(Self {
            mods: mods | implied(&trigger),
            trigger,
            generic: false,
        })
    }

    /// Does one key press run both?
    fn meets(&self, other: &Self) -> bool {
        let one = |k: &Self| k.generic || implied(&k.trigger) != 0;
        self == other
            || self.mods == other.mods && (self.generic && one(other) || other.generic && one(self))
    }
}

// ------------------------------------------------- the user's configuration

/// A key binding of the user.
#[derive(Debug, Clone, PartialEq)]
pub struct UserBind {
    key: Key,
    /// Where, for users.
    pub shown: String,
}

/// What the user's configuration says, with everything it includes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UserConf {
    pub binds: Vec<UserBind>,
    /// Our file is included, and its absence allowed.
    pub includes_us: bool,
}

/// niri's window switcher, unless the configuration has its own keys for it. It
/// comes after ordinary bindings, so ours would hide it.
const SWITCHER: [&str; 6] = [
    "Alt+Tab",
    "Alt+Shift+Tab",
    "Alt+grave",
    "Alt+Shift+grave",
    "Mod+Tab",
    "Mod+grave",
];

impl UserConf {
    /// `None`: `main` cannot be read.
    pub fn read(main: &Path, home: Option<&Path>, ours: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(main).ok()?;
        let mut files = vec![(main.to_owned(), parse(&text))];
        let mut out = Self::default();
        let mut stack = vec![(0, 1)];
        while let Some((n, depth)) = stack.pop() {
            let includes: Vec<(PathBuf, bool)> = files[n]
                .1
                .iter()
                .filter(|node| node.name == "include")
                .filter_map(|node| {
                    let path = resolve(node.args.first()?, &files[n].0, home);
                    let optional = node
                        .props
                        .iter()
                        .any(|(k, v)| k == "optional" && v == "true");
                    Some((path, optional))
                })
                .collect();
            for (path, optional) in includes {
                if same_file(&path, ours) {
                    out.includes_us |= optional;
                } else if depth < INCLUDE_DEPTH
                    && files.iter().all(|(p, _)| *p != path)
                    && let Ok(text) = std::fs::read_to_string(&path)
                {
                    files.push((path, parse(&text)));
                    stack.push((files.len() - 1, depth + 1));
                }
            }
        }
        let top = |name: &'static str| {
            let of = move |n: &&Node| n.name == name;
            files
                .iter()
                .flat_map(move |(p, nodes)| nodes.iter().filter(of).map(move |n| (p, n)))
        };
        let mod_key = top("input")
            .flat_map(|(_, n)| &n.children)
            .filter(|n| n.name == "mod-key")
            .filter_map(|n| modifier(n.args.first()?, SUPER))
            .next_back()
            .unwrap_or(SUPER);
        let switcher: Vec<(&PathBuf, &Node)> = top("recent-windows")
            .flat_map(|(p, n)| n.children.iter().map(move |c| (p, c)))
            .filter(|(_, n)| n.name == "binds")
            .collect();
        if switcher.is_empty() {
            out.binds.extend(SWITCHER.iter().filter_map(|k| {
                Some(UserBind {
                    key: Key::parse(k, mod_key)?,
                    shown: format!("niri's window switcher: {k}"),
                })
            }));
        }
        for (path, section) in top("binds").chain(switcher) {
            let file = path
                .file_name()
                .map_or_else(String::new, |f| f.to_string_lossy().into());
            out.binds.extend(section.children.iter().filter_map(|n| {
                Some(UserBind {
                    key: Key::parse(&n.name, mod_key)?,
                    shown: format!("{file}, line {}: {}", n.line, n.name),
                })
            }));
        }
        Some(out)
    }

    /// The user's binding for the same key press as ours, `Mod` never being in it.
    pub fn taken(&self, ours: &str) -> Option<&UserBind> {
        let key = Key::parse(ours, SUPER)?;
        self.binds.iter().find(|b| b.key.meets(&key))
    }
}

fn resolve(path: &str, from: &Path, home: Option<&Path>) -> PathBuf {
    match (path.strip_prefix("~/"), home) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => from.parent().unwrap_or(Path::new("/")).join(path),
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    let real = |p: &Path| {
        let dir = p.parent()?.canonicalize().ok()?;
        Some(dir.join(p.file_name()?))
    };
    a == b || real(a).is_some_and(|a| Some(a) == real(b))
}

/// The line that includes `file`.
pub fn include_line(file: &Path) -> String {
    format!("include optional=true {}", quoted(&file.to_string_lossy()))
}

// ---------------------------------------------------------------- our file

/// What a binding tells the running `quick-write` processes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    /// XKB codes of a hold key and of the one that was down before it.
    Hold(u8, Option<u8>),
    /// A key that applications do not get. `true`: only while a hold key is
    /// down, so it ends the hold as well.
    Taken(String, bool),
    Stray,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bind {
    pub key: String,
    pub kind: Kind,
}

/// The words for [`super::niri::signal`]. The first one says `down` or `up`.
fn signal_words(kind: &Kind, down: bool) -> Vec<String> {
    let edge = if down { "down" } else { "up" }.to_owned();
    match kind {
        Kind::Hold(code, with) => {
            let with = with.map_or_else(|| "-".to_owned(), |c| c.to_string());
            vec![edge, "hold".into(), code.to_string(), with]
        }
        Kind::Taken(vk, held) => {
            let kind = if *held { "taken-held" } else { "taken" };
            vec![edge, kind.into(), vk.clone()]
        }
        Kind::Stray => vec![edge, "stray".into()],
    }
}

/// Bindings for the hold keys of `roles`: each key alone, and for a pair both
/// orders.
pub fn hold_binds(roles: &Roles, names: &Names) -> Vec<Bind> {
    let of = |k: HoldKey| names.get(&k).into_iter().flatten().copied();
    let mut out: Vec<Bind> = Vec::new();
    for key in roles.keys() {
        out.extend(of(key).map(|(name, _)| Bind {
            key: name.to_owned(),
            kind: Kind::Hold(key.code(), None),
        }));
    }
    for (first, second) in roles.pairs() {
        for (_, prefix) in of(first) {
            out.extend(of(second).map(|(name, _)| Bind {
                key: format!("{prefix}+{name}"),
                kind: Kind::Hold(second.code(), Some(first.code())),
            }));
        }
    }
    out
}

pub const SWALLOW_KEYS: [SwallowKey; 6] = [
    SwallowKey::Escape,
    SwallowKey::Return,
    SwallowKey::CtrlReturn,
    SwallowKey::Tab,
    SwallowKey::PageUp,
    SwallowKey::PageDown,
];

fn swallow_name(key: SwallowKey) -> &'static str {
    match key {
        SwallowKey::Escape => "Escape",
        SwallowKey::Return => "Return",
        SwallowKey::CtrlReturn => "Ctrl+Return",
        SwallowKey::Tab => "Tab",
        SwallowKey::PageUp => "Prior",
        SwallowKey::PageDown => "Next",
    }
}

pub fn swallow_bind(key: SwallowKey) -> Bind {
    Bind {
        key: swallow_name(key).to_owned(),
        kind: Kind::Taken(key.vk().to_owned(), false),
    }
}

/// `prefix` on `name`, without a modifier that `name` itself sets.
fn with_prefix(prefix: &[&str], name: &str) -> String {
    let own = implied(&super::sway::canonical_key(&symbol_name(name)));
    let mut parts: Vec<&str> = prefix
        .iter()
        .copied()
        .filter(|p| modifier(p, 0) != Some(own))
        .collect();
    parts.push(name);
    parts.join("+")
}

/// Every other key while `held` are down: `symbols` are the first symbols of the
/// keys. The taken keys among them stay taken.
pub fn watch_binds(
    held: &Combo,
    names: &Names,
    symbols: &BTreeSet<String>,
    taken: &[SwallowKey],
) -> Vec<Bind> {
    let mut prefixes: Vec<Vec<&str>> = vec![Vec::new()];
    for key in held {
        let mods = names.get(key).into_iter().flatten().map(|(_, m)| *m);
        prefixes = mods
            .flat_map(|m| {
                prefixes.iter().map(move |p| {
                    let mut p = p.clone();
                    p.extend((!m.is_empty()).then_some(m));
                    p
                })
            })
            .collect();
    }
    let own: BTreeSet<&str> = held
        .iter()
        .flat_map(|k| names.get(k).into_iter().flatten().map(|(n, _)| *n))
        .collect();
    let mut out = Vec::new();
    for prefix in &prefixes {
        for key in taken {
            // Return with Ctrl held is reported as that; what it means is
            // decided later.
            let (name, key) = match key {
                SwallowKey::CtrlReturn if prefix[..] == ["Ctrl"] => ("Return", *key),
                SwallowKey::CtrlReturn => continue,
                SwallowKey::Return if prefix[..] == ["Ctrl"] => ("Return", SwallowKey::CtrlReturn),
                k => (swallow_name(*k), *k),
            };
            out.push(Bind {
                key: with_prefix(prefix, name),
                kind: Kind::Taken(key.vk().to_owned(), true),
            });
        }
        out.extend(
            symbols
                .iter()
                .filter(|s| !own.contains(symbol_name(s).as_str()))
                .map(|s| Bind {
                    key: with_prefix(prefix, s),
                    kind: Kind::Stray,
                }),
        );
    }
    out
}

/// The symbols to watch when the keymap cannot be read.
pub fn default_symbols() -> BTreeSet<String> {
    let names = "minus equal bracketleft bracketright semicolon apostrophe grave backslash comma \
        period slash space less Return Tab BackSpace Escape Delete Insert Home End Prior Next Left \
        Right Up Down Shift_L Control_L Alt_L Super_L Super_R Caps_Lock";
    let one = |c: char| c.to_string();
    ('a'..='z')
        .chain('0'..='9')
        .map(one)
        .chain((1..=12).map(|n| format!("F{n}")))
        .chain(names.split_whitespace().map(str::to_owned))
        .collect()
}

/// The Menu key. Above it are media keys, which nobody types with, and every
/// binding makes niri slower to read the file.
const LAST_CODE: u32 = 135;

/// The first symbols of a keymap that niri can bind, as the keymap has them:
/// niri takes numbers as well, and one name it does not know would cost the
/// whole file.
pub fn symbols_in(keymap: &[(u32, Vec<String>)]) -> BTreeSet<String> {
    let plain = |s: &&String| {
        let name = symbol_name(s);
        s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && !matches!(name.as_str(), "NoSymbol" | "VoidSymbol" | "0x0" | "XF86PowerOff")
            // Always bound by niri, and not to be overridden.
            && !name.starts_with("XF86Switch_VT")
    };
    keymap
        .iter()
        .filter(|(c, _)| !VIRTUAL.contains(c) && *c <= LAST_CODE)
        .flat_map(|(_, s)| s)
        .filter(plain)
        .cloned()
        .collect()
}

/// A KDL string.
fn quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

const HEAD: &str =
    "// Claude Desktop writes this file while Quick write is on. Changes to it get lost.\n";

/// The file: `binds` of all processes in order of precedence, and their cards.
/// niri refuses a whole configuration with two binds for one key press, so only
/// the first counts.
pub fn render(program: &str, binds: &[&Bind], cards: &[HudMatch]) -> String {
    let mut out = HEAD.to_owned();
    let mut seen: Vec<Key> = Vec::new();
    let mut lines = String::new();
    for b in binds {
        let Some(key) = Key::parse(&b.key, SUPER) else {
            continue;
        };
        if seen.iter().any(|k| k.meets(&key)) {
            continue;
        }
        seen.push(key);
        let run = |down| {
            let words = signal_words(&b.kind, down);
            let args: Vec<String> = words.iter().map(|w| quoted(w)).collect();
            format!(
                "spawn {} \"quick-write-signal\" {};",
                quoted(program),
                args.join(" ")
            )
        };
        // A hold key that is no modifier would act in the application.
        let pass = match b.kind {
            Kind::Taken(..) => false,
            Kind::Hold(code, _) => HoldKey::from_code(code).is_some_and(HoldKey::is_modifier),
            Kind::Stray => true,
        };
        let what = match b.kind {
            Kind::Stray => run(true),
            _ => format!("press {{ {} }}; release {{ {} }};", run(true), run(false)),
        };
        lines += &format!(
            "    {} repeat=false pass-through={pass} allow-inhibiting=false hotkey-overlay-title=null {{ {what} }}\n",
            quoted(&b.key)
        );
    }
    if !lines.is_empty() {
        out += &format!("binds {{\n{lines}}}\n");
    }
    for c in cards {
        out += &format!(
            "window-rule {{\n    match app-id={} title={}\n    \
             open-focused false\n    open-floating true\n    open-maximized false\n    open-fullscreen false\n    \
             default-floating-position x=0 y=0 relative-to=\"bottom\"\n    \
             focus-ring {{ off; }}\n    border {{ off; }}\n    shadow {{ off; }}\n    \
             draw-border-with-background false\n    geometry-corner-radius 0\n    clip-to-geometry false\n    opacity 1.0\n}}\n",
            quoted(&c.app_id_regex()),
            quoted(&c.title_regex())
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quick_write::hold::parse_combo;
    use crate::quick_write::key_names::{default_names, hold_names, names_in};
    use crate::quick_write::proto::Role;

    fn roles(list: &[(Role, &str)]) -> Roles {
        Roles(
            list.iter()
                .filter_map(|(r, n)| Some((*r, parse_combo(n).unwrap()?)))
                .collect(),
        )
    }

    #[test]
    fn kdl_nodes() {
        let n = parse(
            "a 1 \"two\\\"\\u{41}\" k=\"v\" { b; c x=true; }\n\
             /- gone { d; }\n// gone\n/* gone /* too */ */ e \\\n  5 /-6 7 // end\n\
             r#\"raw\"q\"# (t)8 /-{ x; }\n\"Mod+Q\" repeat=false { close-window; }",
        );
        let names: Vec<&str> = n.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["a", "e", "raw\"q", "Mod+Q"]);
        assert_eq!(n[0].args, ["1", "two\"A"]);
        assert_eq!(n[0].props, [("k".to_owned(), "v".to_owned())]);
        assert_eq!(n[0].children.len(), 2);
        assert_eq!(n[1].args, ["5", "7"]);
        assert_eq!((n[2].args.len(), n[2].children.len()), (1, 0));
        assert_eq!(n[3].line, 7);
        // Nothing hangs or panics.
        for broken in [
            "a {", "}", "a \"", "=", "r#\"", "a \\", "/*", "/-", "\"\\u{", "(x",
        ] {
            parse(broken);
        }
    }

    #[test]
    fn keys_meet_like_in_niri() {
        let meets = |a: &str, b: &str| {
            Key::parse(a, SUPER)
                .unwrap()
                .meets(&Key::parse(b, SUPER).unwrap())
        };
        assert!(meets("Control_R", "Ctrl+control_r"));
        assert!(meets("Ctrl", "Control_R"));
        assert!(meets("Shift+Ctrl", "Ctrl+Shift_R"));
        assert!(!meets("Ctrl+Shift", "Control_R"));
        assert!(!meets("Control_L", "Control_R"));
        assert!(meets("Win+Page_Up", "Mod+Prior"));
        assert!(meets("Mod5+q", "ISO_Level3_Shift+Q"));
        assert!(!meets("Ctrl", "Ctrl+a"));
        assert_eq!(Key::parse("Hyper+a", SUPER), None);
        assert_eq!(Key::parse("Mod+a", ALT), Key::parse("Alt+A", SUPER));
    }

    #[test]
    fn the_users_configuration() {
        let d = std::env::temp_dir().join(format!("wlroots-bridge-niri-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        let ours = d.join("run").join(FILE);
        let main = d.join("config.kdl");
        let write = |f: &str, t: &str| std::fs::write(d.join(f), t).unwrap();
        let read = || UserConf::read(&main, Some(&d), &ours).unwrap();
        assert_eq!(UserConf::read(&main, None, &ours), None);

        write("config.kdl", "binds { Mod+Q { quit; }; }\n");
        assert!(!read().includes_us);
        assert!(read().taken("Control_R").is_none());
        assert!(read().taken("Alt+Tab").is_some(), "the window switcher");

        // Without `optional` niri has no configuration after a restart.
        write("config.kdl", &format!("include {:?}\n", ours));
        assert!(!read().includes_us);
        write("config.kdl", &format!("// {}\n", include_line(&ours)));
        assert!(!read().includes_us, "a comment");
        write("config.kdl", "include \"sub/a.kdl\"\n");
        write("sub/a.kdl", "include \"../b.kdl\"\ninclude \"a.kdl\"\n");
        write(
            "b.kdl",
            &format!(
                "{}\ninput {{ mod-key \"Alt\"; }}\nbinds {{\n  Ctrl {{ release {{ quit; }}; }}\n}}\nrecent-windows {{ binds {{ Mod+Tab {{ next-window; }}; }}; }}\n",
                include_line(&ours)
            ),
        );
        let c = read();
        assert!(c.includes_us);
        assert_eq!(c.taken("Control_R").unwrap().shown, "b.kdl, line 4: Ctrl");
        assert!(c.taken("Alt+Tab").is_some(), "Mod is Alt here");
        assert!(c.taken("Alt+grave").is_none(), "own switcher keys");
        write("config.kdl", "include optional=true \"~/run/niri.kdl\"");
        assert!(read().includes_us);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn hold_keys_by_name() {
        let key = |c: u32, s: &[&str]| (c, s.iter().map(|s| (*s).to_owned()).collect());
        let de = [
            key(92, &["ISO_Level3_Shift"]),
            key(105, &["Control_R", "Control_R"]),
            key(62, &["Shift_R"]),
            key(108, &["ISO_Level3_Shift", "Alt_R"]),
        ];
        let n = names_in(&de);
        assert_eq!(n[&HoldKey::RightControl], [("Control_R", "Ctrl")]);
        assert_eq!(n[&HoldKey::RightOption].len(), 2);
        // Caps Lock as a second AltGr; Right Ctrl as something else.
        let odd = [
            key(66, &["ISO_Level3_Shift"]),
            key(108, &["ISO_Level3_Shift"]),
            key(105, &["Compose"]),
        ];
        let n = names_in(&odd);
        assert!(n[&HoldKey::RightOption].is_empty() && n[&HoldKey::RightControl].is_empty());

        let r = roles(&[
            (Role::Dictate, "right-control"),
            (Role::Talk, "right-control+right-shift"),
        ]);
        let keys: Vec<String> = hold_binds(&r, &default_names())
            .into_iter()
            .map(|b| b.key)
            .collect();
        assert_eq!(
            keys,
            ["Control_R", "Shift_R", "Ctrl+Shift_R", "Shift+Control_R"]
        );
    }

    #[test]
    fn symbols_as_numbers() {
        let names = [
            "0xffe4",
            "0x61",
            "0xfe03",
            "0x1000259",
            "0x6c1",
            "Tab",
            "0x1008ff13",
        ]
        .map(symbol_name);
        let want = [
            "Control_R",
            "a",
            "ISO_Level3_Shift",
            "schwa",
            "Cyrillic_a",
            "Tab",
            "XF86AudioRaiseVolume",
        ];
        assert_eq!(names, want);
        let keymap = vec![(105, vec!["0xffe4".into()]), (38, vec!["0x61".into()])];
        assert_eq!(
            names_in(&keymap)[&HoldKey::RightControl],
            hold_names(HoldKey::RightControl)
        );
        let sym = symbols_in(&keymap);
        let held = Combo::from([HoldKey::RightControl]);
        let b = watch_binds(&held, &default_names(), &sym, &[]);
        assert_eq!(b.len(), 1, "without the hold key itself");
        assert_eq!(b[0].key, "Ctrl+0x61");
        assert_eq!(Key::parse("Ctrl+0x61", SUPER), Key::parse("Ctrl+A", SUPER));
    }

    #[test]
    fn other_keys_during_a_hold() {
        let sym: BTreeSet<String> = ["a", "Control_L", "Control_R", "Escape", "Return", "Shift_R"]
            .map(str::to_owned)
            .into();
        let held = Combo::from([HoldKey::RightControl]);
        let b = watch_binds(&held, &default_names(), &sym, &[SwallowKey::Escape]);
        let of = |k: &str| b.iter().find(|b| b.key == k).map(|b| b.kind.clone());
        assert_eq!(of("Ctrl+a"), Some(Kind::Stray));
        assert_eq!(of("Control_L"), Some(Kind::Stray), "no doubled Ctrl");
        assert_eq!(of("Control_R"), None, "the hold key itself");
        assert_eq!(of("Ctrl+Escape"), Some(Kind::Taken("escape".into(), true)));
        let b = watch_binds(&held, &default_names(), &sym, &[SwallowKey::Return]);
        assert_eq!(b[0].key, "Ctrl+Return");
        assert_eq!(b[0].kind, Kind::Taken("ctrl-return".into(), true));
        // AltGr can be either modifier; a pair has both on.
        let alt = Combo::from([HoldKey::RightOption]);
        let b = watch_binds(&alt, &default_names(), &sym, &[]);
        assert!(b.iter().any(|b| b.key == "Alt+a") && b.iter().any(|b| b.key == "Mod5+a"));
        let two = Combo::from([HoldKey::RightControl, HoldKey::RightShift]);
        let b = watch_binds(&two, &default_names(), &sym, &[]);
        assert!(b.iter().any(|b| b.key == "Ctrl+Shift+a"));
    }

    #[test]
    fn the_file() {
        let hold = Bind {
            key: "Control_R".into(),
            kind: Kind::Hold(105, None),
        };
        let taken = swallow_bind(SwallowKey::Escape);
        let stray = Bind {
            key: "escape".into(),
            kind: Kind::Stray,
        };
        let card = HudMatch {
            app_id: "com.anthropic.Claude".into(),
            title: "Claude Quick write".into(),
        };
        let text = render("/a \"b\"/x", &[&hold, &taken, &stray], &[card]);
        let nodes = parse(&text);
        assert_eq!(nodes.len(), 2);
        let binds = &nodes[0].children;
        assert_eq!(binds.len(), 2, "one per key: {text}");
        let press = &binds[0].children[0].children[0];
        assert_eq!(
            press.args,
            [
                "/a \"b\"/x",
                "quick-write-signal",
                "down",
                "hold",
                "105",
                "-"
            ]
        );
        assert!(
            binds[0]
                .props
                .contains(&("pass-through".into(), "true".into()))
        );
        assert!(
            binds[1]
                .props
                .contains(&("pass-through".into(), "false".into()))
        );
        assert_eq!(nodes[1].children[0].props[0].1, r"^com\.anthropic\.Claude$");
        assert_eq!(parse(&render("x", &[], &[])), []);
    }

    #[test]
    fn a_function_key_is_taken() {
        let keymap: Vec<(u32, Vec<String>)> = [
            (74, "F8"),
            (191, "XF86Tools"),
            (179, "XF86Tools"),
            (37, "Control_L"),
            (54, "c"),
        ]
        .map(|(c, s)| (c, vec![s.to_owned()]))
        .into();
        let names = names_in(&keymap);
        assert_eq!(names[&HoldKey::F(8)], [("F8", "")]);
        assert!(names[&HoldKey::F(13)].is_empty(), "two keys with that name");
        assert_eq!(names[&HoldKey::LeftControl], [("Control_L", "Ctrl")]);
        let binds = hold_binds(&roles(&[(Role::Dictate, "f8")]), &names);
        let held = Combo::from([HoldKey::F(8)]);
        let watch = watch_binds(&held, &names, &symbols_in(&keymap), &[SwallowKey::Escape]);
        let all: Vec<&Bind> = binds.iter().chain(&watch).collect();
        let text = render("/p", &all, &[]);
        let line = |k: &str| {
            let start = format!("{k:?} ");
            text.lines()
                .find(|l| l.trim_start().starts_with(&start))
                .unwrap()
        };
        assert!(line("F8").contains("pass-through=false") && line("F8").contains("release {"));
        assert!(line("c").contains("pass-through=true"), "typing goes on");
        assert!(line("Control_L").contains("stray"));
    }
}
