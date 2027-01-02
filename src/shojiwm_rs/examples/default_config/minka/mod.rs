//! What Minka's config has that upstream's has nothing like. The config itself
//! is main.rs, which is kept as a patch on upstream's file: a change to
//! something upstream does belongs there.
//!
//! - `settings`: minka-settings.json (MinkaConf), `settings.*` IPC
//! - `shared`: what this config and MinkaDE's apps must agree on (the
//!   settings file's place, the revision, the defaults, the rules both
//!   apply, how a whole number is written); the `minka-settings` crate
//!   builds the same file
//! - `session`: nested runs, the asset root, the cursor, hang reports
//! - `window_ipc`: the IPC socket's `windows.*` methods and `debug.geometry`
//! - `displays`: output layout, `outputs.get`; `input`: pointer and keyboard
//! - `tentative`: a display change on trial (`displays.try`/`keep`/`undo`)
//! - `layer_blur`: which layers get a blur
//! - `drag_tabs`: the drag halo around windows, in place of a title bar
//! - `wobbly`: wobbly windows while dragging (KWin via dcrey7's port)
//! - `animation_activity`: running window animations (pauses the glass)

pub mod animation_activity;
pub mod displays;
pub mod drag_tabs;
pub mod input;
pub mod layer_blur;
pub mod session;
pub mod settings;
pub mod shared;
pub mod tentative;
pub mod window_ipc;
pub mod wobbly;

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
