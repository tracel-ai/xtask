//! Opt-in native Bazel builds for Cargo workspaces.
//!
//! Cargo remains the dependency manifest format. This engine resolves those
//! manifests and emits individual `rules_rust` actions in an external workspace.

pub mod cache;
pub mod config;
mod engine;
mod graph;
mod lints;
mod metadata;
mod request;
pub mod runtime;
pub mod selection;

pub use engine::Engine;
pub use metadata::discover_bazel_feature;
pub use request::{BuildOperation, BuildRequest, NativeCapability};
