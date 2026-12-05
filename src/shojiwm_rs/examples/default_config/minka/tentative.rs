//! A display change on trial, for MinkaConf's displays page (revision 6,
//! 29/11/2026): in effect at once, never saved here, and undone unless the
//! client that asked keeps it.
//!
//! ```text
//! displays.try    { displays: {...}, timeoutMs?: number }
//!                 -> { ok: true, token, timeoutMs, ignored: ["<name>: <error>"] }
//! displays.keep   { token?: number } -> { ok: true }
//! displays.undo   { token?: number } -> { ok: true, undone: bool }
//! displays.undone { token, reason: "deadline" }   (event, to the client that asked)
//! ```
//!
//! A refusal is `{ ok: false, error }` and changes nothing. The trial's
//! `displays` replace the settings' own in the output factory
//! (`settings::with_displays`), and only `displays` can be on trial.
//! `settings.get` never shows them. They are undone, back to the displays of
//! the settings last applied (which MinkaConf saved), when:
//! - the deadline passes: `timeoutMs` (12 s when absent, held to 1 to 30 s)
//!   after the watch first runs;
//! - the watch sees the connection that asked gone a second time, 250 to
//!   500 ms after it hangs up, so a crash or a kill undoes it too;
//! - that client sends `displays.undo`.
//!
//! `displays.keep` makes them the settings' displays, with nothing re-run.
//! A later `try`, from any client, replaces the change on trial and its
//! deadline, and undoing still goes back to the settings. A `settings.apply`
//! during a trial leaves the trial in effect, and its displays are what
//! undoing goes back to. The trial is dropped when the compositor stops: the
//! file never held it, so the next session starts from the file.
//!
//! The IPC server tells a config of no disconnect, so a watch polls
//! `IpcClient::is_alive` every 250 ms. It waits for a second sighting
//! because a request the client sent before hanging up can still be queued
//! when the first one is made: requests are handed over at the start of a
//! turn, before its timers run (shojiwm_rs adapter.rs:208-223), so by the
//! next run any such `keep` has been handled. The deadline is anchored at
//! the watch's first run, never in a handler: a handler runs before the
//! turn's clock moves (adapter.rs:1155, animation.rs:365-410), so its
//! `now_ms()` can be seconds old.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use serde_json::{Value, json};
use shojiwm_rs::{
    ipc::{IpcClient, IpcServer},
    prelude::*,
};

use super::{displays, js_numbers, settings};

const DEFAULT_TIMEOUT_MS: f64 = 12_000.0;
/// The compositor's cap on what a client may ask for.
const MIN_TIMEOUT_MS: f64 = 1_000.0;
const MAX_TIMEOUT_MS: f64 = 30_000.0;
/// How often the watch looks at the deadline and the connection.
const WATCH_MS: f64 = 250.0;

#[derive(Debug, Clone, Copy, PartialEq)]
struct Pending {
    token: u64,
    /// `IpcClient::id` of the client that asked.
    owner: u64,
    timeout_ms: f64,
    /// Set by the watch's first run.
    deadline_ms: Option<f64>,
    /// The watch has seen the owner gone once.
    gone_once: bool,
}

/// The bookkeeping, with no timers or IPC in it.
#[derive(Debug, Default)]
struct Trials {
    pending: Option<Pending>,
    next_token: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    NothingPending,
    Superseded,
    NotYours,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Undo {
    Asked,
    Deadline,
    Disconnected,
}

impl Undo {
    fn text(self) -> &'static str {
        match self {
            Self::Asked => "asked",
            Self::Deadline => "deadline",
            Self::Disconnected => "disconnected",
        }
    }
}

impl Trials {
    /// A new change on trial for `owner`, in place of any pending one.
    fn start(&mut self, owner: u64, timeout_ms: f64) -> u64 {
        self.next_token += 1;
        self.pending = Some(Pending {
            token: self.next_token,
            owner,
            timeout_ms,
            deadline_ms: None,
            gone_once: false,
        });
        self.next_token
    }

    /// Whether `caller` may end the pending change; `token` None means the
    /// one pending.
    fn check(&self, caller: u64, token: Option<u64>) -> Result<Pending, Refusal> {
        let pending = self.pending.ok_or(Refusal::NothingPending)?;
        if token.is_some_and(|token| token != pending.token) {
            return Err(Refusal::Superseded);
        }
        if pending.owner != caller {
            return Err(Refusal::NotYours);
        }
        Ok(pending)
    }

    /// End the pending change at `caller`'s request (keep or undo: the
    /// bookkeeping is the same). Its token, or why not.
    fn end(&mut self, caller: u64, token: Option<u64>) -> Result<u64, Refusal> {
        let pending = self.check(caller, token)?;
        self.pending = None;
        Ok(pending.token)
    }

    /// One run of the watch at `now_ms`: the change to undo now, if any.
    /// The deadline comes first.
    fn watch(&mut self, now_ms: f64, owner_alive: bool) -> Option<(u64, Undo)> {
        let pending = self.pending.as_mut()?;
        let deadline = *pending
            .deadline_ms
            .get_or_insert(now_ms + pending.timeout_ms);
        let undo = if now_ms >= deadline {
            Undo::Deadline
        } else if !owner_alive && pending.gone_once {
            Undo::Disconnected
        } else {
            pending.gone_once |= !owner_alive;
            return None;
        };
        let token = pending.token;
        self.pending = None;
        Some((token, undo))
    }

    /// The pending change as `caller` sees it at `now_ms`: its token, the
    /// time left, and whether it is the caller's.
    fn status(&self, now_ms: f64, caller: u64) -> Option<(u64, f64, bool)> {
        let pending = self.pending?;
        let remaining = pending.deadline_ms.map_or(pending.timeout_ms, |deadline| {
            (deadline - now_ms).clamp(0.0, pending.timeout_ms)
        });
        Some((pending.token, remaining, pending.owner == caller))
    }
}

/// `timeoutMs`: absent or null for the default, else milliseconds, held to
/// the compositor's cap.
fn timeout_ms(value: Option<&Value>) -> Result<f64, &'static str> {
    match value {
        None | Some(Value::Null) => Ok(DEFAULT_TIMEOUT_MS),
        Some(Value::Number(number)) => number
            .as_f64()
            .filter(|ms| *ms >= 0.0)
            .map(|ms| ms.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS))
            .ok_or("timeoutMs must be 0 or more milliseconds"),
        Some(_) => Err("timeoutMs must be a number of milliseconds"),
    }
}

/// `token`: absent or null for the change pending, else the number
/// `displays.try` answered.
fn token(params: &Value) -> Result<Option<u64>, &'static str> {
    match params.get("token") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_u64()
            .or_else(|| {
                number
                    .as_f64()
                    .filter(|token| token.fract() == 0.0 && *token >= 0.0)
                    .map(|token| token as u64)
            })
            .map(Some)
            .ok_or("token must be the number displays.try answered"),
        Some(_) => Err("token must be the number displays.try answered"),
    }
}

fn refused(error: &str) -> Value {
    json!({ "ok": false, "error": error })
}

/// Why the pending change is not the caller's to end. None when none is
/// pending: keep refuses that in its own words, and undo does not refuse
/// it.
fn refusal_text(refusal: Refusal) -> Option<&'static str> {
    match refusal {
        Refusal::NothingPending => None,
        Refusal::Superseded => Some("superseded by a later try"),
        Refusal::NotYours => Some("another client's change"),
    }
}

#[derive(Default)]
struct Glue {
    trials: RefCell<Trials>,
    /// The client that asked for the pending change.
    owner: RefCell<Option<IpcClient>>,
    watch: Cell<Option<TimerHandle>>,
}

/// The display change on trial, shared by its methods and `outputs.get`.
#[derive(Clone, Default)]
pub struct Tentative(Rc<Glue>);

impl Tentative {
    /// `outputs.get`'s `tentative`: null, or `{ token, remainingMs, yours }`.
    /// While a change is pending the watch moves the clock every 250 ms, so
    /// the time left is at most that stale.
    pub fn status(&self, caller: u64) -> Value {
        match self.0.trials.borrow().status(now_ms(), caller) {
            Some((token, remaining_ms, yours)) => json!({
                "token": token,
                "remainingMs": remaining_ms.round(),
                "yours": yours,
            }),
            None => Value::Null,
        }
    }

    fn try_change(&self, params: &Value, client: &IpcClient) -> Value {
        let Some(displays) = params
            .get("displays")
            .filter(|displays| displays.is_object())
        else {
            return refused("expected a displays object");
        };
        let timeout_ms = match timeout_ms(params.get("timeoutMs")) {
            Ok(timeout_ms) => timeout_ms,
            Err(error) => return refused(error),
        };
        if !client.is_alive() {
            return refused("the connection is closed");
        }
        // The factory logs these too, as it does for settings.apply.
        let (_, ignored) = displays::output_configs(displays, &displays::current_context());
        let token = self.0.trials.borrow_mut().start(client.id(), timeout_ms);
        *self.0.owner.borrow_mut() = Some(client.clone());
        settings::begin_trial(displays.clone());
        COMPOSITOR.output.reconfigure();
        self.arm_watch();
        tracing::info!(
            token,
            timeout_ms,
            client = client.id(),
            "displays.try: a display change on trial"
        );
        json!({ "ok": true, "token": token, "timeoutMs": timeout_ms, "ignored": ignored })
    }

    fn keep(&self, params: &Value, client: &IpcClient) -> Value {
        let token = match token(params) {
            Ok(token) => token,
            Err(error) => return refused(error),
        };
        let ended = self.0.trials.borrow_mut().end(client.id(), token);
        match ended {
            Ok(token) => {
                settings::end_trial(true);
                self.release();
                tracing::info!(token, "displays.keep: the change on trial is kept");
                json!({ "ok": true })
            }
            Err(refusal) => refused(refusal_text(refusal).unwrap_or("nothing to keep")),
        }
    }

    fn undo(&self, params: &Value, client: &IpcClient) -> Value {
        let token = match token(params) {
            Ok(token) => token,
            Err(error) => return refused(error),
        };
        let ended = self.0.trials.borrow_mut().end(client.id(), token);
        match ended {
            Ok(token) => {
                self.undone(token, Undo::Asked);
                json!({ "ok": true, "undone": true })
            }
            Err(refusal) => match refusal_text(refusal) {
                Some(why) => refused(why),
                // Already undone (the deadline, or never tried): what was
                // asked for holds.
                None => json!({ "ok": true, "undone": false }),
            },
        }
    }

    /// Back to the settings' displays.
    fn undone(&self, token: u64, reason: Undo) {
        settings::end_trial(false);
        let owner = self.release();
        COMPOSITOR.output.reconfigure();
        if reason == Undo::Deadline
            && let Some(owner) = owner.filter(IpcClient::is_alive)
        {
            owner.send(
                "displays.undone",
                json!({ "token": token, "reason": reason.text() }),
            );
        }
        tracing::info!(
            token,
            reason = reason.text(),
            "displays: the change on trial is undone"
        );
    }

    /// Stop the watch and forget the owner, once nothing is pending.
    fn release(&self) -> Option<IpcClient> {
        if let Some(watch) = self.0.watch.take() {
            watch.cancel();
        }
        self.0.owner.borrow_mut().take()
    }

    fn arm_watch(&self) {
        if self.0.watch.get().is_some_and(TimerHandle::is_pending) {
            return;
        }
        let tentative = self.clone();
        let watch = set_interval(WATCH_MS, move || tentative.watch());
        self.0.watch.set(Some(watch));
    }

    /// Inside a timer, so `now_ms()` is this tick's time.
    fn watch(&self) {
        let alive = self
            .0
            .owner
            .borrow()
            .as_ref()
            .is_some_and(IpcClient::is_alive);
        let due = self.0.trials.borrow_mut().watch(now_ms(), alive);
        match due {
            Some((token, reason)) => self.undone(token, reason),
            None if self.0.trials.borrow().pending.is_none() => {
                self.release();
            }
            None => {}
        }
    }

    /// The compositor is stopping: drop the trial without re-running the
    /// factory (a display message sent now has nothing to act on).
    fn drop_trial(&self) {
        self.0.trials.borrow_mut().pending = None;
        self.release();
        settings::end_trial(false);
    }
}

/// Registers `displays.try`, `displays.keep` and `displays.undo`.
pub fn serve_tentative(server: &IpcServer) -> Tentative {
    let tentative = Tentative::default();
    type Method = fn(&Tentative, &Value, &IpcClient) -> Value;
    let methods: [(&str, Method); 3] = [
        ("displays.try", Tentative::try_change),
        ("displays.keep", Tentative::keep),
        ("displays.undo", Tentative::undo),
    ];
    for (name, method) in methods {
        let tentative = tentative.clone();
        server.handle_with_client(name, move |params, client| {
            Ok(Some(js_numbers(method(&tentative, params, client))))
        });
    }
    {
        let tentative = tentative.clone();
        COMPOSITOR.on_disable(move |_| tentative.drop_trial());
    }
    tentative
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: u64 = 7;
    const B: u64 = 9;

    #[test]
    fn a_change_is_kept_or_undone_once() {
        let mut trials = Trials::default();
        let token = trials.start(A, 12_000.0);
        assert_eq!(trials.end(A, Some(token)), Ok(token));
        assert_eq!(trials.pending, None);
        assert_eq!(trials.end(A, Some(token)), Err(Refusal::NothingPending));
        assert_eq!(trials.end(A, None), Err(Refusal::NothingPending));
        // Without a token: the caller's own pending change.
        let token = trials.start(A, 12_000.0);
        assert_eq!(trials.end(A, None), Ok(token));
    }

    #[test]
    fn only_the_owner_ends_the_latest_change() {
        let mut trials = Trials::default();
        let first = trials.start(A, 12_000.0);
        assert_eq!(trials.end(B, Some(first)), Err(Refusal::NotYours));
        assert_eq!(trials.end(B, None), Err(Refusal::NotYours));
        assert_eq!(trials.end(A, Some(first + 100)), Err(Refusal::Superseded));
        assert_eq!(trials.pending.map(|p| p.token), Some(first), "unchanged");

        // A second try, by another client: the first token is stale.
        let second = trials.start(B, 5_000.0);
        assert_ne!(first, second);
        assert_eq!(trials.end(A, Some(first)), Err(Refusal::Superseded));
        assert_eq!(trials.end(A, None), Err(Refusal::NotYours));
        assert_eq!(trials.end(B, Some(first)), Err(Refusal::Superseded));
        assert_eq!(trials.end(B, Some(second)), Ok(second));
    }

    #[test]
    fn the_deadline_is_anchored_by_the_first_watch() {
        let mut trials = Trials::default();
        let token = trials.start(A, 1_000.0);
        assert_eq!(trials.status(0.0, A), Some((token, 1_000.0, true)));
        assert_eq!(trials.watch(5_000.0, true), None, "the anchor");
        assert_eq!(trials.status(5_400.0, B), Some((token, 600.0, false)));
        assert_eq!(trials.watch(5_999.0, true), None);
        assert_eq!(trials.watch(6_000.0, true), Some((token, Undo::Deadline)));
        assert_eq!(trials.pending, None);
        assert_eq!(trials.watch(6_250.0, true), None);
        assert_eq!(trials.status(6_250.0, A), None);
    }

    #[test]
    fn a_client_seen_gone_twice_is_undone() {
        let mut trials = Trials::default();
        let token = trials.start(A, 12_000.0);
        assert_eq!(trials.watch(0.0, false), None, "the first sighting");
        assert_eq!(
            trials.watch(250.0, false),
            Some((token, Undo::Disconnected))
        );

        // A new try forgets the sighting.
        trials.start(A, 12_000.0);
        assert_eq!(trials.watch(500.0, false), None);
        let token = trials.start(B, 12_000.0);
        assert_eq!(trials.watch(750.0, false), None);
        assert_eq!(
            trials.watch(1_000.0, false),
            Some((token, Undo::Disconnected))
        );

        // Both at once: the deadline is the reason.
        let token = trials.start(A, 1_000.0);
        assert_eq!(trials.watch(0.0, false), None);
        assert_eq!(trials.watch(1_000.0, false), Some((token, Undo::Deadline)));

        // Alive throughout: only the deadline.
        let token = trials.start(A, 1_000.0);
        assert_eq!(trials.watch(0.0, true), None);
        assert_eq!(trials.watch(250.0, true), None);
        assert_eq!(trials.watch(1_000.0, true), Some((token, Undo::Deadline)));
    }

    /// Nothing pending has no text of its own: keep says "nothing to keep",
    /// and undo answers that nothing was undone.
    #[test]
    fn only_a_change_that_is_pending_is_refused_with_a_reason() {
        assert_eq!(refusal_text(Refusal::NothingPending), None);
        assert_eq!(
            refusal_text(Refusal::Superseded),
            Some("superseded by a later try")
        );
        assert_eq!(
            refusal_text(Refusal::NotYours),
            Some("another client's change")
        );
    }

    #[test]
    fn timeouts_are_held_to_the_cap() {
        assert_eq!(timeout_ms(None), Ok(12_000.0));
        assert_eq!(timeout_ms(Some(&Value::Null)), Ok(12_000.0));
        assert_eq!(timeout_ms(Some(&json!(14_000))), Ok(14_000.0));
        assert_eq!(timeout_ms(Some(&json!(500))), Ok(1_000.0));
        assert_eq!(timeout_ms(Some(&json!(0))), Ok(1_000.0));
        assert_eq!(timeout_ms(Some(&json!(99_999))), Ok(30_000.0));
        assert_eq!(timeout_ms(Some(&json!(1.0e300))), Ok(30_000.0));
        // JSON carries no NaN or infinity, so these are the bad ones.
        for bad in [
            json!(-1),
            json!("12"),
            json!(true),
            json!([12_000]),
            json!({}),
        ] {
            assert!(timeout_ms(Some(&bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn tokens_are_whole_numbers_or_absent() {
        assert_eq!(token(&json!({})), Ok(None));
        assert_eq!(token(&Value::Null), Ok(None));
        assert_eq!(token(&json!({ "token": null })), Ok(None));
        assert_eq!(token(&json!({ "token": 3 })), Ok(Some(3)));
        assert_eq!(token(&json!({ "token": 3.0 })), Ok(Some(3)));
        for bad in [json!(3.5), json!(-1), json!("3"), json!(true)] {
            assert!(token(&json!({ "token": bad })).is_err(), "{bad}");
        }
    }
}
