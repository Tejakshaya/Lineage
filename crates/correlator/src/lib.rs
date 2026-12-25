mod parse;
mod symbol;
pub use parse::parse_diff;
pub use symbol::{anchor_by_symbol, translate_line_or_anchor};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiffHunk {
    pub file: String,
    pub old_start: usize,
    pub new_start: usize,
    pub old_count: usize,
    pub new_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoverageEntry {
    pub file: String,
    pub line: usize,
    pub tests: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProdHit {
    pub file: String,
    pub line: usize,
    pub endpoints: Vec<String>,
    pub req_per_min: f64,
    pub err_rate: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AnnotatedLine {
    pub file: String,
    pub line: usize,
    pub tests: Vec<String>,
    pub endpoints: Vec<String>,
    pub req_per_min: f64,
    pub err_rate: f64,
}

/// Map an old line number to its new line number using diff hunks.
/// Returns None if the line was deleted or is out of range.
pub fn translate_line(hunks: &[DiffHunk], file: &str, old_line: usize) -> Option<usize> {
    let mut offset: i64 = 0;
    for h in hunks {
        if h.file != file {
            continue;
        }
        let old_end = h.old_start + h.old_count;
        if old_line < h.old_start {
            let new = old_line as i64 + offset;
            if new < 0 { return None; }
            return Some(new as usize);
        }
        if old_line < old_end {
            let in_hunk = old_line - h.old_start;
            if in_hunk < h.new_count {
                let new = h.new_start + in_hunk;
                return Some(new);
            }
            return None; // deleted line
        }
        // line after this hunk: accumulate shift
        offset += h.new_count as i64 - h.old_count as i64;
    }
    let new = old_line as i64 + offset;
    if new < 0 { return None; }
    Some(new as usize)
}

/// Correlate coverage and prod hits onto the new diff lines.
pub fn correlate(
    hunks: &[DiffHunk],
    coverage: &[CoverageEntry],
    prod: &[ProdHit],
) -> Vec<AnnotatedLine> {
    // index coverage/prod by (file, new_line) after translation
    let mut cov_map: BTreeMap<(String, usize), Vec<String>> = BTreeMap::new();
    for c in coverage {
        // translate old line -> new line using hunks for that file
        if let Some(new_line) = translate_line(hunks, &c.file, c.line) {
            cov_map
                .entry((c.file.clone(), new_line))
                .or_default()
                .extend(c.tests.clone());
        }
    }
    // aggregate prod hits per (file,new_line): merge endpoints, sum req, max err
    let mut prod_map: BTreeMap<(String, usize), ProdHit> = BTreeMap::new();
    for p in prod {
        if let Some(new_line) = translate_line(hunks, &p.file, p.line) {
            let key = (p.file.clone(), new_line);
            let entry = prod_map.entry(key).or_insert_with(|| ProdHit {
                file: p.file.clone(),
                line: new_line,
                endpoints: vec![],
                req_per_min: 0.0,
                err_rate: 0.0,
            });
            for e in &p.endpoints {
                if !entry.endpoints.contains(e) {
                    entry.endpoints.push(e.clone());
                }
            }
            entry.req_per_min += p.req_per_min;
            if p.err_rate > entry.err_rate {
                entry.err_rate = p.err_rate;
            }
        }
    }

    // collect all keys: coverage + prod + every changed new line from hunks
    let mut keys: BTreeSet<(String, usize)> = BTreeSet::new();
    for k in cov_map.keys() {
        keys.insert(k.clone());
    }
    for k in prod_map.keys() {
        keys.insert(k.clone());
    }
    for h in hunks {
        for l in h.new_start..(h.new_start + h.new_count) {
            keys.insert((h.file.clone(), l));
        }
    }

    keys.par_iter()
        .map(|(file, line)| {
            let tests = cov_map.get(&(file.clone(), *line)).cloned().unwrap_or_default();
            let (endpoints, req, err) = match prod_map.get(&(file.clone(), *line)) {
                Some(p) => (p.endpoints.clone(), p.req_per_min, p.err_rate),
                None => (vec![], 0.0, 0.0),
            };
            AnnotatedLine {
                file: file.clone(),
                line: *line,
                tests,
                endpoints,
                req_per_min: req,
                err_rate: err,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translate_unchanged_line() {
        let hunks = vec![];
        assert_eq!(translate_line(&hunks, "a.rs", 5), Some(5));
    }

    #[test]
    fn translate_inside_hunk() {
        let hunks = vec![DiffHunk {
            file: "a.rs".into(),
            old_start: 10,
            new_start: 10,
            old_count: 3,
            new_count: 5,
        }];
        assert_eq!(translate_line(&hunks, "a.rs", 11), Some(11));
    }

    #[test]
    fn translate_deleted_line() {
        let hunks = vec![DiffHunk {
            file: "a.rs".into(),
            old_start: 10,
            new_start: 10,
            old_count: 3,
            new_count: 1,
        }];
        // offset 2 >= new_count 1 => deleted
        assert_eq!(translate_line(&hunks, "a.rs", 12), None);
    }

    #[test]
    fn correlate_joins() {
        let hunks = vec![];
        let cov = vec![CoverageEntry {
            file: "a.rs".into(),
            line: 5,
            tests: vec!["t1".into()],
        }];
        let prod = vec![ProdHit {
            file: "a.rs".into(),
            line: 5,
            endpoints: vec!["/api".into()],
            req_per_min: 10.0,
            err_rate: 0.01,
        }];
        let out = correlate(&hunks, &cov, &prod);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].tests, vec!["t1"]);
        assert_eq!(out[0].endpoints, vec!["/api"]);
    }
}

    #[test]
    fn correlate_aggregates_prod() {
        let hunks = vec![];
        let prod = vec![
            ProdHit { file: "a.rs".into(), line: 5, endpoints: vec!["/a".into()], req_per_min: 1.0, err_rate: 0.1 },
            ProdHit { file: "a.rs".into(), line: 5, endpoints: vec!["/b".into()], req_per_min: 2.0, err_rate: 0.2 },
        ];
        let out = correlate(&hunks, &[], &prod);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].endpoints, vec!["/a", "/b"]);
        assert!((out[0].req_per_min - 3.0).abs() < 1e-9);
    }

    #[test]
    fn parse_diff_basic() {
        let diff = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,2 +1,3 @@\n line1\n+line2\n line3\n";
        let h = parse_diff(diff);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].new_count, 3);
    }
