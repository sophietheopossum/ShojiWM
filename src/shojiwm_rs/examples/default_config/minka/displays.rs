//! Output layout, fully user-managed through MinkaConf (minka-settings.json):
//! scale, explicit position, mode, enable/disable, mirroring, the HDR opt-in
//! (HDR only engages when the sink's EDID advertises PQ) and the subpixel
//! layout. Connectors with no entry get KDE-parity defaults: best mode, auto
//! position, scale 1.0.
//!
//! Each output's entry is built as JSON, the shape the TypeScript config
//! handed the compositor, then parsed into `RuntimeOutputConfig`. So an unset
//! key stays absent (the compositor then falls back to EDID and its own
//! constants rather than to 0), and a key the compositor build does not know
//! (`hdr`, on a build without the HDR pipeline) is ignored instead of failing
//! to compile.
//!
//! `outputs.get` (MinkaConf's displays page, revision 6) is the outputs as
//! the compositor reports them, with what this config asked of each and the
//! compositor's own link maths for every mode.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};
use shojiwm_rs::{
    config::RuntimeOutputConfig,
    ipc::IpcServer,
    prelude::*,
    ssd::{HdmiLinkSnapshot, OutputTransformSnapshot, WaylandOutputSnapshot},
};

// Lid-closed docked mode: while `DOCK` is connected, the built-in panels
// (`DOCKED_PANELS`) are off whatever the settings say. The names are
// `shared`'s, where MinkaConf's displays page reads them too.
use super::{
    js_numbers, settings,
    shared::{DOCK, DOCKED_PANELS},
    tentative::Tentative,
    truthy,
};

const OUTPUT_SUBPIXELS: [&str; 6] = [
    "unknown",
    "none",
    "horizontal-rgb",
    "horizontal-bgr",
    "vertical-rgb",
    "vertical-bgr",
];

/// The compositor parses the layout strictly, and one unrecognised value
/// would fail the whole entry rather than just this key. MinkaConf only
/// writes valid names, so this guards hand edits: drop the value and say so.
fn subpixel_setting(name: &str, value: &Value) -> Option<Value> {
    match value {
        Value::Null => None,
        Value::String(layout) if OUTPUT_SUBPIXELS.contains(&layout.as_str()) => Some(value.clone()),
        other => {
            tracing::warn!("minka-settings: ignoring unknown subpixel layout for {name}: {other}");
            None
        }
    }
}

/// The settings' names for the display's real luminances, and the
/// compositor's names for them inside `hdr`.
const HDR_LUMINANCES: [(&str, &str); 2] = [
    ("hdrMaxLuminance", "maxLuminance"),
    ("hdrMinLuminance", "minLuminance"),
];

/// The compositor's `hdr` for a settings entry: the switch alone, or, when
/// the entry states a luminance, the compositor's options object with the
/// switch as `enabled`. A luminance that is unset is left out: the
/// compositor falls back to EDID, then to its own constants, so an absent
/// key must stay absent rather than become 0. One that is not a number is
/// dropped, because it would fail the whole entry rather than just this key.
///
/// Until 30/11/2026 the luminances were written beside `hdr`, under the
/// settings' names, where the compositor has read nothing since it moved
/// them into `hdr` (bca93f67, 10/10/2026).
fn hdr_setting(name: &str, entry: &Value) -> Value {
    let enabled = entry["hdr"] == Value::Bool(true);
    let mut options = Map::new();
    for (setting, key) in HDR_LUMINANCES {
        match &entry[setting] {
            Value::Null => {}
            luminance @ Value::Number(_) => {
                options.insert(key.to_owned(), luminance.clone());
            }
            other => {
                tracing::warn!("minka-settings: ignoring {setting} for {name}: {other}");
            }
        }
    }
    if options.is_empty() {
        return json!(enabled);
    }
    options.insert("enabled".to_owned(), json!(enabled));
    Value::Object(options)
}

fn display_entry(name: &str, entry: &Value) -> Value {
    if entry["enabled"] == Value::Bool(false) {
        return json!({ "mode": "disabled" });
    }
    if truthy(&entry["mirror"]) {
        let mut draft = json!({ "mode": "mirror", "source": entry["mirror"] });
        if let Some(subpixel) = subpixel_setting(name, &entry["subpixel"]) {
            draft["subpixel"] = subpixel;
        }
        return draft;
    }
    let resolution = match &entry["resolution"] {
        Value::Null => json!("best"),
        resolution => resolution.clone(),
    };
    let position = match &entry["position"] {
        Value::Object(position) => json!({ "x": position.get("x"), "y": position.get("y") }),
        _ => json!("auto"),
    };
    let scale = match &entry["scale"] {
        Value::Null => json!(1.0),
        scale => scale.clone(),
    };
    let mut draft = json!({
        "mode": "extend",
        "resolution": resolution,
        "position": position,
        "scale": scale,
        "hdr": hdr_setting(name, entry),
    });
    // Left out when unset: the compositor keeps the layout the kernel
    // reported.
    if let Some(subpixel) = subpixel_setting(name, &entry["subpixel"]) {
        draft["subpixel"] = subpixel;
    }
    draft
}

/// Whether the compositor can find a mode of `output` for `resolution`:
/// "best", or a size one of its listed modes has. A listed size at a rate
/// no mode has is found too, at the nearest rate (shojiwm_lib
/// state.rs:4054-4059). The numbers are compared as f64: the drafts are
/// built before `js_numbers`, so a hand-written `3840.0` is still a float.
fn resolution_is_listed(resolution: &Value, output: &WaylandOutputSnapshot) -> bool {
    match resolution {
        Value::String(text) => text == "best",
        Value::Object(size) => {
            let side = |key: &str| size.get(key).and_then(Value::as_f64);
            let (Some(width), Some(height)) = (side("width"), side("height")) else {
                return false;
            };
            output
                .available_modes
                .iter()
                .any(|mode| f64::from(mode.width) == width && f64::from(mode.height) == height)
        }
        _ => false,
    }
}

/// The display configuration for `context`, as JSON drafts, from the
/// settings' `displays` (or those of a change on trial).
fn display_drafts(displays: &Value, context: &OutputContext) -> BTreeMap<String, Value> {
    let mut names: Vec<String> = displays
        .as_object()
        .map(|displays| displays.keys().cloned().collect())
        .unwrap_or_default();
    for output in &context.connected {
        if !names.contains(&output.name) {
            names.push(output.name.clone());
        }
    }

    let mut drafts: BTreeMap<String, Value> = names
        .into_iter()
        .map(|name| {
            let draft = display_entry(&name, &displays[name.as_str()]);
            (name, draft)
        })
        .collect();

    // Lid-closed docked mode: the external monitor replaces the built-ins.
    if context.connected.iter().any(|output| output.name == DOCK) {
        for panel in DOCKED_PANELS {
            drafts.insert(panel.to_owned(), json!({ "mode": "disabled" }));
        }
    }

    // A saved resolution the output does not list becomes "best". Settings
    // are kept by connector name, so another display on that connector, or
    // the same one through a receiver with a shorter list, meets a size
    // saved for the first. The compositor finds no mode for such a size (or
    // for a string other than "best") and keeps the mode the output runs
    // (shojiwm_lib state.rs:4045-4061, :4160): after a change on trial that
    // is the mode on trial, so undoing back to these settings left it on
    // screen (30/11/2026, found by reading). "best" is what the tty backend
    // already falls back to for an unlisted size when the output connects
    // (backend/tty.rs:15319-15354), by the ranking the runtime "best" has.
    // Left alone: a name that is not connected, an output that lists no
    // modes (nested, or not yet reported), and mirror and disabled drafts,
    // which carry no resolution.
    for output in &context.connected {
        if output.available_modes.is_empty() {
            continue;
        }
        let Some(draft) = drafts.get_mut(&output.name) else {
            continue;
        };
        if draft["mode"] == "extend" && !resolution_is_listed(&draft["resolution"], output) {
            tracing::warn!(
                "minka-settings: {} lists no mode for the saved resolution {}: using the best",
                output.name,
                draft["resolution"]
            );
            draft["resolution"] = json!("best");
        }
    }

    // Keep the live layout's bounding box anchored at (0,0), like xrandr
    // does. X11 toolkits reading RandR through the Xwayland bridge assume the
    // screen starts at the top-left monitor corner (GTK clips menu workareas
    // against it). MinkaConf normalizes the arrangement it saves, but only
    // across the displays connected at the time, so a disconnect (the TV
    // owning the top-left corner, say) can leave the rest with a floating
    // origin. Translating every output by the same delta keeps the
    // arrangement; "auto" positions are left to the compositor.
    //
    // This works on the drafts, which own copies of the positions: the
    // settings themselves are never touched. Mutating them (10/9/2026, the
    // TypeScript config) rewrote the saved layout in memory on every unplug,
    // and the TV came back on top of both panels.
    let connected: Vec<&str> = context
        .connected
        .iter()
        .map(|output| output.name.as_str())
        .collect();
    let positioned: Vec<String> = drafts
        .iter()
        .filter(|(name, draft)| {
            draft["mode"] == "extend"
                && connected.contains(&name.as_str())
                && draft["position"].is_object()
        })
        .map(|(name, _)| name.clone())
        .collect();
    let coordinate = |name: &String, axis: &str| drafts[name]["position"][axis].as_f64();
    let min = |axis: &str| {
        positioned
            .iter()
            .filter_map(|name| coordinate(name, axis))
            .fold(None, |min: Option<f64>, value| {
                Some(min.map_or(value, |min| min.min(value)))
            })
    };
    if let (Some(min_x), Some(min_y)) = (min("x"), min("y"))
        && (min_x != 0.0 || min_y != 0.0)
    {
        for name in &positioned {
            let position = &mut drafts.get_mut(name).expect("listed above")["position"];
            for (axis, delta) in [("x", min_x), ("y", min_y)] {
                if let Some(value) = position[axis].as_f64() {
                    position[axis] = json!(value - delta);
                }
            }
        }
    }
    drafts
}

/// What the compositor is handed for `displays` on `context`, and the drafts
/// it is not, as "<name>: <error>". A draft that does not parse is left out,
/// and the compositor keeps that output's previous entry.
pub(crate) fn output_configs(
    displays: &Value,
    context: &OutputContext,
) -> (BTreeMap<String, Option<RuntimeOutputConfig>>, Vec<String>) {
    let mut ignored = Vec::new();
    let configs = display_drafts(displays, context)
        .into_iter()
        .filter_map(|(name, draft)| {
            match serde_json::from_value::<RuntimeOutputConfig>(js_numbers(draft)) {
                Ok(config) => Some((name, Some(config))),
                Err(error) => {
                    ignored.push(format!("{name}: {error}"));
                    None
                }
            }
        })
        .collect();
    (configs, ignored)
}

/// The context the compositor hands the output factory
/// (`reconfigure_outputs`, shojiwm_rs compositor.rs:1185-1204).
pub(crate) fn current_context() -> OutputContext {
    let current = COMPOSITOR.output.state().get_untracked();
    OutputContext {
        connected: current.values().cloned().collect(),
        current,
    }
}

pub fn configure_displays() {
    COMPOSITOR.output.configure(|context| {
        let (configs, ignored) =
            settings::with_displays(|displays| output_configs(displays, context));
        for entry in ignored {
            tracing::warn!("minka-settings: ignoring the display entry for {entry}");
        }
        configs
    });
}

/// `HdmiLinkCapability::mode_fits` (shojiwm_lib color/drm_metadata.rs:370-387)
/// from what the output snapshot keeps of the link (shojiwm_lib
/// state.rs:3952-3960), in f32 as there. The snapshot has no FRL rate code,
/// but its `standard` is "HDMI 2.1" exactly when that code is above 0, which
/// is when the compositor takes the FRL branch, and that branch reads only
/// the bandwidth the snapshot holds. A config cannot call the compositor's
/// own (shojiwm_rs does not export `shojiwm_lib::color`); a test holds this
/// copy to it.
pub(crate) fn mode_fits(link: &HdmiLinkSnapshot, clock_khz: u32, bpc: u32) -> Option<bool> {
    if link.standard == "HDMI 2.1" {
        let needed_gbps = clock_khz as f32 / 1_000_000.0 * (bpc * 3) as f32;
        return link
            .max_bandwidth_gbps
            .map(|available| needed_gbps <= available);
    }
    link.max_tmds_khz
        .map(|max| clock_khz.saturating_mul(bpc) / 8 <= max)
}

/// Whether `output`'s link carries a mode of `clock_khz` at `bpc`: None with
/// no clock, no HDMI link, or a link that states no limit.
fn fits(output: &WaylandOutputSnapshot, clock_khz: Option<u32>, bpc: u32) -> Option<bool> {
    mode_fits(output.hdmi.as_ref()?, clock_khz?, bpc)
}

/// The mode an output runs, as its list of modes has it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RunningMode {
    /// Physical, as `availableModes`.
    pub width: i32,
    pub height: i32,
    pub refresh_rate: f64,
    /// None when the modes it can be disagree on the clock.
    pub clock_khz: Option<u32>,
    /// Their common answer, None when they disagree.
    pub fits8: Option<bool>,
    pub fits10: Option<bool>,
}

/// The listed modes `output` can be running: those of its resolution's size
/// (turned back for a rotation by 90 or 270, since `resolution` is in the
/// output's turned orientation and `availableModes` are not, shojiwm_lib
/// state.rs:3914-3917) and the same refresh, to the bit (both are
/// `mode.refresh as f64 / 1000.0` of one smithay mode). The snapshot's own
/// `resolution.clockKhz` is always null (state.rs:3918-3926). Two can match:
/// 1920x1080i60 (74250 kHz) has 1080p60's size and millihertz. None when no
/// listed mode matches: an output with no modes listed, or no resolution. A
/// nested or winit output lists its current mode without a clock
/// (state.rs:3903-3912), so it matches, with a null clock and null fits.
///
/// This is the mode the compositor recorded for the output, which it does
/// whether or not the modeset worked (it drops `apply_tty_output_mode`'s
/// result and then sets the current mode, state.rs:4291-4303): a failed
/// modeset cannot be seen here, nor anywhere else from a config.
pub(crate) fn running_mode(output: &WaylandOutputSnapshot) -> Option<RunningMode> {
    let now = output.resolution?;
    let turned = matches!(
        output.transform,
        OutputTransformSnapshot::Rotate90
            | OutputTransformSnapshot::Rotate270
            | OutputTransformSnapshot::Flipped90
            | OutputTransformSnapshot::Flipped270
    );
    let (width, height) = if turned {
        (now.height, now.width)
    } else {
        (now.width, now.height)
    };
    let matches: Vec<_> = output
        .available_modes
        .iter()
        .filter(|mode| {
            mode.width == width && mode.height == height && mode.refresh_rate == now.refresh_rate
        })
        .collect();
    if matches.is_empty() {
        return None;
    }
    // The one value every match has, else None.
    fn common<T: PartialEq + Copy>(values: impl Iterator<Item = T>) -> Option<T> {
        let mut values = values.peekable();
        let first = *values.peek()?;
        values.all(|value| value == first).then_some(first)
    }
    Some(RunningMode {
        width,
        height,
        refresh_rate: now.refresh_rate,
        clock_khz: common(matches.iter().map(|mode| mode.clock_khz)).flatten(),
        fits8: common(matches.iter().map(|mode| fits(output, mode.clock_khz, 8))).flatten(),
        fits10: common(matches.iter().map(|mode| fits(output, mode.clock_khz, 10))).flatten(),
    })
}

/// `outputs.get`'s `outputs` and `docked`, from the outputs the compositor
/// reports and the drafts this config hands it for them. Each output is
/// what `debug.geometry` gives, with:
/// - `fits8`/`fits10` on every mode: [`mode_fits`] at 8 and 10 bits per
///   component (10 is what PQ needs), null when unknown;
/// - `runningMode`: [`running_mode`], or null;
/// - `configured`: "extend", "mirror" or "disabled", what the draft asks;
/// - `mirrorOf`: a mirror's source. A mirror reports `enabled: false`,
///   since `enabled` is "configured to extend" (state.rs:3999-4001);
/// - `forcedOff`: "docked" for a panel the dock rule turns off;
/// - `keptOn`: true for the output the compositor keeps extended when no
///   output is (the first by name, state.rs:4141-4149); it too reports
///   `enabled: false`.
pub(crate) fn outputs_view(
    current: &BTreeMap<String, WaylandOutputSnapshot>,
    drafts: &BTreeMap<String, Value>,
) -> Value {
    let docked = current.contains_key(DOCK);
    let draft_mode = |name: &str| drafts.get(name).and_then(|draft| draft["mode"].as_str());
    let kept_on = current
        .keys()
        .all(|name| draft_mode(name) != Some("extend"))
        .then(|| current.keys().next())
        .flatten();
    let mut outputs = Map::new();
    for (name, output) in current {
        let Ok(Value::Object(mut entry)) = serde_json::to_value(output) else {
            continue;
        };
        if let Some(Value::Array(modes)) = entry.get_mut("availableModes") {
            for (mode, listed) in modes.iter_mut().zip(&output.available_modes) {
                mode["fits8"] = json!(fits(output, listed.clock_khz, 8));
                mode["fits10"] = json!(fits(output, listed.clock_khz, 10));
            }
        }
        let running = running_mode(output).map(|mode| {
            json!({
                "width": mode.width,
                "height": mode.height,
                "refreshRate": mode.refresh_rate,
                "clockKhz": mode.clock_khz,
                "fits8": mode.fits8,
                "fits10": mode.fits10,
            })
        });
        let configured =
            draft_mode(name).filter(|mode| ["extend", "mirror", "disabled"].contains(mode));
        let mirror_of = (configured == Some("mirror"))
            .then(|| drafts.get(name.as_str())?["source"].as_str())
            .flatten();
        entry.insert("runningMode".to_owned(), json!(running));
        entry.insert("configured".to_owned(), json!(configured));
        entry.insert("mirrorOf".to_owned(), json!(mirror_of));
        entry.insert(
            "forcedOff".to_owned(),
            json!((docked && DOCKED_PANELS.contains(&name.as_str())).then_some("docked")),
        );
        entry.insert("keptOn".to_owned(), json!(kept_on == Some(name)));
        outputs.insert(name.clone(), Value::Object(entry));
    }
    json!({
        "outputs": outputs,
        "docked": docked.then(|| json!({ "by": DOCK, "off": DOCKED_PANELS })),
    })
}

/// `outputs.get`: [`outputs_view`] for the outputs connected now and the
/// displays in effect (a change on trial included), with the revision and
/// the change on trial, if any (`tentative`).
pub fn serve_outputs(server: &IpcServer, tentative: &Tentative) {
    let tentative = tentative.clone();
    server.handle_with_client("outputs.get", move |_, client| {
        let context = current_context();
        let drafts = settings::with_displays(|displays| display_drafts(displays, &context));
        let mut reply = outputs_view(&context.current, &drafts);
        reply["revision"] = json!(settings::revision());
        reply["tentative"] = tentative.status(client.id());
        Ok(Some(js_numbers(reply)))
    });
}

#[cfg(test)]
mod tests {
    use shojiwm_rs::ssd::OutputModeSnapshot;

    use super::*;

    fn context(names: &[&str]) -> OutputContext {
        let connected: Vec<WaylandOutputSnapshot> = names
            .iter()
            .map(|name| crate::tests::output(name, 0))
            .collect();
        OutputContext {
            current: connected
                .iter()
                .map(|output| (output.name.clone(), output.clone()))
                .collect(),
            connected,
        }
    }

    #[test]
    fn positions_are_anchored_on_copies() {
        let settings = json!({ "displays": {
            "eDP-1": { "position": { "x": 192, "y": 1080 }, "scale": 1.25 },
            "DP-1": { "position": { "x": 0, "y": 1944 } },
            "HDMI-A-3": { "position": { "x": 0, "y": 0 }, "hdr": true, "hdrMaxLuminance": 600 },
        }});
        // The TV unplugged: only the two panels re-anchor to (0,0).
        let drafts = display_drafts(&settings["displays"], &context(&["eDP-1", "DP-1"]));
        assert_eq!(drafts["eDP-1"]["position"], json!({ "x": 192.0, "y": 0.0 }));
        assert_eq!(drafts["DP-1"]["position"], json!({ "x": 0.0, "y": 864.0 }));
        // The TV's own entry, and the settings, are untouched.
        assert_eq!(drafts["HDMI-A-3"]["position"], json!({ "x": 0, "y": 0 }));
        assert_eq!(
            settings["displays"]["eDP-1"]["position"],
            json!({ "x": 192, "y": 1080 })
        );
        assert_eq!(
            drafts["HDMI-A-3"]["hdr"],
            json!({ "enabled": true, "maxLuminance": 600 })
        );
        assert_eq!(drafts["eDP-1"]["hdr"], json!(false));

        let config: RuntimeOutputConfig =
            serde_json::from_value(js_numbers(drafts["eDP-1"].clone())).expect("a valid entry");
        assert_eq!(config.scale, Some(1.25));
    }

    /// The luminances reach the compositor inside `hdr`, the only place it
    /// reads them, under its own names.
    #[test]
    fn luminances_are_handed_over_inside_hdr() {
        let displays = json!({
            "HDMI-A-3": { "hdr": true, "hdrMaxLuminance": 600.0, "hdrMinLuminance": 0.05 },
            "DP-1": { "hdrMaxLuminance": 420 },
            "DP-2": { "hdr": true, "hdrMaxLuminance": "bright", "hdrMinLuminance": 0.5 },
            "eDP-1": { "hdr": true },
            "DP-3": { "hdr": 1 },
        });
        let outputs = context(&["HDMI-A-3", "DP-1", "DP-2", "eDP-1", "DP-3"]);
        let (configs, ignored) = output_configs(&displays, &outputs);
        assert_eq!(ignored, Vec::<String>::new());
        let hdr = |name: &str| {
            let config = configs[name].as_ref().expect("an entry");
            config.hdr.clone().expect("an extended output states hdr")
        };
        let luminances = |name: &str| {
            let hdr = hdr(name);
            let options = hdr.options();
            (
                hdr.enabled(),
                options.and_then(|options| options.max_luminance),
                options.and_then(|options| options.min_luminance),
            )
        };
        assert_eq!(
            luminances("HDMI-A-3"),
            (true, Some(600.0_f32), Some(0.05_f32))
        );
        // Stated for an output with HDR off: handed over, and it stays SDR.
        assert_eq!(luminances("DP-1"), (false, Some(420.0_f32), None));
        // Not a number: dropped by itself, and the rest of the entry stands.
        assert_eq!(luminances("DP-2"), (true, None, Some(0.5_f32)));
        // None stated: the switch alone.
        assert_eq!(luminances("eDP-1"), (true, None, None));
        assert!(hdr("eDP-1").options().is_none());
        // Only `true` is on.
        assert_eq!(luminances("DP-3"), (false, None, None));

        // Nothing stays beside `hdr`, where the compositor reads nothing.
        let drafts = display_drafts(&displays, &outputs);
        for name in ["HDMI-A-3", "DP-1", "DP-2", "eDP-1", "DP-3"] {
            for (setting, _) in HDR_LUMINANCES {
                assert!(drafts[name].get(setting).is_none(), "{name} {setting}");
            }
        }
        assert_eq!(drafts["eDP-1"]["hdr"], json!(true));
        assert_eq!(
            drafts["DP-1"]["hdr"],
            json!({ "enabled": false, "maxLuminance": 420 })
        );
    }

    #[test]
    fn docking_disables_the_panels_and_bad_subpixels_are_dropped() {
        let settings = json!({ "displays": {
            "eDP-1": { "subpixel": "diagonal" },
            "DP-1": { "mirror": "eDP-1", "subpixel": "horizontal-bgr" },
            "DP-2": { "enabled": false },
        }});
        let drafts = display_drafts(&settings["displays"], &context(&["eDP-1", "HDMI-A-1"]));
        assert_eq!(drafts["eDP-1"], json!({ "mode": "disabled" }));
        assert_eq!(drafts["eDP-2"], json!({ "mode": "disabled" }));
        assert_eq!(drafts["DP-2"], json!({ "mode": "disabled" }));
        assert_eq!(
            drafts["DP-1"],
            json!({ "mode": "mirror", "source": "eDP-1", "subpixel": "horizontal-bgr" })
        );
        assert_eq!(drafts["HDMI-A-1"]["resolution"], json!("best"));
        assert_eq!(drafts["HDMI-A-1"]["position"], json!("auto"));
        assert!(drafts["HDMI-A-1"].get("subpixel").is_none());
    }

    #[test]
    fn unparsable_drafts_are_left_out_and_named() {
        let displays = json!({
            "DP-1": { "scale": "big" },
            "eDP-1": { "scale": 1.25 },
        });
        let (configs, ignored) = output_configs(&displays, &context(&["eDP-1", "DP-1"]));
        assert_eq!(configs.keys().collect::<Vec<_>>(), ["eDP-1"]);
        assert_eq!(ignored.len(), 1, "{ignored:?}");
        assert!(ignored[0].starts_with("DP-1: "), "{ignored:?}");
    }

    /// A saved resolution the output does not list is handed over as "best",
    /// so the compositor has a mode to go back to when a change on trial is
    /// undone (it keeps the running mode for a size it cannot find,
    /// shojiwm_lib state.rs:4045-4061, :4160); what it can find a mode for
    /// is handed over as saved.
    #[test]
    fn a_saved_resolution_the_output_does_not_list_becomes_best() {
        use shojiwm_lib::config::RuntimeDisplayModePreference;

        let outputs = |list: Vec<WaylandOutputSnapshot>| OutputContext {
            current: list
                .iter()
                .map(|output| (output.name.clone(), output.clone()))
                .collect(),
            connected: list,
        };
        // The TV lists 3840x2160 at 60 and 30, and 1920x1080 at 60.
        let on_tv = |resolution: &Value| {
            let displays = json!({ "HDMI-A-3": { "resolution": resolution } });
            display_drafts(&displays, &outputs(vec![tv()]))["HDMI-A-3"]["resolution"].clone()
        };
        // A size it does not list, a string other than "best", and what is
        // no resolution at all.
        for unlisted in [
            json!({ "width": 2560, "height": 1440, "refreshRate": 60 }),
            json!({ "width": 3840, "height": 1080, "refreshRate": 60 }),
            json!("native"),
            json!({ "width": 3840 }),
            json!(2160),
        ] {
            assert_eq!(on_tv(&unlisted), json!("best"), "{unlisted}");
        }
        // A listed size: at a rate no mode has (the compositor takes the
        // nearest), written as floats, and with no rate; and "best".
        for listed in [
            json!({ "width": 3840, "height": 2160, "refreshRate": 59.94 }),
            json!({ "width": 1920.0, "height": 1080.0, "refreshRate": 60.0 }),
            json!({ "width": 1920, "height": 1080 }),
            json!("best"),
        ] {
            assert_eq!(on_tv(&listed), listed, "{listed}");
        }

        // An output that lists no modes and a name that is not connected
        // keep what is saved; a mirror carries no resolution.
        let unlisted = json!({ "width": 2560, "height": 1440, "refreshRate": 60 });
        let displays = json!({
            "HDMI-A-3": { "resolution": unlisted, "mirror": "DP-1" },
            "DP-1": { "resolution": unlisted },
            "DP-9": { "resolution": unlisted },
        });
        let context = outputs(vec![tv(), crate::tests::output("DP-1", 0)]);
        let drafts = display_drafts(&displays, &context);
        assert_eq!(drafts["DP-1"]["resolution"], unlisted);
        assert_eq!(drafts["DP-9"]["resolution"], unlisted);
        assert_eq!(
            drafts["HDMI-A-3"],
            json!({ "mode": "mirror", "source": "DP-1" })
        );

        // What the compositor is handed for the unlisted size parses, and
        // asks for the best mode.
        let displays = json!({ "HDMI-A-3": { "resolution": unlisted } });
        let (configs, ignored) = output_configs(&displays, &outputs(vec![tv()]));
        assert_eq!(ignored, Vec::<String>::new());
        assert_eq!(
            configs["HDMI-A-3"]
                .as_ref()
                .and_then(|config| config.resolution.clone()),
            Some(RuntimeDisplayModePreference::Best("best".to_owned()))
        );
    }

    /// The compositor's `mode_fits`, as that test build can call it: the
    /// example's tests may name shojiwm_lib (a dependency of shojiwm_rs),
    /// and shojiwm_minka, which builds this file without its tests, never
    /// compiles this.
    #[test]
    fn mode_fits_is_the_compositors() {
        use shojiwm_lib::color::drm_metadata::HdmiLinkCapability;

        let mut compared = 0;
        let frl_rates = [
            None,
            Some(0),
            Some(1),
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            Some(6),
            Some(7),
        ];
        for max_frl_rate in frl_rates {
            for max_tmds_khz in [
                None,
                Some(165_000),
                Some(297_000),
                Some(340_000),
                Some(600_000),
            ] {
                let link = HdmiLinkCapability {
                    max_tmds_khz,
                    max_frl_rate,
                };
                // As the compositor builds the snapshot (state.rs:3956-3960).
                let snapshot = HdmiLinkSnapshot {
                    standard: link.standard(),
                    max_tmds_khz: link.max_tmds_khz,
                    max_bandwidth_gbps: link.max_bandwidth_gbps(),
                };
                let clocks = [
                    25_175,
                    74_250,
                    148_500,
                    297_000,
                    594_000,
                    742_500,
                    1_188_000,
                    1_425_600,
                    u32::MAX / 10,
                ];
                for clock in clocks {
                    for bpc in [6, 8, 10, 12, 16] {
                        assert_eq!(
                            mode_fits(&snapshot, clock, bpc),
                            link.mode_fits(clock, bpc),
                            "{link:?} at {clock} kHz, {bpc} bpc"
                        );
                        compared += 1;
                    }
                }
            }
        }
        assert_eq!(compared, 9 * 5 * 9 * 5);
        // Her TV (HDMI 2.0, 600000 kHz): 4K60 fits at 8 bits, not at 10.
        let tv = HdmiLinkSnapshot {
            standard: "HDMI 2.0",
            max_tmds_khz: Some(600_000),
            max_bandwidth_gbps: Some(18.0),
        };
        assert_eq!(mode_fits(&tv, 594_000, 8), Some(true));
        assert_eq!(mode_fits(&tv, 594_000, 10), Some(false));
        // Exactly at the ceiling fits.
        assert_eq!(mode_fits(&tv, 600_000, 8), Some(true));
    }

    fn mode(
        width: i32,
        height: i32,
        refresh_rate: f64,
        clock_khz: Option<u32>,
    ) -> OutputModeSnapshot {
        OutputModeSnapshot {
            width,
            height,
            refresh_rate,
            clock_khz,
        }
    }

    /// Her TV, HDMI-A-3 at 4K60, by what the snapshot holds.
    fn tv() -> WaylandOutputSnapshot {
        let mut tv = crate::tests::output("HDMI-A-3", 0);
        tv.resolution = Some(mode(3840, 2160, 60.0, None));
        tv.available_modes = vec![
            mode(3840, 2160, 60.0, Some(594_000)),
            mode(3840, 2160, 30.0, Some(297_000)),
            mode(1920, 1080, 60.0, Some(148_500)),
            mode(1920, 1080, 60.0, Some(74_250)),
        ];
        tv.hdmi = Some(HdmiLinkSnapshot {
            standard: "HDMI 2.0",
            max_tmds_khz: Some(600_000),
            max_bandwidth_gbps: Some(18.0),
        });
        tv
    }

    #[test]
    fn the_running_mode_comes_with_its_clock() {
        let tv = tv();
        assert_eq!(
            running_mode(&tv),
            Some(RunningMode {
                width: 3840,
                height: 2160,
                refresh_rate: 60.0,
                clock_khz: Some(594_000),
                fits8: Some(true),
                fits10: Some(false),
            })
        );

        // Turned by 90: the resolution is turned, the list is not.
        let mut turned = tv.clone();
        turned.transform = OutputTransformSnapshot::Rotate90;
        turned.resolution = Some(mode(2160, 3840, 60.0, None));
        assert_eq!(
            running_mode(&turned).map(|m| (m.width, m.height, m.clock_khz)),
            Some((3840, 2160, Some(594_000)))
        );
        // Not turned back for 180.
        turned.transform = OutputTransformSnapshot::Rotate180;
        assert_eq!(running_mode(&turned), None);

        // 1080p60 and 1080i60: the clock is not known, the fits agree.
        let mut twins = tv.clone();
        twins.resolution = Some(mode(1920, 1080, 60.0, None));
        let running = running_mode(&twins).expect("two modes match");
        assert_eq!(running.clock_khz, None);
        assert_eq!((running.fits8, running.fits10), (Some(true), Some(true)));

        // Twins whose fits differ: neither is known.
        let mut narrow = twins.clone();
        narrow.hdmi = Some(HdmiLinkSnapshot {
            standard: "HDMI 1.4",
            max_tmds_khz: Some(165_000),
            max_bandwidth_gbps: Some(4.95),
        });
        let running = running_mode(&narrow).expect("two modes match");
        // 148500 fits 165000 at 8 bits and 74250 does too; at 10 bits
        // 185625 does not and 92812 does.
        assert_eq!((running.fits8, running.fits10), (Some(true), None));

        // A refresh rate no mode has, or no resolution: none.
        let mut odd = tv.clone();
        odd.resolution = Some(mode(3840, 2160, 59.94, None));
        assert_eq!(running_mode(&odd), None);
        odd.resolution = None;
        assert_eq!(running_mode(&odd), None);
        // No link: the clock, no fits.
        let mut plain = tv.clone();
        plain.hdmi = None;
        let running = running_mode(&plain).expect("one mode matches");
        assert_eq!(
            (running.clock_khz, running.fits8, running.fits10),
            (Some(594_000), None, None)
        );
    }

    #[test]
    fn outputs_are_described_as_configured() {
        let mut current: BTreeMap<String, WaylandOutputSnapshot> =
            ["DP-1", "eDP-1", "eDP-2", "HDMI-A-1"]
                .into_iter()
                .map(|name| (name.to_owned(), crate::tests::output(name, 0)))
                .collect();
        current.insert("HDMI-A-3".to_owned(), tv());
        let displays = json!({
            "DP-1": { "mirror": "HDMI-A-3" },
            "HDMI-A-1": { "enabled": false },
        });
        let context = OutputContext {
            connected: current.values().cloned().collect(),
            current: current.clone(),
        };
        let view = outputs_view(&current, &display_drafts(&displays, &context));
        let outputs = &view["outputs"];
        assert_eq!(
            view["docked"],
            json!({ "by": "HDMI-A-1", "off": ["eDP-1", "eDP-2"] })
        );
        for panel in ["eDP-1", "eDP-2"] {
            assert_eq!(outputs[panel]["forcedOff"], json!("docked"), "{panel}");
            assert_eq!(outputs[panel]["configured"], json!("disabled"), "{panel}");
        }
        assert_eq!(outputs["DP-1"]["configured"], json!("mirror"));
        assert_eq!(outputs["DP-1"]["mirrorOf"], json!("HDMI-A-3"));
        assert_eq!(outputs["DP-1"]["forcedOff"], Value::Null);
        assert_eq!(outputs["HDMI-A-1"]["configured"], json!("disabled"));
        assert_eq!(outputs["HDMI-A-1"]["forcedOff"], Value::Null);
        assert_eq!(outputs["HDMI-A-3"]["configured"], json!("extend"));
        assert_eq!(outputs["HDMI-A-3"]["mirrorOf"], Value::Null);
        // Every key debug.geometry gives is still there, as it gives it.
        for (name, output) in &current {
            let geometry = serde_json::to_value(output).unwrap();
            for (key, value) in geometry.as_object().unwrap() {
                if key != "availableModes" {
                    assert_eq!(&outputs[name][key], value, "{name}.{key}");
                }
            }
        }
        // The TV's modes and its running mode, with the compositor's fits.
        let modes = outputs["HDMI-A-3"]["availableModes"].as_array().unwrap();
        let fits: Vec<(Value, Value, Value)> = modes
            .iter()
            .map(|mode| {
                (
                    mode["clockKhz"].clone(),
                    mode["fits8"].clone(),
                    mode["fits10"].clone(),
                )
            })
            .collect();
        assert_eq!(
            fits,
            [
                (json!(594_000), json!(true), json!(false)),
                (json!(297_000), json!(true), json!(true)),
                (json!(148_500), json!(true), json!(true)),
                (json!(74_250), json!(true), json!(true)),
            ]
        );
        assert_eq!(
            outputs["HDMI-A-3"]["runningMode"],
            json!({
                "width": 3840, "height": 2160, "refreshRate": 60.0,
                "clockKhz": 594_000, "fits8": true, "fits10": false,
            })
        );
        // An output with no modes listed, or no link: null, never a guess.
        assert_eq!(outputs["DP-1"]["runningMode"], Value::Null);
        assert!(
            outputs
                .as_object()
                .unwrap()
                .values()
                .all(|o| o["keptOn"] == json!(false))
        );

        // Undocked, with every output off: the first by name is kept on.
        current.remove("HDMI-A-1");
        let context = OutputContext {
            connected: current.values().cloned().collect(),
            current: current.clone(),
        };
        let all_off = json!({
            "DP-1": { "enabled": false }, "eDP-1": { "enabled": false },
            "eDP-2": { "enabled": false }, "HDMI-A-3": { "mirror": "DP-1" },
        });
        let view = outputs_view(&current, &display_drafts(&all_off, &context));
        assert_eq!(view["docked"], Value::Null);
        let kept: Vec<&String> = view["outputs"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, o)| o["keptOn"] == json!(true))
            .map(|(name, _)| name)
            .collect();
        assert_eq!(kept, ["DP-1"]);
        assert_eq!(view["outputs"]["eDP-1"]["forcedOff"], Value::Null);
    }
}
