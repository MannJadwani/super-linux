use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use super_cow::resolve_safe_path;
use super_index::{replace_symbol_in_source, SymbolInfo};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEditResult {
    pub path: String,
    pub replacements: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolReplaceResult {
    pub path: String,
    pub symbol: SymbolInfo,
}

fn atomic_write(full: &Path, content: &str) -> Result<(), String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = full
        .parent()
        .ok_or_else(|| "cannot resolve parent directory".to_string())?;
    let tmp = parent.join(format!(
        ".superd-edit-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&tmp, content).map_err(|e| format!("write temp file: {e}"))?;
    fs::rename(&tmp, full).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("atomic rename failed: {e}")
    })
}

/// Zero-shell atomic exact-match file patcher.
pub fn file_edit(
    workspace_root: &Path,
    rel_path: &str,
    target: &str,
    replacement: &str,
) -> Result<FileEditResult, String> {
    if target.is_empty() {
        return Err("target text cannot be empty".into());
    }
    let full = resolve_safe_path(workspace_root, rel_path)?;
    let raw = fs::read_to_string(&full).map_err(|e| format!("read '{rel_path}': {e}"))?;

    let count = raw.matches(target).count();
    if count == 0 {
        return Err(format!("target not found in '{rel_path}'"));
    }

    let updated = raw.replace(target, replacement);
    atomic_write(&full, &updated)?;
    Ok(FileEditResult {
        path: rel_path.to_string(),
        replacements: count,
    })
}

/// Zero-shell Tree-sitter semantic symbol replacement with atomic write.
pub fn replace_symbol_file(
    workspace_root: &Path,
    rel_path: &str,
    symbol_name: &str,
    new_body: &str,
) -> Result<SymbolReplaceResult, String> {
    let full = resolve_safe_path(workspace_root, rel_path)?;
    let raw = fs::read_to_string(&full).map_err(|e| format!("read '{rel_path}': {e}"))?;
    let (symbol, updated) = replace_symbol_in_source(rel_path, &raw, symbol_name, new_body)?;
    atomic_write(&full, &updated)?;
    Ok(SymbolReplaceResult {
        path: rel_path.to_string(),
        symbol,
    })
}
