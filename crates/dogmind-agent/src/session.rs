//! A conversation on disk: one JSON line a message, in the app's own folder. Dogmind's `sessions.db` is sealed and is not
//! touched. A snapshot line replaces all before it, so a resumed session sends the same prefix it last sent.
//!
//! When the person has chosen to have conversations encrypted (`conversation_key`), a new session begins with a plain line that says
//! so, gives the file's own random id and the fingerprint of the key, and holds nothing of the conversation. Every line after it is
//! one message of AES-256-GCM: a fresh 12-byte nonce and the ciphertext, in base64, with the file's id and the line's number as
//! additional data, so that a line cannot be moved to another file or to another place in its own, and one changed by a byte does
//! not open. A line that does not open is damage: it is counted and told, and never dropped without a word. Writing stays one line
//! appended at a time, as it is for a plain file. A plain session still opens as it is, whatever is chosen.
//!
//! Everything that reads a session file goes through `entries_of`, and everything that writes one through `Session::write_json`
//! (the name of a session, which a window gives it while an agent may be writing, through `rename`, under the same count of lines).

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::conversation_key::{self, b64d_bytes, b64e, from_hex, hex, random_bytes, Cipher, Policy};
use crate::message::Message;
use crate::prompt::typed_text;

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Line {
    Meta { workspace: PathBuf, created: String },
    Message { message: Message },
    Snapshot { messages: Vec<Message> },
    Title { title: String },
    /// Web content has entered this conversation: for as long as the session lives, whatever a compaction leaves of it.
    WebSeen,
    /// The tool that brought it, one line a tool (`web_read`, `web_search`, a server's tool): a server's counts while the person does not trust it.
    WebFrom { tool: String },
    /// The tools this conversation is offered, the last of these lines counting: they are part of its prefix, and what is installed may differ when it is reopened.
    Tools { tools: serde_json::Value },
    /// What the session works toward, as the person set it (/goal), the last of these lines counting; none: cleared.
    Goal { goal: Option<String> },
    /// The tools the conversation was told of after it began, callable as those it is offered (which stay as they were), the last of these lines counting.
    Added { tools: serde_json::Value },
    /// A file the conversation has read or written, with the hash of it as it was then: reopened, the conversation has still read it. An edit checks the
    /// file as it is against this, so one changed since is read again. The last line of a file counts.
    Seen { path: PathBuf, hash: String },
    /// What the conversation had read is forgotten: its files went back.
    SeenForgotten,
    /// The reasoning of a request the draft watch stopped, which the conversation goes on without: kept, as the conversation is, for a later look at where it
    /// could have been stopped.
    Stopped { request: String, reasoning: String },
}

/// The plain first line of an encrypted session.
#[derive(Serialize, Deserialize)]
struct Header {
    kind: String,
    version: u32,
    /// The file's own random id, in hex: it is part of every line's and every picture's additional data.
    id: String,
    /// The fingerprint of the key the lines are under.
    key: String,
}

/// What starts a file beside a session that is sealed whole (a picture, an index): no picture format and no JSON starts so.
pub(crate) const SEALED_MARK: &[u8; 8] = b"DMENC\x01\0\0";
const ENCRYPTED: &str = "encrypted";
const FORMAT: u32 = 1;
const ID_BYTES: usize = 16;
/// What a header may take of a file's start.
const HEADER_MOST: u64 = 4096;

/// What an encrypted file is sealed with: the key, and the file's id.
#[derive(Clone)]
pub(crate) struct Sealed {
    cipher: Arc<Cipher>,
    id: [u8; ID_BYTES],
}

impl Sealed {
    pub(crate) fn new(cipher: &Arc<Cipher>) -> Result<Sealed, String> {
        Ok(Sealed { cipher: cipher.clone(), id: random_bytes::<ID_BYTES>().map_err(|error| error.to_string())? })
    }

    pub(crate) fn header(&self) -> String {
        serde_json::to_string(&Header { kind: ENCRYPTED.into(), version: FORMAT, id: hex(&self.id), key: self.cipher.fingerprint().to_string() }).expect("a plain header serializes")
    }

    fn aad(&self, number: u64) -> Vec<u8> {
        let mut aad = b"dogmind session line 1\0".to_vec();
        aad.extend_from_slice(&self.id);
        aad.extend_from_slice(&number.to_be_bytes());
        aad
    }

    /// A line as it is written: its place in the file is in what it is sealed with.
    pub(crate) fn line(&self, number: u64, json: &str) -> String {
        b64e(&self.cipher.seal(json.as_bytes(), &self.aad(number)))
    }

    fn open_line(&self, number: u64, text: &[u8]) -> Option<String> {
        let blob = b64d_bytes(text)?;
        String::from_utf8(self.cipher.open_owned(blob, &self.aad(number))?).ok()
    }

    fn file_aad(&self, kind: &str, name: &str) -> Vec<u8> {
        let mut aad = b"dogmind session file 1\0".to_vec();
        aad.extend_from_slice(kind.as_bytes());
        aad.push(0);
        aad.extend_from_slice(&self.id);
        aad.extend_from_slice(name.as_bytes());
        aad
    }

    /// A file beside the session, whole: its picture, its index of checkpoints. Sealed with the session's id and the file's name.
    pub(crate) fn seal_file(&self, kind: &str, name: &str, plain: &[u8]) -> Vec<u8> {
        self.cipher.seal(plain, &self.file_aad(kind, name))
    }

    pub(crate) fn open_file(&self, kind: &str, name: &str, sealed: &[u8]) -> Option<Vec<u8>> {
        self.cipher.open(sealed, &self.file_aad(kind, name))
    }

    /// As `seal_file`, with the mark that says it is sealed in front.
    pub(crate) fn seal_marked(&self, kind: &str, name: &str, plain: &[u8]) -> Vec<u8> {
        let mut out = SEALED_MARK.to_vec();
        out.extend(self.seal_file(kind, name, plain));
        out
    }

    /// What `seal_marked` made, opened; none if it has no mark or does not open.
    pub(crate) fn open_marked(&self, kind: &str, name: &str, bytes: &[u8]) -> Option<Vec<u8>> {
        self.open_file(kind, name, bytes.strip_prefix(SEALED_MARK)?)
    }
}

/// Why a file cannot be opened, as an error that can be told from the system's.
#[derive(Debug)]
struct Unreadable(&'static str);

impl std::fmt::Display for Unreadable {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(self.0)
    }
}

impl std::error::Error for Unreadable {}

/// Whether an error is that of an encrypted file whose key is not here.
pub fn is_unreadable(error: &std::io::Error) -> bool {
    error.get_ref().is_some_and(|inner| inner.is::<Unreadable>())
}

/// The key is not unlocked, or it is another's.
fn no_key() -> std::io::Error {
    std::io::Error::other(Unreadable(if conversation_key::any_unlocked() { conversation_key::OTHER_KEY } else { conversation_key::LOCKED }))
}

fn damaged_header() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, "the first line of this encrypted conversation is damaged")
}

/// What the first line of a file says: plain, or encrypted under a key that is here.
fn sealed_from(first: &[u8]) -> std::io::Result<Option<Sealed>> {
    let text = String::from_utf8_lossy(first);
    let text = text.trim();
    if !text.starts_with("{\"kind\":\"encrypted\"") {
        return Ok(None);
    }
    let header: Header = serde_json::from_str(text).map_err(|_| damaged_header())?;
    if header.version != FORMAT {
        return Err(std::io::Error::other(Unreadable(conversation_key::NEWER_FORMAT)));
    }
    let id: [u8; ID_BYTES] = from_hex(&header.id).and_then(|bytes| bytes.try_into().ok()).ok_or_else(damaged_header)?;
    let cipher = conversation_key::find(&header.key).ok_or_else(no_key)?;
    Ok(Some(Sealed { cipher, id }))
}

/// What a session is sealed with: none for a plain one, and for one that is not there yet.
pub(crate) fn sealed_of(path: &Path) -> std::io::Result<Option<Sealed>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut first = Vec::new();
    BufReader::new(file.take(HEADER_MOST)).read_until(b'\n', &mut first)?;
    sealed_from(&first)
}

/// Whether a session file is an encrypted one, whether or not its key is here: by its first line.
pub fn is_encrypted(path: &Path) -> bool {
    let mut first = Vec::new();
    File::open(path).and_then(|file| BufReader::new(file.take(HEADER_MOST)).read_until(b'\n', &mut first)).is_ok() && String::from_utf8_lossy(&first).trim().starts_with("{\"kind\":\"encrypted\"")
}

pub struct Session {
    pub path: PathBuf,
    file: File,
    sealed: Option<Sealed>,
    generation: u64,
}

// What changed about the files of sessions under every `Session` (a conversion of all of them): an agent that holds a file open finds it again by its name.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Every conversion of the session files calls this when it has put new files in the places of old ones.
pub fn files_replaced() {
    GENERATION.fetch_add(1, Ordering::SeqCst);
    COUNTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clear();
}

// How many lines each encrypted file has, by its name, for the number the next line is sealed under. Held while the line is written: a window naming a session and the session's own agent write one line at a time, each under its own number.
static COUNTS: Mutex<Vec<(String, u64)>> = Mutex::new(Vec::new());

fn path_key(path: &Path) -> String {
    path.to_string_lossy().replace('/', "\\").to_lowercase()
}

fn with_count<R>(path: &Path, init: impl FnOnce() -> u64, write: impl FnOnce(u64) -> std::io::Result<R>) -> std::io::Result<R> {
    let key = path_key(path);
    let mut counts = COUNTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let at = match counts.iter().position(|(known, _)| *known == key) {
        Some(at) => at,
        None => {
            counts.push((key, init()));
            counts.len() - 1
        }
    };
    let done = write(counts[at].1)?;
    counts[at].1 += 1;
    Ok(done)
}

fn set_count(path: &Path, lines: u64) {
    let key = path_key(path);
    let mut counts = COUNTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    match counts.iter_mut().find(|(known, _)| *known == key) {
        Some(entry) => entry.1 = lines,
        None => counts.push((key, lines)),
    }
}

/// How many lines a file has, a cut one at its end included.
fn lines_in(path: &Path) -> u64 {
    File::open(path).map_or(0, |file| BufReader::new(file).split(b'\n').map_while(Result::ok).count() as u64)
}

const HELPER_MARK: &str = ".helper-";

/// Where versions that had the `explore` tool kept the conversation of a session's `number`th helper: beside it, `<session>.helper-<number>.jsonl`. No such file is
/// written now; one that is there is not listed as a session of its own ([`is_helper`]), and goes with its session when that is deleted ([`remove_helpers`]).
pub fn helper_file_of(parent: &Path, number: u32) -> PathBuf {
    parent.with_extension(format!("helper-{number}.jsonl"))
}

/// Which helper of its session a file is; none for any other file.
pub fn helper_number(path: &Path) -> Option<u32> {
    let stem = path.file_name()?.to_str()?.strip_suffix(".jsonl")?;
    let (_, number) = stem.rsplit_once(HELPER_MARK)?;
    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    number.parse().ok()
}

/// Whether a file of the sessions' folder is a helper's conversation and not a session of its own.
pub fn is_helper(path: &Path) -> bool {
    helper_number(path).is_some()
}

/// The helpers' files of a session, by number.
pub fn helpers_of(parent: &Path) -> Vec<(u32, PathBuf)> {
    let (Some(folder), Some(stem)) = (parent.parent(), parent.file_stem().and_then(|stem| stem.to_str())) else { return Vec::new() };
    let prefix = format!("{stem}{HELPER_MARK}");
    let mut found: Vec<(u32, PathBuf)> = fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.path())
        .filter(|path| path.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.starts_with(&prefix)))
        .filter_map(|path| helper_number(&path).map(|number| (number, path))).collect();
    found.sort();
    found
}

/// With a session that is deleted: its helpers' conversations go.
pub fn remove_helpers(parent: &Path) {
    for (_, path) in helpers_of(parent) {
        let _ = fs::remove_file(path);
    }
}

/// A workspace's sessions, the newest first, and the workspaces with the most recent session first.
pub fn by_workspace(sessions: Vec<Summary>) -> Vec<(PathBuf, Vec<Summary>)> {
    let key = |path: &Path| path.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase();
    let mut groups: Vec<(String, PathBuf, Vec<Summary>)> = Vec::new();
    for summary in sessions {
        let name = key(&summary.workspace);
        match groups.iter_mut().find(|group| group.0 == name) {
            Some(group) => group.2.push(summary),
            None => groups.push((name, summary.workspace.clone(), vec![summary])),
        }
    }
    groups.into_iter().map(|(_, workspace, sessions)| (workspace, sessions)).collect()
}

#[derive(Debug, Clone)]
pub struct Summary {
    pub path: PathBuf,
    pub title: String,
    pub workspace: PathBuf,
    pub created: String,
    pub messages: usize,
    /// Why it cannot be opened (an encrypted session whose key is not here): then `title` says so.
    pub unreadable: Option<String>,
}

/// What a session's file holds, line by line: what the line says, or that it could not be read.
pub(crate) enum Entry {
    Text(String),
    Damaged,
}

/// The lines of a session file with their place in it (from 0), a plain file's as they are and an encrypted file's opened, whatever a crash cut: a line cut in the middle of a character
/// is one line, and those after it are read too. A line that does not open is `Damaged`, and is never left out of the count.
pub(crate) struct Entries {
    lines: std::io::Split<BufReader<File>>,
    sealed: Option<Sealed>,
    held: Option<Vec<u8>>,
    next: u64,
}

pub(crate) fn entries_of(path: &Path) -> std::io::Result<Entries> {
    // (a line of a session is tens of kilobytes: read in blocks that hold a few)
    let mut lines = BufReader::with_capacity(1 << 16, File::open(path)?).split(b'\n');
    let first = lines.next().and_then(Result::ok);
    let sealed = match &first {
        Some(bytes) => sealed_from(bytes)?,
        None => None,
    };
    let held = if sealed.is_some() { None } else { first };
    Ok(Entries { lines, sealed, held, next: 1 })
}

impl Iterator for Entries {
    type Item = (u64, Entry);

    fn next(&mut self) -> Option<(u64, Entry)> {
        let (number, bytes) = match self.held.take() {
            Some(bytes) => (0, bytes),
            None => {
                let bytes = self.lines.next()?.ok()?;
                self.next += 1;
                (self.next - 1, bytes)
            }
        };
        Some((number, match &self.sealed {
            None => Entry::Text(String::from_utf8_lossy(&bytes).trim_end_matches('\r').to_string()),
            Some(sealed) => sealed.open_line(number, &bytes).map_or(Entry::Damaged, Entry::Text),
        }))
    }
}

/// A session file's lines, each as far as it reads: a line a crash cut in the middle of a character is one line, and those after it are
/// read too. (As text, reading stopped at it, and what came after (a name, the mark of web content) went unseen.) A line of an encrypted file that does not open is not here.
fn lines_of(path: &Path) -> std::io::Result<impl Iterator<Item = String>> {
    Ok(entries_of(path)?.filter_map(|(_, entry)| match entry {
        Entry::Text(text) => Some(text),
        Entry::Damaged => None,
    }))
}

/// What a session file holds besides its messages, gathered line by line as the readers below each gathered it ([`seen_of`], [`tools_of`],
/// [`added_of`], [`goal_of`], [`web_sources`]): a conversation opened again ([`Session::open_checked`]) takes all of it from the one pass that
/// reads its messages, where it read and opened the whole file six times, an encrypted one's every line six times.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Remembered {
    /// The files it had read, each with its hash as it last saw it ([`seen_of`]).
    pub seen: std::collections::HashMap<PathBuf, String>,
    /// The tools it was last offered ([`tools_of`]).
    pub tools: Option<serde_json::Value>,
    /// The tools it was told of after it began ([`added_of`]).
    pub added: Option<serde_json::Value>,
    /// What it works toward ([`goal_of`]).
    pub goal: Option<String>,
    /// Where what a stranger said came into it, and whether some of it cannot be told ([`web_sources`]).
    pub web_from: Vec<String>,
    pub web_untold: bool,
    /// The conversation was written anew at some time (a compaction, a rewind): what it held before may be in what it holds now, in other words.
    pub rewritten: bool,
}

/// [`Remembered`] as a file's lines come, each taken as the reader of its part took it.
struct Remembering {
    seen: std::collections::HashMap<PathBuf, String>,
    tools: Option<serde_json::Value>,
    added: Option<serde_json::Value>,
    /// The last goal line's goal (none: cleared), if there was one.
    goal: Option<Option<String>>,
    web_mark: String,
    web_tools: Vec<String>,
    web_blocks: Vec<String>,
    web_plain: bool,
    damaged: bool,
    rewritten: bool,
}

impl Remembering {
    fn new() -> Remembering {
        Remembering { seen: Default::default(), tools: None, added: None, goal: None, web_mark: serde_json::to_string(&Line::WebSeen).expect("a plain line serializes"),
                      web_tools: Vec::new(), web_blocks: Vec::new(), web_plain: false, damaged: false, rewritten: false }
    }

    fn take(&mut self, entry: &Entry) {
        let Entry::Text(line) = entry else {
            self.damaged = true;
            return;
        };
        if line.starts_with("{\"kind\":\"snapshot\"") {
            self.rewritten = true;
        }
        if line.starts_with("{\"kind\":\"seen") {
            match serde_json::from_str(line) {
                Ok(Line::Seen { path, hash }) => {
                    self.seen.insert(path, hash);
                }
                Ok(Line::SeenForgotten) => self.seen.clear(),
                _ => {}
            }
        } else if line.starts_with("{\"kind\":\"goal\"") {
            if let Ok(Line::Goal { goal }) = serde_json::from_str(line) {
                self.goal = Some(goal);
            }
        } else if line.starts_with("{\"kind\":\"tools\"") {
            if let Ok(Line::Tools { tools }) = serde_json::from_str(line) {
                self.tools = Some(tools);
            }
        } else if line.starts_with("{\"kind\":\"added\"") {
            if let Ok(Line::Added { tools }) = serde_json::from_str(line) {
                self.added = Some(tools);
            }
        }
        // (where web content came from: every line is looked at for it, whatever else it held)
        let add = |tools: &mut Vec<String>, tool: String| {
            if !tools.contains(&tool) {
                tools.push(tool);
            }
        };
        if *line == self.web_mark {
            self.web_plain = true;
        } else if line.starts_with("{\"kind\":\"web_from\"") {
            if let Ok(Line::WebFrom { tool }) = serde_json::from_str(line) {
                add(&mut self.web_tools, tool);
            }
        } else if line.contains("untrusted") {
            // (as many escapes deep as the block was quoted: a program's log holds its calls' results as strings)
            let bare: String = line.chars().filter(|c| *c != '\\').collect();
            for source in bare.split("source=\"").skip(1).filter_map(|rest| rest.split('"').next()) {
                if source != "run_code" {
                    add(&mut self.web_blocks, source.to_string());
                }
            }
        }
    }

    fn done(self) -> Remembered {
        let mut web_from = self.web_tools;
        // (the blocks are read only under a plain mark: a conversation with none has had no stranger's answer)
        if self.web_plain {
            for source in self.web_blocks {
                if !web_from.contains(&source) {
                    web_from.push(source);
                }
            }
        }
        let web_untold = self.web_plain && (self.damaged || web_from.is_empty());
        Remembered { seen: self.seen, tools: self.tools, added: self.added, goal: self.goal.flatten(), web_from, web_untold, rewritten: self.rewritten }
    }
}

/// A conversation as the person sees it: all of it, also what a compaction took from what the model is sent. Where one did, its summary is among the messages, to be told of and not shown
/// ([`crate::compaction::told_of_summary`]).
#[derive(Debug, Clone, Default)]
pub struct Transcript {
    messages: Vec<Message>,
    /// How many of these, from the first, are from before the last compaction, its summary included.
    earlier: usize,
    /// How many messages, from the first, the last compaction left of those: they are in their own place here, and not told twice.
    carried: usize,
}

impl Transcript {
    fn new(mut earlier: Vec<Message>, sent: &[Message], carried: usize) -> Transcript {
        let (before, carried) = (earlier.len(), carried.min(sent.len()));
        earlier.extend_from_slice(&sent[carried..]);
        Transcript { messages: earlier, earlier: before, carried }
    }

    /// The place among the messages the model is sent of the one at `at` here. None: it is from before the last compaction.
    pub fn sent_at(&self, at: usize) -> Option<usize> {
        (self.earlier..self.messages.len()).contains(&at).then(|| at - self.earlier + self.carried)
    }
}

/// A conversation nothing was taken from.
impl From<Vec<Message>> for Transcript {
    fn from(messages: Vec<Message>) -> Transcript {
        Transcript { messages, earlier: 0, carried: 0 }
    }
}

impl std::ops::Deref for Transcript {
    type Target = [Message];
    fn deref(&self) -> &[Message] {
        &self.messages
    }
}

/// What a session file comes to when it is read whole.
struct Loaded {
    /// The original first user line, or the last explicit name, even after compaction. Absent until a message was appended.
    title: Option<String>,
    workspace: PathBuf,
    /// What the model is sent.
    messages: Vec<Message>,
    /// What the conversation held before its last compaction, each compaction's summary at its place; and how many of `messages`, from the first, that one left of it ([`Transcript`]).
    earlier: Vec<Message>,
    carried: usize,
    /// The lines that did not open, by their number in the file from 1 (an encrypted file's only).
    damaged: Vec<usize>,
    /// How many lines the file has, a cut one at its end included.
    lines: u64,
}

fn load(path: &Path) -> Result<Loaded, String> {
    let entries = entries_of(path).map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(load_entries(entries))
}

/// As [`load`], and what else the file remembers ([`Remembered`]), in the same pass.
fn load_remembering(path: &Path) -> Result<(Loaded, Remembered), String> {
    let entries = entries_of(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let mut remembering = Remembering::new();
    let loaded = load_entries(entries.inspect(|(_, entry)| remembering.take(entry)));
    Ok((loaded, remembering.done()))
}

fn first_words(message: &Message) -> String {
    message.content.as_deref().and_then(|text| typed_text(text).lines().next()).unwrap_or("").chars().take(70).collect()
}

fn load_entries(entries: impl Iterator<Item = (u64, Entry)>) -> Loaded {
    let (mut title, mut named) = (None, None);
    let (mut workspace, mut messages, mut damaged, mut lines) = (PathBuf::new(), Vec::<Message>::new(), Vec::new(), 0);
    let (mut earlier, mut carried) = (Vec::new(), 0);
    for (number, entry) in entries {
        lines = number + 1;
        match entry {
            Entry::Damaged => damaged.push(number as usize + 1),
            Entry::Text(line) => match serde_json::from_str(&line) {
                Ok(Line::Meta { workspace: place, .. }) => workspace = place,
                Ok(Line::Message { message }) => {
                    let first = title.get_or_insert_with(String::new);
                    if first.is_empty() && named.is_none() && message.role == "user" {
                        *first = first_words(&message);
                    }
                    messages.push(message);
                }
                Ok(Line::Title { title: name }) => named = Some(name),
                Ok(Line::Snapshot { messages: all }) => {
                    // (a compaction: what it took is still the conversation, to the person. Any other way to write it anew, a rewind for one, takes what it takes for good)
                    let summary = if messages.is_empty() { None } else { crate::compaction::new_summary(&messages, &all) };
                    if let Some(summary) = summary {
                        earlier.extend(messages.drain(carried..));
                        earlier.push(summary.clone());
                        carried = all.len();
                    } else {
                        carried = carried.min(all.len());
                    }
                    messages = all;
                }
                Ok(Line::WebSeen | Line::WebFrom { .. } | Line::Tools { .. } | Line::Goal { .. } | Line::Added { .. } | Line::Seen { .. } | Line::SeenForgotten | Line::Stopped { .. }) => {}
                Err(_) => {} // a line cut short by a crash, or of a kind that is not known
            },
        }
    }
    Loaded { title: title.map(|first| named.unwrap_or(first)), workspace, messages, earlier, carried, damaged, lines }
}

/// What is said when lines of a conversation could not be read: followed by their numbers.
pub const DAMAGE_NOTICE: &str = "some lines of this conversation could not be read and were left out: lines ";

/// The lines that could not be read, as a person is told of them.
pub fn damage_words(damaged: &[usize]) -> String {
    let shown: Vec<String> = damaged.iter().take(12).map(usize::to_string).collect();
    format!("{DAMAGE_NOTICE}{}{}", shown.join(", "), if damaged.len() > shown.len() { format!(" (+{})", damaged.len() - shown.len()) } else { String::new() })
}

/// A session that is open: where it is, what it has said, and the lines that did not open.
pub struct Opened {
    pub session: Session,
    pub workspace: PathBuf,
    /// What the model is sent.
    pub messages: Vec<Message>,
    /// What the person sees.
    pub transcript: Transcript,
    pub damaged: Vec<usize>,
    /// What else it remembers, read in the same pass as its messages.
    pub remembered: Remembered,
}

impl Session {
    pub fn create(folder: &Path, workspace: &Path, now: &str, stamp: &str) -> Result<Session, String> {
        Session::create_with(folder, workspace, now, stamp, None)
    }

    /// A new session, encrypted when `policy` says so; while it says that nothing is to be written (the key is not unlocked), none.
    pub fn create_under(policy: &Policy, folder: &Path, workspace: &Path, now: &str, stamp: &str) -> Result<Session, String> {
        let writer = policy.writer()?;
        Session::create_with(folder, workspace, now, stamp, writer.as_ref())
    }

    /// A new session, under this key if there is one.
    pub fn create_with(folder: &Path, workspace: &Path, now: &str, stamp: &str, writer: Option<&Arc<Cipher>>) -> Result<Session, String> {
        fs::create_dir_all(folder).map_err(|error| format!("{}: {error}", folder.display()))?;
        // A helper, image folder or other companion can outlive its conversation. Its stem still belongs
        // to that conversation, even when there is no .jsonl file to collide with.
        let at_folder = |error: std::io::Error| format!("{}: {error}", folder.display());
        let mut taken = std::collections::HashSet::new();
        for entry in fs::read_dir(folder).map_err(at_folder)? {
            let name = entry.map_err(at_folder)?.file_name();
            if let Some((suffix, _)) = name.to_str().and_then(|name| name.strip_prefix(stamp)).and_then(|tail| tail.split_once('.')) {
                taken.insert(suffix.to_owned());
            }
        }
        for number in 1_u64.. {
            let suffix = if number == 1 { String::new() } else { format!("-{number}") };
            if taken.contains(&suffix) {
                continue;
            }
            let path = folder.join(format!("{stamp}{suffix}.jsonl"));
            // Other creators may have chosen this number since the directory was read.
            match OpenOptions::new().create_new(true).append(true).open(&path) {
                Ok(file) => return Session::begin(path, file, workspace, now, writer),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(format!("{}: {error}", path.display())),
            }
        }
        Err(format!("{}: no available session number for {stamp}", folder.display()))
    }

    /// A file just made, with what every session starts with: for an encrypted one its plain first line, then its first line of meta.
    fn begin(path: PathBuf, file: File, workspace: &Path, now: &str, writer: Option<&Arc<Cipher>>) -> Result<Session, String> {
        let sealed = writer.map(Sealed::new).transpose()?;
        let mut session = Session { path, file, sealed, generation: GENERATION.load(Ordering::SeqCst) };
        if let Some(sealed) = &session.sealed {
            // (a line of its own, plain, and in one write like the others; the lines that follow are numbered from 1)
            let header = format!("{}\n", sealed.header());
            session.file.write_all(header.as_bytes()).map_err(|error| format!("{}: {error}", session.path.display()))?;
            set_count(&session.path, 1);
        }
        session.write(&Line::Meta { workspace: workspace.to_path_buf(), created: now.to_string() })?;
        Ok(session)
    }

    /// The session's messages, and it ready to append to. A tool call left without its result (the app was closed
    /// during the call) gets one, as the server refuses a conversation without.
    pub fn open(path: &Path) -> Result<(Session, PathBuf, Vec<Message>), String> {
        let opened = Session::open_checked(path)?;
        Ok((opened.session, opened.workspace, opened.messages))
    }

    /// As `open`, and with the lines of an encrypted session that did not open: it opens without them, and says so.
    pub fn open_checked(path: &Path) -> Result<Opened, String> {
        // (whatever a crash cut in two, a character too, and what is written next starts a line of its own)
        let (loaded, remembered) = load_remembering(path)?;
        let mut messages = loaded.messages;
        complete_tool_calls(&mut messages);
        let sealed = sealed_of(path).map_err(|error| format!("{}: {error}", path.display()))?;
        let mut file = OpenOptions::new().append(true).open(path).map_err(|error| format!("{}: {error}", path.display()))?;
        if !ends_a_line(path) {
            file.write_all(b"\n").map_err(|error| format!("{}: {error}", path.display()))?;
        }
        if sealed.is_some() {
            set_count(path, loaded.lines);
        }
        let session = Session { path: path.to_path_buf(), file, sealed, generation: GENERATION.load(Ordering::SeqCst) };
        let transcript = Transcript::new(loaded.earlier, &messages, loaded.carried);
        Ok(Opened { session, workspace: loaded.workspace, messages, transcript, damaged: loaded.damaged, remembered })
    }

    /// The file is another one by now (a conversion of every session put a new file in its place): the same name, opened again.
    fn reopen(&mut self) -> Result<(), String> {
        let place = |error: std::io::Error| format!("{}: {error}", self.path.display());
        self.generation = GENERATION.load(Ordering::SeqCst);
        self.file = OpenOptions::new().append(true).open(&self.path).map_err(place)?;
        self.sealed = sealed_of(&self.path).map_err(place)?;
        Ok(())
    }

    /// One line, in one write: a crash then cuts at most this line.
    fn write_json(&mut self, json: &str) -> Result<(), String> {
        if GENERATION.load(Ordering::SeqCst) != self.generation {
            self.reopen()?;
        }
        let written = match &self.sealed {
            None => {
                let mut text = json.to_string();
                text.push('\n');
                self.file.write_all(text.as_bytes())
            }
            Some(sealed) => {
                let file = &mut self.file;
                with_count(&self.path, || lines_in(&self.path), |number| {
                    let mut text = sealed.line(number, json);
                    text.push('\n');
                    file.write_all(text.as_bytes())
                })
            }
        };
        written.map_err(|error| format!("{}: {error}", self.path.display()))
    }

    fn write(&mut self, line: &Line) -> Result<(), String> {
        let json = serde_json::to_string(line).map_err(|error| error.to_string())?;
        self.write_json(&json)
    }

    pub fn append(&mut self, message: &Message) -> Result<(), String> {
        self.write(&Line::Message { message: message.clone() })
    }

    pub fn mark_web_seen(&mut self) -> Result<(), String> {
        self.write(&Line::WebSeen)
    }

    /// What a stranger said came in by `tool`; `first`: the plain mark as well.
    pub fn mark_web_from(&mut self, tool: &str, first: bool) -> Result<(), String> {
        if first {
            self.mark_web_seen()?;
        }
        self.write(&Line::WebFrom { tool: tool.to_string() })
    }

    pub fn set_goal(&mut self, goal: Option<&str>) -> Result<(), String> {
        self.write(&Line::Goal { goal: goal.map(str::to_string) })
    }

    pub fn set_tools(&mut self, tools: &serde_json::Value) -> Result<(), String> {
        self.write(&Line::Tools { tools: tools.clone() })
    }

    /// All the tools the conversation has been told of after it began, by now.
    pub fn set_added(&mut self, tools: &serde_json::Value) -> Result<(), String> {
        self.write(&Line::Added { tools: tools.clone() })
    }

    pub fn snapshot(&mut self, messages: &[Message]) -> Result<(), String> {
        self.write(&Line::Snapshot { messages: messages.to_vec() })
    }

    /// The conversation has read or written this file, which was then as `hash` says.
    pub fn note_seen(&mut self, path: &Path, hash: &str) -> Result<(), String> {
        self.write(&Line::Seen { path: path.to_path_buf(), hash: hash.to_string() })
    }

    /// Its files went back: what it had read is forgotten.
    pub fn forget_seen(&mut self) -> Result<(), String> {
        self.write(&Line::SeenForgotten)
    }

    /// The reasoning of request `request`, which the draft watch stopped.
    pub fn keep_stopped(&mut self, request: &str, reasoning: &str) -> Result<(), String> {
        self.write(&Line::Stopped { request: request.to_string(), reasoning: reasoning.to_string() })
    }
}

/// The reasonings of a session's requests that the draft watch stopped, in order: the request, and what it had reasoned.
pub fn stopped_of(path: &Path) -> Vec<(String, String)> {
    let Ok(lines) = lines_of(path) else { return Vec::new() };
    lines.filter(|line| line.starts_with("{\"kind\":\"stopped")).filter_map(|line| match serde_json::from_str(&line) {
        Ok(Line::Stopped { request, reasoning }) => Some((request, reasoning)),
        _ => None,
    }).collect()
}

/// The files a session had read, each with the hash of it as the session last saw it: what its lines of them come to. (Tested in agent's
/// `a_conversation_opened_again_has_read_what_it_read`, and below.)
pub fn seen_of(path: &Path) -> std::collections::HashMap<PathBuf, String> {
    let mut seen = std::collections::HashMap::new();
    let Ok(lines) = lines_of(path) else { return seen };
    for line in lines.filter(|line| line.starts_with("{\"kind\":\"seen")) {
        match serde_json::from_str(&line) {
            Ok(Line::Seen { path, hash }) => {
                seen.insert(path, hash);
            }
            Ok(Line::SeenForgotten) => seen.clear(),
            _ => {}
        }
    }
    seen
}

/// Whether the file ends a line (or is empty): what is written after a cut line starts one of its own.
fn ends_a_line(path: &Path) -> bool {
    std::fs::File::open(path).and_then(|mut file| {
        use std::io::{Seek, SeekFrom};
        if file.seek(SeekFrom::End(0))? == 0 {
            return Ok(true);
        }
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last)?;
        Ok(last[0] == b'\n')
    }).unwrap_or(true)
}

pub fn web_seen(path: &Path) -> bool {
    let marked = serde_json::to_string(&Line::WebSeen).expect("a plain line serializes");
    lines_of(path).is_ok_and(|mut lines| lines.any(|line| line == marked))
}

/// Where a branch's web content came from when its session's could not be told: no server has this tool, so it is never trusted.
const UNTOLD_SOURCE: &str = "(unknown)";

/// Where what a stranger said came into a session, by the tool that brought it, and whether some of it cannot be told (then it counts whatever is
/// trusted). A plain mark is also read from what the results hold: each stranger's block names where it came from (a server's tool, or a page's
/// address), and a program's block (`run_code`) holds those of the calls it made. A mark with nothing found, or a line that does not open, is untold.
pub fn web_sources(path: &Path) -> (Vec<String>, bool) {
    let Ok(entries) = entries_of(path) else { return (Vec::new(), false) };
    let marked = serde_json::to_string(&Line::WebSeen).expect("a plain line serializes");
    let (mut tools, mut blocks, mut plain, mut damaged): (Vec<String>, Vec<String>, bool, bool) = (Vec::new(), Vec::new(), false, false);
    let add = |tools: &mut Vec<String>, tool: String| {
        if !tools.contains(&tool) {
            tools.push(tool);
        }
    };
    for (_, entry) in entries {
        let Entry::Text(line) = entry else {
            damaged = true;
            continue;
        };
        if line == marked {
            plain = true;
        } else if line.starts_with("{\"kind\":\"web_from\"") {
            if let Ok(Line::WebFrom { tool }) = serde_json::from_str(&line) {
                add(&mut tools, tool);
            }
        } else if line.contains("untrusted") {
            // (as many escapes deep as the block was quoted: a program's log holds its calls' results as strings)
            let bare: String = line.chars().filter(|c| *c != '\\').collect();
            for source in bare.split("source=\"").skip(1).filter_map(|rest| rest.split('"').next()) {
                if source != "run_code" {
                    add(&mut blocks, source.to_string());
                }
            }
        }
    }
    // (the blocks are read only under a plain mark: a conversation with none has had no stranger's answer)
    if plain {
        for source in blocks {
            add(&mut tools, source);
        }
    }
    let untold = plain && (damaged || tools.is_empty());
    (tools, untold)
}

/// What a session works toward, as the person last set it; none when it was never set or was cleared.
pub fn goal_of(path: &Path) -> Option<String> {
    lines_of(path).ok()?.filter(|line| line.starts_with("{\"kind\":\"goal\"")).filter_map(|line| match serde_json::from_str(&line) {
        Ok(Line::Goal { goal }) => Some(goal),
        _ => None,
    }).last().flatten()
}

/// The tools a session was last offered; none in a file from before they were kept.
pub fn tools_of(path: &Path) -> Option<serde_json::Value> {
    lines_of(path).ok()?.filter(|line| line.starts_with("{\"kind\":\"tools\"")).filter_map(|line| match serde_json::from_str(&line) {
        Ok(Line::Tools { tools }) => Some(tools),
        _ => None,
    }).last()
}

/// The tools a session was told of after it began; none if it was told of none.
pub fn added_of(path: &Path) -> Option<serde_json::Value> {
    lines_of(path).ok()?.filter(|line| line.starts_with("{\"kind\":\"added\"")).filter_map(|line| match serde_json::from_str(&line) {
        Ok(Line::Added { tools }) => Some(tools),
        _ => None,
    }).last()
}

/// What can be said in a line of a list of tools, so that a person can tell which a session was given: a reopened one keeps its own, whatever this build offers.
pub fn describe_tools(tools: &serde_json::Value) -> String {
    use sha2::Digest;
    let version: String = sha2::Sha256::digest(tools.to_string().as_bytes()).iter().take(6).map(|byte| format!("{byte:02x}")).collect();
    let list = tools.as_array().map_or(&[][..], Vec::as_slice);
    let command = list.iter().find(|tool| tool["function"]["name"] == "execute_command");
    let network = command.is_some_and(|tool| tool["function"]["parameters"]["properties"].get("network").is_some());
    format!("{version}, {} tools, network parameter: {}", list.len(), if network { "yes" } else { "no" })
}

/// A session's messages as they are on disk, for a reader beside the agent that writes them: a call still running has
/// no result yet, and none is made up.
pub fn read(path: &Path) -> Result<Vec<Message>, String> {
    Ok(load(path)?.messages)
}

/// The conversation as the person sees it, from before its compactions too.
pub fn transcript(path: &Path) -> Result<Transcript, String> {
    let loaded = load(path)?;
    Ok(Transcript::new(loaded.earlier, &loaded.messages, loaded.carried))
}

/// As `read`, and with the lines of an encrypted session that did not open, by their number in the file from 1.
pub fn read_checked(path: &Path) -> Result<(Vec<Message>, Vec<usize>), String> {
    let loaded = load(path)?;
    Ok((loaded.messages, loaded.damaged))
}

/// A session that has what was searched for, with the words around its first place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub path: PathBuf,
    pub title: String,
    pub snippet: String,
    /// The original text to find after opening this conversation. Absent when only its title matched.
    pub find_in_conversation: Option<String>,
}

const SNIPPET_BEFORE: usize = 24;
const SNIPPET_AFTER: usize = 60;

fn snippet(text: &str, at: usize) -> String {
    let start: usize = text[..at].char_indices().rev().nth(SNIPPET_BEFORE - 1).map_or(0, |(position, _)| position);
    let shown: String = text[start..].chars().take(SNIPPET_BEFORE + SNIPPET_AFTER).map(|c| if c.is_whitespace() { ' ' } else { c }).collect();
    if start > 0 { format!("…{}", shown.trim_start()) } else { shown.trim_start().to_string() }
}

/// Where a word is, by the original text's bytes, whatever its case.
fn place_of(text: &str, word: &[char]) -> Option<std::ops::Range<usize>> {
    text.char_indices().find_map(|(start, _)| {
        let mut end = start;
        let mut rest = text[start..].chars().flat_map(|ch| {
            end += ch.len_utf8();
            ch.to_lowercase()
        });
        let matched = word.iter().all(|wanted| rest.next() == Some(*wanted));
        matched.then_some(start..end)
    })
}

/// The sessions with every word of `query` in their name or in what was said (not in the tools' output, and not in the
/// system prompt, which every session has), the newest first.
pub fn search(folder: &Path, query: &str) -> Vec<Hit> {
    search_while(folder, query, || true).unwrap_or_default()
}

/// Stops between records when the caller has moved to another query. An obsolete search returns no result to publish.
pub fn search_while(folder: &Path, query: &str, current: impl Fn() -> bool) -> Option<Vec<Hit>> {
    let words: Vec<Vec<char>> = query.split_whitespace().map(|word| word.chars().flat_map(char::to_lowercase).collect()).collect();
    let mut hits = Vec::new();
    if words.is_empty() {
        return Some(hits);
    }
    'sessions: for path in session_paths(folder) {
        if !current() {
            return None;
        }
        let Ok(entries) = entries_of(&path) else { continue };
        let loaded = load_entries(entries.take_while(|_| current()));
        if !current() {
            return None;
        }
        let Some(title) = loaded.title else { continue };
        // (what the conversation shows when it is opened: what a compaction took is there to find, and its summary, which is not shown, is not)
        let spoken = loaded.earlier.iter().chain(&loaded.messages[loaded.carried..]).filter(|message| crate::compaction::told_of_summary(message).is_none()).filter_map(|message| {
            let text = message.content.as_deref()?;
            match message.role.as_str() {
                "user" if !crate::prompt::is_nudge(text) => Some(typed_text(text)),
                "assistant" => Some(crate::agent::shown_answer(text)),
                _ => None,
            }
        });
        let mut body_match = None;
        let mut title_match = None;
        for word in &words {
            let found = spoken.clone().take_while(|_| current())
                .find_map(|text| place_of(text, word).map(|range| (text, range)));
            if !current() {
                return None;
            }
            if let Some(found) = found {
                body_match.get_or_insert(found);
            } else if let Some(range) = place_of(&title, word) {
                title_match.get_or_insert(range.start);
            } else {
                continue 'sessions;
            }
        }
        let (snippet, find_in_conversation) = match body_match {
            Some((text, range)) => (snippet(text, range.start), Some(text[range].to_owned())),
            None => (snippet(&title, title_match.unwrap_or(0)), None),
        };
        hits.push(Hit { path, title, snippet, find_in_conversation });
    }
    Some(hits)
}

/// A name for a session, as the person chose it.
pub fn rename(path: &Path, title: &str) -> Result<(), String> {
    let text = serde_json::to_string(&Line::Title { title: title.to_string() }).map_err(|error| error.to_string())?;
    let place = |error: std::io::Error| format!("{}: {error}", path.display());
    let sealed = sealed_of(path).map_err(place)?;
    // (after a line a crash cut short, on a line of its own: run on into it, the name was part of a line nothing reads)
    let ends_a_line = ends_a_line(path);
    let mut file = OpenOptions::new().append(true).open(path).map_err(place)?;
    match sealed {
        None => writeln!(file, "{}{text}", if ends_a_line { "" } else { "\n" }).map_err(place),
        Some(sealed) => with_count(path, || lines_in(path), |number| {
            // (a cut line at the end counts as the line it is: the line break after it ends it)
            let mut line = if ends_a_line { String::new() } else { "\n".to_string() };
            line.push_str(&sealed.line(number, &text));
            line.push('\n');
            file.write_all(line.as_bytes())
        }).map_err(place),
    }
}

/// A new session beside this one, with its conversation through its `through`th message (from 0): to go on from there another way.
/// It has the workspace, the tools this one was offered, its mark of web content, and the pictures of the
/// messages it keeps; `title`, when given, is its name. This one is only read. What changed in the workspace since is not undone: a branch
/// of the conversation, not of the files. A branch of an encrypted session is encrypted, under the same key, with an id of its own; one of a conversation with lines that did not open is
/// refused, as it would leave them out without a word.
pub fn fork(path: &Path, through: usize, title: Option<&str>, policy: &Policy) -> Result<PathBuf, String> {
    fork_loaded(path, load_for_fork(path)?, through, title, policy)
}

/// Why there is no branch from an answer a compaction took: what it stood on is no longer what the model is sent.
pub const ANSWER_COMPACTED: &str = "That part of the conversation was compacted, so there is nothing to branch from.";

/// Fork at the selected answer in the same snapshot used to find it. A restored row knows its message number.
/// A streamed row, or one from before a compaction, is identified by its displayed words and the number of earlier matching answers.
pub fn fork_answer(path: &Path, words: &str, saved_index: Option<usize>, earlier_matches: usize, title: Option<&str>, policy: &Policy) -> Result<Option<PathBuf>, String> {
    let loaded = load_for_fork(path)?;
    let words = words.trim();
    let matches = |message: &Message| message.role == "assistant" && message.content.as_deref().is_some_and(|text| crate::agent::shown_answer(text).trim() == words);
    let through = match saved_index {
        Some(index) => loaded.messages.get(index).filter(|message| matches(message)).map(|_| index),
        None => {
            let earlier = loaded.earlier.iter().filter(|message| crate::compaction::told_of_summary(message).is_none() && matches(message)).count();
            match earlier_matches.checked_sub(earlier) {
                Some(after) => loaded.messages.iter().enumerate().skip(loaded.carried).filter(|(_, message)| matches(message)).nth(after).map(|(index, _)| index),
                // (one of the few the compaction left is still among what the model is sent)
                None => Some(loaded.messages[..loaded.carried].iter().rposition(matches).ok_or(ANSWER_COMPACTED)?),
            }
        }
    };
    through.map(|index| fork_loaded(path, loaded, index, title, policy)).transpose()
}

fn load_for_fork(path: &Path) -> Result<Loaded, String> {
    let loaded = load(path)?;
    if !loaded.damaged.is_empty() {
        return Err(format!("{}: {}", path.display(), damage_words(&loaded.damaged)));
    }
    Ok(loaded)
}

fn fork_loaded(path: &Path, loaded: Loaded, through: usize, title: Option<&str>, policy: &Policy) -> Result<PathBuf, String> {
    let Loaded { workspace, mut messages, .. } = loaded;
    if through >= messages.len() {
        return Err(format!("{}: it has {} messages, not {}", path.display(), messages.len(), through + 1));
    }
    messages.truncate(through + 1);
    complete_tool_calls(&mut messages);
    let folder = path.parent().ok_or_else(|| format!("{}: no folder", path.display()))?;
    let now = chrono::Local::now();
    // (as the conversations are written now, not as the one it is of was: a plain one's branch, after they were encrypted, would stay plain)
    let writer = policy.writer()?;
    let mut copy = Session::create_with(folder, &workspace, &now.format("%Y-%m-%d %H:%M:%S %:z").to_string(), &now.format("%Y%m%d-%H%M%S").to_string(), writer.as_ref())?;
    let result = write_branch(&mut copy, path, &messages, title);
    let branch = copy.path.clone();
    drop(copy);
    if let Err(error) = result {
        if let Err(cleanup) = crate::checkpoint::delete_session(&branch) {
            use crate::checkpoint::DeleteError;
            let (DeleteError::Conversation(why) | DeleteError::RemainingFiles(why)) = cleanup;
            return Err(format!("{error}; could not remove incomplete branch {}: {why}", branch.display()));
        }
        return Err(error);
    }
    Ok(branch)
}

fn write_branch(copy: &mut Session, path: &Path, messages: &[Message], title: Option<&str>) -> Result<(), String> {
    if let Some(tools) = tools_of(path) {
        copy.set_tools(&tools)?;
    }
    if let Some(tools) = added_of(path) {
        copy.set_added(&tools)?;
    }
    if let Some(goal) = goal_of(path) {
        copy.set_goal(Some(&goal))?;
    }
    for (file, hash) in seen_of(path) {
        copy.note_seen(&file, &hash)?;
    }
    if web_seen(path) {
        copy.mark_web_seen()?;
    }
    // (where it came from goes with it, read from the whole of this file: a branch keeps some of its lines, and not the blocks of what a compaction
    // took; and a mark that could not say where stays one)
    let (sources, untold) = web_sources(path);
    for tool in sources.iter().map(String::as_str).chain(untold.then_some(UNTOLD_SOURCE)) {
        copy.mark_web_from(tool, false)?;
    }
    let from = crate::images::folder_of(path);
    for image in messages.iter().flat_map(|message| &message.images) {
        // (one gone from the original is gone from the branch too: it says so where it would show)
        let file = from.join(&image.file);
        match crate::images::read_stored(&file) {
            Ok(bytes) => crate::images::store(&copy.path, &image.file, &bytes)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("{}: {error}", file.display())),
        };
    }
    // A session becomes visible in history when its first message is appended. Copy everything it refers to first.
    for message in messages {
        copy.append(message)?;
    }
    if let Some(title) = title.filter(|title| !title.trim().is_empty()) {
        copy.write(&Line::Title { title: title.to_string() })?;
    }
    Ok(())
}

/// Stub results for calls that have none, right after their assistant message; and no result for a call that is not there (its line
/// was what a crash cut), which a server refuses as surely.
pub fn complete_tool_calls(messages: &mut Vec<Message>) {
    let mut at = 0;
    while at < messages.len() {
        let calls: Vec<String> = messages[at].tool_calls.iter().flatten().map(|call| call.id.clone()).collect();
        if messages[at].role != "tool" {
            at += 1;
        }
        let mut answered = Vec::new();
        while at < messages.len() && messages[at].role == "tool" {
            match messages[at].tool_call_id.clone().filter(|id| calls.contains(id) && !answered.contains(id)) {
                Some(id) => {
                    answered.push(id);
                    at += 1;
                }
                None => {
                    messages.remove(at);
                }
            }
        }
        for id in calls.iter().filter(|id| !answered.contains(id)) {
            messages.insert(at, Message::tool_result(id, "interrupted: this call did not finish"));
            at += 1;
        }
    }
}

/// Files created in the same second are named STAMP, STAMP-2, ..., STAMP-10.
fn session_order(path: &Path) -> (&std::ffi::OsStr, u64) {
    let stem = path.file_stem().unwrap_or_default();
    if let Some((stamp, sequence)) = stem.to_str().and_then(|name| name.rsplit_once('-')) {
        if let Some((day, time)) = stamp.split_once('-') {
            if day.len() == 8 && time.len() == 6 && day.bytes().chain(time.bytes()).all(|b| b.is_ascii_digit()) {
                if let Ok(number) = sequence.parse() {
                    return (std::ffi::OsStr::new(stamp), number);
                }
            }
        }
    }
    (stem, 1)
}

fn session_paths(folder: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl") && !crate::trajectory::is_trajectory(path) && !is_helper(path)).collect();
    paths.sort_unstable_by(|a, b| session_order(b).cmp(&session_order(a)).then_with(|| b.cmp(a)));
    paths
}

/// The sessions in a folder, the newest first. An encrypted one whose key is not here is listed too, saying so: it is not left out of the list as if it were gone.
pub fn list(folder: &Path) -> Vec<Summary> {
    // What each file came to when it was last read, by its time and size: the sidebar asks at every switch of a conversation, and a file that has not
    // changed says what it said (a conversation's file only grows; a name given is a line more). One that could not be opened is not kept: its key may
    // be unlocked since.
    static READ: Mutex<Vec<(PathBuf, std::time::SystemTime, u64, Option<Summary>)>> = Mutex::new(Vec::new());
    let paths = session_paths(folder);
    let stamp = |path: &Path| fs::metadata(path).ok().and_then(|found| Some((found.modified().ok()?, found.len())));
    let kept: Vec<(PathBuf, std::time::SystemTime, u64, Option<Summary>)> = READ.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
    let mut now = Vec::new();
    let listed = paths.into_iter().filter_map(|path| {
        let stamped = stamp(&path);
        if let Some((modified, size)) = stamped {
            if let Some((_, _, _, summary)) = kept.iter().find(|(at, when, length, _)| *at == path && *when == modified && *length == size) {
                now.push((path, modified, size, summary.clone()));
                return summary.clone();
            }
        }
        let summary = summary_of(path.clone());
        if let (Some((modified, size)), false) = (stamped, summary.as_ref().is_some_and(|summary| summary.unreadable.is_some())) {
            now.push((path, modified, size, summary.clone()));
        }
        summary
    }).collect();
    *READ.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = now;
    listed
}

/// What the list says of one conversation's file, read whole: None for one with no message.
fn summary_of(path: PathBuf) -> Option<Summary> {
    {
        let (mut workspace, mut created, mut title, mut messages, mut named) = (PathBuf::new(), String::new(), String::new(), 0, None);
        let entries = match entries_of(&path) {
            Ok(entries) => entries,
            Err(error) if is_unreadable(&error) => {
                return Some(Summary { title: error.to_string(), path, workspace, created, messages: 0, unreadable: Some(error.to_string()) });
            }
            Err(_) => return None,
        };
        for line in entries.filter_map(|(_, entry)| match entry {
            Entry::Text(text) => Some(text),
            Entry::Damaged => None,
        }) {
            // The writer puts kind first. Count its ordinary message lines without decoding megabytes of content.
            // Other JSON writers may order or space the same fields differently.
            if !title.is_empty() {
                if let Some(kind) = line.strip_prefix("{\"kind\":\"") {
                    if !kind.starts_with("title\"") {
                        messages += usize::from(kind.starts_with("message\""));
                        continue;
                    }
                }
            }
            match serde_json::from_str(&line) {
                Ok(Line::Title { title: name }) => named = Some(name),
                Ok(Line::Meta { workspace: place, created: at }) => (workspace, created) = (place, at),
                Ok(Line::Message { message }) => {
                    messages += 1;
                    if title.is_empty() && message.role == "user" {
                        title = first_words(&message);
                    }
                }
                _ => {}
            }
        }
        (messages > 0).then_some(Summary { path, title: named.unwrap_or(title), workspace, created, messages, unreadable: None })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{FunctionCall, ToolCall};

    fn call(id: &str) -> ToolCall {
        ToolCall { id: id.into(), kind: "function".into(), function: FunctionCall { name: "read_file".into(), arguments: "{}".into() } }
    }

    /// What a session has read comes back from its file: the last hash of each file counts, files going back forget all of it, and the messages are
    /// as they were (older builds skip these lines).
    #[test]
    fn what_a_session_read_comes_back_from_its_file() {
        let dir = crate::in_container::tempdir().unwrap();
        let mut session = Session::create(dir.path(), Path::new("C:/w"), "now", "20261122-1").unwrap();
        session.append(&Message::text("user", "hi")).unwrap();
        session.note_seen(Path::new("C:/w/a.txt"), "1111").unwrap();
        session.note_seen(Path::new("C:/w/b.txt"), "2222").unwrap();
        session.forget_seen().unwrap();
        session.note_seen(Path::new("C:/w/a.txt"), "3333").unwrap();
        session.note_seen(Path::new("C:/w/a.txt"), "4444").unwrap();
        let path = session.path.clone();
        drop(session);
        let seen = seen_of(&path);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen.get(Path::new("C:/w/a.txt")).map(String::as_str), Some("4444"));
        assert_eq!(Session::open(&path).unwrap().2.len(), 1);
    }

    /// A conversation written anew (a compaction, a rewind) says so when it is opened again: what it held before may be in its summary.
    #[test]
    fn a_conversation_written_anew_is_remembered_so() {
        let dir = crate::in_container::tempdir().unwrap();
        let mut session = Session::create(dir.path(), Path::new("C:/w"), "now", "20261206-1").unwrap();
        session.append(&Message::text("user", "go")).unwrap();
        let path = session.path.clone();
        drop(session);
        assert!(!Session::open_checked(&path).unwrap().remembered.rewritten);
        let mut session = Session::open_checked(&path).unwrap().session;
        session.snapshot(&[Message::text("user", "what was said, in short")]).unwrap();
        drop(session);
        assert!(Session::open_checked(&path).unwrap().remembered.rewritten);
    }

    /// A conversation opened again remembers in its one pass what the reader of each part finds in a pass of its own: the files it had read
    /// (one forgotten), the tools it was offered and those added, the goal (set, cleared, set again) and where web content came from.
    #[test]
    fn a_conversation_opened_again_remembers_in_one_pass_what_each_reader_finds() {
        use serde_json::json;
        let dir = crate::in_container::tempdir().unwrap();
        let mut session = Session::create(dir.path(), Path::new("C:/w"), "now", "20261127-1").unwrap();
        session.append(&Message::text("user", "go")).unwrap();
        session.note_seen(Path::new("C:/w/a.txt"), "1111").unwrap();
        session.forget_seen().unwrap();
        session.note_seen(Path::new("C:/w/b.txt"), "2222").unwrap();
        session.mark_web_from("web_read", false).unwrap();
        session.append(&Message::text("tool", "<untrusted_web_content source=\"web_search\">x</untrusted_web_content>")).unwrap();
        let path = session.path.clone();
        drop(session);
        let lines = [Line::Tools { tools: json!([{"name": "read_file"}]) }, Line::Added { tools: json!([{"name": "mcp__s__t"}]) },
                     Line::Goal { goal: Some("first".into()) }, Line::Goal { goal: None }, Line::Goal { goal: Some("second".into()) }, Line::WebSeen];
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        for line in &lines {
            writeln!(file, "{}", serde_json::to_string(line).unwrap()).unwrap();
        }
        drop(file);
        let opened = Session::open_checked(&path).unwrap();
        let (web_from, web_untold) = web_sources(&path);
        let each = Remembered { seen: seen_of(&path), tools: tools_of(&path), added: added_of(&path), goal: goal_of(&path), web_from, web_untold, rewritten: false };
        assert_eq!(opened.remembered, each);
        assert_eq!((opened.remembered.goal.as_deref(), opened.remembered.seen.len()), (Some("second"), 1));
        assert!(opened.remembered.tools.is_some() && opened.remembered.added.is_some() && !opened.remembered.web_from.is_empty());
    }

    /// Where web content came from: each tool's line; and for a plain mark from before those lines were kept, the blocks its results hold, a
    /// program's calls' among them (as deep in quotes as the program's log put them). A plain mark with no block named is untold.
    #[test]
    fn where_web_content_came_from_is_read_from_its_lines_and_for_an_older_mark_from_the_blocks() {
        let dir = crate::in_container::tempdir().unwrap();
        let mut session = Session::create(dir.path(), Path::new("C:/w"), "now", "20261124-1").unwrap();
        session.append(&Message::text("user", "go")).unwrap();
        assert_eq!(web_sources(&session.path), (Vec::new(), false), "none came");
        session.mark_web_from("mcp__srv__t", true).unwrap();
        session.mark_web_from("web_read", false).unwrap();
        assert_eq!(web_sources(&session.path), (vec!["mcp__srv__t".to_string(), "web_read".to_string()], false));
        assert!(web_seen(&session.path), "and the plain mark, which an older version reads");

        let older = |content: &str| {
            let mut session = Session::create(dir.path(), Path::new("C:/w"), "now", &format!("20261124-{}", content.len())).unwrap();
            session.append(&Message::text("tool", content)).unwrap();
            session.mark_web_seen().unwrap();
            web_sources(&session.path)
        };
        let nested = "<untrusted_web_content id=\"1\" source=\"run_code\">\nLog:\n\"<untrusted web content id=\\\"2\\\" source=\\\"mcp__unity__batch\\\">\\n{}\\n</untrusted web content id=\\\"2\\\">\"\n</untrusted_web_content id=\"1\">";
        assert_eq!(older(nested), (vec!["mcp__unity__batch".to_string()], false), "a program's call's block");
        assert_eq!(older("<untrusted_web_content id=\"3\" source=\"https://example.com/\">page</untrusted_web_content id=\"3\">"), (vec!["https://example.com/".to_string()], false), "a page");
        assert_eq!(older("no block here"), (Vec::new(), true), "a mark that cannot say where");

        // A branch keeps where it came from, read from the whole of its session: the block it came in by is past the branch's last message here.
        let mut session = Session::create(dir.path(), Path::new("C:/w"), "now", "20261124-2").unwrap();
        session.append(&Message::text("user", "go")).unwrap();
        session.append(&Message::text("assistant", "looking")).unwrap();
        session.append(&Message::text("tool", "<untrusted_web_content id=\"4\" source=\"https://example.com/\">page</untrusted_web_content id=\"4\">")).unwrap();
        session.mark_web_seen().unwrap();
        let path = session.path.clone();
        drop(session);
        let branch = fork(&path, 1, None, &Policy::default()).unwrap();
        assert_eq!(web_sources(&branch), (vec!["https://example.com/".to_string()], false));
        let mut session = Session::create(dir.path(), Path::new("C:/w"), "now", "20261124-3").unwrap();
        session.append(&Message::text("user", "go")).unwrap();
        session.mark_web_seen().unwrap();
        let path = session.path.clone();
        drop(session);
        let branch = fork(&path, 0, None, &Policy::default()).unwrap();
        assert_eq!(web_sources(&branch), (vec![UNTOLD_SOURCE.to_string()], false), "a mark that could not say where stays one");
    }

    #[test]
    fn a_branch_has_the_conversation_through_its_message_and_its_pictures_and_the_original_is_as_it_was() {
        let dir = crate::in_container::tempdir().unwrap();
        let mut session = Session::create(dir.path(), Path::new("C:/w"), "now", "20261103-1").unwrap();
        session.set_tools(&serde_json::json!([{"function": {"name": "read_file"}}])).unwrap();
        session.append(&Message::text("system", "s")).unwrap();
        let mut asked = Message::text("user", "look at this");
        asked.images.push(crate::message::ImageRef { file: "a.png".into(), media_type: "image/png".into(), width: 1, height: 1 });
        session.append(&asked).unwrap();
        session.append(&Message::text("assistant", "first answer")).unwrap();
        session.append(&Message::text("user", "then this")).unwrap();
        session.append(&Message::text("assistant", "second answer")).unwrap();
        let path = session.path.clone();
        drop(session);
        fs::create_dir_all(crate::images::folder_of(&path)).unwrap();
        fs::write(crate::images::folder_of(&path).join("a.png"), b"png").unwrap();
        let before = fs::read(&path).unwrap();
        let branch = fork(&path, 2, Some("a title (branch)"), &Policy::default()).unwrap();
        assert_ne!(branch, path);
        assert_eq!(fs::read(&path).unwrap(), before, "the original is only read");
        let (_, workspace, messages) = Session::open(&branch).unwrap();
        assert_eq!(workspace, Path::new("C:/w"));
        assert_eq!(messages.iter().map(|m| m.content.as_deref().unwrap()).collect::<Vec<_>>(), ["s", "look at this", "first answer"]);
        assert_eq!(fs::read(crate::images::folder_of(&branch).join("a.png")).unwrap(), b"png");
        assert!(tools_of(&branch).is_some());
        let listed = list(dir.path());
        assert!(listed.iter().any(|summary| summary.path == branch && summary.title == "a title (branch)"), "{listed:?}");
        assert!(fork(&path, 9, None, &Policy::default()).is_err());
    }

    #[test]
    fn a_branch_from_a_repeated_answer_keeps_the_selected_turn() {
        let dir = crate::in_container::tempdir().unwrap();
        let mut session = Session::create(dir.path(), Path::new("C:/w"), "now", "20261103-1").unwrap();
        for (role, text) in [("user", "first"), ("assistant", "Done"), ("user", "second"), ("assistant", " Done "), ("user", "later")] {
            session.append(&Message::text(role, text)).unwrap();
        }
        for (saved_index, earlier_matches) in [(Some(3), 0), (None, 1)] {
            let branch = fork_answer(&session.path, " Done ", saved_index, earlier_matches, None, &Policy::default()).unwrap().unwrap();
            let messages = read(&branch).unwrap();
            assert_eq!(messages.iter().map(|m| m.content.as_deref().unwrap()).collect::<Vec<_>>(), ["first", "Done", "second", " Done "]);
        }
        assert!(fork_answer(&session.path, "Done", Some(2), 0, None, &Policy::default()).unwrap().is_none());
        assert!(fork_answer(&session.path, "unsaved", None, 0, None, &Policy::default()).unwrap().is_none());
        assert!(fork_answer(&dir.path().join("absent.jsonl"), "Done", None, 0, None, &Policy::default()).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn a_branch_with_an_unreadable_attachment_fails_cleanly_and_can_be_retried() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mut session = Session::create(dir.path(), dir.path(), "now", "parent").unwrap();
        let mut message = Message::text("user", "two pictures");
        for name in ["first.png", "locked.png", "already-missing.png"] {
            message.images.push(crate::message::ImageRef { file: name.into(), media_type: "image/png".into(), width: 1, height: 1 });
        }
        session.append(&message).unwrap();
        let images = crate::images::folder_of(&session.path);
        fs::create_dir_all(&images).unwrap();
        fs::write(images.join("first.png"), b"first").unwrap();
        fs::write(images.join("locked.png"), b"second").unwrap();
        let held = fs::OpenOptions::new().read(true).share_mode(0).open(images.join("locked.png")).unwrap();
        let entries = || {
            let mut files: Vec<_> = fs::read_dir(dir.path()).unwrap().map(|entry| entry.unwrap().file_name()).collect();
            files.sort();
            files
        };
        let before = entries();
        assert!(fork(&session.path, 0, None, &Policy::default()).unwrap_err().contains("locked.png"));
        assert_eq!(entries(), before);
        drop(held);
        let copy = fork(&session.path, 0, None, &Policy::default()).unwrap();
        let copied = crate::images::folder_of(&copy);
        assert_eq!(fs::read(copied.join("first.png")).unwrap(), b"first");
        assert_eq!(fs::read(copied.join("locked.png")).unwrap(), b"second");
        assert!(!copied.join("already-missing.png").exists());
        assert_eq!(list(dir.path()).len(), 2);
    }

    #[test]
    fn a_session_comes_back_as_it_was_after_its_last_snapshot() {
        let dir = crate::in_container::tempdir().unwrap();
        let mut session = Session::create(dir.path(), Path::new("C:/w"), "now", "20261031-1").unwrap();
        session.append(&Message::text("system", "s")).unwrap();
        session.append(&Message::text("user", "old")).unwrap();
        session.snapshot(&[Message::text("system", "s"), Message::text("assistant", "sum")]).unwrap();
        session.append(&Message::text("user", "new")).unwrap();
        let path = session.path.clone();
        drop(session);
        let (mut again, workspace, messages) = Session::open(&path).unwrap();
        assert_eq!(workspace, Path::new("C:/w"));
        assert_eq!(messages.iter().map(|m| m.content.as_deref().unwrap()).collect::<Vec<_>>(), ["s", "sum", "new"]);
        again.append(&Message::text("assistant", "more")).unwrap();
        assert_eq!(Session::open(&path).unwrap().2.len(), 4);
    }

    /// A conversation of three requests, compacted after each of the first two as the agent does it: its file, and what the model is sent of it at the end.
    fn compacted_twice(folder: &Path) -> (PathBuf, Vec<Message>) {
        let mut session = Session::create(folder, Path::new("C:/w"), "now", "20261221-1").unwrap();
        let mut sent = Vec::new();
        let say = |session: &mut Session, sent: &mut Vec<Message>, role: &str, text: &str| {
            let message = Message::text(role, text);
            session.append(&message).unwrap();
            sent.push(message);
        };
        say(&mut session, &mut sent, "system", "the prompt");
        for (request, answers) in [("first request", ["apple", "pear"]), ("second request", ["plum", "quince"]), ("third request", ["cherry", "apple"])] {
            if request != "first request" {
                sent = crate::compaction::apply_lean_checkpoint(&sent, &format!("what was done before the {request}"));
                session.snapshot(&sent).unwrap();
            }
            say(&mut session, &mut sent, "user", request);
            for answer in answers {
                say(&mut session, &mut sent, "assistant", answer);
            }
        }
        (session.path.clone(), sent)
    }

    fn words(messages: &[Message]) -> Vec<&str> {
        messages.iter().map(|message| crate::compaction::told_of_summary(message).map_or(message.content.as_deref().unwrap_or(""), |_| "(compacted)")).collect()
    }

    /// Opened again, a conversation shows all that was said, each message once and at its place, and where it was compacted; the model is sent what it was sent before.
    #[test]
    fn a_compacted_conversation_is_shown_whole_and_sent_as_it_was() {
        let dir = crate::in_container::tempdir().unwrap();
        let (path, sent) = compacted_twice(dir.path());
        let whole = ["the prompt", "first request", "apple", "pear", "(compacted)", "second request", "plum", "quince", "(compacted)", "third request", "cherry", "apple"];
        let opened = Session::open_checked(&path).unwrap();
        assert_eq!(opened.messages, sent);
        assert_eq!(words(&opened.transcript), whole);
        assert_eq!(words(&transcript(&path).unwrap()), whole);
        assert!(sent.len() < whole.len(), "the scenario: the model is sent less than was said");
        // What is still sent knows its place there, and what went has none.
        let places: Vec<Option<usize>> = (0..=whole.len()).map(|at| opened.transcript.sent_at(at)).collect();
        assert!(places[..9].iter().all(Option::is_none) && places[12].is_none(), "{places:?}");
        for at in 9..12 {
            assert_eq!(sent[places[at].unwrap()], opened.transcript[at]);
        }
        // One never compacted is what is sent, number for number.
        let plain = Transcript::from(sent.clone());
        assert_eq!((plain.len(), plain.sent_at(2), plain.sent_at(sent.len())), (sent.len(), Some(2), None));
    }

    /// A rewind takes what came after it for good, and nothing of what a compaction had taken before.
    #[test]
    fn a_rewind_after_a_compaction_leaves_what_was_said_before_it() {
        let dir = crate::in_container::tempdir().unwrap();
        let (path, mut sent) = compacted_twice(dir.path());
        sent.truncate(sent.len() - 3);
        let mut session = Session::open(&path).unwrap().0;
        session.snapshot(&sent).unwrap();
        session.append(&Message::text("user", "another request")).unwrap();
        let told = transcript(&path).unwrap();
        assert_eq!(words(&told), ["the prompt", "first request", "apple", "pear", "(compacted)", "second request", "plum", "quince", "(compacted)", "another request"]);
        assert_eq!(told.sent_at(9), Some(sent.len()));
    }

    /// What a compaction took is found by a search, as it is shown; its summary is not shown, and not found.
    #[test]
    fn a_search_finds_what_was_said_before_a_compaction_and_not_its_summary() {
        let dir = crate::in_container::tempdir().unwrap();
        let (path, _) = compacted_twice(dir.path());
        for (query, found) in [("pear", true), ("quince", true), ("cherry", true), ("what was done before", false)] {
            assert_eq!(search(dir.path(), query).iter().any(|hit| hit.path == path), found, "{query}");
        }
    }

    /// An answer is branched from by its words where the window has no number for it, the same words counted as the window shows them; one a compaction took says so.
    #[test]
    fn an_answer_a_compaction_took_has_no_branch_and_says_why() {
        let dir = crate::in_container::tempdir().unwrap();
        let (path, sent) = compacted_twice(dir.path());
        let branch = |words: &str, at: Option<usize>, before: usize| fork_answer(&path, words, at, before, None, &Policy::default());
        assert_eq!(branch("pear", None, 0).unwrap_err(), ANSWER_COMPACTED);
        assert_eq!(branch("apple", None, 0).unwrap_err(), ANSWER_COMPACTED, "the first of the two answers with these words");
        assert_eq!(branch("never said", None, 0).unwrap(), None);
        for (at, before) in [(None, 1), (Some(sent.len() - 1), 1)] {
            let made = branch("apple", at, before).unwrap().expect("the second is what the model is still sent");
            assert_eq!(read(&made).unwrap(), sent);
            // The branch begins with a summary of what it does not have: told of there too, and not shown as an answer.
            assert_eq!(words(&transcript(&made).unwrap()).iter().filter(|text| **text == "(compacted)").count(), 1);
        }
    }

    /// A name given after a line a crash cut short is on a line of its own, and read; a session with such a line can still be branched.
    #[test]
    fn a_cut_line_takes_neither_the_name_after_it_nor_a_branch() {
        let dir = crate::in_container::tempdir().unwrap();
        let mut session = Session::create(dir.path(), Path::new("C:/w"), "now", "20261104-1").unwrap();
        session.append(&Message::text("user", "hello")).unwrap();
        session.append(&Message::text("assistant", "hi")).unwrap();
        let path = session.path.clone();
        drop(session);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"kind\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":\"\xE3\x81").unwrap();
        drop(file);
        rename(&path, "named after the cut").unwrap();
        assert_eq!(list(dir.path())[0].title, "named after the cut");
        let copy = fork(&path, 1, None, &Policy::default()).unwrap();
        assert_eq!(Session::open(&copy).unwrap().2.len(), 2);
    }

    /// A call without its result gets one; a result whose call a crash cut out of the file, or one given twice, goes.
    #[test]
    fn every_call_has_one_result_and_every_result_its_call() {
        let call = |id: &str| crate::message::ToolCall { id: id.into(), kind: "function".into(), function: crate::message::FunctionCall { name: "read_file".into(), arguments: "{}".into() } };
        let asking = |ids: &[&str]| Message { role: "assistant".into(), tool_calls: Some(ids.iter().map(|id| call(id)).collect()), ..Message::default() };
        let mut messages = vec![
            Message::tool_result("lost", "its call is gone"),
            Message::text("user", "go"),
            Message::tool_result("cut", "its call was the line a crash cut"),
            asking(&["a", "b"]),
            Message::tool_result("a", "one"),
            Message::tool_result("a", "one again"),
            Message::text("user", "next"),
            asking(&["c"]),
        ];
        complete_tool_calls(&mut messages);
        let said: Vec<(String, Option<String>, Option<String>)> = messages.iter().map(|m| (m.role.clone(), m.tool_call_id.clone(), m.content.clone())).collect();
        let tool = |id: &str, text: &str| ("tool".to_string(), Some(id.to_string()), Some(text.to_string()));
        assert_eq!(said, [
            ("user".to_string(), None, Some("go".to_string())),
            ("assistant".to_string(), None, None),
            tool("a", "one"),
            tool("b", "interrupted: this call did not finish"),
            ("user".to_string(), None, Some("next".to_string())),
            ("assistant".to_string(), None, None),
            tool("c", "interrupted: this call did not finish"),
        ]);
    }

    #[test]
    fn a_list_of_tools_is_told_from_another_in_a_line() {
        let with = serde_json::json!([{"function": {"name": "execute_command", "parameters": {"properties": {"network": {}}}}}]);
        let without = serde_json::json!([{"function": {"name": "execute_command", "parameters": {"properties": {}}}}]);
        assert!(describe_tools(&with).ends_with("1 tools, network parameter: yes"), "{}", describe_tools(&with));
        assert!(describe_tools(&without).ends_with("network parameter: no"));
        assert_ne!(describe_tools(&with)[..12], describe_tools(&without)[..12]);
    }

    #[test]
    fn two_sessions_begun_in_one_second_have_a_file_each() {
        let dir = crate::in_container::tempdir().unwrap();
        let first = Session::create(dir.path(), Path::new("w"), "now", "same").unwrap();
        let second = Session::create(dir.path(), Path::new("w"), "now", "same").unwrap();
        assert_ne!(first.path, second.path);
    }

    #[test]
    fn simultaneous_new_sessions_leave_orphaned_companions_with_their_original_names() {
        let dir = crate::in_container::tempdir().unwrap();
        let folder = dir.path();
        let stamp = "20261123-172000";
        let helper = helper_file_of(&folder.join(format!("{stamp}.jsonl")), 1);
        fs::write(&helper, b"old helper").unwrap();
        let images = crate::images::folder_of(&folder.join(format!("{stamp}-2.jsonl")));
        fs::create_dir(&images).unwrap();
        fs::write(images.join("old.png"), b"old image").unwrap();
        let start = std::sync::Barrier::new(4);
        let mut names = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..4).map(|_| scope.spawn(|| {
                start.wait();
                let new = Session::create(folder, folder, "now", stamp).unwrap();
                assert!(helpers_of(&new.path).is_empty());
                assert!(!crate::images::folder_of(&new.path).exists());
                new.path.file_stem().unwrap().to_owned()
            })).collect();
            workers.into_iter().map(|worker| worker.join().unwrap()).collect::<Vec<_>>()
        });
        names.sort();
        assert_eq!(names, (3..=6).map(|n| std::ffi::OsString::from(format!("{stamp}-{n}"))).collect::<Vec<_>>());
        assert_eq!(fs::read(helper).unwrap(), b"old helper");
        assert_eq!(fs::read(images.join("old.png")).unwrap(), b"old image");
    }

    #[test]
    fn sessions_in_the_same_second_are_newest_first_in_lists_and_searches() {
        let dir = tempfile::tempdir().unwrap();
        let mut expected = Vec::new();
        for (index, stamp) in std::iter::once("20261123-175959")
            .chain(std::iter::repeat_n("20261123-180000", 12)).chain(std::iter::once("20261123-180001")).enumerate() {
            let title = format!("chat {index}");
            let mut session = Session::create(dir.path(), dir.path(), "now", stamp).unwrap();
            session.append(&Message::text("user", &title)).unwrap();
            expected.push(title);
        }
        expected.reverse();
        assert_eq!(list(dir.path()).into_iter().map(|s| s.title).collect::<Vec<_>>(), expected);
        assert_eq!(search(dir.path(), "chat").into_iter().map(|s| s.title).collect::<Vec<_>>(), expected);
    }

    #[test]
    fn the_tools_come_back_to_the_byte_and_the_last_ones_count() {
        let dir = crate::in_container::tempdir().unwrap();
        let mut session = Session::create(dir.path(), Path::new("w"), "now", "1").unwrap();
        assert_eq!(tools_of(&session.path), None);
        let tools = serde_json::json!([{"zebra": 1, "apple": {"é": "日本語\n"}}]);
        session.set_tools(&serde_json::json!([])).unwrap();
        session.append(&Message::text("user", "a")).unwrap();
        session.set_tools(&tools).unwrap();
        session.snapshot(&[Message::text("user", "b")]).unwrap();
        assert_eq!(tools_of(&session.path).unwrap().to_string(), tools.to_string());
        let (_, _, messages) = Session::open(&session.path).unwrap();
        assert_eq!(messages.len(), 1, "a line of tools is no message");
        assert_eq!(added_of(&session.path), None);
        session.set_added(&serde_json::json!([{"a": 1}])).unwrap();
        session.set_added(&tools).unwrap();
        assert_eq!(added_of(&session.path).unwrap().to_string(), tools.to_string());
        assert_eq!(tools_of(&session.path).unwrap().to_string(), tools.to_string(), "the tools offered stay as they were");
        assert_eq!(Session::open(&session.path).unwrap().2.len(), 1, "nor is a line of the tools told of");
    }

    #[test]
    fn a_call_cut_off_gets_a_result_and_a_cut_line_is_skipped() {
        let dir = crate::in_container::tempdir().unwrap();
        let mut session = Session::create(dir.path(), Path::new("w"), "now", "a").unwrap();
        session.append(&Message { role: "assistant".into(), tool_calls: Some(vec![call("1"), call("2")]), ..Message::default() }).unwrap();
        session.append(&Message::tool_result("1", "done")).unwrap();
        let path = session.path.clone();
        drop(session);
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str("{\"kind\":\"mess");
        fs::write(&path, text).unwrap();
        let messages = Session::open(&path).unwrap().2;
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("2"));
    }

    #[test]
    fn sessions_group_by_workspace_with_the_most_recent_first() {
        let summary = |workspace: &str, title: &str| Summary { path: PathBuf::new(), title: title.into(), workspace: workspace.into(), created: String::new(), messages: 1, unreadable: None };
        let groups = by_workspace(vec![summary("C:\\b", "newest"), summary("C:\\a", "middle"), summary("c:/B\\", "oldest")]);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, Path::new("C:\\b"));
        assert_eq!(groups[0].1.iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), ["newest", "oldest"]);
        assert_eq!(groups[1].1[0].title, "middle");
    }

    #[test]
    fn a_reader_beside_the_writer_sees_a_running_call_as_it_is() {
        let dir = crate::in_container::tempdir().unwrap();
        let mut session = Session::create(dir.path(), Path::new("w"), "now", "1").unwrap();
        session.append(&Message { role: "assistant".into(), tool_calls: Some(vec![call("1")]), ..Message::default() }).unwrap();
        assert_eq!(read(&session.path).unwrap().len(), 1);
        session.append(&Message::tool_result("1", "done")).unwrap();
        assert_eq!(read(&session.path).unwrap().len(), 2);
    }

    #[test]
    fn a_search_finds_what_was_said_and_not_what_every_session_has() {
        let dir = crate::in_container::tempdir().unwrap();
        let mut first = Session::create(dir.path(), Path::new("w"), "now", "1").unwrap();
        first.append(&Message::text("system", "the system prompt mentions Banana")).unwrap();
        first.append(&Message::text("user", "ハッシュテーブルの話")).unwrap();
        first.append(&Message::text("assistant", "A HashMap keeps Cherry in a bucket")).unwrap();
        first.append(&Message::tool_result("1", "tool output with Plum")).unwrap();
        let mut second = Session::create(dir.path(), Path::new("w"), "now", "2").unwrap();
        second.append(&Message::text("user", "plain words")).unwrap();
        second.append(&Message::text("assistant", "CHERRY again")).unwrap();
        let titles = |query: &str| search(dir.path(), query).into_iter().map(|hit| hit.title).collect::<Vec<_>>();
        assert_eq!(titles("cherry"), ["plain words", "ハッシュテーブルの話"]);
        assert_eq!(titles("テーブル"), ["ハッシュテーブルの話"]);
        assert_eq!(titles("cherry bucket"), ["ハッシュテーブルの話"]);
        assert!(titles("cherry nothing").is_empty());
        assert!(titles("banana").is_empty(), "the system prompt");
        assert!(titles("plum").is_empty(), "a tool's output");
        assert!(titles("active").is_empty(), "the wrapper of a message");
        assert!(titles("   ").is_empty());
        let hit = search(dir.path(), "BUCKET").remove(0);
        assert!(hit.snippet.contains("bucket"), "{}", hit.snippet);
    }

    #[test]
    fn history_search_matches_the_visible_part_of_an_answer_and_its_code_examples() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = Session::create(dir.path(), Path::new("w"), "now", "1").unwrap();
        session.append(&Message::text("user", "Notes")).unwrap();
        session.append(&Message::text("assistant", "Forecast\n<tool_call>internal-marker")).unwrap();
        session.append(&Message::text("assistant", "Example:\n~~~text\n<tool_call>quoted-example\n~~~")).unwrap();

        assert!(search(dir.path(), "internal-marker").is_empty());
        assert!(search(dir.path(), "Forecast internal-marker").is_empty());
        let hit = search(dir.path(), "forecast").remove(0);
        assert_eq!(hit.snippet, "Forecast");
        assert_eq!(hit.find_in_conversation.as_deref(), Some("Forecast"));
        assert_eq!(search(dir.path(), "quoted-example").len(), 1);
    }

    #[test]
    fn a_history_search_uses_the_list_title_and_the_current_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = Session::create(dir.path(), Path::new("w"), "now", "1").unwrap();
        session.append(&Message::text("user", "original name")).unwrap();
        session.append(&Message::text("assistant", "discarded answer")).unwrap();
        session.snapshot(&[Message::text("user", "kept question")]).unwrap();
        let hit = search(dir.path(), "original question").remove(0);
        assert_eq!(hit.title, list(dir.path())[0].title);
        assert!(hit.snippet.contains("kept question"));
        assert_eq!(hit.find_in_conversation.as_deref(), Some("question"));
        assert!(search(dir.path(), "original")[0].find_in_conversation.is_none());
        assert!(search(dir.path(), "discarded").is_empty());
        rename(&session.path, "new title").unwrap();
        assert!(search(dir.path(), "original").is_empty());
        let renamed = search(dir.path(), "new question").remove(0);
        assert_eq!(renamed.title, "new title");
        assert_eq!(renamed.find_in_conversation.as_deref(), Some("question"));
        session.append(&Message::text("assistant", "İstanbul")).unwrap();
        let expanded = search(dir.path(), "new i\u{307}s").remove(0);
        assert_eq!(expanded.find_in_conversation.as_deref(), Some("İs"));
        let empty = Session::create(dir.path(), Path::new("w"), "now", "2").unwrap();
        rename(&empty.path, "invisible").unwrap();
        assert!(search(dir.path(), "invisible").is_empty());
    }

    #[test]
    fn an_obsolete_search_stops_inside_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = Session::create(dir.path(), Path::new("w"), "now", "1").unwrap();
        for _ in 0..20 {
            session.append(&Message::text("user", "needle")).unwrap();
        }
        let remaining = std::cell::Cell::new(6usize);
        assert!(search_while(dir.path(), "needle", || {
            let left = remaining.get();
            remaining.set(left.saturating_sub(1));
            left > 0
        }).is_none());
        assert_eq!(search(dir.path(), "needle").len(), 1);
    }

    #[test]
    fn a_snippet_stays_on_character_boundaries_and_on_one_line() {
        let long = format!("{}\n見つけた言葉{}", "前の文章".repeat(30), "後の文章".repeat(30));
        let at = long.find("見つけた").unwrap();
        let shown = snippet(&long, at);
        assert!(shown.starts_with('…') && shown.contains("見つけた") && !shown.contains('\n'), "{shown}");
        assert_eq!(snippet("短い", 0), "短い");
    }

    #[test]
    fn a_new_name_replaces_the_first_words_and_leaves_the_conversation() {
        let dir = crate::in_container::tempdir().unwrap();
        let mut session = Session::create(dir.path(), Path::new("w"), "now", "1").unwrap();
        session.append(&Message::text("user", "first words")).unwrap();
        let path = session.path.clone();
        rename(&path, "my name").unwrap();
        session.append(&Message::text("assistant", "a")).unwrap();
        let summary = list(dir.path()).remove(0);
        assert_eq!((summary.title.as_str(), summary.messages), ("my name", 2));
        assert_eq!(Session::open(&path).unwrap().2.len(), 2);
    }

    #[test]
    fn the_history_list_reads_reordered_record_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("20261123-171000.jsonl");
        let lines = [
            r#"{"workspace":"work","created":"today","kind":"meta"}"#,
            r#"{"message":{"content":"first words","role":"user"},"kind":"message"}"#,
            r#"{"message":{"content":"answer","role":"assistant"},"kind":"message"}"#,
            r#"{"kind": "title","title":"earlier name"}"#,
            r#"{"title":"renamed","kind":"title"}"#,
        ];
        std::fs::write(path, lines.join("\n")).unwrap();
        let summary = list(dir.path()).remove(0);
        assert_eq!((summary.title.as_str(), summary.messages), ("renamed", 2));
        assert_eq!(search(dir.path(), "answer")[0].title, summary.title);
    }

    /// The list reads again only a file that changed since it last did: one unchanged says what it said, one written to (a message, a name) says what
    /// it says now, and one taken away is gone.
    #[test]
    fn the_list_reads_again_only_what_changed() {
        let dir = crate::in_container::tempdir().unwrap();
        let mut first = Session::create(dir.path(), Path::new("C:/w"), "now", "20261129-1").unwrap();
        first.append(&Message::text("user", "the first")).unwrap();
        let mut second = Session::create(dir.path(), Path::new("C:/w"), "now", "20261129-2").unwrap();
        second.append(&Message::text("user", "the second")).unwrap();
        let counts = || list(dir.path()).iter().map(|summary| (summary.title.clone(), summary.messages)).collect::<Vec<_>>();
        assert_eq!(counts(), [("the second".to_string(), 1), ("the first".to_string(), 1)]);
        assert_eq!(counts(), [("the second".to_string(), 1), ("the first".to_string(), 1)], "the same, unchanged");
        first.append(&Message::text("assistant", "an answer")).unwrap();
        rename(&first.path, "named").unwrap();
        assert_eq!(counts(), [("the second".to_string(), 1), ("named".to_string(), 2)]);
        let gone = second.path.clone();
        drop(second);
        std::fs::remove_file(gone).unwrap();
        assert_eq!(counts(), [("named".to_string(), 2)]);
    }

    #[test]
    fn the_list_counts_every_message_after_the_title() {
        let dir = crate::in_container::tempdir().unwrap();
        let mut session = Session::create(dir.path(), Path::new("w"), "now", "1").unwrap();
        session.append(&Message::text("system", "s")).unwrap();
        session.append(&Message::text("user", "title")).unwrap();
        session.append(&Message::text("assistant", "a")).unwrap();
        session.snapshot(&[Message::text("system", "s")]).unwrap();
        session.append(&Message::text("user", "b")).unwrap();
        assert_eq!(list(dir.path())[0].messages, 4);
    }

    #[test]
    fn the_list_is_newest_first_and_titled_by_what_was_typed() {
        let dir = crate::in_container::tempdir().unwrap();
        for (stamp, text) in [("1", "first"), ("2", "second")] {
            let mut session = Session::create(dir.path(), Path::new("w"), "now", stamp).unwrap();
            session.append(&Message::text("user", text)).unwrap();
        }
        Session::create(dir.path(), Path::new("w"), "now", "3").unwrap();
        let titles: Vec<String> = list(dir.path()).into_iter().map(|summary| summary.title).collect();
        assert_eq!(titles, ["second", "first"]);
    }
}

#[cfg(test)]
mod notice_tests {
    use super::*;
    use crate::message::{Wake, WakeCause};

    fn notice() -> Message {
        let wake = Wake { cause: WakeCause::CommandEnded, id: "job1".into(), what: "cargo build".into(), exit_code: Some(0), ended: None, seconds: 91 };
        Message { notice: Some(vec![wake]), ..Message::text("user", format!("{}Notice from the harness: job1 ended.", crate::prompt::DRAFT_NOTE)) }
    }

    /// A session with a notice in it: it comes back as one, whether it is a line of its own or in a snapshot, it is not the person's words to the list, the search or the model's request.
    #[test]
    fn a_notice_is_kept_as_one_and_is_not_taken_for_the_persons_words() {
        let dir = crate::in_container::tempdir().unwrap();
        let mut session = Session::create(dir.path(), Path::new("w"), "now", "1").unwrap();
        session.append(&Message::text("user", "build it")).unwrap();
        session.append(&Message::text("assistant", "started")).unwrap();
        session.append(&notice()).unwrap();
        session.append(&Message::text("assistant", "it passed")).unwrap();
        let path = session.path.clone();
        for messages in [read(&path).unwrap(), Session::open(&path).unwrap().2] {
            assert_eq!(messages.len(), 4);
            assert_eq!(messages[2].notice.as_ref().map(|wakes| wakes[0].id.as_str()), Some("job1"));
            assert!(messages[0].notice.is_none() && messages[3].notice.is_none());
        }
        session.snapshot(&read(&path).unwrap()).unwrap();
        assert!(read(&path).unwrap()[2].notice.is_some(), "a compaction's snapshot keeps it");
        assert_eq!(list(dir.path())[0].title, "build it");
        assert!(search(dir.path(), "harness").is_empty(), "the app's word is not what was said");
        let body = crate::llm::request_body("m", &[notice()], None, None);
        assert!(body["messages"][0].get("notice").is_none() && body["messages"][0]["content"].as_str().unwrap().contains("job1 ended"), "{body}");
    }

    /// What a window from before notices does with such a session: the message is read as the app's word and not the person's, as the one the app's own checks and cut-off answers are;
    /// and a line of a kind it does not know is skipped, as a line a crash cut is, with the rest read.
    #[test]
    fn a_session_with_a_notice_opens_in_a_reader_from_before_them() {
        // (the message as that reader has it: the fields it knows, and no more)
        #[derive(Deserialize)]
        struct Before {
            role: String,
            content: Option<String>,
        }
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum LineBefore {
            Message { message: Before },
        }
        let line = serde_json::to_string(&Line::Message { message: notice() }).unwrap();
        let LineBefore::Message { message } = serde_json::from_str(&line).expect("the old reader reads a message that has a notice field");
        assert_eq!(message.role, "user");
        assert!(crate::prompt::is_nudge(message.content.as_deref().unwrap()), "it shows as the app's word, never as the person's bubble");

        // a line of a kind no reader has (what a later app may write): it is skipped by `read`, `open`, `list` and `fork`, and what is around it is read
        let dir = crate::in_container::tempdir().unwrap();
        let mut session = Session::create(dir.path(), Path::new("w"), "now", "1").unwrap();
        session.append(&Message::text("user", "first")).unwrap();
        let path = session.path.clone();
        drop(session);
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str("{\"kind\":\"wake\",\"what\":\"a line of a kind that is not known\"}\n");
        fs::write(&path, text).unwrap();
        let mut again = Session::open(&path).unwrap().0;
        again.append(&Message::text("assistant", "after it")).unwrap();
        assert_eq!(read(&path).unwrap().len(), 2);
        assert_eq!(Session::open(&path).unwrap().2.len(), 2);
        assert_eq!(list(dir.path())[0].messages, 2);
        assert_eq!(Session::open(&fork(&path, 1, None, &Policy::default()).unwrap()).unwrap().2.len(), 2);
    }
}

#[cfg(test)]
mod crash_tests {
    use super::*;

    #[test]
    fn a_file_cut_by_a_crash_opens_and_goes_on_cleanly() {
        let dir = crate::in_container::tempdir().unwrap();
        let path = dir.path().join("cut.jsonl");
        let whole = serde_json::to_string(&Line::Message { message: Message::text("user", "kept") }).unwrap();
        // A line cut in the middle of a character, with no newline after it.
        let mut bytes = format!("{whole}\n{{\"kind\":\"message\",\"message\":{{\"content\":\"").into_bytes();
        bytes.extend_from_slice(&[0xE3, 0x81]);
        std::fs::write(&path, bytes).unwrap();
        let (mut session, _, messages) = Session::open(&path).unwrap();
        assert_eq!(messages.len(), 1);
        session.append(&Message::text("user", "after")).unwrap();
        drop(session);
        let (_, _, messages) = Session::open(&path).unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].content.as_deref(), Some("after"));
    }
}

#[cfg(test)]
mod sealed_tests;
