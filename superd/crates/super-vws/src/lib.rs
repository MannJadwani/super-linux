//! RAM workspaces. Untouched paths follow the latest commit. First writes
//! retain their exact ancestor until a successful commit resets the overlay.
mod materialize;
mod merge;
mod vws;

pub use materialize::MaterializedGuard;
pub use merge::{MergeConflict, MergeResult};
pub use super_index::{ReadResult, SearchResult, SymbolInfo};
pub use vws::{VirtualRepo, VirtualWorkspace, VwsDiff, VwsMeta, VwsPoolStats};

#[cfg(test)]
mod tests;
