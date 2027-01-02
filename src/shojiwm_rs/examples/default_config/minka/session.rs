//! What main.rs needs to know about the session it starts: whether it is a
//! nested one, where its assets are, the cursor the settings ask for, and
//! whether the last one hung.

use shojiwm_rs::prelude::*;

use super::{settings, shared};

/// Cursor theme and size from minka-settings.json (MinkaConf's cursor page).
/// `configure` applies live and also exports XCURSOR_THEME/XCURSOR_SIZE to
/// the systemd and D-Bus activation environments, so apps launched
/// afterwards agree with the compositor.
pub fn apply_cursor_settings() {
    let cursor = settings::with_current(|settings| {
        let cursor = &settings["cursor"];
        // The rules are `shared`'s, where MinkaConf reads them too: it works
        // out from them which cursor this session runs.
        let theme = shared::named_theme(&cursor["theme"])?;
        // A hand edit can leave any JSON here. The TypeScript SDK threw on a
        // size that is not a whole number from 1 to 512 and on a NUL in the
        // theme; the Rust one ignores those with a warning. Either way the
        // cursor already set stays, and `cursor_size` checks the size before
        // it becomes a u32.
        match shared::cursor_size(&cursor["size"]) {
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
