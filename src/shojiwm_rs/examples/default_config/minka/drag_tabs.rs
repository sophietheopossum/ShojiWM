//! The frame of a window without decorations of its own, in place of a title
//! bar: a transparent halo around the border. The whole halo drags the
//! window, and hovering it reveals a tab at that edge.

use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    rc::Rc,
};

use shojiwm_rs::{prelude::*, ssd::PointerMoveEventSnapshot};

use crate::{
    Ipc, WINDOW_CORNER_RADIUS,
    window_manager::{EDGE_DRAG_HALO_PX, js_round},
};

const DRAG_TAB_LENGTH: f64 = 72.0;
const DRAG_TAB_THICKNESS: f64 = 12.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Edge {
    Top,
    Bottom,
    Left,
    Right,
}

/// The halo edge the pointer is on. Window state, so it outlives a
/// recompose (an app id or decoration change) like the TypeScript
/// composition's `useState`: the compositor sends no fresh hover-enter for a
/// strip the pointer never left.
static DRAG_HOVER_EDGE: WindowStateKey<Option<Edge>> =
    WindowStateKey::new("dragHoverEdge", |_| None);

/// The halo, and the global pointer position its tabs follow. `moves` is
/// bumped only while some window has a hovered edge, as the TypeScript
/// config does (its runtime re-evaluates every window when a signal nothing
/// reads is written). Here a write only reaches the signal's own readers,
/// so the gate just skips an empty flush.
#[derive(Clone)]
pub struct DragTabs {
    /// MinkaMon draws its leader lines to the tabs.
    ipc: Ipc,
    /// Always current, so a tab whose hover just started reads where the
    /// pointer is now.
    latest: Rc<Cell<(f64, f64)>>,
    /// Bumped on motion while an edge is hovered: tells hovered compositions
    /// that the pointer moved.
    moves: Signal<u64>,
    /// Windows with a hovered drag edge: only their compositions read the
    /// pointer.
    edge_hovered: Rc<RefCell<HashSet<String>>>,
}

/// `min(max, max(min, value))`, as the TypeScript wrote it: a value that is
/// not a number gives `min`.
fn clamp_to(value: f64, min: f64, max: f64) -> f64 {
    max.min(min.max(value))
}

impl DragTabs {
    pub fn new(ipc: &Ipc) -> Self {
        Self {
            ipc: ipc.clone(),
            latest: Rc::default(),
            moves: signal(0),
            edge_hovered: Rc::default(),
        }
    }

    /// Call on every pointer motion.
    pub fn pointer_moved(&self, event: &PointerMoveEventSnapshot) {
        self.latest.set((event.position.x, event.position.y));
        if !self.edge_hovered.borrow().is_empty() {
            self.moves.update(|moves| *moves += 1);
        }
    }

    /// Call once: a window that closes takes its hovered edge with it.
    pub fn forget_closed_windows(&self) {
        let tabs = self.clone();
        COMPOSITOR
            .event
            .on_close(move |window| tabs.set_edge_hovered(&window.id(), false));
    }

    /// Where the pointer is now. Inside a memo, re-runs it on pointer motion.
    fn pointer(&self) -> (f64, f64) {
        // Read for the dependency alone.
        self.moves.get();
        self.latest.get()
    }

    /// A window's drag-edge hover started or ended.
    fn set_edge_hovered(&self, window_id: &str, hovered: bool) {
        let mut windows = self.edge_hovered.borrow_mut();
        if hovered {
            windows.insert(window_id.to_owned());
        } else {
            windows.remove(window_id);
        }
    }

    /// For a composition without the halo. It never gets the halo's
    /// hover-leave, so it drops a stale hover itself. Otherwise pointer motion
    /// would stay signalled, MinkaMon would keep a ghost drag tab, and the old
    /// tab would come back with the halo.
    pub fn hide(&self, window: Window) {
        let id = window.id();
        let hovered = window.state(&DRAG_HOVER_EDGE);
        self.set_edge_hovered(&id, false);
        self.ipc.publish_drag_tab(&id, || None);
        if hovered.get_untracked().is_some() {
            hovered.set(None);
        }
    }

    /// `frame` inside the halo, with the tabs. `managed_rect` is the whole
    /// decoration's rect, halo included.
    ///
    /// The halo is decoration chrome: the SSD hit-test resolves clicks there
    /// to Move (the outer resize band wins for resize), so the whole ring
    /// drags the window. The tab is the visible affordance, and plain chrome
    /// too, so grabbing it drags as well. Chrome can't render above the client
    /// surface, which is why the tab lives outside the window instead of
    /// overlapping it.
    pub fn around(&self, window: Window, managed_rect: Memo<Rect>, frame: Element) -> Element {
        let id = window.id();
        let hovered = window.state(&DRAG_HOVER_EDGE);
        let edge_hover = |edge: Edge| {
            let (tabs, id) = (self.clone(), id.clone());
            move |inside: bool| {
                if inside {
                    hovered.set(Some(edge));
                } else if hovered.get_untracked() == Some(edge) {
                    hovered.set(None);
                }
                tabs.set_edge_hovered(&id, hovered.get_untracked().is_some());
            }
        };

        // Trapezium drag tabs (SVG assets, red stipple + border) on the
        // window border, centred on the pointer along the hovered edge. The
        // positions read the pointer only while their edge is hovered, so
        // idle windows never re-evaluate on mouse motion. Travel stops at the
        // corner arcs; a pinned tab stays visible (visibility follows the
        // hover strip, not the pointer) and draggable (the whole halo is
        // move chrome).
        let drag_tab_min = EDGE_DRAG_HALO_PX + WINDOW_CORNER_RADIUS;
        let drag_tab_x = {
            let tabs = self.clone();
            memo(move || {
                if !matches!(hovered.get(), Some(Edge::Top | Edge::Bottom)) {
                    return 0.0;
                }
                let rect = managed_rect.get();
                let max = drag_tab_min.max(rect.width - drag_tab_min - DRAG_TAB_LENGTH);
                let centred = js_round(tabs.pointer().0 - rect.x - DRAG_TAB_LENGTH / 2.0);
                clamp_to(centred, drag_tab_min, max)
            })
        };
        let drag_tab_y = {
            let tabs = self.clone();
            memo(move || {
                if !matches!(hovered.get(), Some(Edge::Left | Edge::Right)) {
                    return 0.0;
                }
                let rect = managed_rect.get();
                let max = drag_tab_min.max(rect.height - drag_tab_min - DRAG_TAB_LENGTH);
                let centred = js_round(tabs.pointer().1 - rect.y - DRAG_TAB_LENGTH / 2.0);
                clamp_to(centred, drag_tab_min, max)
            })
        };

        // Published to the workspace IPC view: the tab's layout-space rect
        // while an edge is hovered. Evaluated only when a view is built, and
        // read defensively, because the view can outlive this composition.
        self.ipc.publish_drag_tab(&id, move || {
            let edge = hovered.try_with(|edge| *edge).flatten()?;
            let rect = managed_rect.try_with(|rect| *rect)?;
            let tab_x = || drag_tab_x.try_with(|x| *x);
            let tab_y = || drag_tab_y.try_with(|y| *y);
            Some(match edge {
                Edge::Top => Rect::new(
                    rect.x + tab_x()?,
                    rect.y + EDGE_DRAG_HALO_PX - DRAG_TAB_THICKNESS,
                    DRAG_TAB_LENGTH,
                    DRAG_TAB_THICKNESS,
                ),
                Edge::Bottom => Rect::new(
                    rect.x + tab_x()?,
                    rect.y + rect.height - EDGE_DRAG_HALO_PX,
                    DRAG_TAB_LENGTH,
                    DRAG_TAB_THICKNESS,
                ),
                Edge::Left => Rect::new(
                    rect.x + EDGE_DRAG_HALO_PX - DRAG_TAB_THICKNESS,
                    rect.y + tab_y()?,
                    DRAG_TAB_THICKNESS,
                    DRAG_TAB_LENGTH,
                ),
                Edge::Right => Rect::new(
                    rect.x + rect.width - EDGE_DRAG_HALO_PX,
                    rect.y + tab_y()?,
                    DRAG_TAB_THICKNESS,
                    DRAG_TAB_LENGTH,
                ),
            })
        });

        let strip = |edge: Edge, style: Style| {
            Flex::column()
                .on_hover_change(edge_hover(edge))
                .style(style.absolute())
        };
        let tab = |src: &str, edge: Edge, style: Style| {
            Image::new(src).style(
                style
                    .absolute()
                    .visible(hovered.map(move |hovered| *hovered == Some(edge))),
            )
        };
        let halo = EDGE_DRAG_HALO_PX;
        let tab_inset = EDGE_DRAG_HALO_PX - DRAG_TAB_THICKNESS;

        // No `position` here: the halo box must NOT establish a containing
        // block, so its absolute children (strips and tabs) anchor to the
        // decoration root's full rect, the halo's outer edge, instead of the
        // padding-inset content box at the border.
        Flex::column()
            .style(Style::new().padding(halo))
            .child(frame)
            .child(strip(
                Edge::Top,
                Style::new().top(0.0).left(0.0).right(0.0).height(halo),
            ))
            .child(strip(
                Edge::Bottom,
                Style::new().bottom(0.0).left(0.0).right(0.0).height(halo),
            ))
            .child(strip(
                Edge::Left,
                Style::new().left(0.0).top(halo).bottom(halo).width(halo),
            ))
            .child(strip(
                Edge::Right,
                Style::new().right(0.0).top(halo).bottom(halo).width(halo),
            ))
            .child(tab(
                "./icons/drag-tab-top.svg",
                Edge::Top,
                Style::new()
                    .top(tab_inset)
                    .left(drag_tab_x)
                    .width(DRAG_TAB_LENGTH)
                    .height(DRAG_TAB_THICKNESS),
            ))
            .child(tab(
                "./icons/drag-tab-bottom.svg",
                Edge::Bottom,
                Style::new()
                    .bottom(tab_inset)
                    .left(drag_tab_x)
                    .width(DRAG_TAB_LENGTH)
                    .height(DRAG_TAB_THICKNESS),
            ))
            .child(tab(
                "./icons/drag-tab-left.svg",
                Edge::Left,
                Style::new()
                    .left(tab_inset)
                    .top(drag_tab_y)
                    .width(DRAG_TAB_THICKNESS)
                    .height(DRAG_TAB_LENGTH),
            ))
            .child(tab(
                "./icons/drag-tab-right.svg",
                Edge::Right,
                Style::new()
                    .right(tab_inset)
                    .top(drag_tab_y)
                    .width(DRAG_TAB_THICKNESS)
                    .height(DRAG_TAB_LENGTH),
            ))
    }
}
