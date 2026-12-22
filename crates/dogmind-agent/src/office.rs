//! Office's files, which are zips of XML: the zip and the XML, for a Word document (`word`) too, and an Excel workbook (`.xlsx`), as a table of its first
//! sheet for the preview ([`first_sheet`]) and as the text of all its sheets for `read_file` ([`workbook_text`]). The zip is read here from its central
//! directory, each part inflated in memory and never written anywhere, and nothing of it is run or followed (no formula is computed: a cell shows the value
//! Excel saved for it). The file may be anyone's, so every count and size is bounded: a part that would inflate past [`MOST_PART`] is refused, as is a zip
//! of more than [`MOST_ENTRIES`] entries.

use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};

/// The most a part may inflate to, and the most entries a workbook's zip may have.
const MOST_PART: usize = 64 << 20;
const MOST_ENTRIES: usize = 10_000;
/// What a cell shows at most, what all the cells shown come to at most, and what the shared strings kept come to at most (one cell's
/// string can stand in many cells: the page is bounded by what is shown, not by the parts).
const MOST_CELL: usize = 2048;
const MOST_SHOWN: usize = 1 << 20;
const MOST_STRINGS: usize = 16 << 20;

/// What a workbook's text for `read_file` holds at most: the most a cell may (Excel's own limit is 32,767 characters), and the cells kept of a sheet, empty
/// ones that only hold a place among them.
const MOST_CELL_READ: usize = 128 << 10;
const MOST_CELLS_READ: usize = 1 << 20;
/// What the sheets of one workbook may inflate to together: each may name the same part.
const MOST_INFLATED: usize = 256 << 20;

/// A zip's entries by name: where each one's data begins, its sizes and how it is stored.
pub(crate) struct Entry {
    pub(crate) name: String,
    offset: usize,
    compressed: usize,
    size: usize,
    method: u16,
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// The entries of a zip, from its end of central directory record (the last one in the file's last 64 KiB and 22 bytes).
pub(crate) fn entries(bytes: &[u8]) -> Result<Vec<Entry>, String> {
    let start = bytes.len().saturating_sub(65_557);
    let end = (start..bytes.len().saturating_sub(21)).rev().find(|&at| u32_at(bytes, at) == Some(0x0605_4b50)).ok_or("not a zip")?;
    let count = u16_at(bytes, end + 10).ok_or("not a zip")? as usize;
    if count > MOST_ENTRIES {
        return Err("a zip of too many parts".into());
    }
    let mut at = u32_at(bytes, end + 16).ok_or("not a zip")? as usize;
    let mut found = Vec::with_capacity(count);
    for _ in 0..count {
        if u32_at(bytes, at) != Some(0x0201_4b50) {
            return Err("a zip whose directory is not whole".into());
        }
        let method = u16_at(bytes, at + 10).ok_or("cut short")?;
        let compressed = u32_at(bytes, at + 20).ok_or("cut short")? as usize;
        let size = u32_at(bytes, at + 24).ok_or("cut short")? as usize;
        let (name_length, extra, comment) = (u16_at(bytes, at + 28).ok_or("cut short")? as usize, u16_at(bytes, at + 30).ok_or("cut short")? as usize,
                                             u16_at(bytes, at + 32).ok_or("cut short")? as usize);
        let local = u32_at(bytes, at + 42).ok_or("cut short")? as usize;
        let name = String::from_utf8_lossy(bytes.get(at + 46..at + 46 + name_length).ok_or("cut short")?).into_owned();
        // (the data follows the local header, whose name and extra field may differ in length from the directory's)
        if u32_at(bytes, local) != Some(0x0403_4b50) {
            return Err("a zip whose parts are not where it says".into());
        }
        let data = local + 30 + u16_at(bytes, local + 26).ok_or("cut short")? as usize + u16_at(bytes, local + 28).ok_or("cut short")? as usize;
        found.push(Entry { name, offset: data, compressed, size, method });
        at += 46 + name_length + extra + comment;
    }
    Ok(found)
}

/// A part's bytes, inflated: stored or deflated, and no larger than [`MOST_PART`] whatever its header says.
pub(crate) fn part(bytes: &[u8], entries: &[Entry], name: &str) -> Result<Option<Vec<u8>>, String> {
    let Some(entry) = entries.iter().find(|entry| entry.name == name) else { return Ok(None) };
    if entry.size > MOST_PART {
        return Err(format!("{name} is too large to show"));
    }
    let data = bytes.get(entry.offset..entry.offset + entry.compressed).ok_or("a zip cut short")?;
    match entry.method {
        0 => Ok(Some(data.to_vec())),
        8 => {
            let mut out = Vec::with_capacity(entry.size.min(MOST_PART));
            flate2::read::DeflateDecoder::new(data).take(MOST_PART as u64 + 1).read_to_end(&mut out).map_err(|error| format!("{name}: {error}"))?;
            if out.len() > MOST_PART {
                return Err(format!("{name} is too large to show"));
            }
            Ok(Some(out))
        }
        other => Err(format!("{name} is stored in a way this cannot read ({other})")),
    }
}

/// A part as text.
pub(crate) fn text_part(bytes: &[u8], entries: &[Entry], name: &str) -> Result<Option<String>, String> {
    Ok(part(bytes, entries, name)?.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
}

/// The parts that `of` (a part's name; empty for the package itself) names in its relations: each one's id, kind (the last word of its type) and part.
pub(crate) fn related(bytes: &[u8], entries: &[Entry], of: &str) -> Result<Vec<(String, String, String)>, String> {
    let (folder, file) = of.rsplit_once('/').unwrap_or(("", of));
    let named = if folder.is_empty() { format!("_rels/{file}.rels") } else { format!("{folder}/_rels/{file}.rels") };
    let Some(xml) = text_part(bytes, entries, &named)? else { return Ok(Vec::new()) };
    Ok(items(&xml).filter_map(|item| {
        let Item::Open("Relationship", attributes, _) = item else { return None };
        // (one outside the file, a link's address, is no part)
        if attribute(&attributes, "TargetMode") == Some("External") {
            return None;
        }
        let kind = attribute(&attributes, "Type")?.rsplit('/').next()?.to_string();
        let target = attribute(&attributes, "Target")?;
        let from = if target.starts_with('/') { "" } else { folder };
        let mut steps: Vec<&str> = Vec::new();
        for step in from.split('/').chain(target.split('/')).filter(|step| !step.is_empty() && *step != ".") {
            if step == ".." {
                steps.pop();
            } else {
                steps.push(step);
            }
        }
        Some((attribute(&attributes, "Id")?.to_string(), kind, steps.join("/")))
    }).collect())
}

/// An XML element as the reader meets it: its name without a prefix, its attributes, and whether it closes at once; or text between tags.
pub(crate) enum Item<'a> {
    Open(&'a str, Vec<(&'a str, String)>, bool),
    Close(&'a str),
    Text(String),
}

fn unescape(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        // (an entity is a few characters: looking further for its `;` would read the rest of the text again at every `&`)
        let Some(end) = rest.as_bytes().iter().take(12).position(|byte| *byte == b';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..end];
        let c = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ if entity.starts_with("#x") => u32::from_str_radix(&entity[2..], 16).ok().and_then(char::from_u32),
            _ if entity.starts_with('#') => entity[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match c {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn local(name: &str) -> &str {
    name.rsplit_once(':').map_or(name, |(_, local)| local)
}

/// The items of an XML text, in order, one at a time (enough of XML for a workbook's parts: no DTD, no CDATA in them): a reader that has
/// what it wants stops, and a part's items are never all held at once.
pub(crate) fn items(xml: &str) -> Items<'_> {
    Items { rest: xml }
}

pub(crate) struct Items<'a> {
    rest: &'a str,
}

impl<'a> Iterator for Items<'a> {
    type Item = Item<'a>;

    fn next(&mut self) -> Option<Item<'a>> {
        loop {
            if self.rest.is_empty() {
                return None;
            }
            let Some(open) = self.rest.find('<') else {
                let text = unescape(self.rest);
                self.rest = "";
                return Some(Item::Text(text));
            };
            if open > 0 {
                let text = unescape(&self.rest[..open]);
                self.rest = &self.rest[open..];
                return Some(Item::Text(text));
            }
            let Some(close) = self.rest.find('>') else {
                self.rest = "";
                return None;
            };
            let tag = &self.rest[1..close];
            self.rest = &self.rest[close + 1..];
            if tag.starts_with('?') || tag.starts_with('!') {
                continue;
            }
            if let Some(name) = tag.strip_prefix('/') {
                return Some(Item::Close(local(name.trim())));
            }
            let empty = tag.ends_with('/');
            let tag = tag.trim_end_matches('/');
            let (name, mut attributes_text) = tag.split_once(char::is_whitespace).unwrap_or((tag, ""));
            let mut attributes = Vec::new();
            while let Some(equals) = attributes_text.find('=') {
                let key = attributes_text[..equals].trim();
                let after = attributes_text[equals + 1..].trim_start();
                let Some(quote) = after.chars().next().filter(|c| *c == '"' || *c == '\'') else { break };
                let Some(end) = after[1..].find(quote) else { break };
                attributes.push((local(key), unescape(&after[1..1 + end])));
                attributes_text = &after[end + 2..];
            }
            return Some(Item::Open(local(name), attributes, empty));
        }
    }
}

pub(crate) fn attribute<'a>(attributes: &'a [(&str, String)], name: &str) -> Option<&'a str> {
    attributes.iter().find(|(key, _)| *key == name).map(|(_, value)| value.as_str())
}

/// The shared strings: each `si`'s text, its runs joined, up to `most_cell` bytes of it.
fn shared_strings(xml: &str, most_cell: usize) -> Vec<String> {
    let (mut strings, mut current, mut inside, mut in_text, mut phonetic) = (Vec::new(), String::new(), false, false, false);
    let mut kept = 0usize;
    for item in items(xml) {
        match item {
            Item::Open("rPh", _, empty) => phonetic = !empty,
            Item::Close("rPh") => phonetic = false,
            Item::Open("si", _, empty) => {
                inside = true;
                current.clear();
                if empty {
                    strings.push(String::new());
                    inside = false;
                }
            }
            Item::Close("si") => {
                // (past what is kept, a string is a mark that there is one: the cells that name it still find their place, and do not read as empty)
                kept += current.len();
                strings.push(if kept > MOST_STRINGS { "…".to_string() } else { std::mem::take(&mut current) });
                current.clear();
                inside = false;
            }
            // (phonetic runs, a Japanese reading of the text, are not the text)
            Item::Open("t", _, false) if inside && !phonetic => in_text = true,
            Item::Close("t") => in_text = false,
            Item::Text(text) if inside && in_text && current.len() < most_cell => current.push_str(&text),
            _ => {}
        }
    }
    strings
}

/// A column's number from a cell reference (`A1` is 0, `AA7` is 26).
fn column_of(reference: &str) -> usize {
    reference.bytes().take_while(u8::is_ascii_alphabetic).fold(0usize, |number, letter| number * 26 + (letter.to_ascii_uppercase() - b'A') as usize + 1).saturating_sub(1)
}

/// How much of a sheet is read, and as what.
struct Bounds<'a> {
    rows: usize,
    columns: usize,
    cell: usize,
    /// The bytes of all the cells, and how many of them, empty ones in their place counted.
    shown: usize,
    cells: usize,
    /// What the workbook's styles say of its numbers, for one that is a date or a time to be read as that. None: numbers as Excel saved them, and no formula shown.
    styles: Option<&'a Styles>,
}

/// A row's number, as the sheet has it, and its cells.
pub(crate) type Row = (usize, Vec<String>);

/// A sheet's rows of values: shared strings looked up, inline strings, numbers and booleans as Excel saved them, and empty cells in their place; and how many rows it has in all.
fn sheet_rows(xml: &str, strings: &[String], bounds: &Bounds) -> (Vec<Row>, usize) {
    let (mut rows, mut row, mut total): (Vec<Row>, Vec<String>, usize) = (Vec::new(), Vec::new(), 0);
    let (mut number, mut cells, mut style, mut formula, mut in_formula) = (0usize, 0usize, 0usize, String::new(), false);
    let (mut column, mut kind, mut value, mut in_value, mut phonetic) = (0usize, String::new(), String::new(), false, false);
    let mut shown_bytes = 0usize;
    for item in items(xml) {
        // (what will be shown is all read: the rest of the sheet is only counted, by its rows)
        if rows.len() >= bounds.rows || shown_bytes >= bounds.shown || cells >= bounds.cells {
            if let Item::Close("row") = item {
                total += 1;
            }
            continue;
        }
        match item {
            Item::Open("row", attributes, empty) => {
                row.clear();
                // (rows of nothing are left out of a sheet: the number says which this is, where it is given)
                number = attribute(&attributes, "r").and_then(|number| number.parse().ok()).unwrap_or(number + 1);
                if empty {
                    total += 1;
                    rows.push((number, Vec::new()));
                }
            }
            Item::Close("row") => {
                total += 1;
                cells += row.len();
                rows.push((number, std::mem::take(&mut row)));
            }
            Item::Open("c", attributes, empty) => {
                column = attribute(&attributes, "r").map_or(row.len(), column_of);
                kind = attribute(&attributes, "t").unwrap_or("n").to_string();
                style = attribute(&attributes, "s").and_then(|style| style.parse().ok()).unwrap_or(0);
                value.clear();
                formula.clear();
                if empty && column < bounds.columns {
                    while row.len() <= column {
                        row.push(String::new());
                    }
                }
            }
            Item::Open("rPh", _, empty) => phonetic = !empty,
            Item::Close("rPh") => phonetic = false,
            Item::Open("v" | "t", _, false) if !phonetic => in_value = true,
            Item::Close("v" | "t") => in_value = false,
            Item::Text(text) if in_value && value.len() < bounds.cell => value.push_str(&text),
            Item::Open("f", _, false) => in_formula = true,
            Item::Close("f") => in_formula = false,
            Item::Text(text) if in_formula && bounds.styles.is_some() && formula.len() < bounds.cell => formula.push_str(&text),
            Item::Close("c") => {
                if column < bounds.columns {
                    let mut shown = match kind.as_str() {
                        "s" => value.trim().parse::<usize>().ok().and_then(|at| strings.get(at)).cloned().unwrap_or_default(),
                        "b" => if value.trim() == "1" { "TRUE".to_string() } else { "FALSE".to_string() },
                        "n" => match bounds.styles {
                            Some(styles) => styles.shown(value.trim(), style),
                            None => std::mem::take(&mut value),
                        },
                        _ => std::mem::take(&mut value),
                    };
                    // (a program that wrote the workbook, and not Excel, may have saved no value: an empty cell there would say there is nothing in it)
                    if shown.is_empty() && !formula.is_empty() {
                        shown = format!("={formula}");
                    }
                    if shown.len() > bounds.cell {
                        let mut cut = bounds.cell;
                        while !shown.is_char_boundary(cut) {
                            cut -= 1;
                        }
                        shown.truncate(cut);
                        shown.push('…');
                    }
                    shown_bytes += shown.len();
                    while row.len() < column {
                        row.push(String::new());
                    }
                    if row.len() == column {
                        row.push(shown);
                    }
                }
                value.clear();
            }
            _ => {}
        }
    }
    (rows, total)
}

/// The sheets' names and the part of each, in the workbook's order.
fn sheets(workbook: &str, relations: &str) -> Vec<(String, String)> {
    let mut targets = std::collections::HashMap::new();
    for item in items(relations) {
        if let Item::Open("Relationship", attributes, _) = item {
            if let (Some(id), Some(target)) = (attribute(&attributes, "Id"), attribute(&attributes, "Target")) {
                let target = target.trim_start_matches('/');
                let part = if target.starts_with("xl/") { target.to_string() } else { format!("xl/{target}") };
                targets.insert(id.to_string(), part);
            }
        }
    }
    items(workbook).filter_map(|item| match item {
        Item::Open("sheet", attributes, _) => {
            let name = attribute(&attributes, "name")?.to_string();
            let part = targets.get(attribute(&attributes, "id")?)?.clone();
            Some((name, part))
        }
        _ => None,
    }).collect()
}

/// A workbook's first sheet as rows, the names of all its sheets, and how many rows the first has in all.
pub fn first_sheet(bytes: &[u8], most_rows: usize, most_columns: usize) -> Result<(Vec<Vec<String>>, Vec<String>, usize), String> {
    let entries = entries(bytes)?;
    let text = |name: &str| text_part(bytes, &entries, name);
    let workbook = text("xl/workbook.xml")?.ok_or("not an Excel workbook")?;
    let relations = text("xl/_rels/workbook.xml.rels")?.unwrap_or_default();
    let sheets = sheets(&workbook, &relations);
    let first = sheets.first().map_or("xl/worksheets/sheet1.xml".to_string(), |(_, part)| part.clone());
    let strings = text("xl/sharedStrings.xml")?.map_or(Vec::new(), |xml| shared_strings(&xml, MOST_CELL));
    let sheet = text(&first)?.ok_or("the workbook's first sheet is missing")?;
    let bounds = Bounds { rows: most_rows, columns: most_columns, cell: MOST_CELL, shown: MOST_SHOWN, cells: usize::MAX, styles: None };
    let (rows, total) = sheet_rows(&sheet, &strings, &bounds);
    let rows = rows.into_iter().map(|(_, cells)| cells).collect();
    Ok((rows, sheets.into_iter().map(|(name, _)| name).collect(), total))
}

/// What a number of a cell is shown as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Shows {
    date: bool,
    time: bool,
}

impl Shows {
    /// As one of Excel's own formats, by its number. (Those of 27 to 36 and 50 to 58 are the East Asian ones, dates but for two times.)
    pub(crate) fn built_in(id: u32) -> Shows {
        let (date, time) = match id {
            14..=17 | 27..=31 | 34..=36 | 50..=58 => (true, false),
            18..=21 | 32 | 33 | 45..=47 => (false, true),
            22 => (true, true),
            _ => (false, false),
        };
        Shows { date, time }
    }

    /// As a format's code says (`yyyy/m/d`, `[h]:mm`), which is a number's where it has none of a date's letters outside its quoted words.
    pub(crate) fn of(code: &str) -> Shows {
        let (mut letters, mut chars) = (String::new(), code.chars());
        while let Some(c) = chars.next() {
            match c {
                // (what is after the first `;` is for numbers below zero)
                ';' => break,
                '"' => while chars.next().is_some_and(|c| c != '"') {},
                '\\' | '_' | '*' => {
                    chars.next();
                }
                '[' => {
                    let inside: String = chars.by_ref().take_while(|c| *c != ']').collect::<String>().to_ascii_lowercase();
                    // (hours that go on past a day, not a colour's name or a language's)
                    if !inside.is_empty() && inside.chars().all(|c| matches!(c, 'h' | 'm' | 's')) {
                        letters.push('h');
                    }
                }
                c => letters.push(c.to_ascii_lowercase()),
            }
        }
        if letters == "general" {
            return Shows::default();
        }
        let letters = letters.replace("am/pm", "h").replace("a/p", "h");
        let time = letters.contains(['h', 's']);
        Shows { date: letters.contains(['y', 'd']) || (!time && letters.contains('m')), time }
    }
}

/// What a workbook's styles say of its numbers: for each style a cell names, whether it is shown as a date or a time.
#[derive(Default)]
pub(crate) struct Styles {
    shows: Vec<Shows>,
    /// Its days are counted from 1904, as a Mac's Excel did.
    from_1904: bool,
}

impl Styles {
    pub(crate) fn from_parts(shows: Vec<Shows>, from_1904: bool) -> Styles {
        Styles { shows, from_1904 }
    }

    fn of(styles: &str, workbook: &str) -> Styles {
        let (mut codes, mut shows, mut in_cells) = (std::collections::HashMap::new(), Vec::new(), false);
        for item in items(styles) {
            match item {
                Item::Open("numFmt", attributes, _) => {
                    if let (Some(id), Some(code)) = (attribute(&attributes, "numFmtId").and_then(|id| id.parse::<u32>().ok()), attribute(&attributes, "formatCode")) {
                        codes.insert(id, Shows::of(code));
                    }
                }
                Item::Open("cellXfs", _, empty) => in_cells = !empty,
                Item::Close("cellXfs") => in_cells = false,
                Item::Open("xf", attributes, _) if in_cells => {
                    let id = attribute(&attributes, "numFmtId").and_then(|id| id.parse::<u32>().ok()).unwrap_or(0);
                    shows.push(codes.get(&id).copied().unwrap_or_else(|| Shows::built_in(id)));
                }
                _ => {}
            }
        }
        let from_1904 = items(workbook).any(|item| matches!(item, Item::Open("workbookPr", attributes, _) if matches!(attribute(&attributes, "date1904"), Some("1" | "true"))));
        Styles { shows, from_1904 }
    }

    /// A number as the person sees it, near enough to be read: a date or a time as one, and the rest with the fifteen digits Excel shows of what it saved
    /// (`0.30000000000000004` is its 0.3).
    pub(crate) fn shown(&self, value: &str, style: usize) -> String {
        let Some(number) = value.parse::<f64>().ok().filter(|number| number.is_finite()) else { return value.to_string() };
        let shows = self.shows.get(style).copied().unwrap_or_default();
        self.moment(number, shows).unwrap_or_else(|| if value.len() > 15 { format!("{number:.14e}").parse::<f64>().map_or(value.to_string(), |tidy| tidy.to_string()) } else { value.to_string() })
    }

    fn moment(&self, number: f64, shows: Shows) -> Option<String> {
        if !(shows.date || shows.time) || !(0.0..2_958_466.0).contains(&number) {
            return None;
        }
        let mut days = number.floor() as i64;
        let mut seconds = ((number - number.floor()) * 86_400.0).round() as i64;
        if seconds == 86_400 {
            (days, seconds) = (days + 1, 0);
        }
        let clock = |hours: i64| if seconds % 60 == 0 { format!("{hours}:{:02}", seconds / 60 % 60) } else { format!("{hours}:{:02}:{:02}", seconds / 60 % 60, seconds % 60) };
        if !shows.date {
            return Some(clock(days * 24 + seconds / 3600));
        }
        // (Excel has a 29 February 1900, which never was: the days before it are one further on than those after)
        let first = if self.from_1904 { chrono::NaiveDate::from_ymd_opt(1904, 1, 1)? } else { chrono::NaiveDate::from_ymd_opt(1899, 12, if days < 60 { 31 } else { 30 })? };
        let date = first.checked_add_signed(chrono::TimeDelta::try_days(days)?)?.format("%Y-%m-%d");
        Some(if shows.time { format!("{date} {}", clock(seconds / 3600)) } else { date.to_string() })
    }
}

/// A column's letters from its number (0 is `A`, 26 is `AA`).
fn letters_of(column: usize) -> String {
    let (mut rest, mut letters) = (column + 1, Vec::new());
    while rest > 0 {
        letters.push(b'A' + ((rest - 1) % 26) as u8);
        rest = (rest - 1) / 26;
    }
    letters.iter().rev().map(|&letter| letter as char).collect()
}

/// All of a workbook's sheets as text, up to about `most` bytes: a heading for each, a line of its columns' letters, and a line for each row that holds something, with the
/// row's number, its cells parted by tabs. A cell is found by the two, as Excel names it. And how many sheets there are.
pub fn workbook_text(bytes: &[u8], most: usize, cancel: &AtomicBool) -> Result<(String, usize), String> {
    let entries = entries(bytes)?;
    let book = related(bytes, &entries, "")?.into_iter().find(|(_, kind, _)| kind == "officeDocument").map_or("xl/workbook.xml".to_string(), |(_, _, part)| part);
    let workbook = text_part(bytes, &entries, &book)?.ok_or("not an Excel workbook")?;
    let parts = related(bytes, &entries, &book)?;
    let of_kind = |wanted: &str| -> Result<String, String> {
        let Some((_, _, part)) = parts.iter().find(|(_, kind, _)| kind == wanted) else { return Ok(String::new()) };
        Ok(text_part(bytes, &entries, part)?.unwrap_or_default())
    };
    let strings = shared_strings(&of_kind("sharedStrings")?, MOST_CELL_READ);
    let styles = Styles::of(&of_kind("styles")?, &workbook);
    let sheets: Vec<(String, bool, String)> = items(&workbook).filter_map(|item| {
        let Item::Open("sheet", attributes, _) = item else { return None };
        Some((attribute(&attributes, "name")?.to_string(), attribute(&attributes, "state").is_some_and(|state| state != "visible"), attribute(&attributes, "id")?.to_string()))
    }).collect();
    let (mut out, mut inflated) = (String::new(), 0usize);
    for (at, (name, hidden, id)) in sheets.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        if out.len() >= most || inflated > MOST_INFLATED {
            put_unread_sheet(&mut out, at + 1, name, *hidden, "not read: the workbook is too large to be read whole");
            // (a line for each sheet, and a workbook may name any number of them)
            if at > 1000 {
                break;
            }
            continue;
        }
        let part = parts.iter().find(|(known, ..)| known == id).filter(|(_, kind, _)| kind == "worksheet");
        let Some(xml) = part.map(|(_, _, part)| text_part(bytes, &entries, part)).transpose()?.flatten() else {
            put_unread_sheet(&mut out, at + 1, name, *hidden, "no cells: a chart");
            continue;
        };
        inflated += xml.len();
        let bounds = Bounds { rows: usize::MAX, columns: 1 << 14, cell: MOST_CELL_READ, shown: most - out.len(), cells: MOST_CELLS_READ, styles: Some(&styles) };
        let (rows, total) = sheet_rows(&xml, &strings, &bounds);
        let left_out = total - rows.len();
        put_sheet(&mut out, at + 1, name, *hidden, rows, left_out);
    }
    Ok((out, sheets.len()))
}

/// A sheet that is only named, and why.
pub(crate) fn put_unread_sheet(out: &mut String, at: usize, name: &str, hidden: bool, why: &str) {
    out.push_str(&format!("# Sheet {at}: {}{}\n({why})\n", one_line(name), if hidden { ", hidden" } else { "" }));
}

/// A sheet as [`workbook_text`] says it is: its heading, its columns' letters and its rows, and how many rows more it has.
pub(crate) fn put_sheet(out: &mut String, at: usize, name: &str, hidden: bool, mut rows: Vec<Row>, left_out: usize) {
    for (_, cells) in &mut rows {
        while cells.last().is_some_and(|cell| cell.trim().is_empty()) {
            cells.pop();
        }
    }
    rows.retain(|(_, cells)| !cells.is_empty());
    out.push_str(&format!("# Sheet {at}: {} ({} rows{})\n", one_line(name), rows.len() + left_out, if hidden { ", hidden" } else { "" }));
    let widest = rows.iter().map(|(_, cells)| cells.len()).max().unwrap_or(0);
    if widest > 0 {
        out.push_str("row");
        for column in 0..widest {
            out.push('\t');
            out.push_str(&letters_of(column));
        }
        out.push('\n');
    }
    for (number, cells) in &rows {
        out.push_str(&number.to_string());
        for cell in cells {
            out.push('\t');
            out.push_str(&one_line(cell));
        }
        out.push('\n');
    }
    if left_out > 0 {
        out.push_str(&format!("({left_out} more rows of this sheet were not read: it is too large to be read whole)\n"));
    }
}

/// A cell's words on one line, with no tab of their own: a line is a row here, and a tab parts its cells.
fn one_line(cell: &str) -> std::borrow::Cow<'_, str> {
    if !cell.contains(['\n', '\r', '\t']) {
        return cell.into();
    }
    cell.replace("\r\n", "\n").replace(['\n', '\r'], " / ").replace('\t', " ").into()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;

    /// A zip of `parts`, the first stored and the rest deflated, as Excel's are.
    pub(crate) fn zip(parts: &[(&str, &str)]) -> Vec<u8> {
        let (mut out, mut directory) = (Vec::new(), Vec::new());
        for (at, (name, text)) in parts.iter().enumerate() {
            let (method, data) = if at == 0 { (0u16, text.as_bytes().to_vec()) } else {
                let mut encoder = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                encoder.write_all(text.as_bytes()).unwrap();
                (8u16, encoder.finish().unwrap())
            };
            let offset = out.len() as u32;
            for piece in [&0x0403_4b50u32.to_le_bytes()[..], &20u16.to_le_bytes(), &0u16.to_le_bytes(), &method.to_le_bytes(), &[0; 8], &(data.len() as u32).to_le_bytes(),
                          &(text.len() as u32).to_le_bytes(), &(name.len() as u16).to_le_bytes(), &0u16.to_le_bytes(), name.as_bytes(), &data] {
                out.extend_from_slice(piece);
            }
            for piece in [&0x0201_4b50u32.to_le_bytes()[..], &20u16.to_le_bytes(), &20u16.to_le_bytes(), &0u16.to_le_bytes(), &method.to_le_bytes(), &[0; 8],
                          &(data.len() as u32).to_le_bytes(), &(text.len() as u32).to_le_bytes(), &(name.len() as u16).to_le_bytes(), &[0; 12], &offset.to_le_bytes(), name.as_bytes()] {
                directory.extend_from_slice(piece);
            }
        }
        let start = out.len() as u32;
        out.extend_from_slice(&directory);
        for piece in [&0x0605_4b50u32.to_le_bytes()[..], &[0; 4], &(parts.len() as u16).to_le_bytes(), &(parts.len() as u16).to_le_bytes(),
                      &(directory.len() as u32).to_le_bytes(), &start.to_le_bytes(), &[0; 2]] {
            out.extend_from_slice(piece);
        }
        out
    }

    #[test]
    fn the_first_sheet_reads_as_excel_saved_it() {
        let workbook = r#"<?xml version="1.0"?><workbook xmlns:r="x"><sheets><sheet name="売上" sheetId="1" r:id="rId1"/><sheet name="Notes" sheetId="2" r:id="rId2"/></sheets></workbook>"#;
        let relations = r#"<Relationships><Relationship Id="rId1" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Target="worksheets/sheet2.xml"/></Relationships>"#;
        let strings = r#"<sst><si><t>Name</t></si><si><r><t>To</t></r><r><t>tal</t></r></si><si><t>A &amp; B</t><rPh><t>エイ</t></rPh></si></sst>"#;
        let sheet = r#"<worksheet><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="C1" t="s"><v>1</v></c></row><row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2" t="b"><v>1</v></c><c r="C2"><v>12.5</v></c></row><row r="3"><c r="A3" t="inlineStr"><is><t>東京</t><rPh sb="0" eb="2"><t>トウキョウ</t></rPh></is></c></row></sheetData></worksheet>"#;
        let book = zip(&[("[Content_Types].xml", "<Types/>"), ("xl/workbook.xml", workbook), ("xl/_rels/workbook.xml.rels", relations),
                         ("xl/sharedStrings.xml", strings), ("xl/worksheets/sheet1.xml", sheet)]);
        let (rows, names, total) = first_sheet(&book, 100, 10).unwrap();
        assert_eq!(names, ["売上", "Notes"]);
        assert_eq!(total, 3);
        assert_eq!(rows, [vec!["Name", "", "Total"], vec!["A & B", "TRUE", "12.5"], vec!["東京"]]);
    }

    /// One shared string named by every cell shows a cell's worth in each, and the rows past those wanted are only counted; an `&` that is
    /// no entity stays as it is, and is not looked past.
    #[test]
    fn what_is_shown_is_bounded_whatever_the_parts_hold() {
        let long = "x".repeat(MOST_CELL * 3);
        let strings = format!("<sst><si><t>{long}</t></si></sst>");
        let cells: String = (0..50).map(|row| format!("<row><c r=\"A{}\" t=\"s\"><v>0</v></c></row>", row + 1)).collect();
        let sheet = format!("<worksheet><sheetData>{cells}</sheetData></worksheet>");
        let (rows, total) = sheet_rows(&sheet, &shared_strings(&strings, MOST_CELL), &Bounds { rows: 10, columns: 5, cell: MOST_CELL, shown: MOST_SHOWN, cells: usize::MAX, styles: None });
        assert_eq!((rows.len(), total), (10, 50));
        assert!(rows.iter().all(|(_, row)| row[0].len() <= MOST_CELL + '…'.len_utf8()));
        assert_eq!(unescape("a & b &amp; c &#x41;"), "a & b & c A");
        assert_eq!(unescape(&format!("&{}", "y".repeat(100))), format!("&{}", "y".repeat(100)));
    }

    /// Every sheet, each cell under its column's letters and beside its row's number, dates as dates, and a formula where no value was saved.
    #[test]
    fn all_of_a_workbook_is_read_as_the_person_sees_it() {
        let package = r#"<Relationships><Relationship Id="r" Type="http://x/officeDocument" Target="/xl/workbook.xml"/></Relationships>"#;
        let workbook = r#"<workbook><sheets><sheet name="売上" sheetId="1" r:id="rId1"/><sheet name="Notes" sheetId="2" state="hidden" r:id="rId2"/><sheet name="Graph" sheetId="3" r:id="rId3"/></sheets></workbook>"#;
        let relations = r#"<Relationships><Relationship Id="rId1" Type="http://x/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://x/worksheet" Target="worksheets/sheet2.xml"/><Relationship Id="rId3" Type="http://x/chartsheet" Target="chartsheets/sheet1.xml"/><Relationship Id="rId4" Type="http://x/styles" Target="styles.xml"/></Relationships>"#;
        let styles = r#"<styleSheet><numFmts><numFmt numFmtId="170" formatCode="[h]:mm"/></numFmts><cellStyleXfs><xf numFmtId="14"/></cellStyleXfs><cellXfs><xf numFmtId="0"/><xf numFmtId="14"/><xf numFmtId="22"/><xf numFmtId="170"/></cellXfs></styleSheet>"#;
        let first = r#"<worksheet><sheetData><row r="2"><c r="A2" t="inlineStr"><is><t>two&#10;lines</t></is></c><c r="B2" s="1"><v>46378</v></c><c r="C2" s="2"><v>46378.5</v></c><c r="D2" s="3"><v>1.5</v></c></row><row r="3"><c r="A3" s="1"/></row><row r="9"><c r="AA9"><f>SUM(A1:A3)</f></c><c r="AB9"><f>1+1</f><v>2</v></c><c r="AC9"><v>0.30000000000000004</v></c></row></sheetData></worksheet>"#;
        let second = r#"<worksheet><sheetData/></worksheet>"#;
        let book = zip(&[("_rels/.rels", package), ("xl/workbook.xml", workbook), ("xl/_rels/workbook.xml.rels", relations), ("xl/styles.xml", styles), ("xl/worksheets/sheet1.xml", first), ("xl/worksheets/sheet2.xml", second)]);
        let (text, sheets) = workbook_text(&book, 1 << 20, &AtomicBool::new(false)).unwrap();
        assert_eq!(sheets, 3);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "# Sheet 1: 売上 (2 rows)");
        assert!(lines[1].starts_with("row\tA\tB\tC") && lines[1].ends_with("\tZ\tAA\tAB\tAC"), "{}", lines[1]);
        assert_eq!(lines[2], "2\ttwo / lines\t2026-12-22\t2026-12-22 12:00\t36:00");
        assert_eq!(lines[3], format!("9{}\t=SUM(A1:A3)\t2\t0.3", "\t".repeat(26)));
        assert_eq!(lines[4..], ["# Sheet 2: Notes (0 rows, hidden)", "# Sheet 3: Graph", "(no cells: a chart)"]);
        let (cut, _) = workbook_text(&book, 60, &AtomicBool::new(false)).unwrap();
        assert!(cut.contains("more rows of this sheet were not read") || cut.contains("(not read: the workbook is too large"), "{cut}");
    }

    #[test]
    fn a_format_that_shows_a_date_is_told_from_one_that_does_not() {
        let shows = |code: &str| { let shows = Shows::of(code); (shows.date, shows.time) };
        for code in ["yyyy/m/d", "[$-411]ggge\"年\"m\"月\"d\"日\"", "mmm", "m\"月\"d\"日\";@"] {
            assert_eq!(shows(code), (true, false), "{code}");
        }
        for code in ["h:mm", "[h]:mm:ss", "mm:ss", "h:mm AM/PM"] {
            assert_eq!(shows(code), (false, true), "{code}");
        }
        for code in ["General", "0.00", "#,##0;[Red]-#,##0", "0.00E+00", "\"day\" 0", "@", "\\d0"] {
            assert_eq!(shows(code), (false, false), "{code}");
        }
        let styles = Styles { shows: vec![Shows { date: true, time: false }], from_1904: false };
        assert_eq!([styles.shown("1", 0), styles.shown("59", 0), styles.shown("61", 0), styles.shown("-3", 0)], ["1900-01-01", "1900-02-28", "1900-03-01", "-3"]);
        assert_eq!(Styles { from_1904: true, ..styles }.shown("1", 0), "1904-01-02");
    }

    #[test]
    fn what_is_no_workbook_is_refused() {
        assert!(first_sheet(b"plain text, no zip", 10, 10).is_err());
        assert!(first_sheet(&zip(&[("a.txt", "x")]), 10, 10).is_err());
        assert_eq!(column_of("AA7"), 26);
        assert_eq!(column_of("A1"), 0);
    }
}
