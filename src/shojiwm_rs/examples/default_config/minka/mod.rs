//! Minka's config, one module per concern. Constructing them does nothing on
//! its own: `setup` in main.rs decides the order they run in, because the
//! order matters (the settings cursor must replace the default one, and the
//! window manager must exist before anything that drives it).
//!
//! - `settings`: minka-settings.json (MinkaConf), `settings.*` IPC
//! - `shared`: what this config and MinkaDE's apps must agree on (the
//!   settings file's place, the revision, the defaults, the rules both
//!   apply, how a whole number is written); the `minka-settings` crate
//!   builds the same file
//! - `session`: environment, cursor, decoration mode, autostarted apps
//! - `workspace_ipc`: the IPC socket: `workspaces.*`, `windows.*`, broadcasts
//! - `keybinds`: key bindings, including the virtual-desktop keys
//! - `displays`: output layout, `outputs.get`; `input`: pointer, keyboard and
//!   gestures
//! - `tentative`: a display change on trial (`displays.try`/`keep`/`undo`)
//! - `rendering`: blur effects and surface policy
//! - `events`: compositor events to the window manager; `dock`: proximity
//! - `decoration`: window chrome and drag tabs
//! - `wobbly`: wobbly windows while dragging (KWin via dcrey7's port)
//! - `animation_activity`: running window animations (pauses the glass)

pub mod animation_activity;
pub mod decoration;
pub mod displays;
pub mod dock;
pub mod events;
pub mod input;
pub mod keybinds;
pub mod rendering;
pub mod session;
pub mod settings;
pub mod shared;
pub mod tentative;
pub mod wobbly;
pub mod workspace_ipc;

use serde_json::{Value, json};
use shojiwm_rs::prelude::Rect;

/// Numbers as JavaScript's `JSON.stringify` writes them: whole numbers
/// without a fraction (`100`, not `100.0`), so typed clients that read
/// integers parse what the TypeScript config used to send. The rule is
/// written in `shared`, once, since MinkaConf's store keeps its numbers by
/// it too; this is the name the config's modules call it by.
pub use shared::js_numbers;

/// JavaScript truthiness, for settings the TypeScript config tested that way.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number
            .as_f64()
            .is_some_and(|number| number != 0.0 && !number.is_nan()),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

pub fn rect_json(rect: Rect) -> Value {
    json!({ "x": rect.x, "y": rect.y, "width": rect.width, "height": rect.height })
}
