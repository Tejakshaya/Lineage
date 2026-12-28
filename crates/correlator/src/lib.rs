mod parse;
pub use parse::parse_diff;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DiffHunk {
    pub file: String,
    /// Path on the base (pre-PR) side — used for translation lookup.
    pub old_file: String,
    /// Path on the head (post-PR) side — used for output/annotations.
    pub new_file: String,
    pub old_start: usize,
    pub new_start: usize,
    pub old_count: usize,
    pub new_count: usize,
    /// For each old line in this hunk (index = old_line - old_start),
    /// the corresponding new line. None = deleted line.
    #[serde(default)]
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
    /// True when coverage data mapped to this line (test names may still be
    /// empty, e.g. Codecov v2 coverage arrays without test attribution).
    pub has_coverage: bool,
    /// True when this line was deleted in the diff. Only set when a base-side
    /// line has coverage/prod data but no corresponding head line (deleted).
    pub deleted: bool,
}

/// Contract: CoverageEntry.line and ProdHit.line are BASE (pre-PR / old)
/// line numbers, keyed to the base commit SHA. translate_line converts them
/// to HEAD (post-PR / new) line numbers. Lines already on head are not
/// translated (callers pass only base-sourced hits).
///
/// The diff base must match the coverage/prod base/deploy SHA; if the branch
/// or deploy moved, the mapping is unsound.
///
/// Map an old line number to its new line number using diff hunks.
/// Returns None if the line was deleted or is out of range.
pub fn translate_line(hunks: &[DiffHunk], file: &str, old_line: usize) -> Option<usize> {
    if file.is_empty() {
        return None;
    }
    let mut relevant: Vec<&DiffHunk> = hunks
        .iter()
        .filter(|h| !h.old_file.is_empty() && h.old_file == file)
        .collect();
    relevant.sort_by_key(|h| h.old_start);

    let mut offset: i64 = 0;
    for h in relevant {
        if h.old_count == 0 && h.new_count == 0 && h.old_file != h.new_file {
            // synthetic hunk for a pure rename: content is unchanged, so lines map
            // by identity but still respect accumulated offset from prior hunks.
            let new = old_line as i64 + offset;
            if new < 0 {
                return None;
            }
            return Some(new as usize);
        }
        if h.old_count == 0 {
            // insertion-only hunk: old_line == old_start is the line right
            // before the insertion (unchanged); later lines shift by new_count.
            if old_line <= h.old_start {
                let new = old_line as i64 + offset;
                if new < 0 {
                    return None;
                }
                return Some(new as usize);
            }
            offset += h.new_count as i64;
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
#[tracing::instrument(skip(hunks, coverage, prod))]
pub fn correlate(
    hunks: &[DiffHunk],
    coverage: &[CoverageEntry],
    prod: &[ProdHit],
) -> Vec<AnnotatedLine> {
    if hunks.is_empty() {
        return vec![];
    }
    // Map base paths to head paths so coverage/prod keys match output lines.
    let mut old_to_new: HashMap<&str, &str> = HashMap::new();
    let mut new_to_old: HashMap<&str, &str> = HashMap::new();
    for h in hunks {
        if !h.old_file.is_empty() {
            old_to_new
                .entry(h.old_file.as_str())
                .or_insert(h.new_file.as_str());
            new_to_old
                .entry(h.new_file.as_str())
                .or_insert(h.old_file.as_str());
        }
    }

    // index coverage/prod by (file, new_line) after translation
    let mut cov_map: BTreeMap<(String, usize), Vec<String>> = BTreeMap::new();
    for c in coverage {
        // If a provider reports against head/new paths, map back to base path.
        let base_file = new_to_old
            .get(c.file.as_str())
            .copied()
            .unwrap_or(c.file.as_str());
        let new_file = old_to_new.get(base_file).copied().unwrap_or(base_file);
        // translate old line -> new line using hunks for that file
        if let Some(new_line) = translate_line(hunks, base_file, c.line) {
            cov_map
                .entry((new_file.to_string(), new_line))
                .or_default()
                .extend(c.tests.clone());
        }
    }
    // aggregate prod hits per (file,new_line): merge endpoints, sum req, max err
    let mut prod_map: BTreeMap<(String, usize), ProdHit> = BTreeMap::new();
    for p in prod {
        let base_file = new_to_old
            .get(p.file.as_str())
            .copied()
            .unwrap_or(p.file.as_str());
        let new_file = old_to_new.get(base_file).copied().unwrap_or(base_file);
        if let Some(new_line) = translate_line(hunks, base_file, p.line) {
            let key = (new_file.to_string(), new_line);
            let entry = prod_map.entry(key).or_insert_with(|| ProdHit {
                file: new_file.to_string(),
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
            // Sum traffic across all series mapped to this line; deduping by
            // endpoint here would drop legitimate distinct series.
            entry.req_per_min += p.req_per_min;
            if p.err_rate > entry.err_rate {
                entry.err_rate = p.err_rate;
            }
        }
    }

    // collect all keys: only lines within hunk new-line ranges
    let mut hunk_lines: BTreeSet<(String, usize)> = BTreeSet::new();
    let mut pure_rename_files: BTreeSet<String> = BTreeSet::new();
    for h in hunks {
        if h.old_count == 0
            && h.new_count == 0
            && !h.old_file.is_empty()
            && h.old_file != h.new_file
        {
            pure_rename_files.insert(h.new_file.clone());
        }
        for l in h.new_start..(h.new_start + h.new_count) {
            hunk_lines.insert((h.new_file.clone(), l));
        }
    }
    let mut keys: BTreeSet<(String, usize)> = BTreeSet::new();
    if hunk_lines.is_empty() {
        // pure rename or no hunks: include all translated entries
        for k in cov_map.keys() {
            keys.insert(k.clone());
        }
        for k in prod_map.keys() {
            keys.insert(k.clone());
        }
    } else {
        for k in cov_map.keys() {
            if hunk_lines.contains(k) || pure_rename_files.contains(&k.0) {
                keys.insert(k.clone());
            }
        }
        for k in prod_map.keys() {
            if hunk_lines.contains(k) || pure_rename_files.contains(&k.0) {
                keys.insert(k.clone());
            }
        }
        for k in &hunk_lines {
            keys.insert(k.clone());
        }
    }

    // collect all keys: only lines within hunk new-line ranges
    let mut hunk_lines: BTreeSet<(String, usize)> = BTreeSet::new();
    let mut pure_rename_files: BTreeSet<String> = BTreeSet::new();
    let mut deleted_keys: BTreeSet<(String, usize)> = BTreeSet::new();
    for h in hunks {
        if h.old_count == 0
            && h.new_count == 0
            && !h.old_file.is_empty()
            && h.old_file != h.new_file
        {
            pure_rename_files.insert(h.new_file.clone());
        }
        for l in h.new_start..(h.new_start + h.new_count) {
            hunk_lines.insert((h.new_file.clone(), l));
        }
        // Deleted lines: old lines with old_to_new[idx] == None.
        // Surface them when they carry coverage or prod traffic (risk signal).
        if h.old_count > 0 {
            for (idx, mapped) in h.old_to_new.iter().enumerate() {
                if mapped.is_none() {
                    let old_line = h.old_start + idx;
                    let has_cov = coverage
                        .iter()
                        .any(|c| c.file == h.old_file && c.line == old_line);
                    let has_prod = prod
                        .iter()
                        .any(|p| p.file == h.old_file && p.line == old_line);
                    if has_cov || has_prod {
                        deleted_keys.insert((h.old_file.clone(), old_line));
                    }
                }
            }
        }
    }
    let mut keys: BTreeSet<(String, usize)> = BTreeSet::new();
    if hunk_lines.is_empty() {
        // pure rename or no hunks: include all translated entries
        for k in cov_map.keys() {
            keys.insert(k.clone());
        }
        for k in prod_map.keys() {
            keys.insert(k.clone());
        }
    } else {
        for k in cov_map.keys() {
            if hunk_lines.contains(k) || pure_rename_files.contains(&k.0) {
                keys.insert(k.clone());
            }
        }
        for k in prod_map.keys() {
            if hunk_lines.contains(k) || pure_rename_files.contains(&k.0) {
                keys.insert(k.clone());
            }
        }
        for k in &hunk_lines {
            keys.insert(k.clone());
        }
    }

    let mut out: Vec<AnnotatedLine> = keys
        .par_iter()
        .map(|(file, line)| {
            let tests = cov_map
                .get(&(file.clone(), *line))
                .cloned()
                .unwrap_or_default();
            let (endpoints, req, err_rate) = match prod_map.get(&(file.clone(), *line)) {
                Some(p) => (p.endpoints.clone(), p.req_per_min, p.err_rate),
                None => (vec![], 0.0, 0.0),
            };
            AnnotatedLine {
                file: file.clone(),
                line: *line,
                tests,
                endpoints,
                req_per_min: req,
                err_rate,
                has_coverage: cov_map.contains_key(&(file.clone(), *line)),
                deleted: false,
            }
        })
        .collect();

    // Append deleted lines with their base-side coverage/prod data.
    for (file, line) in deleted_keys {
        let c = coverage.iter().find(|c| c.file == file && c.line == line);
        let tests = c.map(|c| c.tests.clone()).unwrap_or_default();
        let p = prod.iter().find(|p| p.file == file && p.line == line);
        let (endpoints, req, err_rate) = match p {
            Some(p) => (p.endpoints.clone(), p.req_per_min, p.err_rate),
            None => (vec![], 0.0, 0.0),
        };
        out.push(AnnotatedLine {
            file,
            line,
            tests,
            endpoints,
            req_per_min: req,
            err_rate,
            has_coverage: c.is_some(),
            deleted: true,
        });
    }

    out.sort_by(|a, b| a.file.cmp(&b.file).then_with(|| a.line.cmp(&b.line)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- DiffHunk construction helper ----

    fn hunk(
        old_file: &str,
        new_file: &str,
        old_start: usize,
        new_start: usize,
        old_count: usize,
        new_count: usize,
        old_to_new: Vec<Option<usize>>,
    ) -> DiffHunk {
        DiffHunk {
            file: new_file.into(),
            old_file: old_file.into(),
            new_file: new_file.into(),
            old_start,
            new_start,
            old_count,
            new_count,
            old_to_new,
        }
    }

    fn cov(file: &str, line: usize, tests: &[&str]) -> CoverageEntry {
        CoverageEntry {
            file: file.into(),
            line,
            tests: tests.iter().map(|s| s.to_string()).collect(),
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
        let hunks = vec![hunk("a.rs", "a.rs", 1, 1, 1, 2, vec![Some(1)])];
        assert_eq!(translate_line(&hunks, "a.rs", 5), Some(6));
    }

    #[test]
    fn translate_context_line_inside_hunk() {
        let hunks = vec![hunk(
            "a.rs",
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
        // old: 5(ctx) 6(mod->7) 7(ctx)  -> new: 5(ctx) 6(mod) 7(ctx) 8(ctx)
        let hunks = vec![hunk(
            "a.rs",
            "a.rs",
            5,
            5,
            3,
            4,
            vec![Some(5), Some(7), Some(8)],
        )];
        assert_eq!(translate_line(&hunks, "a.rs", 5), Some(5));
        assert_eq!(translate_line(&hunks, "a.rs", 6), Some(7));
        assert_eq!(translate_line(&hunks, "a.rs", 7), Some(8));
    }

    #[test]
    fn translate_deleted_line() {
        let hunks = vec![hunk(
            "a.rs",
            "a.rs",
            10,
            10,
            3,
            1,
            vec![Some(10), None, None],
        )];
        assert_eq!(translate_line(&hunks, "a.rs", 11), None);
        assert_eq!(translate_line(&hunks, "a.rs", 12), None);
    }

    #[test]
    fn translate_after_hunk_cumulative_offset() {
        let hunks = vec![hunk("a.rs", "a.rs", 10, 10, 2, 4, vec![Some(10), Some(11)])];
        assert_eq!(translate_line(&hunks, "a.rs", 12), Some(14));
    }

    #[test]
    fn translate_line_after_deletion_shift() {
        let hunks = vec![hunk("a.rs", "a.rs", 5, 5, 3, 1, vec![Some(5), None, None])];
        assert_eq!(translate_line(&hunks, "a.rs", 8), Some(6));
    }

    #[test]
    fn translate_multiple_hunks() {
        let hunks = vec![
            hunk("a.rs", "a.rs", 1, 1, 2, 3, vec![Some(1), Some(2)]),
            hunk("a.rs", "a.rs", 5, 7, 2, 2, vec![Some(7), Some(8)]),
        ];
        assert_eq!(translate_line(&hunks, "a.rs", 3), Some(4));
        assert_eq!(translate_line(&hunks, "a.rs", 5), Some(7));
        assert_eq!(translate_line(&hunks, "a.rs", 9), Some(10));
    }

    #[test]
    fn translate_different_file_no_shift() {
        let hunks = vec![hunk("b.rs", "b.rs", 10, 10, 2, 4, vec![Some(10), Some(11)])];
        assert_eq!(translate_line(&hunks, "a.rs", 5), Some(5));
    }

    #[test]
    fn translate_out_of_range_negative() {
        let hunks = vec![hunk(
            "a.rs",
            "a.rs",
            1,
            1,
            5,
            0,
            vec![None, None, None, None, None],
        )];
        assert_eq!(translate_line(&hunks, "a.rs", 1), None);
        assert_eq!(translate_line(&hunks, "a.rs", 6), Some(1));
    }

    #[test]
    fn translate_zero_old_count_insertion_boundary() {
        // @@ -6,0 +7,2 @@  insertion at old 6
        // old 6 (before insertion) -> unchanged; old 7+ -> shifted by 2
        let hunks = vec![hunk("a.rs", "a.rs", 6, 7, 0, 2, vec![])];
        assert_eq!(translate_line(&hunks, "a.rs", 6), Some(6));
        assert_eq!(translate_line(&hunks, "a.rs", 7), Some(9));
    }

    #[test]
    fn translate_zero_old_count_with_prior_offset() {
        // prior hunk +1 shift, then insertion-only hunk at old 6
        let hunks = vec![
            hunk("a.rs", "a.rs", 1, 1, 1, 2, vec![Some(1)]),
            hunk("a.rs", "a.rs", 6, 7, 0, 2, vec![]),
        ];
        // old 3 (before insertion hunk, after prior +1): new 4
        assert_eq!(translate_line(&hunks, "a.rs", 3), Some(4));
        // old 6 (at insertion boundary): new 7 (6 + prior offset 1)
        assert_eq!(translate_line(&hunks, "a.rs", 6), Some(7));
        // old 8 (after insertion): new 11 (8 + 1 prior + 2 insertion)
        assert_eq!(translate_line(&hunks, "a.rs", 8), Some(11));
    }

    #[test]
    fn translate_old_file_keys_translation() {
        // rename: old path src/a.rs, new path src/b.rs
        let hunks = vec![hunk("src/a.rs", "src/b.rs", 1, 1, 1, 1, vec![Some(1)])];
        // translation keys on old_file
        assert_eq!(translate_line(&hunks, "src/a.rs", 1), Some(1));
        // new_file is not the translation key: no hunk matches old_file="src/b.rs",
        // so the line is returned unchanged (no shift)
        assert_eq!(translate_line(&hunks, "src/b.rs", 1), Some(1));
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
        // old 5->new 6 (ctx), old 6->None (del), old 7->new 7 (ctx), old 8->new 10 (ctx)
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
        assert_eq!(h[0].old_to_new, vec![Some(1)]);
    }

    #[test]
    fn parse_diff_multiple_hunks() {
        let diff = "diff --git a/a.rs b/a.rs\n@@ -1,2 +1,3 @@\n line1\n+line2\n line3\n@@ -10,1 +11,1 @@\n-old\n+new\n";
        let h = parse_diff(diff);
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].old_to_new, vec![Some(1), Some(3)]);
        assert_eq!(h[1].old_to_new, vec![Some(11)]);
    }

    #[test]
    fn parse_diff_no_newline_marker() {
        let diff = "diff --git a/a.rs b/a.rs\n@@ -1,1 +1,1 @@\n-line\n+newline\n\\ No newline at end of file\n";
        let h = parse_diff(diff);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].old_to_new, vec![Some(1)]);
    }

    #[test]
    fn parse_diff_quoted_path_with_spaces() {
        let diff = "diff --git \"a/path with spaces.rs\" \"b/path with spaces.rs\"\n@@ -1,1 +1,1 @@\n-line\n+newline\n";
        let h = parse_diff(diff);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].file, "path with spaces.rs");
    }

    #[test]
    fn parse_diff_rename_old_new_paths() {
        let diff = "diff --git a/src/a.rs b/src/b.rs\n--- a/src/a.rs\n+++ b/src/b.rs\n@@ -1,1 +1,1 @@\n-line\n+newline\n";
        let h = parse_diff(diff);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].old_file, "src/a.rs");
        assert_eq!(h[0].new_file, "src/b.rs");
        assert_eq!(h[0].file, "src/b.rs");
    }

    #[test]
    fn parse_diff_unicode_path_decoded() {
        // git quotes non-ASCII bytes as octal escapes
        let diff = "diff --git \"a/na\\303\\257ve.rs\" \"b/na\\303\\257ve.rs\"\n@@ -1,1 +1,1 @@\n-line\n+newline\n";
        let h = parse_diff(diff);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].file, "naïve.rs");
    }

    #[test]
    fn parse_diff_dev_null_new_file() {
        let diff = "diff --git a/new.rs b/new.rs\n--- /dev/null\n+++ b/new.rs\n@@ -0,0 +1,2 @@\n+line1\n+line2\n";
        let h = parse_diff(diff);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].old_file, "");
        assert_eq!(h[0].new_file, "new.rs");
        assert_eq!(h[0].old_count, 0);
    }

    #[test]
    fn parse_diff_old_to_new_len_matches_old_count() {
        let diff =
            "diff --git a/a.rs b/a.rs\n@@ -5,4 +6,5 @@\n ctx1\n-del1\n ctx2\n+add1\n+add2\n ctx3\n";
        let h = parse_diff(diff);
        assert_eq!(h[0].old_to_new.len(), h[0].old_count);
    }

    #[test]
    fn parse_diff_panic_safe_on_multibyte_prefix() {
        // a hunk body line starting with a multi-byte UTF-8 byte must not panic
        let diff = "diff --git a/a.rs b/a.rs\n@@ -1,1 +1,1 @@\noléline\n+newline\n";
        let h = parse_diff(diff);
        assert_eq!(h.len(), 1);
    }

    #[test]
    fn parse_diff_replacement_at_hunk_end_pairs() {
        let diff = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,2 +1,2 @@\n ctx1\n-old\n+new\n";
        let h = parse_diff(diff);
        assert_eq!(h[0].old_to_new, vec![Some(1), Some(2)]);
    }

    #[test]
    fn parse_diff_insertion_before_replacement_pairs() {
        let diff = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,3 +1,4 @@\n+new0\n-old1\n+new1\n ctx2\n ctx3\n";
        let h = parse_diff(diff);
        assert_eq!(h[0].old_to_new, vec![Some(2), Some(3), Some(4)]);
    }

    #[test]
    fn parse_diff_quoted_hex_and_spaces() {
        let hex = "diff --git a/x b/y\n--- \"a/\\x41.rs\"\n+++ \"b/\\x41.rs\"\n@@ -1,1 +1,1 @@\n-old\n+new\n";
        let h = parse_diff(hex);
        assert_eq!(h[0].old_file, "A.rs");
        assert_eq!(h[0].new_file, "A.rs");

        let spaces = "diff --git a/ lead.rs b/ lead.rs\n--- a/ lead.rs\n+++ b/ lead.rs\n@@ -1,1 +1,1 @@\n-old\n+new\n";
        let h = parse_diff(spaces);
        assert_eq!(h[0].old_file, " lead.rs");
        assert_eq!(h[0].new_file, " lead.rs");
    }

    #[test]
    fn parse_diff_quoted_diff_git_rename_fallback() {
        let diff = "diff --git \"a/src/a.rs\" \"b/src/b.rs\"\n@@ -1,1 +1,1 @@\n-old\n+new\n";
        let h = parse_diff(diff);
        assert_eq!(h[0].old_file, "src/a.rs");
        assert_eq!(h[0].new_file, "src/b.rs");
    }

    #[test]
    fn parse_diff_malformed_counts_do_not_panic() {
        let diff = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,1 +1,3 @@\n-a\n-b\n+c\n+d\ne\n";
        let h = parse_diff(diff);
        assert_eq!(h.len(), 1);
    }

    #[test]
    fn parse_diff_pure_rename_yields_zero_count_hunk() {
        let diff = "diff --git a/old.rs b/new.rs\nsimilarity index 100%\nrename from old.rs\nrename to new.rs\n";
        let h = parse_diff(diff);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].old_file, "old.rs");
        assert_eq!(h[0].new_file, "new.rs");
        assert_eq!(h[0].old_count, 0);
        assert_eq!(h[0].new_count, 0);
        assert!(h[0].old_to_new.is_empty());
    }

    // ---- differential / fuzz tests ----

    /// Reference oracle: translate old line -> new line by walking hunk bodies.
    /// Independent implementation used to cross-check translate_line.
    fn oracle_translate(hunks: &[DiffHunk], file: &str, old_line: usize) -> Option<usize> {
        let mut offset: i64 = 0;
        for h in hunks {
            if h.old_file != file {
                continue;
            }
            if h.old_count == 0 {
                if old_line <= h.old_start {
                    let new = old_line as i64 + offset;
                    return if new < 0 { None } else { Some(new as usize) };
                }
                offset += h.new_count as i64;
                continue;
            }
            if old_line < h.old_start {
                let new = old_line as i64 + offset;
                return if new < 0 { None } else { Some(new as usize) };
            }
            if old_line < h.old_start + h.old_count {
                let idx = old_line - h.old_start;
                return h.old_to_new.get(idx).copied().flatten();
            }
            offset += h.new_count as i64 - h.old_count as i64;
        }
        let new = old_line as i64 + offset;
        if new < 0 {
            None
        } else {
            Some(new as usize)
        }
    }

    #[test]
    fn differential_translate_matches_oracle() {
        // many hand-crafted hunk configurations
        let cases: Vec<(Vec<DiffHunk>, &str, usize)> = vec![
            (vec![], "a.rs", 1),
            (vec![], "a.rs", 100),
            (
                vec![hunk("a.rs", "a.rs", 1, 1, 1, 2, vec![Some(1)])],
                "a.rs",
                1,
            ),
            (
                vec![hunk("a.rs", "a.rs", 1, 1, 1, 2, vec![Some(1)])],
                "a.rs",
                5,
            ),
            (
                vec![hunk("a.rs", "a.rs", 5, 5, 3, 1, vec![Some(5), None, None])],
                "a.rs",
                5,
            ),
            (
                vec![hunk("a.rs", "a.rs", 5, 5, 3, 1, vec![Some(5), None, None])],
                "a.rs",
                6,
            ),
            (
                vec![hunk("a.rs", "a.rs", 5, 5, 3, 1, vec![Some(5), None, None])],
                "a.rs",
                8,
            ),
            (vec![hunk("a.rs", "a.rs", 6, 7, 0, 2, vec![])], "a.rs", 6),
            (vec![hunk("a.rs", "a.rs", 6, 7, 0, 2, vec![])], "a.rs", 7),
            (vec![hunk("a.rs", "a.rs", 6, 7, 0, 2, vec![])], "a.rs", 3),
            (
                vec![
                    hunk("a.rs", "a.rs", 1, 1, 2, 3, vec![Some(1), Some(2)]),
                    hunk("a.rs", "a.rs", 5, 7, 2, 2, vec![Some(7), Some(8)]),
                ],
                "a.rs",
                3,
            ),
            (
                vec![
                    hunk("a.rs", "a.rs", 1, 1, 2, 3, vec![Some(1), Some(2)]),
                    hunk("a.rs", "a.rs", 5, 7, 2, 2, vec![Some(7), Some(8)]),
                ],
                "a.rs",
                9,
            ),
        ];
        for (hunks, file, old_line) in cases {
            let actual = translate_line(&hunks, file, old_line);
            let expected = oracle_translate(&hunks, file, old_line);
            assert_eq!(
                actual, expected,
                "mismatch for old_line={} file={}",
                old_line, file
            );
        }
    }

    #[test]
    fn fuzz_no_panic_on_malformed_input() {
        // malformed / truncated / empty inputs must not panic
        let inputs: Vec<&str> = vec![
            "",
            "not a diff",
            "diff --git a/a.rs b/a.rs\n",
            "diff --git a/a.rs b/a.rs\n@@ -1,1 +1,1 @@\n",
            "diff --git a/a.rs b/a.rs\n@@ -1,1 +1,1 @@\n-old\n",
            "diff --git a/a.rs b/a.rs\n@@ -1,1 +1,1 @@\n+new\n",
            "diff --git a/a.rs b/a.rs\n@@ -0,0 +1,1 @@\n+new\n",
            "diff --git a/a.rs b/a.rs\n@@ -1,0 +1,0 @@\n",
            "diff --git a/a.rs b/a.rs\n@@ -1,1 +1,1 @@\noléline\n+newline\n",
            "diff --git a/a.rs b/a.rs\n@@ -1,5 +1,5 @@\n",
            "diff --git a/a.rs b/a.rs\n@@ -1,1 +1,1 @@\n\\ No newline at end of file\n",
            "diff --git \"a/path with spaces.rs\" \"b/path with spaces.rs\"\n@@ -1,1 +1,1 @@\n-old\n+new\n",
            "diff --git a/dir b/file2.rs b/dir b/file2.rs\n@@ -1,1 +1,1 @@\n-old\n+new\n",
        ];
        for input in inputs {
            let h = parse_diff(input);
            // translate_line on every old line 1..20 should not panic
            for old_line in 1..=20 {
                let _ = translate_line(&h, "a.rs", old_line);
            }
            let _ = correlate(&h, &[], &[]);
        }
    }

    #[test]
    fn fuzz_parse_diff_never_panics() {
        // various malformed inputs
        let inputs: Vec<&str> = vec![
            "",
            "\n",
            "\n\n\n",
            "diff --git",
            "diff --git a/a.rs",
            "@@ -1,1 +1,1 @@",
            "@@ -1,1 +1,1 @@\n",
            "diff --git a/a.rs b/a.rs\n@@ -1,1 +1,1 @@\n",
            "diff --git a/a.rs b/a.rs\n@@ -1,1 +1,1 @@\n@@ -2,2 +2,2 @@\n-old\n+new\n",
            "diff --git a/a.rs b/a.rs\n@@ -abc,1 +1,1 @@\n-old\n+new\n",
        ];
        for input in inputs {
            let _ = parse_diff(input);
        }
    }

    #[test]
    fn differential_real_git_diff() {
        // a real unified diff produced by git
        let diff = "diff --git a/src/main.rs b/src/main.rs\nindex abc..def 100644\n--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,4 +1,6 @@\n fn main() {\n-    println!(\"hello\");\n+    println!(\"hello world\");\n+    let x = 42;\n     println!(\"done\");\n }\n";
        let h = parse_diff(diff);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].file, "src/main.rs");
        assert_eq!(h[0].old_file, "src/main.rs");
        assert_eq!(h[0].old_to_new.len(), h[0].old_count);
        // old 1 (context) -> new 1
        assert_eq!(translate_line(&h, "src/main.rs", 1), Some(1));
        // old 2 (deleted, paired with + as modification) -> new 2
        assert_eq!(translate_line(&h, "src/main.rs", 2), Some(2));
        // old 3 (context "println!(\"done\")") -> new 4
        assert_eq!(translate_line(&h, "src/main.rs", 3), Some(4));
        // old 4 (context "}") -> new 5
        assert_eq!(translate_line(&h, "src/main.rs", 4), Some(5));
    }

    #[test]
    fn correlate_maps_old_hit_to_correct_new_line() {
        let hunks = vec![hunk(
            "a.rs",
            "a.rs",
            5,
            5,
            3,
            4,
            vec![Some(5), Some(7), Some(8)],
        )];
        let cov = vec![CoverageEntry {
            file: "a.rs".into(),
            line: 6,
            tests: vec!["t1".into()],
        }];
        let out = correlate(&hunks, &cov, &[]);
        let hit = out.iter().find(|a| a.line == 7);
        assert!(hit.is_some());
        assert_eq!(hit.unwrap().tests, vec!["t1"]);
    }

    #[test]
    fn correlate_modified_line_at_hunk_end() {
        let diff = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,2 +1,2 @@\n ctx1\n-old\n+new\n";
        let h = parse_diff(diff);
        let out = correlate(&h, &[cov("a.rs", 2, &["t"])], &[]);
        assert!(out
            .iter()
            .any(|a| a.line == 2 && a.tests == vec!["t".to_string()]));
    }

    #[test]
    fn correlate_pure_rename_uses_new_path() {
        let diff = "diff --git a/old.rs b/new.rs\nsimilarity index 100%\nrename from old.rs\nrename to new.rs\n";
        let h = parse_diff(diff);
        let out = correlate(&h, &[cov("old.rs", 1, &["t"])], &[]);
        assert!(out.iter().all(|a| a.file == "new.rs"));
        assert!(out
            .iter()
            .any(|a| a.line == 1 && a.tests == vec!["t".to_string()]));
    }

    #[test]
    fn correlate_surfaces_deleted_line_hit() {
        let hunks = vec![hunk(
            "a.rs",
            "a.rs",
            5,
            5,
            3,
            4,
            vec![Some(5), None, Some(8)],
        )];
        let cov = vec![CoverageEntry {
            file: "a.rs".into(),
            line: 6,
            tests: vec!["t1".into()],
        }];
        let out = correlate(&hunks, &cov, &[]);
        // Deleted line 6 is surfaced with its coverage data and deleted=true.
        let hit = out.iter().find(|a| a.line == 6 && a.deleted);
        assert!(hit.is_some(), "deleted line 6 should be surfaced");
        assert_eq!(hit.unwrap().tests, vec!["t1".to_string()]);
    }

    #[test]
    fn correlate_merge_after_translation() {
        let hunks = vec![hunk("a.rs", "a.rs", 1, 1, 2, 2, vec![Some(1), Some(2)])];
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
        let hunks = vec![hunk("a.rs", "a.rs", 1, 1, 1, 3, vec![Some(1)])];
        let out = correlate(&hunks, &[], &[]);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].line, 1);
        assert_eq!(out[1].line, 2);
        assert_eq!(out[2].line, 3);
    }

    #[test]
    fn correlate_sums_prod_traffic_across_series() {
        // Regression: merging per-line prod hits must sum every series, even
        // when they share an endpoint, rather than only adding the first.
        let hunks = vec![hunk(
            "a.rs",
            "a.rs",
            1,
            1,
            3,
            3,
            vec![Some(1), Some(2), Some(3)],
        )];
        let prod = vec![
            ProdHit {
                file: "a.rs".into(),
                line: 2,
                endpoints: vec!["/a".into()],
                req_per_min: 5.0,
                err_rate: 0.0,
            },
            ProdHit {
                file: "a.rs".into(),
                line: 2,
                endpoints: vec!["/a".into()],
                req_per_min: 7.0,
                err_rate: 0.1,
            },
        ];
        let out = correlate(&hunks, &[], &prod);
        let row = out.iter().find(|a| a.line == 2).unwrap();
        assert_eq!(row.endpoints, vec!["/a"]);
        assert_eq!(row.req_per_min, 12.0);
        assert!((row.err_rate - 0.1).abs() < 1e-9);
    }

    #[test]
    fn correlate_marks_coverage_without_test_names() {
        // Codecov v2 coverage arrays carry line coverage but no test names;
        // correlation must still flag the line as covered.
        let hunks = vec![hunk("a.rs", "a.rs", 1, 1, 1, 1, vec![Some(1)])];
        let cov = vec![CoverageEntry {
            file: "a.rs".into(),
            line: 1,
            tests: vec![],
        }];
        let out = correlate(&hunks, &cov, &[]);
        let row = out.iter().find(|a| a.line == 1).unwrap();
        assert!(row.has_coverage);
        assert!(row.tests.is_empty());
    }
}
