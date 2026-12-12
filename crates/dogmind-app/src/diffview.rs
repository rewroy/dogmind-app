//! A file's changes as rows to draw: what a unified diff says, with each line's numbers on both sides and the colours of its language.
//! The window that draws them is in `ui`; what is here can be told without one.

use crate::highlight::{self, Kind};
use crate::lang::t;
use dogmind_agent::tools::diff_lines_without_file_headers;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    Same,
    Added,
    Removed,
    /// Where a run of changes begins, with what the diff says it is inside, if anything.
    Hunk,
    /// What is no line of the file: that it has no newline at its end, or that it is binary.
    Note,
}

pub struct Row {
    pub kind: RowKind,
    pub old: Option<u32>,
    pub new: Option<u32>,
    /// Zero-based index of the unified diff hunk this row belongs to, if any.
    pub hunk: Option<usize>,
    /// Its text in the colours of its language.
    pub runs: Vec<(String, Kind)>,
}

impl Row {
    pub fn text(&self) -> String {
        self.runs.iter().map(|(text, _)| text.as_str()).collect()
    }
}

/// What can be told of a language from a file's name.
pub fn language_of(path: &str) -> String {
    path.rsplit(['/', '\\']).next().and_then(|name| name.rsplit_once('.')).map_or(String::new(), |(_, extension)| extension.to_lowercase())
}

/// The most of a line that is drawn: no end to it that would have to be measured for nothing.
const LONGEST: usize = 2000;
/// How much of two long lines is shown on each side of where they first differ.
const AROUND: usize = 60;

/// A line as it is drawn: tabs at four columns (an arrow and spaces, where it is a tab that is all there is to a change), and a mark where it is cut.
fn drawn(line: &str, show_tabs: bool) -> String {
    let text = line.trim_end_matches('\r').replace('\t', if show_tabs { "→   " } else { "    " });
    if text.chars().count() > LONGEST {
        format!("{}…", text.chars().take(LONGEST).collect::<String>())
    } else {
        text
    }
}

// Keep the carriage returns so an edit to a line ending stays visible.
fn diff_lines(diff: &str) -> impl Iterator<Item = &str> {
    diff_lines_without_file_headers(diff.split_terminator('\n'))
}

/// Each line and its counterpart in a consecutive block of removals and additions.
fn paired_lines(diff: &str) -> impl Iterator<Item = (&str, Option<&str>)> {
    let mut lines = diff_lines(diff).peekable();
    let mut block = Vec::new();
    let (mut at, mut added_start) = (0, 0);
    std::iter::from_fn(move || {
        if at == block.len() {
            let first = lines.next()?;
            if !first.starts_with('-') {
                return Some((first, None));
            }
            block.clear();
            block.push(first);
            while let Some(old) = lines.next_if(|line| line.starts_with('-')) {
                block.push(old);
            }
            added_start = block.len();
            // Extra additions have no counterpart and can be returned directly from the input.
            for _ in 0..added_start {
                let Some(new) = lines.next_if(|line| line.starts_with('+')) else { break };
                block.push(new);
            }
            at = 0;
        }
        let partner = if at < added_start { at + added_start } else { at - added_start };
        let pair = (block[at], block.get(partner).copied());
        at += 1;
        Some(pair)
    })
}

/// Draw a changed line, showing hidden whitespace or a difference beyond the usual cut.
fn drawn_change(line: &str, partner: Option<&str>) -> (String, bool) {
    let text = line[1..].trim_end_matches('\r');
    if let Some(other) = partner {
        let other = other[1..].trim_end_matches('\r');
        if text != other {
            if (text.contains('\t') || other.contains('\t')) && text.replace('\t', "    ") == other.replace('\t', "    ") {
                return (drawn(text, true), true);
            }
            if text.len() > LONGEST && other.len() > LONGEST && text.chars().count() > LONGEST && other.chars().count() > LONGEST
                && text.chars().take(LONGEST).eq(other.chars().take(LONGEST)) {
                let first = text.chars().zip(other.chars()).position(|(a, b)| a != b).unwrap_or_else(|| text.chars().count().min(other.chars().count()));
                let window = text.chars().skip(first.saturating_sub(AROUND)).take(2 * AROUND).collect::<String>();
                return (drawn(&format!("…{window}…"), false), false);
            }
        }
    }
    (drawn(text, false), false)
}

/// Whether the diff changes nothing but line endings: every removed line is an added line with a carriage return more or less. Which way, if so.
fn only_line_endings(diff: &str) -> Option<&'static str> {
    let mut lines = diff_lines(diff).peekable();
    let mut direction = None;
    let mut removed = Vec::new();
    while let Some(line) = lines.next() {
        if line.starts_with(['+', '\\']) {
            // An unmatched addition or a missing final newline is a visible change.
            return None;
        }
        let Some(first) = line.strip_prefix('-') else { continue };
        removed.push(first);
        while let Some(next) = lines.next_if(|s| s.starts_with('-')) {
            removed.push(&next[1..]);
        }
        // Match replacements at this position. Comparing across context or hunk boundaries hides moves.
        for old in removed.drain(..) {
            let new = lines.next()?.strip_prefix('+')?;
            if old == new {
                continue;
            }
            let change = if !new.ends_with('\r') && old.strip_suffix('\r') == Some(new) {
                "line endings only (CRLF → LF)"
            } else if !old.ends_with('\r') && new.strip_suffix('\r') == Some(old) {
                "line endings only (LF → CRLF)"
            } else {
                return None;
            };
            if direction.is_some_and(|earlier| earlier != change) {
                return None;
            }
            direction = Some(change);
        }
    }
    direction
}

/// `@@ -a,b +c,d @@ what it is in`: where the two sides begin, and the words.
fn hunk_head(line: &str) -> Option<(u32, u32, &str)> {
    let rest = line.strip_prefix("@@ -")?;
    let (old, rest) = rest.split_once(" +")?;
    let (new, words) = rest.split_once(" @@")?;
    let first = |side: &str| side.split(',').next().and_then(|number| number.parse().ok());
    Some((first(old)?, first(new)?, words.trim()))
}

/// Draw at most `most` rows, with an ellipsis if more follow. A visible line may have its counterpart beyond the cutoff.
pub fn rows(diff: &str, path: &str, most: usize) -> Vec<Row> {
    // A file whose every line changed by its ending alone would be a wall of lines that read the same: said once.
    if let Some(words) = only_line_endings(diff) {
        return vec![Row { kind: RowKind::Note, old: None, new: None, hunk: None, runs: vec![(t(words).to_string(), Kind::Comment)] }];
    }
    let language = language_of(path);
    let mut found = Vec::new();
    let (mut old, mut new) = (0, 0);
    let mut hunk_index: Option<usize> = None;
    // (each side has its own comments to be inside of)
    let (mut open_new, mut open_old) = (false, false);
    let colored = |text: String, open: &mut bool| -> Vec<(String, Kind)> {
        match highlight::runs(&text, &language, *open) {
            Some((runs, still)) => {
                *open = still;
                runs
            }
            None => vec![(text, Kind::Plain)],
        }
    };
    for (line, partner) in paired_lines(diff) {
        if found.len() >= most {
            found.push(Row { kind: RowKind::Note, old: None, new: None, hunk: None, runs: vec![("…".to_string(), Kind::Plain)] });
            break;
        }
        if let Some((from, to, words)) = hunk_head(line) {
            (old, new) = (from, to);
            let next_hunk = hunk_index.map_or(0, |idx| idx + 1);
            hunk_index = Some(next_hunk);
            // (a new file, or a change at the very top: nothing has been passed over to mark)
            if !(found.is_empty() && from <= 1 && to <= 1) {
                found.push(Row { kind: RowKind::Hunk, old: None, new: None, hunk: hunk_index, runs: vec![(drawn(words, false), Kind::Comment)] });
            }
            continue;
        }
        // (what git says of the file and not of its lines: the row in the list says it is new or gone)
        const GITS_OWN: [&str; 9] = ["diff --git", "index ", "new file mode", "deleted file mode", "old mode", "new mode", "similarity index", "rename from", "rename to"];
        if GITS_OWN.iter().any(|own| line.starts_with(own)) {
            continue;
        }
        match line.chars().next() {
            Some('+') => {
                let (text, tabs) = drawn_change(line, partner);
                let mut runs = colored(text, &mut open_new);
                if tabs {
                    runs.push((format!("   ← {}", t("tabs and spaces only")), Kind::Comment));
                }
                found.push(Row { kind: RowKind::Added, old: None, new: Some(new), hunk: hunk_index, runs });
                new += 1;
            }
            Some('-') => {
                let (text, _) = drawn_change(line, partner);
                found.push(Row { kind: RowKind::Removed, old: Some(old), new: None, hunk: hunk_index, runs: colored(text, &mut open_old) });
                old += 1;
            }
            Some(' ') => {
                let runs = colored(drawn(&line[1..], false), &mut open_new);
                open_old = open_new;
                found.push(Row { kind: RowKind::Same, old: Some(old), new: Some(new), hunk: hunk_index, runs });
                old += 1;
                new += 1;
            }
            None if old > 0 || new > 0 => {
                found.push(Row { kind: RowKind::Same, old: Some(old), new: Some(new), hunk: hunk_index, runs: Vec::new() });
                old += 1;
                new += 1;
            }
            None => {}
            _ => found.push(Row { kind: RowKind::Note, old: None, new: None, hunk: hunk_index, runs: vec![(drawn(line.trim_start_matches("\\ "), false), Kind::Comment)] }),
        }
    }
    found
}

/// Where each block of changed lines begins.
pub fn change_starts(rows: &[Row]) -> Vec<usize> {
    let changed = |row: &Row| matches!(row.kind, RowKind::Added | RowKind::Removed);
    (0..rows.len()).filter(|&at| changed(&rows[at]) && (at == 0 || !changed(&rows[at - 1]))).collect()
}

/// The block of changes to go to from the row at the top of the view: the next past it or the last before it. None: there is no such one in this file.
pub fn next_change(starts: &[usize], top: usize, forward: bool) -> Option<usize> {
    if forward {
        starts.iter().copied().find(|&at| at > top)
    } else {
        starts.iter().rev().copied().find(|&at| at < top)
    }
}

/// How wide the longest line is, in half-width characters.
pub fn longest(rows: &[Row]) -> usize {
    rows.iter().map(|row| row.runs.iter().flat_map(|(text, _)| text.chars()).map(|c| unicode_width::UnicodeWidthChar::width(c).unwrap_or(0)).sum::<usize>()).max().unwrap_or(0)
}

/// How many digits the largest line number has, for the gutter's width.
pub fn number_width(rows: &[Row]) -> usize {
    rows.iter().flat_map(|row| [row.old, row.new]).flatten().max().unwrap_or(0).to_string().len().max(2)
}

/// Computes a concise line-by-line unified diff (`Same`, `Removed`, `Added`) between `old` and `new`
/// for displaying colored patch previews in approval cards.
pub fn inline_patch_diff(old: &str, new: &str) -> Vec<(RowKind, String)> {
    let old_lines: Vec<&str> = old.split('\n').map(|l| l.trim_end_matches('\r')).collect();
    let new_lines: Vec<&str> = new.split('\n').map(|l| l.trim_end_matches('\r')).collect();
    if old.is_empty() && !new.is_empty() {
        return new_lines.into_iter().map(|l| (RowKind::Added, l.to_string())).collect();
    }
    if new.is_empty() && !old.is_empty() {
        return old_lines.into_iter().map(|l| (RowKind::Removed, l.to_string())).collect();
    }
    let prefix = old_lines.iter().zip(&new_lines).take_while(|(a, b)| a == b).count();
    let old_rem = old_lines.len() - prefix;
    let new_rem = new_lines.len() - prefix;
    let suffix = old_lines[prefix..].iter().rev().zip(new_lines[prefix..].iter().rev()).take_while(|(a, b)| a == b).count().min(old_rem.min(new_rem));
    let old_mid = &old_lines[prefix..old_lines.len() - suffix];
    let new_mid = &new_lines[prefix..new_lines.len() - suffix];

    let mut out = Vec::with_capacity(old_lines.len() + new_lines.len());
    for line in &old_lines[..prefix] {
        out.push((RowKind::Same, (*line).to_string()));
    }
    if old_mid.len().saturating_mul(new_mid.len()) <= 60_000 {
        // Exact LCS DP over the changed middle slice.
        let (m, n) = (old_mid.len(), new_mid.len());
        let mut dp = vec![0u32; (m + 1) * (n + 1)];
        let at = |i: usize, j: usize| i * (n + 1) + j;
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                dp[at(i, j)] = if old_mid[i] == new_mid[j] {
                    dp[at(i + 1, j + 1)] + 1
                } else {
                    dp[at(i + 1, j)].max(dp[at(i, j + 1)])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < m && j < n {
            if old_mid[i] == new_mid[j] {
                out.push((RowKind::Same, old_mid[i].to_string()));
                i += 1;
                j += 1;
            } else if dp[at(i + 1, j)] >= dp[at(i, j + 1)] {
                out.push((RowKind::Removed, old_mid[i].to_string()));
                i += 1;
            } else {
                out.push((RowKind::Added, new_mid[j].to_string()));
                j += 1;
            }
        }
        while i < m {
            out.push((RowKind::Removed, old_mid[i].to_string()));
            i += 1;
        }
        while j < n {
            out.push((RowKind::Added, new_mid[j].to_string()));
            j += 1;
        }
    } else {
        for line in old_mid {
            out.push((RowKind::Removed, (*line).to_string()));
        }
        for line in new_mid {
            out.push((RowKind::Added, (*line).to_string()));
        }
    }
    for line in &old_lines[old_lines.len() - suffix..] {
        out.push((RowKind::Same, (*line).to_string()));
    }
    out
}

#[derive(Debug)]
struct ParsedHunk {
    old_start: u32,
    old_count: u32,
    new_start: u32,
    new_count: u32,
    old_lines: Vec<String>,
    new_lines: Vec<String>,
    old_no_newline: bool,
    new_no_newline: bool,
}

fn parse_hunk_header_counts(line: &str) -> Option<(u32, u32, u32, u32)> {
    let rest = line.strip_prefix("@@ -")?;
    let (old_part, rest) = rest.split_once(" +")?;
    let (new_part, _) = rest.split_once(" @@")?;
    let parse_side = |s: &str| -> Option<(u32, u32)> {
        if let Some((start, count)) = s.split_once(',') {
            Some((start.parse().ok()?, count.parse().ok()?))
        } else {
            Some((s.parse().ok()?, 1))
        }
    };
    let (os, oc) = parse_side(old_part)?;
    let (ns, nc) = parse_side(new_part)?;
    Some((os, oc, ns, nc))
}

fn parse_hunks(diff: &str) -> Vec<ParsedHunk> {
    let mut hunks = Vec::new();
    let mut current: Option<ParsedHunk> = None;
    let mut last_tag: Option<char> = None;
    for line in diff_lines(diff) {
        if let Some((old_start, old_count, new_start, new_count)) = parse_hunk_header_counts(line) {
            if let Some(done) = current.take() {
                hunks.push(done);
            }
            current = Some(ParsedHunk {
                old_start,
                old_count,
                new_start,
                new_count,
                old_lines: Vec::new(),
                new_lines: Vec::new(),
                old_no_newline: false,
                new_no_newline: false,
            });
            last_tag = None;
            continue;
        }
        let Some(hunk) = current.as_mut() else { continue };
        if let Some(rest) = line.strip_prefix(' ') {
            let clean = rest.trim_end_matches('\r').to_string();
            hunk.old_lines.push(clean.clone());
            hunk.new_lines.push(clean);
            last_tag = Some(' ');
        } else if let Some(rest) = line.strip_prefix('-') {
            hunk.old_lines.push(rest.trim_end_matches('\r').to_string());
            last_tag = Some('-');
        } else if let Some(rest) = line.strip_prefix('+') {
            hunk.new_lines.push(rest.trim_end_matches('\r').to_string());
            last_tag = Some('+');
        } else if line.starts_with('\\') {
            match last_tag {
                Some('-') => hunk.old_no_newline = true,
                Some('+') => hunk.new_no_newline = true,
                Some(' ') => {
                    hunk.old_no_newline = true;
                    hunk.new_no_newline = true;
                }
                _ => {}
            }
        }
    }
    if let Some(done) = current {
        hunks.push(done);
    }
    hunks
}

/// Applies the inverse of a single unified diff hunk (`hunk_index`) to the current on-disk `file_text`,
/// leaving all other hunks untouched. Preserves the file's dominant line ending (`\r\n` vs `\n`) and final newline.
pub fn revert_hunk(file_text: &str, diff: &str, hunk_index: usize) -> Result<String, String> {
    if diff.lines().any(|l| l.starts_with("Binary files ") || l.starts_with("GIT binary patch")) {
        return Err(t("Binary files cannot be reverted hunk by hunk.").into());
    }
    let hunks = parse_hunks(diff);
    let hunk = hunks.get(hunk_index).ok_or_else(|| t("That change block is no longer present.").to_string())?;
    if hunk.old_start == 0 && hunk.old_count == 0 && hunks.len() == 1 {
        return Err(t("Reverting a newly created file is not supported hunk by hunk.").into());
    }
    let crlf = file_text.contains("\r\n");
    let had_trailing_nl = file_text.ends_with('\n');
    let mut lines: Vec<String> = if file_text.is_empty() {
        Vec::new()
    } else {
        file_text
            .split_terminator('\n')
            .map(|l| l.trim_end_matches('\r').to_string())
            .collect()
    };

    // Locate the hunk's post-image lines around `new_start` (1-based; 0 when all lines were deleted).
    let target_start = if hunk.new_count == 0 {
        (hunk.new_start as usize).min(lines.len())
    } else {
        hunk.new_start.saturating_sub(1) as usize
    };
    let expected = &hunk.new_lines;
    let matches_at = |start: usize| -> bool {
        if start + expected.len() > lines.len() {
            return false;
        }
        lines[start..start + expected.len()] == expected[..]
    };

    let found_start = if expected.is_empty() {
        Some(target_start)
    } else if matches_at(target_start) {
        Some(target_start)
    } else {
        // Fuzzy search within ±3 lines in case earlier hunks shifted line numbers.
        (1..=3usize).find_map(|delta| {
            target_start
                .checked_sub(delta)
                .filter(|&s| matches_at(s))
                .or_else(|| (target_start + delta <= lines.len()).then_some(target_start + delta).filter(|&s| matches_at(s)))
        })
    }
    .ok_or_else(|| t("The file has changed since this diff was loaded; reload /diff and try again.").to_string())?;

    let at_eof = found_start + expected.len() == lines.len();
    lines.splice(found_start..found_start + expected.len(), hunk.old_lines.iter().cloned());

    let trailing_nl = if lines.is_empty() {
        false
    } else if at_eof && (hunk.old_no_newline || hunk.new_no_newline) {
        !hunk.old_no_newline
    } else {
        had_trailing_nl || !hunk.old_no_newline
    };
    let sep = if crlf { "\r\n" } else { "\n" };
    let mut out = lines.join(sep);
    if trailing_nl && !out.is_empty() {
        out.push_str(sep);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "--- a/src/main.rs\n+++ b/src/main.rs\n@@ -10,3 +10,4 @@ fn main() {\n     let a = 1;\n-    let b = 2;\n+    let b = 3;\n+    let c = 4;\n     a\n@@ -40,2 +41,1 @@\n-old\n same\n\\ No newline at end of file\n";

    #[test]
    fn each_line_has_its_numbers_on_the_sides_it_is_on() {
        let rows = rows(DIFF, "src/main.rs", 100);
        let kinds: Vec<RowKind> = rows.iter().map(|row| row.kind).collect();
        assert_eq!(kinds, [RowKind::Hunk, RowKind::Same, RowKind::Removed, RowKind::Added, RowKind::Added, RowKind::Same, RowKind::Hunk, RowKind::Removed, RowKind::Same, RowKind::Note]);
        assert_eq!((rows[1].old, rows[1].new), (Some(10), Some(10)));
        assert_eq!((rows[2].old, rows[2].new), (Some(11), None));
        assert_eq!((rows[3].old, rows[3].new), (None, Some(11)));
        assert_eq!((rows[4].old, rows[4].new), (None, Some(12)));
        assert_eq!((rows[5].old, rows[5].new), (Some(12), Some(13)));
        assert_eq!((rows[7].old, rows[8].new), (Some(40), Some(41)));
        assert_eq!(rows[0].text(), "fn main() {");
        assert_eq!(rows[2].text(), "    let b = 2;");
        assert_eq!(rows[9].text(), "No newline at end of file");
    }

    #[test]
    fn a_line_comes_in_the_colours_of_its_language() {
        let rows = rows(DIFF, "src/main.rs", 100);
        assert!(rows[2].runs.iter().any(|(text, kind)| text == "let" && *kind == Kind::Keyword));
        let plain = super::rows(DIFF, "notes.xyz", 100);
        assert_eq!(plain[2].runs.len(), 1, "a language not known: one colour");
    }

    #[test]
    fn a_comment_open_on_one_side_is_not_open_on_the_other() {
        let diff = "@@ -1,2 +1,2 @@\n-/* old\n+let a = 1;\n let b = 2;\n";
        let rows = rows(diff, "a.rs", 100);
        assert!(rows[1].runs.iter().any(|(text, kind)| text == "let" && *kind == Kind::Keyword), "the new side has no comment open");
    }

    #[test]
    fn a_new_file_needs_no_mark_of_what_was_passed_over() {
        let rows = rows("@@ -0,0 +1,2 @@\n+a\n+b\n", "a.txt", 100);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].new, Some(2));
    }

    #[test]
    fn going_from_change_to_change() {
        let rows = rows(DIFF, "src/main.rs", 100);
        let starts = change_starts(&rows);
        assert_eq!(starts, [2, 7], "a removal and what replaces it are one change");
        assert_eq!(next_change(&starts, 0, true), Some(2));
        assert_eq!(next_change(&starts, 2, true), Some(7));
        assert_eq!(next_change(&starts, 7, true), None);
        assert_eq!(next_change(&starts, 7, false), Some(2));
        assert_eq!(next_change(&starts, 2, false), None);
    }

    #[test]
    fn a_very_long_diff_stops_and_says_so() {
        let long = format!("@@ -1,1 +1,1000 @@\n{}", "+x\n".repeat(1000));
        let rows = rows(&long, "a.txt", 10);
        assert_eq!(rows.len(), 11);
        assert_eq!(rows[10].kind, RowKind::Note);
    }

    #[test]
    fn displayed_removals_use_their_partners_beyond_the_row_limit() {
        let prefix = "字".repeat(LONGEST + 1);
        let diff = format!("@@ -1,3 +1,2 @@\n-\titem\n-{prefix}old\n-unpaired\n+    item\n+{prefix}new\n");
        let visible = rows(&diff, "a.txt", 2);
        assert_eq!(visible.len(), 3);
        assert!(visible[0].text().contains('→'));
        assert!(visible[1].text().contains("old"));
        assert_eq!((visible[1].old, visible[2].kind), (Some(2), RowKind::Note));
    }

    #[test]
    fn what_git_says_of_the_file_is_no_row() {
        let rows = rows("diff --git a/x b/x\nnew file mode 100644\nindex 0000000..abc\n--- /dev/null\n+++ b/x\n@@ -0,0 +1 @@\n+a\n", "x", 100);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, RowKind::Added);
    }

    #[test]
    fn the_longest_line_counts_wide_characters_twice() {
        assert_eq!(longest(&rows("@@ -1,2 +1,2 @@\n abc\n 日本語\n", "x", 100)), 6);
    }

    /// A change past where a long line is cut still shows: the lines are cut where they differ, and a cut has a mark.
    #[test]
    fn a_change_past_the_cut_of_a_long_line_is_shown_where_it_is() {
        let long = |tail: &str| format!("{}{tail}", "x".repeat(LONGEST + 500));
        let diff = format!("@@ -1,1 +1,1 @@\n-{}\n+{}\n", long("OLD-END"), long("NEW-END"));
        let rows = rows(&diff, "min.js", 100);
        let (old, new) = (rows[0].text(), rows[1].text());
        assert!(old.contains("OLD-END") && new.contains("NEW-END"), "where they differ: {old} / {new}");
        assert!(old.starts_with('…') && old.ends_with('…') && old.chars().count() <= 2 * AROUND + 2, "{old}");
        // lines that differ before the cut are cut at the end, with a mark
        let diff = format!("@@ -1,1 +1,1 @@\n-a{}\n+b{}\n", "y".repeat(LONGEST + 10), "y".repeat(LONGEST + 10));
        let rows = super::rows(&diff, "min.js", 100);
        assert!(rows[0].text().ends_with('…') && rows[0].text().chars().count() == LONGEST + 1, "{}", rows[0].text().chars().count());
        // and a short one is not marked
        assert!(!super::rows("@@ -1,1 +1,1 @@\n-short\n+shorter\n", "a.txt", 100)[0].text().contains('…'));
    }

    /// Tabs changed to spaces read as two lines the same: the tabs are shown, and the pair says so.
    #[test]
    fn a_change_of_tabs_to_spaces_is_shown_as_one() {
        let rows = rows("@@ -1,2 +1,2 @@\n-\tindented\n-\tsecond\n+    indented\n+    second changed\n", "a.txt", 100);
        assert_eq!(rows[0].text(), "→   indented");
        assert!(rows[2].text().starts_with("    indented") && rows[2].text().contains("tabs and spaces only"), "{}", rows[2].text());
        assert_eq!(rows[1].text(), "    second", "a pair that is more than whitespace is not marked: its tab is drawn as it was");
        assert!(!rows[3].text().contains("tabs and spaces"), "{}", rows[3].text());
    }

    #[test]
    fn header_like_content_keeps_its_row_numbers_and_line_endings() {
        let diff = "--- a/doc\n+++ b/doc\n@@ -1,2 +1,2 @@\n--- old\n+++ new\n context\n";
        let visible = rows(diff, "doc", 20);
        let got: Vec<_> = visible.iter().map(|r| (r.kind, r.old, r.new, r.text())).collect();
        assert_eq!(got, [
            (RowKind::Removed, Some(1), None, "-- old".into()),
            (RowKind::Added, None, Some(1), "++ new".into()),
            (RowKind::Same, Some(2), Some(2), "context".into()),
        ]);
        assert!(only_line_endings("@@ -1,2 +1,2 @@\n-same\r\n--- old\r\n+same\n+++ new\n").is_none());
    }

    /// A file whose every line changed by its ending alone is said once.
    #[test]
    fn a_change_of_line_endings_alone_is_said_once() {
        let crlf_to_lf = "@@ -1,3 +1,3 @@\n-one\r\n-two\r\n-three\r\n+one\n+two\n+three\n";
        let rows = rows(crlf_to_lf, "a.txt", 100);
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].kind, rows[0].text().as_str()), (RowKind::Note, "line endings only (CRLF → LF)"));
        let lf_to_crlf = "@@ -1,2 +1,2 @@\n-one\n-two\n+one\r\n+two\r\n";
        assert_eq!(super::rows(lf_to_crlf, "a.txt", 100)[0].text(), "line endings only (LF → CRLF)");
        // one real change among them, and it is a diff
        let with_change = "@@ -1,2 +1,2 @@\n-one\r\n-two\r\n+one\n+TWO\n";
        assert!(super::rows(with_change, "a.txt", 100).len() > 1);
        assert_eq!(only_line_endings("@@ -1,1 +1,1 @@\n-a\n+a\n"), None, "nothing differs at all: not a change of endings");
        assert_eq!(only_line_endings("@@ -1,1 +1,1 @@\n context\n"), None);
    }

    #[test]
    fn moved_crlf_lines_keep_their_old_and_new_positions() {
        let diff = "@@ -1,2 +1 @@\n-moved\r\n keep\r\n@@ -15,1 +14,2 @@\n end\r\n+moved\r\n";
        let visible = rows(diff, "doc.txt", 20);
        assert!(visible.iter().any(|r| r.kind == RowKind::Removed && r.old == Some(1) && r.text() == "moved"));
        assert!(visible.iter().any(|r| r.kind == RowKind::Added && r.new == Some(15) && r.text() == "moved"));
        // Even when its ending changes as it moves, its position is an edit.
        assert_eq!(only_line_endings("@@ -1,2 +1,2 @@\n-moved\r\n keep\n+moved\n"), None);
    }

    #[test]
    fn the_ending_summary_requires_one_direction_and_a_final_newline() {
        assert_eq!(only_line_endings("@@ -1,2 +1,2 @@\n-a\r\n-b\n+a\n+b\r\n"), None);
        assert_eq!(only_line_endings("@@ -1 +1 @@\n-a\r\n+a\n\\ No newline at end of file\n"), None);
        assert_eq!(only_line_endings("@@ -1 +1 @@\n-a\r\r\n+a\r\n"), None);
        assert_eq!(only_line_endings("@@ -1 +1 @@\n-a\r\n+a\n@@ -9 +9 @@\n-b\r\n+b\n"), Some("line endings only (CRLF → LF)"));
    }

    #[test]
    fn what_a_gutter_needs() {
        assert_eq!(number_width(&rows(DIFF, "a.rs", 100)), 2);
        assert_eq!(number_width(&rows("@@ -1200,1 +1200,1 @@\n a\n", "a.rs", 100)), 4);
    }

    #[test]
    fn inline_patch_diff_classifies_context_removed_and_added_lines() {
        let old = "fn a() {\n    let x = 1;\n    let y = 2;\n}";
        let new = "fn a() {\n    let x = 10;\n    let y = 2;\n    let z = 3;\n}";
        let diff = inline_patch_diff(old, new);
        assert_eq!(diff, vec![
            (RowKind::Same, "fn a() {".into()),
            (RowKind::Removed, "    let x = 1;".into()),
            (RowKind::Added, "    let x = 10;".into()),
            (RowKind::Same, "    let y = 2;".into()),
            (RowKind::Added, "    let z = 3;".into()),
            (RowKind::Same, "}".into()),
        ]);
    }

    #[test]
    fn revert_hunk_reverts_only_chosen_hunk_and_preserves_endings() {
        let current = "line1\r\nNEW_TWO\r\nline3\r\nline4\r\nline5\r\nNEW_SIX\r\n";
        let diff = "@@ -1,3 +1,3 @@\n line1\n-old_two\n+NEW_TWO\n line3\n@@ -4,3 +4,3 @@\n line4\n line5\n-old_six\n+NEW_SIX\n";
        // Revert only hunk 0: hunk 1 stays NEW_SIX, CRLF preserved.
        let r0 = revert_hunk(current, diff, 0).unwrap();
        assert_eq!(r0, "line1\r\nold_two\r\nline3\r\nline4\r\nline5\r\nNEW_SIX\r\n");
        // Revert only hunk 1: hunk 0 stays NEW_TWO.
        let r1 = revert_hunk(current, diff, 1).unwrap();
        assert_eq!(r1, "line1\r\nNEW_TWO\r\nline3\r\nline4\r\nline5\r\nold_six\r\n");
        // Diverged content refuses cleanly without corrupting.
        assert!(revert_hunk("totally different\n", diff, 0).is_err());
        // No trailing newline preserved on revert.
        let no_nl_diff = "@@ -1,2 +1,2 @@\n a\n-old\n\\ No newline at end of file\n+new\n";
        assert_eq!(revert_hunk("a\nnew\n", no_nl_diff, 0).unwrap(), "a\nold");
    }
}
