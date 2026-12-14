//! Linux copy-on-write workspaces with optimistic, per-path commits.
pub mod backend;
pub mod conflict;
pub mod manager;

pub use backend::CowBackend;
pub use conflict::{CommitResult, ConflictInfo, FileDigest, WorkspaceDiff};
pub use manager::{resolve_safe_path, WorkspaceManager, WorkspaceMeta};

#[cfg(test)]
mod tests;
