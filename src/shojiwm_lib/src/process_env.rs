//! Changing ShojiWM's own process environment.
//!
//! The embedded xwayland-satellite runs on its own thread and calls C libraries
//! (libwayland, xcb-util-cursor) that read the environment with `getenv`, which
//! races with a concurrent `setenv`. Every environment change in ShojiWM goes
//! through here and holds the satellite's `ENV_LOCK` for writing; satellite holds
//! it for reading around those C calls, none of which wait on this process.

use std::ffi::OsStr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// Bumped after every environment change, so [`EnvFlag`]s know to look again.
static ENV_GENERATION: AtomicU64 = AtomicU64::new(0);

fn env_write_guard() -> std::sync::RwLockWriteGuard<'static, ()> {
    satellite::ENV_LOCK
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `std::env::set_var`, serialized with the embedded satellite's `getenv` calls.
pub fn set_var(key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) {
    let _guard = env_write_guard();
    // SAFETY: Rust's std serializes its own environment accesses, and the only
    // C `getenv` callers on other threads (the embedded satellite) hold
    // `ENV_LOCK` for reading, which `_guard` excludes.
    unsafe { std::env::set_var(key, value) };
    ENV_GENERATION.fetch_add(1, Ordering::Release);
}

/// `std::env::remove_var`, serialized like [`set_var`].
pub fn remove_var(key: impl AsRef<OsStr>) {
    let _guard = env_write_guard();
    // SAFETY: see `set_var`.
    unsafe { std::env::remove_var(key) };
    ENV_GENERATION.fetch_add(1, Ordering::Release);
}

/// Whether an environment variable is set, looked up once per environment change
/// instead of on every call. The debug switches sit on per-frame paths, and each
/// `std::env::var_os` takes the environment lock. Use through [`crate::env_flag!`]
/// or [`crate::env_switch!`].
pub struct EnvFlag {
    name: &'static str,
    /// What counts as set: any value ([`Self::new`]), or one that turns a
    /// switch on ([`Self::switch`]).
    test: fn(Option<&OsStr>) -> bool,
    /// `0` before the first lookup, else `(generation + 1) << 1 | is_set`.
    state: AtomicU64,
}

fn is_set(value: Option<&OsStr>) -> bool {
    value.is_some()
}

fn is_on(value: Option<&OsStr>) -> bool {
    value.is_some_and(|value| value != "0" && !value.is_empty())
}

impl EnvFlag {
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            test: is_set,
            state: AtomicU64::new(0),
        }
    }

    /// A switch: on when the variable holds anything but `0` or nothing.
    pub const fn switch(name: &'static str) -> Self {
        Self {
            name,
            test: is_on,
            state: AtomicU64::new(0),
        }
    }

    pub fn get(&self) -> bool {
        let generation = ENV_GENERATION.load(Ordering::Acquire);
        let state = self.state.load(Ordering::Relaxed);
        if state >> 1 == generation.wrapping_add(1) {
            return state & 1 == 1;
        }
        let is_set = (self.test)(std::env::var_os(self.name).as_deref());
        self.state.store(
            (generation.wrapping_add(1) << 1) | u64::from(is_set),
            Ordering::Relaxed,
        );
        is_set
    }
}

/// A positive number from an environment variable, or a default when it is
/// unset, not a number or not above zero. Looked up once per environment change,
/// like an [`EnvFlag`]: the thresholds of the debug switches are read per frame
/// too. Use through [`crate::env_positive!`].
pub struct EnvPositive {
    name: &'static str,
    default: f64,
    /// The generation of the lookup plus one (`0` before the first), and its value.
    state: Mutex<(u64, f64)>,
}

impl EnvPositive {
    pub const fn new(name: &'static str, default: f64) -> Self {
        Self {
            name,
            default,
            state: Mutex::new((0, 0.0)),
        }
    }

    pub fn get(&self) -> f64 {
        let generation = ENV_GENERATION.load(Ordering::Acquire);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.0 != generation.wrapping_add(1) {
            let value = std::env::var(self.name)
                .ok()
                .and_then(|value| value.parse::<f64>().ok())
                .filter(|value| *value > 0.0)
                .unwrap_or(self.default);
            *state = (generation.wrapping_add(1), value);
        }
        state.1
    }
}

/// `std::env::var_os(NAME).is_some()`, cached until the environment changes
/// through [`set_var`] / [`remove_var`].
#[macro_export]
macro_rules! env_flag {
    ($name:literal) => {{
        static FLAG: $crate::process_env::EnvFlag = $crate::process_env::EnvFlag::new($name);
        FLAG.get()
    }};
}

/// `std::env::var_os(NAME).is_some_and(|value| value != "0" && !value.is_empty())`,
/// cached like [`env_flag!`].
#[macro_export]
macro_rules! env_switch {
    ($name:literal) => {{
        static FLAG: $crate::process_env::EnvFlag = $crate::process_env::EnvFlag::switch($name);
        FLAG.get()
    }};
}

/// The positive number in `NAME`, or `DEFAULT`, cached like [`env_flag!`].
#[macro_export]
macro_rules! env_positive {
    ($name:literal, $default:expr) => {{
        static VALUE: $crate::process_env::EnvPositive =
            $crate::process_env::EnvPositive::new($name, $default);
        VALUE.get()
    }};
}

#[cfg(test)]
mod tests {
    #[test]
    fn env_flag_sees_changes_made_through_process_env() {
        const NAME: &str = "SHOJI_ENV_FLAG_TEST_VARIABLE";
        let read = || crate::env_flag!("SHOJI_ENV_FLAG_TEST_VARIABLE");
        super::remove_var(NAME);
        assert!(!read());
        super::set_var(NAME, "1");
        assert!(read());
        super::remove_var(NAME);
        assert!(!read());
    }

    #[test]
    fn env_switch_is_off_for_zero_and_for_nothing() {
        const NAME: &str = "SHOJI_ENV_SWITCH_TEST_VARIABLE";
        let read = || crate::env_switch!("SHOJI_ENV_SWITCH_TEST_VARIABLE");
        let uncached =
            || std::env::var_os(NAME).is_some_and(|value| value != "0" && !value.is_empty());
        super::remove_var(NAME);
        assert!(!read());
        for value in ["1", "0", "", "true", "00", " "] {
            super::set_var(NAME, value);
            assert_eq!(read(), uncached(), "value {value:?}");
        }
        super::set_var(NAME, "0");
        assert!(!read());
        super::set_var(NAME, "");
        assert!(!read());
        super::set_var(NAME, "1");
        assert!(read());
        super::remove_var(NAME);
        assert!(!read());
    }

    #[test]
    fn env_positive_falls_back_to_its_default() {
        const NAME: &str = "SHOJI_ENV_POSITIVE_TEST_VARIABLE";
        let read = || crate::env_positive!("SHOJI_ENV_POSITIVE_TEST_VARIABLE", 12.0);
        super::remove_var(NAME);
        assert_eq!(read(), 12.0);
        super::set_var(NAME, "80.5");
        assert_eq!(read(), 80.5);
        for value in ["0", "-3", "", "soon", "NaN"] {
            super::set_var(NAME, value);
            assert_eq!(read(), 12.0, "value {value:?}");
        }
        super::set_var(NAME, "3");
        assert_eq!(read(), 3.0);
        super::remove_var(NAME);
        assert_eq!(read(), 12.0);
    }
}
