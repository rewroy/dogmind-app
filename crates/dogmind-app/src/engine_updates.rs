//! Background updates of the bundled Straydog engine. Nothing here replaces a running program.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use dogmind_agent::http::{self, Url};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::engine;
use crate::lang::{t, tf};
use crate::settings::Settings;
use crate::updates::{self, Setup};

const RELEASES: &str = "https://api.github.com/repos/rewroy/Straydog/releases?per_page=30";
const RUNTIME_PACK_URL_BASE: &str = "https://github.com/rewroy/Straydog/releases/download/v0.1.0/";
const EXE: &str = "straydog-windows-x86_64-cuda.exe";
const SUMS: &str = "SHA256SUMS";
const ROOT: &str = "engine-updates";
/// Shared verified CUDA runtime DLL cache keyed by the pack's SHA-256 (`engine-updates/runtime/<pack_sha256>/`),
/// hard-linked into each staged engine version folder.
const RUNTIME: &str = "runtime";
/// Per-version marker recording the cached runtime pack SHA-256 used by that engine version, so pruning keeps active packs.
const RUNTIME_MARKER: &str = "runtime-pack.txt";
const SELECTED: &str = "selected.txt";
const PENDING: &str = "awaiting-ready.txt";
const FAILED: &str = "failed.txt";
/// An engine fetched and checked over the one that runs, which waits for the app's next start to be selected ([`take_waiting`]).
const WAITING: &str = "waiting.txt";
const MOST_RELEASES: usize = 4 << 20;
const MOST_EXE: u64 = 128 << 20;
/// How long a new engine's `--check-model` may take. Its first run is the first time Windows sees the program and its cuBLAS libraries (568 MB), and Defender
/// looks at them then: copies of a downloaded release, on a PC with Defender on, took 0.6 to 1.8 s the first time and once 5.2 s, against 0.1 s after (Linux
/// 0.19 s). It was 5 s. A check that runs out of time is no verdict on the engine: the update stays where it is and is checked again at the next look.
const MODEL_CHECK_LIMIT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
struct Candidate {
    version: String,
    exe: Setup,
    sums: Setup,
    zip: Option<Setup>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Result {
    Ready(String),
    ReadyNeedsModelUpdate(String),
    ModelNotReady(String),
    Failed(String),
}

#[derive(Debug, PartialEq, Eq)]
enum ModelCheck {
    Ready,
    NeedsUpdate(String),
    Failed(String),
}

pub fn log_failure(data: &Path, reason: &str) {
    if let Ok(mut log) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(engine::log_path(data))
    {
        let _ = writeln!(log, "[Dogmind Straydog update] {reason}");
    }
}

fn plain_version(version: &str) -> bool {
    if version.is_empty()
        || version.len() > 40
        || version.contains("..")
        || !version.as_bytes().first().is_some_and(u8::is_ascii_digit)
        || !version.as_bytes().last().is_some_and(u8::is_ascii_alphanumeric)
        || !version
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-'))
    {
        return false;
    }
    let (numbers, pre) = match version.split_once('-') {
        Some((numbers, pre)) => (numbers, Some(pre)),
        None => (version, None),
    };
    let mut parts = 0usize;
    for part in numbers.split('.') {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        parts += 1;
    }
    if !(2..=3).contains(&parts) {
        return false;
    }
    if let Some(pre) = pre {
        if pre
            .split('.')
            .any(|part| part.is_empty() || part.starts_with('-') || part.ends_with('-'))
        {
            return false;
        }
    }
    updates::is_valid_version(version)
}

fn asset(release: &Value, name: &str, limit: u64, tag: &str) -> Option<Setup> {
    let found = release
        .get("assets")?
        .as_array()?
        .iter()
        .find(|asset| asset.get("name").and_then(Value::as_str) == Some(name))?;
    let size = found
        .get("size")?
        .as_u64()
        .filter(|size| (1..=limit).contains(size))?;
    let sha256 = found.get("digest")?.as_str()?.strip_prefix("sha256:")?;
    if sha256.len() != 64 || !sha256.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let url = found.get("browser_download_url")?.as_str()?;
    if url != format!("https://github.com/rewroy/Straydog/releases/download/{tag}/{name}") {
        return None;
    }
    Some(Setup {
        url: url.to_string(),
        size,
        sha256: sha256.to_ascii_lowercase(),
        parts: None,
    })
}

fn valid_cublas_pack_name(name: &str) -> bool {
    let Some(version) = name
        .strip_prefix("cublas-windows-x86_64-")
        .and_then(|rest| rest.strip_suffix(".zip"))
    else {
        return false;
    };
    !version.is_empty()
        && version.len() <= 32
        && !version.contains("..")
        && version.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && version.as_bytes().last().is_some_and(u8::is_ascii_digit)
        && version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

/// Finds the unique `cublas-windows-x86_64-<version>.zip` entry in a release's `SHA256SUMS`.
fn cublas_pack_in_sums(sums: &str) -> Option<(String, String)> {
    let mut found = None;
    for line in sums.lines() {
        let mut parts = line.split_whitespace();
        let (Some(digest), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if valid_cublas_pack_name(name) && is_sha256_hex(digest) {
            if found.is_some() {
                return None;
            }
            found = Some((name.to_string(), digest.to_ascii_lowercase()));
        }
    }
    found
}

fn candidate(release: &Value) -> Option<Candidate> {
    if release.get("draft")?.as_bool()? || release.get("published_at")?.is_null() {
        return None;
    }
    let tag = release.get("tag_name")?.as_str()?;
    let version = tag.strip_prefix('v')?;
    if !plain_version(version) {
        return None;
    }
    let exe = asset(release, EXE, MOST_EXE, tag)?;
    let sums = asset(release, SUMS, 1 << 20, tag)?;
    let zip_name = format!("straydog-v{version}-windows-x86_64-cuda.zip");
    let zip = asset(release, &zip_name, 2 << 30, tag);
    Some(Candidate {
        version: version.to_string(),
        exe,
        sums,
        zip,
    })
}

fn newest(body: &str, running: &str) -> Option<Candidate> {
    serde_json::from_str::<Value>(body)
        .ok()?
        .as_array()?
        .iter()
        .filter_map(candidate)
        .filter(|release| updates::is_newer(&release.version, running))
        .max_by(|a, b| {
            if updates::is_newer(&a.version, &b.version) {
                std::cmp::Ordering::Greater
            } else if updates::is_newer(&b.version, &a.version) {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
}

fn release_list(stop: &AtomicBool) -> Option<String> {
    release_list_at(RELEASES, Duration::from_secs(10), stop)
}

fn release_list_at(address: &str, timeout: Duration, stop: &AtomicBool) -> Option<String> {
    let (send, receive) = mpsc::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    let (address, for_request) = (address.to_string(), cancelled.clone());
    std::thread::spawn(move || {
        let _ = send.send(release_list_now(&address, timeout, &for_request));
    });
    let start = Instant::now();
    loop {
        if stop.load(Ordering::Relaxed) {
            cancelled.store(true, Ordering::Relaxed);
            return None;
        }
        let Some(remaining) = timeout.checked_sub(start.elapsed()) else {
            cancelled.store(true, Ordering::Relaxed);
            return None;
        };
        match receive.recv_timeout(remaining.min(Duration::from_millis(25))) {
            Ok(answer) => return answer,
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

fn release_list_now(address: &str, timeout: Duration, stop: &AtomicBool) -> Option<String> {
    let url = Url::parse(address).ok()?;
    let headers = [
        (
            "Accept".to_string(),
            "application/vnd.github+json".to_string(),
        ),
        (
            "User-Agent".to_string(),
            format!("Dogmind/{}", env!("CARGO_PKG_VERSION")),
        ),
    ];
    let mut response = http::request("GET", &url, &headers, None, timeout, stop).ok()?;
    if response.status != 200 {
        return None;
    }
    let mut body = Vec::new();
    while let Some(bytes) = response.next().ok()? {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        body.extend_from_slice(&bytes);
        if body.len() > MOST_RELEASES {
            return None;
        }
    }
    String::from_utf8(body).ok()
}

fn sha256(path: &Path) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut bytes = [0u8; 1 << 20];
    loop {
        let n = file.read(&mut bytes).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&bytes[..n]);
    }
    Some(format!("{:x}", hasher.finalize()))
}

fn sum_for(text: &str, name: &str) -> Option<String> {
    let matching: Vec<&str> = text
        .lines()
        .filter_map(|line| {
            let (sum, file) = line.split_once("  ")?;
            (file == name && sum.len() == 64 && sum.bytes().all(|c| c.is_ascii_hexdigit()))
                .then_some(sum)
        })
        .collect();
    (matching.len() == 1).then(|| matching[0].to_ascii_lowercase())
}

fn version(path: &Path) -> Option<String> {
    let said = engine::version(path)?;
    let version = said.strip_prefix("straydog ")?.trim();
    plain_version(version).then(|| version.to_string())
}

/// `MODEL_CHECK_LIMIT`, or a test's own, shorter one.
fn model_check_limit() -> Duration {
    #[cfg(test)]
    if let Some(limit) = TEST_CHECK_LIMIT.with(std::cell::Cell::get) {
        return limit;
    }
    MODEL_CHECK_LIMIT
}

#[cfg(test)]
thread_local! {
    static TEST_CHECK_LIMIT: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn check_model(exe: &Path, settings: &Settings, data: &Path) -> std::result::Result<(), String> {
    match check_model_status(exe, settings, data) {
        ModelCheck::Ready => Ok(()),
        ModelCheck::NeedsUpdate(reason) | ModelCheck::Failed(reason) => Err(reason),
    }
}

/// Checks whether the currently installed model needs an update for `exe` (fast, non-hashing `--check-model`).
/// Returns `Some(true)` if a pinned model update is required, `Some(false)` if ready, or `None` if
/// the check could not determine status (timeout / error), so callers never overwrite known state.
pub fn check_installed_model_needs_update(exe: &Path, settings: &Settings, data: &Path) -> Option<bool> {
    match check_model_status(exe, settings, data) {
        ModelCheck::Ready => Some(false),
        ModelCheck::NeedsUpdate(_) => Some(true),
        ModelCheck::Failed(_) => None,
    }
}

fn check_model_status(exe: &Path, settings: &Settings, data: &Path) -> ModelCheck {
    if !engine::is_set_up(data) {
        return ModelCheck::Ready;
    }
    let mut check_settings = engine::resolved_settings_for(exe, settings, data);
    check_settings.keep_conversation = false;
    let mut command = Command::new(exe);
    command
        .args(engine::engine_arguments(&check_settings, data))
        .arg("--check-model")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return ModelCheck::Failed(tf(
                "The new Straydog model check could not start: {0}",
                &[&error],
            ));
        }
    };
    // Drain stdout and stderr concurrently so output larger than the ~4 KiB Windows pipe buffer never deadlocks try_wait().
    fn drain<R: std::io::Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        })
    }
    let out_reader = drain(child.stdout.take());
    let err_reader = drain(child.stderr.take());
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(error) => return ModelCheck::Failed(error.to_string()),
        }
        if start.elapsed() >= model_check_limit() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_reader.join();
            let _ = err_reader.join();
            return ModelCheck::Failed(t("The new Straydog model check timed out.").into());
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    if status.success() {
        let said = String::from_utf8_lossy(&stdout);
        if said.lines().count() == 1 && said.starts_with("Straydog model ready: ") {
            return ModelCheck::Ready;
        }
        return ModelCheck::Failed(t("The new Straydog returned an unreadable model check result.").into());
    }
    if status.code() == Some(2) {
        return ModelCheck::Failed(
            t("The new Straydog does not support model checks, so it was not selected.").into(),
        );
    }
    let stderr_text = String::from_utf8_lossy(&stderr);
    let reason = stderr_text
        .lines()
        .next()
        .unwrap_or(t("Model check failed."))
        .to_string();
    let error_line = stderr_text
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or(&reason);
    if status.code() == Some(1) && missing_configured_path(data, error_line) {
        return ModelCheck::Ready;
    }
    if status.code() == Some(1) && is_model_update_error(data, &stderr_text) {
        return ModelCheck::NeedsUpdate(reason);
    }
    ModelCheck::Failed(tf(
        "The new Straydog cannot use this model: {0}",
        &[&reason],
    ))
}

/// Whether a filename is a model-specific GGUF shard that `straydog setup` can safely replace
/// when a bundle updates (matching Straydog's `is_replaceable_shard` rule).
fn is_replaceable_gguf_name(name: &str) -> bool {
    let base = Path::new(name.trim())
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    base.ends_with(".gguf") && !base.starts_with("mmproj")
}

/// Extracts a leading filename token (up to whitespace, `)`, `;`, `:`, or end of string)
/// and checks whether it is a replaceable model-specific GGUF shard (excluding `mmproj*`).
fn leading_replaceable_gguf(rest: &str) -> bool {
    let token = rest
        .trim_start()
        .split(|c: char| c.is_whitespace() || matches!(c, ')' | ';' | ':'))
        .next()
        .unwrap_or("");
    is_replaceable_gguf_name(token)
}

/// Whether a Straydog startup error is caused by transient host/GPU resource exhaustion
/// (such as another process holding VRAM or the GPU budget being too small for the model)
/// rather than a broken engine build. Such failures must not roll back a newly selected
/// Straydog release or permanently block it in `failed.txt`.
pub fn is_transient_resource_start_error(text: &str) -> bool {
    text.lines().any(|line| {
        if line.contains("the GPU budget cannot hold ")
            || line.contains("too little free GPU memory for Straydog")
            || line.contains("another process holds its memory")
            || line.contains("the reduced startup budget is still too small for this placement")
            || line.contains("not enough GPU memory to serve this request")
        {
            return true;
        }
        line.to_ascii_lowercase().contains("out of memory")
    })
}

/// Whether a Straydog `--check-model` or startup error indicates that an existing model's
/// replaceable GGUF shard on disk no longer matches the new Straydog release's pinned asset
/// size/verity (e.g. the model was updated to a new quantization/version). Excludes OS I/O
/// errors and non-shard files so genuine engine regressions still roll back normally.
pub fn is_model_update_error(data: &Path, text: &str) -> bool {
    let Ok(config) = fs::read_to_string(engine::config_path(data)) else {
        return false;
    };
    let Some(model_path) = crate::vision::value_of(&config, "model") else {
        return false;
    };
    if model_path.is_empty() || !Path::new(&model_path).is_dir() {
        return false;
    }
    text.lines().any(|line| {
        if line.contains("(os error ") {
            return false;
        }
        if let Some((before, _)) = line.split_once(" bytes where the pinned file has ") {
            if let Some((path, _)) = before.rsplit_once(": ") {
                return is_replaceable_gguf_name(path);
            }
        }
        if let Some((_, rest)) = line.split_once(" (not the pinned ") {
            if let Some((name, _)) = rest.split_once(')') {
                return is_replaceable_gguf_name(name);
            }
        }
        if let Some((_, rest)) = line.split_once("Straydog asset size mismatch: ") {
            return leading_replaceable_gguf(rest);
        }
        if let Some((_, rest)) = line.split_once("Straydog verity tree of ") {
            if let Some((name, _)) = rest.split_once(':') {
                return is_replaceable_gguf_name(name);
            }
        }
        if let Some((_, rest)) = line.split_once("verity digest mismatch: ") {
            return leading_replaceable_gguf(rest);
        }
        if let Some((_, rest)) = line.split_once("size mismatch: ") {
            if let Some((name, _)) = rest.split_once(" (run `straydog fetch`") {
                return is_replaceable_gguf_name(name);
            }
        }
        false
    })
}

/// Whether `--check-model` failed only because a path written in `engine.toml`
/// (`model`, `model_draft`, or `model_vision`) no longer exists on disk (e.g. the user
/// deleted or moved an old model folder). In that case the new `straydog.exe` already
/// started, loaded its libraries, and parsed our flags, so a stale path must not block
/// updating Straydog.
fn missing_configured_path(data: &Path, error_line: &str) -> bool {
    let (key, prefix) = if error_line.starts_with("model ") {
        ("model", "model ")
    } else if error_line.starts_with("drafter ") {
        ("model_draft", "drafter ")
    } else if error_line.starts_with("vision encoder ") {
        ("model_vision", "vision encoder ")
    } else {
        return false;
    };
    let Ok(config) = fs::read_to_string(engine::config_path(data)) else {
        return false;
    };
    let Some(path) = crate::vision::value_of(&config, key) else {
        return false;
    };
    if path.is_empty() {
        return false;
    }
    let matches_error = error_line
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix(&path))
        .is_some_and(|tail| tail.starts_with(": "))
        || (key == "model" && error_line == format!("model directory not found: {path}"));
    matches_error
        && matches!(fs::metadata(&path), Err(err) if err.kind() == std::io::ErrorKind::NotFound)
}

fn root(data: &Path) -> PathBuf {
    data.join(ROOT)
}

pub fn selected(data: &Path) -> Option<PathBuf> {
    selection(data)
        .into_iter()
        .map(|version| root(data).join(format!("v{version}")).join("straydog.exe"))
        .find(|exe| exe.is_file())
}

pub fn rollback(data: &Path) -> bool {
    let Some(exe) = selected(data) else {
        return false;
    };
    let Some(version) = exe
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix('v'))
    else {
        return false;
    };
    let folder = root(data);
    if fs::write(folder.join(FAILED), format!("v{version}")).is_err() {
        return false;
    }
    let previous = selection(data).into_iter().find(|other| {
        other != version
            && folder
                .join(format!("v{other}"))
                .join("straydog.exe")
                .is_file()
    });
    let restored = match previous {
        Some(previous) => atomic_selection(&folder, &previous).is_ok(),
        None => fs::remove_file(folder.join(SELECTED)).is_ok(),
    };
    if restored {
        let _ = fs::remove_file(folder.join(PENDING));
    }
    restored
}

/// Only the first start after a switch can cause an automatic rollback. A later unrelated
/// connection error must not replace an engine that has already served successfully.
pub fn rollback_if_pending(data: &Path, attempted: &Path) -> bool {
    if selected(data).as_deref() != Some(attempted) {
        return false;
    }
    let pending = fs::read_to_string(root(data).join(PENDING)).ok();
    let active =
        selected(data).and_then(|exe| exe.parent()?.file_name()?.to_str().map(str::to_string));
    if pending.is_none() || pending.as_deref().map(str::trim) != active.as_deref() {
        return false;
    }
    rollback(data)
}

/// A newer engine that fails before it is ready goes back to the previous one, whichever way the
/// failure is seen first: the connection giving up, or the process ending. `true` when it did.
pub fn roll_back_after_failed_start(
    data: &Path,
    embedded: bool,
    never_ready: bool,
    attempted: Option<&Path>,
) -> bool {
    embedded
        && never_ready
        && attempted.is_some_and(|attempted| rollback_if_pending(data, attempted))
}

pub fn mark_ready(data: &Path, started: &Path) {
    if selected(data).as_deref() != Some(started) {
        return;
    }
    let pending = fs::read_to_string(root(data).join(PENDING)).ok();
    let active =
        selected(data).and_then(|exe| exe.parent()?.file_name()?.to_str().map(str::to_string));
    if pending.is_some() && pending.as_deref().map(str::trim) == active.as_deref() {
        let _ = fs::remove_file(root(data).join(PENDING));
    }
    if let Some(version) = active.as_deref().and_then(|name| name.strip_prefix('v')) {
        clear_failed_if_matches(data, version);
    }
}

fn select(data: &Path, version: &str) -> std::io::Result<()> {
    let folder = root(data);
    let old = selected(data).and_then(|exe| {
        exe.parent()?
            .file_name()?
            .to_str()?
            .strip_prefix('v')
            .map(str::to_string)
    });
    let list = old
        .filter(|old| old != version)
        .map_or_else(|| version.to_string(), |old| format!("{version}\n{old}"));
    fs::write(folder.join(PENDING), format!("v{version}"))?;
    if let Err(error) = atomic_selection(&folder, &list) {
        let _ = fs::remove_file(folder.join(PENDING));
        return Err(error);
    }
    Ok(())
}

fn selection(data: &Path) -> Vec<String> {
    fs::read_to_string(root(data).join(SELECTED))
        .ok()
        .into_iter()
        .flat_map(|text| text.lines().take(2).map(str::to_string).collect::<Vec<_>>())
        .filter(|version| plain_version(version))
        .collect()
}

/// The selection's text on the disk before the move gives it the name: the move's write-through flushes the move, not what was written, and a power cut
/// would leave the name on zeros, which select no engine (the app then started the bundled one in place of the one the person had fetched).
fn flushed_partial(pending: &Path, text: &str) -> std::io::Result<()> {
    let mut out = fs::File::create(pending)?;
    std::io::Write::write_all(&mut out, text.as_bytes())?;
    out.sync_all()?;
    #[cfg(test)]
    tests::FLUSHED.with(|flushed| flushed.borrow_mut().push(pending.to_path_buf()));
    Ok(())
}

fn atomic_selection(folder: &Path, text: &str) -> std::io::Result<()> {
    let pending = folder.join("selected.partial");
    let active = folder.join(SELECTED);
    flushed_partial(&pending, text)?;
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        let wide = |path: &Path| {
            path.as_os_str()
                .encode_wide()
                .chain([0])
                .collect::<Vec<_>>()
        };
        // SAFETY: both paths are NUL-terminated UTF-16 strings and the source is closed.
        if unsafe {
            MoveFileExW(
                wide(&pending).as_ptr(),
                wide(&active).as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        fs::rename(pending, active)
    }
}

pub fn prefer_bundled_if_newer(data: &Path) {
    let Some(bundled) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|folder| folder.join("straydog.exe")))
        .filter(|path| path.is_file())
    else {
        return;
    };
    let Some(active) = selected(data) else { return };
    let (Some(here), Some(built_in)) = (version(&active), version(&bundled)) else {
        return;
    };
    if !updates::is_newer(&here, &built_in) {
        let _ = fs::remove_file(root(data).join(SELECTED));
        let _ = fs::remove_file(root(data).join(PENDING));
    }
}

/// Removes obsolete `engine-updates/v*` directories that are neither selected, waiting, nor currently running,
/// preventing ~600 MB per Straydog update from leaking indefinitely on disk.
pub fn prune_old_versions(data: &Path, keep_extra: Option<&str>) {
    let folder = root(data);
    let mut keep = std::collections::HashSet::new();
    for v in selection(data) {
        keep.insert(format!("v{v}"));
    }
    if let Some(v) = waiting(data) {
        keep.insert(format!("v{v}"));
    }
    if let Some(v) = keep_extra {
        keep.insert(format!("v{v}"));
    }
    for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
        let path = entry.path();
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink() || !m.is_dir()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('v') && !name.ends_with(".partial") && !keep.contains(&name) {
            let _ = fs::remove_dir_all(&path);
        }
    }
    // Also prune obsolete `engine-updates/runtime/<pack_sha256>/` directories not referenced by any kept engine version.
    let mut keep_packs = std::collections::HashSet::new();
    for version_dir in &keep {
        if let Ok(hash) = fs::read_to_string(folder.join(version_dir).join(RUNTIME_MARKER)) {
            let hash = hash.trim();
            if is_sha256_hex(hash) {
                keep_packs.insert(hash.to_ascii_lowercase());
            }
        }
    }
    let rt = runtime_root(data);
    if !keep_packs.is_empty() && rt.is_dir() && !is_symlink_path(&rt) {
        for entry in fs::read_dir(&rt).into_iter().flatten().flatten() {
            let path = entry.path();
            if is_symlink_path(&path) || !path.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".partial") && is_sha256_hex(&name) && !keep_packs.contains(&name.to_ascii_lowercase()) {
                let _ = fs::remove_dir_all(&path);
            }
        }
    }
}

/// Checks whether the volume containing `path` has at least `needed` free bytes available.
#[cfg(windows)]
fn has_free_disk_space(path: &Path, needed: u64) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let target = if path.exists() { path } else { path.parent().unwrap_or(path) };
    let wide: Vec<u16> = target.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut avail = 0u64;
    // SAFETY: valid NUL-terminated wide path and writable u64 pointer.
    if unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, std::ptr::null_mut(), std::ptr::null_mut()) } == 0 {
        return true;
    }
    avail >= needed
}

#[cfg(not(windows))]
fn has_free_disk_space(_path: &Path, _needed: u64) -> bool {
    true
}

/// Check in the background after app startup. An unreachable GitHub is a normal offline start.
/// The engine this app runs is eligible (one fetched before, or one beside the app); a person-supplied path remains their choice. With
/// none at all (an app that comes without one), the newest is fetched and selected, as [`fetch_first`] does.
/// What a look at Straydog's releases came to: About says it after "Check for updates", as it says the app's; the app's own looks say only an
/// engine that is ready, or one that could not be.
#[derive(Debug, PartialEq, Eq)]
pub enum Look {
    /// The engine that runs is the newest release's: its version.
    UpToDate(String),
    /// Nothing was fetched: why, and whether that is a trouble.
    NotLooked { why: String, trouble: bool },
    /// A newer release was fetched and checked, or that was tried: what it came to.
    Staged(Result),
}

/// The look and the fetch, with why wherever nothing is done. Evaluates metered status on the caller's thread if not pre-evaluated.
pub fn look_and_stage(settings: &Settings, data: &Path, stop: &AtomicBool, asked: bool, told: &mut dyn FnMut(&str, u64, u64)) -> Look {
    let metered = !asked && crate::machine::connection_is_metered();
    look_and_stage_with_metered(settings, data, stop, asked, metered, told)
}

/// Same as `look_and_stage`, taking a pre-evaluated `metered` flag (computed on the COM-initialized UI thread).
pub fn look_and_stage_with_metered(settings: &Settings, data: &Path, stop: &AtomicBool, asked: bool, metered: bool, told: &mut dyn FnMut(&str, u64, u64)) -> Look {
    let not = |why: String, trouble: bool| Look::NotLooked { why, trouble };
    if !asked && !settings.check_straydog_updates {
        return not(t("Straydog is not updated automatically.").into(), false);
    }
    if let Some(named) = &settings.straydog {
        return not(tf("Straydog is the engine named in the settings ({0}): Dogmind does not update it.", &[&named.display()]), false);
    }
    if stop.load(Ordering::Relaxed) {
        return not(t("The engine update was cancelled.").into(), false);
    }
    let running = running_engine(data);
    // (with none, only once the person has set the app up for this PC's way: before, the setup's choice fetches it (fetch_first), and an app
    // set up for another way fetches nothing it would not run)
    if running.is_none() && !(settings.set_up && settings.active_provider().is_some_and(|provider| provider.kind == crate::settings::Kind::Embedded)) {
        return not(t("This app has no Straydog engine of its own to update.").into(), false);
    }
    let running_version = match &running {
        Some(exe) => match version(exe) {
            Some(version) => Some(version),
            None => return not(t("The version of the Straydog engine in use could not be read.").into(), true),
        },
        None => None,
    };
    let Some(list) = release_list(stop) else { return not(t("Could not reach GitHub.").into(), true) };
    let Some(release) = newest(&list, running_version.as_deref().unwrap_or(NONE_RUNNING)) else {
        return match running_version {
            Some(version) => Look::UpToDate(version),
            None => not(t("No Straydog release for this PC was found on GitHub.").into(), true),
        };
    };
    if should_skip_failed(asked, data, &release) {
        return not(tf("Straydog {0} failed to start on this PC before, so it was not fetched again.", &[&release.version]), true);
    }
    if !asked && metered {
        return not(t("The update was not downloaded: this connection is metered. Check for updates downloads it anyway.").into(), false);
    }
    if stop.load(Ordering::Relaxed) {
        return not(t("The engine update was cancelled.").into(), false);
    }
    let _staging = STAGING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // (a first fetch the person asked for may have selected one meanwhile: it is the one that runs, and no other is fetched over it now)
    if running.is_none() {
        if let Some(fetched) = running_engine(data) {
            return Look::UpToDate(version(&fetched).unwrap_or_default());
        }
    }
    let has_local_runtime = running.is_some() || has_any_runtime_cache(data);
    let mut whole = estimated_download_bytes(&release, has_local_runtime);
    let required_bytes = whole.saturating_add(64 << 20);
    if !has_free_disk_space(data, required_bytes) {
        return not(t("Not enough free disk space to download the Straydog update.").into(), true);
    }
    let mut done = 0u64;
    let mut fetch = |asset: &Setup, target: &Path, stop: &AtomicBool| {
        let counted = !is_sums_asset(&release, asset);
        let before = done;
        let mut asset_total = asset.size;
        if counted && before.saturating_add(asset_total) > whole {
            whole = before.saturating_add(asset_total);
        }
        let result = updates::fetch_straydog_asset_told(asset, target, stop, &mut |arrived, total| {
            if counted {
                if total > asset_total {
                    asset_total = total;
                    if before.saturating_add(asset_total) > whole {
                        whole = before.saturating_add(asset_total);
                    }
                }
                told(&release.version, before + arrived, whole);
            }
        });
        if counted {
            done = before + asset_total.max(fs::metadata(target).map_or(0, |m| m.len()));
        }
        result
    };
    let outcome = stage_with(&release, running.as_deref(), settings, data, stop, &mut fetch);
    if matches!(outcome, Result::Ready(_)) {
        prune_old_versions(data, running_version.as_deref());
    }
    Look::Staged(outcome)
}

/// One staging at a time, in this app: the look after the start and a first fetch the person asked for work in the same folder, and each
/// takes away what it finds half done there (`v{version}.partial`). The second waits, and finds the first's engine.
static STAGING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The version every release is newer than: what an app with no engine compares the releases with.
const NONE_RUNNING: &str = "0.0.0";

/// The engine this app runs when the person names none: the one fetched and selected, else the one beside the app (a Dogmind up to 0.1.17
/// came with it). None for an app that has neither yet.
fn running_engine(data: &Path) -> Option<PathBuf> {
    let bundled = std::env::current_exe().ok()?.parent()?.join("straydog.exe");
    selected(data).or_else(|| bundled.is_file().then_some(bundled))
}

/// Whether this release's engine was selected before and failed to start (its version in [`FAILED`]): it is not fetched again automatically.
fn failed_before(data: &Path, release: &Candidate) -> bool {
    fs::read_to_string(root(data).join(FAILED))
        .ok()
        .is_some_and(|failed| failed.trim() == format!("v{}", release.version))
}

/// Automatic background checks skip a release recorded in [`FAILED`]; an explicit manual check (`asked == true`)
/// is allowed to retry so the user can recover after fixing an external condition (such as VRAM pressure or model updates).
fn should_skip_failed(asked: bool, data: &Path, release: &Candidate) -> bool {
    !asked && failed_before(data, release)
}

/// Removes [`FAILED`] when it matches `version`, once that version has been staged again or started cleanly.
fn clear_failed_if_matches(data: &Path, version: &str) {
    let path = root(data).join(FAILED);
    if fs::read_to_string(&path)
        .ok()
        .is_some_and(|failed| failed.trim() == format!("v{version}"))
    {
        let _ = fs::remove_file(path);
    }
}

/// The engine for a first start, asked for by the person (the setup's "Straydog on this PC") where this app has none: the newest release's,
/// fetched, checked as an update is (SHA256SUMS, GitHub's digests, the exe's version against the tag, its cuBLAS from the release's zip) and
/// selected. `told` hears the bytes that have arrived and the whole as they come (the exe and the zip). The setting that turns the background
/// look off does not hold this back: the person asked for it. The engine's path once it is there, or why it is not.
pub fn fetch_first(settings: &Settings, data: &Path, stop: &AtomicBool, told: &mut dyn FnMut(u64, u64)) -> std::result::Result<PathBuf, String> {
    // (after a staging under way, whose engine is then the one: see STAGING)
    let _staging = STAGING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(running) = running_engine(data) {
        return Ok(running);
    }
    let list = release_list(stop).ok_or_else(|| t("GitHub could not be reached to fetch the Straydog engine. It is fetched once this PC is online.").to_string())?;
    let release = newest(&list, NONE_RUNNING).ok_or_else(|| t("No Straydog release for this PC was found on GitHub.").to_string())?;
    if failed_before(data, &release) {
        return Err(tf("Straydog {0} failed to start on this PC before, so it was not fetched again.", &[&release.version]));
    }
    let has_local_runtime = has_any_runtime_cache(data);
    let mut whole = estimated_download_bytes(&release, has_local_runtime);
    let mut done = 0u64;
    let mut fetch = |asset: &Setup, target: &Path, stop: &AtomicBool| {
        let counted = !is_sums_asset(&release, asset);
        let before = done;
        let mut asset_total = asset.size;
        if counted && before.saturating_add(asset_total) > whole {
            whole = before.saturating_add(asset_total);
        }
        let result = updates::fetch_straydog_asset_told(asset, target, stop, &mut |arrived, total| {
            if counted {
                if total > asset_total {
                    asset_total = total;
                    if before.saturating_add(asset_total) > whole {
                        whole = before.saturating_add(asset_total);
                    }
                }
                told(before + arrived, whole);
            }
        });
        if counted {
            done = before + asset_total.max(fs::metadata(target).map_or(0, |m| m.len()));
        }
        result
    };
    match stage_with(&release, None, settings, data, stop, &mut fetch) {
        Result::Ready(_) | Result::ReadyNeedsModelUpdate(_) => {
            selected(data).ok_or_else(|| t("The fetched Straydog engine could not be selected.").to_string())
        }
        Result::ModelNotReady(reason) | Result::Failed(reason) => Err(reason),
    }
}

/// What a staged engine comes to: selected at once where none runs (a first start's), else waiting for the app's next start ([`WAITING`]), which
/// the person's one restart brings with the app's own update, so that the engine never changes under a conversation.
fn staged(data: &Path, version: &str, running: Option<&Path>) -> std::io::Result<()> {
    if running.is_none() {
        select(data, version)?;
        clear_failed_if_matches(data, version);
        return Ok(());
    }
    let folder = root(data);
    flushed_partial(&folder.join("waiting.partial"), version)?;
    fs::rename(folder.join("waiting.partial"), folder.join(WAITING))?;
    clear_failed_if_matches(data, version);
    Ok(())
}

/// The engine that waits for the app's next start ([`staged`]): its version, where its folder holds it and it is not the one selected.
pub fn waiting(data: &Path) -> Option<String> {
    let version = fs::read_to_string(root(data).join(WAITING)).ok()?.trim().to_string();
    let here = plain_version(&version) && root(data).join(format!("v{version}")).join("straydog.exe").is_file();
    let selected_now = selected(data).and_then(|exe| exe.parent()?.file_name()?.to_str().map(str::to_string));
    (here && selected_now.as_deref() != Some(format!("v{version}").as_str())).then_some(version)
}

/// The engine executable waiting for the app's next start ([`waiting`]), if present and
/// no custom `settings.straydog` path overrides the managed engine.
pub fn waiting_exe(settings: &Settings, data: &Path) -> Option<PathBuf> {
    if settings.straydog.is_some() {
        return None;
    }
    let version = waiting(data)?;
    let path = root(data).join(format!("v{version}")).join("straydog.exe");
    path.is_file().then_some(path)
}

/// The engine executable to query or use for model management: custom path in settings if set,
/// else a staged waiting update if present, else the currently active engine.
pub fn effective_engine(settings: &Settings, data: &Path) -> Option<PathBuf> {
    if settings.straydog.is_some() {
        return engine::find(settings);
    }
    waiting_exe(settings, data).or_else(|| engine::find(settings))
}

/// Clears `PENDING` for `attempted` without rolling back (used when the new engine started cleanly
/// and stopped only because the configured model needs to be updated to its new version).
pub fn clear_pending(data: &Path, attempted: &Path) {
    mark_ready(data, attempted);
}

/// At the app's start, before any engine runs: the engine that waits is selected (its first start may roll it back, as any update's), and no
/// longer waits. Its version where there was one.
pub fn take_waiting(data: &Path) -> Option<String> {
    let version = waiting(data);
    if let Some(version) = &version {
        select(data, version).ok()?;
    }
    let _ = fs::remove_file(root(data).join(WAITING));
    prune_old_versions(data, None);
    version
}

fn stage_with<F>(
    release: &Candidate,
    running: Option<&Path>,
    settings: &Settings,
    data: &Path,
    stop: &AtomicBool,
    fetch: &mut F,
) -> Result
where
    F: FnMut(&Setup, &Path, &AtomicBool) -> std::result::Result<(), updates::Failed>,
{
    let root = root(data);
    let version_folder = root.join(format!("v{}", release.version));
    let partial = root.join(format!("v{}.partial", release.version));
    let mut attempt = || -> std::result::Result<Result, String> {
        fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        if fs::symlink_metadata(&root).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(t("The engine update folder cannot be a link.").into());
        }
        if version_folder.exists() {
            if fs::symlink_metadata(&version_folder).is_ok_and(|meta| meta.file_type().is_symlink())
            {
                return Err(t("The engine update folder cannot be a link.").into());
            }
            let ready = version_folder.join("straydog.exe");
            let libraries_present = needed_libraries(&ready)
                .is_some_and(|names| names.iter().all(|name| version_folder.join(name).is_file()));
            if libraries_present
                && sha256(&ready).as_deref() == Some(release.exe.sha256.as_str())
                && version(&ready).as_deref() == Some(release.version.as_str())
            {
                grant_worker_access(&version_folder)?;
                match check_model_status(&ready, settings, data) {
                    ModelCheck::Ready => {
                        staged(data, &release.version, running).map_err(|error| error.to_string())?;
                        return Ok(Result::Ready(release.version.clone()));
                    }
                    ModelCheck::NeedsUpdate(_) => {
                        staged(data, &release.version, running).map_err(|error| error.to_string())?;
                        return Ok(Result::ReadyNeedsModelUpdate(release.version.clone()));
                    }
                    ModelCheck::Failed(reason) => return Ok(Result::ModelNotReady(reason)),
                }
            }
            fs::remove_dir_all(&version_folder).map_err(|error| error.to_string())?;
        }
        if partial.exists() {
            if fs::symlink_metadata(&partial).is_ok_and(|meta| meta.file_type().is_symlink()) {
                return Err(t("The engine update folder cannot be a link.").into());
            }
            fs::remove_dir_all(&partial).map_err(|error| error.to_string())?
        }
        fs::create_dir(&partial).map_err(|error| error.to_string())?;
        let sums_file = partial.join(SUMS);
        fetch(&release.sums, &sums_file, stop).map_err(|error| format!("SHA256SUMS: {error:?}"))?;
        if stop.load(Ordering::Relaxed) {
            return Err(t("The engine update was cancelled.").into());
        }
        let sums = fs::read_to_string(&sums_file).map_err(|error| error.to_string())?;
        let expected =
            sum_for(&sums, EXE).ok_or(t("SHA256SUMS does not list the standalone engine."))?;
        if expected != release.exe.sha256 {
            return Err(t("The engine digest disagrees with SHA256SUMS.").into());
        }
        let exe = partial.join("straydog.exe");
        let runtime_pack = cublas_pack_in_sums(&sums);
        // When installing from scratch on an older release that has no standalone cuBLAS pack in SHA256SUMS,
        // download the full release ZIP once and extract both straydog.exe and cuBLAS DLLs from it
        // (avoiding a 66 MB duplicate download of the standalone exe).
        let zip_first = running.is_none()
            && runtime_pack.is_none()
            && release.zip.is_some();
        let mut prefetched_zip: Option<PathBuf> = None;
        if zip_first {
            let zip_name = format!("straydog-v{}-windows-x86_64-cuda.zip", release.version);
            let zip = release.zip.as_ref().expect("checked above");
            if sum_for(&sums, &zip_name).as_deref() != Some(zip.sha256.as_str()) {
                return Err(t("The ZIP digest disagrees with SHA256SUMS.").into());
            }
            let zip_path = partial.join(&zip_name);
            fetch(zip, &zip_path, stop).map_err(|error| format!("Straydog ZIP: {error:?}"))?;
            if stop.load(Ordering::Relaxed) {
                return Err(t("The engine update was cancelled.").into());
            }
            let prefix = format!("{}/", zip_name.trim_end_matches(".zip"));
            let extracted = extract_exe_from_zip(&zip_path, &prefix, &exe)?;
            prefetched_zip = Some(zip_path);
            if !extracted {
                fetch(&release.exe, &exe, stop).map_err(|error| format!("Straydog EXE: {error:?}"))?;
            }
        } else {
            fetch(&release.exe, &exe, stop).map_err(|error| format!("Straydog EXE: {error:?}"))?;
        }
        if stop.load(Ordering::Relaxed) {
            return Err(t("The engine update was cancelled.").into());
        }
        if sha256(&exe).as_deref() != Some(expected.as_str()) {
            return Err(t("The engine file failed its SHA-256 check.").into());
        }
        copy_libraries_with(
            data,
            running,
            &exe,
            &partial,
            release,
            &sums,
            prefetched_zip.as_deref(),
            stop,
            fetch,
        )?;
        if stop.load(Ordering::Relaxed) {
            return Err(t("The engine update was cancelled.").into());
        }
        if version(&exe).as_deref() != Some(release.version.as_str()) {
            return Err(t("The engine version disagrees with the release tag.").into());
        }
        grant_worker_access(&partial)?;
        let model_check = check_model_status(&exe, settings, data);
        if let ModelCheck::Failed(reason) = model_check {
            fs::rename(&partial, &version_folder).map_err(|error| error.to_string())?;
            return Ok(Result::ModelNotReady(reason));
        }
        if stop.load(Ordering::Relaxed) {
            return Err(t("The engine update was cancelled.").into());
        }
        fs::rename(&partial, &version_folder).map_err(|error| error.to_string())?;
        staged(data, &release.version, running).map_err(|error| error.to_string())?;
        match model_check {
            ModelCheck::NeedsUpdate(_) => Ok(Result::ReadyNeedsModelUpdate(release.version.clone())),
            _ => Ok(Result::Ready(release.version.clone())),
        }
    };
    let outcome = attempt().unwrap_or_else(Result::Failed);
    match &outcome {
        Result::Failed(reason) | Result::ModelNotReady(reason) => log_failure(data, reason),
        Result::Ready(_) | Result::ReadyNeedsModelUpdate(_) => {}
    }
    if !matches!(outcome, Result::Ready(_) | Result::ReadyNeedsModelUpdate(_)) {
        let _ = fs::remove_dir_all(&partial);
    }
    outcome
}

fn imported_dll(exe: &Path, prefix: &[u8]) -> Option<String> {
    let body = fs::read(exe).ok()?;
    body.windows(prefix.len())
        .enumerate()
        .filter_map(|(at, window)| {
            if window != prefix {
                return None;
            }
            let tail = &body[at + prefix.len()..];
            let digits = tail.iter().take_while(|byte| byte.is_ascii_digit()).count();
            if !(1..=3).contains(&digits) || tail.get(digits..digits + 4)? != b".dll" {
                return None;
            }
            let major = std::str::from_utf8(&tail[..digits])
                .ok()?
                .parse::<u32>()
                .ok()?;
            let name = String::from_utf8(body[at..at + prefix.len() + digits + 4].to_vec()).ok()?;
            Some((major, name))
        })
        .max_by_key(|(major, _)| *major)
        .map(|(_, name)| name)
}

fn needed_libraries(exe: &Path) -> Option<[String; 2]> {
    // The executable imports cuBLAS. cuBLAS loads cuBLASLt itself, so the latter's
    // name need not appear in the executable's PE import table.
    let cublas = imported_dll(exe, b"cublas64_")?;
    let major = cublas.strip_prefix("cublas64_")?.strip_suffix(".dll")?;
    Some([cublas.clone(), format!("cublasLt64_{major}.dll")])
}

fn is_sums_asset(release: &Candidate, asset: &Setup) -> bool {
    asset.url == release.sums.url
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn estimated_download_bytes(release: &Candidate, has_local_runtime: bool) -> u64 {
    if has_local_runtime {
        return release.exe.size;
    }
    if let Some(zip) = &release.zip {
        return zip.size;
    }
    release.exe.size
}

fn runtime_root(data: &Path) -> PathBuf {
    root(data).join(RUNTIME)
}

fn runtime_cache_dir(data: &Path, pack_sha256: &str) -> PathBuf {
    runtime_root(data).join(pack_sha256.to_ascii_lowercase())
}

/// Whether any pack-SHA-256 runtime cache directory exists under `engine-updates/runtime/`.
fn has_any_runtime_cache(data: &Path) -> bool {
    let dir = runtime_root(data);
    if !dir.is_dir() || is_symlink_path(&dir) {
        return false;
    }
    fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            is_sha256_hex(&name) && entry.path().join(SUMS).is_file() && !is_symlink_path(&entry.path())
        })
}

/// Hard-links `src` to `dst` on the same volume (0 extra disk space, instant) and falls back to `fs::copy`.
fn link_or_copy(src: &Path, dst: &Path) -> std::io::Result<()> {
    if dst.exists() {
        let _ = fs::remove_file(dst);
    }
    if fs::hard_link(src, dst).is_ok() {
        return Ok(());
    }
    fs::copy(src, dst).map(|_| ())
}

fn is_symlink_path(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

/// Verifies that a cached runtime directory is not a symlink and every required DLL (and license, if listed) matches its recorded SHA-256.
fn verified_cache_files(dir: &Path, names: &[String; 2]) -> bool {
    if !dir.is_dir() || is_symlink_path(dir) || dir.parent().is_some_and(is_symlink_path) {
        return false;
    }
    let Ok(manifest) = fs::read_to_string(dir.join(SUMS)) else {
        return false;
    };
    let dlls_ok = names.iter().all(|name| {
        let file = dir.join(name);
        !is_symlink_path(&file)
            && sum_for(&manifest, name).is_some_and(|expected| sha256(&file).as_deref() == Some(expected.as_str()))
    });
    if !dlls_ok {
        return false;
    }
    if let Some(expected_license) = sum_for(&manifest, "NVIDIA-CUDA-LICENSE.txt") {
        let license = dir.join("NVIDIA-CUDA-LICENSE.txt");
        if is_symlink_path(&license) || sha256(&license).as_deref() != Some(expected_license.as_str()) {
            return false;
        }
    }
    true
}

/// Links verified CUDA DLLs (and license) from `engine-updates/runtime/<pack_sha256>/` into `partial`
/// and writes `runtime-pack.txt` so pruning keeps active runtime packs.
fn try_use_runtime_cache(
    data: &Path,
    pack_sha256: &str,
    names: &[String; 2],
    partial: &Path,
) -> std::result::Result<bool, String> {
    if !is_sha256_hex(pack_sha256) {
        return Ok(false);
    }
    let dir = runtime_cache_dir(data, pack_sha256);
    if !verified_cache_files(&dir, names) {
        return Ok(false);
    }
    for name in names {
        link_or_copy(&dir.join(name), &partial.join(name)).map_err(|error| error.to_string())?;
    }
    let license = dir.join("NVIDIA-CUDA-LICENSE.txt");
    if license.is_file() && !is_symlink_path(&license) {
        link_or_copy(&license, &partial.join("NVIDIA-CUDA-LICENSE.txt"))
            .map_err(|error| error.to_string())?;
    }
    let _ = fs::write(partial.join(RUNTIME_MARKER), format!("{}\n", pack_sha256.to_ascii_lowercase()));
    Ok(true)
}

/// Populates `engine-updates/runtime/<pack_sha256>/` atomically with DLLs from `source_dir` and a verified `SHA256SUMS` manifest.
fn save_to_runtime_cache(
    data: &Path,
    pack_sha256: &str,
    names: &[String; 2],
    source_dir: &Path,
) -> std::result::Result<(), String> {
    if !is_sha256_hex(pack_sha256) {
        return Ok(());
    }
    let key = pack_sha256.to_ascii_lowercase();
    let rt = runtime_root(data);
    fs::create_dir_all(&rt).map_err(|error| error.to_string())?;
    if is_symlink_path(&rt) {
        return Err(t("The engine update folder cannot be a link.").into());
    }
    let cache_dir = runtime_cache_dir(data, &key);
    if verified_cache_files(&cache_dir, names) {
        let _ = fs::write(source_dir.join(RUNTIME_MARKER), format!("{key}\n"));
        return Ok(());
    }
    let staging = rt.join(format!("{key}.partial"));
    if staging.exists() {
        if is_symlink_path(&staging) {
            return Err(t("The engine update folder cannot be a link.").into());
        }
        let _ = fs::remove_dir_all(&staging);
    }
    fs::create_dir(&staging).map_err(|error| error.to_string())?;
    let populate = || -> std::result::Result<(), String> {
        let mut manifest = String::new();
        for name in names {
            let src = source_dir.join(name);
            let dst = staging.join(name);
            link_or_copy(&src, &dst).map_err(|error| error.to_string())?;
            let digest = sha256(&dst).ok_or_else(|| t("The engine file failed its SHA-256 check.").to_string())?;
            manifest.push_str(&format!("{digest}  {name}\n"));
        }
        let license = source_dir.join("NVIDIA-CUDA-LICENSE.txt");
        if license.is_file() && !is_symlink_path(&license) {
            let dst = staging.join("NVIDIA-CUDA-LICENSE.txt");
            link_or_copy(&license, &dst).map_err(|error| error.to_string())?;
            if let Some(digest) = sha256(&dst) {
                manifest.push_str(&format!("{digest}  NVIDIA-CUDA-LICENSE.txt\n"));
            }
        }
        flushed_partial(&staging.join(SUMS), &manifest).map_err(|error| error.to_string())?;
        if cache_dir.exists() {
            if is_symlink_path(&cache_dir) {
                return Err(t("The engine update folder cannot be a link.").into());
            }
            let _ = fs::remove_dir_all(&cache_dir);
        }
        fs::rename(&staging, &cache_dir).map_err(|error| error.to_string())?;
        Ok(())
    };
    if let Err(error) = populate() {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    let _ = fs::write(source_dir.join(RUNTIME_MARKER), format!("{key}\n"));
    Ok(())
}

fn open_zip_entry<'a>(
    archive: &'a mut zip::ZipArchive<fs::File>,
    prefix: &str,
    name: &str,
) -> std::result::Result<zip::read::ZipFile<'a, fs::File>, zip::result::ZipError> {
    let prefixed = format!("{prefix}{name}");
    if archive.index_for_name(&prefixed).is_some() {
        archive.by_name(&prefixed)
    } else {
        archive.by_name(name)
    }
}

fn extract_exe_from_zip(zip_path: &Path, prefix: &str, dest: &Path) -> std::result::Result<bool, String> {
    let file = fs::File::open(zip_path).map_err(|error| error.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|error| error.to_string())?;
    let mut source = match open_zip_entry(&mut archive, prefix, "straydog.exe") {
        Ok(entry) => entry,
        Err(_) => return Ok(false),
    };
    if source.size() == 0 || source.size() > MOST_EXE {
        return Ok(false);
    }
    let mut target = fs::File::create(dest).map_err(|error| error.to_string())?;
    let copied = std::io::copy(&mut source, &mut target).map_err(|error| error.to_string())?;
    if copied != source.size() {
        return Err(t("The engine file failed its SHA-256 check.").into());
    }
    target.sync_all().map_err(|error| error.to_string())?;
    Ok(true)
}

fn extract_libraries_from_zip(
    zip_path: &Path,
    prefix: &str,
    names: &[String; 2],
    target_dir: &Path,
) -> std::result::Result<(), String> {
    let file = fs::File::open(zip_path).map_err(|error| error.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|error| error.to_string())?;
    for name in names {
        let mut source = open_zip_entry(&mut archive, prefix, name)
            .map_err(|error| tf("The release ZIP is missing {0}: {1}", &[name, &error]))?;
        if source.size() == 0 || source.size() > 512 << 20 {
            return Err(tf("The release ZIP has an invalid size for {0}.", &[name]));
        }
        let mut target = fs::File::create(target_dir.join(name)).map_err(|error| error.to_string())?;
        let copied = std::io::copy(&mut source, &mut target).map_err(|error| error.to_string())?;
        if copied != source.size() {
            return Err(tf("The release ZIP did not fully extract {0}.", &[name]));
        }
        target.sync_all().map_err(|error| error.to_string())?;
    }
    let mut license = open_zip_entry(&mut archive, prefix, "NVIDIA-CUDA-LICENSE.txt")
        .map_err(|error| {
            tf(
                "The release ZIP is missing the NVIDIA license: {0}",
                &[&error],
            )
        })?;
    if license.size() == 0 || license.size() > 1 << 20 {
        return Err(t("The release ZIP has an invalid NVIDIA license size.").into());
    }
    let mut target = fs::File::create(target_dir.join("NVIDIA-CUDA-LICENSE.txt"))
        .map_err(|error| error.to_string())?;
    std::io::copy(&mut license, &mut target).map_err(|error| error.to_string())?;
    target.sync_all().map_err(|error| error.to_string())?;
    Ok(())
}

/// The cuBLAS libraries the new engine `exe` imports, placed beside it in `partial`:
/// - When the release's `SHA256SUMS` names a standalone cuBLAS pack (`cublas-windows-x86_64-<ver>.zip`),
///   key the shared cache strictly by that pack's SHA-256 (`engine-updates/runtime/<pack_sha256>/`):
///   if already cached and verified, hard-link into `partial` with 0 bytes downloaded; otherwise fetch it
///   from the fixed `v0.1.0` release URL, verify its SHA-256, extract, and populate the cache.
/// - For older releases without a `cublas-windows-x86_64-*.zip` entry in `SHA256SUMS`, reuse the running
///   engine's same-major DLLs via hard link, or extract from the verified full release ZIP.
#[allow(clippy::too_many_arguments)]
fn copy_libraries_with<F>(
    data: &Path,
    running: Option<&Path>,
    exe: &Path,
    partial: &Path,
    release: &Candidate,
    sums: &str,
    prefetched_zip: Option<&Path>,
    stop: &AtomicBool,
    fetch: &mut F,
) -> std::result::Result<(), String>
where
    F: FnMut(&Setup, &Path, &AtomicBool) -> std::result::Result<(), updates::Failed>,
{
    let names =
        needed_libraries(exe).ok_or(t("Cannot identify the new engine's cuBLAS dependency."))?;
    // 1. Release's SHA256SUMS names a standalone cuBLAS pack (`cublas-windows-x86_64-<ver>.zip`) hosted at v0.1.0.
    //    Key cache by the pack's SHA-256 so minor cuBLAS upgrades (e.g. 13.6 -> 13.10) automatically download the new pack.
    if let Some((pack_name, pack_sha256)) = cublas_pack_in_sums(sums) {
        if try_use_runtime_cache(data, &pack_sha256, &names, partial)? {
            if let Some(zip_path) = prefetched_zip {
                let _ = fs::remove_file(zip_path);
            }
            return Ok(());
        }
        let pack_asset = Setup {
            url: format!("{RUNTIME_PACK_URL_BASE}{pack_name}"),
            size: 0,
            sha256: pack_sha256.clone(),
            parts: None,
        };
        let pack_path = partial.join(&pack_name);
        fetch(&pack_asset, &pack_path, stop).map_err(|error| format!("Straydog ZIP: {error:?}"))?;
        if sha256(&pack_path).as_deref() != Some(pack_sha256.as_str()) {
            return Err(t("The ZIP digest disagrees with SHA256SUMS.").into());
        }
        let prefix = format!("{}/", pack_name.trim_end_matches(".zip"));
        extract_libraries_from_zip(&pack_path, &prefix, &names, partial)?;
        fs::remove_file(&pack_path).map_err(|error| error.to_string())?;
        let _ = save_to_runtime_cache(data, &pack_sha256, &names, partial);
        return Ok(());
    }
    // 2. Older release without a standalone cuBLAS pack: reuse running engine's same-major DLLs via hard link.
    if let Some(running) = running {
        let old = running
            .parent()
            .ok_or(t("The current engine folder is missing."))?;
        let old_names = needed_libraries(running)
            .ok_or(t("Cannot identify the current engine's cuBLAS dependency."))?;
        if names == old_names {
            if !names.iter().all(|name| old.join(name).is_file()) {
                return Err(t("The current engine's cuBLAS DLL is missing.").into());
            }
            for name in &names {
                link_or_copy(&old.join(name), &partial.join(name)).map_err(|error| error.to_string())?;
            }
            let license = old.join("NVIDIA-CUDA-LICENSE.txt");
            if license.is_file() {
                link_or_copy(&license, &partial.join("NVIDIA-CUDA-LICENSE.txt"))
                    .map_err(|error| error.to_string())?;
            }
            return Ok(());
        }
    }
    // 3. Fallback to the full release ZIP (reusing the already-downloaded ZIP if `zip_first` fetched it).
    let zip_name = format!("straydog-v{}-windows-x86_64-cuda.zip", release.version);
    let zip_path = if let Some(existing) = prefetched_zip {
        existing.to_path_buf()
    } else {
        let zip = release.zip.as_ref().ok_or(t(
            "The new cuBLAS requires a release ZIP, but none was published.",
        ))?;
        if sum_for(sums, &zip_name).as_deref() != Some(zip.sha256.as_str()) {
            return Err(t("The ZIP digest disagrees with SHA256SUMS.").into());
        }
        let zip_path = partial.join(&zip_name);
        fetch(zip, &zip_path, stop).map_err(|error| format!("Straydog ZIP: {error:?}"))?;
        zip_path
    };
    let prefix = format!("{}/", zip_name.trim_end_matches(".zip"));
    extract_libraries_from_zip(&zip_path, &prefix, &names, partial)?;
    fs::remove_file(&zip_path).map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(test)]
fn copy_libraries<F>(
    running: Option<&Path>,
    exe: &Path,
    partial: &Path,
    release: &Candidate,
    sums: &str,
    stop: &AtomicBool,
    fetch: &mut F,
) -> std::result::Result<(), String>
where
    F: FnMut(&Setup, &Path, &AtomicBool) -> std::result::Result<(), updates::Failed>,
{
    let data = partial.parent().unwrap_or(partial);
    copy_libraries_with(data, running, exe, partial, release, sums, None, stop, fetch)
}

#[cfg(windows)]
fn worker_sid() -> std::result::Result<String, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::FreeSid;
    use windows_sys::Win32::Security::Isolation::DeriveAppContainerSidFromAppContainerName;
    let name: Vec<u16> = std::ffi::OsStr::new("Straydog.Worker")
        .encode_wide()
        .chain([0])
        .collect();
    let mut sid = std::ptr::null_mut();
    // SAFETY: The name is NUL terminated; Windows allocates sid and the string, freed below.
    unsafe {
        let result = DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &mut sid);
        if result != 0 {
            return Err(tf(
                "Cannot obtain the AppContainer SID: {0}",
                &[&format!("0x{result:08x}")],
            ));
        }
        let mut text = std::ptr::null_mut();
        if ConvertSidToStringSidW(sid, &mut text) == 0 {
            FreeSid(sid);
            return Err(tf(
                "Cannot read the AppContainer SID: {0}",
                &[&std::io::Error::last_os_error()],
            ));
        }
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        let value = String::from_utf16(std::slice::from_raw_parts(text, len))
            .map_err(|error| error.to_string());
        LocalFree(text.cast());
        FreeSid(sid);
        value
    }
}

#[cfg(windows)]
fn system_icacls() -> std::result::Result<PathBuf, String> {
    crate::machine::system_program("icacls.exe").ok_or_else(|| t("Cannot locate the Windows system directory.").into())
}

#[cfg(windows)]
fn grant_worker_access(folder: &Path) -> std::result::Result<(), String> {
    let sid = worker_sid()?;
    let icacls = system_icacls()?;
    let items = [
        (
            folder
                .parent()
                .ok_or(t("The engine update parent folder is missing."))?
                .to_path_buf(),
            format!("*{sid}:(RX)"),
        ),
        (folder.to_path_buf(), format!("*{sid}:(OI)(CI)(RX)")),
        (folder.join("straydog.exe"), format!("*{sid}:(RX)")),
    ];
    for (path, grant) in items.into_iter().chain(
        fs::read_dir(folder)
            .map_err(|error| error.to_string())?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"))
            })
            .map(|path| (path, format!("*{sid}:(RX)"))),
    ) {
        let mut grant_command = Command::new(&icacls);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            grant_command.creation_flags(0x0800_0000);
        }
        let status = grant_command
            .arg(&path)
            .arg("/grant")
            .arg(grant)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|error| error.to_string())?;
        if !status.success() {
            return Err(tf(
                "Cannot grant AppContainer access to {0}.",
                &[&path.display()],
            ));
        }
        let mut verify_command = Command::new(&icacls);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            verify_command.creation_flags(0x0800_0000);
        }
        let status = verify_command
            .arg(&path)
            .arg("/verify")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|error| error.to_string())?;
        if !status.success() {
            return Err(tf(
                "Cannot verify the access rights of {0}.",
                &[&path.display()],
            ));
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn grant_worker_access(_folder: &Path) -> std::result::Result<(), String> {
    Err(t("Engine updates are supported only on Windows.").into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A look says why wherever it fetches nothing, and the person's ("Check for updates") is not held back by the switch for the app's own looks:
    /// past it, an app with no engine of its own says so (all of this before any network).
    #[test]
    fn a_look_says_why_it_fetched_nothing_and_the_persons_goes_past_the_switch() {
        let dir = crate::in_container::tempdir().unwrap();
        let stop = AtomicBool::new(false);
        let mut told = |_: &str, _: u64, _: u64| panic!("nothing is fetched");
        let off = Settings { check_straydog_updates: false, ..Settings::default() };
        let why = |look: Look| match look {
            Look::NotLooked { why, .. } => why,
            other => panic!("{other:?}"),
        };
        assert_eq!(why(look_and_stage(&off, dir.path(), &stop, false, &mut told)), t("Straydog is not updated automatically."));
        // (asked, the switch does not hold it back: what holds it here is that this test's app has no engine and is set up for no PC's way)
        assert_eq!(why(look_and_stage(&off, dir.path(), &stop, true, &mut told)), t("This app has no Straydog engine of its own to update."));
        let named = Settings { straydog: Some(PathBuf::from(r"D:\engines\straydog.exe")), ..Settings::default() };
        let said = why(look_and_stage(&named, dir.path(), &stop, true, &mut told));
        assert!(said.contains(r"D:\engines\straydog.exe"), "{said}");
        let stopped = AtomicBool::new(true);
        assert_eq!(why(look_and_stage(&Settings::default(), dir.path(), &stopped, true, &mut told)), t("The engine update was cancelled."));
    }

    thread_local! {
        /// The files `flushed_partial` has put on the disk in this test's thread.
        pub(super) static FLUSHED: std::cell::RefCell<Vec<std::path::PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// The selection is on the disk before it takes its name, and is what was chosen. (A power cut cannot be had in a test; that the text is flushed before
    /// the move can: written unflushed, as it was, a cut just after the move left the name on zeros.)
    #[test]
    fn the_selection_is_on_the_disk_before_it_takes_its_name() {
        let dir = crate::in_container::tempdir().unwrap();
        FLUSHED.with(|flushed| flushed.borrow_mut().clear());
        atomic_selection(dir.path(), "0.1.13\n0.1.12").unwrap();
        assert_eq!(FLUSHED.with(|flushed| flushed.borrow().clone()), vec![dir.path().join("selected.partial")]);
        assert_eq!(fs::read_to_string(dir.path().join(SELECTED)).unwrap(), "0.1.13\n0.1.12");
        assert!(!dir.path().join("selected.partial").exists());
    }

    fn release(tag: &str, draft: bool, assets: &[(&str, &str)]) -> Value {
        serde_json::json!({"tag_name":tag,"draft":draft,"prerelease":true,"published_at":"2026-11-10T00:00:00Z","assets": assets.iter().map(|(name, digest)| serde_json::json!({"name":name,"size":100,"digest":format!("sha256:{digest}"),"browser_download_url":format!("https://github.com/rewroy/Straydog/releases/download/{tag}/{name}")})).collect::<Vec<_>>()})
    }

    #[test]
    fn picks_highest_published_release_across_minor_and_major_versions() {
        let hash = "a".repeat(64);
        let files = [(EXE, hash.as_str()), (SUMS, hash.as_str())];
        let body = serde_json::json!([
            release("v0.2.1", true, &files),
            release("v0.1.11", false, &files),
            release("v0.2.2", false, &files[..1]),
            release("v0.2.0", false, &files),
            release("v0.1.9", false, &files),
            release("vlatest", false, &files),
            release("v0.2..0", false, &files)
        ])
        .to_string();
        assert_eq!(newest(&body, "0.1.10").unwrap().version, "0.2.0");
        assert_eq!(newest(&body, "0.1.27").unwrap().version, "0.2.0");
        assert!(newest(&body, "0.2.0").is_none());
        assert!(newest(&body, "0.2.1").is_none());
    }

    #[test]
    fn compares_versions_numerically_across_minor_major_and_prereleases() {
        let hash = "a".repeat(64);
        let files = [(EXE, hash.as_str()), (SUMS, hash.as_str())];

        // Numeric patch/minor ordering: 0.2.10 > 0.2.9 > 0.2.2 > 0.1.27.
        let minor_series = serde_json::json!([
            release("v0.1.27", false, &files),
            release("v0.2.2", false, &files),
            release("v0.2.10", false, &files),
            release("v0.2.9", false, &files)
        ])
        .to_string();
        assert_eq!(newest(&minor_series, "0.1.27").unwrap().version, "0.2.10");
        assert_eq!(newest(&minor_series, "0.2.9").unwrap().version, "0.2.10");
        assert!(newest(&minor_series, "0.2.10").is_none());

        // Pre-release ordering: 0.1.27 < 0.2.0-rc.1 < 0.2.0-rc.2 < 0.2.0-rc.10 < 0.2.0 < 1.0.0.
        let prereleases = serde_json::json!([
            release("v0.2.0-rc.2", false, &files),
            release("v0.2.0-rc.10", false, &files),
            release("v0.2.0-rc.1", false, &files)
        ])
        .to_string();
        assert_eq!(newest(&prereleases, "0.1.27").unwrap().version, "0.2.0-rc.10");
        assert_eq!(newest(&prereleases, "0.2.0-rc.2").unwrap().version, "0.2.0-rc.10");
        assert!(newest(&prereleases, "0.2.0").is_none());

        let with_final = serde_json::json!([
            release("v0.2.0-rc.10", false, &files),
            release("v0.2.0", false, &files)
        ])
        .to_string();
        assert_eq!(newest(&with_final, "0.2.0-rc.10").unwrap().version, "0.2.0");

        let with_major = serde_json::json!([
            release("v0.2.10", false, &files),
            release("v1.0.0", false, &files)
        ])
        .to_string();
        assert_eq!(newest(&with_major, "0.2.10").unwrap().version, "1.0.0");

        // plain_version accepts semver strings safe for path segments and rejects malformed/traversal names.
        for valid in ["0.1.27", "0.2.0", "0.2.10", "0.2.0-rc.1", "0.2.0-beta-2", "1.0.0", "0.2"] {
            assert!(plain_version(valid), "expected valid version: {valid}");
        }
        for invalid in [
            "",
            "v0.2.0",
            "0.2..0",
            "../0.2.0",
            "0.2.0-",
            "0.2.0-rc..1",
            "0.2.0-.rc1",
            "0.2.0+build1",
            "1",
            "0.1.2.3",
            "latest",
            "99999999999999999999999.0.0",
        ] {
            assert!(!plain_version(invalid), "expected invalid version: {invalid}");
        }

        // selection() and waiting() accept 0.2.x versions too.
        let data = crate::in_container::tempdir().unwrap();
        let v_dir = root(data.path()).join("v0.2.0");
        fs::create_dir_all(&v_dir).unwrap();
        fs::write(v_dir.join("straydog.exe"), b"MZ").unwrap();
        atomic_selection(&root(data.path()), "0.2.0").unwrap();
        assert_eq!(selected(data.path()).as_deref(), Some(v_dir.join("straydog.exe").as_path()));
        let v_next = root(data.path()).join("v0.2.1");
        fs::create_dir_all(&v_next).unwrap();
        fs::write(v_next.join("straydog.exe"), b"MZ").unwrap();
        fs::write(root(data.path()).join(WAITING), "0.2.1").unwrap();
        assert_eq!(waiting(data.path()).as_deref(), Some("0.2.1"));
    }

    #[test]
    fn sha256sums_requires_one_exact_name_and_a_digest() {
        let hash = "a".repeat(64);
        assert_eq!(
            sum_for(&format!("{hash}  {EXE}\n"), EXE),
            Some(hash.clone())
        );
        assert_eq!(sum_for(&format!("{hash}  {EXE}.old\n"), EXE), None);
        assert_eq!(
            sum_for(&format!("{hash}  {EXE}\n{hash}  {EXE}\n"), EXE),
            None
        );
    }

    #[test]
    fn a_new_cublas_major_is_found_even_if_an_old_name_is_in_the_binary() {
        let folder = crate::in_container::tempdir().unwrap();
        let exe = folder.path().join("straydog.exe");
        fs::write(&exe, b"error cublas64_13.dll\0import cublas64_14.dll\0").unwrap();
        assert_eq!(
            imported_dll(&exe, b"cublas64_").as_deref(),
            Some("cublas64_14.dll")
        );
        assert_eq!(
            needed_libraries(&exe).unwrap(),
            ["cublas64_14.dll", "cublasLt64_14.dll"]
        );
    }

    #[test]
    fn a_new_cublas_major_comes_only_from_the_verified_release_zip() {
        use std::io::Write;
        let data = crate::in_container::tempdir().unwrap();
        let old = data.path().join("old");
        let partial = data.path().join("partial");
        fs::create_dir(&old).unwrap();
        fs::create_dir(&partial).unwrap();
        let running = old.join("straydog.exe");
        fs::write(&running, b"old cublas64_13.dll cublasLt64_13.dll").unwrap();
        let exe = partial.join("straydog.exe");
        fs::write(&exe, b"new cublas64_14.dll cublasLt64_14.dll").unwrap();
        let zip_name = "straydog-v0.1.11-windows-x86_64-cuda.zip";
        let source = data.path().join(zip_name);
        let mut archive = zip::ZipWriter::new(fs::File::create(&source).unwrap());
        let prefix = "straydog-v0.1.11-windows-x86_64-cuda/";
        for (name, body) in [
            ("cublas64_14.dll", b"MZ14".as_slice()),
            ("cublasLt64_14.dll", b"MZLT14".as_slice()),
            ("NVIDIA-CUDA-LICENSE.txt", b"license".as_slice()),
        ] {
            archive
                .start_file(
                    format!("{prefix}{name}"),
                    zip::write::SimpleFileOptions::default(),
                )
                .unwrap();
            archive.write_all(body).unwrap();
        }
        archive.finish().unwrap();
        let digest = sha256(&source).unwrap();
        let release = Candidate {
            version: "0.1.11".into(),
            exe: Setup {
                url: String::new(),
                size: 1,
                sha256: String::new(),
                parts: None,
            },
            sums: Setup {
                url: String::new(),
                size: 1,
                sha256: String::new(),
                parts: None,
            },
            zip: Some(Setup {
                url: String::new(),
                size: fs::metadata(&source).unwrap().len(),
                sha256: digest.clone(),
                parts: None,
            }),
        };
        let sums = format!("{digest}  {zip_name}\n");
        let stop = AtomicBool::new(false);
        let mut fetch = |_: &Setup, target: &Path, _: &AtomicBool| {
            fs::copy(&source, target).unwrap();
            Ok(())
        };
        copy_libraries(Some(&running), &exe, &partial, &release, &sums, &stop, &mut fetch).unwrap();
        assert_eq!(fs::read(partial.join("cublas64_14.dll")).unwrap(), b"MZ14");
        assert_eq!(
            fs::read(partial.join("cublasLt64_14.dll")).unwrap(),
            b"MZLT14"
        );
        assert_eq!(
            fs::read(partial.join("NVIDIA-CUDA-LICENSE.txt")).unwrap(),
            b"license"
        );
        assert!(!partial.join(zip_name).exists());
        assert!(
            copy_libraries(Some(&running), &exe, &partial, &release, "bad sum", &stop, &mut fetch)
                .is_err()
        );
    }

    #[test]
    fn a_missing_same_major_library_does_not_trigger_the_full_zip() {
        let data = crate::in_container::tempdir().unwrap();
        let old = data.path().join("old");
        let partial = data.path().join("partial");
        fs::create_dir(&old).unwrap();
        fs::create_dir(&partial).unwrap();
        let running = old.join("straydog.exe");
        let exe = partial.join("straydog.exe");
        fs::write(&running, b"cublas64_13.dll").unwrap();
        fs::write(&exe, b"cublas64_13.dll").unwrap();
        let release = Candidate {
            version: "0.1.11".into(),
            exe: Setup {
                url: String::new(),
                size: 1,
                sha256: String::new(),
                parts: None,
            },
            sums: Setup {
                url: String::new(),
                size: 1,
                sha256: String::new(),
                parts: None,
            },
            zip: None,
        };
        let stop = AtomicBool::new(false);
        let mut fetched = false;
        let mut fetch = |_: &Setup, _: &Path, _: &AtomicBool| {
            fetched = true;
            Ok(())
        };
        let error =
            copy_libraries(Some(&running), &exe, &partial, &release, "", &stop, &mut fetch).unwrap_err();
        assert!(error.contains("cuBLAS DLL"), "{error}");
        assert!(!fetched);
    }

    #[test]
    fn an_unresponsive_release_server_does_not_hold_the_check_open() {
        use std::net::TcpListener;
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!(
            "http://127.0.0.1:{}/releases",
            server.local_addr().unwrap().port()
        );
        let waiting = std::thread::spawn(move || {
            let (client, _) = server.accept().unwrap();
            std::thread::sleep(Duration::from_millis(300));
            drop(client);
        });
        let start = Instant::now();
        assert!(release_list_at(
            &address,
            Duration::from_millis(100),
            &AtomicBool::new(false)
        )
        .is_none());
        assert!(start.elapsed() < Duration::from_millis(250));
        waiting.join().unwrap();
    }

    #[test]
    fn a_failed_engine_returns_to_the_previous_selected_version() {
        let data = crate::in_container::tempdir().unwrap();
        let folder = root(data.path());
        for version in ["0.1.11", "0.1.12"] {
            let location = folder.join(format!("v{version}"));
            fs::create_dir_all(&location).unwrap();
            fs::write(location.join("straydog.exe"), b"MZ").unwrap();
        }
        select(data.path(), "0.1.11").unwrap();
        let first = selected(data.path()).unwrap();
        mark_ready(data.path(), &first);
        assert!(
            !rollback_if_pending(data.path(), &first),
            "a later unrelated failure keeps the working engine"
        );
        select(data.path(), "0.1.12").unwrap();
        assert!(selected(data.path())
            .unwrap()
            .to_string_lossy()
            .contains("v0.1.12"));
        mark_ready(data.path(), &first);
        assert_eq!(fs::read_to_string(folder.join(PENDING)).unwrap(), "v0.1.12");
        let second = selected(data.path()).unwrap();
        assert!(!rollback_if_pending(data.path(), &first));
        assert!(rollback_if_pending(data.path(), &second));
        assert!(selected(data.path())
            .unwrap()
            .to_string_lossy()
            .contains("v0.1.11"));
        assert_eq!(fs::read_to_string(folder.join(FAILED)).unwrap(), "v0.1.12");
    }

    #[test]
    fn an_engine_that_ends_before_it_is_ready_returns_to_the_previous_version() {
        let data = crate::in_container::tempdir().unwrap();
        let folder = root(data.path());
        for version in ["0.1.10", "0.1.11"] {
            let location = folder.join(format!("v{version}"));
            fs::create_dir_all(&location).unwrap();
            fs::write(location.join("straydog.exe"), b"MZ").unwrap();
        }
        select(data.path(), "0.1.10").unwrap();
        let previous = selected(data.path()).unwrap();
        mark_ready(data.path(), &previous);
        select(data.path(), "0.1.11").unwrap();
        let newer = selected(data.path()).unwrap();
        assert!(newer.to_string_lossy().contains("v0.1.11"));

        // None of these is the first start of the newer engine failing before it was ready.
        assert!(
            !roll_back_after_failed_start(data.path(), true, false, Some(&newer)),
            "an engine that had been ready is not rolled back"
        );
        assert!(
            !roll_back_after_failed_start(data.path(), false, true, Some(&newer)),
            "only the bundled engine is rolled back"
        );
        assert!(
            !roll_back_after_failed_start(data.path(), true, true, Some(&previous)),
            "an engine that is not the selected one is not rolled back"
        );
        assert!(
            !roll_back_after_failed_start(data.path(), true, true, None),
            "no engine was started"
        );
        assert_eq!(selected(data.path()).as_deref(), Some(newer.as_path()));
        assert!(folder.join(PENDING).is_file());
        assert!(!folder.join(FAILED).exists());

        assert!(roll_back_after_failed_start(
            data.path(),
            true,
            true,
            Some(&newer)
        ));
        let now = selected(data.path()).unwrap();
        assert_eq!(now, previous);
        assert!(!now.to_string_lossy().contains("v0.1.11"));
        assert_eq!(fs::read_to_string(folder.join(FAILED)).unwrap(), "v0.1.11");
        assert!(!folder.join(PENDING).exists());

        assert!(
            !roll_back_after_failed_start(data.path(), true, true, Some(&newer)),
            "a second failure does not roll back again"
        );
        assert_eq!(selected(data.path()).as_deref(), Some(previous.as_path()));
    }

    #[cfg(windows)]
    #[test]
    fn staged_engine_and_libraries_get_the_workers_acl() {
        if crate::in_container::cannot_run(crate::in_container::FOLDERS) {
            return;
        }
        let data = crate::in_container::tempdir().unwrap();
        let folder = data.path().join("v0.1.11.partial");
        fs::create_dir(&folder).unwrap();
        for name in ["straydog.exe", "cublas64_13.dll", "cublasLt64_13.dll"] {
            fs::write(folder.join(name), b"MZ").unwrap();
        }
        grant_worker_access(&folder).unwrap();
        let sid = worker_sid().unwrap();
        for path in [
            folder.clone(),
            folder.join("straydog.exe"),
            folder.join("cublas64_13.dll"),
            folder.join("cublasLt64_13.dll"),
        ] {
            let output = Command::new("icacls.exe").arg(&path).output().unwrap();
            assert!(output.status.success(), "{}", path.display());
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(
                text.contains(&sid) || text.contains("Straydog.Worker"),
                "{}: {text}",
                path.display()
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_new_engine_must_confirm_the_model_before_it_can_be_selected() {
        let data = crate::in_container::tempdir().unwrap();
        let source = data.path().join("fake.rs");
        fs::write(&source, r#"
            fn main() {
                let args: Vec<String> = std::env::args().collect();
                if args.iter().any(|arg| arg == "--version") { println!("straydog 0.1.11"); return }
                assert!(args.iter().any(|arg| arg == "--check-model"));
                assert!(args.iter().any(|arg| arg == "--config"));
                let name = std::env::current_exe().unwrap().file_stem().unwrap().to_string_lossy().to_string();
                match name.as_str() {
                    "ready" => println!("Straydog model ready: Qwen3.8-Flash-Next / ISTA-DASLab / IQ2_XS in C:\\models (3 files)"),
                    "missing" => { eprintln!("verification tree is missing"); std::process::exit(1) }
                    _ => std::process::exit(2),
                }
            }
        "#).unwrap();
        let ready = data.path().join("ready.exe");
        let status = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .arg(&source)
            .arg("-o")
            .arg(&ready)
            .status()
            .unwrap();
        assert!(status.success());
        let missing = data.path().join("missing.exe");
        let unknown = data.path().join("unknown.exe");
        fs::copy(&ready, &missing).unwrap();
        fs::copy(&ready, &unknown).unwrap();
        let settings = Settings::default();
        assert!(
            check_model(&ready, &settings, data.path()).is_ok(),
            "no model has been configured"
        );
        fs::write(engine::config_path(data.path()), "model = 'C:/models'\n").unwrap();
        assert!(check_model(&ready, &settings, data.path()).is_ok());
        assert!(check_model(&missing, &settings, data.path())
            .unwrap_err()
            .contains("verification tree is missing"));
        assert!(check_model(&unknown, &settings, data.path())
            .unwrap_err()
            .contains("Straydog"));
    }

    /// When `engine.toml` points to a model, drafter, or vision path the user deleted or moved,
    /// `straydog --check-model` still proves the new binary starts and parses flags, so a
    /// missing-path error (os error 2) does not block updating Straydog — while real errors
    /// (unsupported flags, other check failures, or errors on an existing path) still block it.
    #[test]
    fn a_model_check_allows_updating_when_the_configured_path_no_longer_exists_on_disk() {
        if crate::in_container::cannot_run(crate::in_container::FOLDERS) {
            return;
        }
        let data = crate::in_container::tempdir().unwrap();
        let source = data.path().join("stale_check.rs");
        fs::write(&source, r#"
            fn main() {
                let args: Vec<String> = std::env::args().collect();
                if args.iter().any(|arg| arg == "--version") {
                    println!("straydog 0.1.35");
                    return;
                }
                if !args.iter().any(|arg| arg == "--check-model") {
                    std::process::exit(2);
                }
                let at = args.iter().position(|arg| arg == "--config").unwrap();
                let cfg = std::fs::read_to_string(&args[at + 1]).unwrap();
                let mode = std::env::current_exe().unwrap();
                let name = mode.file_stem().unwrap().to_str().unwrap();
                let extract = |key: &str| -> Option<String> {
                    cfg.lines().find_map(|line| {
                        let (k, v) = line.split_once('=')?;
                        (k.trim() == key).then(|| v.trim().trim_matches('\'').to_string())
                    })
                };
                match name {
                    "missing_model" => {
                        let p = extract("model").unwrap();
                        eprintln!("model {p}: The system cannot find the file specified. (os error 2)");
                        std::process::exit(1);
                    }
                    "warn_then_missing_model" => {
                        let p = extract("model").unwrap();
                        eprintln!("pins warning: ignored");
                        eprintln!("model {p}: The system cannot find the file specified. (os error 2)");
                        std::process::exit(1);
                    }
                    "missing_drafter" => {
                        let p = extract("model_draft").unwrap();
                        eprintln!("drafter {p}: The system cannot find the file specified. (os error 2)");
                        std::process::exit(1);
                    }
                    "missing_vision" => {
                        let p = extract("model_vision").unwrap();
                        eprintln!("vision encoder {p}: The system cannot find the file specified. (os error 2)");
                        std::process::exit(1);
                    }
                    "other_error" => {
                        eprintln!("the verification tree is missing");
                        std::process::exit(1);
                    }
                    "bad_flag" => {
                        let p = extract("model").unwrap();
                        eprintln!("model {p}: The system cannot find the file specified. (os error 2)");
                        std::process::exit(2);
                    }
                    _ => std::process::exit(3),
                }
            }
        "#).unwrap();
        let missing_model = data.path().join("missing_model.exe");
        assert!(Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .arg(&source)
            .arg("-o")
            .arg(&missing_model)
            .status()
            .unwrap()
            .success());
        let warn_then_missing = data.path().join("warn_then_missing_model.exe");
        let missing_drafter = data.path().join("missing_drafter.exe");
        let missing_vision = data.path().join("missing_vision.exe");
        let other_error = data.path().join("other_error.exe");
        let bad_flag = data.path().join("bad_flag.exe");
        for copy in [&warn_then_missing, &missing_drafter, &missing_vision, &other_error, &bad_flag] {
            fs::copy(&missing_model, copy).unwrap();
        }
        let settings = Settings::default();
        let gone_model = data.path().join("deleted-model");
        let gone_drafter = data.path().join("deleted-drafter");
        let gone_vision = data.path().join("deleted-mmproj.gguf");
        let existing_model = data.path().join("existing-model");
        fs::create_dir(&existing_model).unwrap();

        fs::write(
            engine::config_path(data.path()),
            format!(
                "model = '{}'\nmodel_draft = '{}'\nmodel_vision = '{}'\n",
                gone_model.display(),
                gone_drafter.display(),
                gone_vision.display(),
            ),
        ).unwrap();
        assert!(check_model(&missing_model, &settings, data.path()).is_ok());
        assert!(check_model(&warn_then_missing, &settings, data.path()).is_ok());
        assert!(check_model(&missing_drafter, &settings, data.path()).is_ok());
        assert!(check_model(&missing_vision, &settings, data.path()).is_ok());
        assert!(check_model(&other_error, &settings, data.path())
            .unwrap_err()
            .contains("verification tree is missing"));
        assert!(check_model(&bad_flag, &settings, data.path())
            .unwrap_err()
            .contains("Straydog"));

        // When the configured model folder actually exists on disk, a `model <path>: ...`
        // failure is a genuine incompatibility and must still block the update.
        fs::write(
            engine::config_path(data.path()),
            format!("model = '{}'\n", existing_model.display()),
        ).unwrap();
        assert!(check_model(&missing_model, &settings, data.path()).is_err());

        // When the configured model folder exists and `--check-model` reports a pinned file
        // size/verity mismatch (model updated to a new version), `is_model_update_error`
        // recognizes it so the Straydog update proceeds and Dogmind guides the user to update.
        let size_err = format!(
            "{}: 24719106144 bytes where the pinned file has 25096552544",
            existing_model.join("Qwen4-35B-A3B-UD-Q4_K_XL-00001-of-00002.gguf").display()
        );
        assert!(is_model_update_error(data.path(), &size_err));
        assert!(is_model_update_error(data.path(), "tree root digest mismatch (not the pinned model-00001.gguf)"));
        assert!(is_model_update_error(data.path(), "Straydog asset size mismatch: model-00001.gguf"));
        assert!(is_model_update_error(data.path(), "Straydog failed to start (Straydog asset size mismatch: model-00001.gguf); see the server log"));
        assert!(is_model_update_error(data.path(), "Straydog verity tree of model-00001.gguf: root digest mismatch"));
        assert!(is_model_update_error(data.path(), "Straydog failed to start (verity digest mismatch: model-00001.gguf); see the server log"));
        assert!(is_model_update_error(data.path(), "size mismatch: model-00001.gguf (run `straydog fetch` or `straydog setup` to update the model)"));
        // Non-shard files (tokenizer.json, mmproj) and OS I/O errors must NOT be treated as replaceable model updates.
        assert!(!is_model_update_error(data.path(), "C:\\m\\tokenizer.json: 100 bytes where the pinned file has 200"));
        assert!(!is_model_update_error(data.path(), "C:\\m\\mmproj-BF16.gguf: 100 bytes where the pinned file has 200"));
        assert!(!is_model_update_error(data.path(), "Straydog failed to start (verity digest mismatch: mmproj-BF16.gguf); see the server log"));
        assert!(!is_model_update_error(data.path(), "Straydog verity tree of model-00001.gguf: Access is denied. (os error 5)"));
        assert!(!is_model_update_error(data.path(), "Access is denied. (os error 5) (not the pinned model-00001.gguf)"));
        assert!(!is_model_update_error(data.path(), "Straydog asset digest mismatch: model-00001.gguf"));
        assert!(!is_model_update_error(data.path(), "the verification tree is missing"));
        // If the model folder does not exist, it is not a model-version update.
        fs::write(
            engine::config_path(data.path()),
            format!("model = '{}'\n", gone_model.display()),
        ).unwrap();
        assert!(!is_model_update_error(data.path(), &size_err));
    }

    /// When a new Straydog release updates a pinned model's asset (size or verity mismatch on an
    /// existing model folder), `stage_with` stages the new engine cleanly and returns
    /// `Result::ReadyNeedsModelUpdate` instead of blocking the Straydog update.
    #[cfg(windows)]
    #[test]
    fn a_pinned_model_update_stages_the_new_engine_and_flags_model_update_needed() {
        if crate::in_container::cannot_run(crate::in_container::FOLDERS) {
            return;
        }
        let data = crate::in_container::tempdir().unwrap();
        let model_dir = data.path().join("model-old");
        fs::create_dir(&model_dir).unwrap();
        let source = data.path().join("updated_pin.rs");
        fs::write(&source, r#"
            fn main() {
                let args: Vec<String> = std::env::args().collect();
                if args.iter().any(|arg| arg == "--version") { println!("straydog 0.1.37"); return }
                if args.iter().any(|arg| arg == "--check-model") {
                    eprintln!("C:\\models\\shard.gguf: 24719106144 bytes where the pinned file has 25096552544");
                    std::process::exit(1);
                }
                if args.iter().any(|arg| arg == "--dlls") { println!("cublas64_13.dll cublasLt64_13.dll"); }
            }
        "#).unwrap();
        let candidate_exe = data.path().join("updated_pin.exe");
        assert!(Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .arg(&source)
            .arg("-o")
            .arg(&candidate_exe)
            .status()
            .unwrap()
            .success());
        let old = data.path().join("installed");
        fs::create_dir(&old).unwrap();
        let running = old.join("straydog.exe");
        fs::copy(&candidate_exe, &running).unwrap();
        for name in ["cublas64_13.dll", "cublasLt64_13.dll"] {
            fs::write(old.join(name), b"MZ").unwrap();
        }
        let hash = sha256(&candidate_exe).unwrap();
        let sums = format!("{hash}  {EXE}\n");
        let release = Candidate {
            version: "0.1.37".into(),
            exe: Setup { url: EXE.into(), size: fs::metadata(&candidate_exe).unwrap().len(), sha256: hash, parts: None },
            sums: Setup { url: SUMS.into(), size: sums.len() as u64, sha256: format!("{:x}", Sha256::digest(sums.as_bytes())), parts: None },
            zip: None,
        };
        let settings = Settings::default();
        let stop = AtomicBool::new(false);
        fs::write(engine::config_path(data.path()), format!("model = '{}'\n", model_dir.display())).unwrap();
        let mut fetched = |asset: &Setup, path: &Path, _: &AtomicBool| {
            if asset.url == SUMS {
                fs::write(path, &sums).unwrap()
            } else {
                fs::copy(&candidate_exe, path).unwrap();
            }
            Ok(())
        };
        let outcome = stage_with(&release, Some(&running), &settings, data.path(), &stop, &mut fetched);
        assert_eq!(outcome, Result::ReadyNeedsModelUpdate("0.1.37".into()));
        let waiting_path = waiting_exe(&settings, data.path()).expect("new engine staged and waiting");
        assert_eq!(check_installed_model_needs_update(&waiting_path, &settings, data.path()), Some(true));
        assert_eq!(effective_engine(&settings, data.path()), Some(waiting_path));
        // Custom settings.straydog overrides waiting_exe.
        let mut custom = settings.clone();
        custom.straydog = Some(running.clone());
        assert_eq!(waiting_exe(&custom, data.path()), None);
        assert!(!root(data.path()).join(FAILED).exists());
        // Promoting the waiting engine writes PENDING; clear_pending clears it without rolling back.
        assert_eq!(take_waiting(data.path()), Some("0.1.37".into()));
        let active = selected(data.path()).unwrap();
        assert!(root(data.path()).join(PENDING).is_file());
        clear_pending(data.path(), &active);
        assert!(!root(data.path()).join(PENDING).exists());
        assert_eq!(selected(data.path()), Some(active));
    }

    #[test]
    fn transient_resource_start_errors_are_recognized_without_masking_engine_faults() {
        for resource_err in [
            "Straydog failed to start (the GPU budget cannot hold the model's dense weights: `auto` took 2.94 GiB, what the GPU had free less a margin for the desktop; close what holds its memory, or give --vram); see the server log and restart the server",
            "the GPU budget cannot hold the attention state; raise --vram",
            "too little free GPU memory for Straydog: 0.8 GiB",
            "GPU 0 has 2.1 GiB free for a 6.0 GiB budget after 10 s: another process holds its memory",
            "Windows startup reduced the given GPU budgets [6.00] GiB to [2.50] GiB after leaving its safety margin; the reduced startup budget is still too small for this placement; the GPU budget cannot hold the model's dense weights; raise --vram",
            "GPU 0: the memory budget could not be reduced after the wait timeout; not enough GPU memory to serve this request",
            "CUDA out of memory",
            "Straydog's worker exited (exit code 0xC0000017 STATUS_NO_MEMORY: out of memory)",
        ] {
            assert!(
                is_transient_resource_start_error(resource_err),
                "expected resource error to skip rollback: {resource_err}"
            );
        }
        for engine_err in [
            "an illegal memory access was encountered",
            "Straydog crashed: access violation (0xC0000005) reading 0x0 at straydog.exe+0x1234",
            "invalid Straydog VRAM budget \"abc\"",
            "one Straydog VRAM budget per GPU",
            "Straydog asset size mismatch: Qwen4-35B-A3B-UD-Q4_K_XL-00001-of-00002.gguf",
            "unrecognized option --unknown",
        ] {
            assert!(
                !is_transient_resource_start_error(engine_err),
                "genuine engine error must still allow rollback: {engine_err}"
            );
        }
    }

    #[test]
    fn manual_update_check_retries_failed_release_and_clears_failed_marker() {
        let data = crate::in_container::tempdir().unwrap();
        let folder = root(data.path());
        for version in ["0.1.34", "0.1.37"] {
            let location = folder.join(format!("v{version}"));
            fs::create_dir_all(&location).unwrap();
            fs::write(location.join("straydog.exe"), b"MZ").unwrap();
        }
        select(data.path(), "0.1.34").unwrap();
        let old = selected(data.path()).unwrap();
        mark_ready(data.path(), &old);
        select(data.path(), "0.1.37").unwrap();
        let newer = selected(data.path()).unwrap();
        assert!(rollback_if_pending(data.path(), &newer));
        assert_eq!(fs::read_to_string(folder.join(FAILED)).unwrap(), "v0.1.37");

        let release = Candidate {
            version: "0.1.37".into(),
            exe: Setup { url: EXE.into(), size: 2, sha256: "0".repeat(64), parts: None },
            sums: Setup { url: SUMS.into(), size: 2, sha256: "0".repeat(64), parts: None },
            zip: None,
        };
        assert!(should_skip_failed(false, data.path(), &release), "automatic checks still skip failed release");
        assert!(!should_skip_failed(true, data.path(), &release), "manual check is allowed to retry failed release");

        // Re-staging the retried version clears the matching FAILED marker.
        staged(data.path(), "0.1.37", Some(&old)).unwrap();
        assert_eq!(waiting(data.path()).as_deref(), Some("0.1.37"));
        assert!(!folder.join(FAILED).exists());

        // Different version in FAILED is preserved; matching version is cleared on mark_ready too.
        fs::write(folder.join(FAILED), "v0.1.36").unwrap();
        clear_failed_if_matches(data.path(), "0.1.37");
        assert_eq!(fs::read_to_string(folder.join(FAILED)).unwrap(), "v0.1.36");

        fs::write(folder.join(FAILED), "v0.1.37").unwrap();
        assert_eq!(take_waiting(data.path()).as_deref(), Some("0.1.37"));
        let active = selected(data.path()).unwrap();
        mark_ready(data.path(), &active);
        assert!(!folder.join(FAILED).exists());
    }

    /// A new engine whose model check runs out of time (Defender looking at it the first time it runs) is not selected, and nothing holds it against
    /// the engine: it stays where it was put, no failure is kept for its version, and the next look checks it again and selects it.
    #[cfg(windows)]
    #[test]
    fn a_model_check_that_runs_out_of_time_is_tried_again_at_the_next_look() {
        if crate::in_container::cannot_run(crate::in_container::FOLDERS) {
            return;
        }
        let data = crate::in_container::tempdir().unwrap();
        let source = data.path().join("slow.rs");
        fs::write(&source, r#"
            fn main() {
                let args: Vec<String> = std::env::args().collect();
                if args.iter().any(|arg| arg == "--version") { println!("straydog 0.1.11"); return }
                if args.iter().any(|arg| arg == "--check-model") {
                    let at = args.iter().position(|arg| arg == "--config").unwrap();
                    if std::fs::read_to_string(&args[at + 1]).unwrap().contains("slow") {
                        std::thread::sleep(std::time::Duration::from_secs(60));
                    }
                    println!("Straydog model ready: Qwen3.8-Flash-Next / ISTA-DASLab / IQ2_XS in C:\\models (3 files)"); return;
                }
                if args.iter().any(|arg| arg == "--dlls") { println!("cublas64_13.dll cublasLt64_13.dll"); }
            }
        "#).unwrap();
        let candidate_exe = data.path().join("slow.exe");
        assert!(Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into())).arg(&source).arg("-o").arg(&candidate_exe).status().unwrap().success());
        let old = data.path().join("installed");
        fs::create_dir(&old).unwrap();
        let running = old.join("straydog.exe");
        fs::copy(&candidate_exe, &running).unwrap();
        // (the libraries it names, beside the engine that runs, as an update copies them from there)
        for name in ["cublas64_13.dll", "cublasLt64_13.dll"] {
            fs::write(old.join(name), b"MZ").unwrap();
        }
        let hash = sha256(&candidate_exe).unwrap();
        let sums = format!("{hash}  {EXE}\n");
        let release = Candidate {
            version: "0.1.11".into(),
            exe: Setup { url: EXE.into(), size: fs::metadata(&candidate_exe).unwrap().len(), sha256: hash, parts: None },
            sums: Setup { url: SUMS.into(), size: sums.len() as u64, sha256: format!("{:x}", Sha256::digest(sums.as_bytes())), parts: None },
            zip: None,
        };
        let settings = Settings::default();
        let stop = AtomicBool::new(false);
        TEST_CHECK_LIMIT.with(|limit| limit.set(Some(Duration::from_secs(1))));
        fs::write(engine::config_path(data.path()), "model = 'slow'\n").unwrap();
        let mut fetched = |asset: &Setup, path: &Path, _: &AtomicBool| {
            if asset.url == SUMS {
                fs::write(path, &sums).unwrap()
            } else {
                fs::copy(&candidate_exe, path).unwrap();
            }
            Ok(())
        };
        let started = Instant::now();
        let outcome = stage_with(&release, Some(&running), &settings, data.path(), &stop, &mut fetched);
        assert!(matches!(&outcome, Result::ModelNotReady(reason) if reason == t("The new Straydog model check timed out.")), "{outcome:?}");
        // (the check's limit, 1 s, ended it, not the 60 s its program sleeps: the stage's other steps on the clock, the new program's runs (--version,
        // --dlls) and Defender's first look at it, took 4.8 s beside the crate's other tests where the stage took 2-3 s alone)
        assert!(started.elapsed() < Duration::from_secs(30), "ended at its limit: {:?}", started.elapsed());
        assert!(selected(data.path()).is_none());
        assert!(root(data.path()).join("v0.1.11/straydog.exe").is_file(), "the update stays where it was put");
        assert!(!root(data.path()).join(FAILED).exists(), "nothing is held against the engine");
        // (the next look: the program is there and checked again, in its time now)
        fs::write(engine::config_path(data.path()), "model = 'ready'\n").unwrap();
        let mut no_download = |_: &Setup, _: &Path, _: &AtomicBool| -> std::result::Result<(), updates::Failed> { panic!("the update put in place should be checked again") };
        assert_eq!(stage_with(&release, Some(&running), &settings, data.path(), &stop, &mut no_download), Result::Ready("0.1.11".into()));
        TEST_CHECK_LIMIT.with(|limit| limit.set(None));
        assert_eq!(model_check_limit(), Duration::from_secs(30));
    }

    /// An app that comes without an engine (0.1.18 on): with none running, the first release fetched brings its cuBLAS from the release's zip,
    /// checked against SHA256SUMS, and is selected at once; it is then the engine the app runs, and a release that failed to start before is
    /// not fetched again.
    #[test]
    fn an_app_without_an_engine_selects_the_first_one_fetched_with_its_cublas_from_the_zip() {
        use std::io::Write;
        if crate::in_container::cannot_run(crate::in_container::FOLDERS) {
            return;
        }
        let data = crate::in_container::tempdir().unwrap();
        let source = data.path().join("engine.rs");
        fs::write(&source, r#"
            fn main() {
                let args: Vec<String> = std::env::args().collect();
                if args.iter().any(|arg| arg == "--version") { println!("straydog 0.1.18"); return }
                if args.iter().any(|arg| arg == "--dlls") { println!("cublas64_13.dll cublasLt64_13.dll"); }
            }
        "#).unwrap();
        let candidate_exe = data.path().join("engine.exe");
        assert!(Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into())).arg(&source).arg("-o").arg(&candidate_exe).status().unwrap().success());
        let zip_name = "straydog-v0.1.18-windows-x86_64-cuda.zip";
        let zip_file = data.path().join(zip_name);
        let mut archive = zip::ZipWriter::new(fs::File::create(&zip_file).unwrap());
        for (name, body) in [("cublas64_13.dll", b"MZ13".as_slice()), ("cublasLt64_13.dll", b"MZLT13".as_slice()), ("NVIDIA-CUDA-LICENSE.txt", b"license".as_slice())] {
            archive.start_file(format!("straydog-v0.1.18-windows-x86_64-cuda/{name}"), zip::write::SimpleFileOptions::default()).unwrap();
            archive.write_all(body).unwrap();
        }
        archive.finish().unwrap();
        let (exe_hash, zip_hash) = (sha256(&candidate_exe).unwrap(), sha256(&zip_file).unwrap());
        let sums = format!("{exe_hash}  {EXE}\n{zip_hash}  {zip_name}\n");
        let release = Candidate {
            version: "0.1.18".into(),
            exe: Setup { url: EXE.into(), size: fs::metadata(&candidate_exe).unwrap().len(), sha256: exe_hash, parts: None },
            sums: Setup { url: SUMS.into(), size: sums.len() as u64, sha256: format!("{:x}", Sha256::digest(sums.as_bytes())), parts: None },
            zip: Some(Setup { url: zip_name.into(), size: fs::metadata(&zip_file).unwrap().len(), sha256: zip_hash, parts: None }),
        };
        let stop = AtomicBool::new(false);
        let mut asked = Vec::new();
        let mut fetched = |asset: &Setup, path: &Path, _: &AtomicBool| {
            asked.push(asset.url.clone());
            match asset.url.as_str() {
                SUMS => fs::write(path, &sums).unwrap(),
                EXE => { fs::copy(&candidate_exe, path).unwrap(); }
                _ => { fs::copy(&zip_file, path).unwrap(); }
            }
            Ok(())
        };
        assert!(selected(data.path()).is_none());
        let outcome = stage_with(&release, None, &Settings::default(), data.path(), &stop, &mut fetched);
        assert_eq!(outcome, Result::Ready("0.1.18".into()));
        assert_eq!(asked, [SUMS, zip_name, EXE], "when the zip has no straydog.exe, it falls back to fetching the standalone exe");
        let engine = selected(data.path()).expect("the first one fetched is selected");
        assert_eq!(engine, root(data.path()).join("v0.1.18").join("straydog.exe"));
        let folder = engine.parent().unwrap();
        assert_eq!(fs::read(folder.join("cublas64_13.dll")).unwrap(), b"MZ13");
        assert_eq!(fs::read(folder.join("cublasLt64_13.dll")).unwrap(), b"MZLT13");
        assert!(folder.join("NVIDIA-CUDA-LICENSE.txt").is_file() && !folder.join(zip_name).exists());
        assert_eq!(running_engine(data.path()).as_deref(), Some(engine.as_path()), "the one the app runs now");
        // (its first start is the one that may roll it back, as for any update: with none before it, to no engine)
        assert!(rollback_if_pending(data.path(), &engine));
        assert!(selected(data.path()).is_none());
        assert!(failed_before(data.path(), &release), "and it is not fetched again");
    }

    #[cfg(windows)]
    #[test]
    fn failed_digest_or_model_check_cannot_replace_the_running_engine() {
        if crate::in_container::cannot_run(crate::in_container::FOLDERS) {
            return;
        }
        let data = crate::in_container::tempdir().unwrap();
        let source = data.path().join("candidate.rs");
        fs::write(&source, r#"
            fn main() {
                let args: Vec<String> = std::env::args().collect();
                if args.iter().any(|arg| arg == "--version") { println!("straydog 0.1.11"); return }
                if args.iter().any(|arg| arg == "--check-model") {
                    let at = args.iter().position(|arg| arg == "--config").unwrap();
                    if std::fs::read_to_string(&args[at + 1]).unwrap().contains("missing") {
                        eprintln!("verification tree is missing"); std::process::exit(1);
                    }
                    println!("Straydog model ready: Qwen3.8-Flash-Next / ISTA-DASLab / IQ2_XS in C:\\models (3 files)"); return;
                }
                if args.iter().any(|arg| arg == "--dlls") { println!("cublas64_13.dll cublasLt64_13.dll"); }
            }
        "#).unwrap();
        let candidate_exe = data.path().join("candidate.exe");
        assert!(
            Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
                .arg(&source)
                .arg("-o")
                .arg(&candidate_exe)
                .status()
                .unwrap()
                .success()
        );
        let old = data.path().join("installed");
        fs::create_dir(&old).unwrap();
        let running = old.join("straydog.exe");
        fs::copy(&candidate_exe, &running).unwrap();
        for name in ["cublas64_13.dll", "cublasLt64_13.dll"] {
            fs::write(old.join(name), b"MZ").unwrap();
        }
        assert!(imported_dll(&candidate_exe, b"cublas64_").as_deref() == Some("cublas64_13.dll"));
        let hash = sha256(&candidate_exe).unwrap();
        let sums = format!("{hash}  {EXE}\n");
        let release = Candidate {
            version: "0.1.11".into(),
            exe: Setup {
                url: EXE.into(),
                size: fs::metadata(&candidate_exe).unwrap().len(),
                sha256: hash.clone(),
                parts: None,
            },
            sums: Setup {
                url: SUMS.into(),
                size: sums.len() as u64,
                sha256: format!("{:x}", Sha256::digest(sums.as_bytes())),
                parts: None,
            },
            zip: None,
        };
        let settings = Settings::default();
        fs::write(engine::config_path(data.path()), "model = 'missing'\n").unwrap();
        let stop = AtomicBool::new(false);
        let mut corrupted = |asset: &Setup, path: &Path, _: &AtomicBool| {
            fs::write(
                path,
                if asset.url == SUMS {
                    sums.as_bytes()
                } else {
                    b"corrupt"
                },
            )
            .unwrap();
            if asset.url == EXE {
                Err(updates::Failed::DidNotMatch)
            } else {
                Ok(())
            }
        };
        assert!(matches!(
            stage_with(
                &release,
                Some(&running),
                &settings,
                data.path(),
                &stop,
                &mut corrupted
            ),
            Result::Failed(_)
        ));
        assert!(selected(data.path()).is_none());
        assert!(!root(data.path()).join("v0.1.11.partial").exists());
        assert!(running.is_file());
        let mut fetched = |asset: &Setup, path: &Path, _: &AtomicBool| {
            if asset.url == SUMS {
                fs::write(path, &sums).unwrap()
            } else {
                fs::copy(&candidate_exe, path).unwrap();
            }
            Ok(())
        };
        assert!(matches!(
            stage_with(
                &release,
                Some(&running),
                &settings,
                data.path(),
                &stop,
                &mut fetched
            ),
            Result::ModelNotReady(_)
        ));
        assert!(selected(data.path()).is_none());
        assert!(root(data.path()).join("v0.1.11/straydog.exe").is_file());
        fs::write(engine::config_path(data.path()), "model = 'ready'\n").unwrap();
        let mut no_download =
            |_: &Setup, _: &Path, _: &AtomicBool| -> std::result::Result<(), updates::Failed> {
                panic!("verified candidate should be reused")
            };
        assert!(matches!(
            stage_with(
                &release,
                Some(&running),
                &settings,
                data.path(),
                &stop,
                &mut no_download
            ),
            Result::Ready(_)
        ));
        // (over a running engine it waits for the app's next start, and is selected then)
        assert!(selected(data.path()).is_none());
        assert_eq!(waiting(data.path()).as_deref(), Some("0.1.11"));
        assert_eq!(take_waiting(data.path()).as_deref(), Some("0.1.11"));
        assert!(waiting(data.path()).is_none() && take_waiting(data.path()).is_none(), "taken once");
        assert!(selected(data.path()).is_some());
        let attempted = selected(data.path()).unwrap();
        assert!(rollback_if_pending(data.path(), &attempted));
        assert!(selected(data.path()).is_none());
        assert!(running.is_file());
    }

    #[test]
    fn cublas_pack_in_sums_accepts_valid_unique_entry_and_rejects_bad_or_duplicate_entries() {
        let h1 = "a".repeat(64);
        let h2 = "b".repeat(64);
        let sums = format!("{h1}  {EXE}\n{h2}  cublas-windows-x86_64-13.10.0.20.zip\n");
        assert_eq!(
            cublas_pack_in_sums(&sums),
            Some(("cublas-windows-x86_64-13.10.0.20.zip".into(), h2.clone()))
        );
        // No pack line -> None (older release falls back to full zip).
        assert_eq!(cublas_pack_in_sums(&format!("{h1}  {EXE}\n")), None);
        // Duplicate pack lines -> None (ambiguous).
        let dup = format!("{h1}  cublas-windows-x86_64-13.10.0.20.zip\n{h2}  cublas-windows-x86_64-13.11.0.0.zip\n");
        assert_eq!(cublas_pack_in_sums(&dup), None);
        // Path traversal / invalid characters -> rejected.
        assert!(!valid_cublas_pack_name("cublas-windows-x86_64-13..10.zip"));
        assert!(!valid_cublas_pack_name("cublas-windows-x86_64-13/10.zip"));
        assert!(!valid_cublas_pack_name("cublas-windows-x86_64-.zip"));
    }

    #[test]
    fn cublas_pack_cache_reuses_same_sha256_refreshes_on_minor_bump_and_prunes_obsolete() {
        use std::io::Write;
        let data = crate::in_container::tempdir().unwrap();
        let make_pack = |file: &Path, cublas: &[u8], cublas_lt: &[u8]| -> String {
            let mut archive = zip::ZipWriter::new(fs::File::create(file).unwrap());
            for (name, body) in [
                ("cublas64_13.dll", cublas),
                ("cublasLt64_13.dll", cublas_lt),
                ("NVIDIA-CUDA-LICENSE.txt", b"license".as_slice()),
            ] {
                archive.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
                archive.write_all(body).unwrap();
            }
            archive.finish().unwrap();
            sha256(file).unwrap()
        };

        let pack1_name = "cublas-windows-x86_64-13.10.0.20.zip";
        let pack1_file = data.path().join(pack1_name);
        let h1 = make_pack(&pack1_file, b"MZ13.10", b"MZLT13.10");

        let pack2_name = "cublas-windows-x86_64-13.11.0.0.zip";
        let pack2_file = data.path().join(pack2_name);
        let h2 = make_pack(&pack2_file, b"MZ13.11", b"MZLT13.11");

        let release = Candidate {
            version: "0.1.27".into(),
            exe: Setup { url: EXE.into(), size: 1, sha256: String::new(), parts: None },
            sums: Setup { url: SUMS.into(), size: 1, sha256: String::new(), parts: None },
            zip: None,
        };
        let stop = AtomicBool::new(false);

        // 1. First install with pack H1: fetches from v0.1.0 URL and populates runtime/<H1>/.
        let p1 = root(data.path()).join("v0.1.27.partial");
        fs::create_dir_all(&p1).unwrap();
        let exe1 = p1.join("straydog.exe");
        fs::write(&exe1, b"cublas64_13.dll").unwrap();
        let sums1 = format!("{h1}  {pack1_name}\n");
        let mut fetched_urls = Vec::new();
        copy_libraries_with(data.path(), None, &exe1, &p1, &release, &sums1, None, &stop, &mut |asset, target, _| {
            fetched_urls.push(asset.url.clone());
            fs::copy(&pack1_file, target).unwrap();
            Ok(())
        }).unwrap();
        assert_eq!(fetched_urls, [format!("{RUNTIME_PACK_URL_BASE}{pack1_name}")]);
        assert_eq!(fs::read(p1.join("cublas64_13.dll")).unwrap(), b"MZ13.10");
        assert!(runtime_cache_dir(data.path(), &h1).join(SUMS).is_file());
        fs::rename(&p1, root(data.path()).join("v0.1.27")).unwrap();

        // 2. Next engine version with SAME pack hash H1: cache hit, 0 downloads!
        let p2 = root(data.path()).join("v0.1.28.partial");
        fs::create_dir_all(&p2).unwrap();
        let exe2 = p2.join("straydog.exe");
        fs::write(&exe2, b"cublas64_13.dll").unwrap();
        let mut fetched2 = Vec::new();
        copy_libraries_with(data.path(), Some(&root(data.path()).join("v0.1.27/straydog.exe")), &exe2, &p2, &release, &sums1, None, &stop, &mut |asset, _, _| {
            fetched2.push(asset.url.clone());
            Ok(())
        }).unwrap();
        assert!(fetched2.is_empty(), "same pack SHA-256 must hit cache without downloading: {fetched2:?}");
        assert_eq!(fs::read(p2.join("cublas64_13.dll")).unwrap(), b"MZ13.10");
        fs::rename(&p2, root(data.path()).join("v0.1.28")).unwrap();

        // 3. Tampered cached DLL is rejected by SHA-256 check and re-fetched cleanly.
        fs::write(runtime_cache_dir(data.path(), &h1).join("cublas64_13.dll"), b"CORRUPT").unwrap();
        let p_tamper = root(data.path()).join("v0.1.28b.partial");
        fs::create_dir_all(&p_tamper).unwrap();
        let exe_t = p_tamper.join("straydog.exe");
        fs::write(&exe_t, b"cublas64_13.dll").unwrap();
        let mut fetched_t = Vec::new();
        copy_libraries_with(data.path(), None, &exe_t, &p_tamper, &release, &sums1, None, &stop, &mut |asset, target, _| {
            fetched_t.push(asset.url.clone());
            fs::copy(&pack1_file, target).unwrap();
            Ok(())
        }).unwrap();
        assert_eq!(fetched_t.len(), 1, "tampered cache must trigger re-download");
        assert_eq!(fs::read(p_tamper.join("cublas64_13.dll")).unwrap(), b"MZ13.10");
        let _ = fs::remove_dir_all(&p_tamper);

        // 4. Minor cuBLAS bump 13.10 -> 13.11 (SAME major 13, DIFFERENT pack hash H2): must download H2!
        let p3 = root(data.path()).join("v0.1.29.partial");
        fs::create_dir_all(&p3).unwrap();
        let exe3 = p3.join("straydog.exe");
        fs::write(&exe3, b"cublas64_13.dll").unwrap();
        let sums2 = format!("{h2}  {pack2_name}\n");
        let mut fetched3 = Vec::new();
        copy_libraries_with(data.path(), Some(&root(data.path()).join("v0.1.28/straydog.exe")), &exe3, &p3, &release, &sums2, None, &stop, &mut |asset, target, _| {
            fetched3.push(asset.url.clone());
            fs::copy(&pack2_file, target).unwrap();
            Ok(())
        }).unwrap();
        assert_eq!(fetched3, [format!("{RUNTIME_PACK_URL_BASE}{pack2_name}")]);
        assert_eq!(fs::read(p3.join("cublas64_13.dll")).unwrap(), b"MZ13.11");
        fs::rename(&p3, root(data.path()).join("v0.1.29")).unwrap();

        // 5. Pruning obsolete engine versions also prunes obsolete runtime/<H1>/ once only v0.1.29 (H2) is kept.
        atomic_selection(&root(data.path()), "0.1.29").unwrap();
        prune_old_versions(data.path(), None);
        assert!(!root(data.path()).join("v0.1.27").exists());
        assert!(!root(data.path()).join("v0.1.28").exists());
        assert!(!runtime_cache_dir(data.path(), &h1).exists(), "obsolete runtime pack should be pruned");
        assert!(runtime_cache_dir(data.path(), &h2).is_dir(), "active runtime pack must remain");
    }

    #[cfg(windows)]
    #[test]
    fn legacy_first_fetch_extracts_exe_from_full_zip_without_double_download() {
        use std::io::Write;
        if crate::in_container::cannot_run(crate::in_container::FOLDERS) {
            return;
        }
        let data = crate::in_container::tempdir().unwrap();
        let source = data.path().join("engine.rs");
        fs::write(&source, r#"
            fn main() {
                let args: Vec<String> = std::env::args().collect();
                if args.iter().any(|arg| arg == "--version") { println!("straydog 0.1.26"); return }
                if args.iter().any(|arg| arg == "--dlls") { println!("cublas64_13.dll cublasLt64_13.dll"); }
            }
        "#).unwrap();
        let candidate_exe = data.path().join("engine.exe");
        assert!(Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into())).arg(&source).arg("-o").arg(&candidate_exe).status().unwrap().success());
        let zip_name = "straydog-v0.1.26-windows-x86_64-cuda.zip";
        let zip_file = data.path().join(zip_name);
        let exe_bytes = fs::read(&candidate_exe).unwrap();
        let mut archive = zip::ZipWriter::new(fs::File::create(&zip_file).unwrap());
        for (name, body) in [
            ("straydog.exe", exe_bytes.as_slice()),
            ("cublas64_13.dll", b"MZ13".as_slice()),
            ("cublasLt64_13.dll", b"MZLT13".as_slice()),
            ("NVIDIA-CUDA-LICENSE.txt", b"license".as_slice()),
        ] {
            archive.start_file(format!("straydog-v0.1.26-windows-x86_64-cuda/{name}"), zip::write::SimpleFileOptions::default()).unwrap();
            archive.write_all(body).unwrap();
        }
        archive.finish().unwrap();
        let (exe_hash, zip_hash) = (sha256(&candidate_exe).unwrap(), sha256(&zip_file).unwrap());
        let sums = format!("{exe_hash}  {EXE}\n{zip_hash}  {zip_name}\n");
        let release = Candidate {
            version: "0.1.26".into(),
            exe: Setup { url: EXE.into(), size: exe_bytes.len() as u64, sha256: exe_hash, parts: None },
            sums: Setup { url: SUMS.into(), size: sums.len() as u64, sha256: format!("{:x}", Sha256::digest(sums.as_bytes())), parts: None },
            zip: Some(Setup { url: zip_name.into(), size: fs::metadata(&zip_file).unwrap().len(), sha256: zip_hash, parts: None }),
        };
        let stop = AtomicBool::new(false);
        let mut asked = Vec::new();
        let mut fetched = |asset: &Setup, path: &Path, _: &AtomicBool| {
            asked.push(asset.url.clone());
            match asset.url.as_str() {
                SUMS => fs::write(path, &sums).unwrap(),
                _ => { fs::copy(&zip_file, path).unwrap(); }
            }
            Ok(())
        };
        let outcome = stage_with(&release, None, &Settings::default(), data.path(), &stop, &mut fetched);
        assert_eq!(outcome, Result::Ready("0.1.26".into()));
        assert_eq!(asked, [SUMS, zip_name], "full zip containing straydog.exe must not also fetch standalone exe");
    }

    /// Run only against an explicitly prepared, isolated DOGMIND_DATA and model.
    #[cfg(windows)]
    #[test]
    #[ignore = "requires a real Windows CUDA engine and local model"]
    fn live_staged_engine_connect_and_rollback() {
        dogmind_agent::sandbox::no_error_boxes();
        let data = PathBuf::from(std::env::var_os("DOGMIND_DATA").expect("DOGMIND_DATA"));
        let app = PathBuf::from(std::env::var_os("DOGMIND_LIVE_APP").expect("DOGMIND_LIVE_APP"));
        let case = std::env::var("DOGMIND_LIVE_CASE").expect("DOGMIND_LIVE_CASE");
        let settings = Settings::load(&data.join("settings.json"));
        let attempted = selected(&data).expect("selected staged executable");
        let start_and_wait = |exe: &Path| -> std::result::Result<(), String> {
            let start = Instant::now();
            let keep_going = || start.elapsed() < Duration::from_secs(180);
            let mut say = |words: String| println!("engine status: {words}");
            let engine = engine::start_alone(exe, &settings, &data, &keep_going, &mut say)?;
            println!("engine started: {} port={}", exe.display(), engine.port);
            let client = engine::client(engine.port);
            engine::wait_ready(&client, &keep_going, &mut say)?;
            let info = client.describe()?;
            assert!(info.straydog, "the server must identify as Straydog");
            println!("engine connected: {} port={}", exe.display(), engine.port);
            drop(engine);
            Ok(())
        };
        match case.as_str() {
            "ready" => {
                start_and_wait(&attempted).unwrap();
                mark_ready(&data, &attempted);
                assert!(!root(&data).join(PENDING).exists());
                println!("ready marker cleared; selected={}", attempted.display());
            }
            "rollback" => {
                let failure = start_and_wait(&attempted).unwrap_err();
                println!("staged engine failed: {failure}");
                assert!(rollback_if_pending(&data, &attempted));
                assert_eq!(
                    fs::read_to_string(root(&data).join(FAILED)).unwrap(),
                    "v0.1.11"
                );
                assert!(selected(&data).is_none());
                let bundled = app.join("straydog.exe");
                start_and_wait(&bundled).unwrap();
                println!(
                    "bundled engine connected after rollback: {}",
                    bundled.display()
                );
            }
            other => panic!("unknown live test case: {other}"),
        }
    }
}
