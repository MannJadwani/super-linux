use serde::{Deserialize, Serialize};
use std::path::Path;
use tree_sitter::{Node, Parser};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolInfo {
    pub name: String,
    pub kind: String,
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub start_byte: usize,
    pub end_byte: usize,
}

fn in_method_scope(mut node: Node<'_>) -> bool {
    while let Some(parent) = node.parent() {
        match parent.kind() {
            "impl_item" | "trait_item" | "class_definition" => return true,
            "function_item" | "function_definition" => return false,
            _ => node = parent,
        }
    }
    false
}

fn describe<'a>(node: Node<'a>) -> Option<(&'static str, Node<'a>)> {
    let kind = match node.kind() {
        "function_item" | "function_definition" | "function_signature_item" => {
            if in_method_scope(node) {
                "method"
            } else {
                "function"
            }
        }
        "function_declaration" | "generator_function_declaration" | "function_signature" => {
            "function"
        }
        "variable_declarator"
            if matches!(
                node.child_by_field_name("value")?.kind(),
                "arrow_function" | "function_expression" | "generator_function"
            ) =>
        {
            "function"
        }
        "method_definition" | "method_signature" | "abstract_method_signature" => "method",
        "struct_item" => "struct",
        "trait_item" => "trait",
        "class_definition" | "class_declaration" | "abstract_class_declaration" => "class",
        "interface_declaration" => "interface",
        "enum_item" | "enum_declaration" => "enum",
        "impl_item" => return Some(("impl", node.child_by_field_name("type")?)),
        _ => return None,
    };
    Some((kind, node.child_by_field_name("name")?))
}

/// Symbols in source order. Lines are one-based and byte ranges are half-open.
pub fn list_symbols(path: &str, source: &str) -> Result<Vec<SymbolInfo>, String> {
    let language = match Path::new(path).extension().and_then(|s| s.to_str()) {
        Some("rs") => tree_sitter_rust::LANGUAGE,
        Some("py") => tree_sitter_python::LANGUAGE,
        Some("ts") => tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
        Some("tsx" | "js" | "jsx") => tree_sitter_typescript::LANGUAGE_TSX,
        _ => return Err(format!("unsupported source file: {path}")),
    };
    let mut parser = Parser::new();
    parser
        .set_language(&language.into())
        .map_err(|e| e.to_string())?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| format!("cannot parse {path}"))?;
    let mut cursor = tree.walk();
    let mut symbols = Vec::new();
    loop {
        let node = cursor.node();
        if let Some((kind, name)) = describe(node) {
            if !name.is_missing() {
                symbols.push(SymbolInfo {
                    name: source[name.byte_range()].to_owned(),
                    kind: kind.into(),
                    path: path.into(),
                    start_line: node.start_position().row + 1,
                    end_line: node.end_position().row + 1,
                    start_byte: node.start_byte(),
                    end_byte: node.end_byte(),
                });
            }
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Ok(symbols);
            }
        }
    }
}

fn lookup(path: &str, source: &str, name: &str) -> Result<SymbolInfo, String> {
    list_symbols(path, source)?
        .into_iter()
        .find(|s| s.name == name)
        .ok_or_else(|| format!("symbol '{name}' not found in {path}"))
}

/// Return the first exact name match, including its declaration.
pub fn read_symbol(
    path: &str,
    source: &str,
    symbol_name: &str,
) -> Result<(SymbolInfo, String), String> {
    let symbol = lookup(path, source, symbol_name)?;
    let text = source[symbol.start_byte..symbol.end_byte].to_owned();
    Ok((symbol, text))
}

/// Replace the first matching declaration and return its original location and the full edited source.
pub fn replace_symbol_in_source(
    path: &str,
    source: &str,
    symbol_name: &str,
    new_body: &str,
) -> Result<(SymbolInfo, String), String> {
    let symbol = lookup(path, source, symbol_name)?;
    let mut edited = source.to_owned();
    edited.replace_range(symbol.start_byte..symbol.end_byte, new_body);
    Ok((symbol, edited))
}
