use crate::DiffHunk;
use regex::Regex;

/// Locate the function/struct/class symbol enclosing `old_line` in `old_content`,
/// then find the same symbol in `new_content` and return its starting line.
///
/// Fallback for `translate_line` when a line has shifted beyond what diff-hunk
/// offsets can resolve. Regex-based (Go/Python/Rust-ish); upgrade to tree-sitter
/// when multi-language precision is required.
///
/// shortcut: regex symbol detection, needs old+new file contents not threaded
/// through correlate; upgrade to tree-sitter + file-content plumbing when needed.
pub fn anchor_by_symbol(old_content: &str, new_content: &str, old_line: usize) -> Option<usize> {
    let old = symbol_lines(old_content);
    let (_, name) = old.iter().rev().find(|(start, _)| *start <= old_line)?;
    symbol_lines(new_content)
        .into_iter()
        .find(|(_, n)| n == name)
        .map(|(start, _)| start)
}

/// Lines that begin a symbol definition: (1-based start line, symbol name).
fn symbol_lines(content: &str) -> Vec<(usize, String)> {
    let re = Regex::new(
        r"(?:func|fn|def)\s+([A-Za-z_]\w*)\s*\(|class\s+([A-Za-z_]\w*)|type\s+([A-Za-z_]\w*)\b",
    )
    .unwrap();
    content
        .lines()
        .enumerate()
        .filter_map(|(i, line)| {
            let n = i + 1;
            re.captures(line).and_then(|c| {
                c.get(1)
                    .map(|m| (n, m.as_str().to_string()))
                    .or_else(|| c.get(2).map(|m| (n, m.as_str().to_string())))
                    .or_else(|| c.get(3).map(|m| (n, m.as_str().to_string())))
            })
        })
        .collect()
}

/// Translate `old_line` through diff hunks, falling back to symbol anchoring
/// when the line cannot be mapped (shifted or deleted).
pub fn translate_line_or_anchor(
    hunks: &[DiffHunk],
    old_content: &str,
    new_content: &str,
    file: &str,
    old_line: usize,
) -> Option<usize> {
    crate::translate_line(hunks, file, old_line)
        .or_else(|| anchor_by_symbol(old_content, new_content, old_line))
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "package main\n\nfunc Foo() {\n    x := 1\n    return x\n}\n\nfunc Bar() {\n    return 2\n}\n";
    const NEW: &str = "package main\n\nimport \"fmt\"\n\nfunc Foo() {\n    x := 1\n    return x\n}\n\nfunc Bar() {\n    return 2\n}\n";

    #[test]
    fn anchor_shifts_with_symbol() {
        // Foo moved from line 3 to line 5 due to import inserted above it
        assert_eq!(anchor_by_symbol(OLD, NEW, 4), Some(5));
    }

    #[test]
    fn anchor_no_enclosing_symbol() {
        // line 1 is before any symbol definition
        assert_eq!(anchor_by_symbol(OLD, NEW, 1), None);
    }

    #[test]
    fn anchor_removed_symbol_returns_none() {
        let no_bar = "package main\n\nfunc Foo() {\n    return 1\n}\n";
        // old_line 9 is inside Bar in OLD; Bar removed in new
        assert_eq!(anchor_by_symbol(OLD, no_bar, 9), None);
    }

    #[test]
    fn translate_line_or_anchor_uses_hunks_first() {
        let hunks = vec![DiffHunk {
            file: "a.rs".into(),
            old_start: 1,
            new_start: 1,
            old_count: 1,
            new_count: 1,
        }];
        assert_eq!(
            translate_line_or_anchor(&hunks, "", "", "a.rs", 1),
            Some(1)
        );
    }
}
