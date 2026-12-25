mod parse;
pub use parse::parse_diff;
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
    /// For each old line in this hunk (index = old_line - old_start),
    /// the corresponding new line. None = deleted line.
    pub old_to_new: Vec<Option<usize>>,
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

/// Contract: CoverageEntry.line and ProdHit.line are BASE (pre-PR / old)
/// line numbers, keyed to the base commit SHA. translate_line converts them
/// to HEAD (post-PR / new) line numbers. Lines already on head are not
/// translated (callers pass only base-sourced hits).
///
/// Map an old line number to its new line number using diff hunks.
/// Returns None if the line was deleted or is out of range.
pub fn translate_line(hunks: &[DiffHunk], file: &str, old_line: usize) -> Option<usize> {
    let mut offset: i64 = 0;
    for h in hunks {
        if h.file != file {
            continue;
        }
        if old_line < h.old_start {
            let new = old_line as i64 + offset;
            if new < 0 {
                return None;
            }
            return Some(new as usize);
        }
        if old_line < h.old_start + h.old_count {
            let idx = old_line - h.old_start;
            return h.old_to_new.get(idx).copied().flatten();
        }
        // line after this hunk: accumulate shift
        offset += h.new_count as i64 - h.old_count as i64;
    }
    let new = old_line as i64 + offset;
    if new < 0 {
        return None;
    }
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
            let tests = cov_map
                .get(&(file.clone(), *line))
                .cloned()
                .unwrap_or_default();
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

    // ---- DiffHunk construction helpers ----

    fn hunk(
        file: &str,
        old_start: usize,
        new_start: usize,
        old_count: usize,
        new_count: usize,
        old_to_new: Vec<Option<usize>>,
    ) -> DiffHunk {
        DiffHunk {
            file: file.into(),
            old_start,
            new_start,
            old_count,
            new_count,
            old_to_new,
        }
    }

    // ---- translate_line ----

    #[test]
    fn translate_unchanged_line() {
        let hunks = vec![];
        assert_eq!(translate_line(&hunks, "a.rs", 5), Some(5));
    }

    #[test]
    fn translate_before_hunk_offset() {
        // hunk at old_start=1 adds one line -> old 5 (after hunk) -> new 6
        let hunks = vec![hunk("a.rs", 1, 1, 1, 2, vec![Some(1)])];
        assert_eq!(translate_line(&hunks, "a.rs", 5), Some(6));
    }

    #[test]
    fn translate_context_line_inside_hunk() {
        // @@ -10,3 +10,3 @@  all context
        let hunks = vec![hunk(
            "a.rs",
            10,
            10,
            3,
            3,
            vec![Some(10), Some(11), Some(12)],
        )];
        assert_eq!(translate_line(&hunks, "a.rs", 11), Some(11));
    }

    #[test]
    fn translate_modified_line_inside_hunk() {
        // @@ -5,3 +6,4 @@  old: 5(ctx) 6(del) 7(ctx)  -> new: 5(ctx) 6(add) 7(ctx) 8(ctx)
        // old 5 -> new 5, old 6 -> None (deleted), old 7 -> new 8
        let hunks = vec![hunk("a.rs", 5, 5, 3, 4, vec![Some(5), None, Some(8)])];
        assert_eq!(translate_line(&hunks, "a.rs", 5), Some(5));
        assert_eq!(translate_line(&hunks, "a.rs", 6), None);
        assert_eq!(translate_line(&hunks, "a.rs", 7), Some(8));
    }

    #[test]
    fn translate_deleted_line() {
        let hunks = vec![hunk("a.rs", 10, 10, 3, 1, vec![Some(10), None, None])];
        assert_eq!(translate_line(&hunks, "a.rs", 11), None);
        assert_eq!(translate_line(&hunks, "a.rs", 12), None);
    }

    #[test]
    fn translate_after_hunk_cumulative_offset() {
        // @@ -10,2 +10,4 @@  (2 old lines -> 4 new lines, +2 shift)
        // old 12 (after hunk) -> new 14
        let hunks = vec![hunk("a.rs", 10, 10, 2, 4, vec![Some(10), Some(11)])];
        assert_eq!(translate_line(&hunks, "a.rs", 12), Some(14));
    }

    #[test]
    fn translate_line_after_deletion_shift() {
        // @@ -5,3 +5,1 @@  (3 old -> 1 new, -2 shift)
        // old 8 (after hunk) -> new 6
        let hunks = vec![hunk("a.rs", 5, 5, 3, 1, vec![Some(5), None, None])];
        assert_eq!(translate_line(&hunks, "a.rs", 8), Some(6));
    }

    #[test]
    fn translate_multiple_hunks() {
        // hunk1: @@ -1,2 +1,3 @@ (+1 shift)
        // hunk2: @@ -5,2 +7,2 @@ (old 5->new 7, old 6->new 8)
        // old 3 (between hunks): new 4 (+1)
        // old 5 (in hunk2): new 7
        // old 9 (after both): new 10 (+1 total)
        let hunks = vec![
            hunk("a.rs", 1, 1, 2, 3, vec![Some(1), Some(2)]),
            hunk("a.rs", 5, 7, 2, 2, vec![Some(7), Some(8)]),
        ];
        assert_eq!(translate_line(&hunks, "a.rs", 3), Some(4));
        assert_eq!(translate_line(&hunks, "a.rs", 5), Some(7));
        assert_eq!(translate_line(&hunks, "a.rs", 9), Some(10));
    }

    #[test]
    fn translate_different_file_no_shift() {
        let hunks = vec![hunk("b.rs", 10, 10, 2, 4, vec![Some(10), Some(11)])];
        // a.rs has no hunks -> no shift
        assert_eq!(translate_line(&hunks, "a.rs", 5), Some(5));
    }

    #[test]
    fn translate_out_of_range_negative() {
        let hunks = vec![hunk("a.rs", 1, 1, 5, 0, vec![None, None, None, None, None])];
        // all lines deleted, nothing after -> offset = -5
        // old 1 -> None (deleted), old 6 -> new 1 (6-5)
        assert_eq!(translate_line(&hunks, "a.rs", 1), None);
        assert_eq!(translate_line(&hunks, "a.rs", 6), Some(1));
    }

    // ---- parse_diff ----

    #[test]
    fn parse_diff_basic() {
        let diff = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,2 +1,3 @@\n line1\n+line2\n line3\n";
        let h = parse_diff(diff);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].new_count, 3);
        assert_eq!(h[0].old_to_new, vec![Some(1), Some(3)]);
    }

    #[test]
    fn parse_diff_deletions_and_additions() {
        let diff =
            "diff --git a/a.rs b/a.rs\n@@ -5,4 +6,5 @@\n ctx1\n-del1\n ctx2\n+add1\n+add2\n ctx3\n";
        let h = parse_diff(diff);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].old_start, 5);
        assert_eq!(h[0].old_count, 4);
        assert_eq!(h[0].new_start, 6);
        assert_eq!(h[0].new_count, 5);
        // old 5->new 6 (ctx), old 6->None (del), old 7->new 7 (ctx), old 8->new 10 (ctx, after 2 adds)
        assert_eq!(h[0].old_to_new, vec![Some(6), None, Some(7), Some(10)]);
    }

    #[test]
    fn parse_diff_addition_only_hunk() {
        let diff = "diff --git a/a.rs b/a.rs\n@@ -0,0 +1,3 @@\n+line1\n+line2\n+line3\n";
        let h = parse_diff(diff);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].old_count, 0);
        assert_eq!(h[0].new_count, 3);
        assert_eq!(h[0].old_to_new, vec![]);
    }

    #[test]
    fn parse_diff_deletion_only_hunk() {
        let diff = "diff --git a/a.rs b/a.rs\n@@ -5,3 +5,0 @@\n-del1\n-del2\n-del3\n";
        let h = parse_diff(diff);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].new_count, 0);
        assert_eq!(h[0].old_to_new, vec![None, None, None]);
    }

    #[test]
    fn parse_diff_multiple_files() {
        let diff = "diff --git a/a.rs b/a.rs\n@@ -1,1 +1,1 @@\n-line\n+newline\ndiff --git a/b.rs b/b.rs\n@@ -10,1 +10,1 @@\n-line\n+newline\n";
        let h = parse_diff(diff);
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].file, "a.rs");
        assert_eq!(h[1].file, "b.rs");
    }

    #[test]
    fn parse_diff_crlf() {
        let diff = "diff --git a/a.rs b/a.rs\r\n@@ -1,1 +1,1 @@\r\n-line\r\n+newline\r\n";
        let h = parse_diff(diff);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].old_to_new, vec![None]);
    }
    #[test]
    fn parse_diff_multiple_hunks() {
        let diff = "diff --git a/a.rs b/a.rs\n@@ -1,2 +1,3 @@\n line1\n+line2\n line3\n@@ -10,1 +11,1 @@\n-old\n+new\n";
        let h = parse_diff(diff);
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].old_to_new, vec![Some(1), Some(3)]);
        assert_eq!(h[1].old_to_new, vec![None]);
    }

    #[test]
    fn parse_diff_no_newline_marker() {
        let diff = "diff --git a/a.rs b/a.rs\n@@ -1,2 +1,2 @@\n-line\n+newline\n\\ No newline at end of file\n";
        let h = parse_diff(diff);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].old_to_new, vec![None]);
    }

    #[test]
    fn parse_diff_quoted_path_with_spaces() {
        let diff = "diff --git \"a/path with spaces.rs\" \"b/path with spaces.rs\"\n@@ -1,1 +1,1 @@\n-line\n+newline\n";
        let h = parse_diff(diff);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].file, "path with spaces.rs");
    }

    // ---- correlate end-to-end ----

    #[test]
    fn correlate_maps_old_hit_to_correct_new_line() {
        // @@ -5,3 +6,4 @@  old: 5(ctx) 6(del) 7(ctx) -> new: 5(ctx) 6(add) 7(ctx) 8(ctx)
        // coverage on old line 7 -> should land on new line 8
        let hunks = vec![hunk("a.rs", 5, 5, 3, 4, vec![Some(5), None, Some(8)])];
        let cov = vec![CoverageEntry {
            file: "a.rs".into(),
            line: 7,
            tests: vec!["t1".into()],
        }];
        let out = correlate(&hunks, &cov, &[]);
        // all 4 new lines appear; the one at line 8 carries the test
        let hit = out.iter().find(|a| a.line == 8);
        assert!(hit.is_some());
        assert_eq!(hit.unwrap().tests, vec!["t1"]);
    }

    #[test]
    fn correlate_drops_deleted_line_hit() {
        // old line 6 is deleted -> its test must not appear anywhere
        let hunks = vec![hunk("a.rs", 5, 5, 3, 4, vec![Some(5), None, Some(8)])];
        let cov = vec![CoverageEntry {
            file: "a.rs".into(),
            line: 6,
            tests: vec!["t1".into()],
        }];
        let out = correlate(&hunks, &cov, &[]);
        assert!(!out.iter().any(|a| a.tests.contains(&"t1".into())));
    }

    #[test]
    fn correlate_merge_after_translation() {
        // two coverage entries on old lines that translate to same new line
        let hunks = vec![hunk("a.rs", 1, 1, 2, 2, vec![Some(1), Some(2)])];
        let cov = vec![
            CoverageEntry {
                file: "a.rs".into(),
                line: 1,
                tests: vec!["t1".into()],
            },
            CoverageEntry {
                file: "a.rs".into(),
                line: 2,
                tests: vec!["t2".into()],
            },
        ];
        let out = correlate(&hunks, &cov, &[]);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn correlate_includes_unchanged_new_lines_from_hunks() {
        // hunk adds new lines that have no coverage/prod -> still appear in output
        let hunks = vec![hunk("a.rs", 1, 1, 1, 3, vec![Some(1)])];
        let out = correlate(&hunks, &[], &[]);
        // new lines 1, 2, 3 all included
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].line, 1);
        assert_eq!(out[1].line, 2);
        assert_eq!(out[2].line, 3);
    }
}
