use crate::DiffHunk;
use regex::Regex;

pub fn parse_diff(diff: &str) -> Vec<DiffHunk> {
    let mut hunks = Vec::new();
    let mut current_file = String::new();
    let re_file = Regex::new(r"^diff --git a/(.+) b/(.+)$").unwrap();
    let re_hunk = Regex::new(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@").unwrap();
    for line in diff.lines() {
        if let Some(c) = re_file.captures(line) {
            current_file = c.get(2).unwrap().as_str().to_string();
            continue;
        }
        if let Some(c) = re_hunk.captures(line) {
            let old_start: usize = c.get(1).unwrap().as_str().parse().unwrap_or(1);
            let old_count: usize = c.get(2).map(|m| m.as_str().parse().unwrap_or(1)).unwrap_or(1);
            let new_start: usize = c.get(3).unwrap().as_str().parse().unwrap_or(1);
            let new_count: usize = c.get(4).map(|m| m.as_str().parse().unwrap_or(1)).unwrap_or(1);
            hunks.push(DiffHunk {
                file: current_file.clone(),
                old_start,
                new_start,
                old_count,
                new_count,
            });
        }
    }
    hunks
}
