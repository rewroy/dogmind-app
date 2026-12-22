//! Word's and Excel's files from before 2007 (`.doc`, `.xls`), as text for `read_file`. Both are streams in a compound file, a small file system in one file: this
//! reads that, the text of a Word 97 to 2003 document by its table of pieces, and the cells of an Excel 5 to 2003 workbook by its records. A newer document that a
//! password locks is kept in a compound file too, and is told from these by what it holds.
//!
//! The file may be anyone's: every place it names is looked up and may not be there, a chain of sectors is followed no further than the file has sectors, and nothing
//! in it is run.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::office::{put_sheet, put_unread_sheet, Row, Shows, Styles};

pub(crate) const LOCKED: &str = "locked with a password";
/// The cells kept of a sheet.
const MOST_CELLS: usize = 1 << 20;

pub(crate) enum Read {
    /// Its text, whether that was cut, and whether it has pictures.
    Word { text: String, cut: bool, pictures: bool },
    /// Its text, and how many sheets it has.
    Excel { text: String, sheets: usize },
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at.checked_add(2)?)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

/// A compound file: its sectors, and the streams that lie at its top (an object put in a document has streams of the same names, further in).
struct Compound<'a> {
    bytes: &'a [u8],
    sector: usize,
    /// For each sector, the one after it in its stream.
    next: Vec<u32>,
    small_next: Vec<u32>,
    /// The stream that holds the small streams, 64 bytes at a time.
    small: Vec<u8>,
    small_below: u64,
    streams: Vec<(String, u32, u64)>,
}

impl<'a> Compound<'a> {
    fn open(bytes: &'a [u8]) -> Option<Compound<'a>> {
        let shift = u16_at(bytes, 30)?;
        if !matches!(shift, 9 | 12) {
            return None;
        }
        let sector = 1usize << shift;
        let mut file = Compound { bytes, sector, next: Vec::new(), small_next: Vec::new(), small: Vec::new(), small_below: u32_at(bytes, 56)?.into(), streams: Vec::new() };
        // Where the table of sectors lies: the first 109 of its places in the header, the rest in sectors that name the one after them.
        let most = bytes.len() / sector + 1;
        let mut places: Vec<u32> = (0..109).filter_map(|at| u32_at(bytes, 76 + at * 4)).collect();
        let mut more = u32_at(bytes, 68)?;
        for _ in 0..most {
            let Some(held) = file.sector_at(more) else { break };
            places.extend(held[..held.len() - 4].chunks_exact(4).map(|place| u32::from_le_bytes([place[0], place[1], place[2], place[3]])));
            more = u32_at(held, held.len() - 4)?;
        }
        for place in places.into_iter().filter(|place| *place < 0xFFFF_FFFA).take(most) {
            let Some(held) = file.sector_at(place) else { continue };
            file.next.extend(held.chunks_exact(4).map(|next| u32::from_le_bytes([next[0], next[1], next[2], next[3]])));
        }
        let small_next = file.chain(u32_at(bytes, 60)?, u64::MAX);
        file.small_next = small_next.chunks_exact(4).map(|next| u32::from_le_bytes([next[0], next[1], next[2], next[3]])).collect();
        let folder = file.chain(u32_at(bytes, 48)?, u64::MAX);
        let entry = |at: u32| folder.get((at as usize).checked_mul(128)?..)?.get(..128);
        let start = |entry: &[u8]| (u32_at(entry, 116).unwrap_or(u32::MAX), u64::from(u32_at(entry, 120).unwrap_or(0)));
        let root = entry(0)?;
        let (first, size) = start(root);
        file.small = file.chain(first, size);
        // (the entries of a folder are a tree, each naming the one to its left and to its right)
        let (mut look, mut seen) = (vec![u32_at(root, 76)?], std::collections::HashSet::new());
        while let Some(at) = look.pop() {
            let Some(found) = entry(at).filter(|_| seen.insert(at)) else { continue };
            look.extend([u32_at(found, 68)?, u32_at(found, 72)?]);
            if found[66] == 2 {
                let length = usize::from(u16_at(found, 64)?).saturating_sub(2).min(62);
                let (first, size) = start(found);
                file.streams.push((utf16(&found[..length]), first, size));
            }
        }
        Some(file)
    }

    fn sector_at(&self, number: u32) -> Option<&'a [u8]> {
        let from = (number as usize).checked_add(1)?.checked_mul(self.sector)?;
        self.bytes.get(from..from.checked_add(self.sector)?)
    }

    /// The sectors from `first` on, up to `size` bytes. A last sector the file was cut short in is left out.
    fn chain(&self, first: u32, size: u64) -> Vec<u8> {
        let (mut out, mut at) = (Vec::new(), first);
        for _ in 0..self.bytes.len() / self.sector + 1 {
            let Some(held) = self.sector_at(at).filter(|_| (out.len() as u64) < size) else { break };
            out.extend_from_slice(held);
            at = self.next.get(at as usize).copied().unwrap_or(u32::MAX);
        }
        out.truncate(size.min(usize::MAX as u64) as usize);
        out
    }

    fn has(&self, name: &str) -> bool {
        self.streams.iter().any(|(known, ..)| known.eq_ignore_ascii_case(name))
    }

    fn stream(&self, name: &str) -> Option<Vec<u8>> {
        let (_, first, size) = self.streams.iter().find(|(known, ..)| known.eq_ignore_ascii_case(name))?;
        if *size >= self.small_below {
            return Some(self.chain(*first, *size));
        }
        let (mut out, mut at) = (Vec::new(), *first);
        while (out.len() as u64) < *size {
            let from = (at as usize).checked_mul(64)?;
            let Some(held) = self.small.get(from..(from + 64).min(self.small.len())).filter(|held| !held.is_empty()) else { break };
            out.extend_from_slice(held);
            at = self.small_next.get(at as usize).copied().unwrap_or(u32::MAX);
        }
        out.truncate(*size as usize);
        Some(out)
    }
}

fn utf16(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes.chunks_exact(2).map(|unit| u16::from_le_bytes([unit[0], unit[1]])).collect();
    String::from_utf16_lossy(&units)
}

/// The text of a compound file that holds a document. An error of [`LOCKED`] alone is one that a password locks.
pub(crate) fn text_of(bytes: &[u8], most: usize, cancel: &AtomicBool) -> Result<Read, String> {
    let file = Compound::open(bytes).ok_or("it is damaged: its table of contents could not be read")?;
    if file.has("EncryptedPackage") {
        return Err(LOCKED.into());
    }
    if let Some(document) = file.stream("WordDocument") {
        return word(&file, &document, most, cancel);
    }
    if let Some(book) = file.stream("Workbook").or_else(|| file.stream("Book")) {
        return excel(&book, most, cancel);
    }
    Err("it holds neither a Word document nor an Excel workbook".into())
}

/// What a paragraph's own settings say, from the place in the file where it begins to where it ends.
struct Settings {
    from: u32,
    to: u32,
    heading: Option<usize>,
    in_table: bool,
    row_end: bool,
}

/// The changes a run of property codes makes: each one's code and its value.
fn changes(mut codes: &[u8], mut each: impl FnMut(u16, &[u8])) {
    while let Some(code) = u16_at(codes, 0) {
        let rest = &codes[2..];
        let (skip, size) = match code >> 13 {
            0 | 1 => (0, 1),
            2 | 4 | 5 => (0, 2),
            3 => (0, 4),
            7 => (0, 3),
            // (its size comes first, in one byte, but for a table's shape, in two and one too many)
            _ if code == 0xD608 => (2, usize::from(u16_at(rest, 0).unwrap_or(1)).saturating_sub(1)),
            _ => (1, usize::from(rest.first().copied().unwrap_or(0))),
        };
        let Some(value) = rest.get(skip..skip + size) else { return };
        each(code, value);
        codes = &rest[skip + size..];
    }
}

/// The runs of a table of settings: each run's place in the file, and what is said of it. (The table names pages of 512 bytes; a page has the runs' places, and then an
/// entry of `width` bytes for each, whose first byte says where in the page its settings are, in words.)
fn runs(document: &[u8], table: &[u8], width: usize, mut each: impl FnMut(u32, u32, &[u8])) {
    let count = table.len().saturating_sub(4) / 8;
    for at in 0..count {
        let Some(page) = u32_at(table, (count + 1) * 4 + at * 4).map(|page| (page & 0x3F_FFFF) as usize * 512).and_then(|from| document.get(from..from + 512)) else { continue };
        let held = usize::from(page[511]);
        for run in 0..held {
            let (Some(from), Some(to), Some(&place)) = (u32_at(page, run * 4), u32_at(page, run * 4 + 4), page.get((held + 1) * 4 + run * width)) else { break };
            each(from, to, if place == 0 { &[] } else { page.get(usize::from(place) * 2..511).unwrap_or(&[]) });
        }
    }
}

fn word(file: &Compound, document: &[u8], most: usize, cancel: &AtomicBool) -> Result<Read, String> {
    const DAMAGED: &str = "it is damaged: its text could not be found";
    let flags = u16_at(document, 10).ok_or(DAMAGED)?;
    if u16_at(document, 0) != Some(0xA5EC) || u16_at(document, 2).is_none_or(|version| version < 0xC0) {
        return Err("it is from before Word 97, and that form is not read here: ask the user to save it as .docx".into());
    }
    if flags & 0x0100 != 0 {
        return Err(LOCKED.into());
    }
    let table = file.stream(if flags & 0x0200 != 0 { "1Table" } else { "0Table" }).ok_or(DAMAGED)?;
    // (a part of the table stream, by where the document's head names its place and its size)
    let part = |at: usize| -> &[u8] {
        let (Some(from), Some(size)) = (u32_at(document, at), u32_at(document, at + 4)) else { return &[] };
        table.get(from as usize..(from as usize).saturating_add(size as usize)).unwrap_or(&[])
    };

    let mut paragraphs: Vec<Settings> = Vec::new();
    runs(document, part(0x102), 13, |from, to, held| {
        let settings = match held {
            [0, words, ..] => held.get(2..2 + usize::from(*words) * 2),
            [words, ..] => held.get(1..usize::from(*words) * 2),
            [] => None,
        }.unwrap_or(&[]);
        // (styles 1 to 9 are the headings, in every language)
        let style = u16_at(settings, 0).unwrap_or(0);
        let mut found = Settings { from, to, heading: (1..=9).contains(&style).then_some(usize::from(style)), in_table: false, row_end: false };
        changes(settings.get(2..).unwrap_or(&[]), |code, value| match code {
            0x2416 => found.in_table = value[0] != 0,
            0x2417 => found.row_end = value[0] != 0,
            0x2640 => found.heading = (value[0] < 9).then_some(usize::from(value[0]) + 1),
            _ => {}
        });
        paragraphs.push(found);
    });
    paragraphs.sort_by_key(|settings| settings.from);
    let settings_at = |place: u32| paragraphs[..paragraphs.partition_point(|settings| settings.from <= place)].last().filter(|settings| place < settings.to);

    // What is not seen: hidden words, and those a tracked change took out.
    let mut unseen: Vec<(u32, u32)> = Vec::new();
    runs(document, part(0xFA), 1, |from, to, held| {
        let settings = held.split_first().and_then(|(&size, rest)| rest.get(..usize::from(size))).unwrap_or(&[]);
        changes(settings, |code, value| if matches!(code, 0x083C | 0x0800) && matches!(value[0], 1 | 0x81) { unseen.push((from, to)) });
    });
    unseen.sort_unstable();
    let is_unseen = |place: u32| unseen[..unseen.partition_point(|(from, _)| *from <= place)].last().is_some_and(|(_, to)| place < *to);

    // The table of pieces, after what may come before it.
    let mut pieces = part(0x1A2);
    while let [1, rest @ ..] = pieces {
        pieces = rest.get(2 + usize::from(u16_at(rest, 0).unwrap_or(0))..).unwrap_or(&[]);
    }
    let pieces = match pieces { [2, rest @ ..] => rest.get(4..).unwrap_or(&[]), _ => &[] };
    let count = pieces.len().saturating_sub(4) / 12;
    if count == 0 {
        return Err(DAMAGED.into());
    }
    // Each letter, and its place in the file. (No more of them than the file has bytes, whatever the pieces say.)
    let mut letters: Vec<(u16, u32)> = Vec::new();
    for at in 0..count {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let (Some(from), Some(to), Some(place)) = (u32_at(pieces, at * 4), u32_at(pieces, at * 4 + 4), u32_at(pieces, (count + 1) * 4 + at * 8 + 2)) else { break };
        let (length, narrow, place) = (to.saturating_sub(from) as usize, place & 0x4000_0000 != 0, place & 0x3FFF_FFFF);
        if letters.len() + length > document.len() {
            return Err(DAMAGED.into());
        }
        if narrow {
            let begins = place / 2;
            let held = document.get(begins as usize..begins as usize + length).ok_or(DAMAGED)?;
            letters.extend(held.iter().zip(begins..).map(|(&byte, place)| (of_1252(byte), place)));
        } else {
            let held = document.get(place as usize..place as usize + length * 2).ok_or(DAMAGED)?;
            letters.extend(held.chunks_exact(2).zip(0u32..).map(|(unit, at)| (u16::from_le_bytes([unit[0], unit[1]]), place + at * 2)));
        }
    }

    // The text, and after it the notes, the headers, the comments and the text boxes, each of the length the head says.
    let mut read = (String::new(), false, false);
    let mut from = 0usize;
    for (at, title) in [(0x4C, Some("")), (0x50, Some("Footnotes")), (0x54, None), (0x58, None), (0x5C, Some("Comments")), (0x60, Some("Endnotes")), (0x64, Some("Text boxes"))] {
        let to = from.saturating_add(u32_at(document, at).unwrap_or(0) as usize).min(letters.len());
        if let Some(title) = title.filter(|_| to > from && !read.1) {
            let before = read.0.len();
            if !title.is_empty() {
                read.0.push_str(&format!("# {title}\n"));
            }
            let heading = read.0.len();
            put_letters(&letters[from..to], &settings_at, &is_unseen, most, &mut read);
            if read.0.len() == heading {
                read.0.truncate(before);
            }
        }
        from = to;
    }
    Ok(Read::Word { text: read.0, cut: read.1, pictures: read.2 })
}

/// A letter of Windows' Western code page, in which Word keeps a piece that has no others.
fn of_1252(byte: u8) -> u16 {
    const HIGH: [u16; 32] = [0x20AC, 0x81, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0x8D, 0x017D, 0x8F,
        0x90, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x9D, 0x017E, 0x0178];
    if (0x80..0xA0).contains(&byte) { HIGH[usize::from(byte) - 0x80] } else { byte.into() }
}

/// Puts a part of the document's letters into `read` (its text, whether it was cut, whether it has pictures): a line for each paragraph, and for each row of a table.
fn put_letters<'s>(letters: &[(u16, u32)], settings_at: &impl Fn(u32) -> Option<&'s Settings>, is_unseen: &impl Fn(u32) -> bool, most: usize, read: &mut (String, bool, bool)) {
    let (mut line, mut cells, mut codes): (Vec<u16>, Vec<String>, Vec<bool>) = (Vec::new(), Vec::new(), Vec::new());
    let words = |line: &mut Vec<u16>| String::from_utf16_lossy(&std::mem::take(line)).trim().to_string();
    for &(letter, place) in letters {
        if read.0.len() >= most {
            read.1 = true;
            return;
        }
        match letter {
            // A field: what makes it (its code), then what it shows.
            0x13 => codes.push(true),
            0x14 => if let Some(code) = codes.last_mut() { *code = false },
            0x15 => {
                codes.pop();
            }
            7 => {
                if settings_at(place).is_some_and(|settings| settings.row_end) {
                    if cells.iter().any(|cell| !cell.is_empty()) {
                        read.0.push_str(&format!("| {} |\n", cells.join(" | ")));
                    }
                    cells.clear();
                    line.clear();
                } else {
                    cells.push(words(&mut line).replace(['\n', '\t'], " "));
                }
            }
            0x0D | 0x0C => {
                let settings = settings_at(place);
                if settings.is_some_and(|settings| settings.in_table) {
                    line.push(b' '.into());
                    continue;
                }
                let words = words(&mut line);
                if !words.is_empty() {
                    if let Some(depth) = settings.and_then(|settings| settings.heading) {
                        read.0.push_str(&"#".repeat(depth.min(6)));
                        read.0.push(' ');
                    }
                    read.0.push_str(&words);
                    read.0.push('\n');
                }
            }
            _ if codes.contains(&true) || is_unseen(place) => {}
            0x01 | 0x08 => read.2 = true,
            0x0B | 0x0E => line.push(b'\n'.into()),
            0x1E => line.push(b'-'.into()),
            // (a mark where a note is, a hyphen shown only at a line's end, and the like)
            _ if letter < 0x20 && letter != 9 => {}
            _ => line.push(letter),
        }
    }
    // (text cut off before its last mark is still text)
    cells.push(words(&mut line));
    let rest = cells.join(" | ");
    if cells.iter().any(|cell| !cell.is_empty()) {
        read.0.push_str(&rest);
        read.0.push('\n');
    }
}

/// The records of a workbook from a place in it: each one's kind and what it holds.
struct Records<'a> {
    book: &'a [u8],
    at: usize,
}

impl<'a> Iterator for Records<'a> {
    type Item = (u16, &'a [u8]);

    fn next(&mut self) -> Option<(u16, &'a [u8])> {
        let (kind, size) = (u16_at(self.book, self.at)?, usize::from(u16_at(self.book, self.at + 2)?));
        let held = self.book.get(self.at + 4..self.at + 4 + size)?;
        self.at += 4 + size;
        Some((kind, held))
    }
}

/// Bytes that go on from one record into the ones that continue it.
struct Pieces<'a> {
    pieces: Vec<&'a [u8]>,
    piece: usize,
    at: usize,
}

impl<'a> Pieces<'a> {
    fn new(pieces: Vec<&'a [u8]>) -> Pieces<'a> {
        Pieces { pieces, piece: 0, at: 0 }
    }

    fn byte(&mut self) -> Option<u8> {
        while self.at >= self.pieces.get(self.piece)?.len() {
            (self.piece, self.at) = (self.piece + 1, 0);
        }
        self.at += 1;
        Some(self.pieces[self.piece][self.at - 1])
    }

    fn number(&mut self, bytes: u32) -> Option<u32> {
        (0..bytes).try_fold(0, |number, at| Some(number | u32::from(self.byte()?) << (8 * at)))
    }

    fn skip(&mut self, mut bytes: usize) -> Option<()> {
        while bytes > 0 {
            let left = self.pieces.get(self.piece)?.len() - self.at;
            if left > bytes {
                self.at += bytes;
                return Some(());
            }
            bytes -= left;
            (self.piece, self.at) = (self.piece + 1, 0);
        }
        Some(())
    }

    /// Letters of one byte or two each. Where they go on in another record, that begins with a byte that says which they are from there.
    fn letters(&mut self, count: usize, mut wide: bool) -> Option<String> {
        let mut units = Vec::with_capacity(count.min(1 << 16));
        while units.len() < count {
            if self.at >= self.pieces.get(self.piece)?.len() {
                (self.piece, self.at) = (self.piece + 1, 0);
                wide = self.byte()? & 1 != 0;
                continue;
            }
            units.push(self.number(if wide { 2 } else { 1 })? as u16);
        }
        Some(String::from_utf16_lossy(&units))
    }

    /// A string as Excel 97 writes it after its length: how its letters are kept, what else comes with it, the letters, and that.
    fn string(&mut self, count: usize) -> Option<String> {
        let flags = self.byte()?;
        let marks = if flags & 8 != 0 { self.number(2)? as usize * 4 } else { 0 };
        let reading = if flags & 4 != 0 { self.number(4)? as usize } else { 0 };
        let words = self.letters(count, flags & 1 != 0)?;
        self.skip(marks + reading);
        Some(words)
    }
}

/// How a workbook keeps its words: as Excel 97 and later do, or in a code page, one byte or two a letter.
#[derive(Clone, Copy)]
struct Words {
    newer: bool,
    page: u32,
}

impl Words {
    /// The string at the start of `held`, whose length is said in `size` bytes.
    fn of(self, held: Vec<&[u8]>, size: u32) -> Option<String> {
        let mut pieces = Pieces::new(held);
        let count = pieces.number(size)? as usize;
        if self.newer {
            return pieces.string(count);
        }
        let bytes: Vec<u8> = (0..count).map_while(|_| pieces.byte()).collect();
        Some(crate::web::from_code_page(&bytes, self.page).unwrap_or_else(|| String::from_utf8_lossy(&bytes).into_owned()))
    }
}

/// A number kept in four bytes: thirty bits of it, whether they are a whole one, and whether it is a hundred times what is meant.
fn short_number(kept: u32) -> f64 {
    let number = if kept & 2 != 0 { f64::from(kept as i32 >> 2) } else { f64::from_bits(u64::from(kept & !3) << 32) };
    if kept & 1 != 0 { number / 100.0 } else { number }
}

fn error_name(code: u8) -> &'static str {
    match code {
        0x00 => "#NULL!",
        0x07 => "#DIV/0!",
        0x0F => "#VALUE!",
        0x17 => "#REF!",
        0x1D => "#NAME?",
        0x24 => "#NUM!",
        _ => "#N/A",
    }
}

fn excel(book: &[u8], most: usize, cancel: &AtomicBool) -> Result<Read, String> {
    const BEGIN: u16 = 0x0809;
    const END: u16 = 0x000A;
    const CONTINUES: u16 = 0x003C;
    let mut records = Records { book, at: 0 };
    let version = records.next().filter(|(kind, _)| *kind == BEGIN).and_then(|(_, held)| u16_at(held, 0));
    let mut words = match version {
        Some(0x0600) => Words { newer: true, page: 1252 },
        Some(0x0500) => Words { newer: false, page: 1252 },
        _ => return Err("it is from before Excel 5, or damaged: ask the user to save it as .xlsx".into()),
    };
    let (mut strings, mut codes, mut formats, mut from_1904, mut sheets) = (Vec::new(), std::collections::HashMap::new(), Vec::new(), false, Vec::new());
    while let Some((kind, held)) = records.next() {
        match kind {
            END => break,
            0x002F => return Err(LOCKED.into()),
            0x0042 => words.page = match u16_at(held, 0).unwrap_or(1252) { 0x8001 | 1200 => 1252, 0x8000 => 10000, page => page.into() },
            0x0022 => from_1904 = u16_at(held, 0) == Some(1),
            0x041E if held.len() > 2 => {
                if let (Some(id), Some(code)) = (u16_at(held, 0), words.of(vec![&held[2..]], if words.newer { 2 } else { 1 })) {
                    codes.insert(id, Shows::of(&code));
                }
            }
            0x00E0 => formats.push(u16_at(held, 2).unwrap_or(0)),
            0x0085 if held.len() > 6 => {
                let name = if words.newer { Pieces::new(vec![&held[7..]]).string(held[6].into()) } else { words.of(vec![&held[6..]], 1) };
                sheets.push((name.unwrap_or_default(), held[4] & 3 != 0, held[5] == 0, u32_at(held, 0).unwrap_or(u32::MAX) as usize));
            }
            0x00FC if held.len() > 8 => {
                let mut pieces = vec![&held[8..]];
                while u16_at(book, records.at) == Some(CONTINUES) {
                    pieces.extend(records.next().map(|(_, held)| held));
                }
                let mut pieces = Pieces::new(pieces);
                while let Some(string) = pieces.number(2).and_then(|count| pieces.string(count as usize)) {
                    strings.push(string);
                }
            }
            _ => {}
        }
    }
    let shows = formats.iter().map(|id| codes.get(id).copied().unwrap_or_else(|| Shows::built_in((*id).into()))).collect();
    let styles = Styles::from_parts(shows, from_1904);

    let mut out = String::new();
    for (at, (name, hidden, cells, place)) in sheets.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        if !cells {
            put_unread_sheet(&mut out, at + 1, name, *hidden, "no cells: a chart or a macro");
            continue;
        }
        if out.len() >= most {
            put_unread_sheet(&mut out, at + 1, name, *hidden, "not read: the workbook is too large to be read whole");
            continue;
        }
        let (rows, left_out) = sheet_cells(Records { book, at: *place }, words, &strings, &styles, most - out.len());
        put_sheet(&mut out, at + 1, name, *hidden, rows, left_out);
    }
    Ok(Read::Excel { text: out, sheets: sheets.len() })
}

/// A sheet's rows that hold something, by their numbers, and how many more there are past what is kept.
fn sheet_cells(mut records: Records, words: Words, strings: &[String], styles: &Styles, most: usize) -> (Vec<Row>, usize) {
    let mut kept: BTreeMap<usize, BTreeMap<usize, String>> = BTreeMap::new();
    let (mut depth, mut held_bytes, mut cells, mut left_out, mut waits) = (0usize, 0usize, 0usize, std::collections::BTreeSet::new(), None);
    let number = |number: f64, style: u16| styles.shown(&number.to_string(), style.into());
    while let Some((kind, held)) = records.next() {
        match kind {
            0x0809 => depth += 1,
            0x000A => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        // (a chart on the sheet is a part of its own inside it, with cells of its own)
        if depth != 1 {
            continue;
        }
        // The words a formula came to are in a record after it.
        if kind == 0x0207 {
            if let Some((row, column)) = waits.take() {
                let mut pieces = vec![held];
                while u16_at(records.book, records.at) == Some(0x003C) {
                    pieces.extend(records.next().map(|(_, held)| held));
                }
                let said = words.of(pieces, 2).unwrap_or_default();
                held_bytes += said.len();
                kept.entry(row).or_default().insert(column, said);
            }
            continue;
        }
        let (Some(row), Some(column), style) = (u16_at(held, 0), u16_at(held, 2), u16_at(held, 4).unwrap_or(0)) else { continue };
        let (row, column) = (usize::from(row), usize::from(column));
        let double = |at: usize| held.get(at..at + 8).map(|kept| f64::from_le_bytes(kept.try_into().unwrap_or_default()));
        let found: Vec<(usize, String)> = match kind {
            0x00FD => u32_at(held, 6).and_then(|at| strings.get(at as usize)).map(|words| (column, words.clone())).into_iter().collect(),
            0x0204 | 0x00D6 if held.len() > 6 => words.of(vec![&held[6..]], 2).map(|words| (column, words)).into_iter().collect(),
            0x0203 => double(6).map(|value| (column, number(value, style))).into_iter().collect(),
            0x027E => u32_at(held, 6).map(|kept| (column, number(short_number(kept), style))).into_iter().collect(),
            0x00BD => held[4..].chunks_exact(6).enumerate().filter_map(|(at, one)| Some((column + at, number(short_number(u32_at(one, 2)?), u16_at(one, 0)?)))).collect(),
            0x0205 if held.len() > 7 => vec![(column, if held[7] != 0 { error_name(held[6]).to_string() } else { if held[6] != 0 { "TRUE" } else { "FALSE" }.to_string() })],
            0x0006 if held.len() >= 14 => {
                if held[12..14] == [0xFF, 0xFF] {
                    match held[6] {
                        0 => {
                            waits = Some((row, column));
                            Vec::new()
                        }
                        1 => vec![(column, if held[8] != 0 { "TRUE" } else { "FALSE" }.to_string())],
                        2 => vec![(column, error_name(held[8]).to_string())],
                        _ => Vec::new(),
                    }
                } else {
                    double(6).map(|value| (column, number(value, style))).into_iter().collect()
                }
            }
            _ => continue,
        };
        if (held_bytes >= most || cells >= MOST_CELLS) && !kept.contains_key(&(row + 1)) {
            left_out.insert(row);
            waits = None;
            continue;
        }
        waits = waits.map(|_| (row + 1, column));
        for (column, words) in found.into_iter().filter(|(_, words)| !words.is_empty()) {
            // (the empty cells before it are shown too)
            cells += 1 + column / 64;
            held_bytes += words.len() + column;
            kept.entry(row + 1).or_default().insert(column, words);
        }
    }
    let rows = kept.into_iter().filter_map(|(row, cells)| {
        let mut line = vec![String::new(); cells.keys().next_back()? + 1];
        cells.into_iter().for_each(|(column, words)| line[column] = words);
        Some((row, line))
    }).collect();
    (rows, left_out.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A compound file of these streams: those under 4096 bytes among the small ones, as Office keeps them.
    fn compound(streams: &[(&str, Vec<u8>)]) -> Vec<u8> {
        const END: u32 = 0xFFFF_FFFE;
        let (mut sectors, mut next): (Vec<u8>, Vec<u32>) = (Vec::new(), Vec::new());
        let mut put = |bytes: &[u8]| -> u32 {
            let (first, count) = (next.len() as u32, bytes.len().div_ceil(512).max(1));
            sectors.extend_from_slice(bytes);
            sectors.resize((first as usize + count) * 512, 0);
            next.extend((1..=count as u32).map(|at| if at == count as u32 { END } else { first + at }));
            first
        };
        let (mut small, mut small_next): (Vec<u8>, Vec<u32>) = (Vec::new(), Vec::new());
        let mut folder: Vec<u8> = Vec::new();
        let mut entry = |name: &str, kind: u8, right: u32, child: u32, first: u32, size: u32| {
            let mut held = [0u8; 128];
            let units: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
            held[..units.len()].copy_from_slice(&units);
            held[64..66].copy_from_slice(&(units.len() as u16 + 2).to_le_bytes());
            held[66] = kind;
            for (at, value) in [(68, u32::MAX), (72, right), (76, child), (116, first), (120, size)] {
                held[at..at + 4].copy_from_slice(&value.to_le_bytes());
            }
            folder.extend_from_slice(&held);
        };
        let mut placed = Vec::new();
        for (_, bytes) in streams {
            placed.push(if bytes.len() >= 4096 { put(bytes) } else {
                let (first, count) = (small_next.len() as u32, bytes.len().div_ceil(64).max(1) as u32);
                small.extend_from_slice(bytes);
                small.resize((first + count) as usize * 64, 0);
                small_next.extend((1..=count).map(|at| if at == count { END } else { first + at }));
                first
            });
        }
        let root = put(&small);
        entry("Root Entry", 5, u32::MAX, 1, root, small.len() as u32);
        for (at, ((name, bytes), first)) in streams.iter().zip(placed).enumerate() {
            entry(name, 2, if at + 1 < streams.len() { at as u32 + 2 } else { u32::MAX }, u32::MAX, first, bytes.len() as u32);
        }
        let folder = put(&folder);
        let small_table = put(&small_next.iter().flat_map(|next| next.to_le_bytes()).collect::<Vec<_>>());
        let table = next.len() as u32;
        next.push(0xFFFF_FFFD);
        assert!(next.len() <= 128, "one sector of table is enough for a test");
        next.resize(128, u32::MAX);
        let mut file = vec![0u8; 512];
        file[..8].copy_from_slice(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]);
        file[30] = 9;
        for (at, value) in [(48, folder), (56, 4096), (60, small_table), (68, END), (76, table)] {
            file[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        file[80..512].fill(0xFF);
        file.extend(sectors);
        file.extend(next.iter().flat_map(|next| next.to_le_bytes()));
        file
    }

    fn read(bytes: &[u8]) -> Result<Read, String> {
        text_of(bytes, 1 << 20, &AtomicBool::new(false))
    }

    /// A Word document of paragraphs, each with its mark, the style it has, and what else its settings say; `hidden` is not seen; `notes` are its footnotes.
    fn doc(paragraphs: &[(&str, u16, &[u8])], hidden: &str, notes: &str, flags: u16) -> Vec<u8> {
        let mut document = vec![0u8; 0x800];
        let main: String = paragraphs.iter().map(|(words, ..)| *words).collect();
        let units: Vec<u16> = main.encode_utf16().chain(notes.encode_utf16()).collect();
        document.extend(units.iter().flat_map(|unit| unit.to_le_bytes()));
        document.resize(0x1000, 0);
        let place = |at: usize| 0x800 + at as u32 * 2;
        // The paragraphs' settings, on one page.
        let mut page = [0u8; 512];
        let (mut at, mut end, count) = (0, 510, paragraphs.len());
        for (index, (words, style, more)) in paragraphs.iter().enumerate() {
            page[index * 4..index * 4 + 4].copy_from_slice(&place(at).to_le_bytes());
            at += words.encode_utf16().count();
            let mut held = style.to_le_bytes().to_vec();
            held.extend_from_slice(more);
            if held.len() % 2 == 0 {
                held.push(0);
            }
            end = (end - held.len() - 1) / 2 * 2;
            page[end] = (held.len() as u8).div_ceil(2);
            page[end + 1..end + 1 + held.len()].copy_from_slice(&held);
            page[(count + 1) * 4 + index * 13] = (end / 2) as u8;
        }
        page[count * 4..count * 4 + 4].copy_from_slice(&place(at).to_le_bytes());
        page[511] = count as u8;
        document.extend_from_slice(&page);
        // What is hidden, on another.
        let from = main.find(hidden).filter(|_| !hidden.is_empty()).map_or(0, |at| main[..at].encode_utf16().count());
        let mut page = [0u8; 512];
        for (slot, value) in [place(from), place(from + hidden.encode_utf16().count())].iter().enumerate() {
            page[slot * 4..slot * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        page[8] = 100;
        page[200..204].copy_from_slice(&[3, 0x3C, 0x08, 1]);
        page[511] = 1;
        document.extend_from_slice(&page);

        let mut table = Vec::new();
        let mut name = |document: &mut Vec<u8>, at: usize, held: Vec<u8>| {
            document[at..at + 4].copy_from_slice(&(table.len() as u32).to_le_bytes());
            document[at + 4..at + 8].copy_from_slice(&(held.len() as u32).to_le_bytes());
            table.extend(held);
        };
        let numbers = |numbers: &[u32]| numbers.iter().flat_map(|number| number.to_le_bytes()).collect::<Vec<u8>>();
        name(&mut document, 0x102, numbers(&[place(0), place(units.len()), 0x1000 / 512]));
        name(&mut document, 0xFA, numbers(&[place(0), place(units.len()), 0x1200 / 512]));
        let mut pieces = vec![2u8, 16, 0, 0, 0];
        pieces.extend(numbers(&[0, units.len() as u32]));
        pieces.extend([0, 0]);
        pieces.extend(0x800u32.to_le_bytes());
        pieces.extend([0, 0]);
        name(&mut document, 0x1A2, pieces);
        for (at, value) in [(0, 0xA5ECu16), (2, 0x00C1), (10, 0x0200 | flags)] {
            document[at..at + 2].copy_from_slice(&value.to_le_bytes());
        }
        document[0x4C..0x50].copy_from_slice(&(main.encode_utf16().count() as u32).to_le_bytes());
        document[0x50..0x54].copy_from_slice(&(notes.encode_utf16().count() as u32).to_le_bytes());
        compound(&[("WordDocument", document), ("1Table", table)])
    }

    #[test]
    fn a_word_document_from_before_2007_is_read() {
        const CELL: &[u8] = &[0x16, 0x24, 1];
        const ROW: &[u8] = &[0x16, 0x24, 1, 0x17, 0x24, 1];
        let bytes = doc(&[
            ("見積書\r", 1, &[]),
            ("品目は\u{13} HYPERLINK \"x\" \u{14}こちら\u{15}です。社外秘ここまで\r", 0, &[]),
            ("品名\u{7}", 0, CELL), ("金額\u{7}", 0, CELL), ("\u{7}", 0, ROW),
            ("机\u{7}", 0, CELL), ("12,000\r円\u{7}", 0, CELL), ("\u{7}", 0, ROW),
            ("以上\r", 0, &[]),
        ], "社外秘", "\u{2}税別\r", 0);
        let Ok(Read::Word { text, cut, pictures }) = read(&bytes) else { panic!("not read") };
        assert_eq!(text, "# 見積書\n品目はこちらです。ここまで\n| 品名 | 金額 |\n| 机 | 12,000 円 |\n以上\n# Footnotes\n税別\n");
        assert!(!cut && !pictures);
        assert_eq!(read(&doc(&[("a\r", 0, &[])], "", "", 0x0100)).err().as_deref(), Some(LOCKED));
    }

    fn record(kind: u16, held: &[u8]) -> Vec<u8> {
        [&kind.to_le_bytes()[..], &(held.len() as u16).to_le_bytes(), held].concat()
    }

    /// A workbook of one sheet: what comes before the sheet's name, the name as it is kept, and the sheet's cells.
    fn book(version: u16, globals: &[Vec<u8>], name: &[u8], cells: &[Vec<u8>]) -> Vec<u8> {
        let begin = |kind: u16| record(0x0809, &[version.to_le_bytes(), kind.to_le_bytes(), [0, 0], [0, 0]].concat());
        let mut out = begin(5);
        globals.iter().for_each(|globals| out.extend(globals));
        let place = (out.len() + 4 + 6 + name.len() + 4) as u32;
        out.extend(record(0x0085, &[&place.to_le_bytes()[..], &[0, 0], name].concat()));
        out.extend(record(0x000A, &[]));
        out.extend(begin(0x10));
        cells.iter().for_each(|cells| out.extend(cells));
        out.extend(record(0x000A, &[]));
        out.resize(out.len().max(5000), 0);
        out
    }

    fn cell(row: u16, column: u16, style: u16, held: &[u8]) -> Vec<u8> {
        [&row.to_le_bytes()[..], &column.to_le_bytes(), &style.to_le_bytes(), held].concat()
    }

    fn wide(words: &str) -> Vec<u8> {
        words.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    #[test]
    fn a_workbook_from_before_2007_is_read() {
        // Three strings, the second of which goes on in the next record, in letters of one byte from there.
        let strings = [record(0x00FC, &[&[3, 0, 0, 0, 3, 0, 0, 0][..], &[2, 0, 1], &wide("品名"), &[5, 0, 1], &wide("机A")].concat()), record(0x003C, &[&[0u8][..], b"BCD", &[2, 0, 0], b"ok"].concat())];
        let mut globals = vec![record(0x00E0, &[0; 20]), record(0x00E0, &[&[0, 0, 14, 0][..], &[0; 16]].concat())];
        globals.extend(strings);
        let formula = |result: [u8; 8]| [&result[..], &[0; 8]].concat();
        let bytes = compound(&[("Workbook", book(0x0600, &globals, &[&[2, 1][..], &wide("見積")].concat(), &[
            record(0x00FD, &cell(0, 0, 0, &0u32.to_le_bytes())),
            record(0x00FD, &cell(0, 1, 0, &1u32.to_le_bytes())),
            record(0x0203, &cell(2, 0, 1, &45_000f64.to_le_bytes())),
            // (12.5 kept as a hundred times it, a whole number; and two in one record)
            record(0x027E, &cell(2, 1, 0, &(1250u32 << 2 | 3).to_le_bytes())),
            record(0x00BD, &[&3u16.to_le_bytes()[..], &0u16.to_le_bytes(), &[0, 0], &(7u32 << 2 | 2).to_le_bytes(), &[0, 0], &(8u32 << 2 | 2).to_le_bytes(), &1u16.to_le_bytes()].concat()),
            record(0x0006, &cell(4, 0, 0, &formula([0, 0, 0, 0, 0, 0, 0xFF, 0xFF]))),
            record(0x0207, &[&[2, 0, 1][..], &wide("合計")].concat()),
            record(0x0006, &cell(4, 1, 0, &formula([2, 0, 7, 0, 0, 0, 0xFF, 0xFF]))),
            record(0x0205, &cell(4, 2, 0, &[1, 0])),
            // (a chart on the sheet has records of its own)
            record(0x0809, &[0, 6, 0x20, 0, 0, 0, 0, 0]), record(0x0203, &cell(9, 9, 0, &1f64.to_le_bytes())), record(0x000A, &[]),
        ]))]);
        let Ok(Read::Excel { text, sheets }) = read(&bytes) else { panic!("not read") };
        assert_eq!(text, "# Sheet 1: 見積 (4 rows)\nrow\tA\tB\tC\n1\t品名\t机ABCD\n3\t2023-03-15\t12.5\n4\t7\t8\n5\t合計\t#DIV/0!\tTRUE\n");
        assert_eq!(sheets, 1);
        let locked = compound(&[("Workbook", book(0x0600, &[record(0x002F, &[0; 6])], &[1, 0, b'a'], &[]))]);
        assert_eq!(read(&locked).err().as_deref(), Some(LOCKED));
    }

    #[cfg(windows)]
    #[test]
    fn a_workbook_of_excel_5_is_read_in_its_code_page() {
        let name = [0x8C, 0xA9, 0x90, 0xCF]; // 見積 in Shift_JIS
        let bytes = compound(&[("Book", book(0x0500, &[record(0x0042, &932u16.to_le_bytes())], &[&[4][..], &name].concat(), &[record(0x0204, &cell(0, 0, 0, &[&[4, 0][..], &name].concat()))]))]);
        let Ok(Read::Excel { text, .. }) = read(&bytes) else { panic!("not read") };
        assert_eq!(text, "# Sheet 1: 見積 (1 rows)\nrow\tA\n1\t見積\n");
    }

    #[test]
    fn a_damaged_or_a_newer_locked_file_is_refused_and_nothing_goes_wrong() {
        assert_eq!(read(&compound(&[("EncryptedPackage", vec![0; 10])])).err().as_deref(), Some(LOCKED));
        assert!(read(&compound(&[("Other", vec![0; 10])])).is_err_and(|why| why.contains("neither")));
        // (cut short anywhere, or with any stretch of it changed, it is read or refused, and does not hang)
        for whole in [doc(&[("見積書\r", 1, &[]), ("a\u{7}", 0, &[0x16, 0x24, 1])], "見", "", 0), compound(&[("Workbook", book(0x0600, &[record(0x00FC, &[1, 0, 0, 0, 1, 0, 0, 0, 9, 0, 1, 0])], &[1, 0, b'a'], &[record(0x0203, &cell(0, 0, 0, &[0; 8]))]))])] {
            for at in (0..whole.len()).step_by(37) {
                let _ = read(&whole[..at]);
                for with in [0u8, 0x7F, 0xFF] {
                    let mut changed = whole.clone();
                    let end = (at + 4).min(changed.len());
                    changed[at..end].fill(with);
                    let _ = read(&changed);
                }
            }
        }
    }
}
