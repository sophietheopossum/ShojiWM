//! What the compositor's config and MinkaDE's apps must agree on, in one
//! file: where the settings file is, the revision the two shake hands on,
//! the defaults, and the rules both sides apply to the same settings.
//!
//! Two crates build this file: the config, as `minka::shared`, and MinkaDE's
//! `minka-settings` crate, which names it by path (`minka-settings/src/
//! lib.rs`), the way `shojiwm_minka` builds the config's main.rs. Nothing is
//! copied, so a rule changed here is changed for the compositor, MinkaConf,
//! MinkaShell and the rest in the same build.
//!
//! For that it uses std and serde_json only: nothing of the config's own
//! (no `crate` or `super` path), no shojiwm_rs and no logging. It holds
//! constants and functions of their arguments. Reading the environment, the
//! file and the settings in effect stays with the callers, and so does
//! saying what was ignored.
//!
//! The config does not call all of it: what only the apps use is marked
//! `allow(dead_code)`, with the app named.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// Config-schema revision handshake. Bump whenever the settings schema or the
/// factories consuming it change, so MinkaConf can tell the running session
/// predates the edit instead of silently half-applying. MinkaConf is built
/// with this number (its `ipc::REVISION` is this constant). History: 1 =
/// input + display scale; 2 = full display schema
/// (position/mode/enabled/mirror/hdr); 3 = cursor theme + size; 4 = display
/// subpixel layout; 5 = workspaces.enabled (virtual desktops on/off); 6 =
/// `outputs.get` and `displays.try`/`keep`/`undo` (a display change on trial,
/// undone unless kept, and undone when the client that asked goes away).
pub const MINKA_CONFIG_REVISION: u32 = 6;

/// The settings file, from the home directory. Only `HOME` says where it is:
/// `XDG_CONFIG_HOME` is not looked at.
pub const SETTINGS_FILE: &str = ".config/minka-settings.json";

/// The settings file of the home directory `home`. What a missing or empty
/// `HOME` means is the caller's to say: the compositor reads the file under
/// the directory it runs in, and the apps have no file then.
pub fn settings_path(home: &Path) -> PathBuf {
    home.join(SETTINGS_FILE)
}

/// A default, of the kind of value its key holds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fallback {
    Number(f64),
    Bool(bool),
    Text(&'static str),
}

impl Fallback {
    /// The value. A whole number below 2^53 in size has no fraction (`1`,
    /// never `1.0`), which is how `json!` writes one and how MinkaConf's
    /// store keeps one (its `tidy`).
    pub fn value(self) -> Value {
        match self {
            Fallback::Number(n) if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 => {
                Value::from(n as i64)
            }
            Fallback::Number(n) => Value::from(n),
            Fallback::Bool(on) => Value::Bool(on),
            Fallback::Text(text) => Value::from(text),
        }
    }

    /// Whether `value` is of this default's kind: a number, true or false,
    /// or text. MinkaConf's, for what it takes from a session's settings
    /// when it seeds a file.
    #[allow(dead_code)]
    pub fn same_kind(self, value: &Value) -> bool {
        match self {
            Fallback::Number(_) => value.is_number(),
            Fallback::Bool(_) => value.is_boolean(),
            Fallback::Text(_) => value.is_string(),
        }
    }
}

/// The input settings' defaults, each under its dotted key, in the order
/// [`defaults`] writes them. 8/7/2026 defaults per Sophie: adaptive accel,
/// natural scroll off. They are also what MinkaConf's rows show for a key
/// the settings lack and what it seeds a new file with (its `defaults.rs`).
pub const INPUT_DEFAULTS: [(&str, Fallback); 10] = [
    ("input.pointerAccel", Fallback::Number(0.4)),
    ("input.accelProfile", Fallback::Text("adaptive")),
    ("input.naturalScroll", Fallback::Bool(false)),
    ("input.touchpad.naturalScroll", Fallback::Bool(false)),
    ("input.touchpad.tapToClick", Fallback::Bool(true)),
    ("input.touchpad.scrollMethod", Fallback::Text("twoFinger")),
    ("input.touchpad.scrollFactor", Fallback::Number(1.0)),
    ("input.touchpad.disableWhileTyping", Fallback::Bool(false)),
    ("input.keyboard.layout", Fallback::Text("us")),
    ("input.keyboard.variant", Fallback::Text("")),
];

/// The settings the compositor runs with when it cannot read the file:
/// [`INPUT_DEFAULTS`] and no displays. A file it does read is taken as it
/// is, with nothing filled in from here.
pub fn defaults() -> Value {
    let mut settings = Value::Null;
    for (key, fallback) in INPUT_DEFAULTS {
        // Indexing a null with a key makes it an object, so each part of
        // the key is made on the way to its value.
        let mut node = &mut settings;
        for part in key.split('.') {
            node = &mut node[part];
        }
        *node = fallback.value();
    }
    settings["displays"] = json!({});
    settings
}

/// Whether virtual desktops are on: only an explicit `false` at
/// `workspaces.enabled` turns them off. The compositor's rule, MinkaShell's
/// for its desktop pills and MinkaConf's for its switch. Settings that are
/// not an object have them on.
pub fn workspaces_enabled(settings: &Value) -> bool {
    settings["workspaces"]["enabled"] != Value::Bool(false)
}

/// Lid-closed docked mode: while this output is connected, the built-in
/// panels are off whatever the settings say. MinkaConf's displays page says
/// the same of a session too old to tell it (`outputs.get`'s `docked`).
pub const DOCK: &str = "HDMI-A-1";
pub const DOCKED_PANELS: [&str; 2] = ["eDP-1", "eDP-2"];

/// The cursor of a session whose settings name none, and MinkaConf's default
/// for `cursor.theme` and `cursor.size`. Adwaita: Bibata-Modern-Ice, the
/// fallback until 29/11/2026, is not installed.
pub const CURSOR_THEME: &str = "Adwaita";
pub const CURSOR_SIZE: u32 = 24;

/// The theme a `cursor.theme` names: text that is not blank once trimmed,
/// trimmed. Anything else names none.
pub fn named_theme(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|theme| !theme.is_empty())
}

/// A theme the compositor takes: one that is named ([`named_theme`]) and has
/// no NUL in it, which no environment can hold. The config asks for any
/// named theme and the compositor's cursor controller ignores one with a NUL
/// with a warning (`CursorController::configure` in shojiwm_rs), so this is
/// the two together: what MinkaConf works out the session's cursor with.
#[allow(dead_code)]
pub fn usable_theme(value: &Value) -> Option<&str> {
    named_theme(value).filter(|theme| !theme.contains('\0'))
}

/// The size the compositor takes from a `cursor.size`: [`CURSOR_SIZE`] for
/// one that is null or missing, a whole number from 1 to 512 as itself, and
/// none for anything else. A hand edit can leave any JSON there, so this
/// checks the number before it becomes a u32.
pub fn cursor_size(value: &Value) -> Option<u32> {
    match value {
        Value::Null => Some(CURSOR_SIZE),
        size => size
            .as_f64()
            .filter(|size| size.fract() == 0.0 && (1.0..=512.0).contains(size))
            .map(|size| size as u32),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_names_both_sides_use() {
        assert_eq!(MINKA_CONFIG_REVISION, 6);
        assert_eq!(DOCK, "HDMI-A-1");
        assert_eq!(DOCKED_PANELS, ["eDP-1", "eDP-2"]);
        assert_eq!((CURSOR_THEME, CURSOR_SIZE), ("Adwaita", 24));
    }

    #[test]
    fn the_settings_file_is_under_the_home_it_is_given() {
        assert_eq!(
            settings_path(Path::new("/home/someone")),
            PathBuf::from("/home/someone/.config/minka-settings.json")
        );
        assert_eq!(
            settings_path(Path::new("/home/someone/")),
            PathBuf::from("/home/someone/.config/minka-settings.json")
        );
        // With no home it is under the directory the caller runs in, which
        // is where the compositor then looks.
        assert_eq!(
            settings_path(Path::new("")),
            PathBuf::from(".config/minka-settings.json")
        );
    }

    /// The object the config's `defaults()` wrote as a `json!` of its own
    /// until 4/12/2026: the table makes the same one, number for number.
    #[test]
    fn the_defaults_are_the_object_the_config_had() {
        let had = json!({
            "input": {
                "pointerAccel": 0.4,
                "accelProfile": "adaptive",
                "naturalScroll": false,
                "touchpad": {
                    "naturalScroll": false,
                    "tapToClick": true,
                    "scrollMethod": "twoFinger",
                    "scrollFactor": 1,
                    "disableWhileTyping": false,
                },
                "keyboard": {
                    "layout": "us",
                    "variant": "",
                },
            },
            "displays": {},
        });
        let defaults = defaults();
        assert_eq!(defaults, had);
        // As text too: the same keys in the same order, and `1`, not `1.0`.
        assert_eq!(defaults.to_string(), had.to_string());
        assert!(defaults["input"]["touchpad"]["scrollFactor"].is_u64());
        assert!(defaults["input"]["pointerAccel"].is_f64());
        // No key twice, and none that is also on the way to another, which
        // would make `defaults` index a value that is not an object.
        for (i, (key, _)) in INPUT_DEFAULTS.iter().enumerate() {
            for (other, _) in &INPUT_DEFAULTS[i + 1..] {
                assert_ne!(key, other);
                assert!(!other.starts_with(&format!("{key}.")), "{key} {other}");
                assert!(!key.starts_with(&format!("{other}.")), "{key} {other}");
            }
        }
    }

    #[test]
    fn a_default_is_a_value_of_its_kind() {
        assert_eq!(Fallback::Number(0.4).value(), json!(0.4));
        assert_eq!(Fallback::Bool(true).value(), json!(true));
        assert_eq!(Fallback::Text("us").value(), json!("us"));
        assert_eq!(Fallback::Text("").value(), json!(""));
        // A whole number is written without a fraction, minus zero as zero.
        for (number, text) in [
            (1.0, "1"),
            (24.0, "24"),
            (-3.0, "-3"),
            (-0.0, "0"),
            (0.0, "0"),
        ] {
            let value = Fallback::Number(number).value();
            assert!(value.is_i64() || value.is_u64(), "{number}");
            assert_eq!(value.to_string(), text);
        }
        // One of 2^53 or more stays the float it is, and a fraction stays.
        assert!(Fallback::Number(9_007_199_254_740_992.0).value().is_f64());
        assert_eq!(Fallback::Number(-0.35).value().to_string(), "-0.35");
        // What is not a number at all is null, as serde_json has it.
        assert_eq!(Fallback::Number(f64::NAN).value(), Value::Null);
        assert_eq!(Fallback::Number(f64::INFINITY).value(), Value::Null);

        let (number, on, text) = (
            Fallback::Number(0.4),
            Fallback::Bool(true),
            Fallback::Text("us"),
        );
        for (value, kinds) in [
            (json!(1), [true, false, false]),
            (json!(-0.35), [true, false, false]),
            (json!(false), [false, true, false]),
            (json!(""), [false, false, true]),
            (json!("0.4"), [false, false, true]),
            (Value::Null, [false, false, false]),
            (json!([1]), [false, false, false]),
            (json!({}), [false, false, false]),
        ] {
            assert_eq!(
                [
                    number.same_kind(&value),
                    on.same_kind(&value),
                    text.same_kind(&value)
                ],
                kinds,
                "{value}"
            );
        }
    }

    #[test]
    fn only_false_turns_virtual_desktops_off() {
        assert!(!workspaces_enabled(
            &json!({ "workspaces": { "enabled": false } })
        ));
        for on in [
            json!({ "workspaces": { "enabled": true } }),
            // Missing, at either level.
            json!({}),
            json!({ "workspaces": {} }),
            // Null, and what is neither true nor false: 0 and "false" are
            // not false.
            json!({ "workspaces": { "enabled": null } }),
            json!({ "workspaces": { "enabled": 0 } }),
            json!({ "workspaces": { "enabled": "false" } }),
            json!({ "workspaces": { "enabled": [] } }),
            json!({ "workspaces": null }),
            json!({ "workspaces": false }),
            json!({ "workspaces": [false] }),
            // Settings that are not an object.
            Value::Null,
            json!(false),
            json!([{ "workspaces": { "enabled": false } }]),
            json!("text"),
        ] {
            assert!(workspaces_enabled(&on), "{on}");
        }
    }

    #[test]
    fn a_theme_is_named_by_text_that_is_not_blank() {
        for (value, named, usable) in [
            (json!("Adwaita"), Some("Adwaita"), Some("Adwaita")),
            (
                json!("  Bibata-Modern-Ice\n"),
                Some("Bibata-Modern-Ice"),
                Some("Bibata-Modern-Ice"),
            ),
            // Named, and not one the compositor takes.
            (json!("a\0b"), Some("a\0b"), None),
            (json!(""), None, None),
            (json!(" \t"), None, None),
            (Value::Null, None, None),
            (json!(24), None, None),
            (json!(true), None, None),
            (json!(["Adwaita"]), None, None),
            (json!({ "theme": "Adwaita" }), None, None),
        ] {
            assert_eq!(named_theme(&value), named, "{value}");
            assert_eq!(usable_theme(&value), usable, "{value}");
        }
    }

    #[test]
    fn a_cursor_size_is_a_whole_number_from_1_to_512_and_24_when_there_is_none() {
        for (value, size) in [
            (Value::Null, Some(24)),
            (json!(1), Some(1)),
            (json!(24), Some(24)),
            (json!(32.0), Some(32)),
            (json!(512), Some(512)),
            (json!(0), None),
            (json!(513), None),
            (json!(-24), None),
            (json!(24.5), None),
            (json!(1e300), None),
            (json!("24"), None),
            (json!(true), None),
            (json!([24]), None),
            (json!({}), None),
        ] {
            assert_eq!(cursor_size(&value), size, "{value}");
        }
    }
}
