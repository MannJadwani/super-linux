//! In-memory line search and source-level symbol operations.
mod ast;
mod index;
mod trigram;

pub use ast::{list_symbols, read_symbol, replace_symbol_in_source, SymbolInfo};
pub use index::{CodeIndex, IndexStats, ReadResult, SearchMatch, SearchResult};

#[cfg(test)]
mod tests;
