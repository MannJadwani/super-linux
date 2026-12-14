use crate::kernel::Result;
use regex::Regex;
use serde::Serialize;
use std::sync::OnceLock;

#[derive(Serialize, Debug)]
pub struct Symbol<'a> {
    pub path: &'a str,
    pub name: &'a str,
    kind: &'static str,
    pub start_line: usize,
    pub end_line: usize,
    pub start_byte: usize,
    pub end_byte: usize,
}

// Mask delimiters inside comments and quoted literals without moving offsets.
fn mask(src: &str, py: bool, rust: bool) -> String {
    let mut out = src.as_bytes().to_vec();
    let mut i = 0;
    while i < out.len() {
        let start = i;
        let rest = &out[i..];
        let mut literal = false;
        if (py && rest[0] == b'#') || (!py && rest.starts_with(b"//")) {
            i += rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
        } else if !py && rest.starts_with(b"/*") {
            i += 2;
            while i < out.len() && !out[i..].starts_with(b"*/") {
                i += 1
            }
            i = (i + 2).min(out.len());
        } else if matches!(rest[0], b'"' | b'\'' | b'`') {
            literal = true;
            let q = rest[0];
            if rust && q == b'\'' && rest.get(2) != Some(&b'\'') && rest.get(1) != Some(&b'\\') {
                i += 1;
                continue;
            }
            let n = if py && rest.starts_with(&[q; 3]) {
                3
            } else {
                1
            };
            i += n;
            while i < out.len() {
                if out[i..].starts_with(&out[start..start + n]) {
                    i += n;
                    break;
                }
                i = (i + if out[i] == b'\\' { 2 } else { 1 }).min(out.len());
            }
        } else {
            i += 1;
            continue;
        }
        for b in &mut out[start..i] {
            if *b != b'\n' {
                *b = b' '
            }
        }
        // Keep an operand after an arrow whose expression is a string.
        if literal {
            out[start] = b'_';
        }
    }
    String::from_utf8(out).unwrap()
}

fn delimiter_delta(line: &str) -> isize {
    line.bytes()
        .map(|b| match b {
            b'(' | b'[' | b'{' => 1,
            b')' | b']' | b'}' => -1,
            _ => 0,
        })
        .sum()
}

fn brace_end(code: &str, arrow: bool) -> usize {
    let mut depth = 0usize;
    let mut body = false;
    for (i, b) in code.bytes().enumerate() {
        match b {
            b'{' | b'(' | b'[' => {
                if depth == 0 && b == b'{' {
                    body = true
                }
                depth += 1;
            }
            b'}' | b')' | b']' => {
                depth = depth.saturating_sub(1);
                if body && depth == 0 {
                    return i + 1 + usize::from(arrow && code.as_bytes().get(i + 1) == Some(&b';'));
                }
            }
            b';' if depth == 0 => return i + 1,
            b'\n' if arrow && depth == 0 && !code[..i].trim_end().ends_with("=>") => return i,
            _ => {}
        }
    }
    code.len()
}

pub fn list_symbols<'a>(path: &'a str, src: &'a str) -> Vec<Symbol<'a>> {
    static RS: OnceLock<Regex> = OnceLock::new();
    static JS: OnceLock<Regex> = OnceLock::new();
    static PY: OnceLock<Regex> = OnceLock::new();
    let ext = path.rsplit('.').next().unwrap_or("");
    let py = ext == "py";
    let rust = ext == "rs";
    let (cache, pattern) = match ext {
        "rs" => (
            &RS,
            concat!(
                r"^(?:(?:pub(?:\([^)]*\))?|async|unsafe|const|extern(?:\s+_)?)\s+)*",
                r"(fn|struct|enum|trait|impl)(?:<[^>]+>)?\s+(\w+)"
            ),
        ),
        "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" => (
            &JS,
            concat!(
                r"^(?:(?:export|default|declare|abstract|async)\s+)*",
                r"(function\*?|class|interface|const)\s+([\w$]+)"
            ),
        ),
        "py" => (&PY, r"^(?:async\s+)?(def|class)\s+(\w+)"),
        _ => return vec![],
    };
    let re = cache.get_or_init(|| Regex::new(pattern).unwrap());
    let masked = mask(src, py, rust);
    let mut out = vec![];
    let mut offset = 0;
    for (line_no, line) in masked.split_inclusive('\n').enumerate() {
        let original = &src[offset..offset + line.len()];
        let indent = original.len() - original.trim_start().len();
        let start = offset + indent;
        offset += line.len();
        let Some(c) = re.captures(&line[indent..]) else {
            continue;
        };
        let name = c.get(2).unwrap();
        let kind = match &c[1] {
            "const" => {
                let tail = &masked[start + name.end()..];
                let Some((lhs, rhs)) = tail.split_once('=') else {
                    continue;
                };
                if lhs.contains([';', '\n'])
                    || !rhs.split([';', '\n']).next().unwrap_or("").contains("=>")
                {
                    continue;
                }
                "arrow_function"
            }
            "fn" | "def" | "function" | "function*" => "function",
            "class" => "class",
            "struct" => "struct",
            "enum" => "enum",
            "trait" => "trait",
            "impl" => "impl",
            _ => "interface",
        };
        let end = if py {
            let mut end = offset;
            let mut depth = delimiter_delta(line);
            for next in masked[offset..].split_inclusive('\n') {
                let raw = &src[end..end + next.len()];
                if depth <= 0
                    && !raw.trim().is_empty()
                    && raw.len() - raw.trim_start().len() <= indent
                {
                    break;
                }
                depth += delimiter_delta(next);
                end += next.len();
            }
            end
        } else {
            start + brace_end(&masked[start..], kind == "arrow_function")
        };
        let body = src[start..end].trim_end();
        out.push(Symbol {
            path,
            name: &src[start + name.start()..start + name.end()],
            kind,
            start_line: line_no + 1,
            end_line: line_no + body.lines().count(),
            start_byte: start,
            end_byte: start + body.len(),
        });
    }
    out
}

pub fn read_symbol<'a>(path: &'a str, src: &'a str, name: &str) -> Result<Symbol<'a>> {
    let mut found = list_symbols(path, src)
        .into_iter()
        .filter(|s| s.name == name);
    let first = found
        .next()
        .ok_or_else(|| format!("symbol not found: {name}"))?;
    if found.next().is_some() {
        return Err(format!("ambiguous symbol: {name}"));
    }
    Ok(first)
}

pub fn replace_symbol(src: &str, s: &Symbol<'_>, replacement: &str) -> String {
    let mut text = src.to_owned();
    text.replace_range(s.start_byte..s.end_byte, replacement);
    text
}
