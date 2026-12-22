//! A Word document (`.docx`) as text for `read_file`: its paragraphs with their numbers as Word counts them, its headings as Markdown's, its tables a line for
//! each row, and its notes and comments after it. The zip and the XML are read as a workbook's are (`office`), and nothing of the document is run or fetched. What
//! Word does not show is not read: hidden text, and what a tracked change took out.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::office::{attribute, entries, items, related, text_part, Entry, Item};

/// What is not the document's text as it stands: words taken out or moved away by a tracked change, how a paragraph was set before one, the older copy of a text box kept
/// for programs that cannot show the newer, and the small reading above a word.
const PASSED_OVER: [&str; 7] = ["del", "moveFrom", "pPrChange", "rPrChange", "numberingChange", "Fallback", "rt"];
/// How far a style is followed to what it is based on.
const MOST_BASES: usize = 10;

pub(crate) struct Read {
    pub(crate) text: String,
    pub(crate) pictures: usize,
    /// It has tracked changes, read as if all of them had been accepted.
    pub(crate) tracked: bool,
    /// It was too long to be read whole.
    pub(crate) cut: bool,
}

#[derive(Default, Clone)]
struct Style {
    name: String,
    based_on: Option<String>,
    outline: Option<usize>,
    list: Option<String>,
    level: Option<usize>,
}

/// One level of a list: what it counts from, in which figures, and what is written around them (`第%1条`).
#[derive(Clone)]
struct Level {
    start: u32,
    figures: String,
    text: String,
}

#[derive(Default)]
struct Numbering {
    /// The levels of each kind of list, by its id.
    kinds: HashMap<String, HashMap<usize, Level>>,
    /// Each list's kind, and the levels it begins again and from what.
    lists: HashMap<String, (String, HashMap<usize, u32>)>,
}

/// How far each kind of list has counted.
#[derive(Default)]
struct Counted {
    at: HashMap<String, [Option<u32>; 9]>,
    begun: std::collections::HashSet<String>,
}

#[derive(Default)]
struct Paragraph {
    text: String,
    style: Option<String>,
    outline: Option<usize>,
    list: Option<String>,
    level: Option<usize>,
    /// Inside what says how it is set, where a `tab` is a tab stop and `vanish` is its mark's.
    in_settings: bool,
}

#[derive(Default)]
struct Run {
    text: String,
    hidden: bool,
}

/// The cells of the row being read, and what of the one being read there is.
#[derive(Default)]
struct Table {
    cells: Vec<String>,
    cell: String,
}

fn on(attributes: &[(&str, String)]) -> bool {
    !matches!(attribute(attributes, "val"), Some("0" | "false" | "off"))
}

fn number(attributes: &[(&str, String)], name: &str) -> Option<usize> {
    attribute(attributes, name)?.parse().ok()
}

fn styles_of(xml: &str) -> HashMap<String, Style> {
    let (mut styles, mut now): (HashMap<String, Style>, Option<(String, Style)>) = (HashMap::new(), None);
    for item in items(xml) {
        match (item, &mut now) {
            (Item::Open("style", attributes, false), now) => *now = attribute(&attributes, "styleId").map(|id| (id.to_string(), Style::default())),
            (Item::Close("style"), now) => styles.extend(now.take()),
            (Item::Open("name", attributes, _), Some((_, style))) => style.name = attribute(&attributes, "val").unwrap_or("").to_ascii_lowercase(),
            (Item::Open("basedOn", attributes, _), Some((_, style))) => style.based_on = attribute(&attributes, "val").map(str::to_string),
            (Item::Open("outlineLvl", attributes, _), Some((_, style))) => style.outline = number(&attributes, "val"),
            (Item::Open("numId", attributes, _), Some((_, style))) => style.list = attribute(&attributes, "val").map(str::to_string),
            (Item::Open("ilvl", attributes, _), Some((_, style))) => style.level = number(&attributes, "val"),
            _ => {}
        }
    }
    styles
}

fn numbering_of(xml: &str) -> Numbering {
    let mut numbering = Numbering::default();
    let (mut kind, mut list, mut level) = (None::<String>, None::<String>, 0usize);
    for item in items(xml) {
        let Item::Open(name, attributes, empty) = item else {
            match item {
                Item::Close("abstractNum") => kind = None,
                Item::Close("num") => list = None,
                _ => {}
            }
            continue;
        };
        let value = attribute(&attributes, "val");
        match name {
            "abstractNum" if !empty => kind = attribute(&attributes, "abstractNumId").map(str::to_string),
            "num" if !empty => list = attribute(&attributes, "numId").map(str::to_string),
            "lvl" | "lvlOverride" => level = number(&attributes, "ilvl").unwrap_or(0),
            "abstractNumId" => {
                if let (Some(list), Some(value)) = (&list, value) {
                    numbering.lists.entry(list.clone()).or_default().0 = value.to_string();
                }
            }
            "startOverride" => {
                if let (Some(list), Some(from)) = (&list, value.and_then(|value| value.parse().ok())) {
                    numbering.lists.entry(list.clone()).or_default().1.insert(level, from);
                }
            }
            "start" | "numFmt" | "lvlText" => {
                if let (Some(kind), Some(value)) = (&kind, value) {
                    let known = numbering.kinds.entry(kind.clone()).or_default().entry(level).or_insert_with(|| Level { start: 1, figures: "decimal".into(), text: String::new() });
                    match name {
                        "start" => known.start = value.parse().unwrap_or(1),
                        "numFmt" => known.figures = value.to_string(),
                        _ => known.text = value.to_string(),
                    }
                }
            }
            _ => {}
        }
    }
    numbering
}

/// A list's number in the figures its level counts in. One this does not know is given in plain ones, which still say which it is.
fn figures(number: u32, kind: &str) -> String {
    let of = |row: &str| row.chars().nth((number as usize).wrapping_sub(1)).map_or(number.to_string(), |c| c.to_string());
    let letters = |first: u8| if number == 0 { "0".to_string() } else { ((first + ((number - 1) % 26) as u8) as char).to_string().repeat(((number - 1) / 26 + 1).min(20) as usize) };
    let roman = || {
        if number == 0 || number >= 4000 {
            return number.to_string();
        }
        let (mut rest, mut said) = (number, String::new());
        for (value, letters) in [(1000, "M"), (900, "CM"), (500, "D"), (400, "CD"), (100, "C"), (90, "XC"), (50, "L"), (40, "XL"), (10, "X"), (9, "IX"), (5, "V"), (4, "IV"), (1, "I")] {
            while rest >= value {
                said.push_str(letters);
                rest -= value;
            }
        }
        said
    };
    match kind {
        "none" => String::new(),
        "decimalZero" => format!("{number:02}"),
        "lowerLetter" => letters(b'a'),
        "upperLetter" => letters(b'A'),
        "lowerRoman" => roman().to_ascii_lowercase(),
        "upperRoman" => roman(),
        "decimalFullWidth" | "decimalFullWidth2" => number.to_string().chars().map(|c| char::from_u32(c as u32 - '0' as u32 + '０' as u32).unwrap_or(c)).collect(),
        "decimalEnclosedCircle" | "decimalEnclosedCircleChinese" => of("①②③④⑤⑥⑦⑧⑨⑩⑪⑫⑬⑭⑮⑯⑰⑱⑲⑳"),
        "aiueo" | "aiueoFullWidth" => of("アイウエオカキクケコサシスセソタチツテトナニヌネノハヒフヘホマミムメモヤユヨラリルレロワヲン"),
        "iroha" | "irohaFullWidth" => of("イロハニホヘトチリヌルヲワカヨタレソツネナラムウヰノオクヤマケフコエテアサキユメミシヱヒモセスン"),
        "japaneseCounting" | "chineseCounting" | "chineseCountingThousand" | "taiwaneseCountingThousand" if (1..100).contains(&number) => {
            let digit = |digit: u32| "一二三四五六七八九".chars().nth(digit as usize - 1);
            let (tens, ones) = (number / 10, number % 10);
            let mut said = String::new();
            said.extend((tens > 1).then(|| digit(tens)).flatten());
            said.extend((tens > 0).then_some('十'));
            said.extend((ones > 0).then(|| digit(ones)).flatten());
            said
        }
        _ => number.to_string(),
    }
}

/// What the styles, the lists and the text so far say of a paragraph.
struct Setting {
    styles: HashMap<String, Style>,
    numbering: Numbering,
    counted: Counted,
}

impl Setting {
    /// The first that this style or one it is based on says of `what`.
    fn from_style<T>(&self, style: Option<&str>, what: impl Fn(&Style) -> Option<T>) -> Option<T> {
        let mut now = self.styles.get(style?)?;
        for _ in 0..MOST_BASES {
            if let Some(found) = what(now) {
                return Some(found);
            }
            now = self.styles.get(now.based_on.as_deref()?)?;
        }
        None
    }

    /// How deep a heading it is, from 1. None for a paragraph of the body.
    fn heading(&self, paragraph: &Paragraph) -> Option<usize> {
        let by_style = || self.from_style(paragraph.style.as_deref(), |style| match style.name.as_str() {
            "title" => Some(0),
            // (its own word for it, whatever language its name is shown in)
            name => style.outline.or_else(|| name.strip_prefix("heading ")?.parse::<usize>().ok()?.checked_sub(1)),
        });
        // (9 is Word's word for the body)
        paragraph.outline.or_else(by_style).filter(|level| *level < 9).map(|level| level + 1)
    }

    /// The number or mark Word puts before it, and how far in it stands.
    fn label(&mut self, paragraph: &Paragraph) -> Option<(String, usize)> {
        let style = paragraph.style.as_deref();
        let list = paragraph.list.clone().or_else(|| self.from_style(style, |style| style.list.clone()))?;
        let level = paragraph.level.or_else(|| self.from_style(style, |style| style.level)).unwrap_or(0).min(8);
        let (kind, begins) = self.numbering.lists.get(&list)?;
        let levels = self.numbering.kinds.get(kind)?;
        let now = levels.get(&level)?;
        let counted = self.counted.at.entry(kind.clone()).or_default();
        // (two lists of one kind go on from each other, unless the second says that it begins again)
        if self.counted.begun.insert(list) {
            for (&level, &from) in begins.iter().filter(|(level, _)| **level < 9) {
                counted[level] = Some(from.saturating_sub(1));
            }
        }
        counted[level] = Some(counted[level].map_or(now.start, |before| before.saturating_add(1)));
        counted[level + 1..].fill(None);
        if now.figures == "bullet" {
            return Some(("-".into(), level));
        }
        let mut label = now.text.clone();
        for at in 0..=level {
            let holder = format!("%{}", at + 1);
            if label.contains(&holder) {
                let of = levels.get(&at);
                let number = counted[at].unwrap_or_else(|| of.map_or(1, |of| of.start));
                label = label.replace(&holder, &figures(number, of.map_or("decimal", |of| of.figures.as_str())));
            }
        }
        Some((label.trim().to_string(), level))
    }
}

/// Text added to a cell, or to what is one line: a word's room between it and what is there.
fn add_words(to: &mut String, words: &str) {
    for word in words.split_whitespace() {
        if !to.is_empty() {
            to.push(' ');
        }
        to.push_str(word);
    }
}

/// The notes or the comments of a part (`element` is what each of them is): its id, who wrote it where it says so, and its words.
fn notes(xml: &str, element: &str) -> Vec<(String, String, String)> {
    let (mut found, mut now, mut in_text): (Vec<_>, Option<(String, String, String)>, bool) = (Vec::new(), None, false);
    for item in items(xml) {
        match item {
            // (the line above the notes is kept among them, with a type)
            Item::Open(name, attributes, false) if name == element && matches!(attribute(&attributes, "type"), None | Some("normal")) => {
                now = Some((attribute(&attributes, "id").unwrap_or("").to_string(), attribute(&attributes, "author").unwrap_or("").to_string(), String::new()));
            }
            Item::Close(name) if name == element => found.extend(now.take()),
            Item::Open("t", _, false) => in_text = true,
            Item::Close("t") => in_text = false,
            Item::Close("p") => if let Some((_, _, words)) = &mut now { words.push(' ') },
            Item::Text(text) if in_text => if let Some((_, _, words)) = &mut now { words.push_str(&text) },
            _ => {}
        }
    }
    for (_, _, words) in &mut found {
        *words = words.split_whitespace().collect::<Vec<_>>().join(" ");
    }
    found
}

/// The document's text, up to about `most` bytes.
pub(crate) fn text_of(bytes: &[u8], most: usize, cancel: &AtomicBool) -> Result<Read, String> {
    let entries: Vec<Entry> = entries(bytes)?;
    let main = related(bytes, &entries, "")?.into_iter().find(|(_, kind, _)| kind == "officeDocument").map_or("word/document.xml".to_string(), |(_, _, part)| part);
    let document = text_part(bytes, &entries, &main)?.ok_or("not a Word document")?;
    let parts = related(bytes, &entries, &main)?;
    let of_kind = |wanted: &str| -> Result<String, String> {
        let Some((_, _, part)) = parts.iter().find(|(_, kind, _)| kind == wanted) else { return Ok(String::new()) };
        Ok(text_part(bytes, &entries, part)?.unwrap_or_default())
    };
    let mut setting = Setting { styles: styles_of(&of_kind("styles")?), numbering: numbering_of(&of_kind("numbering")?), counted: Counted::default() };
    let mut read = body(&document, &mut setting, most, cancel)?;
    for (kind, element, title, mark) in [("footnotes", "footnote", "Footnotes", ""), ("endnotes", "endnote", "Endnotes", "e"), ("comments", "comment", "Comments", "c")] {
        let found = notes(&of_kind(kind)?, element);
        if found.is_empty() || read.cut {
            continue;
        }
        read.text.push_str(&format!("# {title}\n"));
        for (id, who, words) in found {
            let who = if who.is_empty() { who } else { format!("{who}: ") };
            read.text.push_str(&format!("[{mark}{id}] {who}{words}\n"));
            if read.text.len() >= most {
                read.cut = true;
                break;
            }
        }
    }
    Ok(read)
}

fn body(document: &str, setting: &mut Setting, most: usize, cancel: &AtomicBool) -> Result<Read, String> {
    let mut read = Read { text: String::new(), pictures: 0, tracked: false, cut: false };
    let (mut paragraphs, mut runs, mut tables): (Vec<Paragraph>, Vec<Run>, Vec<Table>) = (Vec::new(), Vec::new(), Vec::new());
    let (mut passed, mut in_text): (Option<(&str, usize)>, bool) = (None, false);
    for (at, item) in items(document).enumerate() {
        if at % 4096 == 0 && cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        if read.text.len() >= most {
            read.cut = true;
            break;
        }
        if let Some((name, depth)) = &mut passed {
            match item {
                Item::Open(open, _, false) if open == *name => *depth += 1,
                Item::Close(close) if close == *name => *depth -= 1,
                _ => {}
            }
            if *depth == 0 {
                passed = None;
            }
            continue;
        }
        match item {
            Item::Open(name, _, empty) if PASSED_OVER.contains(&name) => {
                read.tracked |= matches!(name, "del" | "moveFrom");
                passed = (!empty).then_some((name, 1));
            }
            Item::Open("ins", ..) => read.tracked = true,
            Item::Open("p", _, false) => paragraphs.push(Paragraph::default()),
            Item::Close("p") => {
                let Some(paragraph) = paragraphs.pop() else { continue };
                if paragraph.text.trim().is_empty() {
                    continue;
                }
                let heading = setting.heading(&paragraph);
                let label = setting.label(&paragraph);
                if let Some(table) = tables.last_mut() {
                    if let Some((label, _)) = label {
                        add_words(&mut table.cell, &label);
                    }
                    add_words(&mut table.cell, &paragraph.text);
                    continue;
                }
                if let Some(depth) = heading {
                    read.text.push_str(&"#".repeat(depth.min(6)));
                    read.text.push(' ');
                }
                if let Some((label, level)) = label.filter(|(label, _)| !label.is_empty()) {
                    if heading.is_none() {
                        read.text.push_str(&"  ".repeat(level));
                    }
                    read.text.push_str(&label);
                    read.text.push(' ');
                }
                read.text.push_str(paragraph.text.trim_end());
                read.text.push('\n');
            }
            Item::Open("pPr", _, false) => if let Some(paragraph) = paragraphs.last_mut() { paragraph.in_settings = true },
            Item::Close("pPr") => if let Some(paragraph) = paragraphs.last_mut() { paragraph.in_settings = false },
            Item::Open(name, attributes, _) if paragraphs.last().is_some_and(|paragraph| paragraph.in_settings) => {
                let Some(paragraph) = paragraphs.last_mut() else { continue };
                match name {
                    "pStyle" => paragraph.style = attribute(&attributes, "val").map(str::to_string),
                    "outlineLvl" => paragraph.outline = number(&attributes, "val"),
                    "numId" => paragraph.list = attribute(&attributes, "val").map(str::to_string),
                    "ilvl" => paragraph.level = number(&attributes, "val"),
                    _ => {}
                }
            }
            Item::Open("r", _, false) => runs.push(Run::default()),
            Item::Close("r") => {
                if let (Some(run), Some(paragraph)) = (runs.pop().filter(|run| !run.hidden), paragraphs.last_mut()) {
                    paragraph.text.push_str(&run.text);
                }
            }
            Item::Open("t", _, false) => in_text = true,
            Item::Close("t") => in_text = false,
            Item::Text(text) if in_text => if let Some(run) = runs.last_mut() { run.text.push_str(&text) },
            Item::Open("vanish", attributes, _) => if let Some(run) = runs.last_mut() { run.hidden = on(&attributes) },
            Item::Open("tab", ..) => if let Some(run) = runs.last_mut() { run.text.push('\t') },
            Item::Open("br" | "cr", ..) => if let Some(run) = runs.last_mut() { run.text.push('\n') },
            Item::Open("noBreakHyphen", ..) => if let Some(run) = runs.last_mut() { run.text.push('-') },
            Item::Open(name @ ("footnoteReference" | "endnoteReference" | "commentReference"), attributes, _) => {
                if let Some(run) = runs.last_mut() {
                    let mark = match name { "footnoteReference" => "", "endnoteReference" => "e", _ => "c" };
                    run.text.push_str(&format!("[{mark}{}]", attribute(&attributes, "id").unwrap_or("")));
                }
            }
            Item::Open("blip" | "imagedata", ..) => read.pictures += 1,
            Item::Open("tbl", _, false) => tables.push(Table::default()),
            Item::Close("tc") => if let Some(table) = tables.last_mut() { table.cells.push(std::mem::take(&mut table.cell)) },
            Item::Close("tr") => {
                let Some(cells) = tables.last_mut().map(|table| std::mem::take(&mut table.cells)) else { continue };
                if cells.iter().all(String::is_empty) {
                    continue;
                }
                // (a table in a cell is that cell's words)
                let outer = tables.len().checked_sub(2).map(|at| &mut tables[at]);
                match outer {
                    Some(outer) => add_words(&mut outer.cell, &cells.join(" | ")),
                    None => read.text.push_str(&format!("| {} |\n", cells.join(" | "))),
                }
            }
            Item::Close("tbl") => {
                tables.pop();
            }
            _ => {}
        }
    }
    Ok(read)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::office::tests::zip;

    const RELATIONS: &str = r#"<Relationships><Relationship Id="a" Type="http://x/styles" Target="styles.xml"/><Relationship Id="b" Type="http://x/numbering" Target="/word/numbering.xml"/><Relationship Id="c" Type="http://x/footnotes" Target="footnotes.xml"/><Relationship Id="d" Type="http://x/comments" Target="comments.xml"/></Relationships>"#;
    const STYLES: &str = r#"<w:styles><w:style w:type="paragraph" w:styleId="1"><w:name w:val="heading 1"/><w:pPr><w:outlineLvl w:val="0"/></w:pPr></w:style><w:style w:type="paragraph" w:styleId="a5"><w:name w:val="My own"/><w:basedOn w:val="1"/></w:style><w:style w:type="paragraph" w:styleId="jo"><w:name w:val="Article"/><w:pPr><w:numPr><w:numId w:val="1"/></w:numPr></w:pPr></w:style></w:styles>"#;
    const NUMBERING: &str = r#"<w:numbering><w:abstractNum w:abstractNumId="7"><w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="第%1条"/></w:lvl><w:lvl w:ilvl="1"><w:start w:val="1"/><w:numFmt w:val="decimalEnclosedCircle"/><w:lvlText w:val="%2"/></w:lvl></w:abstractNum><w:abstractNum w:abstractNumId="8"><w:lvl w:ilvl="0"><w:numFmt w:val="bullet"/><w:lvlText w:val="●"/></w:lvl></w:abstractNum><w:num w:numId="1"><w:abstractNumId w:val="7"/></w:num><w:num w:numId="2"><w:abstractNumId w:val="8"/></w:num><w:num w:numId="3"><w:abstractNumId w:val="7"/><w:lvlOverride w:ilvl="0"><w:startOverride w:val="1"/></w:lvlOverride></w:num></w:numbering>"#;

    fn read(body: &str) -> Read {
        let document = format!("<w:document><w:body>{body}</w:body></w:document>");
        let notes = r#"<w:footnotes><w:footnote w:type="separator" w:id="-1"><w:p><w:r><w:t>line</w:t></w:r></w:p></w:footnote><w:footnote w:id="1"><w:p><w:r><w:t>See the annex.</w:t></w:r></w:p></w:footnote></w:footnotes>"#;
        let comments = r#"<w:comments><w:comment w:id="0" w:author="Reviewer"><w:p><w:r><w:t>Too long</w:t></w:r></w:p><w:p><w:r><w:t>by half</w:t></w:r></w:p></w:comment></w:comments>"#;
        let file = zip(&[("_rels/.rels", r#"<Relationships><Relationship Id="r" Type="http://x/officeDocument" Target="word/document2.xml"/></Relationships>"#), ("word/document2.xml", &document),
                         ("word/_rels/document2.xml.rels", RELATIONS), ("word/styles.xml", STYLES), ("word/numbering.xml", NUMBERING), ("word/footnotes.xml", notes), ("word/comments.xml", comments)]);
        text_of(&file, 1 << 20, &AtomicBool::new(false)).unwrap()
    }

    /// The text up to the notes.
    fn body_of(body: &str) -> String {
        read(body).text.split("# Footnotes").next().unwrap().to_string()
    }

    fn paragraph(settings: &str, text: &str) -> String {
        format!("<w:p><w:pPr>{settings}</w:pPr><w:r><w:t>{text}</w:t></w:r></w:p>")
    }

    #[test]
    fn headings_and_numbers_are_as_word_shows_them() {
        let list = |id: u32, level: u32| format!(r#"<w:numPr><w:ilvl w:val="{level}"/><w:numId w:val="{id}"/></w:numPr>"#);
        let text = body_of(&[
            paragraph(r#"<w:pStyle w:val="a5"/>"#, "契約書"),
            paragraph(r#"<w:pStyle w:val="jo"/>"#, "目的"),
            paragraph(&list(1, 1), "a &amp; b"),
            paragraph(&list(1, 1), "c"),
            paragraph(r#"<w:pStyle w:val="jo"/>"#, "期間"),
            paragraph(&list(1, 1), "d"),
            paragraph(&list(2, 0), "a point"),
            paragraph(&list(3, 0), "begun again"),
            paragraph(&format!(r#"<w:pStyle w:val="jo"/>{}"#, list(0, 0)), "no number"),
        ].concat());
        assert_eq!(text, "# 契約書\n第1条 目的\n  ① a & b\n  ② c\n第2条 期間\n  ① d\n- a point\n第1条 begun again\nno number\n");
        assert_eq!([figures(4, "lowerRoman"), figures(28, "upperLetter"), figures(12, "japaneseCounting"), figures(20, "japaneseCounting"), figures(3, "iroha"), figures(21, "decimalEnclosedCircle"), figures(10, "decimalFullWidth")],
                   ["iv", "BB", "十二", "二十", "ハ", "21", "１０"]);
    }

    #[test]
    fn a_table_is_a_line_for_each_row() {
        let cell = |inside: &str| format!("<w:tc>{inside}</w:tc>");
        let row = |cells: &[String]| format!("<w:tr>{}</w:tr>", cells.concat());
        let words = |text: &str| paragraph("", text);
        let inner = format!("<w:tbl>{}</w:tbl><w:p/>", row(&[cell(&words("x")), cell(&words("y"))]));
        let table = format!("<w:tbl>{}{}{}</w:tbl>", row(&[cell(&words("Item")), cell(&format!("{}{}", words("Price"), words("(yen)")))]), row(&[cell("<w:p/>"), cell(&inner)]), row(&[cell("<w:p/>")]));
        assert_eq!(body_of(&format!("{}{table}{}", words("before"), words("after"))), "before\n| Item | Price (yen) |\n|  | x | y |\nafter\n");
    }

    /// Hidden words and those a tracked change took out are not read, the ones it put in are, and a text box kept twice is read once.
    #[test]
    fn what_word_does_not_show_is_not_read() {
        let run = |settings: &str, inside: &str| format!("<w:r><w:rPr>{settings}</w:rPr>{inside}</w:r>");
        let boxed = |text: &str| format!("<w:txbxContent>{}</w:txbxContent>", paragraph("", text));
        let body = format!(
            "<w:p><w:pPr><w:tabs><w:tab w:val=\"left\"/></w:tabs><w:rPr><w:vanish/></w:rPr></w:pPr>{}{}{}<w:del>{}</w:del><w:ins>{}</w:ins><w:moveFrom>{}</w:moveFrom>{}</w:p><w:p><w:r><mc:AlternateContent><mc:Choice>{}</mc:Choice><mc:Fallback>{}</mc:Fallback></mc:AlternateContent></w:r></w:p>",
            run("", "<w:t>shown</w:t><w:tab/>"), run("<w:vanish/>", "<w:t>SECRET</w:t>"), run("<w:vanish w:val=\"0\"/>", "<w:t>too</w:t>"), run("", "<w:delText>GONE</w:delText><w:br/>"),
            run("", "<w:t> added</w:t>"), run("", "<w:t>MOVED</w:t>"), run("", "<w:footnoteReference w:id=\"1\"/><w:drawing><a:blip/></w:drawing>"), boxed("in a box"), boxed("in a box"));
        let read = read(&body);
        assert_eq!(read.text, "shown\ttoo added[1]\nin a box\n# Footnotes\n[1] See the annex.\n# Comments\n[c0] Reviewer: Too long by half\n");
        assert!(read.tracked && !read.cut && read.pictures == 1);
    }

    #[test]
    fn what_is_no_document_is_refused_and_a_long_one_is_cut() {
        let cancel = AtomicBool::new(false);
        assert!(text_of(&zip(&[("a.txt", "x")]), 100, &cancel).is_err());
        let long = zip(&[("word/document.xml", &format!("<w:document><w:body>{}</w:body></w:document>", paragraph("", "some words").repeat(100)))]);
        let read = text_of(&long, 100, &cancel).unwrap();
        assert!(read.cut && read.text.len() < 200, "{}", read.text);
        assert!(text_of(&long, 100, &AtomicBool::new(true)).is_err());
    }
}
