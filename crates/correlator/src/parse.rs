use crate::DiffHunk;
use regex::Regex;
use std::sync::OnceLock;

static HUNK_RE: OnceLock<Regex> = OnceLock::new();

fn hunk_re() -> &'static Regex {
    HUNK_RE.get_or_init(|| Regex::new(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@").unwrap())
}

pub fn parse_diff(diff: &str) -> Vec<DiffHunk> {
    tracing::debug!(diff_len = diff.len(), "parsing diff");
    let re_hunk = hunk_re();

    let mut hunks: Vec<DiffHunk> = Vec::new();
    let mut lines = diff.lines().peekable();

    let mut old_file: Option<String> = None;
    let mut new_file: Option<String> = None;
    let mut fallback: Option<(String, String)> = None;
    let mut pending_rename: Option<(String, String)> = None;
    let mut hunks_since_diff = 0usize;

    while let Some(line) = lines.next() {
        let line = line.trim_end_matches('\r');

        if line.starts_with("diff --git ") {
            let rest = line.strip_prefix("diff --git ").unwrap_or(line);
            flush_pending_rename(&mut hunks, &mut pending_rename, hunks_since_diff);
            hunks_since_diff = 0;
            fallback = split_diff_git_paths(rest);
            old_file = fallback.as_ref().map(|(old, _)| old.clone());
            new_file = fallback.as_ref().map(|(_, new)| new.clone());
            continue;
        }

        if let Some(rest) = line.strip_prefix("rename from ") {
            let from = rest.trim_end_matches('\r').to_string();
            pending_rename = Some((from, String::new()));
            old_file = pending_rename.as_ref().map(|(from, _)| from.clone());
            new_file = old_file.clone();
            continue;
        }
        if let Some(rest) = line.strip_prefix("rename to ") {
            let to = rest.trim_end_matches('\r').to_string();
            if let Some((_, new)) = pending_rename.as_mut() {
                *new = to.clone();
                new_file = Some(to);
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("copy from ") {
            let from = rest.trim_end_matches('\r').to_string();
            pending_rename = Some((from, String::new()));
            old_file = pending_rename.as_ref().map(|(from, _)| from.clone());
            new_file = old_file.clone();
            continue;
        }
        if let Some(rest) = line.strip_prefix("copy to ") {
            let to = rest.trim_end_matches('\r').to_string();
            if let Some((_, new)) = pending_rename.as_mut() {
                *new = to.clone();
                new_file = Some(to);
            }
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

        if let Some(rest) = line.strip_prefix("--- ") {
            old_file = parse_diff_path(rest, "a/");
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            new_file = parse_diff_path(rest, "b/");
            continue;
        }

        let Some(c) = re_hunk.captures(line) else {
            continue;
        };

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

        let old_to_new = parse_hunk_body(&mut lines, old_count, new_count, new_start);

        let hunk_old = old_file
            .clone()
            .or_else(|| fallback.as_ref().map(|(old, _)| old.clone()))
            .unwrap_or_default();
        let hunk_new = new_file
            .clone()
            .or_else(|| fallback.as_ref().map(|(_, new)| new.clone()))
            .unwrap_or_default();

        hunks.push(DiffHunk {
            file: hunk_new.clone(),
            old_file: hunk_old,
            new_file: hunk_new,
            old_start,
            new_start,
            old_count,
            new_count,
            old_to_new,
        });
        hunks_since_diff += 1;
    }

    flush_pending_rename(&mut hunks, &mut pending_rename, hunks_since_diff);

    hunks
}

fn flush_pending_rename(
    hunks: &mut Vec<DiffHunk>,
    pending_rename: &mut Option<(String, String)>,
    hunks_since_diff: usize,
) {
    let Some((from, to)) = pending_rename.take() else {
        return;
    };
    if hunks_since_diff != 0 || from.is_empty() || to.is_empty() {
        return;
    }
    hunks.push(DiffHunk {
        file: to.clone(),
        old_file: from.clone(),
        new_file: to,
        old_start: 1,
        new_start: 1,
        old_count: 0,
        new_count: 0,
        old_to_new: Vec::new(),
    });
}

/// Parse `--- ` / `+++ ` path text, stripping the `a/`/`b/` prefix and
/// decoding git C-style quoting. `/dev/null` becomes an empty path.
fn parse_diff_path(rest: &str, prefix: &str) -> Option<String> {
    let rest = rest.strip_suffix('\t').unwrap_or(rest);
    if rest == "/dev/null" {
        return Some(String::new());
    }
    let unquoted = if rest.starts_with('"') {
        unquote_git_path(rest)
    } else {
        rest.to_string()
    };
    Some(
        unquoted
            .strip_prefix(prefix)
            .unwrap_or(&unquoted)
            .to_string(),
    )
}

/// Parse the two paths from a `diff --git` line. Handles quoted paths with
/// C-style escapes and unquoted paths; extra tokens (malformed input) are ignored.
fn split_diff_git_paths(rest: &str) -> Option<(String, String)> {
    let mut tokens: Vec<(String, bool)> = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut in_quotes = false;
    let mut has = false;

    for c in rest.chars() {
        if in_quotes {
            if c == '"' {
                in_quotes = false;
                current.push('"');
            } else {
                current.push(c);
            }
        } else if c.is_whitespace() {
            if has {
                tokens.push((std::mem::take(&mut current), quoted));
                has = false;
                quoted = false;
            }
        } else if c == '"' {
            in_quotes = true;
            quoted = true;
            has = true;
            current.push('"');
        } else {
            current.push(c);
            has = true;
        }
    }
    if has {
        tokens.push((current, quoted));
    }

    // Rejoin unquoted paths that contain spaces: git normally quotes them, but
    // if an unquoted path slipped through, find the `b/` boundary that best
    // balances old/new path token counts (git format: `a/<old> b/<new>`).
    // Paths containing `b/` with spaces are genuinely ambiguous without quotes.
    if tokens.len() > 2 && tokens.iter().all(|t| !t.1) {
        let mut best_i = None;
        let mut best_diff = usize::MAX;
        for (i, t) in tokens.iter().enumerate().skip(1) {
            if t.0.starts_with("b/") {
                let old_count = i.saturating_sub(1); // tokens after `a/`
                let new_count = tokens.len() - i; // tokens after `b/`
                let diff = old_count.abs_diff(new_count);
                if diff < best_diff {
                    best_diff = diff;
                    best_i = Some(i);
                }
            }
        }
        if let Some(i) = best_i {
            let first = tokens[..i]
                .iter()
                .map(|t| t.0.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let second = tokens[i..]
                .iter()
                .map(|t| t.0.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let old = first.strip_prefix("a/").unwrap_or(&first).to_string();
            let new = second.strip_prefix("b/").unwrap_or(&second).to_string();
            return Some((old, new));
        }
    }

    let (old_raw, old_q) = tokens.first()?;
    let (new_raw, new_q) = tokens.get(1)?;
    let old = if *old_q {
        unquote_git_path(old_raw)
    } else {
        old_raw.clone()
    };
    let new = if *new_q {
        unquote_git_path(new_raw)
    } else {
        new_raw.clone()
    };
    Some((
        old.strip_prefix("a/").unwrap_or(&old).to_string(),
        new.strip_prefix("b/").unwrap_or(&new).to_string(),
    ))
}

/// Decode a git C-style quoted path. Non-quoted input is returned as-is.
/// Preserves leading/trailing spaces and handles octal, hex, and C escapes.
fn unquote_git_path(s: &str) -> String {
    if !(s.starts_with('"') && s.ends_with('"') && s.len() >= 2) {
        return s.to_string();
    }
    let body = &s[1..s.len() - 1];

    let bytes = body.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i += 1;
                match bytes.get(i).copied() {
                    Some(b'"') => {
                        out.push(b'"');
                        i += 1;
                    }
                    Some(b'\\') => {
                        out.push(b'\\');
                        i += 1;
                    }
                    Some(b'n') => {
                        out.push(b'\n');
                        i += 1;
                    }
                    Some(b't') => {
                        out.push(b'\t');
                        i += 1;
                    }
                    Some(b'r') => {
                        out.push(b'\r');
                        i += 1;
                    }
                    Some(b'b') => {
                        out.push(0x08);
                        i += 1;
                    }
                    Some(b'f') => {
                        out.push(0x0c);
                        i += 1;
                    }
                    Some(b'v') => {
                        out.push(0x0b);
                        i += 1;
                    }
                    Some(b'a') => {
                        out.push(0x07);
                        i += 1;
                    }
                    Some(c) if (b'0'..=b'7').contains(&c) => {
                        let mut value = u32::from(c - b'0');
                        i += 1;
                        for _ in 0..2 {
                            match bytes.get(i).copied() {
                                Some(d) if (b'0'..=b'7').contains(&d) => {
                                    value = value * 8 + u32::from(d - b'0');
                                    i += 1;
                                }
                                _ => break,
                            }
                        }
                        out.push(value as u8);
                    }
                    Some(b'x') => {
                        i += 1;
                        let start = i;
                        let mut value = 0u32;
                        for _ in 0..2 {
                            match bytes.get(i).copied() {
                                Some(d) if d.is_ascii_hexdigit() => {
                                    value = value * 16 + (d as char).to_digit(16).unwrap_or(0);
                                    i += 1;
                                }
                                _ => break,
                            }
                        }
                        if i == start {
                            out.push(b'x');
                        } else {
                            out.push(value as u8);
                        }
                    }
                    Some(other) => {
                        out.push(b'\\');
                        out.push(other);
                        i += 1;
                    }
                    None => out.push(b'\\'),
                }
            }
            _ => {
                let ch = body[i..].chars().next().unwrap_or('\0');
                out.extend_from_slice(ch.encode_utf8(&mut [0u8; 4]).as_bytes());
                i += ch.len_utf8();
            }
        }
    }

    String::from_utf8_lossy(&out).into_owned()
}

/// Parse the body of a single hunk, producing an old→new line map.
/// `old_to_new[i]` is the new line for old line `old_start + i`, or None if deleted.
///
/// Removals and additions are aligned with an LCS pass over their content: equal
/// content lines are paired; unmatched removals stay `None` and unmatched
/// additions become insertions. An addition run immediately before a removal run
/// is flushed as insertions before the removal run starts.
fn parse_hunk_body(
    lines: &mut std::iter::Peekable<std::str::Lines<'_>>,
    old_count: usize,
    new_count: usize,
    new_start: usize,
) -> Vec<Option<usize>> {
    enum Entry {
        Ctx,
        Del(String),
        Add(String),
    }

    // Collect hunk body entries.
    let mut entries: Vec<Entry> = Vec::new();
    let mut remaining_old = old_count;
    let mut remaining_new = new_count;
    loop {
        let kind = match lines
            .peek()
            .map(|line| line.trim_end_matches('\r').as_bytes().first().copied())
        {
            Some(Some(b' ')) => 0u8,
            Some(Some(b'-')) => 1u8,
            Some(Some(b'+')) => 2u8,
            Some(Some(b'\\')) => {
                lines.next();
                continue;
            }
            Some(None) => {
                lines.next();
                continue;
            }
            Some(Some(_)) | None => break,
        };

        let raw = lines.next().unwrap().trim_end_matches('\r').to_string();
        let content = if raw.len() > 1 {
            raw[1..].to_string()
        } else {
            String::new()
        };
        match kind {
            0 => {
                if remaining_old == 0 || remaining_new == 0 {
                    break;
                }
                entries.push(Entry::Ctx);
                remaining_old -= 1;
                remaining_new -= 1;
            }
            1 => {
                if remaining_old == 0 {
                    break;
                }
                entries.push(Entry::Del(content));
                remaining_old -= 1;
            }
            2 => {
                if remaining_new == 0 {
                    break;
                }
                entries.push(Entry::Add(content));
                remaining_new -= 1;
            }
            _ => break,
        }

        if remaining_old == 0 && remaining_new == 0 {
            break;
        }
    }

    // Build old_to_new.
    let mut old_to_new: Vec<Option<usize>> = Vec::with_capacity(old_count);
    let mut new_line = new_start;

    // Buffers for current replacement block.
    let mut removals: Vec<(usize, String)> = Vec::new(); // (index in old_to_new, content)
    let mut additions: Vec<(usize, String)> = Vec::new(); // (new line number, content)

    fn flush_block(
        old_to_new: &mut [Option<usize>],
        removals: &mut Vec<(usize, String)>,
        additions: &mut Vec<(usize, String)>,
    ) {
        if removals.is_empty() && additions.is_empty() {
            return;
        }
        // LCS between removal contents and addition contents.
        let n = removals.len();
        let m = additions.len();
        // dp[i][j] = LCS length of removals[i..] and additions[j..]
        let mut dp = vec![vec![0usize; m + 1]; n + 1];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                if removals[i].1 == additions[j].1 {
                    dp[i][j] = 1 + dp[i + 1][j + 1];
                } else {
                    dp[i][j] = dp[i + 1][j].max(dp[i][j + 1]);
                }
            }
        }
        // Walk to pair matched lines.
        let mut i = 0;
        let mut j = 0;
        while i < n && j < m {
            if removals[i].1 == additions[j].1 {
                old_to_new[removals[i].0] = Some(additions[j].0);
                i += 1;
                j += 1;
            } else if dp[i + 1][j] >= dp[i][j + 1] {
                // try positional pairing with remaining additions
                if j < m {
                    old_to_new[removals[i].0] = Some(additions[j].0);
                    i += 1;
                    j += 1;
                } else {
                    old_to_new[removals[i].0] = None;
                    i += 1;
                }
            } else {
                j += 1;
            }
        }
        for k in i..n {
            old_to_new[removals[k].0] = None;
        }
        removals.clear();
        additions.clear();
    }

    for e in entries {
        match e {
            Entry::Ctx => {
                // flush any pending replacement block
                flush_block(&mut old_to_new, &mut removals, &mut additions);
                old_to_new.push(Some(new_line));
                new_line += 1;
            }
            Entry::Del(content) => {
                // additions before this deletion are insertions
                if !additions.is_empty() {
                    flush_block(&mut old_to_new, &mut removals, &mut additions);
                    // additions that were flushed already cleared; but they were insertions with no removals -> nothing to map, fine
                }
                let idx = old_to_new.len();
                old_to_new.push(None);
                removals.push((idx, content));
            }
            Entry::Add(content) => {
                additions.push((new_line, content));
                new_line += 1;
            }
        }
    }
    flush_block(&mut old_to_new, &mut removals, &mut additions);

    old_to_new
}




