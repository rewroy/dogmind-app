//! What is left when the app goes wrong where no one can see it: a window program has no error stream. A panic or a fault leaves a text file in the data folder, the next start says so,
//! and a report gathers what a stranger can send: words, never a key or the content of a conversation.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::lang::tf;
use crate::settings::Settings;

/// Where reports go: the public repository's issues, the only address for them the app itself knows, kept here alone. With none, a
/// report's words would only say where the file is, for the person to send however they like.
pub const WHERE_REPORTS_GO: Option<&str> = Some("https://github.com/rewroy/dogmind-app/issues");

const FOLDER: &str = "crashes";
const MOST_LOG_LINES: usize = 200;
const MAX_CRASH_FILES: usize = 20;
/// The last line an engine or a server said of a failure, with the time: the first line of this file is the time, the second the line.
const ENGINE_ERROR_FILE: &str = "engine-error.txt";

static CRASHES: OnceLock<PathBuf> = OnceLock::new();
/// Pre-allocated crash directory path (UTF-16, no trailing backslash) and version header bytes so the SEH fault handler performs zero heap allocations.
static FAULT_DIR_WIDE: OnceLock<Vec<u16>> = OnceLock::new();
static FAULT_VERSION_BYTES: OnceLock<Vec<u8>> = OnceLock::new();

/// What the person is told once a report is written.
pub fn report_words(file: &str) -> String {
    report_words_with(file, WHERE_REPORTS_GO)
}

fn report_words_with(file: &str, address: Option<&str>) -> String {
    match address {
        Some(address) => tf("Written to {0}. Nothing is sent by itself: read it, and attach it at {1} with what you were doing.", &[&file, &address]),
        None => tf("Written to {0}. Nothing is sent by itself: read it, and send it with what you were doing to whoever you had this app from, in any way you like.", &[&file]),
    }
}

/// The report's first line: the version, which source it was built from (with a mark if the tree differed from it) and on which day, and the Windows build. The day is read from the
/// build's seconds by the one function About and the window use (`machine::build_day`).
fn version_line_of(version: &str, build: &str, windows: Option<u32>) -> String {
    let commit = build.split_once(", built at ").map_or(build, |(commit, _)| commit);
    let built = crate::machine::build_day(build).map_or(String::new(), |day| format!(", built {day}"));
    format!("Dogmind {version} ({commit}{built}), Windows build {}", windows.map_or("unknown".to_string(), |build| build.to_string()))
}

pub(crate) fn version_line() -> String {
    version_line_of(env!("CARGO_PKG_VERSION"), env!("DOGMIND_APP_BUILD"), crate::machine::windows_build())
}

fn seconds_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs())
}

fn prune_old_crashes(folder: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(folder) else { return };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("crash-") && name.ends_with(".txt"))
        })
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort();
    let remove_count = files.len() - keep;
    for path in files.into_iter().take(remove_count) {
        let _ = std::fs::remove_file(path);
    }
}

fn write_crash(words: &str) {
    let Some(folder) = CRASHES.get() else { return };
    let _ = std::fs::create_dir_all(folder);
    let _ = std::fs::write(folder.join(format!("crash-{}.txt", seconds_now())), format!("{}\n{words}\n", version_line()));
    prune_old_crashes(folder, MAX_CRASH_FILES);
}

/// From here on what goes wrong is written down.
pub fn install(data: &Path) {
    let folder = data.join(FOLDER);
    let _ = std::fs::create_dir_all(&folder);
    prune_old_crashes(&folder, MAX_CRASH_FILES);
    let _ = FAULT_DIR_WIDE.set(folder.as_os_str().to_string_lossy().trim_end_matches(['\\', '/']).encode_utf16().collect());
    let _ = FAULT_VERSION_BYTES.set(version_line().into_bytes());
    let _ = CRASHES.set(folder);
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        // (the message and where: what was being worked on is not in it, unless the code put it in its own panic's words)
        write_crash(&format!("panic on thread {}\n{info}\n\n{}", thread.name().unwrap_or("unnamed"), std::backtrace::Backtrace::force_capture()));
    }));
    use windows_sys::Win32::System::Diagnostics::Debug::SetUnhandledExceptionFilter;
    // SAFETY: the function lives as long as the process.
    unsafe { SetUnhandledExceptionFilter(Some(on_fault)) };
}

/// Fixed-capacity stack byte buffer for heap-free SEH fault formatting.
struct StackBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> StackBuf<N> {
    const fn new() -> Self {
        Self { buf: [0; N], len: 0 }
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        let room = N.saturating_sub(self.len);
        let take = bytes.len().min(room);
        self.buf[self.len..self.len + take].copy_from_slice(&bytes[..take]);
        self.len += take;
    }

    fn push_hex(&mut self, mut value: u64, min_digits: usize) {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut tmp = [b'0'; 16];
        let mut count = 0usize;
        loop {
            tmp[count] = HEX[(value & 0xF) as usize];
            count += 1;
            value >>= 4;
            if value == 0 && count >= min_digits {
                break;
            }
        }
        self.push_bytes(b"0x");
        for i in (0..count).rev() {
            self.push_bytes(&[tmp[i]]);
        }
    }

    fn push_dec(&mut self, mut value: u64) {
        let mut tmp = [b'0'; 20];
        let mut count = 0usize;
        loop {
            tmp[count] = b'0' + (value % 10) as u8;
            count += 1;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        for i in (0..count).rev() {
            self.push_bytes(&[tmp[i]]);
        }
    }

    fn as_slice(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

/// Formats a crash record into a stack buffer with zero heap allocations.
fn format_fault_record<const N: usize>(out: &mut StackBuf<N>, version: &[u8], code: u32, module_utf16: &[u16], offset: usize, frames: &[*mut core::ffi::c_void], stack_overflow: bool) {
    out.push_bytes(version);
    out.push_bytes(b"\nfault ");
    out.push_hex(u64::from(code), 8);
    out.push_bytes(b" at ");
    // Extract ASCII basename after last '\'.
    let base_start = module_utf16.iter().rposition(|&u| u == u16::from(b'\\')).map_or(0, |at| at + 1);
    for &unit in &module_utf16[base_start..] {
        let ch = if (0x20..=0x7E).contains(&unit) { unit as u8 } else { b'?' };
        out.push_bytes(&[ch]);
    }
    out.push_bytes(b"+");
    out.push_hex(offset as u64, 1);
    out.push_bytes(b"\n\n");
    if stack_overflow {
        out.push_bytes(b"(the stack overflowed: none to show)\n");
    } else if !frames.is_empty() {
        out.push_bytes(b"frames:\n");
        for (idx, frame) in frames.iter().enumerate() {
            out.push_bytes(b"  #");
            out.push_dec(idx as u64);
            out.push_bytes(b" ");
            out.push_hex(*frame as usize as u64, 1);
            out.push_bytes(b"\n");
        }
    }
}

/// Converts a Windows `FILETIME` (100ns intervals since 1601-01-01) to UNIX epoch seconds without heap allocation.
const fn filetime_to_unix_secs(low: u32, high: u32) -> u64 {
    const EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
    let ticks = (high as u64) << 32 | (low as u64);
    ticks.saturating_sub(EPOCH_DIFF_100NS) / 10_000_000
}

/// A fault no Rust code saw: writes directly with Win32 file I/O using only stack buffers (zero heap allocations)
/// so heap corruption or stack overflow cannot cause a secondary crash before the fault record is written.
unsafe extern "system" fn on_fault(pointers: *const windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS) -> i32 {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, WriteFile, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_WRITE};
    use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
    use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT};
    use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
    const STACK_OVERFLOW: u32 = 0xC000_00FD;
    let record = if pointers.is_null() { std::ptr::null() } else { (*pointers).ExceptionRecord };
    let (Some(dir_wide), Some(version)) = (FAULT_DIR_WIDE.get(), FAULT_VERSION_BYTES.get()) else {
        return 0;
    };
    if !record.is_null() {
        let (code, address) = ((*record).ExceptionCode as u32, (*record).ExceptionAddress);
        let mut module = std::ptr::null_mut();
        let mut name = [0u16; 260];
        let mut length = 0usize;
        if GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, address as *const u16, &mut module) != 0 {
            length = GetModuleFileNameW(module, name.as_mut_ptr(), 260) as usize;
        }
        let within = (address as usize).wrapping_sub(module as usize);
        let mut frames = [std::ptr::null_mut(); 32];
        let captured = if code == STACK_OVERFLOW {
            0usize
        } else {
            RtlCaptureStackBackTrace(0, frames.len() as u32, frames.as_mut_ptr(), std::ptr::null_mut()) as usize
        };
        let mut body = StackBuf::<2048>::new();
        format_fault_record(&mut body, version, code, &name[..length.min(name.len())], within, &frames[..captured.min(frames.len())], code == STACK_OVERFLOW);

        // Build `<dir>\crash-<unix_secs>.txt\0` in a stack UTF-16 buffer matching `write_crash`.
        let mut path = [0u16; 320];
        let mut plen = 0usize;
        let push_u16 = |dst: &mut [u16; 320], pos: &mut usize, src: &[u16]| {
            let room = dst.len().saturating_sub(*pos + 1);
            let n = src.len().min(room);
            dst[*pos..*pos + n].copy_from_slice(&src[..n]);
            *pos += n;
        };
        let mut ft = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        GetSystemTimeAsFileTime(&mut ft);
        let mut suffix = StackBuf::<40>::new();
        suffix.push_bytes(b"\\crash-");
        suffix.push_dec(filetime_to_unix_secs(ft.dwLowDateTime, ft.dwHighDateTime));
        suffix.push_bytes(b".txt");
        let mut suffix_u16 = [0u16; 40];
        for (i, &b) in suffix.as_slice().iter().enumerate() {
            suffix_u16[i] = u16::from(b);
        }
        if dir_wide.len() + suffix.as_slice().len() + 1 <= path.len() {
            push_u16(&mut path, &mut plen, dir_wide);
            push_u16(&mut path, &mut plen, &suffix_u16[..suffix.as_slice().len()]);
            path[plen] = 0;
            let handle = CreateFileW(path.as_ptr(), FILE_GENERIC_WRITE, 0, std::ptr::null(), CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, std::ptr::null_mut());
            if handle != INVALID_HANDLE_VALUE {
                let bytes = body.as_slice();
                let mut written = 0u32;
                let _ = WriteFile(handle, bytes.as_ptr(), bytes.len() as u32, &mut written, std::ptr::null_mut());
                CloseHandle(handle);
            }
        }
    }
    0 // EXCEPTION_CONTINUE_SEARCH: Windows ends it as it would have
}

/// The crash the person has not been told of, the latest; told once.
pub fn untold(data: &Path) -> Option<PathBuf> {
    let folder = data.join(FOLDER);
    let mut found: Vec<PathBuf> = std::fs::read_dir(&folder).ok()?.flatten().map(|entry| entry.path()).filter(|path| path.extension().is_some_and(|extension| extension == "txt")).collect();
    found.sort();
    let latest = found.last()?.clone();
    let mark = folder.join("told");
    if std::fs::read_to_string(&mark).ok().as_deref() == latest.file_name().and_then(|name| name.to_str()) {
        return None;
    }
    let _ = std::fs::write(mark, latest.file_name()?.to_str()?);
    Some(latest)
}

/// Keeps the line an engine or a server said of the failure just told, for the report: it is cut, with its keys and headers hidden, once more here, and only the latest is kept. Written
/// beside the report and not held in memory, as the app may be started again before the report is.
pub fn note_engine_error(data: &Path, line: &str) {
    let Some(line) = dogmind_agent::llm::line_of(line) else { return };
    let _ = std::fs::create_dir_all(data);
    let _ = std::fs::write(data.join(ENGINE_ERROR_FILE), format!("{}\n{line}\n", dogmind_agent::trajectory::now()));
}

/// A log's line without the colours a terminal would show (`ESC [ ... m`).
fn plain(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // (to the letter that ends the sequence)
            for d in chars.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The engine's current start, from the last "Straydog starting:" line of its `log`: its time, as the log says it, and what started, as the
/// line names it ("CUDA 0.1.14 (ab49135)"). None: no start in the log.
fn engine_start(log: &str) -> Option<(String, String)> {
    let line = log.lines().rev().map(plain).find(|line| line.contains("Straydog starting: "))?;
    let time = line.split_whitespace().next()?.to_string();
    let what = line.split_once("Straydog starting: ")?.1.split(", ").next()?.trim().to_string();
    Some((time, what))
}

/// The report's section for the last engine error: when, and the line, or that none was told. An error from before the engine's current start
/// (the last "Straydog starting:" of its `log`) says so, with that start's time and build: kept until another is told, it may be days old and of
/// another version (an RTX 4060 PC's report from 0.1.14 showed 0.1.12's out-of-memory of the day before as its last error).
fn last_engine_error(data: &Path, log: &str) -> String {
    let text = std::fs::read_to_string(data.join(ENGINE_ERROR_FILE)).unwrap_or_default();
    let mut lines = text.lines();
    let (Some(time), Some(line)) = (lines.next(), lines.next().and_then(dogmind_agent::llm::line_of)) else {
        return "(none recorded)".to_string();
    };
    let millis = dogmind_agent::timeline::millis;
    match engine_start(log).filter(|(start, _)| matches!((millis(time), millis(start)), (Some(told), Some(started)) if told < started)) {
        Some((start, what)) => {
            let start = dogmind_agent::trajectory::local(&start).unwrap_or(start);
            format!("{time}  {line}\n(before the engine's current start at {start}, Straydog {what})")
        }
        None => format!("{time}  {line}"),
    }
}

/// Case-insensitive replacement on Windows so `C:\Users\Ada` and `c:\users\ada` are both stripped.
fn replace_case_insensitive(text: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return text.to_string();
    }
    let lower_text = text.to_ascii_lowercase();
    let lower_needle = needle.to_ascii_lowercase();
    if !lower_text.contains(&lower_needle) {
        return text.to_string();
    }
    // Only safe when ASCII case-folding preserves byte lengths; fall back to exact replace otherwise.
    if lower_text.len() != text.len() || lower_needle.len() != needle.len() {
        return text.replace(needle, replacement);
    }
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    while let Some(pos) = lower_text[from..].find(&lower_needle) {
        let at = from + pos;
        out.push_str(&text[from..at]);
        out.push_str(replacement);
        from = at + needle.len();
    }
    out.push_str(&text[from..]);
    out
}

/// The person's name is not what a report is for.
fn without_the_person(text: &str, home: Option<&str>, user: Option<&str>) -> String {
    let mut text = text.to_string();
    if let Some(home) = home.filter(|home| !home.is_empty()) {
        text = replace_case_insensitive(&text, home, "%USERPROFILE%");
    }
    if let Some(user) = user.filter(|user| !user.is_empty()) {
        // Always scrub `\Users\<name>\` even for 1-2 character usernames.
        text = replace_case_insensitive(&text, &format!("\\Users\\{user}\\"), "\\Users\\%USERNAME%\\");
        text = replace_case_insensitive(&text, &format!("/Users/{user}/"), "/Users/%USERNAME%/");
        if user.len() >= 3 {
            text = replace_case_insensitive(&text, user, "%USERNAME%");
        }
    }
    text
}

/// Reads at most the trailing `max_bytes` of `path` so a multi-hundred-MB `engine.log` is never loaded whole into RAM.
fn read_log_tail(path: &Path, max_bytes: usize) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = std::fs::File::open(path) else { return String::new() };
    let len = file.metadata().map_or(0, |meta| meta.len());
    if len > max_bytes as u64 {
        let _ = file.seek(SeekFrom::End(-(max_bytes as i64)));
    }
    let mut buf = Vec::with_capacity((len as usize).min(max_bytes));
    let _ = file.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

fn last_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(count)..].join("\n")
}

/// What a stranger can send when something goes wrong, in a file they can read first: what ran, on what, and what the engine and any crash said. No key, no address of a
/// server, no conversation. `about_this_pc`: what Straydog says of the GPU and the memory.
pub fn write_report(data: &Path, settings: &Settings, about_this_pc: &str) -> Result<PathBuf, String> {
    let mut text = format!("{}\n", version_line());
    let exe = std::env::current_exe().map_or(String::new(), |exe| exe.display().to_string());
    // (under what Straydog says of the GPU and the memory: the CPU, the GPU's PCIe link, memory compression and the page file, which two PCs
    // with the same GPU differed by fivefold and the report could not tell apart)
    text.push_str(&format!("Program: {exe}\nThis PC: {about_this_pc}\n{}Language of Windows: {}\n", crate::pc_facts::read(), if crate::lang::system_is_japanese() { "Japanese" } else { "not Japanese" }));
    text.push_str(&format!("Reaching a model by: {}\nEngine's port: {}\n", settings.active_provider().map_or("none", |provider| provider.kind.label()), settings.port));
    if let Some(folder) = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)) {
        text.push_str("\nBeside the program:\n");
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let size = entry.metadata().map_or(0, |data| data.len());
            text.push_str(&format!("  {}  {size}\n", entry.file_name().to_string_lossy()));
        }
    }
    let mut crashes: Vec<PathBuf> = std::fs::read_dir(data.join(FOLDER)).into_iter().flatten().flatten().map(|entry| entry.path()).filter(|path| path.extension().is_some_and(|extension| extension == "txt")).collect();
    crashes.sort();
    for crash in crashes.iter().rev().take(3).rev() {
        text.push_str(&format!("\n--- {} ---\n{}\n", crash.file_name().map_or(String::new(), |name| name.to_string_lossy().into_owned()), std::fs::read_to_string(crash).unwrap_or_default()));
    }
    let log = read_log_tail(&crate::engine::log_path(data), 512 * 1024);
    text.push_str(&format!("\n--- the last engine error ---\n{}\n", last_engine_error(data, &log)));
    text.push_str(&format!("\n--- the last of the engine's log ---\n{}\n", last_lines(&log, MOST_LOG_LINES)));
    let text = without_the_person(&text, std::env::var("USERPROFILE").ok().as_deref(), std::env::var("USERNAME").ok().as_deref());
    let text = crate::mask::hide_keys(&text);
    let text = dogmind_agent::safety::hide_secrets(&text);
    let path = data.join("report.txt");
    std::fs::create_dir_all(data).and_then(|()| std::fs::write(&path, text)).map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The report's first line says the day the build was made, as About does, and not the seconds since 1970 that `build.rs` writes.
    #[test]
    fn the_first_line_of_a_report_says_the_day_of_the_build_and_not_its_seconds() {
        assert_eq!(version_line_of("0.1.2", "b41c461656, built at 1793796827", Some(26300)), "Dogmind 0.1.2 (b41c461656, built 2026-11-04), Windows build 26300");
        assert_eq!(version_line_of("0.1.2", "b41c461656 with changes, built at 1793796827", None), "Dogmind 0.1.2 (b41c461656 with changes, built 2026-11-04), Windows build unknown", "a tree that differed says so");
        assert_eq!(version_line_of("0.1.2", "unknown", Some(1)), "Dogmind 0.1.2 (unknown), Windows build 1", "no time in it: none made up");
        assert!(!version_line().contains("179"), "{}", version_line());
    }

    #[test]
    fn a_crash_is_told_once() {
        let dir = crate::in_container::tempdir().unwrap();
        assert_eq!(untold(dir.path()), None);
        let folder = dir.path().join(FOLDER);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("crash-1.txt"), "a").unwrap();
        std::fs::write(folder.join("crash-2.txt"), "b").unwrap();
        assert_eq!(untold(dir.path()), Some(folder.join("crash-2.txt")));
        assert_eq!(untold(dir.path()), None);
        std::fs::write(folder.join("crash-3.txt"), "c").unwrap();
        assert_eq!(untold(dir.path()), Some(folder.join("crash-3.txt")));
    }

    #[test]
    fn a_report_says_where_the_file_is_and_where_to_send_it() {
        let words = report_words("C:\\data\\report.txt");
        assert!(words.contains("C:\\data\\report.txt") && words.contains("https://github.com/rewroy/dogmind-app/issues"), "{words}");
        let without = report_words_with("f.txt", None);
        assert!(without.contains("f.txt") && without.contains("any way you like") && !without.contains("http"), "{without}");
    }

    /// The report has a section for the last line an engine or a server said of a failure, with the time: the latest one, cut, and with no key or header in it.
    #[test]
    fn a_report_has_the_last_engine_error_with_its_time_and_no_key() {
        let dir = crate::in_container::tempdir().unwrap();
        let section = |text: &str| -> String {
            let (_, after) = text.split_once("\n--- the last engine error ---\n").expect("the section is there");
            after.split_once("\n--- the last of the engine's log ---").expect("and before the engine's log").0.trim_end().to_string()
        };
        let report = || std::fs::read_to_string(write_report(dir.path(), &Settings::default(), "RTX (6 GB)").unwrap()).unwrap();
        assert_eq!(section(&report()), "(none recorded)", "nothing was told");

        note_engine_error(dir.path(), "an earlier line");
        let worker = "Straydog's worker exited (exit code 0xC0000017 STATUS_NO_MEMORY: out of memory); its last lines: memory allocation of 1073741824 bytes failed; restart the server";
        note_engine_error(dir.path(), worker);
        let said = section(&report());
        let (time, line) = said.split_once("  ").expect("the time, then the line");
        assert_eq!(line, worker, "the latest, whole");
        assert!(time.len() >= 20 && time.as_bytes()[4] == b'-' && time.contains('T') && time.contains(':'), "a time: {time}");
        assert_eq!(report().matches("--- the last engine error ---").count(), 1);

        // Too long: cut as it is shown. A key or a header: hidden, even where the line was kept as it came.
        note_engine_error(dir.path(), &format!("{} Authorization: Bearer sk-abcdefghijklmnopqrstuvwxyz123456 {}", "a".repeat(300), "b".repeat(300)));
        let said = section(&report());
        assert!(said.chars().count() < 260 && !said.contains("sk-abc") && !said.contains("Bearer"), "{said}");
        std::fs::write(dir.path().join(ENGINE_ERROR_FILE), "2026-11-06T10:00:00.000+09:00\nIncorrect API key provided: sk-abcdefghijklmnopqrstuvwxyz123456.\n").unwrap();
        let said = section(&report());
        assert_eq!(said, "2026-11-06T10:00:00.000+09:00  Incorrect API key provided: [hidden].");

        // A web page is not the engine's; and a file with no line in it is none.
        note_engine_error(dir.path(), "<html>502 Bad Gateway</html>");
        assert_eq!(section(&report()), "2026-11-06T10:00:00.000+09:00  Incorrect API key provided: [hidden].", "the page did not replace it");
        std::fs::write(dir.path().join(ENGINE_ERROR_FILE), "2026-11-06T10:00:00.000+09:00\n").unwrap();
        assert_eq!(section(&report()), "(none recorded)");

        // The person is not in it.
        if let Ok(home) = std::env::var("USERPROFILE").map(|home| home.trim().to_string()) {
            if !home.is_empty() {
                note_engine_error(dir.path(), &format!("could not open {home}\\models\\x.gguf"));
                let said = section(&report());
                assert!(said.contains("%USERPROFILE%\\models\\x.gguf") && !said.contains(&home), "{said}");
            }
        }
    }

    /// A kept error from before the engine's current start says so, with that start's time and build; one from after it does not. The start is the
    /// log's last "Straydog starting:" line, with or without a terminal's colours.
    #[test]
    fn an_engine_error_from_before_the_engines_current_start_says_so() {
        let dir = crate::in_container::tempdir().unwrap();
        let section = |text: &str| -> String {
            let (_, after) = text.split_once("\n--- the last engine error ---\n").expect("the section is there");
            after.split_once("\n--- the last of the engine's log ---").expect("and before the engine's log").0.trim_end().to_string()
        };
        let report = || std::fs::read_to_string(write_report(dir.path(), &Settings::default(), "RTX 4060 (8 GB)").unwrap()).unwrap();
        let oom = "Straydog reported a fatal inference error: The engine could not reset after this request failed: Straydog GPU: out of memory (kernels.cpp:4802, code 2). Restart it before retrying.; restart the server";
        std::fs::write(dir.path().join(ENGINE_ERROR_FILE), format!("2026-11-18T18:12:38.837+09:00\n{oom}\n")).unwrap();
        let log = [
            "2026-11-18T09:12:45.259438Z  INFO Straydog starting: CUDA 0.1.12 (ec78110), Qwen3.8-Flash-Next / Unsloth / UD-IQ1_M from x, GPU 0",
            "2026-11-18T09:12:46.229617Z  INFO Straydog listening on http://127.0.0.1:18480",
            "\u{1b}[2m2026-11-19T09:08:05.447697Z\u{1b}[0m \u{1b}[32m INFO\u{1b}[0m Straydog starting: CUDA 0.1.14 (ab49135), Qwen3.8-Flash-Next / Unsloth / UD-IQ1_M from x, GPU 0",
            "2026-11-19T09:08:10.105452Z  INFO Straydog ready: UD-IQ1_M",
        ].join("\n");
        std::fs::write(crate::engine::log_path(dir.path()), log).unwrap();
        let said = section(&report());
        let (first, note) = said.split_once('\n').expect("the line, then the note");
        assert!(first.starts_with("2026-11-18T18:12:38.837+09:00  ") && first.ends_with("restart the server"), "{first}");
        let start = dogmind_agent::trajectory::local("2026-11-19T09:08:05.447697Z").unwrap();
        assert_eq!(note, format!("(before the engine's current start at {start}, Straydog CUDA 0.1.14 (ab49135))"));
        // (an error after the start is this run's: nothing more is said)
        std::fs::write(dir.path().join(ENGINE_ERROR_FILE), format!("2026-11-19T18:30:00.000+09:00\n{oom}\n")).unwrap();
        assert!(!section(&report()).contains("before the engine's current start"), "{}", section(&report()));
        // (no start in the log: none said)
        std::fs::write(crate::engine::log_path(dir.path()), "2026-11-19T09:08:10.105452Z  INFO Straydog ready: UD-IQ1_M\n").unwrap();
        std::fs::write(dir.path().join(ENGINE_ERROR_FILE), format!("2026-11-18T18:12:38.837+09:00\n{oom}\n")).unwrap();
        assert!(!section(&report()).contains("before the engine's current start"));
    }

    /// A GPU wait timeout comes as a refusal, the server's words in the sentence and not under it: kept for the report all the same. None
    /// of the five an RTX 4060 PC had in a day was.
    #[test]
    fn a_gpu_wait_timeout_refused_is_kept_for_the_report() {
        use dogmind_agent::llm;
        let dir = crate::in_container::tempdir().unwrap();
        let wait = "The GPU wait exceeded its limit. The memory budget was lowered and this request was stopped. You can retry with the next request.";
        let told = format!("{}{wait}", llm::REFUSED);
        assert_eq!(llm::line_under(&told), None, "not a line under a sentence");
        assert_eq!(llm::server_said(&told), Some(wait));
        assert_eq!(llm::server_said(&format!("{}an error", llm::SERVER_ERROR)), Some("an error"));
        assert_eq!(llm::server_said(&llm::with_line(llm::SERVER_GONE, "GPU fault")), Some("GPU fault"));
        assert_eq!(llm::server_said(&format!("{}http://192.168.7.7:8080", llm::NO_ANSWER)), None, "an address is not what a server said");
        assert_eq!(llm::server_said(llm::REFUSED), None, "nothing after it: nothing");
        note_engine_error(dir.path(), llm::server_said(&told).unwrap());
        let report = std::fs::read_to_string(write_report(dir.path(), &Settings::default(), "RTX 4060 (8 GB)").unwrap()).unwrap();
        assert!(report.contains(&format!("  {wait}\n")), "{report}");
    }

    #[test]
    fn a_report_has_what_helps_and_not_the_person() {
        let dir = crate::in_container::tempdir().unwrap();
        let log: String = (0..300).map(|at| format!("line {at}\n")).collect();
        std::fs::write(crate::engine::log_path(dir.path()), log).unwrap();
        let folder = dir.path().join(FOLDER);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("crash-1.txt"), "fault here").unwrap();
        let mut settings = Settings::default();
        settings.providers[2].api_key = "credential:Claude".into();
        settings.providers.push(crate::settings::ProviderConfig { name: "Home".into(), kind: crate::settings::Kind::Server, base_url: "http://192.168.7.7:1/v1".into(), model: String::new(), api_key: String::new() });
        settings.active = "Home".into();
        let text = std::fs::read_to_string(write_report(dir.path(), &settings, "RTX (6 GB)").unwrap()).unwrap();
        assert!(text.contains("RTX (6 GB)") && text.contains("fault here") && text.contains("line 299") && !text.contains("line 99\n"), "{text}");
        assert!(!text.contains("192.168.7.7") && !text.contains("credential"), "{text}");
        assert_eq!(without_the_person("C:\\Users\\me\\x and me", Some("C:\\Users\\me"), Some("me")), "%USERPROFILE%\\x and me", "too short a name is not replaced in the words");
        assert_eq!(without_the_person("C:\\Users\\みやけ\\x みやけ", Some("C:\\Users\\みやけ"), Some("みやけ")), "%USERPROFILE%\\x %USERNAME%");
    }

    #[test]
    fn report_masks_secrets_handles_case_and_reads_large_log_tail() {
        let dir = crate::in_container::tempdir().unwrap();
        let secret_key = concat!("sk-ant-api03-", "0123456789abcdefghijklmnop");
        let log_path = crate::engine::log_path(dir.path());
        // Write > 600 KiB of log lines with a secret near the end.
        let mut big = "padding line for tail test\n".repeat(25_000);
        big.push_str(&format!("leaked {secret_key} at C:\\users\\ada\\file.txt\n"));
        std::fs::write(&log_path, big).unwrap();
        let report = std::fs::read_to_string(write_report(dir.path(), &Settings::default(), "GPU").unwrap()).unwrap();
        assert!(!report.contains(secret_key), "secret leaked into report");
        assert!(report.contains("sk-ant-api0") || report.contains("hidden"), "{report}");
        assert_eq!(without_the_person("c:\\users\\Ada\\work", Some("C:\\Users\\Ada"), Some("Ada")), "%USERPROFILE%\\work");
        assert_eq!(without_the_person("D:\\Users\\ab\\work", None, Some("ab")), "D:\\Users\\%USERNAME%\\work");
    }

    #[test]
    fn stack_fault_formatter_and_crash_pruning_work_without_heap() {
        let mut buf = StackBuf::<512>::new();
        let module: Vec<u16> = "C:\\Program Files\\Dogmind\\dogmind-app.exe".encode_utf16().collect();
        let frames = [0x140001234usize as *mut core::ffi::c_void, 0x140005678usize as *mut core::ffi::c_void];
        format_fault_record(&mut buf, b"Dogmind 0.1.24", 0xC000_0005, &module, 0x1a2b, &frames, false);
        let text = std::str::from_utf8(buf.as_slice()).unwrap();
        assert!(text.contains("Dogmind 0.1.24\nfault 0xc0000005 at dogmind-app.exe+0x1a2b"), "{text}");
        assert!(text.contains("#0 0x140001234") && text.contains("#1 0x140005678"), "{text}");

        let mut overflow = StackBuf::<256>::new();
        format_fault_record(&mut overflow, b"Dogmind 0.1.24", 0xC000_00FD, &module, 0x10, &[], true);
        assert!(std::str::from_utf8(overflow.as_slice()).unwrap().contains("stack overflowed"));

        let dir = crate::in_container::tempdir().unwrap();
        for i in 1..=25 {
            std::fs::write(dir.path().join(format!("crash-{i:04}.txt")), "x").unwrap();
        }
        std::fs::write(dir.path().join("told"), "crash-0025.txt").unwrap();
        prune_old_crashes(dir.path(), 20);
        assert!(!dir.path().join("crash-0001.txt").exists() && !dir.path().join("crash-0005.txt").exists());
        assert!(dir.path().join("crash-0006.txt").exists() && dir.path().join("crash-0025.txt").exists());
        assert!(dir.path().join("told").exists(), "unrelated marker file is kept");

        // Verify FILETIME -> UNIX seconds conversion matches SystemTime within 2 seconds and handles exact epoch.
        assert_eq!(filetime_to_unix_secs(0xD53E_8000, 0x019D_B1DE), 0); // 1970-01-01T00:00:00Z
        let mut ft = windows_sys::Win32::Foundation::FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        unsafe { windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime(&mut ft) };
        let ft_secs = filetime_to_unix_secs(ft.dwLowDateTime, ft.dwHighDateTime);
        let sys_secs = seconds_now();
        assert!(ft_secs.abs_diff(sys_secs) <= 2, "ft={ft_secs} vs sys={sys_secs}");
    }
}
