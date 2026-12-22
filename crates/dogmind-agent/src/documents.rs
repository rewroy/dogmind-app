//! The text of a document that is no text file, for `read_file`: a PDF, a Word document, an Excel workbook, a PowerPoint presentation. It is made into lines that are then read, numbered and
//! outlined as a file's are (`tools::read_file`), with a heading for each page, sheet or section, and a line above them that says what was taken from what.
//!
//! A document may be anyone's. Office's are zips of XML, or Word's and Excel's from before 2007 streams of records, read here with every size bounded (`word`, `office`, `slides`, `old_office`). A PDF is a language of its own, and what reads it is
//! the Python that comes with the app, in the sandbox with no network, given a copy it cannot change: a file made to break its reader breaks that and nothing else.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

/// The most text taken from one document.
const MOST_TEXT: usize = 4 << 20;
/// A line of a document is a paragraph or a row, and has no length to it. One longer than this goes on in the next line, as a read shortens a line that is longer still.
const MOST_LINE: usize = 1500;
/// The documents whose text is kept, so that reading on from a line does not take it out of the file again.
const KEPT: usize = 4;
/// How long the pages of a PDF are read for, after which those read are what there is, and how long its reader is waited for in all.
const PDF_SECONDS: u64 = 60;
const PDF_LIMIT: Duration = Duration::from_secs(90);
const PDF_READER: &str = include_str!("pdf_text.py");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Pdf,
    Word,
    Excel,
    Slides,
    /// Word's or Excel's from before 2007, or a newer one that a password locks: which, is told when it is read.
    Old,
}

/// Which kind of document a file is, by its first bytes and its name. None for any other file: a program's own zip named `.docx` is told from one only when it is read.
pub fn kind_of(path: &Path, bytes: &[u8]) -> Option<Kind> {
    let extension = path.extension().and_then(|extension| extension.to_str()).unwrap_or("").to_ascii_lowercase();
    // (a newer document may have been given the older name)
    let (word, excel) = (matches!(extension.as_str(), "docx" | "docm" | "dotx" | "dotm" | "doc" | "dot"), matches!(extension.as_str(), "xlsx" | "xlsm" | "xltx" | "xltm" | "xls" | "xlt"));
    // (a few bytes of something else may come before a PDF's first line, and its readers look past them)
    if bytes.starts_with(b"%PDF-") || (extension == "pdf" && memchr::memmem::find(&bytes[..bytes.len().min(1024)], b"%PDF-").is_some()) {
        return Some(Kind::Pdf);
    }
    if bytes.starts_with(b"PK\x03\x04") {
        let slides = matches!(extension.as_str(), "pptx" | "pptm" | "potx" | "potm" | "ppsx" | "ppsm");
        return if word { Some(Kind::Word) } else if slides { Some(Kind::Slides) } else { excel.then_some(Kind::Excel) };
    }
    let old = bytes.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]);
    (old && (word || excel)).then_some(Kind::Old)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Document {
    /// What it is, and what of it is not in the text.
    pub about: String,
    pub text: String,
}

/// The text of the document at `path`, whose bytes these are and `hash` stands for.
pub fn text_of(path: &Path, bytes: &[u8], kind: Kind, hash: &str, cancel: &AtomicBool) -> Result<Arc<Document>, String> {
    static READ: Mutex<VecDeque<(String, Arc<Document>)>> = Mutex::new(VecDeque::new());
    let key = format!("{kind:?} {hash}");
    let known = |read: &VecDeque<(String, Arc<Document>)>| read.iter().find(|(known, _)| *known == key).map(|(_, document)| document.clone());
    if let Some(document) = known(&READ.lock().unwrap_or_else(|poisoned| poisoned.into_inner())) {
        return Ok(document);
    }
    let name = path.display();
    let (about, text, whole) = match kind {
        Kind::Old => match crate::old_office::text_of(bytes, MOST_TEXT, cancel) {
            Ok(crate::old_office::Read::Excel { text, sheets }) => (about_workbook(sheets), text, true),
            Ok(crate::old_office::Read::Word { text, cut, pictures }) => {
                if text.trim().is_empty() {
                    return Err(format!("{name} is a Word document with no text in it{}", if pictures { ", only pictures: read_file cannot read those" } else { "" }));
                }
                let cut = if cut { "; TOO LONG TO BE READ WHOLE: its end is missing" } else { "" };
                (format!("text of a Word document (.doc); headers, footers, layout, pictures and the numbers Word puts before paragraphs by itself are not in it{cut}"), text, true)
            }
            Err(why) if why == crate::old_office::LOCKED => return Err(format!("{name} is locked with a password, so it cannot be read here: ask the user for a copy without one")),
            Err(why) => return Err(format!("{name} could not be read: {why}")),
        },
        Kind::Word => {
            let read = crate::word::text_of(bytes, MOST_TEXT, cancel).map_err(|error| format!("{name}: {error}"))?;
            if read.text.trim().is_empty() {
                return Err(format!("{name} is a Word document with no text in it{}", if read.pictures > 0 { ", only pictures: read_file cannot read those" } else { "" }));
            }
            let mut about = "text of a Word document; headers, footers and layout are not in it".to_string();
            if read.pictures > 0 {
                about.push_str(&format!(", nor its pictures ({})", read.pictures));
            }
            if read.tracked {
                about.push_str("; it has tracked changes, read as if accepted");
            }
            if read.cut {
                about.push_str("; TOO LONG TO BE READ WHOLE: its end is missing");
            }
            (about, read.text, true)
        }
        Kind::Excel => {
            let (text, sheets) = crate::office::workbook_text(bytes, MOST_TEXT, cancel).map_err(|error| format!("{name}: {error}"))?;
            (about_workbook(sheets), text, true)
        }
        Kind::Slides => {
            let read = crate::slides::text_of(bytes, MOST_TEXT, cancel).map_err(|error| format!("{name}: {error}"))?;
            let mut about = format!("text of a PowerPoint presentation, {} {}; pictures, colours and movement are not in it", read.slides, if read.slides == 1 { "slide" } else { "slides" });
            about.push_str(&match read.faults {
                0 => "; nothing looks wrong with its layout, by an estimate".to_string(),
                faults => format!("; {faults} (layout: ...) {} of what looks wrong, by an estimate", if faults == 1 { "line" } else { "lines" }),
            });
            if read.cut {
                about.push_str("; TOO LONG TO BE READ WHOLE: its last slides are missing");
            }
            (about, read.text, true)
        }
        Kind::Pdf => {
            let (said, ended) = run_reader(bytes, hash, cancel)?;
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            pdf_text(&said, ended).map_err(|error| format!("{name} {error}"))?
        }
    };
    let document = Arc::new(Document { about: format!("--- {about}. It is the document's words, not the user's ---\n"), text: lines_of(&text) });
    // (what the clock cut short may be read further another time)
    if whole {
        let mut read = READ.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if known(&read).is_none() {
            read.push_back((key, document.clone()));
            if read.len() > KEPT {
                read.pop_front();
            }
        }
    }
    Ok(document)
}

fn about_workbook(sheets: usize) -> String {
    format!("text of an Excel workbook, {sheets} {}: the values last saved, and a formula (=...) only where none was; charts and pictures are not in it", if sheets == 1 { "sheet" } else { "sheets" })
}

/// Its text in lines a read shows whole: without the marks no one sees, and a long one parted, after a sentence or a word where there is one.
fn lines_of(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 16);
    for line in text.split('\n') {
        let line: String = line.chars().filter(|c| *c == '\t' || !c.is_control()).collect();
        let mut rest = line.trim_end();
        while rest.len() > MOST_LINE {
            let most = rest.floor_char_boundary(MOST_LINE);
            let half = rest.floor_char_boundary(MOST_LINE / 2);
            let end = rest[half..most].rfind(['。', '\t', ' ', '、']).map_or(most, |at| half + at + rest[half + at..].chars().next().map_or(0, char::len_utf8));
            out.push_str(&rest[..end]);
            out.push('\n');
            rest = &rest[end..];
        }
        out.push_str(rest);
        out.push('\n');
    }
    out.truncate(out.trim_end().len());
    out.push('\n');
    out
}

/// What the reader printed of a PDF, as text: what it is, its pages, and whether they are all it would ever give. `ended`: how the reader ended, where it did not end by itself.
fn pdf_text(said: &str, ended: Option<&str>) -> Result<(String, String, bool), String> {
    let (mut text, mut pages, mut read, mut empty, mut failed) = (String::new(), None, 0u64, 0u64, 0u64);
    let (mut stopped, mut fields) = (None, Vec::new());
    for line in said.lines() {
        // (the last line of a reader that was ended may be half of one)
        let Ok(line) = serde_json::from_str::<Value>(line) else { continue };
        if let Some(error) = line["error"].as_str() {
            return Err(match error {
                "password" => "is locked with a password, so it cannot be read here: ask the user for a copy without one".into(),
                "encryption" => "is encrypted in a way that is not read here, though it may open without a password in a PDF viewer: ask the user for a copy without protection (printed to PDF again, say)".into(),
                "no reader" => "is a PDF, and the Python that would read it has no pypdf: this build has no tools folder beside the app".into(),
                _ => format!("could not be read as a PDF ({})", line["why"].as_str().unwrap_or("it is damaged")),
            });
        }
        if let Some(count) = line["pages"].as_u64() {
            pages = Some(count);
        } else if let Some(page) = line["page"].as_u64() {
            read += 1;
            let words = line["text"].as_str().unwrap_or("").trim();
            text.push_str(&format!("# Page {page}\n"));
            if line["failed"].as_bool() == Some(true) {
                failed += 1;
                text.push_str("(this page could not be read)\n");
            } else if words.is_empty() {
                empty += 1;
                text.push_str("(no text: blank, or a picture)\n");
            } else {
                text.push_str(words);
                text.push('\n');
            }
        } else if let (Some(field), Some(value)) = (line["field"].as_str(), line["value"].as_str()) {
            fields.push(format!("{field}: {}\n", value.replace(['\r', '\n'], " ")));
        } else if let Some(why) = line["stopped"].as_str() {
            stopped = Some(why.to_string());
        }
    }
    let Some(pages) = pages else {
        return Err(format!("could not be read as a PDF: its reader {}", ended.unwrap_or("ended with nothing said")));
    };
    if !fields.is_empty() {
        text.push_str("# What was filled in to its form\n");
        text.push_str(&fields.concat());
    }
    if read == empty && fields.is_empty() && read == pages {
        return Err(format!("is a PDF with no text in it ({pages} {}): most likely a scan, whose pages are pictures. read_file cannot read those: tell the user so", if pages == 1 { "page" } else { "pages" }));
    }
    let mut about = format!("text of a PDF, {pages} {}; layout and pictures are not in it, and a table's columns may have run together", if pages == 1 { "page" } else { "pages" });
    if empty > 0 {
        about.push_str(&format!("; {empty} of them with no text"));
    }
    if failed > 0 {
        about.push_str(&format!("; {failed} COULD NOT BE READ"));
    }
    if read < pages {
        about.push_str(&format!("; ONLY THE FIRST {read} PAGES WERE READ: it is too long to be read whole"));
    }
    // (a file too large is as large the next time; the time it took may not be the same)
    Ok((about, text, read == pages || stopped.as_deref() == Some("size")))
}

/// A folder's file that goes when this does.
struct Gone(PathBuf);

impl Drop for Gone {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Runs the reader on a copy of the PDF, and gives what it printed, and how it ended where that was not by itself.
#[cfg(windows)]
fn run_reader(bytes: &[u8], hash: &str, cancel: &AtomicBool) -> Result<(String, Option<&'static str>), String> {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    const LEFT: Duration = Duration::from_secs(3600);
    let failed = |error: String| format!("the PDF could not be read: {error}");
    // The copy and the reader lie where the sandbox can read and not write, and the reader has a folder of its own to run in, which stays empty.
    let copies = crate::sandbox::for_sandbox_folder().ok_or_else(|| failed("the app's folder for the sandbox could not be made".into()))?.join("documents");
    let place = crate::sandbox::temp_folder().ok_or_else(|| failed("the sandbox has no folder".into()))?.join("reading");
    for folder in [&copies, &place] {
        std::fs::create_dir_all(folder).map_err(|error| failed(error.to_string()))?;
    }
    // (left by an app that was ended while it read)
    for entry in std::fs::read_dir(&copies).into_iter().flatten().flatten() {
        if entry.metadata().ok().and_then(|data| data.modified().ok()).and_then(|at| at.elapsed().ok()).is_some_and(|age| age > LEFT) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let name = format!("{hash}-{}-{}", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed));
    let (copy, reader) = (Gone(copies.join(format!("{name}.pdf"))), Gone(copies.join(format!("{name}.py"))));
    std::fs::write(&copy.0, bytes).and_then(|()| std::fs::write(&reader.0, PDF_READER)).map_err(|error| failed(error.to_string()))?;
    let python = crate::bundled::root().map(|root| root.join("python").join("python.exe")).filter(|python| python.is_file()).map_or("python".to_string(), |python| python.display().to_string());
    let line = format!("\"{python}\" -I \"{}\" \"{}\" {PDF_SECONDS} {}", reader.0.display(), copy.0.display(), MOST_TEXT / 4 * 3);
    let done = crate::sandbox::run(&line, &place, &place, false, PDF_LIMIT, cancel).map_err(failed)?;
    let ended = if done.out_of_memory.is_some() { Some("ran out of memory") } else if done.ended.is_empty() { None } else { Some(done.ended) };
    Ok((String::from_utf8_lossy(&done.stdout).into_owned(), ended))
}

#[cfg(not(windows))]
fn run_reader(_bytes: &[u8], _hash: &str, _cancel: &AtomicBool) -> Result<(String, Option<&'static str>), String> {
    Err("a PDF is read only on Windows".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::office::tests::zip;
    use crate::tools::Workbench;
    use serde_json::json;

    fn word(paragraphs: &[String]) -> Vec<u8> {
        let body: String = paragraphs.iter().map(|text| format!("<w:p><w:r><w:t>{text}</w:t></w:r></w:p>")).collect();
        zip(&[("[Content_Types].xml", "<Types/>"), ("word/document.xml", &format!("<w:document><w:body>{body}</w:body></w:document>"))])
    }

    #[test]
    fn a_document_is_told_by_what_it_holds_and_its_name() {
        let kind = |name: &str, bytes: &[u8]| kind_of(Path::new(name), bytes);
        let old = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
        assert_eq!([kind("a.PDF", b"\r\n%PDF-1.7"), kind("a", b"%PDF-1.4"), kind("a.docx", b"PK\x03\x04"), kind("a.XLSM", b"PK\x03\x04"), kind("a.pptx", b"PK\x03\x04"), kind("a.xls", &old), kind("a.docx", &old)],
                   [Some(Kind::Pdf), Some(Kind::Pdf), Some(Kind::Word), Some(Kind::Excel), Some(Kind::Slides), Some(Kind::Old), Some(Kind::Old)]);
        for (name, bytes) in [("a.zip", &b"PK\x03\x04"[..]), ("a.txt", b"about %PDF-1.7"), ("a.docx", b"plain words"), ("a.msi", &old)] {
            assert_eq!(kind(name, bytes), None, "{name}");
        }
    }

    /// The text comes as a file's lines do, page after page, and is no leave to write over the document.
    #[test]
    fn a_document_is_read_as_lines_and_not_written_over() {
        let dir = crate::in_container::tempdir().unwrap();
        let file = dir.path().join("report.docx");
        let long = "長い段落です。".repeat(300);
        std::fs::write(&file, word(&["First".into(), long.clone(), "Last".into()])).unwrap();
        let (mut bench, cancel) = (Workbench::new(dir.path()), AtomicBool::new(false));
        let read = |bench: &mut Workbench, args| bench.run("read_file", &args, dir.path(), &cancel);
        let said = read(&mut bench, json!({"path": "report.docx"})).unwrap();
        assert!(said.starts_with("--- text of a Word document") && said.contains("\n1|First\n2|長い段落です。") && said.trim_end().ends_with("|Last") && !said.contains("more bytes on this line"), "{said}");
        let whole: String = said.lines().filter_map(|line| line.split_once('|')).map(|(_, text)| text).collect();
        assert_eq!(whole, format!("First{long}Last"));
        assert!(read(&mut bench, json!({"path": "report.docx", "start_line": 1, "limit": 1})).unwrap().contains("1|First\n"));
        let refused = bench.run("create_file", &json!({"path": "report.docx", "content": "words"}), dir.path(), &cancel).unwrap_err();
        assert!(refused.contains("text written there would ruin it"), "{refused}");
        assert!(bench.run("apply_patch", &json!({"edits": [{"path": "report.docx", "old_string": "First", "new_string": "1st"}]}), dir.path(), &cancel).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), word(&["First".into(), long, "Last".into()]));
    }

    #[test]
    fn a_long_document_comes_as_its_headings_first() {
        let dir = crate::in_container::tempdir().unwrap();
        let sheet = |rows: usize| format!("<worksheet><sheetData>{}</sheetData></worksheet>", (0..rows).map(|row| format!("<row r=\"{}\"><c r=\"A{}\" t=\"str\"><v>class of row {row}</v></c></row>", row + 1, row + 1)).collect::<String>());
        let relations = r#"<Relationships><Relationship Id="a" Type="x/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="b" Type="x/worksheet" Target="worksheets/sheet2.xml"/></Relationships>"#;
        let book = zip(&[("_rels/.rels", "<Relationships/>"), ("xl/workbook.xml", r#"<workbook><sheets><sheet name="One" r:id="a"/><sheet name="Two" r:id="b"/></sheets></workbook>"#), ("xl/_rels/workbook.xml.rels", relations),
                         ("xl/worksheets/sheet1.xml", &sheet(20_000)), ("xl/worksheets/sheet2.xml", &sheet(3))]);
        std::fs::write(dir.path().join("book.xlsx"), book).unwrap();
        let (mut bench, cancel) = (Workbench::new(dir.path()), AtomicBool::new(false));
        let said = bench.run("read_file", &json!({"path": "book.xlsx"}), dir.path(), &cancel).unwrap();
        assert!(said.starts_with("--- text of an Excel workbook, 2 sheets") && said.contains("--- outline ---\n20003|# Sheet 2: Two (3 rows)\n"), "{said}");
        let part = bench.run("read_file", &json!({"path": "book.xlsx", "start_line": 20003}), dir.path(), &cancel).unwrap();
        assert!(part.contains("20005|1\tclass of row 0\n"), "{part}");
    }

    #[test]
    fn what_cannot_be_read_says_why() {
        let dir = crate::in_container::tempdir().unwrap();
        let old = [0xD0u8, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0, 0];
        for (name, bytes, why) in [("a.xls", &old[..], "it is damaged"), ("a.docx", b"PK\x03\x04 cut short", "not a zip"), ("b.docx", &word(&[]), "no text in it")] {
            std::fs::write(dir.path().join(name), bytes).unwrap();
            let said = Workbench::new(dir.path()).run("read_file", &json!({"path": name}), dir.path(), &AtomicBool::new(false)).unwrap_err();
            assert!(said.contains(why) && said.contains(name), "{said}");
        }
    }

    /// What the reader prints of a PDF, a page a line, whole or cut short.
    #[test]
    fn the_pages_of_a_pdf_are_told_apart_from_what_was_not_read() {
        let (about, text, whole) = pdf_text("{\"pages\": 3}\n{\"page\": 1, \"text\": \" one \"}\n{\"page\": 2, \"text\": \"\"}\n{\"page\": 3, \"failed\": true}\n{\"field\": \"name\", \"value\": \"A\\nB\"}\n", None).unwrap();
        assert_eq!(text, "# Page 1\none\n# Page 2\n(no text: blank, or a picture)\n# Page 3\n(this page could not be read)\n# What was filled in to its form\nname: A B\n");
        assert!(whole && about.contains("3 pages") && about.contains("1 of them with no text") && about.contains("1 COULD NOT BE READ"), "{about}");
        let (about, _, whole) = pdf_text("{\"pages\": 9}\n{\"page\": 1, \"text\": \"one\"}\n{\"page\": 2, \"te", Some("timed out")).unwrap();
        assert!(!whole && about.contains("ONLY THE FIRST 1 PAGES"), "{about}");
        for (said, why) in [("{\"error\": \"password\"}", "password"), ("{\"error\": \"encryption\"}", "encrypted"), ("", "timed out"), ("{\"pages\": 1}\n{\"page\": 1, \"text\": \"\"}", "most likely a scan")] {
            let error = pdf_text(said, Some("timed out")).unwrap_err();
            assert!(error.contains(why), "{error}");
        }
    }

    /// A PDF of one page for each content, its words in Shift-JIS with a font it only names, as Japanese ones were long made.
    fn pdf(pages: &[&[u8]]) -> Vec<u8> {
        let mut parts: Vec<Vec<u8>> = vec![b"<</Type/Catalog/Pages 2 0 R>>".to_vec(), format!("<</Type/Pages/Count {}/Kids[{}]>>", pages.len(), (0..pages.len()).map(|at| format!("{} 0 R ", at * 2 + 5)).collect::<String>()).into_bytes(),
            b"<</Type/Font/Subtype/Type0/BaseFont/Ryumin-Light/Encoding/90ms-RKSJ-H/DescendantFonts[4 0 R]>>".to_vec(),
            b"<</Type/Font/Subtype/CIDFontType0/BaseFont/Ryumin-Light/CIDSystemInfo<</Registry(Adobe)/Ordering(Japan1)/Supplement 2>>/DW 1000>>".to_vec()];
        for (at, words) in pages.iter().enumerate() {
            parts.push(format!("<</Type/Page/Parent 2 0 R/MediaBox[0 0 595 842]/Resources<</Font<</F1 3 0 R>>>>/Contents {} 0 R>>", at * 2 + 6).into_bytes());
            let hex: String = words.iter().map(|byte| format!("{byte:02X}")).collect();
            let content = if hex.is_empty() { String::new() } else { format!("BT /F1 12 Tf 50 700 Td <{hex}> Tj ET") };
            parts.push(format!("<</Length {}>>stream\n{content}\nendstream", content.len()).into_bytes());
        }
        let (mut out, mut places) = (b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec(), Vec::new());
        for (at, part) in parts.iter().enumerate() {
            places.push(out.len());
            out.extend([format!("{} 0 obj\n", at + 1).as_bytes(), part, b"\nendobj\n"].concat());
        }
        let table = out.len();
        out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", parts.len() + 1).bytes());
        places.iter().for_each(|place| out.extend(format!("{place:010} 00000 n \n").bytes()));
        out.extend(format!("trailer<</Size {}/Root 1 0 R>>\nstartxref\n{table}\n%%EOF\n", parts.len() + 1).bytes());
        out
    }

    /// In the real sandbox, with the Python that ships: from a folder a command could not read, and nothing left behind.
    #[test]
    #[cfg(windows)]
    #[ignore = "needs DOGMIND_TOOLS: python -I scripts/package.py --tools-only FOLDER"]
    fn a_pdf_is_read_in_the_sandbox() {
        let (work, elsewhere) = (crate::in_container::tempdir().unwrap(), crate::in_container::tempdir().unwrap());
        let file = elsewhere.path().join("日本 語.pdf");
        std::fs::write(&file, pdf(&[&[0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA], b"", b"plain"])).unwrap();
        let read = |path: &Path| Workbench::new(work.path()).run("read_file", &json!({"path": path}), work.path(), &AtomicBool::new(false));
        for _ in 0..2 {
            let started = std::time::Instant::now();
            let said = read(&file).unwrap();
            println!("{} ms\n{said}", started.elapsed().as_millis());
            assert!(said.contains("text of a PDF, 3 pages") && said.contains("1|# Page 1\n2|日本語\n") && said.contains("|plain\n"), "{said}");
        }
        std::fs::write(&file, pdf(&[b"", b""])).unwrap();
        assert!(read(&file).unwrap_err().contains("most likely a scan"));
        std::fs::write(&file, b"%PDF-1.4\nnothing of one\xFF").unwrap();
        assert!(read(&file).unwrap_err().contains("could not be read as a PDF"));
        let left = std::fs::read_dir(crate::sandbox::for_sandbox_folder().unwrap().join("documents")).unwrap().flatten().filter(|entry| entry.file_name().to_string_lossy().contains(&format!("-{}-", std::process::id()))).count();
        assert_eq!(left, 0);
    }
}
