use crate::DiffHunk;
use regex::Regex;

pub fn parse_diff(diff: &str) -> Vec<DiffHunk> {
    let mut hunks = Vec::new();
    let mut old_file: Option<String> = None;
    let mut new_file: Option<String> = None;
    let mut fallback_path = String::new();

    let re_old_path = Regex::new(r"^--- (?:a/)?(.+)$").unwrap();
    let re_new_path = Regex::new(r"^\+\+\+ (?:b/)?(.+)$").unwrap();
    let re_hunk = Regex::new(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@").unwrap();

    let mut lines = diff.lines().peekable();

    while let Some(line) = lines.next() {
        let line = line.trim_end_matches('\r');

        if line.starts_with("diff --git ") {
            fallback_path = extract_diff_path(line);
            old_file = Some(fallback_path.clone());
            new_file = Some(fallback_path.clone());
            continue;
        }

        if line == "--- /dev/null" {
            old_file = Some(String::new());
            continue;
        }
        if line == "+++ /dev/null" {
            new_file = Some(String::new());
            continue;
        }

        if let Some(c) = re_old_path.captures(line) {
            old_file = Some(unquote_git_path(&c[1]));
            continue;
        }
        if let Some(c) = re_new_path.captures(line) {
            new_file = Some(unquote_git_path(&c[1]));
            continue;
        }

        if let Some(c) = re_hunk.captures(line) {
            let hunk_old_file = old_file.clone().unwrap_or_else(|| fallback_path.clone());
            let hunk_new_file = new_file.clone().unwrap_or_else(|| fallback_path.clone());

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

            let old_to_new = parse_hunk_body(&mut lines, new_start, old_count, new_count);

            hunks.push(DiffHunk {
                file: hunk_new_file.clone(),
                old_file: hunk_old_file,
                new_file: hunk_new_file,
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

/// Parse the body of a single hunk, producing an old→new line map.
/// `old_to_new[i]` is the new line for old line `old_start + i`, or None if deleted.
/// Adjacent `-`/`+` runs are paired as modifications (positional).
#[allow(clippy::while_let_on_iterator)]
fn parse_hunk_body(
    lines: &mut std::iter::Peekable<std::str::Lines<'_>>,
    new_start: usize,
    old_count: usize,
    new_count: usize,
) -> Vec<Option<usize>> {
    let mut old_to_new: Vec<Option<usize>> = Vec::with_capacity(old_count);
    let mut new_line = new_start;
    let mut remaining_old = old_count;
    let mut remaining_new = new_count;

    let mut pending_removals: Vec<usize> = Vec::new(); // indices into old_to_new
    let mut pending_adds: Vec<usize> = Vec::new(); // new line numbers

    while let Some(content_line) = lines.next() {
        let content_line = content_line.trim_end_matches('\r');

        if content_line.is_empty() {
            continue;
        }

        let prefix = content_line.as_bytes().first().copied();

        match prefix {
            Some(b' ') => {
                // flush pending modifications: pair removals with adds positionally
                for (i, &pos) in pending_removals.iter().enumerate() {
                    old_to_new[pos] = pending_adds.get(i).copied();
                }
                pending_removals.clear();
                pending_adds.clear();

                old_to_new.push(Some(new_line));
                new_line += 1;
                remaining_old -= 1;
                remaining_new -= 1;
            }
            Some(b'-') => {
                pending_removals.push(old_to_new.len());
                old_to_new.push(None); // placeholder; may be updated on flush
                remaining_old -= 1;
            }
            Some(b'+') => {
                pending_adds.push(new_line);
                new_line += 1;
                remaining_new -= 1;
            }
            Some(b'\\') => continue, // \ No newline at end of file
            _ => break,
        }

        if remaining_old == 0 && remaining_new == 0 {
            break;
        }
    }

    // any removals never paired with an addition are pure deletions
    for &pos in &pending_removals {
        old_to_new[pos] = None;
    }

    old_to_new
}

fn extract_diff_path(header: &str) -> String {
    let rest = &header["diff --git ".len()..];

    // quoted path: diff --git "a/OLD" "b/NEW"
    if let Some(inner) = rest.strip_prefix('"') {
        if let Some(end) = inner.find('"') {
            // quoted segment including both surrounding quotes, so unquote_git_path
            // can strip them and decode C-style/octal escapes
            let quoted = &rest[0..=1 + end];
            let path = unquote_git_path(quoted);
            return path.strip_prefix("a/").unwrap_or(&path).to_string();
        }
    }

    // unquoted: diff --git a/OLD b/NEW
    // shortcut: splits on first " b/"; paths containing " b/" are misparsed.
    // upgrade to a proper diff parser (e.g. similar/imara-diff) if needed.
    if let Some((a_part, _)) = rest.split_once(" b/") {
        return a_part.strip_prefix("a/").unwrap_or(a_part).to_string();
    }

    String::new()
}

/// Unquote a git C-style quoted path. Non-quoted paths are returned as-is.
fn unquote_git_path(s: &str) -> String {
    let s = s.trim();
    if !s.starts_with('"') || !s.ends_with('"') || s.len() < 2 {
        return s.to_string();
    }
    let inner = &s[1..s.len() - 1];
    let mut out: Vec<u8> = Vec::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(&next) = chars.peek() {
                match next {
                    'n' => {
                        chars.next();
                        out.push(b'\n');
                    }
                    't' => {
                        chars.next();
                        out.push(b'\t');
                    }
                    'r' => {
                        chars.next();
                        out.push(b'\r');
                    }
                    '"' => {
                        chars.next();
                        out.push(b'"');
                    }
                    '\\' => {
                        chars.next();
                        out.push(b'\\');
                    }
                    '0'..='7' => {
                        let mut oct = String::new();
                        oct.push(next);
                        chars.next();
                        for _ in 0..2 {
                            if let Some(&d) = chars.peek() {
                                if d.is_ascii_digit() && d <= '7' {
                                    oct.push(d);
                                    chars.next();
                                } else {
                                    break;
                                }
                            } else {
                                break;
                            }
                        }
                        if let Ok(val) = u8::from_str_radix(&oct, 8) {
                            out.push(val);
                        }
                    }
                    _ => {
                        chars.next();
                        for b in next.encode_utf8(&mut [0; 4]).bytes() {
                            out.push(b);
                        }
                    }
                }
            } else {
                out.push(b'\\');
            }
        } else {
            for b in c.encode_utf8(&mut [0; 4]).bytes() {
                out.push(b);
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(&e.into_bytes()).into_owned())
}
