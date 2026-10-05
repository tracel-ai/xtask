//! Process-wide explicit backend override installed before command dispatch.
//!
//! This does not modify the subprocess environment. Set it once during xtask
//! initialization; all command threads then observe the same explicit choice.
use std::sync::atomic::{AtomicU8, Ordering};

/// The requested compilation mode, distinct from the backend chosen by auto.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BackendMode {
    Cargo,
    Bazel,
    Auto,
}

static EXPLICIT_MODE: AtomicU8 = AtomicU8::new(0);

/// Install the global command-line choice. `None` resets an earlier invocation.
/// Explicit Bazel/auto require the `bazel` Cargo feature.
pub fn set_override(mode: Option<BackendMode>) -> Result<(), &'static str> {
    if !cfg!(feature = "bazel") && matches!(mode, Some(BackendMode::Bazel | BackendMode::Auto)) {
        return Err("--bazel and --auto require the bazel Cargo feature");
    }
    EXPLICIT_MODE.store(
        match mode {
            None => 0,
            Some(BackendMode::Cargo) => 1,
            Some(BackendMode::Bazel) => 2,
            Some(BackendMode::Auto) => 3,
        },
        Ordering::Release,
    );
    Ok(())
}

/// Read the explicit command-line choice without consulting env/config.
pub fn explicit_override() -> Option<BackendMode> {
    match EXPLICIT_MODE.load(Ordering::Acquire) {
        1 => Some(BackendMode::Cargo),
        2 => Some(BackendMode::Bazel),
        3 => Some(BackendMode::Auto),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial]
    fn explicit_override_resets_between_invocations() {
        set_override(Some(BackendMode::Cargo)).unwrap();
        assert_eq!(explicit_override(), Some(BackendMode::Cargo));
        set_override(None).unwrap();
        assert_eq!(explicit_override(), None);
    }

    #[cfg(not(feature = "bazel"))]
    #[test]
    #[serial_test::serial]
    fn unavailable_backend_flags_fail_without_changing_override() {
        set_override(None).unwrap();
        for mode in [BackendMode::Bazel, BackendMode::Auto] {
            assert!(set_override(Some(mode)).is_err());
            assert_eq!(explicit_override(), None);
        }
    }
}
