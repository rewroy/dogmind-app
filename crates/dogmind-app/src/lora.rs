//! Optional Japanese-fix output-head LoRA adapter for Qwen4-35B-A3B (`qwen4-35b-a3b-langfix-ja.gguf`).
//!
//! Stored beside the model's quantization folders under `<model-parent>/lora/` so all Qwen4 quantizations
//! share a single ~1.0 MB file, and passed to Straydog via `--lora` when enabled in settings.

use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use dogmind_agent::http::{self, Url};
use sha2::{Digest, Sha256};

use crate::lang::t;
use crate::vision::Installed;

/// Model name that supports the built-in Japanese-fix LoRA option.
pub const QWEN4: &str = "Qwen4-35B-A3B";
/// Subfolder under the model family directory where LoRA adapters are stored.
pub const FOLDER: &str = "lora";
/// Pinned filename for the Qwen4-35B-A3B Japanese-fix rank-1 output-head LoRA (Apache-2.0).
pub const JA_FILE: &str = "qwen4-35b-a3b-langfix-ja.gguf";
/// Pinned byte length of `qwen4-35b-a3b-langfix-ja.gguf` at revision `869adb0b...`.
pub const JA_BYTES: u64 = 1_002_016;
/// Pinned lowercase SHA-256 digest of `qwen4-35b-a3b-langfix-ja.gguf`.
pub const JA_SHA256: &str = "22aea0bcb68e3caf271536c561eeb1ce75c8b29c5135272983893d7f75ecd4be";
/// Pinned Hugging Face download URL (Apache-2.0, revision 869adb0b4b0f3fcddf6826a5b066a278f7f46823).
pub const JA_URL: &str = "https://huggingface.co/utautako/Qwen4-35B-A3B-Japanese-Langfix-LoRA/resolve/869adb0b4b0f3fcddf6826a5b066a278f7f46823/qwen4-35b-a3b-langfix-ja.gguf";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const MOST_REDIRECTS: usize = 5;

/// Whether `model` supports the built-in Japanese-fix LoRA toggle.
pub fn supports_ja_lora(model: Option<&str>) -> bool {
    model == Some(QWEN4)
}

/// Formats a small adapter size in decimal megabytes (matching Straydog's decimal GB convention).
pub fn mb_file(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1e6)
}

/// Candidate locations searched for an existing Japanese-fix LoRA beside a Qwen4 bundle folder.
fn places(model_dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![model_dir.join(FOLDER).join(JA_FILE)];
    if let Some(parent) = model_dir.parent() {
        out.push(parent.join(FOLDER).join(JA_FILE));
    }
    out.push(model_dir.join(JA_FILE));
    if let Some(parent) = model_dir.parent() {
        out.push(parent.join(JA_FILE));
    }
    out
}

/// Returns the first existing `qwen4-35b-a3b-langfix-ja.gguf` file for an installed Qwen4 bundle.
pub fn find_ja(installed: &Installed) -> Option<PathBuf> {
    if !supports_ja_lora(installed.bundle.model.as_deref()) {
        return None;
    }
    places(&installed.model).into_iter().find(|path| path.is_file())
}

/// Canonical save location for a downloaded Qwen4 Japanese-fix LoRA given an installed bundle directory
/// (`<models>/Qwen4-35B-A3B/lora/qwen4-35b-a3b-langfix-ja.gguf`).
pub fn target_path(model_dir: &Path) -> PathBuf {
    model_dir.parent().unwrap_or(model_dir).join(FOLDER).join(JA_FILE)
}

/// Whether `url` is an allowed HTTPS Hugging Face host (or the explicit test server in unit tests).
fn allowed_url(url: &Url, test_server: Option<&Url>) -> bool {
    if let Some(server) = test_server {
        if url.tls == server.tls && url.host == server.host && url.port == server.port {
            return true;
        }
    }
    if !url.tls || url.port != 443 || url.path.contains("..") {
        return false;
    }
    let host = url.host.to_ascii_lowercase();
    host == "huggingface.co" || host.ends_with(".huggingface.co") || host.ends_with(".hf.co")
}

/// Resolves a redirect `Location` header (absolute or relative) and validates that it stays on allowed hosts.
fn next_hop(current: &Url, location: &str, test_server: Option<&Url>) -> Option<Url> {
    let location = location.trim();
    if location.is_empty() {
        return None;
    }
    let candidate = if location.starts_with("http://") || location.starts_with("https://") {
        Url::parse(location).ok()?
    } else if location.starts_with('/') {
        let scheme = if current.tls { "https" } else { "http" };
        let default_port = if current.tls { 443 } else { 80 };
        let port = if current.port == default_port { String::new() } else { format!(":{}", current.port) };
        Url::parse(&format!("{scheme}://{}{port}{location}", current.host)).ok()?
    } else {
        return None;
    };
    allowed_url(&candidate, test_server).then_some(candidate)
}

fn file_sha256(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Downloads and verifies the pinned Qwen4 Japanese-fix LoRA into `destination`.
/// If `destination` already exists with the expected size and SHA-256, returns immediately without network access.
pub fn fetch_ja(destination: &Path, stop: &AtomicBool, on_progress: &mut dyn FnMut(u64, u64)) -> Result<PathBuf, String> {
    fetch_from(JA_URL, JA_BYTES, JA_SHA256, destination, None, stop, on_progress)
}

fn fetch_from(
    url_str: &str,
    expected_size: u64,
    expected_sha256: &str,
    destination: &Path,
    test_server: Option<&Url>,
    stop: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<PathBuf, String> {
    if destination.is_file() {
        let ok = fs::metadata(destination).is_ok_and(|meta| meta.len() == expected_size)
            && file_sha256(destination).ok().as_deref() == Some(expected_sha256);
        if ok {
            on_progress(expected_size, expected_size);
            return Ok(destination.to_path_buf());
        }
    }
    let first = Url::parse(url_str).map_err(|e| e.to_string())?;
    if !allowed_url(&first, test_server) {
        return Err(t("The LoRA download address is not allowed.").into());
    }
    let parent = destination.parent().ok_or_else(|| "LoRA destination has no parent folder".to_string())?;
    fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;

    let headers = [
        ("User-Agent".to_string(), format!("Dogmind/{}", env!("CARGO_PKG_VERSION"))),
        ("Accept".to_string(), "application/octet-stream".to_string()),
    ];
    let mut url = first;
    let mut redirects = 0usize;
    let mut response = loop {
        if stop.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let resp = http::request("GET", &url, &headers, None, CONNECT_TIMEOUT, stop)
            .map_err(|e| e.to_string())?;
        match resp.status {
            200 => break resp,
            301 | 302 | 303 | 307 | 308 => {
                redirects += 1;
                if redirects > MOST_REDIRECTS {
                    return Err(t("Too many redirects while downloading the LoRA file.").into());
                }
                let Some(location) = resp.header("location") else {
                    return Err(t("The LoRA download redirect had no destination.").into());
                };
                url = next_hop(&url, location, test_server)
                    .ok_or_else(|| t("The LoRA download redirected to an address that is not allowed.").to_string())?;
            }
            status => return Err(format!("HTTP {status}")),
        }
    };

    if let Some(len) = response.header("content-length").and_then(|s| s.trim().parse::<u64>().ok()) {
        if len != expected_size {
            return Err(t("The downloaded LoRA file did not match the expected size.").into());
        }
    }

    let partial = PathBuf::from(format!("{}.part", destination.display()));
    let write_result = (|| -> Result<(), String> {
        let file = File::create(&partial).map_err(|e| format!("{}: {e}", partial.display()))?;
        let mut out = BufWriter::with_capacity(64 * 1024, file);
        let mut hasher = Sha256::new();
        let mut done = 0u64;
        on_progress(0, expected_size);
        loop {
            if stop.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            match response.next() {
                Ok(Some(chunk)) => {
                    done += chunk.len() as u64;
                    if done > expected_size {
                        return Err(t("The downloaded LoRA file exceeded the expected size.").into());
                    }
                    hasher.update(&chunk);
                    out.write_all(&chunk).map_err(|e| format!("{}: {e}", partial.display()))?;
                    on_progress(done, expected_size);
                }
                Ok(None) => break,
                Err(e) => return Err(e.to_string()),
            }
        }
        let file = out.into_inner().map_err(|e| format!("{}: {}", partial.display(), e.into_error()))?;
        file.sync_all().map_err(|e| format!("{}: {e}", partial.display()))?;
        drop(file);
        if done != expected_size {
            return Err(t("The downloaded LoRA file ended early.").into());
        }
        let digest = format!("{:x}", hasher.finalize());
        if digest != expected_sha256 {
            return Err(t("The downloaded LoRA file failed its SHA-256 check.").into());
        }
        if destination.exists() {
            let _ = fs::remove_file(destination);
        }
        fs::rename(&partial, destination).map_err(|e| format!("{}: {e}", destination.display()))?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&partial);
        return Err(err);
    }
    Ok(destination.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Bundle;
    use std::net::TcpListener;

    fn qwen4_installed(model: PathBuf) -> Installed {
        Installed {
            model,
            bundle: Bundle::new(QWEN4, "Unsloth", "UD-Q4_K_XL"),
            drafter: None,
            named: None,
            draft_disabled: false,
        }
    }

    #[test]
    fn finds_ja_lora_beside_qwen4_and_ignores_other_models() {
        let dir = crate::in_container::tempdir().unwrap();
        let qwen_bundle = dir.path().join("Qwen4-35B-A3B").join("Unsloth-UD-Q4_K_XL");
        fs::create_dir_all(&qwen_bundle).unwrap();
        let installed = qwen4_installed(qwen_bundle.clone());
        assert_eq!(find_ja(&installed), None);

        let shared = target_path(&qwen_bundle);
        assert_eq!(shared, dir.path().join("Qwen4-35B-A3B").join("lora").join(JA_FILE));
        fs::create_dir_all(shared.parent().unwrap()).unwrap();
        fs::write(&shared, b"lora").unwrap();
        assert_eq!(find_ja(&installed), Some(shared.clone()));

        // A bundle-local lora takes precedence over the shared parent lora.
        let local = qwen_bundle.join(FOLDER).join(JA_FILE);
        fs::create_dir_all(local.parent().unwrap()).unwrap();
        fs::write(&local, b"local").unwrap();
        assert_eq!(find_ja(&installed), Some(local));

        // Non-Qwen4 models do not pick up the Qwen4 Japanese LoRA.
        let other = Installed {
            bundle: Bundle::new("Qwen3.8-Flash-Next", "Unsloth", "UD-IQ1_S"),
            ..installed
        };
        assert_eq!(find_ja(&other), None);
        assert_eq!(mb_file(JA_BYTES), "1.0 MB");
    }

    #[test]
    fn allowed_hosts_require_https_hugging_face_domains() {
        assert!(allowed_url(&Url::parse(JA_URL).unwrap(), None));
        assert!(allowed_url(&Url::parse("https://us.aws.cdn.hf.co/xet/blob").unwrap(), None));
        assert!(allowed_url(&Url::parse("https://cdn-lfs.huggingface.co/file").unwrap(), None));
        assert!(!allowed_url(&Url::parse("http://huggingface.co/file").unwrap(), None));
        assert!(!allowed_url(&Url::parse("https://evil.example/file").unwrap(), None));
        assert!(!allowed_url(&Url::parse("https://huggingface.co/../escape").unwrap(), None));
    }

    #[test]
    fn fetch_follows_redirect_verifies_sha256_and_rejects_corruption() {
        let payload = b"GGUF-fake-lora-payload-for-test";
        let expected_sha = format!("{:x}", Sha256::digest(payload));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_url = Url::parse(&format!("http://{addr}/")).unwrap();

        let body = payload.to_vec();
        let handle = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut req = [0u8; 2048];
                let n = stream.read(&mut req).unwrap_or(0);
                let head = String::from_utf8_lossy(&req[..n]);
                let path = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
                if path == "/start" {
                    let resp = format!("HTTP/1.1 302 Found\r\nLocation: http://{addr}/blob\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    let _ = stream.write_all(resp.as_bytes());
                } else if path == "/blob" {
                    let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.write_all(&body);
                } else if path == "/corrupt" {
                    let bad = vec![b'X'; body.len()];
                    let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bad.len());
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.write_all(&bad);
                }
            }
        });

        let dir = crate::in_container::tempdir().unwrap();
        let dest = dir.path().join("Qwen4-35B-A3B").join("lora").join(JA_FILE);
        let stop = AtomicBool::new(false);
        let mut progress = Vec::new();
        let saved = fetch_from(
            &format!("http://{addr}/start"),
            payload.len() as u64,
            &expected_sha,
            &dest,
            Some(&server_url),
            &stop,
            &mut |done, total| progress.push((done, total)),
        ).unwrap();
        assert_eq!(saved, dest);
        assert_eq!(fs::read(&dest).unwrap(), payload);
        assert_eq!(progress.last().copied(), Some((payload.len() as u64, payload.len() as u64)));

        // Corrupt download must fail SHA-256 check and leave no .part file behind.
        let dest_bad = dir.path().join("bad").join(JA_FILE);
        let err = fetch_from(
            &format!("http://{addr}/corrupt"),
            payload.len() as u64,
            &expected_sha,
            &dest_bad,
            Some(&server_url),
            &stop,
            &mut |_, _| {},
        ).unwrap_err();
        assert!(err.contains("SHA-256"), "{err}");
        assert!(!dest_bad.exists());
        assert!(!PathBuf::from(format!("{}.part", dest_bad.display())).exists());
        handle.join().unwrap();
    }
}
