//! A PowerPoint presentation (`.pptx`) as text for `read_file`: each slide's title as a heading, its words, tables, the figures of its charts, and its speaker's notes. And
//! what looks wrong with its layout: words with no room in their box, boxes over each other or off the slide, placeholders left empty. A model that makes slides with a
//! program cannot see them, and those are the faults it makes. They are worked out from the sizes in the file and the usual widths of letters, so they are estimates, and are said to be.
//! The zip and the XML are read as a workbook's are (`office`), and nothing of the presentation is run or fetched.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::office::{attribute, entries, items, related, text_part, Entry, Item};

/// Lengths in the file: this many to an inch, and to a point.
const INCH: f64 = 914_400.0;
const POINT: f64 = 12_700.0;
/// The size of letters where nothing says one, and the height of a line of them to their size.
const PLAIN_SIZE: f64 = 18.0;
const LINE: f64 = 1.2;
/// The most layout faults said of one slide, and the most figures of a chart's series.
const MOST_FAULTS: usize = 8;
const MOST_FIGURES: usize = 60;
/// What the parts of one presentation may inflate to together: each slide may name the same part.
const MOST_INFLATED: usize = 256 << 20;

pub(crate) struct Read {
    pub(crate) text: String,
    pub(crate) slides: usize,
    /// How many faults of layout were found.
    pub(crate) faults: usize,
    /// It was too long to be read whole.
    pub(crate) cut: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

/// How a group sets what is in it: a scale and a shift.
#[derive(Clone, Copy)]
struct Placed {
    scale: (f64, f64),
    shift: (f64, f64),
}

impl Placed {
    const AS_IT_IS: Placed = Placed { scale: (1.0, 1.0), shift: (0.0, 0.0) };

    fn of(self, area: Area) -> Area {
        Area { x: area.x * self.scale.0 + self.shift.0, y: area.y * self.scale.1 + self.shift.1, width: area.width * self.scale.0, height: area.height * self.scale.1 }
    }

    /// A group within this one, from where it stands and what its own measure is.
    fn group(self, stands: Area, measure: Area) -> Placed {
        let ratio = |to: f64, from: f64| if from > 0.0 { to / from } else { 1.0 };
        let (wide, tall) = (ratio(stands.width, measure.width), ratio(stands.height, measure.height));
        Placed {
            scale: (self.scale.0 * wide, self.scale.1 * tall),
            shift: (self.shift.0 + self.scale.0 * (stands.x - measure.x * wide), self.shift.1 + self.scale.1 * (stands.y - measure.y * tall)),
        }
    }
}

#[derive(Default, Clone)]
struct Paragraph {
    /// Its words, with the size each was given.
    runs: Vec<(String, Option<f64>)>,
    level: usize,
    align: Option<String>,
    /// The height of its lines to the usual, and the room before and after it in points.
    lines: Option<f64>,
    around: f64,
}

impl Paragraph {
    fn words(&self) -> String {
        self.runs.iter().map(|(text, _)| text.as_str()).collect()
    }
}

#[derive(Default, Clone)]
struct Row {
    height: f64,
    cells: Vec<Vec<Paragraph>>,
}

/// What of another part a shape shows.
#[derive(Clone)]
enum Shows {
    Chart(String),
    Diagram(String),
}

#[derive(Clone)]
struct Shape {
    name: String,
    about: String,
    hidden: bool,
    /// A placeholder's kind and number.
    holder: Option<(String, String)>,
    area: Option<Area>,
    turned: bool,
    paragraphs: Vec<Paragraph>,
    /// The sizes its own list styles give, by level.
    sizes: [Option<f64>; 9],
    /// The room left inside its edges: left, top, right, bottom.
    inside: [Option<f64>; 4],
    anchor: Option<String>,
    wraps: bool,
    upright: bool,
    columns: f64,
    shrunk: f64,
    widths: Vec<f64>,
    rows: Vec<Row>,
    shows: Option<Shows>,
    picture: bool,
}

impl Default for Shape {
    fn default() -> Shape {
        Shape { name: String::new(), about: String::new(), hidden: false, holder: None, area: None, turned: false, paragraphs: Vec::new(), sizes: [None; 9], inside: [None; 4], anchor: None, wraps: true,
                upright: true, columns: 1.0, shrunk: 1.0, widths: Vec::new(), rows: Vec::new(), shows: None, picture: false }
    }
}

impl Shape {
    fn has_words(&self) -> bool {
        self.paragraphs.iter().any(|paragraph| !paragraph.words().trim().is_empty())
    }

    fn is_title(&self) -> bool {
        self.holder.as_ref().is_some_and(|(kind, _)| is_title(kind))
    }

    /// What stands on every slide by itself: its number, the date, the foot.
    fn is_furniture(&self) -> bool {
        self.holder.as_ref().is_some_and(|(kind, _)| matches!(kind.as_str(), "sldNum" | "dt" | "ftr" | "hdr" | "sldImg"))
    }
}

fn is_title(kind: &str) -> bool {
    matches!(kind, "title" | "ctrTitle")
}

fn number(attributes: &[(&str, String)], name: &str) -> Option<f64> {
    attribute(attributes, name)?.parse::<f64>().ok().filter(|number| number.is_finite())
}

/// A share, written as thousandths of a percent or as a percentage.
fn share(attributes: &[(&str, String)], name: &str) -> Option<f64> {
    let text = attribute(attributes, name)?;
    match text.strip_suffix('%') {
        Some(percent) => percent.parse::<f64>().ok().map(|percent| percent / 100.0),
        None => text.parse::<f64>().ok().map(|share| share / 100_000.0),
    }.filter(|share| share.is_finite())
}

/// The level a list style's element is for: `lvl1pPr` is the first.
fn level_of(name: &str) -> Option<usize> {
    name.strip_prefix("lvl")?.strip_suffix("pPr")?.parse::<usize>().ok()?.checked_sub(1).filter(|level| *level < 9)
}

/// The shapes of a slide, a layout or a master, in the order they are drawn, those of groups among them.
fn shapes(xml: &str, cancel: &AtomicBool) -> Result<Vec<Shape>, String> {
    let mut found = Vec::new();
    let mut shape: Option<Shape> = None;
    let (mut groups, mut placed): (Vec<Placed>, Placed) = (Vec::new(), Placed::AS_IT_IS);
    let mut frame: [Option<(f64, f64)>; 4] = [None; 4];
    let (mut in_frame, mut in_text, mut in_run, mut in_styles, mut in_paragraph_settings) = (false, false, false, false, false);
    let (mut style_level, mut spacing, mut passed): (Option<usize>, Option<&str>, usize) = (None, None, 0);
    let mut paragraph: Option<Paragraph> = None;
    let mut cell: Option<Vec<Paragraph>> = None;
    for (at, item) in items(xml).enumerate() {
        if at % 4096 == 0 && cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        // (the older copy of what an older program cannot show)
        if passed > 0 {
            match item {
                Item::Open("Fallback", _, false) => passed += 1,
                Item::Close("Fallback") => passed -= 1,
                _ => {}
            }
            continue;
        }
        match item {
            Item::Open("Fallback", _, false) => passed = 1,
            Item::Open("grpSp", _, false) => groups.push(placed),
            Item::Close("grpSp") => placed = groups.pop().unwrap_or(Placed::AS_IT_IS),
            Item::Open("sp" | "pic" | "graphicFrame" | "cxnSp", _, false) if shape.is_none() => shape = Some(Shape::default()),
            Item::Close("sp" | "pic" | "graphicFrame" | "cxnSp") => found.extend(shape.take()),
            Item::Open("xfrm", attributes, empty) => {
                (in_frame, frame) = (!empty, [None; 4]);
                if let Some(shape) = &mut shape {
                    shape.turned = number(&attributes, "rot").is_some_and(|turn| turn != 0.0);
                }
            }
            Item::Open(name @ ("off" | "ext" | "chOff" | "chExt"), attributes, _) if in_frame => {
                let pair = |one: &str, other: &str| Some((number(&attributes, one)?, number(&attributes, other)?));
                match name {
                    "off" => frame[0] = pair("x", "y"),
                    "ext" => frame[1] = pair("cx", "cy"),
                    "chOff" => frame[2] = pair("x", "y"),
                    _ => frame[3] = pair("cx", "cy"),
                }
            }
            Item::Close("xfrm") => {
                in_frame = false;
                let area = |corner: Option<(f64, f64)>, size: Option<(f64, f64)>| Some(Area { x: corner?.0, y: corner?.1, width: size?.0, height: size?.1 });
                match (&mut shape, area(frame[0], frame[1])) {
                    (Some(shape), Some(stands)) => shape.area = Some(placed.of(stands)),
                    (None, Some(stands)) if !groups.is_empty() => if let Some(measure) = area(frame[2], frame[3]) { placed = placed.group(stands, measure) },
                    _ => {}
                }
            }
            Item::Text(text) if in_text => if let Some((words, _)) = paragraph.as_mut().and_then(|paragraph| paragraph.runs.last_mut()) { words.push_str(&text) },
            Item::Open(name, attributes, empty) => {
                let Some(shape) = &mut shape else { continue };
                match name {
                    "cNvPr" if shape.name.is_empty() => {
                        shape.name = attribute(&attributes, "name").unwrap_or("").to_string();
                        shape.about = attribute(&attributes, "descr").unwrap_or("").to_string();
                        shape.hidden = matches!(attribute(&attributes, "hidden"), Some("1" | "true"));
                    }
                    "ph" => shape.holder = Some((attribute(&attributes, "type").unwrap_or("obj").to_string(), attribute(&attributes, "idx").unwrap_or("0").to_string())),
                    "bodyPr" => {
                        shape.inside = ["lIns", "tIns", "rIns", "bIns"].map(|name| number(&attributes, name));
                        shape.anchor = attribute(&attributes, "anchor").map(str::to_string);
                        shape.wraps = attribute(&attributes, "wrap") != Some("none");
                        shape.upright = matches!(attribute(&attributes, "vert"), None | Some("horz"));
                        shape.columns = number(&attributes, "numCol").unwrap_or(1.0).max(1.0);
                    }
                    "normAutofit" => shape.shrunk = share(&attributes, "fontScale").unwrap_or(1.0),
                    "lstStyle" => in_styles = !empty,
                    "defRPr" if in_styles => if let Some(level) = style_level { shape.sizes[level] = number(&attributes, "sz").map(|size| size / 100.0) },
                    _ if in_styles => style_level = level_of(name).or(style_level),
                    "p" => paragraph = (!empty).then(Paragraph::default),
                    "pPr" => if let Some(paragraph) = &mut paragraph {
                        in_paragraph_settings = !empty;
                        paragraph.level = number(&attributes, "lvl").map_or(0, |level| (level.max(0.0) as usize).min(8));
                        paragraph.align = attribute(&attributes, "algn").map(str::to_string);
                    },
                    "lnSpc" | "spcBef" | "spcAft" if in_paragraph_settings => spacing = Some(if name == "lnSpc" { "lines" } else { "around" }),
                    "spcPct" if spacing == Some("lines") => if let Some(paragraph) = &mut paragraph { paragraph.lines = share(&attributes, "val") },
                    "spcPts" if spacing == Some("around") => if let Some(paragraph) = &mut paragraph { paragraph.around += number(&attributes, "val").unwrap_or(0.0) / 100.0 },
                    "r" | "fld" => if let Some(paragraph) = &mut paragraph {
                        in_run = !empty;
                        paragraph.runs.push((String::new(), None));
                    },
                    "rPr" if in_run => if let Some((_, size)) = paragraph.as_mut().and_then(|paragraph| paragraph.runs.last_mut()) { *size = number(&attributes, "sz").map(|size| size / 100.0) },
                    "t" if in_run => in_text = !empty,
                    "br" => if let Some(paragraph) = &mut paragraph { paragraph.runs.push(("\n".into(), None)) },
                    "gridCol" => shape.widths.push(number(&attributes, "w").unwrap_or(0.0)),
                    "tr" => shape.rows.push(Row { height: number(&attributes, "h").unwrap_or(0.0), cells: Vec::new() }),
                    "tc" => cell = Some(Vec::new()),
                    "chart" => shape.shows = attribute(&attributes, "id").map(|id| Shows::Chart(id.to_string())),
                    "relIds" => shape.shows = attribute(&attributes, "dm").map(|id| Shows::Diagram(id.to_string())),
                    "blip" => shape.picture = true,
                    _ => {}
                }
            }
            Item::Close(name) => match name {
                "lstStyle" => (in_styles, style_level) = (false, None),
                "lnSpc" | "spcBef" | "spcAft" => spacing = None,
                "pPr" => in_paragraph_settings = false,
                "t" => in_text = false,
                "r" | "fld" => in_run = false,
                "p" => if let (Some(done), Some(shape)) = (paragraph.take(), &mut shape) { cell.as_mut().unwrap_or(&mut shape.paragraphs).push(done) },
                "tc" => if let (Some(done), Some(row)) = (cell.take(), shape.as_mut().and_then(|shape| shape.rows.last_mut())) { row.cells.push(done) },
                _ => {}
            },
            Item::Text(_) => {}
        }
    }
    Ok(found)
}

/// What a master says of the sizes of titles and of the words of other placeholders, by level.
#[derive(Default, Clone)]
struct Master {
    shapes: Vec<Shape>,
    titles: [Option<f64>; 9],
    bodies: [Option<f64>; 9],
}

fn master(xml: &str, cancel: &AtomicBool) -> Result<Master, String> {
    let mut master = Master { shapes: shapes(xml, cancel)?, ..Master::default() };
    let (mut of, mut level) = (None, None);
    for item in items(xml) {
        match item {
            Item::Open(name @ ("titleStyle" | "bodyStyle" | "otherStyle"), _, false) => (of, level) = (Some(name), None),
            Item::Close("titleStyle" | "bodyStyle" | "otherStyle") => of = None,
            Item::Open("defRPr", attributes, _) => if let (Some(of), Some(level)) = (of, level) {
                let size = number(&attributes, "sz").map(|size| size / 100.0);
                match of {
                    "titleStyle" => master.titles[level] = size,
                    "bodyStyle" => master.bodies[level] = size,
                    _ => {}
                }
            },
            Item::Open(name, ..) if of.is_some() => level = level_of(name).or(level),
            _ => {}
        }
    }
    Ok(master)
}

/// A shape of a slide with what its layout and master say of it, where it says nothing itself.
struct Settled<'a> {
    shape: &'a Shape,
    area: Option<Area>,
    sizes: [f64; 9],
    inside: [f64; 4],
    anchor: String,
}

fn settle<'a>(shape: &'a Shape, layout: &[Shape], master: &Master) -> Settled<'a> {
    let under: Vec<&Shape> = shape.holder.as_ref().map_or(Vec::new(), |(kind, index)| {
        let same = |other: &&Shape| other.holder.as_ref().is_some_and(|(its, number)| if is_title(kind) { is_title(its) } else { number == index && !is_title(its) });
        let on_layout = layout.iter().find(same);
        // (a master has one title and one body, which every other placeholder of words takes after)
        let wanted = if is_title(kind) { "title" } else if shape.is_furniture() { kind.as_str() } else { "body" };
        let on_master = master.shapes.iter().find(|other| other.holder.as_ref().is_some_and(|(its, _)| its == wanted));
        on_layout.into_iter().chain(on_master).collect()
    });
    let chain = || std::iter::once(shape).chain(under.iter().copied());
    let styles = match &shape.holder {
        Some((kind, _)) if is_title(kind) => master.titles,
        Some(_) => master.bodies,
        None => [None; 9],
    };
    Settled {
        shape,
        area: chain().find_map(|shape| shape.area),
        sizes: std::array::from_fn(|level| chain().find_map(|shape| shape.sizes[level]).or(styles[level]).unwrap_or(PLAIN_SIZE)),
        inside: std::array::from_fn(|side| chain().find_map(|shape| shape.inside[side]).unwrap_or([0.1, 0.05, 0.1, 0.05][side] * INCH)),
        anchor: chain().find_map(|shape| shape.anchor.clone()).unwrap_or_else(|| "t".into()),
    }
}

/// How wide a letter is to its size, as most faces have it.
fn width_of(c: char) -> f64 {
    match c {
        '\u{ff61}'..='\u{ff9f}' => 0.5,
        '\u{1100}'..='\u{115f}' | '\u{2e80}'..='\u{a4cf}' | '\u{ac00}'..='\u{d7a3}' | '\u{f900}'..='\u{faff}' | '\u{fe30}'..='\u{fe4f}' | '\u{ff00}'..='\u{ff60}' | '\u{ffe0}'..='\u{ffe6}' | '\u{1f300}'..='\u{1faff}' | '\u{20000}'..='\u{3ffff}' => 1.0,
        'i' | 'j' | 'l' | 'I' | '.' | ',' | ':' | ';' | '\'' | '|' | '!' | ' ' | '(' | ')' => 0.28,
        'm' | 'w' | 'M' | 'W' | '%' | '@' => 0.85,
        'A'..='Z' => 0.65,
        _ => 0.52,
    }
}

/// The room words take, in points: how wide their longest line is and how tall they are, in lines of `most` at the widest.
fn room(paragraphs: &[Paragraph], sizes: &[f64; 9], shrunk: f64, most: f64) -> (f64, f64) {
    let (mut widest, mut tall) = (0.0f64, 0.0);
    for paragraph in paragraphs {
        let usual = sizes[paragraph.level];
        let size_of = |size: &Option<f64>| size.unwrap_or(usual) * shrunk;
        let largest = paragraph.runs.iter().filter(|(text, _)| !text.trim().is_empty()).map(|(_, size)| size_of(size)).fold(0.0, f64::max);
        let largest = if largest > 0.0 { largest } else { usual * shrunk };
        let (mut lines, mut line, mut word) = (1.0, 0.0f64, 0.0f64);
        for (text, size) in &paragraph.runs {
            let size = size_of(size);
            for c in text.chars() {
                if c == '\n' {
                    widest = widest.max(line);
                    (lines, line, word) = (lines + 1.0, 0.0, 0.0);
                    continue;
                }
                let wide = width_of(c) * size;
                // (a line ends after a space, and before or after any letter of a script written without them)
                let parts = c == ' ' || width_of(c) == 1.0;
                word = if parts { 0.0 } else { word + wide };
                if line + wide > most && c != ' ' && line > 0.0 {
                    widest = widest.max((line - (word - wide).max(0.0)).max(0.0));
                    lines += 1.0;
                    // (a word longer than a line is broken where the line ends)
                    line = if word > 0.0 && word <= most { word } else { word = if parts { 0.0 } else { wide }; wide };
                } else {
                    line += wide;
                }
            }
        }
        widest = widest.max(line);
        tall += lines * largest * LINE * paragraph.lines.unwrap_or(1.0) + paragraph.around;
    }
    (widest, tall)
}

fn inches(length: f64) -> String {
    format!("{:.1} in", length / INCH)
}

/// What looks wrong with a slide of this size.
fn faults(settled: &[Settled], size: (f64, f64)) -> Vec<String> {
    let mut found = Vec::new();
    // (where the words of each stand, which is not all of its box)
    let mut stand: Vec<(&str, Area)> = Vec::new();
    for settled in settled {
        let shape = settled.shape;
        if shape.is_furniture() {
            continue;
        }
        let empty = !shape.has_words() && shape.rows.is_empty() && shape.shows.is_none() && !shape.picture;
        if empty {
            if shape.holder.is_some() {
                found.push(format!("the placeholder \"{}\" is empty: fill it or take it away", shape.name));
            }
            continue;
        }
        let Some(area) = settled.area.filter(|area| area.width > 0.0 && area.height >= 0.0) else { continue };
        if shape.turned || !shape.upright {
            continue;
        }
        let mut tall = area.height;
        if !shape.rows.is_empty() {
            // (a row grows to hold its words, and the table with it)
            let given: f64 = shape.widths.iter().sum();
            let wide = if given > 0.0 { area.width / given } else { 1.0 };
            let needed: f64 = shape.rows.iter().map(|row| {
                let words = row.cells.iter().enumerate().map(|(at, cell)| {
                    let width = shape.widths.get(at).copied().unwrap_or(0.0) * wide - 0.2 * INCH;
                    if width <= 0.0 { 0.0 } else { room(cell, &[PLAIN_SIZE; 9], 1.0, width / POINT).1 * POINT + 0.1 * INCH }
                }).fold(0.0, f64::max);
                words.max(row.height)
            }).sum();
            tall = tall.max(needed);
            if needed > area.height * 1.1 && area.y + needed > size.1 * 1.01 {
                found.push(format!("the table \"{}\" grows to about {} with its words, and goes past the bottom of the slide by {}", shape.name, inches(needed), inches(area.y + needed - size.1)));
            }
        } else if shape.has_words() {
            let within = area.width - settled.inside[0] - settled.inside[2];
            let most = if shape.wraps { (within / shape.columns / POINT).max(1.0) } else { f64::MAX };
            let (wide, needed) = room(&shape.paragraphs, &settled.sizes, shape.shrunk, most);
            let (wide, needed) = (wide * POINT, needed * POINT / shape.columns);
            let has = area.height - settled.inside[1] - settled.inside[3];
            let line = shape.paragraphs.iter().filter(|paragraph| !paragraph.words().trim().is_empty()).map(|paragraph| paragraph.runs.iter().map(|(_, size)| size.unwrap_or(settled.sizes[paragraph.level])).fold(0.0, f64::max)).fold(0.0, f64::max) * shape.shrunk * LINE * POINT;
            if needed > has + line * 0.6 {
                found.push(format!("the words of \"{}\" need about {} of height and have {}: they run out of their box", shape.name, inches(needed), inches(has.max(0.0))));
            }
            let from = match shape.paragraphs.iter().find_map(|paragraph| paragraph.align.as_deref()) {
                Some("ctr") => area.x + (area.width - wide) / 2.0,
                Some("r") => area.x + area.width - settled.inside[2] - wide,
                _ => area.x + settled.inside[0],
            };
            let top = match settled.anchor.as_str() {
                "ctr" => area.y + (area.height - needed) / 2.0,
                "b" => area.y + area.height - settled.inside[3] - needed,
                _ => area.y + settled.inside[1],
            };
            stand.push((&shape.name, Area { x: from, y: top, width: if shape.columns > 1.0 { within } else { wide }, height: needed }));
            if !shape.wraps && (from < -0.01 * size.0 || from + wide > size.0 * 1.01) {
                found.push(format!("the words of \"{}\" do not wrap and go past the side of the slide", shape.name));
            }
        }
        if !shape.rows.is_empty() || matches!(shape.shows, Some(Shows::Chart(_))) {
            stand.push((&shape.name, Area { height: tall, ..area }));
        }
        // (a picture is often set past the edge on purpose)
        let past = [-area.x, -area.y, area.x + area.width - size.0, area.y + area.height - size.1].into_iter().fold(0.0, f64::max);
        if !shape.picture && past > size.0 * 0.01 {
            found.push(format!("\"{}\" goes past the edge of the slide by {}", shape.name, inches(past)));
        }
    }
    for (at, (name, one)) in stand.iter().enumerate() {
        for (over, other) in &stand[at + 1..] {
            let wide = (one.x + one.width).min(other.x + other.width) - one.x.max(other.x);
            let tall = (one.y + one.height).min(other.y + other.height) - one.y.max(other.y);
            let smaller = (one.width * one.height).min(other.width * other.height);
            if wide > 0.0 && tall > 0.0 && smaller > 0.0 && wide * tall > smaller * 0.12 {
                found.push(format!("\"{over}\" stands over \"{name}\""));
            }
        }
    }
    if found.len() > MOST_FAULTS {
        let more = found.len() - MOST_FAULTS;
        found.truncate(MOST_FAULTS);
        found.push(format!("and {more} more"));
    }
    found
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A chart's title and figures, as it last showed them: a line for its categories, and one for each series.
fn chart(xml: &str) -> String {
    #[derive(Default)]
    struct Series {
        name: String,
        across: Vec<String>,
        figures: Vec<String>,
    }
    let (mut title, mut kinds, mut series): (String, Vec<String>, Vec<Series>) = (String::new(), Vec::new(), Vec::new());
    let (mut in_title, mut in_series, mut part, mut reads) = (0usize, false, None, false);
    let mut point = 0;
    for item in items(xml) {
        match item {
            Item::Open("title", _, false) => in_title += 1,
            Item::Close("title") => in_title = in_title.saturating_sub(1),
            Item::Open("ser", _, false) => {
                in_series = true;
                series.push(Series::default());
            }
            Item::Close("ser") => (in_series, part) = (false, None),
            Item::Open(name @ ("tx" | "cat" | "xVal" | "val" | "yVal"), _, false) if in_series => part = Some(name),
            Item::Close("tx" | "cat" | "xVal" | "val" | "yVal") => part = None,
            Item::Open("pt", attributes, _) => point = number(&attributes, "idx").map_or(0, |at| at.max(0.0) as usize),
            Item::Open("t" | "v", _, false) => reads = true,
            Item::Close("t" | "v") => reads = false,
            Item::Open(name, _, false) if name.ends_with("Chart") => kinds.push(name.trim_end_matches("Chart").to_string()),
            // (the axes have titles too, after the chart's)
            Item::Text(text) if reads && !in_series => if in_title > 0 && series.is_empty() { title.push_str(&text) },
            Item::Text(text) if reads => match (series.last_mut(), part) {
                (Some(series), Some("tx")) => series.name.push_str(&text),
                (Some(series), Some(part)) if point < MOST_FIGURES => {
                    let kept = if matches!(part, "cat" | "xVal") { &mut series.across } else { &mut series.figures };
                    if kept.len() <= point {
                        kept.resize(point + 1, String::new());
                    }
                    kept[point] = one_line(&text);
                }
                _ => {}
            },
            _ => {}
        }
    }
    let mut out = format!("[chart, {}] {}\n", if kinds.is_empty() { "of a kind not read here".into() } else { kinds.join(" and ") }, one_line(&title));
    let across = series.iter().map(|series| &series.across).max_by_key(|across| across.len()).filter(|across| !across.is_empty());
    if let Some(across) = across {
        out.push_str(&format!("|  | {} |\n", across.join(" | ")));
    }
    for series in &series {
        out.push_str(&format!("| {} | {} |\n", one_line(&series.name), series.figures.join(" | ")));
    }
    out
}

/// The words of a diagram's points (SmartArt), a line for each.
fn diagram(xml: &str) -> String {
    let (mut out, mut line, mut reads) = (String::new(), String::new(), false);
    for item in items(xml) {
        match item {
            Item::Open("t", _, false) => reads = true,
            Item::Close("t") => reads = false,
            Item::Text(text) if reads => line.push_str(&text),
            Item::Close("p") if !line.trim().is_empty() => {
                out.push_str(&format!("- {}\n", one_line(&line)));
                line.clear();
            }
            _ => {}
        }
    }
    out
}

fn put_words(out: &mut String, paragraphs: &[Paragraph]) {
    for paragraph in paragraphs {
        for line in paragraph.words().replace('\u{b}', "\n").lines().filter(|line| !line.trim().is_empty()) {
            out.push_str(&"  ".repeat(paragraph.level));
            out.push_str(line.trim());
            out.push('\n');
        }
    }
}

/// The presentation's text, up to about `most` bytes.
pub(crate) fn text_of(bytes: &[u8], most: usize, cancel: &AtomicBool) -> Result<Read, String> {
    let entries: Vec<Entry> = entries(bytes)?;
    let mut inflated = 0usize;
    let mut part = |name: &str| -> Result<String, String> {
        let text = text_part(bytes, &entries, name)?.unwrap_or_default();
        inflated += text.len();
        if inflated > MOST_INFLATED { Err("the presentation is too large to read".into()) } else { Ok(text) }
    };
    let main = related(bytes, &entries, "")?.into_iter().find(|(_, kind, _)| kind == "officeDocument").map_or("ppt/presentation.xml".to_string(), |(_, _, part)| part);
    let presentation = part(&main)?;
    if presentation.is_empty() {
        return Err("not a PowerPoint presentation".into());
    }
    let slides: HashMap<String, String> = related(bytes, &entries, &main)?.into_iter().filter(|(_, kind, _)| kind == "slide").map(|(id, _, part)| (id, part)).collect();
    let (mut order, mut size) = (Vec::new(), (10.0 * INCH, 7.5 * INCH));
    for item in items(&presentation) {
        match item {
            // (it has two ids, its own number and that of its part)
            Item::Open("sldId", attributes, _) => order.extend(attributes.iter().filter(|(name, _)| *name == "id").find_map(|(_, id)| slides.get(id)).cloned()),
            Item::Open("sldSz", attributes, _) => if let (Some(wide), Some(tall)) = (number(&attributes, "cx"), number(&attributes, "cy")) { size = (wide, tall) },
            _ => {}
        }
    }
    let mut read = Read { text: String::new(), slides: order.len(), faults: 0, cut: false };
    let (mut layouts, mut masters): (HashMap<String, (Vec<Shape>, String)>, HashMap<String, Master>) = (HashMap::new(), HashMap::new());
    for (at, name) in order.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        if read.text.len() >= most {
            read.cut = true;
            break;
        }
        let xml = part(name)?;
        let parts = related(bytes, &entries, name)?;
        let of_kind = |parts: &[(String, String, String)], wanted: &str| parts.iter().find(|(_, kind, _)| kind == wanted).map(|(_, _, part)| part.clone()).unwrap_or_default();
        let layout = of_kind(&parts, "slideLayout");
        if !layouts.contains_key(&layout) {
            let found = shapes(&part(&layout)?, cancel)?;
            let master = if layout.is_empty() { String::new() } else { of_kind(&related(bytes, &entries, &layout)?, "slideMaster") };
            layouts.insert(layout.clone(), (found, master));
        }
        let (on_layout, its_master) = &layouts[&layout];
        if !masters.contains_key(its_master) {
            masters.insert(its_master.clone(), master(&part(its_master)?, cancel)?);
        }
        let shapes = shapes(&xml, cancel)?;
        let title = shapes.iter().find(|shape| shape.is_title() && !shape.hidden).map(|shape| one_line(&shape.paragraphs.iter().map(Paragraph::words).collect::<Vec<_>>().join(" "))).unwrap_or_default();
        let hidden = items(&xml).find_map(|item| if let Item::Open("sld", attributes, _) = item { Some(matches!(attribute(&attributes, "show"), Some("0" | "false"))) } else { None }).unwrap_or(false);
        read.text.push_str(&format!("# Slide {}{}{}{}\n", at + 1, if title.is_empty() { "" } else { ": " }, title, if hidden { " (hidden)" } else { "" }));
        let mut titled = false;
        for shape in shapes.iter().filter(|shape| !shape.hidden && !shape.is_furniture()) {
            if shape.is_title() && !std::mem::replace(&mut titled, true) {
                continue;
            }
            put_words(&mut read.text, &shape.paragraphs);
            for row in &shape.rows {
                let cells: Vec<String> = row.cells.iter().map(|cell| one_line(&cell.iter().map(Paragraph::words).collect::<Vec<_>>().join(" "))).collect();
                read.text.push_str(&format!("| {} |\n", cells.join(" | ")));
            }
            let shown = |id: &String| parts.iter().find(|(known, _, _)| known == id).map(|(_, _, part)| part.clone()).unwrap_or_default();
            match &shape.shows {
                Some(Shows::Chart(id)) => read.text.push_str(&chart(&part(&shown(id))?)),
                Some(Shows::Diagram(id)) => read.text.push_str(&diagram(&part(&shown(id))?)),
                None if shape.picture => {
                    read.text.push_str(&format!("[picture] {}\n", one_line(if shape.about.is_empty() { &shape.name } else { &shape.about })));
                }
                None => {}
            }
        }
        let notes = of_kind(&parts, "notesSlide");
        if !notes.is_empty() {
            let said: Vec<Paragraph> = self::shapes(&part(&notes)?, cancel)?.into_iter().filter(|shape| !shape.is_furniture()).flat_map(|shape| shape.paragraphs).collect();
            if said.iter().any(|paragraph| !paragraph.words().trim().is_empty()) {
                read.text.push_str("Notes:\n");
                put_words(&mut read.text, &said);
            }
        }
        let settled: Vec<Settled> = shapes.iter().filter(|shape| !shape.hidden).map(|shape| settle(shape, on_layout, &masters[its_master])).collect();
        for fault in faults(&settled, size) {
            read.faults += 1;
            read.text.push_str(&format!("(layout: {fault})\n"));
        }
    }
    Ok(read)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::office::tests::zip;

    const RELATIONS: &str = r#"<Relationships><Relationship Id="rId7" Type="http://x/slide" Target="slides/slide1.xml"/><Relationship Id="rId8" Type="http://x/slide" Target="slides/slide2.xml"/></Relationships>"#;
    const OF_SLIDE: &str = r#"<Relationships><Relationship Id="rId1" Type="http://x/slideLayout" Target="../slideLayouts/slideLayout1.xml"/><Relationship Id="rId2" Type="http://x/notesSlide" Target="../notesSlides/notesSlide1.xml"/><Relationship Id="rId3" Type="http://x/chart" Target="../charts/chart1.xml"/></Relationships>"#;
    const LAYOUT: &str = r#"<p:sldLayout><p:sp><p:nvSpPr><p:cNvPr id="2" name="T"/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr></p:sp><p:sp><p:nvSpPr><p:cNvPr id="3" name="B"/><p:nvPr><p:ph idx="1"/></p:nvPr></p:nvSpPr><p:spPr><a:xfrm><a:off x="914400" y="1828800"/><a:ext cx="7315200" cy="1828800"/></a:xfrm></p:spPr></p:sp></p:sldLayout>"#;
    const MASTER: &str = r#"<p:sldMaster><p:sp><p:nvSpPr><p:cNvPr id="2" name="T"/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:spPr><a:xfrm><a:off x="914400" y="457200"/><a:ext cx="7315200" cy="914400"/></a:xfrm></p:spPr></p:sp><p:txStyles><p:titleStyle><a:lvl1pPr><a:defRPr sz="4000"/></a:lvl1pPr></p:titleStyle><p:bodyStyle><a:lvl1pPr><a:defRPr sz="2400"/></a:lvl1pPr><a:lvl2pPr><a:defRPr sz="2000"/></a:lvl2pPr></p:bodyStyle></p:txStyles></p:sldMaster>"#;

    fn holder(name: &str, holder: &str, paragraphs: &str) -> String {
        format!(r#"<p:sp><p:nvSpPr><p:cNvPr id="4" name="{name}"/><p:nvPr><p:ph {holder}/></p:nvPr></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/><a:lstStyle/>{paragraphs}</p:txBody></p:sp>"#)
    }

    /// A text box, its place in tenths of an inch.
    fn boxed(name: &str, [x, y, width, height]: [i32; 4], settings: &str, paragraphs: &str) -> String {
        let length = |tenths: i32| tenths * 91_440;
        format!(r#"<p:sp><p:nvSpPr><p:cNvPr id="5" name="{name}"/></p:nvSpPr><p:spPr><a:xfrm><a:off x="{}" y="{}"/><a:ext cx="{}" cy="{}"/></a:xfrm></p:spPr><p:txBody><a:bodyPr {settings}/>{paragraphs}</p:txBody></p:sp>"#, length(x), length(y), length(width), length(height))
    }

    fn words(text: &str) -> String {
        format!("<a:p><a:r><a:rPr/><a:t>{text}</a:t></a:r></a:p>")
    }

    fn read(first: &str, second: &str) -> Read {
        let slide = |inside: &str| format!(r#"<p:sld><p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id="1" name=""/></p:nvGrpSpPr><p:grpSpPr/>{inside}</p:spTree></p:cSld></p:sld>"#);
        let notes = format!(r#"<p:notes>{}{}</p:notes>"#, holder("N", r#"type="body" idx="1""#, &words("Say it slowly")), holder("S", r#"type="sldNum" idx="5""#, &words("1")));
        let chart = r#"<c:chartSpace><c:chart><c:title><a:t>Sales</a:t></c:title><c:plotArea><c:barChart><c:ser><c:tx><c:strRef><c:f>Sheet1!B1</c:f><c:strCache><c:pt idx="0"><c:v>2026</c:v></c:pt></c:strCache></c:strRef></c:tx><c:cat><c:strCache><c:pt idx="0"><c:v>Q1</c:v></c:pt><c:pt idx="1"><c:v>Q2</c:v></c:pt></c:strCache></c:cat><c:val><c:numCache><c:formatCode>0</c:formatCode><c:pt idx="0"><c:v>10</c:v></c:pt><c:pt idx="1"><c:v>12.5</c:v></c:pt></c:numCache></c:val></c:ser></c:barChart><c:valAx><c:title><a:t>yen</a:t></c:title></c:valAx></c:plotArea></c:chart></c:chartSpace>"#;
        // (the second slide of the file is shown first)
        let file = zip(&[("ppt/presentation.xml", r#"<p:presentation><p:sldIdLst><p:sldId id="257" r:id="rId8"/><p:sldId id="256" r:id="rId7"/></p:sldIdLst><p:sldSz cx="9144000" cy="6858000"/></p:presentation>"#), ("ppt/_rels/presentation.xml.rels", RELATIONS),
                         ("ppt/slides/slide2.xml", &slide(first)), ("ppt/slides/slide1.xml", &slide(second).replace("<p:sld>", "<p:sld show=\"0\">")), ("ppt/slides/_rels/slide2.xml.rels", OF_SLIDE),
                         ("ppt/slideLayouts/slideLayout1.xml", LAYOUT), ("ppt/slideLayouts/_rels/slideLayout1.xml.rels", r#"<Relationships><Relationship Id="rId1" Type="http://x/slideMaster" Target="../slideMasters/slideMaster1.xml"/></Relationships>"#),
                         ("ppt/slideMasters/slideMaster1.xml", MASTER), ("ppt/notesSlides/notesSlide1.xml", &notes), ("ppt/charts/chart1.xml", chart)]);
        text_of(&file, 1 << 20, &AtomicBool::new(false)).unwrap()
    }

    #[test]
    fn a_slide_reads_in_the_order_it_is_shown_with_its_tables_figures_and_notes() {
        let table = r#"<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id="6" name="Table"/></p:nvGraphicFramePr><p:xfrm><a:off x="914400" y="3840000"/><a:ext cx="1828800" cy="500000"/></p:xfrm><a:tbl><a:tblGrid><a:gridCol w="914400"/><a:gridCol w="914400"/></a:tblGrid><a:tr h="250000"><a:tc><a:txBody><a:p><a:r><a:t>品名</a:t></a:r></a:p></a:txBody></a:tc><a:tc><a:txBody><a:p><a:r><a:t>a &amp; b</a:t></a:r></a:p></a:txBody></a:tc></a:tr></a:tbl></p:graphicFrame>"#;
        let chart = r#"<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id="7" name="Chart"/></p:nvGraphicFramePr><p:xfrm><a:off x="4572000" y="3840000"/><a:ext cx="1828800" cy="1828800"/></p:xfrm><c:chart r:id="rId3"/></p:graphicFrame>"#;
        let picture = r#"<p:pic><p:nvPicPr><p:cNvPr id="8" name="Picture 1" descr="A dog"/></p:nvPicPr><p:blipFill><a:blip r:embed="rId9"/></p:blipFill></p:pic>"#;
        let body = format!("{}<a:p><a:pPr lvl=\"1\"/><a:r><a:t>under it</a:t></a:r></a:p>", words("First point"));
        let read = read(&[holder("Body", r#"idx="1""#, &body), holder("Title", r#"type="title""#, &words("売上")), table.into(), chart.into(), picture.into(), holder("Number", r#"type="sldNum" idx="12""#, &words("1"))].concat(), &boxed("Box", [10, 10, 50, 10], "", &words("left out of the show")));
        assert_eq!(read.text, "# Slide 1: 売上\nFirst point\n  under it\n| 品名 | a & b |\n[chart, bar] Sales\n|  | Q1 | Q2 |\n| 2026 | 10 | 12.5 |\n[picture] A dog\nNotes:\nSay it slowly\n# Slide 2 (hidden)\nleft out of the show\n");
        assert_eq!((read.slides, read.faults, read.cut), (2, 0, false));
    }

    #[test]
    fn what_looks_wrong_with_a_layout_is_said() {
        let faults = |inside: &str| read(inside, "").text.lines().filter(|line| line.starts_with("(layout")).map(str::to_string).collect::<Vec<_>>();
        // (24 points, as the master has it, in a box 2 inches tall, as the layout has it: 4 lines of 23 letters fit)
        assert!(faults(&holder("Body", r#"idx="1""#, &words(&"字".repeat(90)))).is_empty());
        let over = faults(&holder("Body", r#"idx="1""#, &words(&"字".repeat(180))));
        assert!(over.len() == 1 && over[0].contains("\"Body\" need about") && over[0].contains("run out of their box"), "{over:?}");
        assert_eq!(faults(&holder("Title", r#"type="title""#, "<a:p/>")), ["(layout: the placeholder \"Title\" is empty: fill it or take it away)"]);
        let two = |second: i32| faults(&[boxed("One", [10, 10, 40, 10], "", &words("Some words here")), boxed("Two", [10, second, 40, 10], "", &words("Other words"))].concat());
        assert_eq!(two(11), ["(layout: \"Two\" stands over \"One\")"]);
        assert!(two(21).is_empty() && two(15).is_empty(), "boxes may overlap where no words do");
        assert_eq!(faults(&boxed("Far", [80, 10, 40, 10], "", &words("a"))), ["(layout: \"Far\" goes past the edge of the slide by 2.0 in)"]);
        let line = |settings: &str| faults(&boxed("Line", [10, 10, 30, 5], settings, &words("One line that is far too long for a box of three inches")));
        assert!(line("")[0].contains("run out") && line("wrap=\"none\"").is_empty(), "one that does not wrap stays a line");
        assert!(line("vert=\"vert\"").is_empty(), "what is not worked out is not said");
    }

    #[test]
    fn a_group_sets_what_is_in_it() {
        let group = |inside: &str| format!(r#"<p:grpSp><p:nvGrpSpPr><p:cNvPr id="9" name="G"/></p:nvGrpSpPr><p:grpSpPr><a:xfrm><a:off x="914400" y="914400"/><a:ext cx="914400" cy="914400"/><a:chOff x="0" y="0"/><a:chExt cx="1828800" cy="1828800"/></a:xfrm></p:grpSpPr>{inside}</p:grpSp>"#);
        let found = shapes(&[group(&group(&boxed("In", [10, 10, 10, 10], "", ""))), boxed("After", [1, 2, 3, 4], "", "")].concat(), &AtomicBool::new(false)).unwrap();
        let area = |x: f64, y: f64, width: f64, height: f64| Some(Area { x: x * INCH, y: y * INCH, width: width * INCH, height: height * INCH });
        assert_eq!([found[0].area, found[1].area], [area(1.75, 1.75, 0.25, 0.25), area(0.1, 0.2, 0.3, 0.4)]);
    }

    #[test]
    fn what_is_no_presentation_is_refused_and_a_long_one_is_cut() {
        let cancel = AtomicBool::new(false);
        assert!(text_of(&zip(&[("a.txt", "x")]), 100, &cancel).is_err());
        let slide = format!("<p:sld>{}</p:sld>", boxed("a", [1, 1, 9, 9], "", &words("some words")).repeat(50));
        let file = zip(&[("ppt/presentation.xml", r#"<p:sldId id="256" r:id="rId8"/><p:sldId id="257" r:id="rId8"/>"#), ("ppt/_rels/presentation.xml.rels", RELATIONS), ("ppt/slides/slide2.xml", &slide)]);
        let read = text_of(&file, 100, &cancel).unwrap();
        assert!(read.cut && read.slides == 2 && !read.text.contains("Slide 2"));
        assert!(text_of(&file, 100, &AtomicBool::new(true)).is_err());
    }
}
