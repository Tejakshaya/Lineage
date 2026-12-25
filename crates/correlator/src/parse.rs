use crate::DiffHunk;
use regex::Regex;

pub fn parse_diff(diff: &str) -> Vec<DiffHunk> {
    let mut hunks = Vec::new();
    let mut current_file = String::new();

    let re_hunk = Regex::new(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@").unwrap();

    let mut lines = diff.lines();

    while let Some(line) = lines.next() {
        let line = line.trim_end_matches('\r');

        if line.starts_with("diff --git ") {
            current_file = extract_file_path(line);
            continue;
        }

        if let Some(c) = re_hunk.captures(line) {
            let old_start: usize = c.get(1).unwrap().as_str().parse().unwrap_or(1);
            let old_count: usize = c
                .get(2)
                .map(|m| m.as_str().parse().unwrap_or(1))
                .unwrap_or(1);
            let new_start: usize = c.get(3).unwrap().as_str().parse().unwrap_or(1);
            let new_count: usize = c
                .get(4)
                .map(|m| m.as_str().parse().unwrap_or(1))
                .unwrap_or(1);

            let mut old_to_new: Vec<Option<usize>> = Vec::with_capacity(old_count);
            let mut new_line = new_start;
            let mut remaining_old = old_count;
            let mut remaining_new = new_count;

            for content_line in lines.by_ref() {
                let content_line = content_line.trim_end_matches('\r');

                if content_line.is_empty() {
                    continue;
                }

                let prefix = &content_line[..1];

                match prefix {
                    " " => {
                        old_to_new.push(Some(new_line));
                        new_line += 1;
                        remaining_old -= 1;
                        remaining_new -= 1;
                    }
                    "-" => {
                        old_to_new.push(None);
                        remaining_old -= 1;
                    }
                    "+" => {
                        new_line += 1;
                        remaining_new -= 1;
                    }
                    "\\" => continue,
                    _ => break,
                }

                if remaining_old == 0 && remaining_new == 0 {
                    break;
                }
            }

            hunks.push(DiffHunk {
                file: current_file.clone(),
                old_start,
                new_start,
                old_count,
                new_count,
                old_to_new,
            });
        }
    }

    hunks
}

fn extract_file_path(header: &str) -> String {
    let rest = &header["diff --git ".len()..];
    if let Some(quoted) = rest.strip_prefix('"') {
        if let Some(end) = quoted.find('"') {
            let a_path = &quoted[..end];
            return a_path.strip_prefix("a/").unwrap_or(a_path).to_string();
        }
    }
    // shortcut: splits on first " b/"; paths containing " b/" are misparsed.
    // upgrade to a proper git diff parser (e.g. similar/imara-diff) if needed.
    if let Some((a_part, _)) = rest.split_once(" b/") {
        return a_part.strip_prefix("a/").unwrap_or(a_part).to_string();
    }
    String::new()
}
