//! What Minka's apps (MinkaShell, MinkaMon, MinkaShot, MinkaFX) have on the
//! IPC socket beyond upstream's methods, which are in main.rs.
//!
//! ```text
//! workspaces.get           { rectsLease?: string } -> WorkspacesView (the token
//!                          renews a 2 s windows.rects lease for this client)
//! windows.close            { windowId: string }                  (command)
//! windows.reorder          { windowId, beforeId: string|null }   -> { ok, changed }
//! windows.identify         { windowId, role: string|null }       (command)
//! windows.maximize         { windowId, maximized?: bool }        (command)
//! windows.minimize         { windowId: string }                  (command)
//! windows.setRect          { windowId, x, y, width, height }     -> { ok }
//! windows.rects            -> { windows: [...] }                 (event, lease holders only)
//! debug.geometry           -> { outputs, usable, insets, layers }
//! ```

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Map, Value, json};
use shojiwm_rs::{
    ipc::{IpcClient, IpcServer},
    prelude::*,
};

use super::{js_numbers, rect_json};
use crate::{
    Ipc,
    window_manager::{ReorderOutcome, WINDOW_STATE_RECT, get},
};

/// Live rect stream for MinkaMon's leader lines, pushed on every window move
/// and resize so the lines track drags at event rate instead of the client's
/// fallback poll. Sent only to clients holding a lease, not broadcast:
/// MinkaShell, MinkaShot and MinkaFX stay connected all session and have no
/// use for it. A client leases the stream by passing `rectsLease: <token>`
/// on its workspaces.get poll, and the lease lapses this long after the last
/// one.
const RECTS_LEASE_MS: f64 = 2000.0;
const RECTS_MAX_SUBSCRIBERS: usize = 8;

/// The geometry of a window's drag tab while one is shown.
type DragTabSource = Rc<dyn Fn() -> Option<Rect>>;

struct RectsSubscriber {
    token: String,
    client: IpcClient,
    renewed_at: f64,
}

/// What [`Ipc`] keeps for the methods here.
#[derive(Clone, Default)]
pub struct WindowFeeds {
    rects_broadcast_deferred: Rc<Cell<bool>>,
    /// Live drag-tab geometry per window id, registered by the decoration.
    /// Evaluated only when a view is built, so hover and pointer state are
    /// sampled only for MinkaMon's poll.
    drag_tabs: Rc<RefCell<HashMap<String, DragTabSource>>>,
    /// Oldest renewal first, for eviction.
    rects_subscribers: Rc<RefCell<Vec<RectsSubscriber>>>,
}

fn wall_clock_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64() * 1000.0)
}

fn rects_lease_live(renewed_at: f64, now: f64) -> bool {
    let age = now - renewed_at;
    // A backwards clock step expires a lease rather than extending it.
    (0.0..=RECTS_LEASE_MS).contains(&age)
}

impl Ipc {
    /// Whether the window manager is mid-call, so that a broadcast called
    /// back from inside it cannot read it. `retry` then runs once it is free;
    /// `deferred` keeps that to one at a time.
    pub fn defer_while_busy(&self, deferred: &Rc<Cell<bool>>, retry: fn(&Self)) -> bool {
        if !self.wm.is_busy() {
            return false;
        }
        if !deferred.replace(true) {
            let (ipc, deferred) = (self.clone(), deferred.clone());
            set_timeout(0.0, move || {
                deferred.set(false);
                retry(&ipc);
            });
        }
        true
    }

    /// The workspaces view as clients see it: the window manager's, plus
    /// the live drag tabs.
    pub fn view(&self) -> Value {
        // As the TypeScript view does: a current monitor that is no longer
        // an output (an activation naming one just unplugged) is put back
        // on a live one before anyone reads it.
        if !self.wm.is_busy() {
            self.wm.with(|wm| wm.sync_workspaces());
        }
        let mut view = self.wm.read(|wm| wm.view_for_ipc()).to_json();
        let mut live = HashSet::new();
        let drag_tabs = self.windows.drag_tabs.borrow().clone();
        let windows = view["monitors"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .filter_map(|monitor| monitor["workspaces"].as_array_mut())
            .flatten()
            .filter_map(|workspace| workspace["windows"].as_array_mut())
            .flatten();
        for window in windows {
            let Some(id) = window["id"].as_str().map(str::to_owned) else {
                continue;
            };
            window["dragTab"] = drag_tab_json(drag_tabs.get(&id));
            live.insert(id);
        }
        self.windows
            .drag_tabs
            .borrow_mut()
            .retain(|id, _| live.contains(id));
        js_numbers(view)
    }

    /// The dock displays live window titles, so a title change must refresh
    /// the IPC view. The broadcast is diffed, so noisy title churn
    /// (terminals) only goes out when the string actually changed. Call once.
    pub fn broadcast_title_changes(&self) {
        let titles: Rc<RefCell<HashMap<Window, Scope>>> = Rc::default();
        let subscribe = {
            let (ipc, titles) = (self.clone(), titles.clone());
            move |window: Window| {
                if titles.borrow().contains_key(&window) {
                    return;
                }
                let scope = untrack(Scope::root);
                let ipc = ipc.clone();
                let first_run = Cell::new(true);
                scope.effect(move || {
                    window.title().get();
                    if !first_run.replace(false) {
                        untrack(|| ipc.schedule_workspace_broadcast());
                    }
                });
                titles.borrow_mut().insert(window, scope);
            }
        };
        COMPOSITOR.event.on_open(subscribe.clone());
        // A window the compositor re-seeds (after reporting it closed when an
        // output went away) comes back without an open.
        COMPOSITOR.event.on_first_commit(subscribe);
        COMPOSITOR.event.on_close(move |window| {
            if let Some(scope) = titles.borrow_mut().remove(&window) {
                scope.dispose();
            }
        });
    }

    /// Send `windows.rects` to the lease holders, if there are any.
    pub fn schedule_rects_broadcast(&self) {
        let subscribers = &self.windows.rects_subscribers;
        if subscribers.borrow().is_empty()
            || self.defer_while_busy(
                &self.windows.rects_broadcast_deferred,
                Self::schedule_rects_broadcast,
            )
        {
            return;
        }
        self.prune_rects_subscribers(wall_clock_ms());
        if subscribers.borrow().is_empty() {
            return;
        }
        let drag_tabs = self.windows.drag_tabs.borrow().clone();
        let windows: Vec<Value> = self
            .wm
            .read(|wm| wm.list_windows())
            .into_iter()
            .map(|window| {
                let id = window.id();
                let rect = get(window, &WINDOW_STATE_RECT);
                json!({
                    "id": id,
                    "x": rect.x,
                    "y": rect.y,
                    "width": rect.width,
                    "height": rect.height,
                    "dragTab": drag_tab_json(drag_tabs.get(&id)),
                })
            })
            .collect();
        let payload = js_numbers(json!({ "windows": windows }));
        for subscriber in subscribers.borrow().iter() {
            subscriber.client.send("windows.rects", payload.clone());
        }
    }

    /// Registered by the decoration composition, one entry per window.
    pub fn publish_drag_tab(&self, window_id: &str, rect: impl Fn() -> Option<Rect> + 'static) {
        self.windows
            .drag_tabs
            .borrow_mut()
            .insert(window_id.to_owned(), Rc::new(rect));
    }

    fn prune_rects_subscribers(&self, now: f64) {
        self.windows
            .rects_subscribers
            .borrow_mut()
            .retain(|subscriber| rects_lease_live(subscriber.renewed_at, now));
    }

    pub fn renew_rects_lease(&self, params: &Value, client: &IpcClient) {
        let Some(token) = params["rectsLease"].as_str() else {
            return;
        };
        if token.is_empty() || token.encode_utf16().count() > 64 {
            return;
        }
        let now = wall_clock_ms();
        {
            let mut subscribers = self.windows.rects_subscribers.borrow_mut();
            subscribers.retain(|subscriber| subscriber.token != token);
            subscribers.push(RectsSubscriber {
                token: token.to_owned(),
                client: client.clone(),
                renewed_at: now,
            });
        }
        self.prune_rects_subscribers(now);
        let mut subscribers = self.windows.rects_subscribers.borrow_mut();
        let excess = subscribers.len().saturating_sub(RECTS_MAX_SUBSCRIBERS);
        subscribers.drain(..excess);
    }
}

fn drag_tab_json(source: Option<&DragTabSource>) -> Value {
    source
        .and_then(|rect| rect())
        .map_or(Value::Null, rect_json)
}

/// A method whose reply carries no result.
fn command(server: &IpcServer, method: &str, f: impl Fn(&Value) + 'static) {
    server.handle_with_client(method, move |params, _| {
        f(params);
        Ok(None)
    });
}

fn request(server: &IpcServer, method: &str, f: impl Fn(&Value) -> Value + 'static) {
    server.handle(method, move |params| Ok(js_numbers(f(params))));
}

/// Registers the methods above, but for `workspaces.get`.
pub fn serve_windows(server: &IpcServer, ipc: &Ipc) {
    {
        let ipc = ipc.clone();
        command(server, "windows.close", move |params| {
            if let Some(id) = params["windowId"].as_str() {
                ipc.wm.with(|wm| wm.close_window_by_id(id));
                ipc.schedule_workspace_broadcast();
            }
        });
    }
    // Dock drag-to-reorder (MinkaShell, 15/9/2026): put `windowId` directly
    // before `beforeId` in its own workspace's window order, or last when
    // `beforeId` is null. That order is the tile sequence on a tiled
    // workspace and the Alt+Tab ring everywhere. Never crosses workspaces,
    // never focuses; refused during a pointer tile drag. ok with
    // changed:false is a no-op.
    {
        let ipc = ipc.clone();
        request(server, "windows.reorder", move |params| {
            let refused = json!({ "ok": false, "changed": false });
            let Some(id) = params["windowId"].as_str() else {
                return refused;
            };
            let before = match params.get("beforeId") {
                Some(Value::Null) => None,
                Some(Value::String(before)) => Some(before.as_str()),
                _ => return refused,
            };
            let outcome = ipc.wm.with(|wm| wm.reorder_window_by_id(id, before));
            if outcome == ReorderOutcome::Moved {
                ipc.schedule_workspace_broadcast();
            }
            json!({
                "ok": outcome != ReorderOutcome::Refused,
                "changed": outcome == ReorderOutcome::Moved,
            })
        });
    }
    // Client-declared semantic window roles ("typed segments", after Arcan's
    // SHMIF): Minka apps claim what a window *is*, e.g. "minkamon.disk", so
    // consumers (leader lines, overview arrangement, MinkaShot's window
    // capture) stop matching on mutable title strings.
    {
        let ipc = ipc.clone();
        command(server, "windows.identify", move |params| {
            if let Some(id) = params["windowId"].as_str()
                && ipc
                    .wm
                    .with(|wm| wm.set_window_role(id, params["role"].as_str()))
            {
                ipc.schedule_workspace_broadcast();
            }
        });
    }
    // Drives the same maximize path a client CSD button takes, addressable
    // by window id from outside the session.
    {
        let ipc = ipc.clone();
        command(server, "windows.maximize", move |params| {
            let Some(id) = params["windowId"].as_str().filter(|id| !id.is_empty()) else {
                return;
            };
            let Some(window) = ipc.wm.read(|wm| wm.find_window_by_id(id)) else {
                return;
            };
            if params["maximized"] == Value::Bool(false) {
                window.unmaximize();
            } else {
                window.maximize();
            }
            ipc.schedule_workspace_broadcast();
        });
    }
    // Externally-driven move/resize (MinkaMon's full-overview arrangement).
    {
        let ipc = ipc.clone();
        request(server, "windows.setRect", move |params| {
            let number = |key: &str| params[key].as_f64();
            let (Some(id), Some(x), Some(y), Some(width), Some(height)) = (
                params["windowId"].as_str(),
                number("x"),
                number("y"),
                number("width"),
                number("height"),
            ) else {
                return json!({ "ok": false });
            };
            let ok = ipc
                .wm
                .with(|wm| wm.set_window_rect_by_id(id, Rect::new(x, y, width, height)));
            ipc.schedule_workspace_broadcast();
            json!({ "ok": ok })
        });
    }
    // Bar window controls: minimize (restoring goes through windows.activate,
    // which unminimizes and focuses).
    {
        let ipc = ipc.clone();
        command(server, "windows.minimize", move |params| {
            let Some(id) = params["windowId"].as_str().filter(|id| !id.is_empty()) else {
                return;
            };
            let Some(window) = ipc.wm.read(|wm| wm.find_window_by_id(id)) else {
                return;
            };
            window.minimize();
            ipc.schedule_workspace_broadcast();
        });
    }
    // Diagnostic dump from the window-sizing investigation (7/2026):
    // everything the config believes about outputs, layer exclusive zones,
    // and the usable areas derived from them. Queryable from another VT
    // while the compositor runs:
    //   printf '{"id":1,"method":"debug.geometry"}\n' \
    //     | socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/shojiwm-<display>.sock
    request(server, "debug.geometry", |_| {
        let mut usable = Map::new();
        let mut insets = Map::new();
        for name in COMPOSITOR.output.list() {
            let area = untrack(|| COMPOSITOR.layer.usable_area(&name));
            usable.insert(name.clone(), area.map_or(Value::Null, rect_json));
            let reserved = untrack(|| COMPOSITOR.layer.reserved_insets(&name));
            insets.insert(
                name,
                json!({
                    "top": reserved.top,
                    "right": reserved.right,
                    "bottom": reserved.bottom,
                    "left": reserved.left,
                }),
            );
        }
        let to_json = |value: Result<Value, serde_json::Error>| value.unwrap_or(Value::Null);
        json!({
            "outputs": to_json(serde_json::to_value(COMPOSITOR.output.state().get_untracked())),
            "usable": usable,
            "insets": insets,
            "layers": to_json(serde_json::to_value(COMPOSITOR.layer.state().get_untracked())),
        })
    });
}
