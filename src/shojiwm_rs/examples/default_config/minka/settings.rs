//! `~/.config/minka-settings.json`, owned by MinkaConf, and its `settings.*`
//! IPC.
//!
//! Read at runtime from the path MinkaConf and MinkaShell always use. Boot
//! reads it once; `settings.apply` over IPC swaps the whole object at runtime
//! and the input and output factories re-run, with no restart. A missing or
//! unparseable file falls back to defaults, so a fresh machine boots before
//! MinkaConf has ever written anything.
//!
//! The settings stay a JSON value: MinkaConf owns the whole file, and keys
//! this config never reads (`shell.*`, `minkaconf.*`) must come back from
//! `settings.get` untouched.
//!
//! A display change on trial (`tentative`) is held beside the settings, not
//! in them: the output factory draws its displays ([`with_displays`]) until
//! it is kept, which makes them the settings' own, or undone. `settings.get`
//! never shows it.

use std::{cell::RefCell, path::PathBuf};

use serde_json::{Value, json};
use shojiwm_rs::ipc::IpcServer;

/// Config-schema revision handshake. Bump whenever the settings schema or the
/// factories consuming it change, so MinkaConf can tell the running session
/// predates the edit instead of silently half-applying. History: 1 = input +
/// display scale; 2 = full display schema (position/mode/enabled/mirror/hdr);
/// 3 = cursor theme + size; 4 = display subpixel layout; 5 =
/// workspaces.enabled (virtual desktops on/off); 6 = `outputs.get` and
/// `displays.try`/`keep`/`undo` (a display change on trial, undone unless
/// kept, and undone when the client that asked goes away).
const MINKA_CONFIG_REVISION: u32 = 6;

thread_local! {
    static ACTIVE: RefCell<Option<Value>> = const { RefCell::new(None) };
    /// The `displays` of a change on trial, drawn instead of the settings'
    /// own while it is pending.
    static TRIAL: RefCell<Option<Value>> = const { RefCell::new(None) };
    #[cfg(test)]
    static TEST_PATH: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// What `minka.revision` answers.
pub fn revision() -> u32 {
    MINKA_CONFIG_REVISION
}

fn settings_path() -> PathBuf {
    #[cfg(test)]
    if let Some(path) = TEST_PATH.with(|path| path.borrow().clone()) {
        return path;
    }
    let home = std::env::var_os("HOME").unwrap_or_default();
    PathBuf::from(home).join(".config/minka-settings.json")
}

/// Tests read a file of their own, never Sophie's settings: a missing one
/// gives the defaults. Call on the thread that starts the config, before it
/// starts; the next read loads from `path`.
#[cfg(test)]
pub fn read_from_for_tests(path: PathBuf) {
    TEST_PATH.with(|test| *test.borrow_mut() = Some(path));
    ACTIVE.with(|active| *active.borrow_mut() = None);
    TRIAL.with(|trial| *trial.borrow_mut() = None);
}

/// 8/7/2026 defaults per Sophie: adaptive accel, natural scroll off.
fn defaults() -> Value {
    json!({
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
    })
}

fn load() -> Value {
    let path = settings_path();
    let parsed = std::fs::read_to_string(&path)
        .map_err(|error| error.to_string())
        .and_then(|text| serde_json::from_str(&text).map_err(|error| error.to_string()));
    match parsed {
        Ok(settings) => settings,
        Err(error) => {
            tracing::warn!(
                "minka-settings: using defaults (cannot read {}: {error})",
                path.display()
            );
            defaults()
        }
    }
}

/// Run `f` on the settings in effect. Factories must read them when they run
/// rather than keep them: `settings.apply` replaces the whole object.
pub fn with_current<R>(f: impl FnOnce(&Value) -> R) -> R {
    ACTIVE.with(|active| f(active.borrow_mut().get_or_insert_with(load)))
}

/// Run `f` on the displays in effect: those of the change on trial while one
/// is pending, else the settings' `displays` (null when the settings are not
/// an object, or have none).
pub fn with_displays<R>(f: impl FnOnce(&Value) -> R) -> R {
    TRIAL.with(|trial| match &*trial.borrow() {
        Some(displays) => f(displays),
        None => with_current(|settings| f(&settings["displays"])),
    })
}

/// Put `displays` on trial, in place of any trial before it. The caller
/// re-runs the output factory.
pub fn begin_trial(displays: Value) {
    TRIAL.with(|trial| *trial.borrow_mut() = Some(displays));
}

/// End the trial, if there is one. `keep` makes its displays the settings'
/// own (settings that are not an object become `{"displays": ...}`: indexing
/// an array to set a key would panic, and no factory reads an array's keys);
/// otherwise they are dropped and the settings' displays are back in effect.
/// Either way the caller decides whether the output factory re-runs.
pub fn end_trial(keep: bool) {
    let Some(displays) = TRIAL.with(|trial| trial.borrow_mut().take()) else {
        return;
    };
    if keep {
        ACTIVE.with(|active| {
            let mut active = active.borrow_mut();
            match active.get_or_insert_with(load) {
                Value::Object(settings) => {
                    settings.insert("displays".to_owned(), displays);
                }
                other => *other = json!({ "displays": displays }),
            }
        });
    }
}

/// Only an explicit `false` turns virtual desktops off; MinkaShell reads the
/// same key to hide its desktop pills.
pub fn workspaces_enabled() -> bool {
    with_current(|settings| settings["workspaces"]["enabled"] != Value::Bool(false))
}

/// MinkaConf's side of the IPC socket. `on_apply` runs after every
/// `settings.apply` swap and re-runs whatever consumes the settings; its
/// argument says whether virtual desktops flipped on or off.
pub fn serve_settings(server: &IpcServer, on_apply: impl Fn(bool) + 'static) {
    server.handle("minka.revision", |_| {
        Ok(json!({ "revision": MINKA_CONFIG_REVISION }))
    });

    // Effective user settings, for MinkaConf to display. A display change on
    // trial is not among them.
    server.handle("settings.get", |_| Ok(with_current(Value::clone)));

    // Live-apply from MinkaConf: swap the active settings and re-run the
    // input and output factories. Takes effect immediately. A display change
    // on trial stays in effect, and these settings' displays are what undoing
    // it goes back to.
    server.handle("settings.apply", move |params| {
        // `typeof params === "object"` in the TypeScript config, which takes
        // arrays too and refuses null.
        if !(params.is_object() || params.is_array()) {
            return Ok(json!({ "ok": false, "error": "expected a settings object" }));
        }
        let desktops_were_enabled = workspaces_enabled();
        ACTIVE.with(|active| *active.borrow_mut() = Some(params.clone()));
        // MinkaConf sends the whole file on every edit: act only on a change.
        on_apply(workspaces_enabled() != desktops_were_enabled);
        Ok(json!({ "ok": true }))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `settings` in effect on this thread. The path is one that does not
    /// exist, so nothing here can read Sophie's file.
    fn applied(settings: Value) {
        read_from_for_tests(
            std::env::temp_dir().join("minka-settings-unit-test-never-written.json"),
        );
        ACTIVE.with(|active| *active.borrow_mut() = Some(settings));
    }

    fn displays() -> Value {
        with_displays(Value::clone)
    }

    #[test]
    fn a_trial_is_drawn_until_it_ends_and_settings_never_show_it() {
        applied(json!({ "displays": { "DP-1": { "scale": 1.0 } }, "shell": { "x": 1 } }));
        assert_eq!(displays(), json!({ "DP-1": { "scale": 1.0 } }));

        begin_trial(json!({ "DP-1": { "scale": 1.5 } }));
        assert_eq!(displays(), json!({ "DP-1": { "scale": 1.5 } }));
        assert_eq!(
            with_current(|s| s["displays"].clone()),
            json!({ "DP-1": { "scale": 1.0 } })
        );

        // Undone: the settings' displays again, the settings unchanged.
        end_trial(false);
        assert_eq!(displays(), json!({ "DP-1": { "scale": 1.0 } }));
        assert_eq!(
            with_current(Value::clone),
            json!({ "displays": { "DP-1": { "scale": 1.0 } }, "shell": { "x": 1 } })
        );

        // Kept: the settings' own, and the other keys untouched.
        begin_trial(json!({ "DP-1": { "scale": 2.0 } }));
        end_trial(true);
        assert_eq!(
            with_current(Value::clone),
            json!({ "displays": { "DP-1": { "scale": 2.0 } }, "shell": { "x": 1 } })
        );
        assert_eq!(displays(), json!({ "DP-1": { "scale": 2.0 } }));

        // Nothing pending: either end is a no-op.
        end_trial(true);
        end_trial(false);
        assert_eq!(displays(), json!({ "DP-1": { "scale": 2.0 } }));
    }

    #[test]
    fn keeping_on_settings_that_are_not_an_object() {
        for settings in [Value::Null, json!([1, 2]), json!("text")] {
            applied(settings.clone());
            assert_eq!(displays(), Value::Null, "{settings}");
            begin_trial(json!({ "DP-1": { "enabled": false } }));
            end_trial(true);
            assert_eq!(
                with_current(Value::clone),
                json!({ "displays": { "DP-1": { "enabled": false } } }),
                "{settings}"
            );
        }
    }

    #[test]
    fn an_apply_during_a_trial_is_what_undoing_goes_back_to() {
        applied(json!({ "displays": { "DP-1": { "scale": 1.0 } } }));
        begin_trial(json!({ "DP-1": { "scale": 1.5 } }));
        // settings.apply swaps ACTIVE as the handler does.
        ACTIVE.with(|active| {
            *active.borrow_mut() = Some(json!({ "displays": { "DP-1": { "scale": 1.25 } } }))
        });
        assert_eq!(displays(), json!({ "DP-1": { "scale": 1.5 } }));
        end_trial(false);
        assert_eq!(displays(), json!({ "DP-1": { "scale": 1.25 } }));
    }

    #[test]
    fn reading_for_tests_drops_a_trial() {
        applied(json!({ "displays": {} }));
        begin_trial(json!({ "DP-1": { "scale": 1.5 } }));
        applied(json!({ "displays": {} }));
        assert_eq!(displays(), json!({}));
    }

    #[test]
    fn the_revision_is_six() {
        assert_eq!(revision(), 6);
    }
}
