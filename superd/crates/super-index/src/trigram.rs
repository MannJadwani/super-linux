use regex_syntax::hir::{literal::Extractor, Hir, HirKind};
use std::collections::{HashMap, HashSet};

pub type FileId = u32;
type Gram = [u8; 3];

fn grams(bytes: &[u8]) -> impl Iterator<Item = Gram> + '_ {
    bytes.windows(3).map(|w| {
        [
            w[0].to_ascii_lowercase(),
            w[1].to_ascii_lowercase(),
            w[2].to_ascii_lowercase(),
        ]
    })
}

#[derive(Default)]
pub struct Postings(HashMap<Gram, Vec<FileId>>);

impl Postings {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn insert(&mut self, id: FileId, source: &str) {
        for gram in grams(source.as_bytes()).collect::<HashSet<_>>() {
            let ids = self.0.entry(gram).or_default();
            if let Err(i) = ids.binary_search(&id) {
                ids.insert(i, id);
            }
        }
    }

    pub fn remove(&mut self, id: FileId, source: &str) {
        for gram in grams(source.as_bytes()).collect::<HashSet<_>>() {
            if let Some(ids) = self.0.get_mut(&gram) {
                if let Ok(i) = ids.binary_search(&id) {
                    ids.remove(i);
                }
                if ids.is_empty() {
                    self.0.remove(&gram);
                }
            }
        }
    }

    // None means scan all files. Some(empty) proves that no file matches.
    pub fn candidates(&self, literal: &[u8]) -> Option<Vec<FileId>> {
        let mut lists = Vec::new();
        for gram in grams(literal) {
            let Some(ids) = self.0.get(&gram) else {
                return Some(Vec::new());
            };
            lists.push(ids);
        }
        lists.sort_unstable_by_key(|ids| ids.len());
        let (first, rest) = lists.split_first()?;
        let mut result = (*first).clone();
        for ids in rest {
            result.retain(|id| ids.binary_search(id).is_ok());
            if result.is_empty() {
                break;
            }
        }
        Some(result)
    }

    pub fn regex_candidates(&self, pattern: &str) -> Option<Vec<FileId>> {
        let hir = regex_syntax::parse(pattern).ok()?;
        if let Some(bytes) = required_literal(&hir) {
            return self.candidates(bytes);
        }
        // Every possible prefix must be represented, including Unicode case
        // folds. A short or unknown alternative forces a full scan.
        let prefixes = Extractor::new().extract(&hir);
        let mut union = Vec::new();
        for prefix in prefixes.literals()? {
            union.extend(self.candidates(prefix.as_bytes())?);
        }
        union.sort_unstable();
        union.dedup();
        Some(union)
    }
}

// A literal inside an optional group or one branch of an alternation
// cannot safely exclude files. Look through mandatory nodes only.
fn required_literal(hir: &Hir) -> Option<&[u8]> {
    match hir.kind() {
        HirKind::Literal(lit) if lit.0.len() >= 3 => Some(&lit.0),
        HirKind::Capture(c) => required_literal(&c.sub),
        HirKind::Repetition(r) if r.min > 0 => required_literal(&r.sub),
        HirKind::Concat(parts) => parts
            .iter()
            .filter_map(required_literal)
            .max_by_key(|s| s.len()),
        _ => None,
    }
}
