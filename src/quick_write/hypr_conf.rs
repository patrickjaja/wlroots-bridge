//! Requests for Hyprland with an `hyprland.conf`, measured on 0.56.2. The
//! binds are those of the Lua configuration (see [`super::hypr`]), added with
//! `keyword`; what differs:
//!
//! - A bind has no object to switch or remove, only `unbind` by modifier mask
//!   and key, compared as text. Ours differ from every user bind in one of the
//!   two, and only binds that Hyprland lists under our name are removed.
//! - A bind runs a dispatcher, not a function: the other keys are bound by this
//!   process when a hold key goes down (250 binds, 5 ms). A key that follows
//!   within 1 ms is missed; from 2 ms on none was.
//! - A window rule has a name, which must not contain a space, and is switched
//!   with its `enable` field.
//!
//! `keyword` leaves the list of configuration errors alone.

use std::collections::BTreeSet;

use anyhow::{Result, bail};

use super::backend::HudMatch;
use super::hold::RightKey;
use super::hypr::{
    MODS, Names, SWALLOW_KEYS, UserBind, held_names, odd_spelling, swallow_key, tag_bits, tag_mask,
};
use super::proto::SwallowKey;

/// Text that means nothing special in a request or a configuration value
/// (Hyprland counts brackets when it splits a batch).
fn plain(s: &str) -> bool {
    !s.contains([',', ';', '#', '$', '{', '}', '[', ']', '\n'])
}

fn mask_names(mask: u32) -> String {
    let on: Vec<&str> = MODS
        .iter()
        .enumerate()
        .filter(|(i, _)| mask >> i & 1 == 1)
        .map(|(_, m)| *m)
        .collect();
    on.join(" ")
}

/// Several commands in as few requests as possible; nothing happens within
/// one. Hyprland takes a pause in what it reads for the end of the request, and
/// the kernel passes on 32 KiB at a time.
pub fn batches(cmds: &[String]) -> Vec<String> {
    const MAX: usize = 16 << 10;
    let mut out: Vec<String> = Vec::new();
    for c in cmds {
        match out.last_mut() {
            Some(b) if b.len() + c.len() < MAX => {
                b.push(';');
                b.push_str(c);
            }
            _ => out.push(format!("[[BATCH]]{c}")),
        }
    }
    out
}

/// The first answer of a batch that is not `ok`.
pub fn batch_error(reply: &str) -> Option<&str> {
    let mut lines = reply.lines().map(str::trim).filter(|l| !l.is_empty());
    match lines.clone().count() {
        0 => Some("no answer"),
        _ => lines.find(|l| *l != "ok"),
    }
}

/// Which of one process's binds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    /// Hold keys and other keys: by key code or mouse button.
    Holds,
    /// By key name.
    Swallow,
    All,
}

/// Remove the binds that are listed under `marker`.
pub fn unbind(binds: &[UserBind], marker: &str, part: Part) -> Vec<String> {
    let by_code = |b: &UserBind| b.key.starts_with("code:") || b.key.starts_with("mouse:");
    let mine: BTreeSet<(u32, &str)> = binds
        .iter()
        .filter(|b| b.description == marker && !b.key.is_empty())
        .filter(|b| part == Part::All || by_code(b) == (part == Part::Holds))
        .map(|b| (b.mask, b.key.as_str()))
        .collect();
    mine.into_iter()
        .map(|(mask, key)| format!("keyword unbind {}, {key}", mask_names(mask)))
        .collect()
}

fn tag(n: &Names) -> String {
    tag_mask(n.slot).replace(" + ", " ").trim_end().to_owned()
}

/// Can a bind name this keyboard? The list is separated by spaces, and `!` in
/// front turns it around.
pub fn can_name(device: &str) -> bool {
    plain(device) && !device.contains(' ') && !device.starts_with('!')
}

/// Flag letter and value for the keyboards; the test-only form has none.
fn scope(devices: Option<&BTreeSet<String>>) -> Result<(&'static str, String)> {
    let Some(devices) = devices else {
        return Ok(("", String::new()));
    };
    let names: Vec<&str> = devices
        .iter()
        .map(String::as_str)
        .filter(|d| can_name(d))
        .collect();
    if names.is_empty() {
        bail!("no keyboard has a name that hyprland.conf can hold");
    }
    Ok(("k", format!("{}, ", names.join(" "))))
}

// Flag letters: n non-consuming, d description, i ignore modifiers,
// t transparent, p not stopped by an inhibitor, u in every submap, k keyboards,
// r release, l also on a locked session.

/// The hold keys, press and release.
pub fn holds(
    n: &Names,
    keys: &BTreeSet<RightKey>,
    devices: Option<&BTreeSet<String>>,
) -> Result<Vec<String>> {
    let (k, dev) = scope(devices)?;
    let (tag, marker) = (tag(n), n.marker());
    let one = |key: &RightKey| {
        let code = key.code();
        [("", "down"), ("lr", "up")].map(|(flags, what)| {
            format!(
                "keyword bind{flags}nditpu{k} {tag}, code:{code}, {dev}{marker}, event, {marker} {what} {code}"
            )
        })
    };
    Ok(keys.iter().flat_map(one).collect())
}

/// Every other key and mouse button.
pub fn strays(
    n: &Names,
    keys: &BTreeSet<RightKey>,
    devices: Option<&BTreeSet<String>>,
) -> Result<Vec<String>> {
    let (k, dev) = scope(devices)?;
    let (tag, marker) = (tag(n), n.marker());
    let codes = (9..=255)
        .filter(|c| keys.iter().all(|key| u32::from(key.code()) != *c))
        .map(|c| {
            format!("keyword bindnditpu{k} {tag}, code:{c}, {dev}{marker}, event, {marker} stray")
        });
    let buttons = (272..=276)
        .map(|b| format!("keyword bindnditpu {tag}, mouse:{b}, {marker}, event, {marker} stray"));
    Ok(codes.chain(buttons).collect())
}

/// The keys to take; `release`: report releases, of all of them.
pub fn swallow(n: &Names, keys: &BTreeSet<SwallowKey>, release: bool) -> Vec<String> {
    let marker = n.marker();
    let mut out: Vec<String> = keys
        .iter()
        .map(|key| {
            let (name, ctrl) = swallow_key(*key);
            format!(
                "keyword binddpu {}, {}, {marker}, event, {marker} sd {}",
                if ctrl { "CTRL" } else { "" },
                odd_spelling(name, n.slot),
                key.vk()
            )
        })
        .collect();
    if release {
        let names: BTreeSet<&str> = SWALLOW_KEYS.iter().map(|k| swallow_key(*k).0).collect();
        out.extend(names.into_iter().map(|name| {
            format!(
                "keyword bindrnditpu {}, {name}, {marker}, event, {marker} su {name}",
                tag(n)
            )
        }));
    }
    out
}

/// The taken keys while a hold key is down: with whatever modifiers.
pub fn held(n: &Names, keys: &BTreeSet<SwallowKey>) -> Vec<String> {
    let marker = n.marker();
    held_names(keys)
        .into_iter()
        .map(|name| {
            format!(
                "keyword bindidpu {}, {}, {marker}, event, {marker} sh {name}",
                tag(n),
                odd_spelling(name, n.slot)
            )
        })
        .collect()
}

/// Requests that remove those of [`held`] that are there.
pub fn unbind_held(binds: &[UserBind], n: &Names) -> Vec<String> {
    let all = held_names(&SWALLOW_KEYS.into_iter().collect());
    let odd: BTreeSet<String> = all.iter().map(|k| odd_spelling(k, n.slot)).collect();
    let marker = n.marker();
    let there: BTreeSet<&str> = binds
        .iter()
        .filter(|b| b.description == marker && b.mask == tag_bits(n.slot))
        .map(|b| b.key.as_str())
        .filter(|k| odd.contains(*k))
        .collect();
    there
        .into_iter()
        .map(|k| format!("keyword unbind {}, {k}", tag(n)))
        .collect()
}

/// `windowrule[...]:` of the HUD's placement or, `passive`, `no_focus` rule.
fn rule(hud: &HudMatch, passive: bool) -> String {
    let id: String = hud
        .app_id
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                char::from(b).to_string()
            } else {
                // Two app ids never share a name.
                format!("_{b:02x}")
            }
        })
        .collect();
    let passive = if passive { "-passive" } else { "" };
    format!("keyword windowrule[claude-quick-write{passive}-{id}]:")
}

/// The HUD's rules, switched on.
pub fn rules(hud: &HudMatch) -> Result<Vec<String>> {
    if !plain(&hud.app_id) || !plain(&hud.title) {
        bail!("the card's name cannot be written in hyprland.conf");
    }
    let mut out = Vec::new();
    for (passive, effects) in [
        (
            false,
            &[
                "float on",
                "pin on",
                "no_initial_focus on",
                "no_follow_mouse on",
                "border_size 0",
                "rounding 0",
                "no_shadow on",
                "no_blur on",
                "no_dim on",
                "no_anim on",
                "opacity 1.0 override 1.0 override",
                "move (monitor_w-window_w)/2 monitor_h-window_h",
            ][..],
        ),
        (true, &["no_focus on"][..]),
    ] {
        let rule = rule(hud, passive);
        // Off until it is complete: half a match means more windows.
        out.push(format!("{rule}enable false"));
        out.push(format!("{rule}match:class {}", hud.app_id_regex()));
        out.push(format!("{rule}match:title {}", hud.title_regex()));
        out.extend(effects.iter().map(|e| format!("{rule}{e}")));
        out.push(format!("{rule}enable true"));
    }
    Ok(out)
}

pub fn rule_enabled(hud: &HudMatch, passive: bool, on: bool) -> String {
    format!("{}enable {on}", rule(hud, passive))
}

#[cfg(test)]
mod tests {
    use super::super::hypr::parse_binds;
    use super::*;

    fn names() -> Names {
        Names { pid: 77, slot: 1 }
    }

    #[test]
    fn hold_and_stray_binds() {
        let keys = BTreeSet::from([RightKey::Control]);
        let devs = BTreeSet::from([
            "kbd-a".into(),
            "kbd-b".into(),
            "od,d".into(),
            "kbd[2]".into(),
        ]);
        assert_eq!(
            holds(&names(), &keys, Some(&devs)).unwrap(),
            [
                "keyword bindnditpuk SHIFT CTRL ALT MOD2 MOD3 SUPER MOD5, code:105, kbd-a kbd-b, claude-qw-77, event, claude-qw-77 down 105",
                "keyword bindlrnditpuk SHIFT CTRL ALT MOD2 MOD3 SUPER MOD5, code:105, kbd-a kbd-b, claude-qw-77, event, claude-qw-77 up 105",
            ]
        );
        assert!(
            holds(&names(), &keys, Some(&BTreeSet::from(["a;b".into()]))).is_err(),
            "without a list the bind would mean every keyboard"
        );
        let all = strays(&names(), &keys, None).unwrap();
        assert_eq!(all.len(), 246 + 5);
        assert!(!all.iter().any(|c| c.contains("code:105")));
        assert!(all[0].starts_with("keyword bindnditpu SHIFT"));
    }

    #[test]
    fn swallow_binds() {
        let keys = BTreeSet::from([SwallowKey::CtrlReturn]);
        let on = swallow(&names(), &keys, true);
        assert_eq!(on.len(), 1 + 5);
        assert!(on[0].starts_with("keyword binddpu CTRL, "), "{}", on[0]);
        assert!(!on[0].contains(", Return,"), "never the user's spelling");
        assert!(on[0].ends_with("event, claude-qw-77 sd ctrl-return"));
        assert_eq!(swallow(&names(), &keys, false).len(), 1);
    }

    #[test]
    fn only_our_binds_are_removed() {
        // `hyprctl binds` on 0.56.2 with a hyprland.conf.
        let one = |mask: u32, key: &str, code: u32, name: &str| {
            format!(
                "bindnd\n\tmodmask: {mask}\n\tsubmap: \n\tkey: {key}\n\tkeycode: {code}\n\tcatchall: false\n\tdescription: {name}\n\tdispatcher: event\n\targ: x\n\n"
            )
        };
        let text = [
            one(253, "", 105, "claude-qw-77"),
            one(253, "", 105, "claude-qw-77"),
            one(253, "mouse:272", 0, "claude-qw-77"),
            one(4, "rEturn", 0, "claude-qw-77"),
            one(255, "", 105, "claude-qw-7"),
            one(0, "", 105, "mine"),
            one(0, "Escape", 0, ""),
        ]
        .concat();
        let binds = parse_binds(&text);
        assert_eq!(binds[5].key, "code:105");
        assert_eq!(
            unbind(&binds, "claude-qw-77", Part::All),
            [
                "keyword unbind CTRL, rEturn",
                "keyword unbind SHIFT CTRL ALT MOD2 MOD3 SUPER MOD5, code:105",
                "keyword unbind SHIFT CTRL ALT MOD2 MOD3 SUPER MOD5, mouse:272",
            ]
        );
        assert_eq!(unbind(&binds, "claude-qw-77", Part::Holds).len(), 2);
        assert_eq!(unbind(&binds, "claude-qw-77", Part::Swallow).len(), 1);
    }

    fn rule_enabled_of(app_id: &str) -> String {
        let hud = HudMatch {
            app_id: app_id.into(),
            title: String::new(),
        };
        rule_enabled(&hud, false, true)
    }

    #[test]
    fn rule_requests() {
        let mut hud = HudMatch {
            app_id: "com.anthropic.Claude".into(),
            title: "Claude Quick write".into(),
        };
        let r = rules(&hud).unwrap();
        // `keyword` ends the name at a space.
        let name = "keyword windowrule[claude-quick-write-com_2eanthropic_2eClaude]:";
        assert_eq!(r[0], format!("{name}enable false"));
        assert_eq!(r[1], format!(r"{name}match:class ^com\.anthropic\.Claude$"));
        assert_eq!(r[2], format!("{name}match:title ^Claude Quick write$"));
        assert_eq!(*r.last().unwrap(), rule_enabled(&hud, true, true));
        hud.app_id = "com-anthropic.Claude".into();
        assert_ne!(
            rule_enabled(&hud, false, true),
            rule_enabled_of("com.anthropic.Claude")
        );
        hud.title = "a;b".into();
        assert!(rules(&hud).is_err());
    }

    #[test]
    fn batch_answers() {
        assert_eq!(batches(&["a".into(), "b".into()]), ["[[BATCH]]a;b"]);
        assert!(batches(&[]).is_empty());
        let many = vec!["x".repeat(100); 400];
        let all = batches(&many);
        assert!(all.iter().all(|b| b.len() <= 16 << 10));
        let n: usize = all.iter().map(|b| b.split(';').count()).sum();
        assert_eq!((all.len(), n), (3, 400));
        assert_eq!(batch_error("ok\n\n\nok\n\n\n"), None);
        assert_eq!(batch_error("ok\n\n\nbad thing\n\n\nok"), Some("bad thing"));
        assert_eq!(batch_error(""), Some("no answer"));
    }
}
