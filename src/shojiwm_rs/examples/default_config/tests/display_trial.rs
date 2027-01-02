//! Revision 6 end to end (29/11/2026): `outputs.get`, a display change on
//! trial (`displays.try`/`keep`/`undo`, minka/tentative.rs) and the cursor
//! fallback, through the config's real IPC socket and the host it publishes
//! to. Time is the scheduler clock the tests drive; the one real thread
//! waited for (the server seeing a hang-up) is waited for before the clock
//! moves, so no outcome depends on timing.

use std::{
    io::{BufRead, ErrorKind},
    net::Shutdown,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use shojiwm_rs::HostMessage;

use super::{
    parity::{Client, Session, session_with},
    *,
};

/// minka-settings.json with TEST-1 at `scale`, and a key this config never
/// reads.
fn file(scale: f64) -> Value {
    json!({ "displays": { "TEST-1": { "scale": scale } }, "shell": { "kept": true } })
}

fn displays(scale: f64) -> Value {
    json!({ "TEST-1": { "scale": scale } })
}

/// TEST-1's scale in the last display configuration published since the
/// last look; None when none was.
fn scale_published(s: &Session) -> Option<f64> {
    s.published(|message| match message {
        HostMessage::Display(update) => Some(
            update
                .outputs
                .get("TEST-1")
                .cloned()
                .flatten()
                .and_then(|config| config.scale)
                .expect("TEST-1 is configured with a scale"),
        ),
        _ => None,
    })
}

fn forget_published(s: &Session) {
    s.published(|_| None::<()>);
}

/// Try `scale` for TEST-1: the token.
fn try_scale(ipc: &mut Client, s: &mut Session, scale: f64, timeout_ms: u64) -> Value {
    let reply = ipc.request(
        s,
        "displays.try",
        json!({ "displays": displays(scale), "timeoutMs": timeout_ms }),
    );
    assert_eq!(reply["ok"], json!(true), "{reply}");
    reply["token"].clone()
}

impl Client {
    /// Close the sending side, as a client that exits does, and wait for the
    /// server to hang up in turn. It marks the connection gone
    /// (`IpcClient::is_alive`) before it shuts the socket, so what the test
    /// does next never races the server's reader thread. It shuts it in a
    /// turn, once the client's last request is handled, so turns are run
    /// here, with the clock standing still. At most 5 s.
    fn hang_up(&mut self, s: &mut Session) {
        self.writer
            .shutdown(Shutdown::Write)
            .expect("the write side should close");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut line = String::new();
        loop {
            line.clear();
            s.scheduler_tick(0.0).expect("tick");
            match self.reader.read_line(&mut line) {
                Ok(0) => return,
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::ConnectionReset => return,
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(error) => panic!("reading until the hang-up failed: {error}"),
            }
            assert!(
                Instant::now() < deadline,
                "the server did not hang up within 5 s"
            );
        }
    }

    /// Sends `method` under the id `id` and reads up to its reply: the lines
    /// that came before it, and its result. A client's lines leave through
    /// one queue and one writer thread, in the order the config queued them
    /// (shojiwm_rs ipc.rs:75-91, :252-267), so an event the config sent
    /// before it handled the request is among those lines, and one that is
    /// not among them was not sent. Nothing waits on a quiet socket; the
    /// reply is waited for as every reply is. `id` is the test's own, above
    /// what `request` counts up to in a test.
    fn request_after(
        &mut self,
        s: &mut Session,
        id: u64,
        method: &str,
        params: Value,
    ) -> (Vec<Value>, Value) {
        self.send(json!({ "id": id, "method": method, "params": params }));
        let mut before = Vec::new();
        loop {
            let line = self
                .next_line(s, Duration::from_secs(3))
                .expect("reply should arrive");
            if line["id"] == json!(id) {
                return (before, line["result"].clone());
            }
            before.push(line);
        }
    }
}

#[test]
fn a_kept_change_becomes_the_settings_and_only_minkaconf_writes_the_file() {
    let mut s = session_with(false, Some(&file(1.0)));
    let saved = std::fs::read(&s.settings).expect("the settings file");
    assert_eq!(scale_published(&s), Some(1.0));
    let mut ipc = Client::connect(&s.socket);

    let reply = ipc.request(
        &mut s,
        "displays.try",
        json!({ "displays": displays(1.5), "timeoutMs": 14_000 }),
    );
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(reply["timeoutMs"], json!(14_000));
    assert_eq!(reply["ignored"], json!([]));
    let token = reply["token"].clone();
    assert_eq!(scale_published(&s), Some(1.5), "in effect at once");
    assert_eq!(
        ipc.request(&mut s, "settings.get", json!({})),
        file(1.0),
        "not in the settings"
    );

    assert_eq!(
        ipc.request(&mut s, "displays.keep", json!({ "token": token })),
        json!({ "ok": true })
    );
    assert_eq!(scale_published(&s), None, "keeping re-runs nothing");
    assert_eq!(ipc.request(&mut s, "settings.get", json!({})), file(1.5));
    assert_eq!(
        std::fs::read(&s.settings).expect("the settings file"),
        saved,
        "the compositor never writes the file"
    );

    // As MinkaConf goes on: save, then apply.
    std::fs::write(&s.settings, file(1.5).to_string()).expect("the file should be written");
    assert_eq!(
        ipc.request(&mut s, "settings.apply", file(1.5)),
        json!({ "ok": true })
    );
    assert_eq!(scale_published(&s), Some(1.5));
    assert_eq!(
        ipc.request(&mut s, "displays.keep", json!({ "token": token })),
        json!({ "ok": false, "error": "nothing to keep" })
    );
    assert_eq!(
        ipc.request(&mut s, "displays.undo", json!({})),
        json!({ "ok": true, "undone": false })
    );
}

#[test]
fn the_deadline_undoes_the_change_and_tells_the_client() {
    let mut s = session_with(false, Some(&file(1.0)));
    s.scheduler_tick(10_000.0).expect("tick");
    let mut ipc = Client::connect(&s.socket);
    let reply = ipc.request(
        &mut s,
        "displays.try",
        json!({ "displays": displays(1.5), "timeoutMs": 500 }),
    );
    assert_eq!(reply["timeoutMs"], json!(1_000), "held to the cap");
    let token = reply["token"].clone();
    assert_eq!(scale_published(&s), Some(1.5));

    // The watch first runs at 10250 and anchors the deadline: 11250.
    for now in [10_250.0, 10_500.0, 10_750.0, 11_000.0] {
        s.scheduler_tick(now).expect("tick");
        assert_eq!(scale_published(&s), None, "still on trial at {now}");
    }
    // Whatever the config sent this client so far came before this reply.
    let (lines, outputs) = ipc.request_after(&mut s, 901, "outputs.get", json!({}));
    assert!(
        !lines.iter().any(|line| line["event"] == "displays.undone"),
        "no event before the deadline: {lines:?}"
    );
    assert_eq!(
        outputs["tentative"],
        json!({ "token": token, "remainingMs": 250, "yours": true })
    );

    s.scheduler_tick(11_250.0).expect("tick");
    assert_eq!(scale_published(&s), Some(1.0), "back to the settings");
    // The event went to this client in that tick, so before the reply to
    // what is asked after it.
    let (lines, kept) = ipc.request_after(&mut s, 902, "displays.keep", json!({ "token": token }));
    let undone: Vec<&Value> = lines
        .iter()
        .filter(|line| line["event"] == "displays.undone")
        .collect();
    assert_eq!(
        undone,
        [&json!({
            "event": "displays.undone",
            "payload": { "token": token, "reason": "deadline" },
        })],
        "told once: {lines:?}"
    );
    assert_eq!(kept, json!({ "ok": false, "error": "nothing to keep" }));
    assert_eq!(ipc.request(&mut s, "settings.get", json!({})), file(1.0));
}

#[test]
fn a_client_that_hangs_up_has_its_change_undone() {
    let mut s = session_with(false, Some(&file(1.0)));
    s.scheduler_tick(10_000.0).expect("tick");
    let mut ipc = Client::connect(&s.socket);
    let token = try_scale(&mut ipc, &mut s, 1.5, 30_000);
    assert_eq!(scale_published(&s), Some(1.5));

    ipc.hang_up(&mut s);
    // The first sighting (which also anchors the deadline, at 40250), then
    // the second: undone 30 s before the deadline.
    s.scheduler_tick(10_250.0).expect("tick");
    assert_eq!(scale_published(&s), None, "one sighting is not enough");
    s.scheduler_tick(10_500.0).expect("tick");
    assert_eq!(scale_published(&s), Some(1.0), "undone on the second");

    let mut other = Client::connect(&s.socket);
    assert_eq!(
        other.request(&mut s, "displays.keep", json!({ "token": token })),
        json!({ "ok": false, "error": "nothing to keep" })
    );
    assert_eq!(
        other.request(&mut s, "outputs.get", json!({}))["tentative"],
        Value::Null
    );
    assert_eq!(other.request(&mut s, "settings.get", json!({})), file(1.0));
}

#[test]
fn a_keep_sent_before_hanging_up_is_kept() {
    let mut s = session_with(false, Some(&file(1.0)));
    s.scheduler_tick(10_000.0).expect("tick");
    let mut ipc = Client::connect(&s.socket);
    let token = try_scale(&mut ipc, &mut s, 1.5, 12_000);
    assert_eq!(scale_published(&s), Some(1.5));

    // Sent, and then the sending side closed, before any turn: the keep is
    // queued when the hang-up is seen, and handled first.
    ipc.send(json!({ "id": 99, "method": "displays.keep", "params": { "token": token } }));
    ipc.hang_up(&mut s);
    for now in [10_250.0, 10_500.0, 10_750.0, 25_000.0] {
        s.scheduler_tick(now).expect("tick");
        assert_eq!(scale_published(&s), None, "nothing undone at {now}");
    }
    let mut other = Client::connect(&s.socket);
    assert_eq!(other.request(&mut s, "settings.get", json!({})), file(1.5));
    assert_eq!(
        other.request(&mut s, "outputs.get", json!({}))["tentative"],
        Value::Null
    );
}

#[test]
fn undoing_a_second_try_goes_back_to_the_settings() {
    let mut s = session_with(false, Some(&file(1.0)));
    let mut ipc = Client::connect(&s.socket);
    let mut other = Client::connect(&s.socket);
    forget_published(&s);
    let first = try_scale(&mut ipc, &mut s, 1.5, 12_000);
    assert_eq!(scale_published(&s), Some(1.5));
    let second = try_scale(&mut ipc, &mut s, 2.0, 12_000);
    assert_ne!(first, second);
    assert_eq!(scale_published(&s), Some(2.0));

    assert_eq!(
        ipc.request(&mut s, "displays.keep", json!({ "token": first })),
        json!({ "ok": false, "error": "superseded by a later try" })
    );
    assert_eq!(
        other.request(&mut s, "displays.undo", json!({})),
        json!({ "ok": false, "error": "another client's change" })
    );
    assert_eq!(
        other.request(&mut s, "displays.keep", json!({ "token": second })),
        json!({ "ok": false, "error": "another client's change" })
    );
    assert_eq!(scale_published(&s), None, "refusals change nothing");

    assert_eq!(
        ipc.request(&mut s, "displays.undo", json!({ "token": second })),
        json!({ "ok": true, "undone": true })
    );
    assert_eq!(
        scale_published(&s),
        Some(1.0),
        "the settings, not the first try"
    );
    assert_eq!(ipc.request(&mut s, "settings.get", json!({})), file(1.0));
}

#[test]
fn an_apply_during_a_trial_is_what_undoing_goes_back_to() {
    let mut s = session_with(false, Some(&file(1.0)));
    let mut ipc = Client::connect(&s.socket);
    try_scale(&mut ipc, &mut s, 1.5, 12_000);
    assert_eq!(scale_published(&s), Some(1.5));

    std::fs::write(&s.settings, file(1.25).to_string()).expect("the file should be written");
    assert_eq!(
        ipc.request(&mut s, "settings.apply", file(1.25)),
        json!({ "ok": true })
    );
    assert_eq!(scale_published(&s), Some(1.5), "the trial stays in effect");
    assert_eq!(ipc.request(&mut s, "settings.get", json!({})), file(1.25));

    assert_eq!(
        ipc.request(&mut s, "displays.undo", json!({})),
        json!({ "ok": true, "undone": true })
    );
    assert_eq!(scale_published(&s), Some(1.25));
}

#[test]
fn bad_tries_are_refused_and_bad_entries_named() {
    let mut s = session_with(false, Some(&file(1.0)));
    let mut ipc = Client::connect(&s.socket);
    assert_eq!(
        ipc.request(&mut s, "minka.revision", json!({})),
        json!({ "revision": 6 })
    );
    forget_published(&s);
    let refusals = [
        (json!({}), "expected a displays object"),
        (json!({ "displays": [1] }), "expected a displays object"),
        (
            json!({ "displays": {}, "timeoutMs": "12" }),
            "timeoutMs must be a number of milliseconds",
        ),
        (
            json!({ "displays": {}, "timeoutMs": -1 }),
            "timeoutMs must be 0 or more milliseconds",
        ),
    ];
    for (params, error) in refusals {
        assert_eq!(
            ipc.request(&mut s, "displays.try", params),
            json!({ "ok": false, "error": error })
        );
    }
    assert_eq!(scale_published(&s), None);
    assert_eq!(
        ipc.request(&mut s, "outputs.get", json!({}))["tentative"],
        Value::Null
    );
    assert_eq!(
        ipc.request(&mut s, "displays.keep", json!({ "token": "1" })),
        json!({ "ok": false, "error": "token must be the number displays.try answered" })
    );

    // One entry the compositor cannot take: named, the rest in effect.
    let reply = ipc.request(
        &mut s,
        "displays.try",
        json!({ "displays": { "TEST-1": { "scale": 1.5 }, "DP-9": { "scale": "big" } } }),
    );
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(reply["timeoutMs"], json!(12_000), "the default");
    let ignored = reply["ignored"].as_array().expect("ignored");
    assert_eq!(ignored.len(), 1, "{ignored:?}");
    assert!(
        ignored[0]
            .as_str()
            .is_some_and(|entry| entry.starts_with("DP-9: "))
    );
    assert_eq!(scale_published(&s), Some(1.5));
}

/// Her TV's link, on HDMI-A-1 (which docks).
fn monitor() -> WaylandOutputSnapshot {
    let mode = |width, height, refresh_rate, clock_khz| OutputModeSnapshot {
        width,
        height,
        refresh_rate,
        clock_khz: Some(clock_khz),
    };
    let mut monitor = output("HDMI-A-1", 1920);
    monitor.resolution = Some(OutputModeSnapshot {
        width: 3840,
        height: 2160,
        refresh_rate: 60.0,
        clock_khz: None,
    });
    monitor.available_modes = vec![
        mode(3840, 2160, 60.0, 594_000),
        mode(1920, 1080, 60.0, 148_500),
    ];
    monitor.hdr_supported = true;
    monitor.hdmi = Some(shojiwm_rs::ssd::HdmiLinkSnapshot {
        standard: "HDMI 2.0",
        max_tmds_khz: Some(600_000),
        max_bandwidth_gbps: Some(18.0),
    });
    monitor
}

#[test]
fn outputs_get_describes_the_outputs_and_the_change_on_trial() {
    let mut s = session_with(
        false,
        Some(&json!({ "displays": { "DP-1": { "mirror": "TEST-1" } } })),
    );
    s.sync_display_state(BTreeMap::from([
        ("TEST-1".to_owned(), output("TEST-1", 0)),
        ("DP-1".to_owned(), output("DP-1", 0)),
        ("eDP-1".to_owned(), output("eDP-1", 0)),
        ("HDMI-A-1".to_owned(), monitor()),
    ]));
    let mut ipc = Client::connect(&s.socket);
    let mut other = Client::connect(&s.socket);
    let reply = ipc.request(&mut s, "outputs.get", json!({}));
    println!(
        "outputs.get: {}",
        serde_json::to_string_pretty(&reply).unwrap()
    );

    assert_eq!(reply["revision"], json!(6));
    assert_eq!(reply["tentative"], Value::Null);
    assert_eq!(
        reply["docked"],
        json!({ "by": "HDMI-A-1", "off": ["eDP-1", "eDP-2"] })
    );
    let outputs = &reply["outputs"];
    let names: Vec<&String> = outputs.as_object().expect("outputs").keys().collect();
    assert_eq!(names, ["DP-1", "HDMI-A-1", "TEST-1", "eDP-1"]);
    let describe = |name: &str| {
        let output = &outputs[name];
        (
            output["enabled"].clone(),
            output["configured"].clone(),
            output["mirrorOf"].clone(),
            output["forcedOff"].clone(),
            output["keptOn"].clone(),
        )
    };
    let described = |enabled: bool, configured: &str, mirror_of: Value, forced_off: Value| {
        (
            json!(enabled),
            json!(configured),
            mirror_of,
            forced_off,
            json!(false),
        )
    };
    assert_eq!(
        describe("eDP-1"),
        described(true, "disabled", Value::Null, json!("docked")),
        "the snapshot's enabled is the test's; configured is the dock rule's"
    );
    assert_eq!(
        describe("DP-1"),
        described(true, "mirror", json!("TEST-1"), Value::Null)
    );
    assert_eq!(
        describe("TEST-1"),
        described(true, "extend", Value::Null, Value::Null)
    );
    // No clocks and no link: the fits are not known.
    assert_eq!(outputs["TEST-1"]["runningMode"], Value::Null);
    assert_eq!(outputs["TEST-1"]["hdmi"], Value::Null);
    // The monitor: its modes and its running mode, with the link's answer.
    assert_eq!(
        outputs["HDMI-A-1"]["runningMode"],
        json!({
            "width": 3840, "height": 2160, "refreshRate": 60,
            "clockKhz": 594_000, "fits8": true, "fits10": false,
        })
    );
    assert_eq!(
        outputs["HDMI-A-1"]["availableModes"],
        json!([
            { "width": 3840, "height": 2160, "refreshRate": 60, "clockKhz": 594_000,
              "fits8": true, "fits10": false },
            { "width": 1920, "height": 1080, "refreshRate": 60, "clockKhz": 148_500,
              "fits8": true, "fits10": true },
        ])
    );
    assert_eq!(outputs["HDMI-A-1"]["hdrSupported"], json!(true));

    // On trial: what the trial asks, and whose it is.
    let reply = ipc.request(
        &mut s,
        "displays.try",
        json!({ "displays": { "DP-1": { "enabled": false } } }),
    );
    let token = reply["token"].clone();
    let mine = ipc.request(&mut s, "outputs.get", json!({}));
    assert_eq!(mine["outputs"]["DP-1"]["configured"], json!("disabled"));
    assert_eq!(mine["outputs"]["DP-1"]["mirrorOf"], Value::Null);
    assert_eq!(
        mine["tentative"],
        json!({ "token": token, "remainingMs": 12_000, "yours": true })
    );
    assert_eq!(
        other.request(&mut s, "outputs.get", json!({}))["tentative"]["yours"],
        json!(false)
    );
}

/// The last cursor published, and the last XCURSOR_THEME exported.
fn cursor_published(s: &Session) -> (Option<(String, u32)>, Option<String>) {
    let (mut cursor, mut theme) = (None, None);
    for message in std::iter::from_fn(|| s.host.pop()) {
        match message {
            HostMessage::Cursor(update) => cursor = Some((update.theme, update.size)),
            HostMessage::Env(updates) => {
                for operation in updates.operations {
                    if operation.key == "XCURSOR_THEME" {
                        theme = operation.value;
                    }
                }
            }
            _ => {}
        }
    }
    (cursor, theme)
}

#[test]
fn the_cursor_falls_back_to_adwaita() {
    let s = session_with(false, None);
    assert_eq!(
        cursor_published(&s),
        (Some(("Adwaita".to_owned(), 24)), Some("Adwaita".to_owned()))
    );
}

#[test]
fn a_cursor_in_the_settings_replaces_the_fallback() {
    let s = session_with(
        false,
        Some(&json!({ "cursor": { "theme": "breeze_cursors", "size": 32 } })),
    );
    assert_eq!(
        cursor_published(&s),
        (
            Some(("breeze_cursors".to_owned(), 32)),
            Some("breeze_cursors".to_owned())
        )
    );
}
