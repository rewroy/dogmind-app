//! What the agent's edits replaced, turn by turn, so that they can be undone. A file's history is one line: the first
//! copy saved after a moment is what the file held at that moment. What a command changed is not saved, and neither is
//! what the person changed: a rewind says so, and first saves what it is about to overwrite, as a turn of its own. The files a
//! command made or changed are named with their turn all the same ([`Touched`]), for the turn's changes to show them.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::tools::FileChange;

const INDEX: &str = "index.json";

/// A file a command made or changed in a turn ([`Checkpoints::commanded`], [`touched_since`]): shown with the turn's changes, never put back by a
/// rewind, as nothing of it was saved before the command ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Touched {
    pub path: PathBuf,
    /// It was not there before the command: what it holds is all that came of it.
    pub made: bool,
}

/// Folders a walk for what a command touched does not go into: tools' own, which a build or an install fills with thousands of files.
const NOT_WALKED: [&str; 8] = [".git", "node_modules", "target", ".venv", "venv", "__pycache__", ".next", ".gradle"];
/// The most entries a walk looks at: past them it stops with what it has (a workspace that large would take the walk too long after every command).
const MOST_WALKED: usize = 20_000;

/// The files under `workspace` written since `since`: made since then, or changed. Links and junctions are not followed, and [`NOT_WALKED`] folders are not
/// gone into.
pub fn touched_since(workspace: &Path, since: std::time::SystemTime) -> Vec<Touched> {
    let (mut found, mut seen, mut folders) = (Vec::new(), 0usize, vec![workspace.to_path_buf()]);
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            seen += 1;
            if seen > MOST_WALKED {
                return found;
            }
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                if !NOT_WALKED.iter().any(|name| entry.file_name().eq_ignore_ascii_case(name)) {
                    folders.push(entry.path());
                }
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if meta.modified().is_ok_and(|modified| modified >= since) {
                found.push(Touched { path: entry.path(), made: meta.created().is_ok_and(|created| created >= since) });
            }
        }
    }
    found
}

/// The largest file a rewind keeps a copy of. What is larger is not copied into the app's folder (tens of gigabytes there would take the drive's
/// room and wear an SSD, for a copy kept only in case): an edit that writes over or takes away one is asked about with that said
/// (`safety::REASON_TOO_LARGE_TO_KEEP`), and a rewind says it cannot bring it back.
pub const MOST_KEPT: u64 = 256 << 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Saved {
    pub path: PathBuf,
    /// The copy's name in the folder; none when the file did not exist.
    pub copy: Option<String>,
    /// Where the path led when it was saved, through links and junctions. A rewind is the app's write, outside the sandbox: a folder a
    /// command has since made a junction to somewhere else would take what is put back there, so a path that leads elsewhere now is left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub real: Option<PathBuf>,
    /// It was larger than [`MOST_KEPT`], and no copy of it was kept: a rewind cannot bring it back, and leaves it as it is.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub large: bool,
}

impl Saved {
    fn of(path: &Path, copy: Option<String>) -> Saved {
        Saved { path: path.to_path_buf(), copy, real: crate::safety::real_path(path), large: false }
    }

    /// Whether the path leads somewhere else than when it was saved. One saved before that was kept has no "then" to compare with: a link or a junction on its way now is taken to lead
    /// elsewhere, as nothing says it did not.
    fn leads_elsewhere(&self) -> bool {
        // (exactly: both are the names the file system gave, so the same place reads the same, and any difference, of case or of anything
        // else, is taken for somewhere else: a name the comparison only thought equal must not keep a restore going through a new link)
        match &self.real {
            Some(then) => crate::safety::real_path(&self.path).is_none_or(|now| now != *then),
            None => has_a_link_on_its_way(&self.path),
        }
    }
}

/// A path as Windows compares names: each UTF-16 unit in the OS's invariant upper case (LCMapStringEx, LCMAP_UPPERCASE: the table NTFS and
/// CompareStringOrdinal's ignore-case compare by), a surrogate left as it is (that table has no entry for one). On an NTFS volume, every
/// BMP character's case partners and six beyond the BMP (1,229 pairs, each made as two files) were the same or apart for NTFS as for this
/// key. Rust's case mappings are newer than that table: one character at a time they joined 278 of the pairs NTFS keeps apart or parted
/// ones it joins (ı and I, ſ and S, µ and Μ, ǅ and Ǆ), and `to_lowercase` of the whole name made "İ" one with "i̇", so that of two files
/// Windows keeps apart, the edits and the commands kept one. If the OS does not map the name, it is its own key (two names stay two).
#[cfg(windows)]
fn path_key(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Globalization::{LCMapStringEx, LCMAP_UPPERCASE, LOCALE_NAME_INVARIANT};
    let units: Vec<u16> = path.as_os_str().encode_wide().map(|unit| if unit == u16::from(b'/') { u16::from(b'\\') } else { unit }).collect();
    let (Ok(length), false) = (i32::try_from(units.len()), units.is_empty()) else { return units };
    let mut upper = vec![0u16; units.len()];
    // SAFETY: both buffers hold `length` units; the invariant locale and no version or sort handle.
    let written = unsafe {
        LCMapStringEx(LOCALE_NAME_INVARIANT, LCMAP_UPPERCASE, units.as_ptr(), length, upper.as_mut_ptr(), length, std::ptr::null(),
                      std::ptr::null(), 0)
    };
    if written != length {
        return units;
    }
    units.iter().zip(upper).map(|(&unit, upper)| if (0xD800..=0xDFFF).contains(&unit) { unit } else { upper }).collect()
}

/// Elsewhere: each character upper-cased one for one, a character whose upper case is more than one left as it is.
#[cfg(not(windows))]
fn path_key(path: &Path) -> String {
    path.to_string_lossy().replace('/', "\\").chars().map(|c| {
        let mut upper = c.to_uppercase();
        match (upper.next(), upper.next()) {
            (Some(one), None) => one,
            _ => c,
        }
    }).collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Turn {
    pub id: u64,
    pub title: String,
    pub at: String,
    /// Where the conversation stood when the turn began; none once that place is gone (compacted, or rewound past).
    pub message: Option<usize>,
    pub files: Vec<Saved>,
    /// What its commands made or changed, of the files it did not save itself.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commanded: Vec<Touched>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Restored {
    pub written: Vec<PathBuf>,
    pub removed: Vec<PathBuf>,
    pub failed: Vec<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Index {
    next_copy: u64,
    turns: Vec<Turn>,
}

pub struct Checkpoints {
    folder: PathBuf,
    index: Index,
    /// The session: the index is sealed when its file is (the turns' titles are the first words of what the person asked, so the index is sealed whole as the notes are), and whichever form the
    /// file has when it is written, as every conversation may be changed to the other while this one is open. The copies of files are not: they are the workspace's own files, which lie in it in the clear.
    session: PathBuf,
}

/// The index as it is on the disk: sealed, or plain JSON.
fn index_bytes(sealed: Option<&crate::session::Sealed>, text: &str) -> Vec<u8> {
    match sealed {
        Some(sealed) => sealed.seal_marked("index", INDEX, text.as_bytes()),
        None => text.as_bytes().to_vec(),
    }
}

/// An index file's text. A sealed one opens with its session's key; none that does not.
fn index_text(sealed: Option<&crate::session::Sealed>, bytes: &[u8]) -> Option<String> {
    if bytes.starts_with(crate::session::SEALED_MARK) {
        return String::from_utf8(sealed?.open_marked("index", INDEX, bytes)?).ok();
    }
    String::from_utf8(bytes.to_vec()).ok()
}

fn write_index(folder: &Path, bytes: &[u8]) -> Result<(), String> {
    std::fs::create_dir_all(folder).map_err(|error| format!("{}: {error}", folder.display()))?;
    let partial = folder.join("index.partial");
    // (on the disk before it takes the place: after a power cut, a rename that got there without its bytes leaves no turns to go back to)
    std::fs::File::create(&partial).and_then(|mut out| {
        std::io::Write::write_all(&mut out, bytes)?;
        out.sync_all()
    }).map_err(|error| format!("{}: {error}", partial.display()))?;
    std::fs::rename(&partial, folder.join(INDEX)).map_err(|error| format!("{}: {error}", folder.display()))
}

/// A session's index put in the form of the session's new file: sealed, or plain. Done when every session is changed to the other, with the session's own file as it was and as it is.
pub(crate) fn reseal_index(session: &Path, from: Option<&crate::session::Sealed>, to: Option<&crate::session::Sealed>) -> Result<(), String> {
    let folder = folder_of(session);
    let bytes = match std::fs::read(folder.join(INDEX)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("{}: {error}", folder.display())),
    };
    let text = index_text(from, &bytes).ok_or_else(|| format!("{}: the index of this session's checkpoints does not open", folder.display()))?;
    let now = index_bytes(to, &text);
    if now == bytes {
        return Ok(());
    }
    write_index(&folder, &now)
}

/// Whether the path, or any folder on the way to it, is a link or a junction (`is_symlink` is true of a junction on Windows too), looked at and not gone through.
fn has_a_link_on_its_way(path: &Path) -> bool {
    path.ancestors().any(|place| std::fs::symlink_metadata(place).is_ok_and(|what| what.file_type().is_symlink()))
}

fn folder_of(session: &Path) -> PathBuf {
    session.with_extension("checkpoints")
}

/// A kept copy in a file's place: copied beside it whole, then put in its place, as an edit is. Copied straight over it, a rewind that
/// failed on the way (a full disk, the app ended) left the file cut or empty. The folders from `root` to it are held while it is written, and
/// those it lacks are made (`held_way`): a command may have made one a junction to anywhere.
pub(crate) fn put_back(root: &Path, copy: &Path, path: &Path) -> std::io::Result<()> {
    let way = crate::held_way::hold(root, path.parent().unwrap_or(root), true).map_err(std::io::Error::other)?;
    let beside = crate::tools::written_beside(path);
    // (on the disk before it takes the place: a power cut just after would otherwise leave the person's file as zeros)
    crate::held_way::write_new(way.as_ref(), &beside, |out| std::io::copy(&mut std::fs::File::open(copy)?, out).map(|_| ()))?;
    crate::held_way::into_place(&beside, path, path.exists()).inspect_err(|_| {
        let _ = crate::held_way::remove(way.as_ref(), &beside);
    })
}

/// With a session that is deleted.
pub fn remove_for(session: &Path) -> Result<(), String> {
    for folder in [crate::images::folder_of(session), crate::baseline::folder_of(session), folder_of(session)] {
        removal_result(&folder, std::fs::remove_dir_all(&folder))?;
    }
    let trace = crate::trajectory::file_of(session);
    removal_result(&trace, std::fs::remove_file(&trace))?;
    for (_, helper) in crate::session::helpers_of(session) {
        removal_result(&helper, std::fs::remove_file(&helper))?;
    }
    Ok(())
}

fn removal_result(path: &Path, result: std::io::Result<()>) -> Result<(), String> {
    match result {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(format!("{}: {error}", path.display())),
        _ => Ok(()),
    }
}

#[derive(Debug)]
pub enum DeleteError {
    Conversation(String),
    RemainingFiles(String),
}

/// Delete the conversation first. If it is locked, all data needed to reopen or restore it stays in place.
pub fn delete_session(session: &Path) -> Result<(), DeleteError> {
    removal_result(session, std::fs::remove_file(session)).map_err(DeleteError::Conversation)?;
    remove_for(session).map_err(DeleteError::RemainingFiles)
}

/// Retry the Windows app's cleanup of an already deleted session. If its name has been taken again,
/// leave the replacement and its companions together and return false.
#[cfg(windows)]
pub fn remove_remaining_if_absent(session: &Path) -> Result<bool, String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;
    // Reserve the name through cleanup so a new session cannot acquire these files mid-operation.
    // Windows removes only this empty reservation on close, including if the app exits.
    let _reservation = match std::fs::OpenOptions::new().write(true).create_new(true).share_mode(0).custom_flags(FILE_FLAG_DELETE_ON_CLOSE).open(session) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(error) => return Err(format!("{}: {error}", session.display())),
    };
    remove_for(session)?;
    Ok(true)
}

/// One more than the largest `N` of the `N.bin` copies in a folder: where the numbering goes on when the index that held it is not there to say.
fn after_the_last_copy(folder: &Path) -> u64 {
    std::fs::read_dir(folder).into_iter().flatten().flatten()
        .filter_map(|entry| entry.file_name().to_str()?.strip_suffix(".bin")?.parse::<u64>().ok())
        .max().map_or(0, |last| last + 1)
}

/// Whether two files hold the same bytes: their sizes first, then block by block, so that two files that differ early are told apart by reading no more than that, and no file is read whole.
fn same_bytes(a: &Path, b: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let (mut one, mut other) = (std::fs::File::open(a)?, std::fs::File::open(b)?);
    if one.metadata()?.len() != other.metadata()?.len() {
        return Ok(false);
    }
    let (mut first, mut second) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let count = one.read(&mut first)?;
        if count == 0 {
            return Ok(true);
        }
        other.read_exact(&mut second[..count])?;
        if first[..count] != second[..count] {
            return Ok(false);
        }
    }
}

/// Whether a kept copy is what a power cut leaves of a file written just before it: its length, and only zeros. A block at a time, as a copy may be large.
fn left_as_zeros(path: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut block = vec![0u8; 64 * 1024];
    let mut any = false;
    loop {
        let count = file.read(&mut block)?;
        if count == 0 {
            return Ok(any);
        }
        if block[..count].iter().any(|&byte| byte != 0) {
            return Ok(false);
        }
        any = true;
    }
}

/// `from` as a new file at `to`, streamed, and never over one that is there: a copy that was kept is the only one there is of what it held.
fn copy_new(from: &Path, to: &Path) -> std::io::Result<u64> {
    let mut source = std::fs::File::open(from)?;
    let mut copy = std::fs::OpenOptions::new().write(true).create_new(true).open(to)?;
    // (on the disk before the index, which is flushed, names it: a power cut would otherwise leave a copy of zeros that a rewind puts back)
    let written = std::io::copy(&mut source, &mut copy).and_then(|count| copy.sync_all().map(|()| count));
    if written.is_err() {
        drop(copy);
        let _ = std::fs::remove_file(to);
    }
    written
}

impl Checkpoints {
    /// A session's, as far as it got. A damaged index means nothing can be undone, not that the session cannot go on: it is put aside under another name, so that the copies it
    /// named can still be found, and none of them is written over by what comes next.
    pub fn open(session: &Path) -> Checkpoints {
        let folder = folder_of(session);
        let sealed = crate::session::sealed_of(session).ok().flatten();
        let text = std::fs::read(folder.join(INDEX)).ok().and_then(|bytes| index_text(sealed.as_ref(), &bytes));
        let parsed = text.as_ref().and_then(|text| serde_json::from_str::<Index>(text).ok());
        if parsed.is_none() && folder.join(INDEX).exists() {
            let aside = folder.join(format!("index.damaged-{}.json", chrono::Local::now().format("%Y%m%d-%H%M%S")));
            let _ = std::fs::rename(folder.join(INDEX), aside);
        }
        let mut index = parsed.unwrap_or_default();
        // (what the index said it had come to may be less than what is there: the numbering goes on past every copy in the folder)
        index.next_copy = index.next_copy.max(after_the_last_copy(&folder));
        Checkpoints { folder, index, session: session.to_path_buf() }
    }

    fn save(&self) -> Result<(), String> {
        let text = serde_json::to_string(&self.index).map_err(|error| error.to_string())?;
        let sealed = crate::session::sealed_of(&self.session).map_err(|error| format!("{}: {error}", self.session.display()))?;
        write_index(&self.folder, &index_bytes(sealed.as_ref(), &text))
    }

    pub fn begin(&mut self, title: &str, at: &str, message: Option<usize>) -> Result<(), String> {
        let id = self.index.turns.last().map_or(1, |turn| turn.id + 1);
        self.index.turns.push(Turn { id, title: title.to_string(), at: at.to_string(), message, files: Vec::new(), commanded: Vec::new() });
        self.save()
    }

    /// Files a command of the turn made or changed: named with it, for its changes to show them, and not saved. One the turn saved itself, or named
    /// already, is left as it is (the first word on a file is what it was before the turn).
    pub fn commanded(&mut self, touched: Vec<Touched>) -> Result<(), String> {
        let Some(turn) = self.index.turns.last_mut() else { return Ok(()) };
        let key = |path: &Path| path_key(path);
        let mut added = false;
        for one in touched {
            let known = turn.files.iter().any(|saved| key(&saved.path) == key(&one.path)) || turn.commanded.iter().any(|named| key(&named.path) == key(&one.path));
            if !known {
                turn.commanded.push(one);
                added = true;
            }
        }
        if added { self.save() } else { Ok(()) }
    }

    fn copy_of(&mut self, path: &Path) -> Result<Saved, String> {
        if !path.exists() {
            return Ok(Saved::of(path, None));
        }
        // (too large to keep: the edit was asked about with that said, and a rewind says it cannot bring it back)
        if std::fs::metadata(path).is_ok_and(|found| found.len() > MOST_KEPT) {
            return Ok(Saved { large: true, ..Saved::of(path, None) });
        }
        std::fs::create_dir_all(&self.folder).map_err(|error| format!("{}: {error}", self.folder.display()))?;
        // A copy, not a read: the file may be larger than this machine's memory. Never over one that is there: the next name that is free.
        loop {
            let name = format!("{}.bin", self.index.next_copy);
            self.index.next_copy += 1;
            match copy_new(path, &self.folder.join(&name)) {
                Ok(_) => return Ok(Saved::of(path, Some(name))),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(format!("{}: {error}", path.display())),
            }
        }
    }

    /// Before an edit: what the files hold now, unless this turn already has them. The first copy is the one that counts.
    pub fn before_edit(&mut self, paths: &[PathBuf]) -> Result<(), String> {
        for path in paths {
            let wanted = path_key(path);
            let known = self.index.turns.last().is_some_and(|turn| turn.files.iter().any(|saved| path_key(&saved.path) == wanted));
            if known || self.index.turns.is_empty() {
                continue;
            }
            let saved = self.copy_of(path)?;
            self.index.turns.last_mut().expect("there is a turn").files.push(saved);
            self.save()?;
        }
        Ok(())
    }

    pub fn turns(&self) -> &[Turn] {
        &self.index.turns
    }

    pub fn turn(&self, id: u64) -> Option<&Turn> {
        self.index.turns.iter().find(|turn| turn.id == id)
    }

    /// What going back to a turn's beginning would change: each file with what it held then.
    fn plan(&self, id: u64) -> Vec<Saved> {
        let mut seen = HashSet::new();
        let mut plan = Vec::new();
        for turn in self.index.turns.iter().filter(|turn| turn.id >= id) {
            for saved in &turn.files {
                if seen.insert(path_key(&saved.path)) {
                    plan.push(saved.clone());
                }
            }
        }
        plan
    }

    pub fn files_after(&self, id: u64) -> Vec<PathBuf> {
        self.plan(id).into_iter().map(|saved| saved.path).collect()
    }

    /// What the agent changed in this session, where git cannot say: each file against its first copy. Whether a file changed is told by its bytes, sizes first and then block by block, with
    /// no whole-file read; what is shown of the change is the text as the agent reads files (UTF-16, UTF-8, Shift_JIS). A file over what is read for a comparison (as `baseline` has it) or a binary
    /// one is said to have changed, with no diff.
    pub fn session_changes(&self, workspace: &Path) -> Vec<FileChange> {
        self.session_changes_matching(workspace, crate::baseline::MOST_READ, |_| true)
    }

    /// Select workspace-relative paths before opening files or rendering their patches.
    pub(crate) fn session_changes_matching(&self, workspace: &Path, most_read: u64, wanted: impl Fn(&Path) -> bool) -> Vec<FileChange> {
        // (each file from the first word on it: what the agent saved, or what a command did to it, turn by turn)
        let key = |path: &Path| path_key(path);
        let mut seen = HashSet::new();
        let mut first: Vec<Result<Saved, &Touched>> = Vec::new();
        for turn in &self.index.turns {
            for saved in &turn.files {
                if seen.insert(key(&saved.path)) {
                    first.push(Ok(saved.clone()));
                }
            }
            for touched in &turn.commanded {
                if seen.insert(key(&touched.path)) {
                    first.push(Err(touched));
                }
            }
        }
        first.into_iter().filter_map(|first| {
            let path = match &first { Ok(saved) => &saved.path, Err(touched) => &touched.path };
            if !wanted(path.strip_prefix(workspace).unwrap_or(path)) {
                return None;
            }
            let now = std::fs::metadata(path).ok().filter(std::fs::Metadata::is_file).map(|_| path.clone());
            match first {
                Ok(saved) => self.change_of(&saved, now, workspace, most_read),
                Err(touched) => self.touched_change(touched, now, workspace, most_read),
            }
        }).collect()
    }

    /// A file a command touched, from before the command to `after`: made, what it holds; changed, that it changed, with no text (what it was is not
    /// saved).
    fn touched_change(&self, touched: &Touched, after: Option<PathBuf>, workspace: &Path, most_read: u64) -> Option<FileChange> {
        if touched.made {
            return self.change_of(&Saved { path: touched.path.clone(), copy: None, real: None, large: false }, after, workspace, most_read);
        }
        Some(FileChange::without_diff(&touched.path.strip_prefix(workspace).unwrap_or(&touched.path).display().to_string()))
    }

    /// What turn `id`'s edits changed, for the card under its answer: each file the turn saved, against what it held when the next turn that saved
    /// it began (that turn's copy), or now when none did. Told as [`Checkpoints::session_changes`] tells a change. None for a turn that is not
    /// here, and none of a file that came back to what it was.
    pub fn turn_changes(&self, id: u64, workspace: &Path) -> Vec<FileChange> {
        self.turn_changes_within(id, workspace, crate::baseline::MOST_READ)
    }

    fn turn_changes_within(&self, id: u64, workspace: &Path, most_read: u64) -> Vec<FileChange> {
        let Some(at) = self.index.turns.iter().position(|turn| turn.id == id) else { return Vec::new() };
        let turns = &self.index.turns;
        // (a file after the turn: as the next turn that saved it found it, or as it is now)
        let after = |path: &Path| {
            let wanted = path_key(path);
            match turns[at + 1..].iter().find_map(|turn| turn.files.iter().find(|next| path_key(&next.path) == wanted)) {
                Some(next) => next.copy.as_ref().map(|copy| self.folder.join(copy)),
                None => std::fs::metadata(path).ok().filter(std::fs::Metadata::is_file).map(|_| path.to_path_buf()),
            }
        };
        let saved = turns[at].files.iter().filter_map(|saved| self.change_of(saved, after(&saved.path), workspace, most_read));
        let touched = turns[at].commanded.iter().filter_map(|touched| self.touched_change(touched, after(&touched.path), workspace, most_read));
        saved.chain(touched).collect()
    }

    /// A saved file's change from its copy to `after` (the file as it is now, or a later copy; none: it was not there), or none when the bytes are
    /// the same. Whether it changed is told by its bytes, sizes first and then block by block, with no whole-file read; what is shown of the change
    /// is the text as the agent reads files. A file over `most_read` or a binary one is said to have changed, with no diff.
    fn change_of(&self, saved: &Saved, after: Option<PathBuf>, workspace: &Path, most_read: u64) -> Option<FileChange> {
        let before = saved.copy.as_ref().map(|copy| self.folder.join(copy));
        let changed = match (&before, &after) {
            (None, None) => false,
            (None, Some(_)) | (Some(_), None) => true,
            // (a copy that cannot be read to compare is not one that proves it the same)
            (Some(before), Some(after)) => !same_bytes(before, after).unwrap_or(false),
        };
        if !changed {
            return None;
        }
        let name = saved.path.strip_prefix(workspace).unwrap_or(&saved.path).display().to_string();
        let size = |path: &Option<PathBuf>| path.as_ref().and_then(|path| std::fs::metadata(path).ok()).map(|data| data.len());
        if size(&before).is_some_and(|size| size > most_read) || size(&after).is_some_and(|size| size > most_read) {
            return Some(FileChange::without_diff(&name));
        }
        let read = |path: &Option<PathBuf>| path.as_ref().map(|path| std::fs::read(path).ok());
        let (before_bytes, after_bytes) = (read(&before), read(&after));
        // (a file that is there and cannot be read now is a change whose words are not known)
        if matches!(before_bytes, Some(None)) || matches!(after_bytes, Some(None)) {
            return Some(FileChange::without_diff(&name));
        }
        let text = |bytes: Option<Option<Vec<u8>>>| -> Result<Option<String>, ()> {
            match bytes.flatten() {
                None => Ok(None),
                Some(bytes) => crate::tools::text_of_file(&bytes).map(|(text, _)| Some(text)).ok_or(()),
            }
        };
        Some(match (text(before_bytes), text(after_bytes)) {
            (Ok(before), Ok(after)) => FileChange::between(&name, before.as_deref(), after.as_deref()),
            _ => FileChange::without_diff(&name),
        })
    }

    /// Back to a turn's beginning. What is there now is saved first: a rewind can itself be rewound.
    /// `workspace`: the root the files are written and deleted under, as the person, with the folders on the way held (`held_way`).
    pub fn restore(&mut self, workspace: &Path, id: u64, at: &str) -> Restored {
        self.restore_with(workspace, id, at, &mut || {})
    }

    /// Whether a file is still as the rewind saw it when it kept a copy of what it held: absent if it was, else the same bytes as that copy.
    fn as_kept(&self, seen: &Saved) -> bool {
        match &seen.copy {
            None => std::fs::symlink_metadata(&seen.path).is_err(),
            Some(copy) => same_bytes(&self.folder.join(copy), &seen.path).unwrap_or(false),
        }
    }

    /// `between` is called when the copies are kept and before any file is written: a test's way to make the person, or a command, write in between.
    fn restore_with(&mut self, workspace: &Path, id: u64, at: &str, between: &mut dyn FnMut()) -> Restored {
        let plan = self.plan(id);
        let mut restored = Restored::default();
        if plan.is_empty() {
            return restored;
        }
        let title = self.turn(id).map_or(String::new(), |turn| turn.title.clone());
        let mut keep = Vec::new();
        for saved in &plan {
            if saved.leads_elsewhere() {
                restored.failed.push(Checkpoints::leads_elsewhere_words(saved));
                continue;
            }
            if saved.large {
                restored.failed.push(format!("{}: it was larger than 256 MB when it was changed, so no copy of it was kept, and it was left as it is", saved.path.display()));
                continue;
            }
            match self.copy_of(&saved.path) {
                // (what is there now cannot be kept before it is written over: it is left as it is)
                Ok(current) if current.large => {
                    restored.failed.push(format!("{}: it is larger than 256 MB now, so no copy of it could be kept before the rewind, and it was left as it is", saved.path.display()));
                }
                Ok(current) => keep.push(current),
                Err(error) => {
                    // Without a copy of what is there, it is not overwritten.
                    restored.failed.push(error);
                }
            }
        }
        let kept: HashSet<_> = keep.iter().map(|saved| path_key(&saved.path)).collect();
        let keep_seen = keep.clone();
        let next = self.index.turns.last().map_or(1, |turn| turn.id + 1);
        self.index.turns.push(Turn { id: next, title: format!("Before the rewind to: {title}"), at: at.to_string(), message: None, files: keep, commanded: Vec::new() });
        if let Err(error) = self.save() {
            restored.failed.push(error);
            return restored;
        }
        between();
        for saved in plan.iter().filter(|saved| kept.contains(&path_key(&saved.path))) {
            // Nothing is written over what came after the copy was kept, and nothing is taken away that was not there to take: it is left, and said.
            let wanted = path_key(&saved.path);
            let seen = keep_seen.iter().find(|seen| path_key(&seen.path) == wanted).expect("every file that is written was kept");
            if saved.leads_elsewhere() {
                restored.failed.push(Checkpoints::leads_elsewhere_words(saved));
                continue;
            }
            if !self.as_kept(seen) {
                restored.failed.push(format!("{}: it changed while the rewind was under way, so it was left as it is", saved.path.display()));
                continue;
            }
            match &saved.copy {
                Some(copy) => {
                    // (zeros put back would be the person's file lost: it is left as it is, and said)
                    if left_as_zeros(&self.folder.join(copy)).unwrap_or(false) {
                        restored.failed.push(format!("{}: the copy kept of it is only zeros, as a power cut leaves a file written just before it, so it was left as it is", saved.path.display()));
                        continue;
                    }
                    match put_back(workspace, &self.folder.join(copy), &saved.path) {
                        Ok(()) => restored.written.push(saved.path.clone()),
                        Err(error) => restored.failed.push(format!("{}: {error}", saved.path.display())),
                    }
                }
                // (what is not there has nothing to take away; what is, is taken away with the folders on its way held)
                None if std::fs::symlink_metadata(&saved.path).is_err() => {}
                None => match crate::held_way::hold(workspace, saved.path.parent().unwrap_or(workspace), false) {
                    Err(error) => restored.failed.push(error),
                    Ok(way) => match crate::held_way::remove(way.as_ref(), &saved.path) {
                        Ok(()) => restored.removed.push(saved.path.clone()),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => restored.failed.push(format!("{}: {error}", saved.path.display())),
                    },
                },
            }
        }
        restored
    }

    fn leads_elsewhere_words(saved: &Saved) -> String {
        if saved.real.is_some() {
            format!("{}: a link on its way leads somewhere else than when it was saved, so nothing was put there", saved.path.display())
        } else {
            format!("{}: a link or junction is on its way, and this record, from before they were looked at, does not say where the path led when it was saved, so nothing was put there", saved.path.display())
        }
    }

    /// The conversation before `from` is all that remains: later turns can go back in their files only.
    pub fn conversation_cut(&mut self, from: usize) {
        for turn in &mut self.index.turns {
            if turn.message.is_some_and(|message| message >= from) {
                turn.message = None;
            }
        }
        let _ = self.save();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        file: PathBuf,
        other: PathBuf,
        marks: Checkpoints,
    }

    fn fixture() -> Fixture {
        let dir = crate::in_container::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        let other = dir.path().join("b.txt");
        let marks = Checkpoints::open(&dir.path().join("session.jsonl"));
        Fixture { _dir: dir, file, other, marks }
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    /// Decides: two names are one key where NTFS takes them for the same entry and two where it keeps two (each pair made as two
    /// files on an NTFS volume: the case partners Rust's newer case mappings join or part otherwise, a character beyond the BMP, and ones
    /// that differ only in ASCII case or in their separators).
    #[cfg(windows)]
    #[test]
    fn names_are_one_key_where_ntfs_takes_them_for_one_file() {
        let same = |a: &str, b: &str| path_key(Path::new(a)) == path_key(Path::new(b));
        for (a, b) in [("\u{130}.txt", "i\u{307}.txt"), ("\u{131}.txt", "I.txt"), ("\u{17F}.txt", "S.txt"), ("\u{B5}.txt", "\u{39C}.txt"),
                       ("\u{1C5}.txt", "\u{1C4}.txt"), ("\u{261}.txt", "\u{A7AC}.txt"), ("\u{10428}.txt", "\u{10400}.txt")] {
            assert!(!same(a, b), "{a:?} and {b:?} are two files on NTFS");
        }
        for (a, b) in [("Sample.txt", "sAmPle.txt"), ("src/a.rs", "SRC\\A.RS"), ("\u{3B1}.txt", "\u{391}.txt"), ("\u{E9}.txt", "\u{C9}.txt")] {
            assert!(same(a, b), "{a:?} and {b:?} are one file on NTFS");
        }
    }

    /// Decides: of two files Windows keeps apart that a case-folded key joined ("İ.txt" and "i̇.txt" for `to_lowercase`, "ı.txt" and
    /// "I.txt" for a character's own upper case), the session's changes keep both, one saved by an edit and one named by a command, and a name
    /// differing only in ASCII case is still the file it names.
    #[cfg(windows)]
    #[test]
    fn two_files_windows_keeps_apart_stay_two_in_the_changes() {
        let mut f = fixture();
        let root = f.file.parent().unwrap().to_path_buf();
        let dotted = root.join("\u{130}.txt");
        let combined = root.join("i\u{307}.txt");
        let dotless = root.join("\u{131}.txt");
        let capital = root.join("I.txt");
        for path in [&dotted, &combined, &dotless, &capital] {
            std::fs::write(path, "before").unwrap();
        }
        assert_eq!(std::fs::read_dir(&root).unwrap().filter(|entry| entry.as_ref().unwrap().file_name().to_string_lossy().ends_with(".txt")).count(), 4,
                   "NTFS keeps all four names");
        f.marks.begin("edit", "t", None).unwrap();
        f.marks.before_edit(&[dotted.clone(), dotless.clone()]).unwrap();
        f.marks.commanded(vec![Touched { path: combined.clone(), made: true }, Touched { path: capital.clone(), made: true },
                               Touched { path: root.join("\u{130}.TXT"), made: false }]).unwrap();
        for path in [&dotted, &combined, &dotless, &capital] {
            std::fs::write(path, "after").unwrap();
        }
        let mut paths: Vec<String> = f.marks.session_changes(&root).iter().map(|change| change.path.clone()).collect();
        paths.sort();
        let mut expected = vec!["\u{130}.txt".to_string(), "i\u{307}.txt".to_string(), "\u{131}.txt".to_string(), "I.txt".to_string()];
        expected.sort();
        assert_eq!(paths, expected);
    }

    #[cfg(windows)]
    #[test]
    fn deleting_a_locked_conversation_preserves_its_data_and_cleanup_can_be_retried() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let trace = crate::trajectory::file_of(&path);
        std::fs::write(&path, "chat").unwrap();
        std::fs::write(&trace, "trace").unwrap();
        let lock = |p: &Path| std::fs::OpenOptions::new().read(true).share_mode(0).open(p).unwrap();
        let held = lock(&path);
        assert!(matches!(delete_session(&path), Err(DeleteError::Conversation(_))));
        assert_eq!(std::fs::read_to_string(&trace).unwrap(), "trace");
        drop(held);
        let held = lock(&trace);
        assert!(matches!(delete_session(&path), Err(DeleteError::RemainingFiles(_))));
        assert!(!path.exists() && trace.exists());
        drop(held);
        delete_session(&path).unwrap();
        assert!(!trace.exists());
    }

    #[cfg(windows)]
    #[test]
    fn cleanup_of_a_deleted_session_preserves_a_restored_conversation_and_its_files() {
        let dir = crate::in_container::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let helper = crate::session::helper_file_of(&path, 1);
        std::fs::write(&path, b"restored conversation").unwrap();
        std::fs::write(&helper, b"restored helper").unwrap();
        assert!(!remove_remaining_if_absent(&path).unwrap());
        assert_eq!(read(&path), "restored conversation");
        assert_eq!(read(&helper), "restored helper");
        std::fs::remove_file(&path).unwrap();
        assert!(remove_remaining_if_absent(&path).unwrap());
        assert!(!path.exists() && !helper.exists());
    }

    /// A folder made a junction to somewhere else after its files were saved takes nothing a rewind would have put back, and loses
    /// nothing it would have taken away; the rest of the rewind goes on.
    #[cfg(windows)]
    #[test]
    fn a_rewind_puts_nothing_where_a_junction_now_leads() {
        let dir = crate::in_container::tempdir().unwrap();
        let (work, elsewhere) = (dir.path().join("work"), dir.path().join("elsewhere"));
        std::fs::create_dir_all(work.join("sub")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let (planted, made, plain) = (work.join("sub").join("run.bat"), work.join("sub").join("new.txt"), work.join("a.txt"));
        std::fs::write(&planted, "payload").unwrap();
        std::fs::write(&plain, "before").unwrap();
        let mut marks = Checkpoints::open(&dir.path().join("session.jsonl"));
        marks.begin("one", "t", Some(1)).unwrap();
        marks.before_edit(&[planted.clone(), made.clone(), plain.clone()]).unwrap();
        std::fs::write(&plain, "after").unwrap();
        // (what a command in the sandbox can do: the folder goes, and a junction to elsewhere takes its name)
        std::fs::remove_dir_all(work.join("sub")).unwrap();
        let status = std::process::Command::new("cmd").arg("/c").arg("mklink").arg("/J").arg(work.join("sub")).arg(&elsewhere).stdout(std::process::Stdio::null()).status().unwrap();
        assert!(status.success());
        std::fs::write(elsewhere.join("new.txt"), "theirs").unwrap();
        let restored = marks.restore(dir.path(), 1, "t");
        assert!(!elsewhere.join("run.bat").exists(), "nothing written through the junction");
        assert_eq!(read(&elsewhere.join("new.txt")), "theirs", "nothing removed through it");
        assert_eq!(read(&plain), "before", "the rest is rewound");
        assert_eq!(restored.failed.len(), 2, "{:?}", restored.failed);
        std::fs::remove_dir(work.join("sub")).unwrap();
    }

    /// The index is gone bad (a cut, a bad disk): it is kept aside and not written over, and none of the copies it named is overwritten by the next one.
    #[test]
    fn a_damaged_index_keeps_the_copies_it_named_and_is_put_aside() {
        let dir = crate::in_container::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
        std::fs::write(&a, "first").unwrap();
        std::fs::write(&b, "second").unwrap();
        let mut marks = Checkpoints::open(&session);
        marks.begin("one", "t", Some(1)).unwrap();
        marks.before_edit(&[a.clone(), b.clone()]).unwrap();
        let folder = folder_of(&session);
        assert_eq!((read(&folder.join("0.bin")), read(&folder.join("1.bin"))), ("first".to_string(), "second".to_string()));
        // (what a cut leaves)
        std::fs::write(folder.join(INDEX), "{\"next_copy\": 2, \"tur").unwrap();
        let mut again = Checkpoints::open(&session);
        assert!(again.turns().is_empty(), "nothing to go back to, and the session goes on");
        let aside: Vec<String> = std::fs::read_dir(&folder).unwrap().flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).filter(|name| name.starts_with("index.damaged-")).collect();
        assert_eq!(aside.len(), 1, "{aside:?}");
        assert!(!folder.join(INDEX).exists() || serde_json::from_str::<serde_json::Value>(&read(&folder.join(INDEX))).is_ok());
        let c = dir.path().join("c.txt");
        std::fs::write(&c, "third").unwrap();
        again.begin("two", "t", Some(2)).unwrap();
        again.before_edit(&[c.clone()]).unwrap();
        assert_eq!((read(&folder.join("0.bin")), read(&folder.join("1.bin"))), ("first".to_string(), "second".to_string()), "the copies of the history before it are still there");
        assert_eq!(read(&folder.join("2.bin")), "third", "and the new one has a name of its own");
        assert_eq!(read(&folder.join(&aside[0])), "{\"next_copy\": 2, \"tur", "the damaged index is kept as it was");
    }

    /// A copy never goes over a file that is there, whatever the numbering says.
    #[test]
    fn a_copy_takes_the_next_name_that_is_free() {
        let dir = crate::in_container::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let folder = folder_of(&session);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("0.bin"), "old zero").unwrap();
        std::fs::write(folder.join("1.bin"), "old one").unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "now").unwrap();
        // (an index that says nothing of them)
        let mut marks = Checkpoints { folder: folder.clone(), index: Index::default(), session: session.clone() };
        marks.begin("one", "t", Some(1)).unwrap();
        marks.before_edit(&[file]).unwrap();
        assert_eq!((read(&folder.join("0.bin")), read(&folder.join("1.bin")), read(&folder.join("2.bin"))), ("old zero".to_string(), "old one".to_string(), "now".to_string()));
    }

    #[test]
    fn a_directory_filter_selects_saved_and_commanded_files_by_path_component() {
        let mut f = fixture();
        let root = f.file.parent().unwrap();
        let src = root.join("src");
        std::fs::create_dir(&src).unwrap();
        let kept = src.join("saved.txt");
        let command = src.join("command.txt");
        let outside = root.join("src-extra.txt");
        f.marks.begin("edit", "t", None).unwrap();
        f.marks.before_edit(&[kept.clone(), outside.clone()]).unwrap();
        f.marks.commanded(vec![Touched { path: command.clone(), made: true }]).unwrap();
        for path in [kept, command, outside] {
            std::fs::write(path, "new").unwrap();
        }
        let changes = f.marks.session_changes_matching(root, crate::baseline::MOST_READ, |path| path.starts_with("src"));
        let paths: Vec<_> = changes.iter().map(|change| Path::new(&change.path)).collect();
        assert_eq!(paths, [Path::new("src/saved.txt"), Path::new("src/command.txt")]);
        assert_eq!(f.marks.session_changes(root).len(), 3);
    }

    /// Two Shift_JIS files that differ, and that the lossy text of both is the same for (every byte of both is a bad UTF-8 byte), are told apart, and shown as they read.
    #[test]
    fn two_shift_jis_versions_that_differ_are_told_apart() {
        let mut f = fixture();
        // ("日語" and "旅上": four bytes each, none of them a character of UTF-8)
        std::fs::write(&f.file, [0x93, 0xFA, 0x8C, 0xEA]).unwrap();
        f.marks.begin("one", "t", Some(1)).unwrap();
        f.marks.before_edit(&[f.file.clone()]).unwrap();
        std::fs::write(&f.file, [0x97, 0xB7, 0x8F, 0xE3]).unwrap();
        let changes = f.marks.session_changes(f.file.parent().unwrap());
        assert_eq!(changes.len(), 1, "a changed file is not called unchanged");
        assert!(changes[0].diff.contains("-日語") && changes[0].diff.contains("+旅上"), "{}", changes[0].diff);
        // (the same bytes written again are no change)
        std::fs::write(&f.file, [0x93, 0xFA, 0x8C, 0xEA]).unwrap();
        assert!(f.marks.session_changes(f.file.parent().unwrap()).is_empty());
    }

    /// A file larger than what is read for a comparison is reported changed with no diff, found changed by its bytes and not by reading it; a binary one too.
    #[test]
    fn a_large_file_and_a_binary_one_are_reported_changed_with_no_diff() {
        let mut f = fixture();
        let big = f.file.clone();
        std::fs::write(&big, "line\n".repeat(20_000)).unwrap();
        std::fs::write(&f.other, [b'M', b'Z', 0, 0, 1, 2, 3]).unwrap();
        f.marks.begin("one", "t", Some(1)).unwrap();
        f.marks.before_edit(&[big.clone(), f.other.clone()]).unwrap();
        std::fs::write(&big, format!("{}last\n", "line\n".repeat(19_999))).unwrap();
        std::fs::write(&f.other, [b'M', b'Z', 0, 0, 1, 2, 4]).unwrap();
        let root = big.parent().unwrap();
        let small_cap = f.marks.session_changes_matching(root, 1024, |_| true);
        assert_eq!(small_cap.len(), 2, "both are changed");
        assert!(small_cap.iter().all(|change| change.diff.is_empty() && change.added == 0), "{small_cap:?}");
        let whole = f.marks.session_changes(root);
        let (text, binary) = (whole.iter().find(|change| change.path == "a.txt").unwrap(), whole.iter().find(|change| change.path == "b.txt").unwrap());
        assert!(text.diff.contains("+last") && text.added == 1, "within the cap it is shown");
        assert!(binary.diff.is_empty(), "a binary is not");
    }

    /// Two files are told apart by their size, or by the first block that differs, and the same bytes are the same.
    #[test]
    fn two_files_are_compared_by_size_and_then_by_blocks() {
        let dir = crate::in_container::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        let body = vec![7u8; 200_000];
        std::fs::write(&a, &body).unwrap();
        std::fs::write(&b, &body).unwrap();
        assert!(same_bytes(&a, &b).unwrap());
        let mut later = body.clone();
        later[150_000] = 8;
        std::fs::write(&b, &later).unwrap();
        assert!(!same_bytes(&a, &b).unwrap(), "a difference in a later block");
        std::fs::write(&b, &body[..199_999]).unwrap();
        assert!(!same_bytes(&a, &b).unwrap(), "a different size");
        assert!(same_bytes(&a, &dir.path().join("none")).is_err());
    }

    /// What is written between the rewind's two looks is not written over, nor taken away: the file is left as the person made it, and the rewind says so. The rest goes on.
    #[test]
    fn a_file_changed_between_the_rewinds_passes_is_left_and_said() {
        let mut f = fixture();
        let created = f.file.with_file_name("created.txt");
        std::fs::write(&f.file, "before").unwrap();
        std::fs::write(&f.other, "other before").unwrap();
        f.marks.begin("one", "t", Some(1)).unwrap();
        // (a.txt is edited, b.txt too, and created.txt did not exist when the turn began and is not made by it)
        f.marks.before_edit(&[f.file.clone(), f.other.clone(), created.clone()]).unwrap();
        std::fs::write(&f.file, "the agent's").unwrap();
        std::fs::write(&f.other, "the agent's too").unwrap();
        let (file, created_now) = (f.file.clone(), created.clone());
        let restored = f.marks.restore_with(f._dir.path(), 1, "t", &mut || {
            std::fs::write(&file, "the person's own, a moment ago").unwrap();
            std::fs::write(&created_now, "theirs").unwrap();
        });
        assert_eq!(read(&f.file), "the person's own, a moment ago", "not written over");
        assert_eq!(read(&created), "theirs", "not removed, as it was not there when the copies were kept");
        assert_eq!(read(&f.other), "other before", "the rest of the rewind goes on");
        assert_eq!(restored.failed.len(), 2, "{:?}", restored.failed);
        assert!(restored.failed.iter().all(|why| why.contains("changed while the rewind was under way")), "{:?}", restored.failed);
        assert_eq!(restored.written, [f.other.clone()]);
        // (and what the rewind left is what a later rewind can bring back: the copies were kept before the person's own were written)
        assert!(restored.removed.is_empty());
    }

    /// A record from before the link guard has no place to compare with: a junction on its way now is not written through.
    #[cfg(windows)]
    #[test]
    fn an_older_record_is_not_written_through_a_junction_that_is_there_now() {
        let dir = crate::in_container::tempdir().unwrap();
        let (work, elsewhere) = (dir.path().join("work"), dir.path().join("elsewhere"));
        std::fs::create_dir_all(work.join("sub")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let (planted, plain) = (work.join("sub").join("run.bat"), work.join("a.txt"));
        std::fs::write(&planted, "payload").unwrap();
        std::fs::write(&plain, "before").unwrap();
        let mut marks = Checkpoints::open(&dir.path().join("session.jsonl"));
        marks.begin("one", "t", Some(1)).unwrap();
        marks.before_edit(&[planted.clone(), plain.clone()]).unwrap();
        std::fs::write(&plain, "after").unwrap();
        // (a record as it was written before `real` was kept)
        for turn in &mut marks.index.turns {
            for saved in &mut turn.files {
                saved.real = None;
            }
        }
        std::fs::remove_dir_all(work.join("sub")).unwrap();
        let status = std::process::Command::new("cmd").arg("/c").arg("mklink").arg("/J").arg(work.join("sub")).arg(&elsewhere).stdout(std::process::Stdio::null()).status().unwrap();
        assert!(status.success());
        let restored = marks.restore(dir.path(), 1, "t");
        assert!(!elsewhere.join("run.bat").exists(), "nothing written through the junction");
        assert_eq!(read(&plain), "before", "the rest is rewound");
        assert_eq!(restored.failed.len(), 1, "{:?}", restored.failed);
        assert!(restored.failed[0].contains("this record"), "{:?}", restored.failed);
        std::fs::remove_dir(work.join("sub")).unwrap();
    }

    /// A path with no link on its way is no concern of the guard's, whether its record says where it led or not.
    #[test]
    fn a_plain_path_has_no_link_on_its_way() {
        let dir = crate::in_container::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a").join("b")).unwrap();
        assert!(!has_a_link_on_its_way(&dir.path().join("a").join("b").join("c.txt")));
        let record = Saved { path: dir.path().join("a").join("b").join("c.txt"), copy: None, real: None, large: false };
        assert!(!record.leads_elsewhere());
    }

    /// A file that cannot take what a rewind puts back is as it was, with nothing left beside it, and the rewind says so.
    #[test]
    fn a_file_a_rewind_cannot_write_is_as_it_was() {
        let mut f = fixture();
        std::fs::write(&f.file, "before").unwrap();
        f.marks.begin("one", "t", Some(1)).unwrap();
        f.marks.before_edit(&[f.file.clone()]).unwrap();
        std::fs::write(&f.file, "after").unwrap();
        let mut locked = std::fs::metadata(&f.file).unwrap().permissions();
        locked.set_readonly(true);
        std::fs::set_permissions(&f.file, locked.clone()).unwrap();
        let restored = f.marks.restore(f._dir.path(), 1, "t");
        locked.set_readonly(false);
        std::fs::set_permissions(&f.file, locked).unwrap();
        assert_eq!((read(&f.file), restored.failed.len()), ("after".to_string(), 1), "{:?}", restored.failed);
        let left: Vec<String> = std::fs::read_dir(f.file.parent().unwrap()).unwrap().flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).filter(|name| name.contains("dogmind-edit")).collect();
        assert!(left.is_empty(), "{left:?}");
    }

    /// A file larger than a rewind keeps a copy of is not copied, and a rewind leaves it as it is and says so; a file that has grown past it since is not
    /// written over either, as nothing could be kept of it first.
    #[test]
    fn a_file_too_large_to_keep_is_not_copied_and_a_rewind_says_it_cannot_bring_it_back() {
        let mut f = fixture();
        let large = f.file.with_file_name("large.bin");
        std::fs::File::create(&large).unwrap().set_len(300 << 20).unwrap();
        std::fs::write(&f.file, "before").unwrap();
        f.marks.begin("one", "t", Some(1)).unwrap();
        f.marks.before_edit(&[large.clone(), f.file.clone()]).unwrap();
        let copies = || std::fs::read_dir(&f.marks.folder).unwrap().flatten().filter(|entry| entry.file_name().to_string_lossy().ends_with(".bin")).count();
        assert_eq!(copies(), 1, "a copy of the small one alone");
        std::fs::write(&large, "written over").unwrap();
        std::fs::write(&f.file, "after").unwrap();
        let restored = f.marks.restore(f._dir.path(), 1, "t");
        assert_eq!((read(&large), read(&f.file)), ("written over".to_string(), "before".to_string()));
        assert!(restored.failed.iter().any(|why| why.contains("large.bin") && why.contains("larger than 256 MB when it was changed")), "{:?}", restored.failed);
        // (a small one grown past it since: not written over)
        let mut f = fixture();
        std::fs::write(&f.file, "before").unwrap();
        f.marks.begin("one", "t", Some(1)).unwrap();
        f.marks.before_edit(&[f.file.clone()]).unwrap();
        std::fs::File::create(&f.file).unwrap().set_len(300 << 20).unwrap();
        let restored = f.marks.restore(f._dir.path(), 1, "t");
        assert_eq!(std::fs::metadata(&f.file).unwrap().len(), 300 << 20);
        assert!(restored.failed.iter().any(|why| why.contains("larger than 256 MB now")), "{:?}", restored.failed);
    }

    /// A kept copy that a power cut left as zeros is not put back: the file stays as it is, and the rewind says why.
    #[test]
    fn a_copy_a_power_cut_left_as_zeros_is_not_put_back() {
        let mut f = fixture();
        std::fs::write(&f.file, "before").unwrap();
        f.marks.begin("one", "t", Some(1)).unwrap();
        f.marks.before_edit(&[f.file.clone()]).unwrap();
        std::fs::write(&f.file, "after").unwrap();
        let copy = f.marks.folder.join("0.bin");
        assert_eq!(read(&copy), "before");
        std::fs::write(&copy, vec![0u8; "before".len()]).unwrap();
        let restored = f.marks.restore(f._dir.path(), 1, "t");
        assert_eq!(read(&f.file), "after");
        assert!(restored.written.is_empty() && restored.failed.len() == 1 && restored.failed[0].contains("only zeros"), "{:?}", restored.failed);
        assert!(!left_as_zeros(&f.file).unwrap() && !left_as_zeros(&f.marks.folder.join("index.json")).unwrap());
    }

    #[test]
    fn a_rewind_brings_back_the_beginning_of_a_turn() {
        let mut f = fixture();
        std::fs::write(&f.file, "zero").unwrap();
        f.marks.begin("first", "t", Some(1)).unwrap();
        f.marks.before_edit(&[f.file.clone()]).unwrap();
        std::fs::write(&f.file, "one").unwrap();
        f.marks.before_edit(&[f.file.clone()]).unwrap();
        std::fs::write(&f.file, "one and more").unwrap();
        f.marks.begin("second", "t", Some(3)).unwrap();
        f.marks.before_edit(&[f.file.clone()]).unwrap();
        std::fs::write(&f.file, "two").unwrap();
        let restored = f.marks.restore(f._dir.path(), 2, "t");
        assert_eq!(read(&f.file), "one and more");
        assert_eq!(restored.written, [f.file.clone()]);
        f.marks.restore(f._dir.path(), 1, "t");
        assert_eq!(read(&f.file), "zero");
    }

    #[test]
    fn a_file_the_turn_created_goes_away() {
        let mut f = fixture();
        f.marks.begin("first", "t", Some(1)).unwrap();
        f.marks.before_edit(&[f.file.clone()]).unwrap();
        std::fs::write(&f.file, "new").unwrap();
        let restored = f.marks.restore(f._dir.path(), 1, "t");
        assert!(!f.file.exists());
        assert_eq!(restored.removed, [f.file.clone()]);
    }

    #[test]
    fn a_rewind_can_itself_be_rewound() {
        let mut f = fixture();
        std::fs::write(&f.file, "before").unwrap();
        f.marks.begin("first", "t", Some(1)).unwrap();
        f.marks.before_edit(&[f.file.clone()]).unwrap();
        std::fs::write(&f.file, "after").unwrap();
        f.marks.restore(f._dir.path(), 1, "t");
        assert_eq!(read(&f.file), "before");
        let last = f.marks.turns().last().unwrap().clone();
        assert!(last.title.starts_with("Before the rewind"));
        assert_eq!(last.message, None);
        f.marks.restore(f._dir.path(), last.id, "t");
        assert_eq!(read(&f.file), "after");
    }

    #[test]
    fn the_state_at_any_turn_survives_a_rewind_in_between() {
        let mut f = fixture();
        std::fs::write(&f.file, "a0").unwrap();
        std::fs::write(&f.other, "b0").unwrap();
        f.marks.begin("one", "t", Some(1)).unwrap();
        f.marks.before_edit(&[f.file.clone()]).unwrap();
        std::fs::write(&f.file, "a1").unwrap();
        f.marks.begin("two", "t", Some(2)).unwrap();
        f.marks.before_edit(&[f.other.clone()]).unwrap();
        std::fs::write(&f.other, "b1").unwrap();
        f.marks.restore(f._dir.path(), 2, "t");
        assert_eq!((read(&f.file), read(&f.other)), ("a1".to_string(), "b0".to_string()));
        f.marks.begin("three", "t", Some(2)).unwrap();
        f.marks.before_edit(&[f.file.clone()]).unwrap();
        std::fs::write(&f.file, "a3").unwrap();
        f.marks.restore(f._dir.path(), 1, "t");
        assert_eq!((read(&f.file), read(&f.other)), ("a0".to_string(), "b0".to_string()));
    }

    #[test]
    fn they_come_back_with_the_session_and_go_with_it() {
        let dir = crate::in_container::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "x").unwrap();
        let mut marks = Checkpoints::open(&session);
        marks.begin("first", "t", Some(1)).unwrap();
        marks.before_edit(&[file.clone()]).unwrap();
        std::fs::write(&file, "y").unwrap();
        let mut again = Checkpoints::open(&session);
        assert_eq!(again.turns().len(), 1);
        assert_eq!(again.files_after(1), [file.clone()]);
        again.restore(dir.path(), 1, "t");
        assert_eq!(read(&file), "x");
        remove_for(&session).unwrap();
        assert!(Checkpoints::open(&session).turns().is_empty());
        remove_for(&session).unwrap();
    }

    #[test]
    fn the_session_changes_are_against_the_first_copy() {
        let mut f = fixture();
        std::fs::write(&f.file, "one\n").unwrap();
        std::fs::write(&f.other, "same\n").unwrap();
        f.marks.begin("first", "t", Some(1)).unwrap();
        f.marks.before_edit(&[f.file.clone(), f.other.clone()]).unwrap();
        std::fs::write(&f.file, "two\n").unwrap();
        f.marks.begin("second", "t", Some(2)).unwrap();
        f.marks.before_edit(&[f.file.clone()]).unwrap();
        std::fs::write(&f.file, "three\n").unwrap();
        let root = f.file.parent().unwrap().to_path_buf();
        let changes = f.marks.session_changes(&root);
        assert_eq!(changes.len(), 1);
        assert_eq!((changes[0].path.as_str(), changes[0].added, changes[0].removed), ("a.txt", 1, 1));
        assert!(changes[0].diff.contains("-one") && changes[0].diff.contains("+three"));
    }

    /// A turn's card is what that turn did: a file it edited, against the copy the next turn that edited it saved, or against now; a file it saved
    /// and left as it was is not on it, and a turn that is not there has none.
    #[test]
    fn a_turns_changes_are_its_own() {
        let mut f = fixture();
        std::fs::write(&f.file, "one\n").unwrap();
        std::fs::write(&f.other, "same\n").unwrap();
        f.marks.begin("first", "t", Some(1)).unwrap();
        f.marks.before_edit(&[f.file.clone(), f.other.clone()]).unwrap();
        std::fs::write(&f.file, "two\nmore\n").unwrap();
        f.marks.begin("second", "t", Some(2)).unwrap();
        f.marks.before_edit(&[f.file.clone()]).unwrap();
        std::fs::write(&f.file, "three\nmore\n").unwrap();
        let root = f.file.parent().unwrap().to_path_buf();
        let (first, second) = (f.marks.turns()[0].id, f.marks.turns()[1].id);
        let one = f.marks.turn_changes(first, &root);
        assert_eq!(one.len(), 1, "{one:?}");
        assert_eq!((one[0].path.as_str(), one[0].added, one[0].removed), ("a.txt", 2, 1));
        assert!(one[0].diff.contains("-one") && one[0].diff.contains("+two") && !one[0].diff.contains("three"));
        let two = f.marks.turn_changes(second, &root);
        assert_eq!((two[0].path.as_str(), two[0].added, two[0].removed), ("a.txt", 1, 1));
        assert!(two[0].diff.contains("-two") && two[0].diff.contains("+three"));
        assert!(f.marks.turn_changes(first + 100, &root).is_empty());
    }

    #[test]
    fn a_cut_conversation_leaves_only_the_files() {
        let mut f = fixture();
        f.marks.begin("one", "t", Some(1)).unwrap();
        f.marks.begin("two", "t", Some(5)).unwrap();
        f.marks.conversation_cut(3);
        assert_eq!(f.marks.turn(1).unwrap().message, Some(1));
        assert_eq!(f.marks.turn(2).unwrap().message, None);
        f.marks.conversation_cut(0);
        assert_eq!(f.marks.turn(1).unwrap().message, None);
    }

    #[test]
    fn a_turn_that_edits_nothing_has_nothing_to_restore() {
        let mut f = fixture();
        f.marks.begin("one", "t", Some(1)).unwrap();
        assert_eq!(f.marks.restore(f._dir.path(), 1, "t"), Restored::default());
        assert_eq!(f.marks.turns().len(), 1);
    }
}

#[cfg(test)]
mod sealed_tests {
    use super::*;
    use crate::conversation_key::Cipher;
    use crate::session::Session;

    /// The index of an encrypted session's checkpoints is sealed (the turns' titles are the first words of what was asked), the copies are not, and a session changed from one form to the other has its index changed with it.
    #[test]
    fn the_index_of_an_encrypted_session_is_sealed_and_follows_the_session_between_the_two_forms() {
        let dir = crate::in_container::tempdir().unwrap();
        let key = Cipher::generate().unwrap();
        let session = Session::create_with(dir.path(), Path::new("w"), "now", "1", Some(&key)).unwrap().path.clone();
        let mut marks = Checkpoints::open(&session);
        marks.begin("tell me the secret of banana", "now", Some(1)).unwrap();
        let index = std::fs::read(folder_of(&session).join(INDEX)).unwrap();
        assert!(index.starts_with(crate::session::SEALED_MARK) && !String::from_utf8_lossy(&index).contains("banana"));
        assert_eq!(Checkpoints::open(&session).turns()[0].title, "tell me the secret of banana");
        // to plain, and back: what it says is the same
        let sealed = crate::session::sealed_of(&session).unwrap();
        reseal_index(&session, sealed.as_ref(), None).unwrap();
        let plain = std::fs::read_to_string(folder_of(&session).join(INDEX)).unwrap();
        assert!(plain.contains("banana") && plain.starts_with('{'));
        reseal_index(&session, None, sealed.as_ref()).unwrap();
        assert!(std::fs::read(folder_of(&session).join(INDEX)).unwrap().starts_with(crate::session::SEALED_MARK));
        assert_eq!(Checkpoints::open(&session).turns().len(), 1);
        // a session with no index has nothing to change
        reseal_index(&dir.path().join("none.jsonl"), None, sealed.as_ref()).unwrap();
        // a plain session keeps a plain index, as it always did
        let plain_session = Session::create(dir.path(), Path::new("w"), "now", "2").unwrap().path.clone();
        Checkpoints::open(&plain_session).begin("plain title", "now", Some(1)).unwrap();
        assert!(std::fs::read_to_string(folder_of(&plain_session).join(INDEX)).unwrap().contains("plain title"));
    }
    /// What a command made or changed is found by when it was written, named with the turn, and shown with its changes and the session's: a made file
    /// with what it holds, a changed one with no text. A file the turn saved itself stays its own; a rewind puts back nothing of a command's.
    #[test]
    fn what_a_command_made_or_changed_is_shown_with_the_turn_and_not_put_back() {
        let dir = crate::in_container::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(work.join("node_modules")).unwrap();
        std::fs::create_dir_all(work.join("sub")).unwrap();
        std::fs::write(work.join("old.txt"), "old\n").unwrap();
        std::fs::write(work.join("edited.txt"), "before\n").unwrap();
        let since = std::time::SystemTime::now();
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(work.join("sub").join("made.txt"), "one\ntwo\n").unwrap();
        std::fs::write(work.join("edited.txt"), "after\n").unwrap();
        std::fs::write(work.join("node_modules").join("dep.js"), "x").unwrap();
        let mut touched = touched_since(&work, since);
        touched.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(touched, [Touched { path: work.join("edited.txt"), made: false }, Touched { path: work.join("sub").join("made.txt"), made: true }], "not the old file, nor in node_modules");
        let mut marks = Checkpoints::open(&dir.path().join("session.jsonl"));
        marks.begin("first", "now", Some(0)).unwrap();
        // (the agent's own edit of a file is its own, whatever a command did to it after)
        std::fs::write(work.join("mine.txt"), "mine\n").unwrap();
        marks.before_edit(&[work.join("mine.txt")]).unwrap();
        marks.commanded(touched.into_iter().chain([Touched { path: work.join("mine.txt"), made: false }]).collect()).unwrap();
        let id = marks.turns()[0].id;
        let changes = marks.turn_changes(id, &work);
        let by = |name: &str| changes.iter().find(|change| change.path.replace('\\', "/") == name).cloned();
        let made = by("sub/made.txt").expect("the made file");
        assert_eq!((made.added, made.removed), (2, 0));
        let edited = by("edited.txt").expect("the changed file");
        assert_eq!((edited.added, edited.removed, edited.diff.as_str()), (0, 0, ""), "what it was is not known");
        assert!(by("mine.txt").is_none(), "unchanged since the agent saved it");
        assert_eq!(marks.session_changes(&work).len(), 2);
        // Kept with the index, and a rewind puts none of it back.
        let opened = Checkpoints::open(&dir.path().join("session.jsonl"));
        assert_eq!(opened.turns()[0].commanded.len(), 2);
        let restored = marks.restore(&work, id, "later");
        assert!(restored.removed.iter().all(|path| path != &work.join("sub").join("made.txt")) && work.join("sub").join("made.txt").exists());
        assert_eq!(std::fs::read_to_string(work.join("edited.txt")).unwrap(), "after\n");
    }

    #[cfg(windows)]
    #[test]
    fn rewind_deduplicates_paths_case_insensitively_on_windows() {
        let dir = crate::in_container::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let lower = work.join("app.rs");
        let mixed = work.join("App.rs");
        std::fs::write(&lower, "v1\n").unwrap();
        let mut marks = Checkpoints::open(&dir.path().join("session.jsonl"));
        marks.begin("turn 1", "t1", Some(0)).unwrap();
        marks.before_edit(std::slice::from_ref(&lower)).unwrap();
        std::fs::write(&lower, "v2\n").unwrap();
        marks.begin("turn 2", "t2", Some(1)).unwrap();
        marks.before_edit(std::slice::from_ref(&mixed)).unwrap();
        std::fs::write(&lower, "v3\n").unwrap();
        let first_id = marks.turns()[0].id;
        let plan = marks.plan(first_id);
        assert_eq!(plan.len(), 1, "case-only path variants must map to one entry");
        let restored = marks.restore(&work, first_id, "t3");
        assert!(restored.failed.is_empty(), "{:?}", restored.failed);
        assert_eq!(std::fs::read_to_string(&lower).unwrap(), "v1\n");
    }
}
