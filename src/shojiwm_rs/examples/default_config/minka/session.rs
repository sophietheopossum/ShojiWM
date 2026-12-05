//! Session environment, cursor, window-decoration policy and the autostarted
//! desktop. Runs first, before the window manager exists.

use shojiwm_rs::{
    prelude::*, runtime_process::RuntimeProcessRestartPolicy, ssd::WindowDecorationModeSnapshot,
};

use super::settings;

pub fn configure_session() {
    COMPOSITOR.env.apply([
        ("QT_QPA_PLATFORM", "wayland;xcb"),
        ("QT_QPA_PLATFORMTHEME", "qt6ct"),
        ("GLFW_IM_MODULE", "ibus"),
        ("ELECTRON_OZONE_PLATFORM_HINT", "wayland"),
        // Firefox/hellfire was running through XWayland here (8/7/2026),
        // where fractional scaling makes click hit-testing unreliable: "some
        // clicks don't work". Force native Wayland for this session only;
        // KDE keeps whatever it was doing.
        ("MOZ_ENABLE_WAYLAND", "1"),
        ("MOZ_DBUS_REMOTE", "1"),
    ]);
    COMPOSITOR.env.publish();

    // Fallback for a settings file with no cursor section; MinkaConf's
    // choice replaces it straight away. Adwaita, as MinkaConf's default:
    // Bibata-Modern-Ice, the fallback until 29/11/2026, is not installed.
    COMPOSITOR.cursor.configure("Adwaita", 24);
    apply_cursor_settings();

    COMPOSITOR.process.once(
        "GTK-CSD-control-buttons",
        Command::shell("gsettings set org.gnome.desktop.wm.preferences button-layout ':minimize,maximize,close'"),
    );
    // Upstream removed the Firefox special case in 08b0d50 ("fix to avoid
    // duplicated window control CSD & SSD") and honours the client's stated
    // preference instead. Reinstating the old handler on top of that, plus
    // 55962c9's GTK button-layout, put a border back on Firefox that stayed
    // through maximise, so this defers to upstream.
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
}

/// Cursor theme and size from minka-settings.json (MinkaConf's cursor page).
/// `configure` applies live and also exports XCURSOR_THEME/XCURSOR_SIZE to
/// the systemd and D-Bus activation environments, so apps launched
/// afterwards agree with the compositor.
pub fn apply_cursor_settings() {
    let cursor = settings::with_current(|settings| {
        let cursor = &settings["cursor"];
        let theme = cursor["theme"]
            .as_str()
            .map(str::trim)
            .filter(|theme| !theme.is_empty())?;
        // A hand edit can leave any JSON here. The TypeScript SDK threw on a
        // size that is not a whole number from 1 to 512 and on a NUL in the
        // theme; the Rust one ignores those with a warning. Either way the
        // cursor already set stays, and this checks the size before it
        // becomes a u32.
        let size = match &cursor["size"] {
            serde_json::Value::Null => Some(24),
            size => size
                .as_f64()
                .filter(|size| size.fract() == 0.0 && (1.0..=512.0).contains(size))
                .map(|size| size as u32),
        };
        match size {
            Some(size) => Some((theme.to_owned(), size)),
            None => {
                tracing::warn!("minka-settings: ignoring cursor size {}", cursor["size"]);
                None
            }
        }
    });
    if let Some((theme, size)) = cursor {
        COMPOSITOR.cursor.configure(&theme, size);
    }
}

/// Whether this compositor runs inside another session (`--dev` in a
/// window, or a test) rather than on a tty of its own, as the session entry
/// starts it. `MINKA_NESTED=1` or `=0` overrides that either way.
pub fn nested() -> bool {
    match std::env::var("MINKA_NESTED").as_deref() {
        Ok("1") => true,
        Ok("0") => false,
        _ => !std::env::args().any(|arg| arg == "--tty"),
    }
}

/// Ends a frozen session, so the display manager comes back. A nested run
/// keeps its reports in a directory of its own: the real session's marker
/// is what the next login reads, and a test instance must neither use it up
/// nor add to it.
pub fn hang_watchdog() -> HangWatchdog {
    let watchdog = HangWatchdog::default();
    match std::env::var_os("HOME") {
        Some(home) if nested() => {
            watchdog.report_dir(std::path::Path::new(&home).join("shoji_wm/logs/nested"))
        }
        _ => watchdog,
    }
}

/// Keeps the compositor's memory in RAM (`shojiwm_rs::memory_pin`), so the
/// desktop does not stand still while one of the compositor's pages comes
/// back from disk. Off for a nested run: only the compositor that draws the
/// desktop holds its memory, not a `--dev` instance or a test beside it.
pub fn pin_memory() -> bool {
    !nested()
}

/// The config's `assets/` in the checkout this binary was built from. The
/// shaders and icons are read from disk when an effect is first drawn, not
/// compiled in, so while this exists an edit to them here reaches the
/// installed compositor. The tests read them from here too. Two packages
/// build this file, shojiwm_rs (as its example) and shojiwm_minka, and both
/// sit in src/, so the path goes through src/ to suit either.
pub const BUILT_ASSETS: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../shojiwm_rs/examples/default_config/assets"
);
/// Where MinkaDE's minkade package and tester install.sh put a copy, for a
/// binary whose build checkout is gone, such as a release tarball's, built on
/// CI. A dist/install.sh install still needs its checkout.
const INSTALLED_ASSETS: &str = "/usr/share/minka/shojiwm";

/// Where relative asset paths resolve.
pub fn asset_root() -> std::path::PathBuf {
    pick_asset_root(BUILT_ASSETS, INSTALLED_ASSETS)
}

/// `built` while it holds the shaders, otherwise `installed`.
fn pick_asset_root(built: &str, installed: &str) -> std::path::PathBuf {
    let built = std::path::Path::new(built);
    if built.join("shaders").is_dir() {
        built.to_path_buf()
    } else {
        installed.into()
    }
}

/// A session that ended because the config hung leaves only a marker line
/// and a core dump, and the next one starts like any other: say so once the
/// shell can show it. Not from a nested run, whose notifications would land
/// on the real desktop.
pub fn report_previous_hangs() {
    if nested() {
        return;
    }
    for hang in shojiwm_rs::watchdog::previous_hangs() {
        COMPOSITOR.process.spawn(Command::exec([
            "sh",
            "-c",
            "sleep 15; exec notify-send -u critical -a ShojiWM \"$0\" \"$1\"",
            "The config watchdog ended the last session",
            hang.as_str(),
        ]));
    }
}

/// The rest of the desktop: shell, Minka apps and session daemons.
///
/// Skipped when [`nested`]: a nested instance for testing must not start a
/// second MinkaShell (its bar and dock would reserve their zones twice) or
/// a second set of clipboard watchers. Once-per-session is per compositor
/// process, so nothing else stops it.
pub fn start_session_apps() {
    if nested() {
        return;
    }
    // MinkaShell is the session shell; shoji-bar-2 is retired. Its launcher
    // (dist/minkashell in the shell's directory) runs the shell from minka,
    // restarts it if it dies, and appends the output to
    // ~/.local/state/minka/minkashell.log, so what a shell printed before it
    // died outlives the session. MINKA_SHELL_DIR overrides the installed
    // location for repo-checkout sessions (set in shojiwm-env.fish); the
    // package installs it in /usr/share/minka. There is no other shell to
    // fall back to (the Quickshell one is gone).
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
    // compositor is its parent. MINKA_SHOT_DIR is no longer read here: the
    // QML tree it named is not started.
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
    // MinkaFX: the Guido-style wgpu overlay process (snap preview, future
    // OSDs). A missing or not-yet-built binary is a silent no-op.
    COMPOSITOR.process.once(
        "MinkaFX",
        Command::shell(
            "MINKA_FX=\"${MINKA_FX_BIN:-/usr/bin/MinkaFX}\"; [ -x \"$MINKA_FX\" ] && exec \"$MINKA_FX\" > /tmp/minkafx.log 2>&1",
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
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn assets_come_from_the_build_checkout_until_it_is_gone() {
        let dir = std::env::temp_dir().join(format!("shojiwm-asset-root-{}", std::process::id()));
        let (built, installed) = (dir.join("built"), dir.join("installed"));
        let pick = || pick_asset_root(built.to_str().unwrap(), installed.to_str().unwrap());
        std::fs::create_dir_all(built.join("shaders")).unwrap();
        assert_eq!(pick(), built);
        std::fs::remove_dir_all(built.join("shaders")).unwrap();
        assert_eq!(pick(), installed);
        std::fs::remove_dir_all(&dir).unwrap();
        // Built here, so this checkout is the root, as on a developer's install.
        assert_eq!(asset_root(), Path::new(BUILT_ASSETS));
        assert!(
            Path::new(BUILT_ASSETS)
                .join("./shaders/liquid-glass.frag")
                .is_file()
        );
    }
}
