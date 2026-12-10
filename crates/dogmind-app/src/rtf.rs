//! A shaded block in the transcript: a table of one cell, written as RTF. The shading fills the block whichever the length of
//! its lines, which colours behind the text alone do not, and a table can be added to row by row as an answer streams.

/// One row, with its own small document: each is inserted on its own.
pub struct Row<'a> {
    pub lines: &'a [&'a str],
    pub face: &'a str,
    pub points: i32,
    pub color: u32,
    pub back: u32,
    /// In twips.
    pub width: i32,
    /// Against the right edge, as what the person wrote is.
    pub right: bool,
    /// The column's width, in twips, that such a row keeps to. The control's own right alignment goes by a width of its own, which is not the column's.
    pub column: i32,
    /// Space around the text, in twips: across and down.
    pub padding: (i32, i32),
}

fn channels(color: u32) -> String {
    format!("\\red{}\\green{}\\blue{}", color & 0xFF, (color >> 8) & 0xFF, (color >> 16) & 0xFF)
}

/// The colour a hidden character's mark is written in: between the text's and the background's, as a quiet word of the app's.
fn muted(color: u32, back: u32) -> u32 {
    let mix = |shift: u32| (((color >> shift) & 0xFF) * 11 + ((back >> shift) & 0xFF) * 9) / 20 << shift;
    mix(0) | mix(8) | mix(16)
}

/// In RTF's own spelling: what is not plain ASCII as UTF-16 units, each a signed number with a character for old readers after it. What acts on the text and shows nothing (a direction
/// override, a zero width mark: `markdown::is_hidden`) is written as its mark, `<U+202E>`, so that what is shown is what was written and none of it reaches RichEdit.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut before = None;
    let mut units = [0u16; 2];
    while let Some(c) = chars.next() {
        if crate::markdown::is_shown_as_mark(before, c, chars.peek().copied()) {
            out.push_str(&crate::markdown::hidden_marker(c));
        } else {
            for unit in c.encode_utf16(&mut units).iter().copied() {
                match unit {
                    0x5C => out.push_str("\\\\"),
                    0x7B => out.push_str("\\{"),
                    0x7D => out.push_str("\\}"),
                    0x09 => out.push_str("\\tab "),
                    0x20..=0x7E => out.push(char::from(unit as u8)),
                    0x00..=0x1F => {}
                    _ => out.push_str(&format!("\\u{}?", unit as i16)),
                }
            }
        }
        before = Some(c);
    }
    out
}

/// What is written in a row: what is Japanese in its own face, `\\f1` of the table every row here has, so that it does not depend on what RichEdit makes of the Latin one. A hidden character
/// is its mark, in the colour of the table that has the number `muted`.
fn words(text: &str, muted: usize) -> String {
    let (mut out, mut plain) = (String::new(), String::new());
    let mut chars = text.chars().peekable();
    let mut before = None;
    while let Some(c) = chars.next() {
        if crate::markdown::is_shown_as_mark(before, c, chars.peek().copied()) {
            out.push_str(&plain_words(&plain));
            plain.clear();
            out.push_str(&format!("{{\\cf{muted} {}}}", escape(&crate::markdown::hidden_marker(c))));
        } else {
            plain.push(c);
        }
        before = Some(c);
    }
    out.push_str(&plain_words(&plain));
    out
}

fn plain_words(text: &str) -> String {
    let (mut out, mut run, mut japanese) = (String::new(), String::new(), false);
    let mut flush = |run: &mut String, japanese: bool| {
        if !run.is_empty() {
            let escaped = escape(run);
            if japanese {
                out.push_str(&format!("{{\\f1 {escaped}}}"));
            } else {
                out.push_str(&escaped);
            }
            run.clear();
        }
    };
    for c in text.chars() {
        let here = crate::paint::is_japanese(c);
        if here != japanese {
            flush(&mut run, japanese);
            japanese = here;
        }
        run.push(c);
    }
    flush(&mut run, japanese);
    out
}

/// RTF's `\fs`: half points, at the size the settings chose for the conversation's words.
fn half_points(points: i32) -> i32 {
    points * 2 * crate::ui::text_scale() / 100
}

/// The fonts of a row: its own, and the Japanese one.
fn font_table(face: &str) -> String {
    format!("{{\\fonttbl{{\\f0\\fnil {};}}{{\\f1\\fnil\\fcharset128 {};}}}}", escape(face), crate::paint::japanese_face())
}

pub fn row(row: &Row) -> String {
    let (across, down) = row.padding;
    let left = if row.right { (row.column - row.width).max(0) } else { 0 };
    let text: Vec<String> = row.lines.iter().map(|line| words(line, 3)).collect();
    // A card's room round its words is its paragraph's indents and spacing: RichEdit gives a cell's own padding (trgaph, trpadd) only a few pixels, whatever it is asked.
    let (gap, padded, paragraph) = if row.right { (0, 0, format!("\\li{across}\\ri{across}\\sb{down}\\sa{down}")) } else { (across, down, "\\sa0\\sb0".to_string()) };
    format!(
        "{{\\rtf1\\ansi\\deff0{fonts}{{\\colortbl ;{back};{color};{quiet};}}\\trowd\\trgaph{gap}\\trleft{left}\\trpaddt{padded}\\trpaddb{padded}\\trpaddft3\\trpaddfb3{span}\\clcfpat1\\clcbpat1\\clshdng10000{cell_span}\\cellx{end}\\pard\\intbl\\ql\\sl0{paragraph}\\f0\\fs{size}\\cf2 {body}\\cell\\row}}",
        fonts = font_table(row.face),
        back = channels(row.back),
        color = channels(row.color),
        quiet = channels(muted(row.color, row.back)),
        end = left + row.width,
        // A block keeps to the column as a share of it, so that it follows the window; a card is as wide as its words.
        span = if row.right { "" } else { "\\trftsWidth2\\trwWidth5000" },
        cell_span = if row.right { "" } else { "\\clftsWidth2\\clwWidth5000" },
        size = half_points(row.points),
        body = text.join("\\line "),
    )
}

/// Room in a card for its pictures, which lie over it as windows of their own: a row of this exact height, against the right edge as the card is,
/// with one blank character in it for the window to find its place by.
/// `right`: against the right edge, as what the person sent; otherwise at the left, as what a tool opened for the model.
pub fn spacer_row(width: i32, column: i32, height: i32, back: u32, padding: (i32, i32), right: bool) -> String {
    let (across, down) = padding;
    let left = if right { (column - width).max(0) } else { 0 };
    format!(
        "{{\\rtf1\\ansi\\deff0{{\\fonttbl{{\\f0\\fnil {face};}}}}{{\\colortbl ;{back};}}\\trowd\\trgaph{across}\\trleft{left}\\trpaddt{down}\\trpaddb0\\trpaddft3\\trpaddfb3\\clcfpat1\\clcbpat1\\clshdng10000\\cellx{end}\\pard\\intbl\\ql\\sl-{height}\\slmult0\\sa0\\sb0\\f0\\fs2 \\u160?\\cell\\row}}",
        face = crate::paint::UI_FACE,
        back = channels(back),
        end = left + width,
    )
}

/// One line of a block in runs of colour, as `row` writes a block's line.
pub fn colored_row(runs: &[(String, u32)], face: &str, points: i32, back: u32, width: i32, padding: (i32, i32)) -> String {
    let (across, down) = padding;
    let mut colors: Vec<u32> = Vec::new();
    for (_, color) in runs {
        if !colors.contains(color) {
            colors.push(*color);
        }
    }
    // (the colour of a hidden character's mark follows the others in the table)
    let quiet = colors.len() + 2;
    let mut body = String::new();
    for (text, color) in runs {
        let at = colors.iter().position(|known| known == color).unwrap_or(0);
        // In the table, 1 is the background and the rest follow it.
        body.push_str(&format!("\\cf{} {}", at + 2, words(text, quiet)));
    }
    let table: String = colors.iter().map(|color| format!("{};", channels(*color))).chain([format!("{};", channels(muted(colors.first().copied().unwrap_or(0xCCCCCC), back)))]).collect();
    format!(
        "{{\\rtf1\\ansi\\deff0{fonts}{{\\colortbl ;{back};{table}}}\\trowd\\trgaph{across}\\trleft0\\trpaddt{down}\\trpaddb{down}\\trpaddft3\\trpaddfb3\\trftsWidth2\\trwWidth5000\\clcfpat1\\clcbpat1\\clshdng10000\\clftsWidth2\\clwWidth5000\\cellx{width}\\pard\\intbl\\ql\\sl0\\sa0\\sb0\\f0\\fs{size} {body}\\cell\\row}}",
        fonts = font_table(face),
        back = channels(back),
        size = half_points(points),
    )
}

/// How a column of a Markdown table lines up, as the line under its heading says: `:--:` in the middle, `--:` to the right.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// The way each column lines up, from the line under the heading.
pub fn table_aligns(rule: &[String]) -> Vec<Align> {
    rule.iter()
        .map(|cell| match (cell.starts_with(':'), cell.ends_with(':')) {
            (true, true) => Align::Center,
            (false, true) => Align::Right,
            _ => Align::Left,
        })
        .collect()
}

/// One row of a Markdown table: a cell for each column, with a line under it.
pub struct TableRow<'a> {
    pub cells: &'a [String],
    /// Where each column ends, in twips from the left.
    pub ends: &'a [i32],
    /// How each column lines up; one not given, to the left.
    pub aligns: &'a [Align],
    pub face: &'a str,
    pub points: i32,
    pub color: u32,
    pub back: u32,
    pub line: u32,
    pub bold: bool,
}

pub fn table_row(row: &TableRow) -> String {
    // (a line between two rows is the upper one's foot and the lower one's head: left unsaid, the head is black and wins)
    // (a cell of one line beside one of two stands in the middle of the row, as its words belong to the whole row)
    let frames: String = row.ends.iter().map(|end| format!("\\clvertalc\\clbrdrt\\brdrs\\brdrw10\\brdrcf3\\clbrdrb\\brdrs\\brdrw10\\brdrcf3\\clcfpat1\\clcbpat1\\clshdng10000\\cellx{end}")).collect();
    let empty = String::new();
    // A cell's lines are as far apart as the body's, and its room above and below is its paragraph's spacing: RichEdit gives a cell's own padding (trpadd) only a few pixels.
    let scale = crate::ui::text_scale();
    let (spacing, room) = (row.points * 32 * scale / 100, row.points * 13 * scale / 100);
    let cells: String = (0..row.ends.len())
        .map(|at| {
            let align = match row.aligns.get(at) {
                Some(Align::Center) => "\\qc",
                Some(Align::Right) => "\\qr",
                _ => "\\ql",
            };
            format!("\\pard\\intbl{align}\\sl-{spacing}\\slmult0\\sb{room}\\sa{room}\\f0\\fs{}\\cf2{} {}\\cell", half_points(row.points), if row.bold { "\\b" } else { "" }, words(row.cells.get(at).unwrap_or(&empty), 4))
        })
        .collect();
    format!(
        "{{\\rtf1\\ansi\\deff0{fonts}{{\\colortbl ;{back};{color};{line};{quiet};}}\\trowd\\trgaph120\\trleft0\\trpaddt0\\trpaddb0\\trpaddft3\\trpaddfb3{frames}{cells}\\row}}",
        fonts = font_table(row.face),
        back = channels(row.back),
        color = channels(row.color),
        line = channels(row.line),
        quiet = channels(muted(row.color, row.back)),
    )
}

/// The cells of a line of a Markdown table, without their marks; none when it is not one.
pub fn table_cells(line: &str) -> Option<Vec<String>> {
    let line = line.trim();
    let inner = line.strip_prefix('|')?;
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => cell.push(chars.next().unwrap_or('|')),
            '|' => cells.push(std::mem::take(&mut cell)),
            _ => cell.push(c),
        }
    }
    cells.push(cell);
    Some(cells.iter().map(|cell| clean_cell(cell.trim())).collect())
}

/// A cell has one font: the marks that would mean another go, a link keeps its words, and a line break is a space.
fn clean_cell(cell: &str) -> String {
    let text = cell.replace("**", "").replace('`', "").replace("<br>", " ").replace("<br/>", " ");
    // The links in it, in one pass: each was taken out of a text that was then looked through again from its start, a thousand links a thousand times. As before, the first bracket that
    // is not a link ends it, and what follows stays as it was.
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(open) = rest.find('[') {
        let crate::markdown::Link::Whole { text: words, length, .. } = crate::markdown::parse_link(&rest[open..]) else { break };
        out.push_str(&rest[..open]);
        out.push_str(words);
        rest = &rest[open + length..];
    }
    out.push_str(rest);
    out
}

/// Whether these cells are the line under a table's heading: `|---|:--:|`.
pub fn is_table_rule(cells: &[String]) -> bool {
    !cells.is_empty() && cells.iter().all(|cell| cell.contains('-') && cell.chars().all(|c| c == '-' || c == ':'))
}

/// How wide a text is, in half-width columns using Unicode East Asian width.
fn columns_of(text: &str) -> i32 {
    // (as it is shown: a hidden character is the eight characters of its mark)
    crate::markdown::show_hidden(text).chars().map(|c| unicode_width::UnicodeWidthChar::width(c).unwrap_or(0) as i32).sum()
}

/// Where each column of these rows ends: each as wide as it needs. When the column they stand in is too narrow, a column that needs no more than an even share
/// of the room keeps its width, so that a short column is not broken because a long one beside it is; the rest each have a part of what is left, and share the
/// remainder by how much more they need (shared evenly, a long column was as narrow as a short one and ran to many lines; in proportion alone, a short one
/// beside a very long one was a character wide).
pub fn table_ends(rows: &[Vec<String>], points: i32, room: i32) -> Vec<i32> {
    const GAP: i32 = 300; // the cell's own margins and a little air
    let count = rows.iter().map(Vec::len).max().unwrap_or(0);
    let half_width = points * 13 * crate::ui::text_scale() / 100; // twips: a half-width character of the type, at its widest and at the size the settings chose
    let wanted: Vec<i32> = (0..count).map(|at| rows.iter().filter_map(|row| row.get(at)).map(|cell| columns_of(cell)).max().unwrap_or(0).max(2) * half_width + GAP).collect();
    let mut widths = wanted.clone();
    if wanted.iter().sum::<i32>() > room {
        let (mut left, mut open): (i32, Vec<usize>) = (room, (0..count).collect());
        loop {
            let share = left / open.len().max(1) as i32;
            let (fit, rest): (Vec<usize>, Vec<usize>) = open.iter().partition(|at| wanted[**at] <= share);
            if fit.is_empty() || rest.is_empty() {
                let least = |at: usize| wanted[at].min(left / (2 * rest.len().max(1)) as i32);
                let spare = i64::from(left - rest.iter().map(|at| least(*at)).sum::<i32>());
                let more: i64 = rest.iter().map(|at| i64::from(wanted[*at] - least(*at))).sum();
                for at in &rest {
                    widths[*at] = least(*at) + (spare * i64::from(wanted[*at] - least(*at)) / more.max(1)) as i32;
                }
                break;
            }
            left -= fit.iter().map(|at| wanted[*at]).sum::<i32>();
            open = rest;
        }
    }
    let mut end = 0;
    widths.iter().map(|width| {
        end += width;
        end
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_table_line_is_told_and_cleaned() {
        assert_eq!(table_cells("| a | **b** | `c` |"), Some(vec!["a".to_string(), "b".to_string(), "c".to_string()]));
        assert_eq!(table_cells("| no end | x"), Some(vec!["no end".to_string(), "x".to_string()]));
        assert_eq!(table_cells(r"| a\|b | c |"), Some(vec!["a|b".to_string(), "c".to_string()]));
        assert_eq!(table_cells("| [a](http://b) | x<br>y |"), Some(vec!["a".to_string(), "x y".to_string()]));
        assert_eq!(table_cells("not a table"), None);
        assert!(is_table_rule(&table_cells("|---|:--:|--:|").unwrap()));
        assert!(!is_table_rule(&table_cells("| a | b |").unwrap()));
    }

    #[test]
    fn columns_are_as_wide_as_they_need_and_fit_the_room() {
        let rows = vec![vec!["ab".to_string(), "日本語の列".to_string()], vec!["a much longer cell".to_string(), "x".to_string()]];
        let ends = table_ends(&rows, 10, 100_000);
        assert_eq!(ends, vec![18 * 130 + 300, 18 * 130 + 300 + 10 * 130 + 300]);
        let narrow = table_ends(&rows, 10, 2000);
        assert!(*narrow.last().unwrap() <= 2000 && narrow[0] > 0 && narrow[0] < narrow[1], "{narrow:?}");
        // A short column keeps its width beside a long one that is narrowed, and the long ones share what is left, the longer the more.
        let rows = vec![vec!["short".to_string(), "x".repeat(200), "y".repeat(100)]];
        let ends = table_ends(&rows, 10, 9000);
        assert_eq!(ends[0], 5 * 130 + 300, "{ends:?}");
        let (long, longer) = (ends[2] - ends[1], ends[1] - ends[0]);
        assert!(longer > long && ends[2] <= 9000 && ends[2] > 8900, "{ends:?}");
        // and none of them is narrower than a part of the room, however long the others are
        let ends = table_ends(&[vec!["x".repeat(30), "y".repeat(3000)]], 10, 6000);
        assert!(ends[0] >= 6000 / 4 && ends[1] <= 6000, "{ends:?}");
    }

    #[test]
    fn a_table_row_has_a_cell_for_each_column() {
        let cells = vec!["a{".to_string(), "あ".to_string()];
        let text = table_row(&TableRow { cells: &cells, ends: &[1000, 2000], aligns: &[Align::Left, Align::Right], face: "F", points: 10, color: 1, back: 2, line: 3, bold: true });
        assert_eq!(text.matches("\\cellx").count(), 2);
        assert!(text.contains("a\\{") && text.contains("{\\f1 \\u12354?}") && text.contains("\\b ") && text.ends_with("\\row}"), "{text}");
        // Its lines as far apart as the body's (1.6 times the type), room above and below in its paragraph, and each cell in the middle of the row.
        assert!(text.contains("\\sl-320\\slmult0\\sb130\\sa130") && text.matches("\\clvertalc").count() == 2, "{text}");
        // Each column lines up as the line under the heading says.
        assert!(text.contains("\\intbl\\ql\\") && text.contains("\\intbl\\qr\\"), "{text}");
        assert_eq!(table_aligns(&table_cells("|---|:--:|--:|:--|").unwrap()), [Align::Left, Align::Center, Align::Right, Align::Left]);
    }

    #[test]
    fn what_rtf_would_read_as_its_own_is_escaped() {
        assert_eq!(escape(r"a{b}\c"), r"a\{b\}\\c");
        assert_eq!(escape("\ttab"), "\\tab tab");
        assert_eq!(escape("あ"), "\\u12354?");
        assert_eq!(escape("😀"), "\\u-10179?\\u-8704?", "both halves, as signed numbers");
        assert_eq!(escape("a\r\u{7}b"), "ab");
    }

    #[test]
    fn what_is_japanese_has_its_own_face_and_the_rest_keeps_the_rows() {
        assert_eq!(words("abc 日本 12", 3), "abc {\\f1 \\u26085?\\u26412?} 12");
        assert_eq!(words("plain", 3), "plain");
        assert_eq!(words("", 3), "");
        let text = row(&Row { lines: &["あ"], face: "Consolas", points: 10, color: 0, back: 0, width: 100, right: false, column: 0, padding: (0, 0) });
        assert!(text.contains(&format!("{{\\f0\\fnil Consolas;}}{{\\f1\\fnil\\fcharset128 {};}}", crate::paint::japanese_face())), "{text}");
    }

    #[test]
    fn a_direction_override_is_shown_as_its_mark_in_the_muted_colour_and_never_reaches_the_rtf() {
        let bad = '\u{202e}';
        let wanted = "<U+202E>";
        let answer = format!("normal {bad}txet desrever and 日本語");
        let card = row(&Row { lines: &[&answer], face: "Consolas", points: 10, color: 0x0000FF, back: 0x332211, width: 9000, right: false, column: 0, padding: (0, 0) });
        assert!(card.contains("{\\cf3 <U+202E>}") && !card.contains("\\u8238"), "{card}");
        // The colour of the mark is the fourth in the table, between the text's and the background's.
        assert!(card.contains("\\red17\\green34\\blue51;\\red255\\green0\\blue0;\\red"), "{card}");
        let runs = vec![("let a = 1; ".to_string(), 0x0000FF), (format!("// {bad}"), 0x00FF00)];
        let code = colored_row(&runs, "Consolas", 10, 0x332211, 9000, (0, 0));
        assert!(code.contains("{\\cf4 <U+202E>}") && !code.contains("\\u8238"), "{code}");
        let cells = vec![format!("a{bad}b"), "c".to_string()];
        let table = table_row(&TableRow { cells: &cells, ends: &[1000, 2000], aligns: &[], face: "F", points: 10, color: 1, back: 2, line: 3, bold: false });
        assert!(table.contains("{\\cf4 <U+202E>}") && !table.contains("\\u8238"), "{table}");
        assert_eq!(escape(&format!("a{bad}b")), format!("a{wanted}b"), "and where it is only escaped, it is still not let through");
        // Every one of them, each by its code.
        for c in ('\u{200B}'..='\u{200F}').chain(['\u{2028}', '\u{2029}']).chain('\u{202A}'..='\u{202E}').chain('\u{2066}'..='\u{2069}').chain(['\u{FEFF}']) {
            let text = row(&Row { lines: &[&format!("a{c}b")], face: "F", points: 10, color: 1, back: 2, width: 100, right: false, column: 0, padding: (0, 0) });
            assert!(text.contains(&format!("<U+{:04X}>", c as u32)) && !text.contains(&format!("\\u{}?", c as u32 as i16)), "{c:?}: {text}");
        }
    }

    #[test]
    fn japanese_and_an_emoji_with_a_skin_tone_are_written_as_they_were() {
        assert_eq!(escape("日本語"), "\\u26085?\\u26412?\\u-30050?");
        assert_eq!(escape("👍🏽"), "\\u-10179?\\u-9139?\\u-10180?\\u-8195?", "both halves of both, as signed numbers");
        assert_eq!(escape("👩\u{200d}💻"), format!("{}\\u8205?{}", escape("👩"), escape("💻")), "a joiner between two emoji is the picture");
        assert_eq!(words("あ👍🏽", 3), "{\\f1 \\u12354?}\\u-10179?\\u-9139?\\u-10180?\\u-8195?");
    }

    #[test]
    fn a_column_is_as_wide_as_what_is_shown_in_it_marks_included() {
        let bad = char::from_u32(0x202e).unwrap();
        let plain = table_ends(&[vec!["ab".to_string()]], 10, 100_000);
        let hidden = table_ends(&[vec![format!("a{bad}b")]], 10, 100_000);
        assert_eq!(hidden[0] - plain[0], (10 - 2) * 10 * 13, "the mark is eight characters in the place of the one it stands for");
    }

    #[test]
    fn a_table_cell_of_a_hundred_thousand_links_is_cleaned_in_one_pass() {
        let cell = "[a](http://b) ".repeat(100_000);
        let began = std::time::Instant::now();
        let cleaned = clean_cell(&cell);
        assert_eq!(cleaned, "a ".repeat(100_000));
        eprintln!("a table cell of a hundred thousand links: {:?}", began.elapsed());
        assert!(began.elapsed() < std::time::Duration::from_secs(2), "{:?}", began.elapsed());
        // The first bracket that is no link ends it, as it did; and a line of nothing but brackets is not read once for each.
        assert_eq!(clean_cell("[x] and [a](b)"), "[x] and [a](b)");
        let began = std::time::Instant::now();
        let cells = table_cells(&format!("| {} |", "[".repeat(1 << 20))).unwrap();
        assert_eq!(cells[0].len(), 1 << 20);
        eprintln!("a table cell of a megabyte of `[`: {:?}", began.elapsed());
        assert!(began.elapsed() < std::time::Duration::from_secs(2), "{:?}", began.elapsed());
    }

    #[test]
    fn room_for_pictures_is_a_row_of_an_exact_height_against_the_right_edge() {
        let text = spacer_row(4000, 9000, 3000, 0x332211, (200, 100), true);
        assert!(text.contains("\\trleft5000") && text.contains("\\cellx9000") && text.contains("\\sl-3000\\slmult0"), "{text}");
        // (what a tool opened for the model stands at the left)
        let left = spacer_row(4000, 9000, 3000, 0x332211, (200, 100), false);
        assert!(left.contains("\\trleft0") && left.contains("\\cellx4000"), "{left}");
        assert!(text.contains("\\red17\\green34\\blue51;"), "{text}");
        assert!(text.starts_with("{\\rtf1") && text.ends_with("\\row}"), "{text}");
    }

    #[test]
    fn a_row_says_its_colours_as_red_green_blue() {
        let text = row(&Row { lines: &["x {y}", "二行目"], face: "Consolas", points: 10, color: 0x0000FF, back: 0x332211, width: 9000, right: false, column: 0, padding: (120, 0) });
        assert!(text.contains("\\red17\\green34\\blue51;\\red255\\green0\\blue0;"), "{text}");
        assert!(text.contains("\\cellx9000") && text.contains("\\fs20") && text.contains("\\trleft0"), "{text}");
        assert!(text.contains("x \\{y\\}\\line {\\f1 \\u20108?\\u-30644?\\u30446?}\\cell\\row"), "{text}");
        let right = row(&Row { lines: &["x"], face: "F", points: 10, color: 0, back: 0, width: 100, right: true, column: 900, padding: (0, 0) });
        assert!(right.contains("\\trleft800") && right.contains("\\cellx900"), "ends where the column ends: {right}");
    }
}
