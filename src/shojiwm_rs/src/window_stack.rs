//! Stacking order of windows (`createWindowStack`): a z-index signal per
//! window that compositions read, kept in raise/lower order.

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use crate::{
    reactive::{ReadSignal, Scope, Signal, untrack},
    window::Window,
};

/// Where [`WindowStack::add`] puts a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    Front,
    Back,
}

struct Inner {
    base: i32,
    step: i32,
    order: Vec<Window>,
    z_index: HashMap<Window, Signal<i32>>,
    scope: Scope,
}

/// A front-to-back ordering of windows. Clone it to share.
#[derive(Clone)]
pub struct WindowStack(Rc<RefCell<Inner>>);

impl Default for WindowStack {
    fn default() -> Self {
        Self::new(0, 1)
    }
}

impl WindowStack {
    pub fn new(base_z_index: i32, step: i32) -> Self {
        Self(Rc::new(RefCell::new(Inner {
            base: base_z_index,
            step,
            order: Vec::new(),
            z_index: HashMap::new(),
            scope: untrack(Scope::root),
        })))
    }

    fn signal(&self, window: Window) -> Signal<i32> {
        let mut inner = self.0.borrow_mut();
        let (base, scope) = (inner.base, inner.scope);
        *inner
            .z_index
            .entry(window)
            .or_insert_with(|| scope.signal(base))
    }

    fn value(&self, window: Window) -> i32 {
        let inner = self.0.borrow();
        inner
            .z_index
            .get(&window)
            .map(|signal| signal.get_untracked())
            .unwrap_or(inner.base)
    }

    fn move_to(&self, window: Window, placement: Placement) {
        let signal = self.signal(window);
        let next = {
            let mut inner = self.0.borrow_mut();
            let current = inner
                .order
                .iter()
                .position(|candidate| *candidate == window);
            let target = match placement {
                Placement::Front => inner.order.len().saturating_sub(1),
                Placement::Back => 0,
            };
            if current.is_some() && current == Some(target) {
                return;
            }
            inner.order.retain(|candidate| *candidate != window);
            let edge = match placement {
                Placement::Front => inner.order.last(),
                Placement::Back => inner.order.first(),
            }
            .copied();
            let next = match edge {
                None => inner.base,
                Some(edge) => {
                    let edge_value = inner
                        .z_index
                        .get(&edge)
                        .map(|signal| signal.get_untracked())
                        .unwrap_or(inner.base);
                    match placement {
                        Placement::Front => edge_value + inner.step,
                        Placement::Back => edge_value - inner.step,
                    }
                }
            };
            match placement {
                Placement::Front => inner.order.push(window),
                Placement::Back => inner.order.insert(0, window),
            }
            next
        };
        signal.set(next);
    }

    pub fn add(&self, window: Window, placement: Placement) {
        self.move_to(window, placement);
    }

    pub fn remove(&self, window: Window) {
        let mut inner = self.0.borrow_mut();
        inner.order.retain(|candidate| *candidate != window);
        if let Some(signal) = inner.z_index.remove(&window) {
            signal.dispose();
        }
    }

    pub fn has(&self, window: Window) -> bool {
        self.0.borrow().order.contains(&window)
    }

    pub fn raise(&self, window: Window) {
        self.move_to(window, Placement::Front);
    }

    pub fn lower(&self, window: Window) {
        self.move_to(window, Placement::Back);
    }

    /// The window's z-index, as a signal a composition can bind.
    pub fn z_index(&self, window: Window) -> ReadSignal<i32> {
        self.signal(window).read_only()
    }

    pub fn z_index_value(&self, window: Window) -> i32 {
        self.value(window)
    }

    /// Back to front.
    pub fn windows(&self) -> Vec<Window> {
        self.0.borrow().order.clone()
    }

    pub fn front(&self) -> Option<Window> {
        self.0.borrow().order.last().copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The stack never looks a window up, so a bare handle will do.
    fn window(slot: u32) -> Window {
        Window {
            slot,
            generation: 0,
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum Move {
        Raise,
        Lower,
        Remove,
    }

    #[test]
    fn z_indices_rise_from_back_to_front_after_any_moves() {
        const MOVES: [Move; 3] = [Move::Raise, Move::Lower, Move::Remove];
        const LENGTH: u32 = 5;
        // Every sequence of five moves of three windows, against a plain list.
        for sequence in 0..9_usize.pow(LENGTH) {
            let stack = WindowStack::new(10, 5);
            let mut expected: Vec<u32> = Vec::new();
            let mut moves = Vec::new();
            for turn in 0..LENGTH {
                let choice = sequence / 9_usize.pow(turn) % 9;
                let (slot, action) = ((choice / 3) as u32, MOVES[choice % 3]);
                moves.push((action, slot));
                expected.retain(|other| *other != slot);
                match action {
                    Move::Raise => {
                        stack.raise(window(slot));
                        expected.push(slot);
                    }
                    Move::Lower => {
                        stack.lower(window(slot));
                        expected.insert(0, slot);
                    }
                    Move::Remove => stack.remove(window(slot)),
                }

                let windows = stack.windows();
                let order: Vec<u32> = windows.iter().map(|window| window.slot).collect();
                assert_eq!(order, expected, "{moves:?}");
                assert_eq!(stack.front(), windows.last().copied(), "{moves:?}");
                // Two windows on one z-index would be drawn in either order.
                let z_indices: Vec<i32> = windows
                    .iter()
                    .map(|window| stack.z_index_value(*window))
                    .collect();
                assert!(
                    z_indices.is_sorted_by(|below, above| below < above),
                    "{moves:?} gave {z_indices:?}"
                );
            }
        }
    }

    #[test]
    fn a_reader_hears_only_of_moves_of_its_own_window() {
        let stack = WindowStack::new(100, 10);
        let (terminal, dialog, browser) = (window(0), window(1), window(2));

        // A composition may ask before the window is in the stack.
        let z_index = stack.z_index(browser);
        assert!(!stack.has(browser));
        let seen = Rc::new(RefCell::new(Vec::new()));
        let scope = Scope::root();
        scope.effect({
            let seen = Rc::clone(&seen);
            move || seen.borrow_mut().push(z_index.get())
        });

        stack.add(terminal, Placement::Front);
        stack.add(dialog, Placement::Front);
        stack.add(browser, Placement::Front);
        assert_eq!(*seen.borrow(), [100, 120]);

        // In front already: it stays put, though the dialog left a gap below.
        stack.remove(dialog);
        stack.raise(browser);
        stack.raise(terminal);
        assert_eq!(*seen.borrow(), [100, 120]);

        stack.raise(browser);
        stack.lower(browser);
        assert_eq!(*seen.borrow(), [100, 120, 140, 120]);
        scope.dispose();
    }

    #[test]
    fn a_removed_window_takes_its_z_index_with_it() {
        let stack = WindowStack::default();
        let (terminal, browser) = (window(0), window(1));
        stack.add(terminal, Placement::Front);
        stack.add(browser, Placement::Front);
        let z_index = stack.z_index(browser);
        assert_eq!(z_index.try_with(|z_index| *z_index), Some(1));

        stack.remove(browser);
        assert!(!stack.has(browser));
        assert_eq!(stack.front(), Some(terminal));
        assert_eq!(stack.z_index_value(browser), 0);
        // A plain `get` would panic now: a composition that can outlive the
        // window's place in the stack has to read it with `try_with`.
        assert_eq!(z_index.try_with(|z_index| *z_index), None);
    }
}
