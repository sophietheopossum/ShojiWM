//! Pointer, touchpad and keyboard from minka-settings.json (MinkaConf), for
//! the input factory in main.rs.
//!
//! Like the display entries, the input config is built as the JSON the
//! TypeScript config handed the compositor, so settings values (the accel
//! profile and scroll method names among them) pass through unchanged and a
//! missing one stays unset.

use serde_json::{Value, json};
use shojiwm_rs::runtime_input::RuntimeInputDeviceConfig;

use super::{js_numbers, settings, truthy};

/// The global device config the settings ask for, as the compositor's JSON.
fn global_json(settings: &Value) -> Value {
    let input = &settings["input"];
    let touchpad = &input["touchpad"];
    let keyboard_settings = &input["keyboard"];
    let mut keyboard = json!({
        "layout": if truthy(&keyboard_settings["layout"]) { keyboard_settings["layout"].clone() } else { json!("us") },
        "options": "caps:ctrl_modifier",
        "repeatRate": 60,
        "repeatDelay": 250,
    });
    if truthy(&keyboard_settings["variant"]) {
        keyboard["variant"] = keyboard_settings["variant"].clone();
    }
    json!({
        "touchpad": {
            "tapToClick": touchpad["tapToClick"],
            "naturalScroll": touchpad["naturalScroll"],
            "scrollMethod": touchpad["scrollMethod"],
            "disableWhileTyping": touchpad["disableWhileTyping"],
            "scrollFactor": touchpad["scrollFactor"],
            "pointerAccel": input["pointerAccel"],
            "accelProfile": input["accelProfile"],
        },
        "pointer": {
            "pointerAccel": input["pointerAccel"],
            "accelProfile": input["accelProfile"],
            "naturalScroll": input["naturalScroll"],
        },
        "keyboard": keyboard,
    })
}

/// The global device config the settings in effect ask for.
pub fn global_input() -> Option<RuntimeInputDeviceConfig> {
    // 8/7/2026 defaults per Sophie: adaptive accel at +0.4 (the old flat 0.0
    // was "acceleration too low") and natural scroll off everywhere.
    match serde_json::from_value(js_numbers(settings::with_current(global_json))) {
        Ok(global) => Some(global),
        Err(error) => {
            tracing::warn!("minka-settings: ignoring the input settings: {error}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_become_the_global_input_config() {
        let settings = json!({ "input": {
            "pointerAccel": 0.4, "accelProfile": "adaptive", "naturalScroll": false,
            "touchpad": {
                "naturalScroll": true, "tapToClick": true, "scrollMethod": "twoFinger",
                "scrollFactor": 1, "disableWhileTyping": false
            },
            "keyboard": { "layout": "gb", "variant": "" }
        }});
        let global: RuntimeInputDeviceConfig =
            serde_json::from_value(js_numbers(global_json(&settings)))
                .expect("valid input settings");
        let keyboard = global.keyboard.expect("keyboard");
        assert_eq!(keyboard.layout.as_deref(), Some("gb"));
        assert_eq!(keyboard.variant, None);
        assert_eq!(keyboard.options.as_deref(), Some("caps:ctrl_modifier"));
        assert_eq!(
            (keyboard.repeat_rate, keyboard.repeat_delay),
            (Some(60), Some(250))
        );
        let touchpad = global.touchpad.expect("touchpad");
        assert_eq!(touchpad.natural_scroll, Some(true));
        assert_eq!(touchpad.pointer_accel, Some(0.4));

        // A settings file from before the keyboard section still loads.
        let old: RuntimeInputDeviceConfig =
            serde_json::from_value(js_numbers(global_json(&json!({ "input": {} }))))
                .expect("defaults");
        assert_eq!(
            old.keyboard.expect("keyboard").layout.as_deref(),
            Some("us")
        );
    }
}
