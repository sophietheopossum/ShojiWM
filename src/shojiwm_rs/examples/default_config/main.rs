//! ShojiWM's previous default config (`packages/config/src/index.tsx` before
//! its Material 3 Expressive rewrite) ported to Rust on top of `shojiwm_rs`'s
//! reactive API.
//!
//! ```sh
//! cargo run -p shojiwm_rs --example default_config -- --dev          # nested
//! cargo run -p shojiwm_rs --example default_config --release -- --tty
//! ```
//!
//! Its shaders and icons are in `assets/` next to it: relative asset paths
//! resolve against that directory.
//!
//! This is Minka's copy. It is kept as a patch on upstream's file: change
//! what is here in place, and put only what upstream has nothing like in
//! `minka/`, so that upstream's changes keep merging into it.
//!
//! A run without `--tty` counts as nested (see `minka::session::nested`): it
//! starts none of the desktop's apps and keeps its hang reports out of the
//! real session's.

mod drag_and_drop;
mod flip_3d;
mod island_glass;
#[allow(dead_code)] // Not bound, see `setup`.
mod lid_policy;
mod snap_preview;
mod window_animation;
mod window_grid;
mod window_manager;
mod window_switcher;
mod workspace;

mod minka;

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use serde_json::{Value, json};
use shojiwm_rs::{
    ipc::IpcServer,
    prelude::*,
    runtime_input::{RuntimeInputConfig, RuntimeInputDeviceConfig, RuntimeKeyboardInputConfig},
    runtime_process::RuntimeProcessRestartPolicy,
    runtime_workspace::{
        RuntimeWorkspaceConfigUpdate, RuntimeWorkspaceEntry, RuntimeWorkspaceGroupConfig,
    },
    ssd::{
        OpaqueRegionPolicy, PointerMoveEventSnapshot, PopupParentKindSnapshot, SurfacePolicy,
        WindowDecorationModeSnapshot, WindowDecorationStateSnapshot, WindowMovePhaseSnapshot,
    },
};

use crate::{
    drag_and_drop::install_drag_and_drop,
    flip_3d::create_flip_3d,
    island_glass::island_glass,
    snap_preview::SnapPreviewOverlay,
    window_grid::create_window_grid,
    window_manager::{
        EDGE_DRAG_HALO_PX, WINDOW_BORDER_PX, WINDOW_STATE_FULLSCREEN, WINDOW_STATE_MAXIMIZED,
        WINDOW_STATE_MINIMIZE_VISUAL_IDLE, WINDOW_STATE_MINIMIZED, WINDOW_STATE_RECT,
        WINDOW_STATE_TILE_DRAGGING, WINDOW_STATE_TILE_REORDERING, WINDOW_STATE_TILED,
        WINDOW_STATE_VISIBLE_OUTPUTS, WINDOW_STATE_WORKSPACE_OFFSET_Y,
        WINDOW_STATE_WORKSPACE_OPACITY, WINDOW_STATE_WORKSPACE_TILED,
        WINDOW_STATE_WORKSPACE_VISIBLE, WindowManager, WorkspaceGestureSpeed, output_rect,
    },
    window_switcher::WindowSwitcher,
};

use crate::minka::{
    animation_activity::AnimationActivity,
    displays,
    drag_tabs::DragTabs,
    input::global_input,
    js_numbers,
    layer_blur::wants_layer_blur,
    session, settings, shared, tentative,
    window_ipc::{self, WindowFeeds},
    wobbly,
};

/// The window switcher's look.
#[allow(dead_code)]
enum WindowSwitcherStyle {
    /// Stack the windows in 3D (flip_3d.rs).
    Flip3D,
    /// Lay them out side by side (window_grid.rs).
    Grid,
}
const WINDOW_SWITCHER_STYLE: WindowSwitcherStyle = WindowSwitcherStyle::Flip3D;

const FULLSCREEN_Z_INDEX: i32 = 2_000_000_000;
const FLOATING_WINDOW_Z_INDEX_BASE: i32 = 1_500_000_000;
const WINDOW_STACK_Z_INDEX_RANGE: i32 = 100_000_000;
const FOCUSED_TILED_WINDOW_Z_INDEX: i32 = 1_000_000_000;
const REORDERING_TILED_WINDOW_Z_INDEX: i32 = -2_000_000_000;

// Dock proximity, with hysteresis: the pointer has to reach the bottom 10px
// to reveal the dock, and leave the bottom 120px to dismiss it.
const DOCK_SHOW_ZONE_PX: f64 = 10.0;
const DOCK_HIDE_ZONE_PX: f64 = 120.0;

/// Public for the shojiwm_minka library, which builds this same file for
/// MinkaDE's one binary.
pub fn main() -> std::process::ExitCode {
    ConfigBuilder::new(setup)
        .name("minka")
        .hang_watchdog(session::hang_watchdog())
        .pin_memory(session::pin_memory())
        .asset_root(session::asset_root())
        .run()
}

/// Whether the client draws its own title bar.
fn uses_client_decoration(decoration: &WindowDecorationStateSnapshot) -> bool {
    decoration.mode == WindowDecorationModeSnapshot::Client
        && !(decoration.client_preference == Some(WindowDecorationModeSnapshot::Server)
            && decoration.configured_mode == WindowDecorationModeSnapshot::Server)
}

/// The client geometry plus the frame the decoration adds around it.
///
/// Must match the frame the composition draws: a client-decorated window gets
/// only the border, so counting the drag halo would size its client past what
/// the layout meant (and past the client's own maximum). The border is drawn
/// for both, so it is counted for both; a config that drops the border for
/// client-decorated windows must drop `WINDOW_BORDER_PX` here too.
fn natural_root_rect(window: Window) -> Rect {
    let client = window.position().get_untracked();
    let chrome = if uses_client_decoration(&window.decoration().get_untracked()) {
        WINDOW_BORDER_PX
    } else {
        EDGE_DRAG_HALO_PX + WINDOW_BORDER_PX
    };
    Rect::new(
        client.x - chrome,
        client.y - chrome,
        client.width + chrome * 2.0,
        client.height + chrome * 2.0,
    )
}

/// The order matters: the settings' cursor must replace the default one, and
/// the window manager must exist before anything that drives it.
fn setup() {
    COMPOSITOR.env.apply([
        ("QT_QPA_PLATFORM", "wayland;xcb"),
        ("QT_QPA_PLATFORMTHEME", "qt6ct"),
        ("GLFW_IM_MODULE", "ibus"),
        ("ELECTRON_OZONE_PLATFORM_HINT", "wayland"),
        // Firefox ran through XWayland here (8/7/2026), where fractional
        // scaling makes click hit-testing unreliable: "some clicks don't
        // work". For this session only: KDE keeps whatever it was doing.
        ("MOZ_ENABLE_WAYLAND", "1"),
        ("MOZ_DBUS_REMOTE", "1"),
    ]);
    COMPOSITOR.env.publish();
    // For a settings file with no cursor section, and MinkaConf's default
    // too; the settings' own choice replaces it straight away.
    COMPOSITOR
        .cursor
        .configure(shared::CURSOR_THEME, shared::CURSOR_SIZE);
    session::apply_cursor_settings();

    // No lid policy (lid_policy.rs): the lid is logind's, and the sleep guard
    // in MinkaDE's tools/sleep would work against one.

    COMPOSITOR.process.once(
        "GTK-CSD-control-buttons",
        Command::shell("gsettings set org.gnome.desktop.wm.preferences button-layout ':minimize,maximize,close'"),
    );

    // What the client asks for, Firefox included. A special case for Firefox
    // on top of this and of the button layout above gave it a border that
    // stayed through maximize.
    COMPOSITOR.window.decoration(|_window, context| {
        context
            .client_preference
            .unwrap_or(WindowDecorationModeSnapshot::Server)
    });

    // GTK 3 applications (Thunar, ...) choose between their own title bar
    // and ours once, at startup, from this default alone: `Server` drops
    // theirs. Firefox and GTK header bars still ask for CSD, and the policy
    // above keeps honoring that. Forcing `Server` on Firefox makes it
    // re-request CSD over and over (ShojiWM stops answering after a few, but
    // this loop once pinned Firefox's CPU) and leaves two title bars.
    COMPOSITOR
        .window
        .kde_default_decoration(|_client| WindowDecorationModeSnapshot::Server);

    // Render a frame only once the previous one is on screen. Throughput
    // (triple buffering) either shows a running video one refresh later, or
    // renders twice for each flip and finds nothing new the first time. It
    // helps only while a frame takes longer than a refresh to draw;
    // `frame_pacing_with` can choose it for one output.
    COMPOSITOR.rendering.frame_pacing(FramePacing::LowLatency);

    let wm = WindowManager::new(natural_root_rect);
    wm.with(|wm| wm.set_workspaces_enabled(settings::workspaces_enabled()));
    // Window switcher (Super+Tab, see `WINDOW_SWITCHER_STYLE`).
    let switcher = {
        let stack_wm = wm.clone();
        let stack_order = move |window: Window| {
            if window.state(&WINDOW_STATE_FULLSCREEN).get_untracked() {
                FULLSCREEN_Z_INDEX
            } else {
                untrack(|| window_z_index(stack_wm.window_z_index(window).get(), window))
            }
        };
        match WINDOW_SWITCHER_STYLE {
            WindowSwitcherStyle::Flip3D => create_flip_3d(wm.clone(), stack_order),
            WindowSwitcherStyle::Grid => create_window_grid(wm.clone(), stack_order),
        }
    };
    // Drag and drop: the dragged image on a card with the action and the
    // kind of data, flying back when a drop is refused (drag_and_drop.rs).
    install_drag_and_drop();
    // Where a dragged window will land (snap_preview.rs), drawn here so it
    // shows whichever shell runs.
    let snap_preview = SnapPreviewOverlay::new();
    {
        let switcher = switcher.clone();
        let snap_preview = snap_preview.clone();
        COMPOSITOR.rendering.composition(move |output| {
            switcher
                .compose(output)
                .or_else(|| snap_preview.compose(output))
                .unwrap_or_else(OutputStack::default_stacking)
        });
    }
    let ipc = setup_ipc(&wm, &snap_preview);
    setup_processes();
    let sync_desktop_keys = setup_key_bindings(&wm, &ipc, &switcher);
    setup_settings(&ipc, sync_desktop_keys);
    setup_outputs_and_input();
    wm.with(|wm| {
        wm.configure_workspace_gesture_speed(WorkspaceGestureSpeed {
            workspace_scroll_factor: 1.5,
            workspace_scroll_kinetic_factor: 1.0,
            workspace_switch_factor: 1.0,
            workspace_switch_velocity_factor: 1.0,
            // At or below this scroll speed (logical px/s) the workspace
            // scroll catches on tile snap positions. 0 disables snapping.
            workspace_scroll_snap_max_velocity: 600.0,
            // Finger travel (logical px) needed to break out of a catch.
            workspace_scroll_snap_breakout_px: 48.0,
        })
    });
    // Shared with the effects, the composition and the animations themselves,
    // so the glass can pause while an animation runs.
    let animation = AnimationActivity::new();
    setup_effects(&switcher, &animation);
    wobbly::configure_wobbly(&animation);
    let drag_tabs = DragTabs::new(&ipc);
    setup_events(&wm, &ipc, &drag_tabs);
    setup_composition(&wm, &switcher, &animation, &drag_tabs);
}

/// MinkaConf's side of the IPC socket (minka/settings.rs). `settings.apply`
/// re-runs everything the settings feed, and takes effect immediately.
fn setup_settings(ipc: &Ipc, sync_desktop_keys: impl Fn(bool) + 'static) {
    let Some(server) = &ipc.server else {
        return;
    };
    {
        let ipc = ipc.clone();
        settings::serve_settings(server, move |workspaces_toggled| {
            if workspaces_toggled {
                let enabled = settings::workspaces_enabled();
                ipc.wm.with(|wm| wm.set_workspaces_enabled(enabled));
                sync_desktop_keys(enabled);
                ipc.schedule_workspace_broadcast();
            }
            COMPOSITOR.input.reconfigure();
            COMPOSITOR.output.reconfigure();
            session::apply_cursor_settings();
        });
    }
    // The displays page: the outputs as it shows them, and a display change
    // on trial, undone unless it is kept.
    let trial = tentative::serve_tentative(server);
    displays::serve_outputs(server, &trial);
}

/// External IPC for the bar:
///
/// - `workspaces.get` -> WorkspacesView (request/response)
/// - `workspaces.switch { direction: -1 | 1 }`
/// - `workspaces.activate { monitor, index }`
/// - `workspaces.toggleTiling { monitor? }`
/// - `windows.activate { windowId }`
/// - broadcasts: `workspaces.changed`, `dock.proximity`, `snap.preview`
///
/// Minka's apps have more on the same socket: the other `windows.*` methods
/// and `debug.geometry` (minka/window_ipc.rs), `settings.*`, `outputs.get` and
/// `displays.*` ([`setup_settings`]), and the broadcasts `ui.startMenu` and
/// `ui.minkashot` ([`setup_key_bindings`]).
#[derive(Clone)]
struct Ipc {
    server: Option<IpcServer>,
    wm: WindowManager,
    last_workspaces: Rc<RefCell<String>>,
    last_snap: Rc<RefCell<String>>,
    dock_proximity: Rc<RefCell<BTreeMap<String, bool>>>,
    /// Set while a workspace broadcast waits for the window manager.
    workspace_broadcast_deferred: Rc<Cell<bool>>,
    windows: WindowFeeds,
}

impl Ipc {
    fn broadcast(&self, event: &str, payload: Value) {
        if let Some(server) = &self.server {
            server.broadcast(event, js_numbers(payload));
        }
    }

    /// Stage the protocol workspace model (before the reply goes out, so bars
    /// see it on this turn) and push the diffed view over IPC.
    fn schedule_workspace_broadcast(&self) {
        if self.defer_while_busy(
            &self.workspace_broadcast_deferred,
            Self::schedule_workspace_broadcast,
        ) {
            return;
        }
        COMPOSITOR.workspace.reconfigure();
        let view = self.view();
        let encoded = view.to_string();
        if *self.last_workspaces.borrow() == encoded {
            return;
        }
        *self.last_workspaces.borrow_mut() = encoded;
        self.broadcast("workspaces.changed", view);
    }

    fn update_dock_proximity(&self, monitor: &str, inside: bool) {
        if self.dock_proximity.borrow().get(monitor) == Some(&inside) {
            return;
        }
        self.dock_proximity
            .borrow_mut()
            .insert(monitor.to_owned(), inside);
        self.broadcast(
            "dock.proximity",
            json!({ "monitor": monitor, "inside": inside }),
        );
    }

    fn next_dock_proximity(&self, monitor: &str, x: f64, y: f64, on_tracked_monitor: bool) -> bool {
        if !on_tracked_monitor {
            return false;
        }
        let was_inside = self.dock_proximity.borrow().get(monitor) == Some(&true);
        let strip = if was_inside {
            DOCK_HIDE_ZONE_PX
        } else {
            DOCK_SHOW_ZONE_PX
        };
        output_rect(monitor).is_some_and(|rect| {
            x >= rect.x && x < rect.right() && y >= rect.bottom() - strip && y < rect.bottom()
        })
    }
}

fn setup_ipc(wm: &WindowManager, snap_preview: &SnapPreviewOverlay) -> Ipc {
    let server = match IpcServer::new() {
        Ok(server) => Some(server),
        Err(error) => {
            tracing::warn!(%error, "workspace IPC socket unavailable");
            None
        }
    };
    let ipc = Ipc {
        server,
        wm: wm.clone(),
        last_workspaces: Rc::default(),
        last_snap: Rc::default(),
        dock_proximity: Rc::default(),
        workspace_broadcast_deferred: Rc::default(),
        windows: WindowFeeds::default(),
    };

    // Workspaces a bar asked to create (by number). The view lists only
    // workspaces with windows plus the active one, so these are listed as
    // well until they show up there on their own.
    let requested: Rc<RefCell<BTreeMap<String, BTreeSet<u32>>>> = Rc::default();

    {
        let wm = wm.clone();
        let requested = requested.clone();
        COMPOSITOR.workspace.configure(move || {
            let view = wm.read(|wm| wm.view_for_ipc());
            let mut requested = requested.borrow_mut();
            RuntimeWorkspaceConfigUpdate {
                virtual_desktops: None,
                // Set by the SDK from the `on_create` listeners.
                can_create: false,
                groups: view
                    .monitors
                    .iter()
                    .map(|monitor| {
                        let pending = requested.entry(monitor.name.clone()).or_default();
                        pending.retain(|index| {
                            !monitor
                                .workspaces
                                .iter()
                                .any(|workspace| workspace.index == *index)
                        });
                        let mut workspaces = monitor
                            .workspaces
                            .iter()
                            .map(|workspace| RuntimeWorkspaceEntry {
                                id: format!("{}:{}", monitor.name, workspace.index),
                                name: workspace.index.to_string(),
                                coordinates: vec![workspace.index.saturating_sub(1)],
                                active: workspace.active,
                                urgent: false,
                                hidden: !workspace.active && workspace.window_count == 0,
                            })
                            .chain(pending.iter().map(|index| RuntimeWorkspaceEntry {
                                id: format!("{}:{index}", monitor.name),
                                name: index.to_string(),
                                coordinates: vec![index.saturating_sub(1)],
                                active: false,
                                urgent: false,
                                hidden: false,
                            }))
                            .collect::<Vec<_>>();
                        workspaces.sort_by_key(|workspace| workspace.coordinates[0]);
                        RuntimeWorkspaceGroupConfig {
                            id: monitor.name.clone(),
                            outputs: vec![monitor.name.clone()],
                            workspaces,
                        }
                    })
                    .collect(),
            }
        });
    }

    {
        // ext-workspace `create_workspace`: the name is the workspace number.
        let ipc = ipc.clone();
        COMPOSITOR.workspace.on_create(move |event| {
            let (Some(monitor), Ok(index)) = (&event.group_id, event.name.parse::<u32>()) else {
                return;
            };
            if index >= 1 {
                requested
                    .borrow_mut()
                    .entry(monitor.clone())
                    .or_default()
                    .insert(index);
                ipc.schedule_workspace_broadcast();
            }
        });
    }

    {
        let ipc = ipc.clone();
        COMPOSITOR.workspace.on_activate(move |event| {
            let Some((monitor, index)) = event.workspace_id.split_once(':') else {
                return;
            };
            let Ok(index) = index.parse::<u32>() else {
                return;
            };
            if index >= 1 {
                ipc.wm.with(|wm| wm.activate(monitor, index));
                ipc.schedule_workspace_broadcast();
            }
        });
    }

    if let Some(server) = &ipc.server {
        {
            let ipc = ipc.clone();
            server.handle_with_client("workspaces.get", move |params, client| {
                ipc.renew_rects_lease(params, client);
                Ok(Some(ipc.view()))
            });
        }
        {
            let ipc = ipc.clone();
            server.handle("workspaces.switch", move |params| {
                let direction = if params["direction"].as_i64() == Some(-1) {
                    -1
                } else {
                    1
                };
                ipc.wm.with(|wm| wm.switch_workspace(direction));
                ipc.schedule_workspace_broadcast();
                Ok(Value::Null)
            });
        }
        {
            let ipc = ipc.clone();
            server.handle("workspaces.activate", move |params| {
                // Any JSON number, as in TypeScript (`2.0` too); workspaces
                // are numbered by whole numbers, though.
                let index = params["index"]
                    .as_f64()
                    .filter(|index| *index >= 0.0 && index.fract() == 0.0);
                let monitor = params["monitor"]
                    .as_str()
                    .filter(|monitor| !monitor.is_empty());
                if let (Some(monitor), Some(index)) = (monitor, index) {
                    ipc.wm.with(|wm| wm.activate(monitor, index as u32));
                    ipc.schedule_workspace_broadcast();
                }
                Ok(Value::Null)
            });
        }
        {
            let ipc = ipc.clone();
            server.handle("workspaces.toggleTiling", move |params| {
                let monitor = params["monitor"]
                    .as_str()
                    .filter(|monitor| !monitor.is_empty());
                match monitor {
                    Some(monitor) => ipc
                        .wm
                        .with(|wm| wm.toggle_workspace_tiling_for_monitor(monitor)),
                    None => ipc.wm.with(|wm| wm.toggle_current_workspace_tiling()),
                }
                ipc.schedule_workspace_broadcast();
                Ok(Value::Null)
            });
        }
        {
            let ipc = ipc.clone();
            server.handle("windows.activate", move |params| {
                if let Some(id) = params["windowId"].as_str() {
                    ipc.wm.with(|wm| wm.activate_window_by_id(id));
                    ipc.schedule_workspace_broadcast();
                }
                Ok(Value::Null)
            });
        }
        window_ipc::serve_windows(server, &ipc);
    }

    // Snap-zone preview: drawn by `snap_preview`, and also sent to shells
    // that want to draw their own.
    {
        let ipc = ipc.clone();
        let snap_preview = snap_preview.clone();
        wm.set_snap_preview_broadcaster(move |preview| {
            let payload = json!({
                "monitor": preview.monitor,
                "kind": preview.kind,
                "rect": preview.rect.map(|rect| json!({
                    "x": rect.x, "y": rect.y, "width": rect.width, "height": rect.height,
                })),
            });
            let encoded = payload.to_string();
            if *ipc.last_snap.borrow() == encoded {
                return;
            }
            *ipc.last_snap.borrow_mut() = encoded;
            snap_preview.update(preview);
            ipc.broadcast("snap.preview", payload);
        });
    }
    {
        let ipc = ipc.clone();
        wm.set_workspace_change_broadcaster(move || ipc.schedule_workspace_broadcast());
    }
    {
        let ipc = ipc.clone();
        COMPOSITOR.on_disable(move |_| {
            if let Some(server) = &ipc.server {
                server.close();
            }
        });
    }
    ipc
}

fn setup_processes() {
    // A nested instance for testing must not start a second MinkaShell (its
    // bar and dock would reserve their zones twice) or a second set of
    // clipboard watchers. Once-per-session is per compositor process, so
    // nothing else stops it.
    if session::nested() {
        return;
    }
    // MinkaShell, the session's shell. Its launcher (dist/minkashell in the
    // shell's directory) runs the shell from minka, restarts it if it dies,
    // and appends the output to ~/.local/state/minka/minkashell.log, so what a
    // shell printed before it died outlives the session. MINKA_SHELL_DIR
    // overrides the installed location for repo-checkout sessions (set in
    // shojiwm-env.fish); the package installs it in /usr/share/minka.
    COMPOSITOR.process.once(
        "shell",
        Command::shell(
            "DIR=\"${MINKA_SHELL_DIR:-/usr/share/minka/MinkaShell}\"; exec \"$DIR/dist/minkashell\" \"$DIR\"",
        ),
    );
    // MinkaShot: freeze-frame screenshot tool. Its Rust daemon
    // (`minkashot daemon`) runs all session, so the Print binding's
    // ui.minkashot broadcast always has a listener. minka-keep runs it from
    // minka, appends its output to ~/.local/state/minka/minkashot.log and
    // restarts it if it dies, as the shell's launcher does. Exec'd, so the
    // compositor is its parent.
    COMPOSITOR.process.once(
        "minkashot",
        Command::shell("exec /usr/lib/minka/minka-keep minkashot daemon"),
    );
    // MinkaMon: the system monitor. Started with the session because duo
    // mode designs it in: the ScreenPad's side panel and dock reserve their
    // exclusive zones and MinkaMon's schematic fills whatever is left.
    // Launched via its wrapper so autostarted and start-menu launches share
    // one rolling log (~/.local/state/minka/minkamon.log), hence no redirect.
    //
    // The `sleep` is load-bearing: it MUST bind its layer surface after
    // MinkaShell binds the ScreenPad wallpaper. ShojiWM sorts Background and
    // Bottom into one bucket ordered by bind order rather than by layer, so
    // whichever binds later wins. Remove it only once the compositor orders
    // those two layers properly.
    COMPOSITOR.process.once(
        "minkamon",
        Command::shell(
            "MINKA_MON=\"${MINKA_MON_BIN:-/usr/bin/minkamon}\"; [ -x \"$MINKA_MON\" ] || exit 0; sleep 5; exec \"$MINKA_MON\" \"${MINKA_MON_DIR:-/usr/share/minka/MinkaMon}\"",
        ),
    );
    // Polkit authentication agent: without one, anything that needs
    // privilege escalation fails silently. `once` rather than a restarting
    // service: polkit permits one agent per session, so a duplicate exits
    // immediately and a restart-on-exit policy would loop on that.
    COMPOSITOR.process.once(
        "polkit-agent",
        Command::shell("/usr/lib/polkit-kde-authentication-agent-1"),
    );
    // cliphist history watchers, restarted if they ever exit.
    COMPOSITOR.process.service(
        "cliphist-text",
        Command::exec(["wl-paste", "--type", "text", "--watch", "cliphist", "store"]),
        RuntimeProcessRestartPolicy::OnExit,
    );
    COMPOSITOR.process.service(
        "cliphist-image",
        Command::exec([
            "wl-paste", "--type", "image", "--watch", "cliphist", "store",
        ]),
        RuntimeProcessRestartPolicy::OnExit,
    );
    session::report_previous_hangs();
}

fn spawn(command: &str) {
    COMPOSITOR.process.spawn(Command::shell(command));
}

/// Backlight device for Fn+F4 / Fn+F5 (the XF86MonBrightness* keysyms).
///
/// The Duo has two panels with independent backlights, so the keys act on
/// whichever one currently holds focus: eDP-1 is the 1920x1080 main panel,
/// while the ScreenPad Plus enumerates as an internal DisplayPort output
/// (DP-1, 1920x515) rather than a second eDP. Anything else (an external
/// monitor, which has no sysfs backlight anyway) falls back to the main
/// panel so the keys always do something predictable.
fn backlight_for(connector: &str) -> &'static str {
    match connector {
        "DP-1" => "asus_screenpad",
        _ => "intel_backlight",
    }
}

/// Returns the switch that binds or releases the virtual-desktop keys when
/// desktops are turned on or off.
fn setup_key_bindings(
    wm: &WindowManager,
    ipc: &Ipc,
    switcher: &WindowSwitcher,
) -> impl Fn(bool) + use<> {
    // Shortcuts built into the compositor; `false` turns one off.
    COMPOSITOR.key.set_builtin(BuiltinShortcuts {
        quit: false,  // Super+Shift+Q would end the session at once
        reload: true, // Super+Shift+R
    });

    COMPOSITOR.key.bind("terminal", "Super+T", || {
        COMPOSITOR.process.spawn(Command::exec(["kitty"]));
    });
    // With kwallet6 as the password store, add --password-store=kwallet6.
    COMPOSITOR.key.bind("chrome", "Super+B", || {
        spawn("google-chrome-stable --enable-features=OzonePlatform --ozone-platform=wayland");
    });
    COMPOSITOR.key.bind("discord", "Super+D", || {
        spawn(
            "discord --enable-features=UseOzonePlatform --ozone-platform=wayland --enable-wayland-ime --disable-gpu",
        );
    });
    COMPOSITOR
        .key
        .bind("dolphin", "Super+E", || spawn("dolphin"));
    COMPOSITOR
        .key
        .bind("play", "XF86AudioPlay", || spawn("playerctl play-pause"));
    COMPOSITOR
        .key
        .bind("pause", "XF86AudioPause", || spawn("playerctl play-pause"));
    COMPOSITOR
        .key
        .bind("next", "XF86AudioNext", || spawn("playerctl next"));
    COMPOSITOR
        .key
        .bind("prev", "XF86AudioPrev", || spawn("playerctl previous"));

    // brightnessctl writes through logind's D-Bus session interface, so no
    // setuid binary or udev rule is needed. `-n` keeps a floor of one step:
    // with no OSD yet, a fully black panel is indistinguishable from a crash.
    // It must stay without a value: the flag takes an *optional* argument,
    // so a spaced `-n 1` leaves the 1 as a positional, which brightnessctl
    // reads as an unknown operation and quietly downgrades the whole run to
    // `info` (exit 0, no write).
    for (id, shortcut, delta) in [
        ("brightness-up", "XF86MonBrightnessUp", "5%+"),
        ("brightness-down", "XF86MonBrightnessDown", "5%-"),
    ] {
        let wm = wm.clone();
        COMPOSITOR.key.bind(id, shortcut, move || {
            let monitor = wm.with(|wm| wm.current_monitor_name());
            spawn(&format!(
                "brightnessctl -d {} -n set {delta}",
                backlight_for(&monitor)
            ));
        });
    }

    // MinkaShell's start menu on the monitor under the cursor.
    let toggle_launcher = {
        let ipc = ipc.clone();
        move || {
            let monitor = ipc.wm.with(|wm| wm.current_monitor_name());
            ipc.broadcast(
                "ui.startMenu",
                json!({ "connector": monitor, "action": "toggle" }),
            );
        }
    };
    COMPOSITOR
        .key
        .bind("launcher", "Super+A", toggle_launcher.clone());
    // A Super tap: fires on release when nothing else was pressed meanwhile.
    COMPOSITOR
        .key
        .bind_release("launcher-tap", "Super", toggle_launcher);
    // Super+V is unbound until MinkaShell has a clipboard picker; the
    // cliphist watchers already collect its history.
    COMPOSITOR.key.bind("screenshot", "Super+P", || {
        spawn("hyprshot -m region --raw | swappy -f -")
    });
    COMPOSITOR
        .key
        .bind("screenshot-freeze", "Super+Ctrl+P", || {
            spawn("hyprshot -m region --freeze --raw | swappy -f -");
        });
    {
        let ipc = ipc.clone();
        COMPOSITOR.key.bind("minkashot", "Print", move || {
            ipc.broadcast("ui.minkashot", json!({ "action": "interactive" }));
        });
    }

    let bind = |id: &str,
                shortcut: &str,
                broadcast: bool,
                f: fn(&mut window_manager::HybridWindowManager)| {
        let ipc = ipc.clone();
        COMPOSITOR.key.bind(id, shortcut, move || {
            ipc.wm.with(f);
            if broadcast {
                ipc.schedule_workspace_broadcast();
            }
        });
    };
    bind("cycle-windows", "Alt+Tab", true, |wm| {
        wm.cycle_workspace_focus(1)
    });
    bind("cycle-windows-back", "Alt+Shift+Tab", true, |wm| {
        wm.cycle_workspace_focus(-1)
    });
    bind("toggle-tiling-mode", "Super+S", true, |wm| {
        wm.toggle_current_workspace_tiling()
    });
    {
        let (wm, switcher) = (wm.clone(), switcher.clone());
        COMPOSITOR
            .key
            .bind("window-switcher", "Super+Tab", move || {
                let monitor = wm.with(|wm| wm.current_monitor_name());
                switcher.open(&monitor);
            });
    }
    bind("close-focused-window", "Super+Q", false, |wm| {
        wm.close_focused_window()
    });
    bind("close-focused-window-alt-f4", "Alt+F4", false, |wm| {
        wm.close_focused_window()
    });
    bind("toggle-focused-window-maximize", "Super+M", false, |wm| {
        wm.toggle_focused_window_maximize()
    });
    bind("toggle-focused-window-fullscreen", "Super+F", false, |wm| {
        wm.toggle_focused_window_fullscreen()
    });
    // Tiling keys. Super+arrows stay on this monitor, with Ctrl too: focus
    // stops at the end of the row. Shift carries the focused window along.
    // Keyboard focus takes the cursor to the window it lands on (Hyprland's
    // warp); `false` leaves the cursor where it is.
    ipc.wm.with(|wm| wm.warp_cursor_on_keyboard_focus = true);
    bind("tile-focus-left", "Super+Left", false, |wm| {
        wm.focus_tile(-1)
    });
    bind("tile-focus-right", "Super+Right", false, |wm| {
        wm.focus_tile(1)
    });
    bind(
        "tile-focus-left-or-monitor",
        "Super+Ctrl+Left",
        false,
        |wm| wm.focus_tile(-1),
    );
    bind(
        "tile-focus-right-or-monitor",
        "Super+Ctrl+Right",
        false,
        |wm| wm.focus_tile(1),
    );
    bind("tile-move-left", "Super+Shift+Left", true, |wm| {
        wm.move_focused_tile(-1)
    });
    bind("tile-move-right", "Super+Shift+Right", true, |wm| {
        wm.move_focused_tile(1)
    });
    // Bound only while virtual desktops are on: an unbound shortcut is not
    // intercepted, so with desktops off these reach the focused app.
    let desktop_keys: [(&str, &str, fn(&mut window_manager::HybridWindowManager)); 4] = [
        ("window-move-workspace-prev", "Super+Shift+Up", |wm| {
            wm.move_focused_window_to_workspace(-1)
        }),
        ("window-move-workspace-next", "Super+Shift+Down", |wm| {
            wm.move_focused_window_to_workspace(1)
        }),
        ("workspace-prev", "Super+Ctrl+Up", |wm| {
            wm.switch_workspace(-1)
        }),
        ("workspace-next", "Super+Ctrl+Down", |wm| {
            wm.switch_workspace(1)
        }),
    ];
    let sync_desktop_keys = {
        let ipc = ipc.clone();
        move |enabled: bool| {
            for (id, shortcut, run) in desktop_keys {
                if !enabled {
                    COMPOSITOR.key.unbind(id);
                    continue;
                }
                let ipc = ipc.clone();
                COMPOSITOR.key.bind(id, shortcut, move || {
                    if settings::workspaces_enabled() {
                        ipc.wm.with(run);
                        ipc.schedule_workspace_broadcast();
                    }
                });
            }
        }
    };
    sync_desktop_keys(settings::workspaces_enabled());

    let fps_counter = Rc::new(std::cell::Cell::new(false));
    COMPOSITOR.key.bind("fps", "Super+Shift+F", move || {
        fps_counter.set(!fps_counter.get());
        COMPOSITOR.debug.set_fps_counter(fps_counter.get());
    });
    let profile = Rc::new(std::cell::Cell::new(false));
    COMPOSITOR.key.bind("profile", "Super+Shift+T", move || {
        profile.set(!profile.get());
        COMPOSITOR.debug.enable_profile(profile.get());
    });
    sync_desktop_keys
}

fn setup_outputs_and_input() {
    // Both come from minka-settings.json, which MinkaConf writes.
    displays::configure_displays();

    COMPOSITOR
        .input
        .configure(|input: &mut RuntimeInputConfig, _devices| {
            input.global = global_input();
            input.device.insert(
                "Razer Razer Blade Keyboard".into(),
                Some(RuntimeInputDeviceConfig {
                    keyboard: Some(RuntimeKeyboardInputConfig {
                        layout: Some("us".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            );
        });

    COMPOSITOR.pointer.bind_window_move_modifier("Super");
    COMPOSITOR.pointer.bind_window_resize_modifier("Super");
    COMPOSITOR.cursor.bind_app_lock_ignore_modifier("Super");
}

/// Window backdrop effects end with this stage so they can fade back in
/// after the window switcher closes.
fn backdrop_fade(switcher: &WindowSwitcher) -> ShaderStage {
    shader_stage("./shaders/backdrop-fade.frag").uniform("strength", switcher.backdrop_strength())
}

fn backdrop_blur(switcher: &WindowSwitcher) -> Effect {
    Effect::new(backdrop_source())
        .capture_padding(24)
        .invalidate(Invalidate::on_source_damage_box(8))
        .preserve_alpha()
        .stage(dual_kawase_blur(4, 2))
        .stage(backdrop_fade(switcher))
}

/// Where a (non-fullscreen) window sits in the stack; higher is on top.
fn window_z_index(stack_z_index: i32, window: Window) -> i32 {
    if !window.state(&WINDOW_STATE_WORKSPACE_TILED).get() {
        return stack_z_index;
    }
    let offset = stack_z_index.clamp(-WINDOW_STACK_Z_INDEX_RANGE, WINDOW_STACK_Z_INDEX_RANGE);
    if !window.state(&WINDOW_STATE_TILED).get() {
        FLOATING_WINDOW_Z_INDEX_BASE + offset
    } else if window.state(&WINDOW_STATE_TILE_REORDERING).get() {
        REORDERING_TILED_WINDOW_Z_INDEX
    } else if window.is_focused().get() {
        FOCUSED_TILED_WINDOW_Z_INDEX
    } else {
        offset
    }
}

/// The blur clipped to the surface's own alpha, so its transparency has to
/// survive the finish pass.
fn masked_blur(mask: Source, capture_padding: i32) -> Effect {
    Effect::new(backdrop_source())
        .capture_padding(capture_padding)
        .invalidate(Invalidate::on_source_damage_box(8))
        .preserve_alpha()
        .stage(dual_kawase_blur(4, 2))
        .stage(
            shader_stage("./shaders/layer-blur-mask.frag")
                .texture("layer_mask", mask)
                .uniform("opacity_threshold", 0.25)
                .uniform("mask_feather", 0.04),
        )
}

fn setup_effects(switcher: &WindowSwitcher, animation: &AnimationActivity) {
    // Blur behind the regions clients ask for (ext-background-effect). Off
    // while the window switcher is shown, then faded back in like the window
    // backdrops. Off while a window animation runs too: the blur would be
    // redone on every one of its frames.
    let background_blur = backdrop_blur(switcher);
    let blur_suspended = switcher.blur_suspended();
    let animation_running = animation.running();
    COMPOSITOR.effect.background_with(move || {
        (!blur_suspended.get() && !animation_running.get()).then(|| background_blur.clone())
    });

    let layer_blur_mask = SurfaceEffect::new(masked_blur(layer_source(), 24).partial_redraw(true));
    let island = island_glass();
    COMPOSITOR
        .effect
        .layer(move |layer| match layer.namespace.as_deref() {
            // Both draw only a translucent silhouette; the compositor recovers the
            // shape from its alpha.
            Some("liquid-island-qs" | "shoji-bar-3") => SurfaceEffects::behind(island.clone()),
            Some("no_blur") => SurfaceEffects::none(),
            _ if !wants_layer_blur(layer) => SurfaceEffects::none(),
            _ => SurfaceEffects::behind(layer_blur_mask.clone()),
        });

    let popup_blur = SurfaceEffect::new(masked_blur(popup_source(), 4 * 2 * 2 + 24 + 32));
    COMPOSITOR.effect.popup(move |popup| {
        if popup.parent_kind == PopupParentKindSnapshot::Window {
            SurfaceEffects::none()
        } else {
            SurfaceEffects::behind(popup_blur.clone())
        }
    });

    // GTK3 tooltips declare their whole rect opaque despite rounded corners;
    // Chromium-family clients repaint their shadow margins transparent black
    // once minimized while still declaring them opaque.
    COMPOSITOR.rendering.surface_policy(|surface| {
        let ignore = Some(SurfacePolicy {
            opaque_region: OpaqueRegionPolicy::Ignore,
        });
        match surface {
            SurfaceRef::Popup {
                parent_kind: PopupParentKindSnapshot::Layer,
                ..
            } => ignore,
            SurfaceRef::Toplevel(window) => {
                let app_id = window.app_id().get().unwrap_or_default().to_lowercase();
                let chromium = ["chrome", "chromium", "electron"]
                    .iter()
                    .any(|name| app_id.contains(name));
                let minimized = window.state(&WINDOW_STATE_MINIMIZED).get()
                    || window.state(&WINDOW_STATE_MINIMIZE_VISUAL_IDLE).get();
                (chromium && minimized).then_some(ignore).flatten()
            }
            SurfaceRef::Popup { .. } => None,
        }
    });
}

fn setup_events(wm: &WindowManager, ipc: &Ipc, drag_tabs: &DragTabs) {
    let on = |f: fn(&mut window_manager::HybridWindowManager, Window), broadcast: bool| {
        let ipc = ipc.clone();
        move |window: Window| {
            ipc.wm.with(|wm| f(wm, window));
            if broadcast {
                ipc.schedule_workspace_broadcast();
            }
        }
    };
    COMPOSITOR
        .event
        .on_open(on(|wm, window| wm.on_open(window), false));
    COMPOSITOR
        .event
        .on_initial_configure(on(|wm, window| wm.on_initial_configure(window), false));
    COMPOSITOR
        .event
        .on_first_commit(on(|wm, window| wm.on_first_commit(window), true));
    COMPOSITOR
        .event
        .on_start_close(on(|wm, window| wm.on_start_close(window), true));
    COMPOSITOR
        .event
        .on_close(on(|wm, window| wm.on_close(window), true));
    drag_tabs.forget_closed_windows();
    ipc.broadcast_title_changes();

    {
        let ipc = ipc.clone();
        COMPOSITOR.event.on_focus(move |window, focused| {
            ipc.wm.with(|wm| {
                wm.on_focus(window, focused);
                if focused {
                    wm.record_focus(window);
                }
            });
            // On loss of focus too: when the unfocus lands in a later turn
            // than the gain, a gain-only broadcast snapshots BOTH windows as
            // focused and nothing ever corrects it, so the dock and bar keep
            // highlighting the previously focused window.
            ipc.schedule_workspace_broadcast();
        });
    }

    {
        let (ipc, drag_tabs) = (ipc.clone(), drag_tabs.clone());
        COMPOSITOR
            .event
            .on_pointer_move_async(move |event: &PointerMoveEventSnapshot| {
                drag_tabs.pointer_moved(event);
                ipc.wm.with(|wm| wm.on_pointer_move(event));
                // Dock proximity: only the monitor under the pointer can be
                // "inside"; the others report leave.
                for monitor in COMPOSITOR.output.list() {
                    let on_monitor = event.output_name.as_deref() == Some(monitor.as_str());
                    let inside = ipc.next_dock_proximity(
                        &monitor,
                        event.position.x,
                        event.position.y,
                        on_monitor,
                    );
                    ipc.update_dock_proximity(&monitor, inside);
                }
            });
    }
    {
        let ipc = ipc.clone();
        COMPOSITOR.event.on_gesture_swipe(move |event| {
            ipc.wm.with(|wm| wm.on_gesture_swipe(event));
            ipc.schedule_workspace_broadcast();
        });
    }
    {
        let ipc = ipc.clone();
        COMPOSITOR.event.on_output_change(move |event| {
            ipc.wm.with(|wm| wm.on_output_change(event));
            ipc.schedule_workspace_broadcast();
        });
    }
    for register in [
        |f: Box<dyn Fn(&shojiwm_rs::ssd::WaylandLayerSnapshot)>| {
            COMPOSITOR.event.on_create_layer(f)
        },
        |f: Box<dyn Fn(&shojiwm_rs::ssd::WaylandLayerSnapshot)>| {
            COMPOSITOR.event.on_update_layer(f)
        },
        |f: Box<dyn Fn(&shojiwm_rs::ssd::WaylandLayerSnapshot)>| {
            COMPOSITOR.event.on_destroy_layer(f)
        },
    ] {
        let wm = wm.clone();
        register(Box::new(move |_| {
            wm.with(|wm| wm.refresh_usable_area_layouts())
        }));
    }

    let ipc_event = ipc.clone();
    COMPOSITOR.event.on_window_resize(move |window, event| {
        ipc_event.wm.with(|wm| wm.on_window_resize(window, event));
        ipc_event.schedule_rects_broadcast();
    });
    let ipc_event = ipc.clone();
    COMPOSITOR.event.on_window_move(move |window, event| {
        ipc_event.wm.with(|wm| wm.on_window_move(window, event));
        ipc_event.schedule_rects_broadcast();
        // A drag can hand the window to another monitor's workspace; without
        // a broadcast the dock keeps listing it on the old output until some
        // unrelated event refreshes the view.
        if matches!(
            event.phase,
            WindowMovePhaseSnapshot::End | WindowMovePhaseSnapshot::Cancel
        ) {
            ipc_event.schedule_workspace_broadcast();
        }
    });
    // The view carries maximized and minimized per window (the bar's window
    // controls draw from it), so a change of either broadcasts.
    let ipc_event = ipc.clone();
    COMPOSITOR
        .event
        .on_window_maximize_request(move |window, event| {
            ipc_event
                .wm
                .with(|wm| wm.on_window_maximize_request(window, event));
            ipc_event.schedule_workspace_broadcast();
        });
    let ipc_event = ipc.clone();
    COMPOSITOR
        .event
        .on_window_minimize_request(move |window, event| {
            ipc_event
                .wm
                .with(|wm| wm.on_window_minimize_request(window, event));
            ipc_event.schedule_workspace_broadcast();
        });
    let wm_event = wm.clone();
    COMPOSITOR
        .event
        .on_window_fullscreen_request(move |window, event| {
            wm_event.with(|wm| wm.on_window_fullscreen_request(window, event))
        });
    let ipc = ipc.clone();
    COMPOSITOR
        .event
        .on_window_activate_request(move |window, event| {
            ipc.wm
                .with(|wm| wm.on_window_activate_request(window, event));
            ipc.schedule_workspace_broadcast();
        });
}

/// `COMPOSITOR.window.composition`: frame, drag tabs and placement.
fn setup_composition(
    wm: &WindowManager,
    switcher: &WindowSwitcher,
    animation: &AnimationActivity,
    drag_tabs: &DragTabs,
) {
    let wm = wm.clone();
    let switcher = switcher.clone();
    let (animation, drag_tabs) = (animation.clone(), drag_tabs.clone());
    COMPOSITOR.window.composition(move |window| {
        // Read in the body on purpose: these switch the whole structure, so a
        // change re-runs this function (like the TSX version).
        let decoration = window.decoration().get();
        let use_client_decoration = uses_client_decoration(&decoration);
        let fullscreen = window.state(&WINDOW_STATE_FULLSCREEN).get();
        let maximized = window.state(&WINDOW_STATE_MAXIMIZED).get();
        let is_terminal = matches!(window.app_id().get().as_deref(), Some("kitty" | "ghostty"));

        let rect = window.state(&WINDOW_STATE_RECT);
        let workspace_offset_y = window.state(&WINDOW_STATE_WORKSPACE_OFFSET_Y);
        let managed_rect = memo(move || {
            let rect = rect.get();
            Rect {
                y: rect.y + workspace_offset_y.get(),
                ..rect
            }
        });
        let force_rect_size =
            memo(move || window.is_resizable().get() && !window.is_transient().get());
        // Read fallibly: a window's stack slot is dropped as it closes, and a
        // last recompute can still come in the same turn.
        let stack_z_index = {
            let slot = wm.window_z_index(window);
            memo(move || slot.try_with(|z_index| *z_index).unwrap_or(0))
        };
        let z_index = memo(move || window_z_index(stack_z_index.get(), window));
        let minimize_visual_idle = window.state(&WINDOW_STATE_MINIMIZE_VISUAL_IDLE);
        let workspace_visible = window.state(&WINDOW_STATE_WORKSPACE_VISIBLE);
        let tile_dragging = window.state(&WINDOW_STATE_TILE_DRAGGING);
        let inactive = memo(move || {
            minimize_visual_idle.get() || (!workspace_visible.get() && !tile_dragging.get())
        });

        let managed = ManagedWindow::new()
            .rect(managed_rect)
            .visible_outputs(window.state(&WINDOW_STATE_VISIBLE_OUTPUTS))
            .opacity(window.state(&WINDOW_STATE_WORKSPACE_OPACITY))
            .force_rect_size(force_rect_size)
            // Clients draw square corners and no shadow of their own.
            .tiled(true)
            .idle(inactive)
            .interactive(inactive.map(|inactive| !inactive));

        // Fullscreen: no chrome at all, so the tty backend can scan the
        // client buffer out directly. No tearing: since 1/9/2026 direct
        // scanout engages in ordinary use, and the TV at 60 Hz is easy to
        // outrun, so it tore visibly. Turn it on per app if wanted.
        if fullscreen {
            drag_tabs.hide(window);
            return managed
                .z_index(FULLSCREEN_Z_INDEX)
                .allow_tearing(false)
                .child(ClientWindow::new());
        }

        // Proustite's red and redDim.
        let border_color = window.is_focused().map(|focused| {
            if *focused {
                hex("#e0263c")
            } else {
                hex("#8f1e2d")
            }
        });
        // A maximized window with its own decorations fills the output: a
        // border, corners and a shadow would only inset its client area.
        let bare = memo(move || use_client_decoration && window.is_maximized().get());
        // A soft drop shadow under the frame; the focused window floats a bit
        // higher. The window selected in the window switcher glows white
        // instead (it fits in the switcher's texture margin).
        let selected_window_id = switcher.selected_window_id();
        let window_shadow = memo(move || {
            if bare.get() {
                Vec::new()
            } else if selected_window_id.with(|id| id.as_deref() == Some(&*window.id())) {
                vec![BoxShadow {
                    spread: 4.0,
                    ..shadow(0.0, 0.0, 28.0, hex("#ffffffd0"))
                }]
            } else if window.is_focused().get() {
                vec![BoxShadow {
                    spread: -2.0,
                    ..shadow(0.0, 10.0, 32.0, hex("#00000090"))
                }]
            } else {
                vec![BoxShadow {
                    spread: -2.0,
                    ..shadow(0.0, 4.0, 16.0, hex("#00000060"))
                }]
            }
        });
        let frame = |radius: f64| {
            let width = move || if bare.get() { 0.0 } else { WINDOW_BORDER_PX };
            WindowBorder::new()
                .style(
                    Style::new()
                        .border_all(memo(move || Border::new(width(), border_color.get())))
                        .border_radius(memo(move || if bare.get() { 0.0 } else { radius }))
                        .box_shadow(window_shadow)
                        .background(hex("#10131900"))
                        .padding(0.0),
                )
                .resize_hit_area(8, 14)
        };

        // Client-side decorations: just the border.
        if use_client_decoration {
            drag_tabs.hide(window);
            return managed
                .z_index(z_index)
                .child(frame(WINDOW_CORNER_RADIUS).child(ClientWindow::new()));
        }

        // No backdrop effects while the window switcher shows the windows as
        // textures: there is nothing under a window there to blur. None while
        // a window animation runs either: the blur would be redone on every
        // one of its frames. Read here on purpose: it switches the structure.
        let blur_suspended = switcher.blur_suspended().get() || animation.running().get();
        let contents = Flex::row().child(decorated_contents(
            is_terminal,
            (!blur_suspended).then_some(&switcher),
        ));

        // Maximized: no chrome at all, edge to edge in the usable area.
        // Without the halo a maximized window cannot be dragged by the
        // pointer; unmaximize re-centres it, so it can never get stuck.
        if maximized {
            drag_tabs.hide(window);
            return managed.z_index(stack_z_index).child(contents);
        }

        managed.z_index(z_index).child(drag_tabs.around(
            window,
            managed_rect,
            frame(WINDOW_CORNER_RADIUS).child(contents),
        ))
    });
}

/// Window corner rounding. The drag tabs keep their travel to the flat part
/// of each edge, between the corner arcs.
const WINDOW_CORNER_RADIUS: f64 = 10.0;

/// Client area of a server-side decorated window. Without `blur` (the window
/// switcher is open, or a window animation runs) there are no backdrop
/// effects.
fn decorated_contents(is_terminal: bool, blur: Option<&WindowSwitcher>) -> Element {
    if is_terminal {
        let Some(switcher) = blur else {
            return ClientWindow::new();
        };
        // Terminals are translucent: the whole window sits on liquid glass.
        let background = Effect::new(backdrop_source())
            .capture_padding(24)
            .invalidate(Invalidate::on_source_damage_box(8))
            .preserve_alpha()
            .stage(dual_kawase_blur(4, 2))
            .stage(
                shader_stage("./shaders/liquid-glass.frag")
                    // Follow the window's rounded corners.
                    .uniform("glass_radius_px", -1.0)
                    .uniform("distortion_depth", 0.2)
                    .uniform("distortion_strength", 0.15)
                    .uniform("chromatic_shift_px", 3.0)
                    .uniform("glass_tint", 0.9),
            )
            .stage(backdrop_fade(switcher));
        return ShaderEffect::new(background)
            .direction(Direction::Column)
            .child(ClientWindow::new());
    }

    ClientWindow::new()
}

#[cfg(test)]
mod tests {
    //! Drives the ported config through the compositor's `RuntimeHandle`,
    //! the same calls `shojiwm_lib` makes, to exercise the window manager.

    use std::collections::BTreeMap;

    use shojiwm_rs::{
        RuntimeBoot, RuntimeHandle, RuntimeHost,
        cli::CommonArgs,
        ssd::{
            OutputModeSnapshot, OutputPositionSnapshot, WaylandOutputSnapshot,
            WaylandWindowSnapshot, WindowPositionSnapshot,
        },
    };

    use super::*;

    /// The TypeScript config's scenario tests, ported.
    mod parity;

    /// `outputs.get`, the display change on trial and the cursor fallback,
    /// end to end (revision 6).
    mod display_trial;

    pub(crate) fn output(name: &str, x: i32) -> WaylandOutputSnapshot {
        WaylandOutputSnapshot {
            name: name.into(),
            description: None,
            make: None,
            model: None,
            serial: None,
            connector: Some(name.into()),
            enabled: true,
            resolution: Some(OutputModeSnapshot {
                width: 1920,
                height: 1080,
                refresh_rate: 60.0,
                clock_khz: None,
            }),
            position: OutputPositionSnapshot { x, y: 0 },
            scale: 1.0,
            transform: Default::default(),
            available_modes: Vec::new(),
            subpixel: Default::default(),
            detected_subpixel: Default::default(),
            hdr_supported: false,
            hdr_capabilities: None,
            hdr: None,
            vrr_supported: false,
            hdmi: None,
        }
    }

    fn window(id: &str, focused: bool) -> WaylandWindowSnapshot {
        WaylandWindowSnapshot {
            pid: None,
            output_name: None,
            plasma: None,
            minimized_geometry: None,
            foreign_toplevel_id: None,
            tag: None,
            content_type: None,
            id: id.into(),
            title: format!("window {id}"),
            app_id: Some("org.example.App".into()),
            position: WindowPositionSnapshot {
                x: 100.0,
                y: 100.0,
                width: 800.0,
                height: 600.0,
            },
            rect: Default::default(),
            is_focused: focused,
            is_floating: true,
            is_maximized: false,
            is_fullscreen: false,
            is_xwayland: false,
            decoration: Default::default(),
            size_constraints: Default::default(),
            is_resizable: true,
            is_transient: false,
            parent_id: None,
            icon: None,
            interaction: Default::default(),
        }
    }

    fn start() -> RuntimeHandle {
        let dir =
            std::env::temp_dir().join(format!("shojiwm-default-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Held until the config is enabled, which binds its IPC socket from
        // these: unlocked, a parity session could bind here, or this config
        // in a parity session's directory.
        let _environment = parity::lock_environment();
        // SAFETY: every test sets the environment under that lock.
        unsafe {
            std::env::set_var("XDG_RUNTIME_DIR", &dir);
            std::env::set_var("WAYLAND_DISPLAY", "test-display");
        }
        // Never written: the default settings, desktops on.
        settings::read_from_for_tests(dir.join("minka-settings.json"));
        let args = CommonArgs::parse(&[], &[]);
        let launcher = ConfigBuilder::new(setup).asset_root(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/examples/default_config/assets"
        ));
        let mut runtime =
            RuntimeBoot::new(Box::new(launcher), &args).launch(RuntimeHost::detached());
        runtime.preload().unwrap();
        runtime.enable().unwrap();
        runtime.sync_display_state(BTreeMap::from([("DP-1".to_owned(), output("DP-1", 0))]));
        runtime
    }

    /// Run timers and animations until nothing is pending.
    fn settle(runtime: &mut RuntimeHandle, now: &mut f64, ids: &[&str]) {
        for _ in 0..200 {
            *now += 16.0;
            let tick = runtime.scheduler_tick(*now).unwrap();
            for id in ids {
                runtime
                    .evaluate_cached_window(id, None, *now as u64, false)
                    .unwrap();
            }
            if tick.next_poll_in_ms.is_none() {
                return;
            }
        }
    }

    #[test]
    fn floating_then_tiled_layout() {
        let mut runtime = start();
        let mut now = 1000.0;

        // A new window: initial configure (deferred while floating), then its
        // first commit centres it on the output.
        runtime
            .evaluate_window_preview(&window("w1", true), now as u64)
            .unwrap();
        let evaluation = runtime
            .evaluate_window(&window("w1", true), now as u64)
            .unwrap();
        let rect = evaluation.managed_window.rect.expect("managed rect");
        let chrome = EDGE_DRAG_HALO_PX + WINDOW_BORDER_PX;
        assert_eq!(rect.width, 800.0 + chrome * 2.0);
        assert_eq!(rect.x, (1920.0 - rect.width) / 2.0);
        assert!(
            evaluation
                .actions
                .iter()
                .any(|action| action.channel.is_none() && action.animation.is_some()),
            "the open animation rides along: {:?}",
            evaluation.actions
        );

        // Tile the workspace: the window becomes a tile in the viewport.
        let toggled = runtime
            .invoke_key_binding("toggle-tiling-mode", now as u64)
            .unwrap();
        assert!(toggled.invoked);
        assert!(toggled.dirty_window_ids.contains(&"w1".to_owned()));
        let cached = runtime
            .evaluate_cached_window("w1", None, now as u64, false)
            .unwrap();
        let tiled = cached.managed_window.rect.unwrap();
        assert_eq!(tiled.y, 12.0);
        assert_eq!(tiled.height, 1080.0 - 24.0);
        assert!(cached.managed_window.tiled);
        settle(&mut runtime, &mut now, &["w1"]);

        // A second window joins the row after the focused one.
        runtime
            .evaluate_window_preview(&window("w2", false), now as u64)
            .unwrap();
        runtime
            .evaluate_window(&window("w2", false), now as u64)
            .unwrap();
        settle(&mut runtime, &mut now, &["w1", "w2"]);
        let first = runtime
            .evaluate_cached_window("w1", None, now as u64, true)
            .unwrap();
        let second = runtime
            .evaluate_cached_window("w2", None, now as u64, true)
            .unwrap();
        let (first, second) = (
            first.managed_window.rect.unwrap(),
            second.managed_window.rect.unwrap(),
        );
        assert!(second.x > first.x, "{first:?} {second:?}");

        // Keyboard navigation and workspace switching run without trouble.
        for binding in [
            "tile-focus-left",
            "tile-focus-right",
            "tile-focus-left-or-monitor",
            "tile-focus-right-or-monitor",
            "tile-move-left",
            "workspace-next",
            "workspace-prev",
        ] {
            assert!(
                runtime
                    .invoke_key_binding(binding, now as u64)
                    .unwrap()
                    .invoked
            );
            settle(&mut runtime, &mut now, &["w1", "w2"]);
        }

        // Closing: the close animation's duration is declared.
        let close = runtime.start_close("w2", now as u64).unwrap();
        assert_eq!(close.close_animation_duration_ms, Some(500));
        settle(&mut runtime, &mut now, &["w1", "w2"]);
        runtime.window_closed("w2").unwrap();
        settle(&mut runtime, &mut now, &["w1"]);
    }

    fn collect<'a>(
        node: &'a shojiwm_rs::ssd::DecorationNode,
        out: &mut Vec<&'a shojiwm_rs::ssd::DecorationNode>,
    ) {
        out.push(node);
        for child in &node.children {
            collect(child, out);
        }
    }

    #[test]
    fn decoration_reacts_to_focus() {
        let mut runtime = start();
        let focused = runtime.evaluate_window(&window("w1", true), 1).unwrap();
        let unfocused = runtime.evaluate_window(&window("w1", false), 2).unwrap();
        // The window border, inside the drag halo.
        let border = |node: &shojiwm_rs::ssd::DecorationNode| {
            let mut nodes = Vec::new();
            collect(node, &mut nodes);
            nodes
                .iter()
                .find_map(|node| node.style.border)
                .expect("a bordered node")
                .color
        };
        assert_eq!(border(&focused.node), hex("#e0263c"));
        assert_eq!(border(&unfocused.node), hex("#8f1e2d"));
    }

    #[test]
    fn hovering_the_halo_reveals_that_edges_drag_tab() {
        use shojiwm_rs::ssd::{DecorationNode, DecorationNodeKind};

        // Visibility of the four drag tabs: top, bottom, left, right.
        fn tabs(node: &DecorationNode) -> Vec<bool> {
            let mut nodes = Vec::new();
            collect(node, &mut nodes);
            nodes
                .iter()
                .filter(|node| matches!(node.kind, DecorationNodeKind::Image(_)))
                .map(|node| node.style.visible.unwrap_or(true))
                .collect()
        }

        let mut runtime = start();
        let snapshot = window("w1", true);
        let evaluation = runtime.evaluate_window(&snapshot, 1000).unwrap();
        assert_eq!(tabs(&evaluation.node), [false; 4]);
        let mut nodes = Vec::new();
        collect(&evaluation.node, &mut nodes);
        // The four hover strips of the halo, in the same order.
        let strips: Vec<_> = nodes
            .iter()
            .filter_map(|node| node.interaction.hover_change.clone())
            .collect();
        assert_eq!(strips.len(), 4, "one hover strip per edge");

        runtime
            .invoke_handler("w1", &strips[2].true_handler, 1000)
            .unwrap();
        let hovered = runtime.evaluate_window(&snapshot, 1010).unwrap();
        assert_eq!(
            tabs(&hovered.node),
            [false, false, true, false],
            "only the left tab shows"
        );

        runtime
            .invoke_handler("w1", &strips[2].false_handler, 1020)
            .unwrap();
        let left = runtime.evaluate_window(&snapshot, 1030).unwrap();
        assert_eq!(
            tabs(&left.node),
            [false; 4],
            "leaving the strip hides the tab"
        );

        // A recompose (here the app id changing) keeps the hover: the
        // compositor sends no new hover-enter for a strip never left.
        runtime
            .invoke_handler("w1", &strips[0].true_handler, 1040)
            .unwrap();
        let renamed = WaylandWindowSnapshot {
            app_id: Some("org.example.Renamed".into()),
            ..snapshot.clone()
        };
        let recomposed = runtime.evaluate_window(&renamed, 1050).unwrap();
        assert_eq!(
            tabs(&recomposed.node),
            [true, false, false, false],
            "the top tab stays"
        );

        // A branch without the halo drops it, so it does not come back with it.
        let maximized = WaylandWindowSnapshot {
            is_maximized: true,
            ..renamed.clone()
        };
        runtime
            .window_maximize_request(
                &maximized,
                &shojiwm_rs::ssd::WindowMaximizeRequestEventSnapshot {
                    maximized: true,
                    source: shojiwm_rs::ssd::WindowStateRequestSourceSnapshot::ClientCsd,
                    timestamp: 1060,
                },
                1060,
            )
            .unwrap();
        runtime.evaluate_window(&maximized, 1070).unwrap();
        runtime
            .window_maximize_request(
                &renamed,
                &shojiwm_rs::ssd::WindowMaximizeRequestEventSnapshot {
                    maximized: false,
                    source: shojiwm_rs::ssd::WindowStateRequestSourceSnapshot::ClientCsd,
                    timestamp: 1080,
                },
                1080,
            )
            .unwrap();
        let restored = runtime.evaluate_window(&renamed, 1090).unwrap();
        assert_eq!(
            tabs(&restored.node),
            [false; 4],
            "no stale tab after maximize"
        );
    }

    /// The drag card: the badge follows the action, and a refused drop flies
    /// back to the origin, fades out and is disposed of.
    #[test]
    fn drag_card_flies_back_after_a_refused_drop() {
        use shojiwm_lib::dnd::{DndEventSnapshot, DragSnapshot, DragViewCommand};
        use shojiwm_rs::{
            HostMessage,
            dnd::{DragDevice, DragEndKind, DragPoint},
            ssd::{DecorationNode, DecorationNodeKind},
        };

        let host = RuntimeHost::detached();
        let args = CommonArgs::parse(&[], &[]);
        let launcher = ConfigBuilder::new(|| crate::drag_and_drop::install_drag_and_drop())
            .asset_root(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/examples/default_config/assets"
            ));
        let mut runtime = RuntimeBoot::new(Box::new(launcher), &args).launch(host.clone());
        runtime.preload().unwrap();
        runtime.enable().unwrap();
        let commands = || -> Vec<DragViewCommand> {
            std::iter::from_fn(|| host.pop())
                .filter_map(|message| match message {
                    HostMessage::DragView(command) => Some(command),
                    _ => None,
                })
                .collect()
        };
        fn labels(node: &DecorationNode, out: &mut Vec<String>) {
            if let DecorationNodeKind::Label(label) = &node.kind {
                out.push(label.text.clone());
            }
            node.children.iter().for_each(|child| labels(child, out));
        }
        let content_labels = |commands: &[DragViewCommand]| {
            commands.iter().rev().find_map(|command| match command {
                DragViewCommand::Content {
                    content: Some(tree),
                    ..
                } => {
                    let mut out = Vec::new();
                    labels(tree, &mut out);
                    Some(out)
                }
                _ => None,
            })
        };
        let last_props = |commands: &[DragViewCommand]| {
            commands.iter().rev().find_map(|command| match command {
                DragViewCommand::Props { props, .. } => Some(*props),
                _ => None,
            })
        };

        commands();
        let start = DndEventSnapshot::Start {
            drag: DragSnapshot {
                id: 1,
                mime_types: vec!["text/uri-list".into()],
                actions: Default::default(),
                action: DragAction::None,
                source_window_id: None,
                target_window_id: None,
                device: DragDevice::Pointer,
                origin: DragPoint { x: 100.0, y: 200.0 },
                icon: None,
            },
        };
        runtime.dnd_event(&start, 1000).unwrap();
        let sent = commands();
        assert_eq!(content_labels(&sent), Some(vec!["File".to_string()]));
        let props = last_props(&sent).unwrap();
        assert_eq!(props.anchor, DragViewAnchor::Pointer);
        assert!(
            (props.scale - 0.85).abs() < 1e-6 && props.opacity == 0.0,
            "{props:?}"
        );

        let mut now = 1000.0;
        for _ in 0..20 {
            now += 16.0;
            runtime.scheduler_tick(now).unwrap();
        }
        let props = last_props(&commands()).unwrap();
        assert!(
            props.opacity == 1.0 && props.scale == 1.0,
            "popped in: {props:?}"
        );

        let update = DndEventSnapshot::Update {
            drag_id: 1,
            action: DragAction::Copy,
            target_window_id: None,
            icon: None,
        };
        runtime.dnd_event(&update, now as u64).unwrap();
        assert_eq!(
            content_labels(&commands()),
            Some(vec!["+".to_string(), "File".to_string()])
        );

        let end = DndEventSnapshot::End {
            drag_id: 1,
            kind: DragEndKind::Dropped,
            accepted: false,
            target_window_id: None,
            position: DragPoint { x: 500.0, y: 600.0 },
        };
        runtime.dnd_event(&end, now as u64).unwrap();
        let props = last_props(&commands()).unwrap();
        assert_eq!(
            (props.anchor, props.x, props.y),
            (DragViewAnchor::Global, 500.0, 600.0)
        );
        let mut disposed = false;
        let mut last = props;
        for _ in 0..40 {
            now += 16.0;
            runtime.scheduler_tick(now).unwrap();
            let sent = commands();
            if let Some(props) = last_props(&sent) {
                last = props;
            }
            if sent
                .iter()
                .any(|command| matches!(command, DragViewCommand::Dispose { .. }))
            {
                disposed = true;
                break;
            }
        }
        assert!(disposed, "the view goes once it flew back");
        assert!(
            (last.x - 100.0).abs() < 1.0 && (last.y - 200.0).abs() < 1.0,
            "back at the origin: {last:?}"
        );
        assert!(last.opacity < 0.01, "faded out: {last:?}");
    }
}
