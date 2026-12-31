use serde_json::Value;
use std::{path::Path, process::Command};

const MEMBER_PATH_PREFIX: &str = if cfg!(target_os = "windows") {
    "path+file:///"
} else {
    "path+file://"
};

pub enum WorkspaceMemberType {
    Crate,
    Example,
}

#[derive(Debug)]
#[allow(dead_code)]
pub struct WorkspaceMember {
    pub name: String,
    pub path: String,
}

impl WorkspaceMember {
    fn new(name: String, path: String) -> Self {
        Self { name, path }
    }
}

/// Get workspace crates
pub fn get_workspace_members(w_type: WorkspaceMemberType) -> Vec<WorkspaceMember> {
    // Run `cargo metadata` command to get project metadata
    let output = Command::new("cargo")
        .arg("metadata")
        .output()
        .expect("Failed to execute command");
    // Parse the JSON output
    let metadata: Value = serde_json::from_slice(&output.stdout).expect("Failed to parse JSON");
    // Extract workspace members from the metadata

    metadata["workspace_members"]
        .as_array()
        .expect("Expected an array of workspace members")
        .iter()
        .filter_map(|member| {
            let member_str = member.as_str()?;
            let has_whitespace = member_str.chars().any(|c| c.is_whitespace());
            let (name, path) = if has_whitespace {
                parse_workspace_member0(member_str)?
            } else {
                parse_workspace_member1(member_str)?
            };
            match w_type {
                WorkspaceMemberType::Crate if !path.contains("examples/") => {
                    Some(WorkspaceMember::new(name.to_string(), path.to_string()))
                }
                WorkspaceMemberType::Example if path.contains("examples/") => {
                    Some(WorkspaceMember::new(name.to_string(), path.to_string()))
                }
                _ => None,
            }
        })
        .collect()
}

/// Legacy cargo metadata format for member specs (rust < 1.77)
/// Example:
/// "backend-comparison 0.13.0 (path+file:///Users/username/burn/backend-comparison)"
fn parse_workspace_member0(specs: &str) -> Option<(String, String)> {
    let parts: Vec<_> = specs.split_whitespace().collect();
    let (name, path) = (parts.first()?.to_owned(), parts.last()?.to_owned());
    // skip the first character because it is a '('
    let path = path
        .chars()
        .skip(1)
        .collect::<String>()
        .replace(MEMBER_PATH_PREFIX, "")
        .replace(')', "");
    Some((name.to_string(), path.to_string()))
}

/// Cargo metadata format for member specs (rust >= 1.77)
/// Examples:
/// "path+file:///Users/username/burn/backend-comparison#0.13.0"
/// "path+file:///Users/username/burn/crates/parser#promql-parser@0.11.2"
fn parse_workspace_member1(specs: &str) -> Option<(String, String)> {
    let no_prefix = specs.replace(MEMBER_PATH_PREFIX, "").replace(')', "");
    let (path_str, fragment) = no_prefix.rsplit_once('#')?;
    let path = Path::new(path_str);
    let name = match fragment.split_once('@') {
        Some((pkg_name, _)) if !pkg_name.is_empty() => pkg_name,
        _ => path.file_name()?.to_str()?,
    };
    let path = path.to_str()?;
    Some((name.to_string(), path.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case(
        "/Users/username/burn/backend-comparison#0.13.0",
        Some(("backend-comparison", "/Users/username/burn/backend-comparison"))
    )]
    #[case(
        "/Users/username/repo/crates/parser#promql-parser@0.11.2",
        Some(("promql-parser", "/Users/username/repo/crates/parser"))
    )]
    #[case(
        "/Users/username/repo/crates/dir#my-crate@0.1.0-alpha.1",
        Some(("my-crate", "/Users/username/repo/crates/dir"))
    )]
    #[case(
        "/Users/username/repo/crates/dir#",
        Some(("dir", "/Users/username/repo/crates/dir"))
    )]
    #[case(
        "/Users/username/repo/crates/dir#@0.1.0",
        Some(("dir", "/Users/username/repo/crates/dir"))
    )]
    #[case("/Users/username/repo/crates/dir", None)]
    fn parse_workspace_member1_cases(#[case] suffix: &str, #[case] expected: Option<(&str, &str)>) {
        let spec = format!("{MEMBER_PATH_PREFIX}{suffix}");
        let expected = expected.map(|(n, p)| (n.to_string(), p.to_string()));
        assert_eq!(parse_workspace_member1(&spec), expected);
    }

    #[test]
    fn parse_workspace_member1_empty() {
        assert_eq!(parse_workspace_member1(""), None);
    }

    #[test]
    fn parse_workspace_member0_distinct_dir_name() {
        let spec = format!(
            "promql-parser 0.11.2 ({MEMBER_PATH_PREFIX}/Users/username/repo/crates/parser)"
        );
        assert_eq!(
            parse_workspace_member0(&spec),
            Some((
                "promql-parser".to_string(),
                "/Users/username/repo/crates/parser".to_string()
            ))
        );
    }
}
