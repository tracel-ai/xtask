use std::ffi::OsString;

use tracel_xtask_build::selection::BackendMode;

pub fn take_subrepo_selectors(args: &mut Vec<OsString>) -> Vec<String> {
    let mut selectors = Vec::new();

    while let Some(first) = args.first() {
        let selector = first.to_string_lossy();
        let Some(selector) = selector.strip_prefix(':').filter(|value| !value.is_empty()) else {
            break;
        };

        selectors.push(selector.to_string());
        args.remove(0);
    }

    selectors
}

/// Remove wrapper backend flags at any position before the argument delimiter.
/// Everything after `--` belongs to the underlying task or executable.
pub fn take_backend_mode(args: &mut Vec<OsString>) -> Result<Option<BackendMode>, String> {
    let mut selected = None;
    let mut index = 0;
    while index < args.len() {
        let mode = match args[index].to_str() {
            Some("--") => break,
            Some("--cargo") => BackendMode::Cargo,
            Some("--bazel") => BackendMode::Bazel,
            Some("--auto") => BackendMode::Auto,
            _ => {
                index += 1;
                continue;
            }
        };
        if selected.is_some_and(|previous| previous != mode) {
            return Err("--cargo, --bazel, and --auto are mutually exclusive".into());
        }
        selected = Some(mode);
        args.remove(index);
    }
    Ok(selected)
}
