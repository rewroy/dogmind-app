//! The drafter ("faster-writing data") of a model that is set up already: Qwen3.8's MTP drafter, or DFlash2, a block-diffusion drafter made for the same model. `straydog setup` has no way to
//! fetch one alone: with `--mtp` it reads every shard of the model again, for a file of under a gigabyte. `straydog fetch-mtp` and `straydog fetch-dflash` build just that file (and keep one
//! that is there, after checking it), and this module puts it in the settings as setup would: `model_draft` is the folder the file is in, and the engine tells the two apart by the file's
//! name (DFlash2's first, where a folder has both). A model yet to be set up gets its drafter from setup itself (`engine::setup_arguments`), or, from a Straydog whose setup has no word for
//! DFlash2, from its fetch right after the setup (`engine::dflash_after_setup`).

use crate::lang::{t, tf};
use crate::vision::Installed;
use std::borrow::Cow;
use std::path::{Path, PathBuf};

const KEY: &str = "model_draft";
const DRAFT_MAX_KEY: &str = "draft_max";

/// Straydog model name for Muse-Glimmer-1.5-30B (ships with a prebuilt DFlash2 sidecar GGUF, no MTP).
pub const MUSE_GLIMMER: &str = "Muse-Glimmer-1.5-30B";
/// Straydog model name for NemoChonk-Nano-95B-A7B-Preview (ships with a prebuilt MTP sidecar GGUF, no DFlash2).
pub const NEMOCHONK: &str = "NemoChonk-Nano-95B-A7B-Preview";

/// Which drafter: each has a file of its own name, in a folder of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrafterKind {
    /// DFlash2, a block-diffusion drafter for Qwen3.8-Flash-Next: about 1.2 GB to download, and up to seven tokens drafted at a time.
    Dflash2,
    /// Qwen3.8's MTP drafter: about 5 GB to download, and up to three tokens drafted at a time.
    Mtp,
    /// DSpark, the drafter of DeepSeek-V4.1-Flash-1214 (and future DeepSeek-V4.1-Flash releases) and Inkling-2-Mini: setup fetches it into the bundle's `dspark` folder unless told `--no-dspark`, and the
    /// engine drafts with it wherever its file is, unless the settings say `draft_max = 0`. No `model_draft` names it.
    Dspark,
}

/// What DFlash2's fetch downloads, where the list of bundles does not say: its tensors as they are published (`incoai/Qwen3.8-Flash-Next-DFlash2`, `model.safetensors`), which the fetch
/// converts on the CPU into a file of 760,351,456 bytes.
pub const DFLASH2_DOWNLOAD_BYTES: u64 = 1_206_140_008;

impl DrafterKind {
    /// The folder it goes in, beside the folders of the model's bundles, which all of them share.
    fn folder(self) -> &'static str {
        match self {
            DrafterKind::Dflash2 => "dflash2",
            DrafterKind::Mtp => "mtp",
            DrafterKind::Dspark => "dspark",
        }
    }

    /// The name the engine looks for in the folder `model_draft` names.
    pub fn file_name(self) -> &'static str {
        match self {
            DrafterKind::Dflash2 => "Qwen3.8-Flash-Next-DFlash2-Q8_0.gguf",
            DrafterKind::Mtp => "Qwen3.8-Flash-Next-MTP-Q2_0.gguf",
            DrafterKind::Dspark => "dspark-DeepSeek-V4.1-Flash-1214-Q8_0.gguf",
        }
    }

    /// Model-specific drafter filename (Qwen4-35B-A3B uses its own DFlash2 GGUF; Muse-Glimmer uses its prebuilt DFlash2 GGUF;
    /// NemoChonk uses its prebuilt MTP GGUF; DeepSeek-V4.1-Flash releases use `dspark-<model>-Q8_0.gguf`).
    pub fn file_name_for(self, model: Option<&str>) -> Cow<'static, str> {
        match self {
            DrafterKind::Dflash2 if model == Some("Qwen4-35B-A3B") => Cow::Borrowed("Qwen4-35B-A3B-DFlash2-Q8_0.gguf"),
            DrafterKind::Dflash2 if model == Some(MUSE_GLIMMER) => Cow::Borrowed("dflash-Muse-Glimmer-1.5-30B-Q4_K_M.gguf"),
            DrafterKind::Dflash2 => Cow::Borrowed("Qwen3.8-Flash-Next-DFlash2-Q8_0.gguf"),
            DrafterKind::Mtp if model == Some(NEMOCHONK) => Cow::Borrowed("mtp-NemoChonk-Nano-95B-A7B-Preview-Q8_0.gguf"),
            DrafterKind::Mtp => Cow::Borrowed("Qwen3.8-Flash-Next-MTP-Q2_0.gguf"),
            DrafterKind::Dspark if model == Some("Inkling-2-Mini") => Cow::Borrowed("dspark-Inkling-2-Mini-Q8_0.gguf"),
            DrafterKind::Dspark if model == Some("DeepSeek-V4.1-Flash-1214") => Cow::Borrowed("dspark-DeepSeek-V4.1-Flash-1214-Q8_0.gguf"),
            DrafterKind::Dspark => match model.filter(|name| is_deepseek_v41_flash(name)) {
                Some(name) => Cow::Owned(format!("dspark-{name}-Q8_0.gguf")),
                None => Cow::Borrowed("dspark-DeepSeek-V4.1-Flash-1214-Q8_0.gguf"),
            },
        }
    }

    /// The command of `straydog` that fetches it alone. DSpark has none: a setup of the bundle again gets it, which reads none of the shards of a bundle
    /// read on demand (`App::start_dspark_setup`), so this is never asked of it.
    fn fetch(self) -> &'static str {
        match self {
            DrafterKind::Dflash2 => "fetch-dflash",
            DrafterKind::Mtp => "fetch-mtp",
            DrafterKind::Dspark => "setup",
        }
    }

    /// The drafter a `model_draft` names, by the last part of its path: DFlash2's folder or file is DFlash2, and any other MTP, as every drafter before DFlash2 was. Either way of writing a
    /// folder is read, whichever system reads it.
    pub fn named_by(path: &Path) -> DrafterKind {
        let text = path.to_string_lossy().to_lowercase();
        let last = text.trim_end_matches(['\\', '/']).rsplit(['\\', '/']).next().unwrap_or("");
        if last.contains("dflash2") { DrafterKind::Dflash2 } else { DrafterKind::Mtp }
    }
}

/// Where setup puts a drafter of the model: its own folder beside the folders of the model's bundles, which all of them share.
pub fn directory(installed: &Installed, kind: DrafterKind) -> PathBuf {
    installed.model.parent().map_or_else(|| installed.model.join(kind.folder()), |parent| parent.join(kind.folder()))
}

/// `straydog fetch-mtp` or `straydog fetch-dflash`, for the folder the drafter goes in.
pub fn fetch_arguments(kind: DrafterKind, directory: &Path) -> Vec<String> {
    fetch_arguments_for(kind, directory, None)
}

/// Model-aware fetch arguments: passes `--model-name <model>` to `fetch-dflash` when a non-default model (such as `Qwen4-35B-A3B`) is selected.
pub fn fetch_arguments_for(kind: DrafterKind, directory: &Path, model: Option<&str>) -> Vec<String> {
    let mut args = vec![kind.fetch().into()];
    if kind == DrafterKind::Dflash2 {
        if let Some(model) = model.filter(|m| !m.is_empty() && *m != "Qwen3.8-Flash-Next") {
            args.extend(["--model-name".into(), model.to_string()]);
        }
    }
    args.extend(["--model-draft".into(), directory.display().to_string()]);
    args
}

/// Whether a run of `straydog` is one of these fetches. Each downloads and converts on the CPU: it reads no shard of the model and takes nothing of the card, so the engine that is running
/// keeps running beside it, and the fetch is no second engine for one that starts.
pub fn is_fetch(args: &[String]) -> bool {
    args.first().is_some_and(|first| [DrafterKind::Dflash2, DrafterKind::Mtp].iter().any(|kind| first == kind.fetch()))
}

/// Whether `directory` has the drafter the engine would take: DFlash2's file by name (matching Qwen3.8 or Qwen4 `*-DFlash2-*.gguf`),
/// and for MTP a `.gguf` of any name, as `fetch-mtp` has made it since it began. The tensors a drafter is built from are not one.
pub fn has_drafter(directory: &Path, kind: DrafterKind) -> bool {
    has_drafter_for(directory, kind, None)
}

pub fn has_drafter_for(directory: &Path, kind: DrafterKind, model: Option<&str>) -> bool {
    match kind {
        DrafterKind::Dflash2 => {
            if let Some(model) = model {
                return directory.join(kind.file_name_for(Some(model)).as_ref()).is_file();
            }
            directory.join(kind.file_name()).is_file()
                || std::fs::read_dir(directory).into_iter().flatten().flatten().any(|entry| {
                    let path = entry.path();
                    path.is_file()
                        && path.file_name().and_then(|n| n.to_str()).is_some_and(|name| {
                            let lower = name.to_ascii_lowercase();
                            lower.ends_with(".gguf") && lower.contains("dflash2")
                        })
                })
        }
        DrafterKind::Mtp => std::fs::read_dir(directory).into_iter().flatten().flatten().any(|entry| entry.path().extension().is_some_and(|extension| extension == "gguf")),
        DrafterKind::Dspark => directory.join(kind.file_name_for(model).as_ref()).is_file(),
    }
}

/// Whether `model` names a DeepSeek-V4.1-Flash release (such as `DeepSeek-V4.1-Flash-1214`),
/// with a plain filename-safe release suffix so it can be used directly in a DSpark filename.
fn is_deepseek_v41_flash(model: &str) -> bool {
    model
        .strip_prefix("DeepSeek-V4.1-Flash-")
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
}

/// Whether `model` is one whose bundle has a DSpark drafter beside it: DeepSeek-V4.1-Flash releases and Inkling-2-Mini.
pub fn model_has_dspark(model: Option<&str>) -> bool {
    model.is_some_and(|name| name == "Inkling-2-Mini" || is_deepseek_v41_flash(name))
}

/// Whether `model` ships a prebuilt DFlash2 GGUF sidecar beside its bundle (on by default, opted out with `--no-dflash` / `draft_max = 0`).
pub fn model_has_bundled_dflash(model: Option<&str>) -> bool {
    model == Some(MUSE_GLIMMER)
}

/// Whether `model` ships a prebuilt MTP GGUF sidecar beside its bundle (on by default, opted out with `--no-mtp` / `draft_max = 0`).
pub fn model_has_bundled_mtp(model: Option<&str>) -> bool {
    model == Some(NEMOCHONK)
}

/// Whether `(model, kind)` is a prebuilt companion sidecar GGUF auto-discovered beside the bundle (DSpark, Muse-Glimmer DFlash2, or NemoChonk MTP).
/// Unlike Qwen3.8/Qwen4's converted drafters, these are fetched by `straydog setup` and toggled via `draft_max = 0`.
pub fn model_has_bundled_sidecar(model: Option<&str>, kind: DrafterKind) -> bool {
    match kind {
        DrafterKind::Dspark => model_has_dspark(model),
        DrafterKind::Dflash2 => model_has_bundled_dflash(model),
        DrafterKind::Mtp => model_has_bundled_mtp(model),
    }
}

/// Directories Straydog searches for a prebuilt sidecar (`dflash` or `mtp`) beside a bundle: `root/<dir>`, `root/../<dir>`, `root`, `root/..`.
fn sidecar_directories(installed: &Installed, subdir: &str) -> Vec<PathBuf> {
    let root = if installed.model.is_file() {
        installed.model.parent().map(Path::to_path_buf).unwrap_or_else(|| installed.model.clone())
    } else {
        installed.model.clone()
    };
    let parent = root.parent().map(Path::to_path_buf);
    [
        Some(root.join(subdir)),
        parent.as_ref().map(|p| p.join(subdir)),
        Some(root),
        parent,
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Finds the exact pinned prebuilt sidecar drafter file beside `installed` (DSpark, Muse-Glimmer DFlash2, or NemoChonk MTP),
/// matching Straydog's per-quantization manifest lookup so a file for another quantization is never mistaken as active.
pub fn bundled_sidecar_file(installed: &Installed, kind: DrafterKind) -> Option<PathBuf> {
    let model = installed.bundle.model.as_deref();
    match kind {
        DrafterKind::Dspark => dspark_file(installed),
        DrafterKind::Dflash2 if model_has_bundled_dflash(model) => {
            let exact_name = if installed.bundle.quant.eq_ignore_ascii_case("Q8_0") {
                "dflash-Muse-Glimmer-1.5-30B-Q8_0.gguf"
            } else if installed.bundle.quant.eq_ignore_ascii_case("UD-Q4_K_XL") {
                "dflash-Muse-Glimmer-1.5-30B-Q4_K_M.gguf"
            } else {
                return None;
            };
            sidecar_directories(installed, "dflash")
                .into_iter()
                .map(|dir| dir.join(exact_name))
                .find(|path| path.is_file())
        }
        DrafterKind::Mtp if model_has_bundled_mtp(model) => {
            let exact_name = DrafterKind::Mtp.file_name_for(model);
            sidecar_directories(installed, "mtp")
                .into_iter()
                .map(|dir| dir.join(exact_name.as_ref()))
                .find(|path| path.is_file())
        }
        _ => None,
    }
}

/// DSpark's file of the model set up, where the engine looks for it: the `dspark` folder in the bundle's folder or in the one above (`model` names the
/// folder, or the first shard in it).
pub fn dspark_file(installed: &Installed) -> Option<PathBuf> {
    let model = installed.bundle.model.as_deref();
    if !model_has_dspark(model) {
        return None;
    }
    let root = if installed.model.is_file() { installed.model.parent()?.to_path_buf() } else { installed.model.clone() };
    let name = DrafterKind::Dspark.file_name_for(model);
    std::iter::once(root.clone()).chain(root.parent().map(Path::to_path_buf))
        .map(|place| place.join(DrafterKind::Dspark.folder()).join(name.as_ref()))
        .find(|path| path.is_file())
}

/// Whether a line sets `draft_max = 0` (the explicit drafter-off marker).
fn is_draft_max_zero(line: &str) -> bool {
    let trimmed = line.trim_start();
    !trimmed.starts_with('#') && crate::vision::int_of(trimmed, DRAFT_MAX_KEY) == Some(0)
}

/// Whether a line sets `draft_max` (active or commented).
fn is_draft_max(line: &str, active_only: bool) -> bool {
    let trimmed = line.trim_start();
    let bare = if active_only { trimmed } else { trimmed.trim_start_matches('#').trim_start() };
    (!active_only || !trimmed.starts_with('#')) && bare.split_once('=').is_some_and(|(name, _)| name.trim() == DRAFT_MAX_KEY)
}

/// Whether a line of the settings is `model_draft`'s: one that sets it, or with `or_put_aside` one that a `#` has put aside too.
fn is_key(line: &str, or_put_aside: bool) -> bool {
    let line = line.trim_start();
    let bare = if or_put_aside { line.trim_start_matches('#').trim_start() } else { line };
    (or_put_aside || !line.starts_with('#')) && bare.split_once('=').is_some_and(|(name, _)| name.trim() == KEY)
}

/// A path as a TOML string: literal where it can be, as Windows paths are written by setup too.
fn quoted(path: &Path) -> String {
    let text = path.display().to_string();
    if text.contains(['\'', '\r', '\n']) { format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\"")) } else { format!("'{text}'") }
}

/// The settings with `model_draft` naming `directory`: the line there already, set or put aside, is replaced, and so is one that names the other drafter (there is one line, whichever
/// drafter it names); with none, it goes after `model`, with the rest of what setup writes at the top of the file. Any `draft_max = 0` left by `turn_off` is removed so drafting runs again.
fn with_drafter(config: &str, directory: &Path) -> Option<String> {
    let line = format!("{KEY} = {}", quoted(directory));
    let mut lines: Vec<String> = Vec::new();
    let mut placed = false;
    for existing in config.lines() {
        if is_draft_max_zero(existing) {
            continue;
        }
        if is_key(existing, true) {
            if !placed {
                lines.push(line.clone());
                placed = true;
            }
        } else {
            lines.push(existing.to_string());
        }
    }
    if !placed {
        let at = lines.iter().position(|existing| existing.trim_start().split_once('=').is_some_and(|(name, _)| name.trim() == "model"))?;
        lines.insert(at + 1, line);
    }
    Some(lines.join("\n") + "\n")
}

/// Whether `model` is a model whose own GGUF holds a built-in MTP layer (Qwen4-35B-A3B),
/// so Straydog auto-enables MTP unless `draft_max = 0` is written explicitly.
pub fn model_has_builtin_mtp(model: Option<&str>) -> bool {
    model == Some("Qwen4-35B-A3B")
}

/// Whether the engine drafts for the model set up in `config` unless its `draft_max = 0` says not to: a model whose own file holds its MTP layer,
/// or one with a companion sidecar drafter beside its bundle (DSpark, Muse-Glimmer DFlash2, NemoChonk MTP).
fn drafts_unless_told_not(config: &str) -> bool {
    let model_opt = crate::vision::value_of(config, "model_name");
    let model = model_opt.as_deref();
    let installed_model = crate::vision::installed(config).and_then(|i| i.bundle.model);
    let check = |m: Option<&str>| {
        model_has_builtin_mtp(m) || model_has_dspark(m) || model_has_bundled_dflash(m) || model_has_bundled_mtp(m)
    };
    check(model) || check(installed_model.as_deref())
}

/// The settings with `model_draft` put aside by a `#` (its value stays there to read). When `write_zero` is true
/// (such as Qwen4-35B-A3B whose own GGUF holds MTP), `draft_max = 0` is also written so Straydog does not auto-enable drafting.
fn without_drafter_opts(config: &str, write_zero: bool) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut wrote_zero = false;
    for line in config.lines() {
        if is_key(line, false) {
            lines.push(format!("# {}", line.trim_start()));
        } else if write_zero && is_draft_max(line, true) {
            if !wrote_zero {
                lines.push(format!("{DRAFT_MAX_KEY} = 0"));
                wrote_zero = true;
            }
        } else {
            lines.push(line.to_string());
        }
    }
    if write_zero && !wrote_zero {
        if let Some(at) = lines.iter().position(|line| is_key(line, true) || line.trim_start().split_once('=').is_some_and(|(name, _)| name.trim() == "model")) {
            lines.insert(at + 1, format!("{DRAFT_MAX_KEY} = 0"));
        } else {
            lines.push(format!("{DRAFT_MAX_KEY} = 0"));
        }
    }
    lines.join("\n") + "\n"
}

#[cfg(test)]
fn without_drafter(config: &str) -> String {
    without_drafter_opts(config, drafts_unless_told_not(config))
}

/// Puts the drafter that the fetch has made in `directory` into the settings, in place of the one they named before, if any: MTP's gives way to DFlash2's on the same line. Whether
/// anything was changed.
pub fn turn_on(config_file: &Path, directory: &Path, kind: DrafterKind) -> Result<bool, String> {
    // (DSpark is taken where its file is: only the settings' draft_max = 0 kept it off)
    if kind == DrafterKind::Dspark {
        return turn_on_dspark(config_file);
    }
    let config = std::fs::read_to_string(config_file).map_err(|error| format!("{}: {error}", config_file.display()))?;
    // Bundled sidecars (Muse-Glimmer DFlash2, NemoChonk MTP) are also auto-discovered beside the bundle: removing `draft_max = 0` re-enables them.
    let model = crate::vision::value_of(&config, "model_name")
        .or_else(|| crate::vision::installed(&config).and_then(|i| i.bundle.model));
    if model_has_bundled_sidecar(model.as_deref(), kind) {
        return turn_on_dspark(config_file);
    }
    if !has_drafter(directory, kind) {
        return Err(tf("The faster-writing data is not in {0}.", &[&directory.display()]));
    }
    let written = with_drafter(&config, directory).ok_or_else(|| t("No model is set up here.").to_string())?;
    if written.trim_end() == config.trim_end() {
        return Ok(false);
    }
    crate::settings::write_whole(config_file, written.as_bytes())?;
    Ok(true)
}

/// Takes `model_draft` out of the settings for the engine's next start: its file stays where it is.
/// For built-in MTP models (Qwen4-35B-A3B), also writes `draft_max = 0` so Straydog disables drafting.
pub fn turn_off(config_file: &Path) -> Result<bool, String> {
    let config = std::fs::read_to_string(config_file).map_err(|error| format!("{}: {error}", config_file.display()))?;
    let write_zero = drafts_unless_told_not(&config);
    let has_active_draft = config.lines().any(|line| is_key(line, false));
    let already_zero = config.lines().any(is_draft_max_zero);
    if !has_active_draft && (!write_zero || already_zero) {
        return Ok(false);
    }
    let written = without_drafter_opts(&config, write_zero);
    if written.trim_end() == config.trim_end() {
        return Ok(false);
    }
    crate::settings::write_whole(config_file, written.as_bytes())?;
    Ok(true)
}

/// Lets the engine draft with DSpark again: the settings' `draft_max = 0` goes, which is all that turned it off (its file stays beside the bundle).
/// Whether anything was changed.
pub fn turn_on_dspark(config_file: &Path) -> Result<bool, String> {
    let config = std::fs::read_to_string(config_file).map_err(|error| format!("{}: {error}", config_file.display()))?;
    let written: String = config.lines().filter(|line| !is_draft_max_zero(line)).map(|line| format!("{line}\n")).collect();
    if written.trim_end() == config.trim_end() {
        return Ok(false);
    }
    crate::settings::write_whole(config_file, written.as_bytes())?;
    Ok(true)
}

/// The folder a `model_draft` that `turn_off` put aside names.
fn put_aside(config: &str) -> Option<PathBuf> {
    config.lines().filter(|line| is_key(line, true) && !is_key(line, false)).find_map(|line| crate::vision::value_of(line.trim_start().trim_start_matches('#'), KEY)).map(PathBuf::from)
}

/// One of the three choices of the row: no drafter, MTP's, or the one recommended for the model (DFlash2 where this Straydog fetches it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    Off,
    Mtp,
    Recommended,
}

impl Pick {
    /// The choices in the row's order, left to right.
    pub const ALL: [Pick; 3] = [Pick::Off, Pick::Mtp, Pick::Recommended];

    /// The drafter it means for a model whose recommended drafter is `recommended`: MTP's where there is none to recommend, as setup was always asked for.
    pub fn drafter(self, recommended: Option<DrafterKind>) -> Option<DrafterKind> {
        match self {
            Pick::Off => None,
            Pick::Mtp => Some(DrafterKind::Mtp),
            Pick::Recommended => Some(recommended.unwrap_or(DrafterKind::Mtp)),
        }
    }

    /// The choice that stands for `drafter` in the row.
    pub fn of(drafter: Option<DrafterKind>) -> Pick {
        match drafter {
            None => Pick::Off,
            Some(DrafterKind::Mtp) => Pick::Mtp,
            Some(DrafterKind::Dflash2 | DrafterKind::Dspark) => Pick::Recommended,
        }
    }
}

/// Where the drafter chosen for the model set up comes from: the folder `turn_off` put aside, when it is that drafter's and its file is still there (no download, as the person was told),
/// or else that drafter's own folder, where the fetch keeps a file that is there, after checking it.
pub fn folder_for(config: &str, installed: &Installed, kind: DrafterKind) -> PathBuf {
    put_aside(config).filter(|folder| DrafterKind::named_by(folder) == kind && has_drafter(folder, kind)).unwrap_or_else(|| directory(installed, kind))
}

/// After a setup that rewrote the settings for another file of the model that is there (its vision file), the DFlash2 drafter they named before is put back: setup keeps MTP's when it is
/// asked to (`engine::vision_arguments`), and has no word for DFlash2's. Whether anything was changed; nothing is for MTP's, or where DFlash2's file has gone since.
pub fn keep(config_file: &Path, before: &Installed) -> Result<bool, String> {
    match (before.drafter.as_deref(), before.drafter_kind()) {
        (Some(folder), Some(DrafterKind::Dflash2)) if has_drafter(folder, DrafterKind::Dflash2) => turn_on(config_file, folder, DrafterKind::Dflash2),
        _ => Ok(false),
    }
}

/// Reconciles `engine.toml` after a full `straydog setup` run:
/// - `None`: ensures `draft_max = 0` for built-in/sidecar drafter models.
/// - `Some(DrafterKind::Dflash2)`: clears any stale `draft_max = 0` and, for models whose DFlash2 lives in
///   `<model>/dflash2` (such as Qwen4-35B-A3B, whose Straydog 0.1.37 `setup` writes its built-in MTP bundle folder
///   into `model_draft` even when `--dflash` was passed), restores `model_draft` to the `dflash2` folder when present.
/// - `Some(Mtp | Dspark)`: clears any stale `draft_max = 0` left from an earlier model.
pub fn reconcile_after_setup(config_file: &Path, wanted: Option<DrafterKind>) -> Result<bool, String> {
    match wanted {
        None => turn_off(config_file),
        Some(DrafterKind::Dflash2) => {
            let mut changed = turn_on_dspark(config_file)?;
            let config = std::fs::read_to_string(config_file).map_err(|error| format!("{}: {error}", config_file.display()))?;
            if let Some(installed) = crate::vision::installed(&config) {
                let model = installed.bundle.model.as_deref();
                if !model_has_bundled_dflash(model) {
                    let dir = directory(&installed, DrafterKind::Dflash2);
                    if has_drafter_for(&dir, DrafterKind::Dflash2, model) {
                        changed |= turn_on(config_file, &dir, DrafterKind::Dflash2)?;
                    }
                }
            }
            Ok(changed)
        }
        Some(DrafterKind::Mtp | DrafterKind::Dspark) => turn_on_dspark(config_file),
    }
}

/// Where DFlash2 goes for the model whose settings a setup has just written, when it is a model whose DFlash2 is fetched via `fetch-dflash` (Qwen3.8 / Qwen4);
/// none for bundled-sidecar models like Muse-Glimmer (whose `setup` fetches DFlash2 directly), another model, or where there are no settings.
pub fn dflash2_after_setup(config_file: &Path) -> Option<PathBuf> {
    let installed = crate::vision::installed(&std::fs::read_to_string(config_file).ok()?)?;
    (installed.bundle.has_dflash2() && !model_has_bundled_dflash(installed.bundle.model.as_deref()))
        .then(|| directory(&installed, DrafterKind::Dflash2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Bundle;

    fn installed(model: &str) -> Installed {
        Installed { model: PathBuf::from(model), bundle: Bundle::new("Qwen3.8-Flash-Next", "Unsloth", "UD-IQ1_S"), drafter: None, named: None, draft_disabled: false }
    }

    #[test]
    fn the_drafter_is_fetched_alone_into_the_folder_setup_would_use() {
        let one = installed(r"D:\models\Qwen3.8-Flash-Next\Unsloth-UD-IQ1_S");
        assert_eq!(directory(&one, DrafterKind::Mtp), PathBuf::from(r"D:\models\Qwen3.8-Flash-Next\mtp"));
        assert_eq!(fetch_arguments(DrafterKind::Mtp, &directory(&one, DrafterKind::Mtp)), ["fetch-mtp", "--model-draft", r"D:\models\Qwen3.8-Flash-Next\mtp"]);
        let args = fetch_arguments(DrafterKind::Mtp, &directory(&one, DrafterKind::Mtp)).join(" ");
        assert!(!args.contains("setup") && !args.contains("--quant"), "no bundle is named, and none of its shards is read: {args}");
    }

    /// DFlash2 has a folder of its own beside MTP's, which every bundle of the model shares, and a fetch of its own.
    #[test]
    fn dflash2_is_fetched_alone_into_its_own_folder_beside_mtps() {
        let one = installed(r"D:\models\Qwen3.8-Flash-Next\Unsloth-UD-IQ1_S");
        let other = installed(r"D:\models\Qwen3.8-Flash-Next\ISTA-DASLab-IQ2_XS");
        let folder = directory(&one, DrafterKind::Dflash2);
        assert_eq!(folder, PathBuf::from(r"D:\models\Qwen3.8-Flash-Next\dflash2"));
        assert_eq!(directory(&other, DrafterKind::Dflash2), folder, "shared by the model's bundles");
        assert_ne!(folder, directory(&one, DrafterKind::Mtp));
        assert_eq!(fetch_arguments(DrafterKind::Dflash2, &folder), ["fetch-dflash", "--model-draft", r"D:\models\Qwen3.8-Flash-Next\dflash2"]);
    }

    #[test]
    fn only_the_fetch_is_the_run_that_leaves_the_engine_alone() {
        let one = installed(r"D:\models\Qwen3.8-Flash-Next\Unsloth-UD-IQ1_S");
        for kind in [DrafterKind::Mtp, DrafterKind::Dflash2] {
            assert!(is_fetch(&fetch_arguments(kind, &directory(&one, kind))), "{kind:?}");
        }
        let config = Path::new("C");
        let bundle = Bundle::new("Qwen3.8-Flash-Next", "Unsloth", "UD-IQ1_S");
        for drafter in [Some(DrafterKind::Mtp), Some(DrafterKind::Dflash2), None] {
            let setup = crate::engine::setup_arguments(Some(&bundle), Path::new(r"D:\models"), config, drafter, true);
            assert!(!is_fetch(&setup), "the model's own setup reads its shards and probes the card: {setup:?}");
        }
        let vision = crate::engine::vision_arguments(&Installed { drafter: Some(PathBuf::from(r"D:\models\Qwen3.8-Flash-Next\mtp")), ..one }, config);
        assert!(!is_fetch(&vision), "the vision file's setup too: {vision:?}");
        assert!(!is_fetch(&[]));
        assert!(!is_fetch(&["fetch".to_string()]), "the model's own fetch");
    }

    #[test]
    fn the_drafter_is_known_by_the_folder_or_the_file_the_settings_name() {
        for path in [r"D:\models\Qwen3.8-Flash-Next\dflash2", r"D:\models\Qwen3.8-Flash-Next\dflash2\", r"D:\models\Qwen3.8-Flash-Next\DFlash2", r"D:\m\Qwen3.8-Flash-Next-DFlash2-Q8_0.gguf", "/models/dflash2"] {
            assert_eq!(DrafterKind::named_by(Path::new(path)), DrafterKind::Dflash2, "{path}");
        }
        for path in [r"D:\models\Qwen3.8-Flash-Next\mtp", r"D:\m\Qwen3.8-Flash-Next-MTP-Q2_0.gguf", r"D:\drafters", r"D:\dflash2\mtp"] {
            assert_eq!(DrafterKind::named_by(Path::new(path)), DrafterKind::Mtp, "{path}");
        }
    }

    #[test]
    fn the_settings_name_the_drafter_after_the_model_and_the_installed_model_reads_it_back() {
        let config = "# Written by `straydog setup`\nmodel = 'D:\\models\\Qwen3.8-Flash-Next\\Unsloth-UD-IQ1_S'\nmodel_name = \"Qwen3.8-Flash-Next\"\nprovider = \"Unsloth\"\nquant = \"UD-IQ1_S\"\nport = 9000\n";
        let dir = Path::new(r"D:\models\Qwen3.8-Flash-Next\mtp");
        let written = with_drafter(config, dir).unwrap();
        assert_eq!(crate::vision::installed(config).unwrap().drafter, None);
        let read = crate::vision::installed(&written).unwrap();
        assert_eq!(read.drafter.as_deref(), Some(dir), "{written}");
        assert_eq!(read.drafter_kind(), Some(DrafterKind::Mtp));
        assert!(written.contains("model_draft = 'D:\\models\\Qwen3.8-Flash-Next\\mtp'\nmodel_name"), "{written}");
        assert!(written.contains("port = 9000") && written.contains("# Written by"), "the rest stays: {written}");
        // once, and the same again changes nothing
        assert_eq!(written.matches("model_draft").count(), 1);
        assert_eq!(with_drafter(&written, dir).unwrap(), written);
        // no model set up: nothing to put it after
        assert_eq!(with_drafter("port = 9000\n", dir), None);
    }

    /// MTP's line gives way to DFlash2's and back, set or put aside: one line all the while, in the same place, and the rest as it was.
    #[test]
    fn a_switch_between_the_drafters_rewrites_the_one_line() {
        let (mtp, dflash2) = (Path::new(r"D:\m\Qwen3.8-Flash-Next\mtp"), Path::new(r"D:\m\Qwen3.8-Flash-Next\dflash2"));
        let config = "model = 'D:\\m\\Qwen3.8-Flash-Next\\IQ2_XS'\nmodel_draft = 'D:\\m\\Qwen3.8-Flash-Next\\mtp'\nquant = \"IQ2_XS\"\nport = 9000\n";
        let switched = with_drafter(config, dflash2).unwrap();
        assert_eq!(switched, "model = 'D:\\m\\Qwen3.8-Flash-Next\\IQ2_XS'\nmodel_draft = 'D:\\m\\Qwen3.8-Flash-Next\\dflash2'\nquant = \"IQ2_XS\"\nport = 9000\n");
        assert_eq!(crate::vision::installed(&switched).unwrap().drafter_kind(), Some(DrafterKind::Dflash2));
        let back = with_drafter(&switched, mtp).unwrap();
        assert_eq!(back, config, "and back as it was");
        // one put aside and one set (a file edited by hand): the two become the one
        let both = "model = 'M'\n# model_draft = 'D:\\m\\mtp'\nquant = \"X\"\nmodel_draft = 'D:\\m\\other'\n";
        let one = with_drafter(both, dflash2).unwrap();
        assert_eq!(one.matches("model_draft").count(), 1, "{one}");
        assert!(one.starts_with("model = 'M'\nmodel_draft = 'D:\\m\\Qwen3.8-Flash-Next\\dflash2'\nquant"), "{one}");
        // turned off, and on with the other: the line put aside is the one that is replaced
        let off = without_drafter(config);
        let on = with_drafter(&off, dflash2).unwrap();
        assert_eq!(on, switched);
    }

    #[test]
    fn a_line_put_aside_is_replaced_and_a_path_with_a_quote_is_written_as_toml_reads_it() {
        let aside = "model = 'M'\n# model_draft = 'D:\\old\\mtp'\nquant = \"X\"\n";
        let written = with_drafter(aside, Path::new(r"D:\new\mtp")).unwrap();
        assert_eq!(written, "model = 'M'\nmodel_draft = 'D:\\new\\mtp'\nquant = \"X\"\n");
        let odd = with_drafter("model = 'M'\n", Path::new(r"D:\it's\mtp")).unwrap();
        assert!(odd.contains(r#"model_draft = "D:\\it's\\mtp""#), "{odd}");
        assert_eq!(crate::vision::installed(&format!("{odd}quant = \"X\"\n")).unwrap().drafter, Some(PathBuf::from(r"D:\it's\mtp")));
    }

    #[test]
    fn turning_it_off_puts_the_line_aside_and_the_model_has_no_drafter_for_the_next_start() {
        let config = "model = 'M'\nmodel_draft = 'D:\\m\\mtp'\nquant = \"X\"\n";
        let off = without_drafter(config);
        assert_eq!(off, "model = 'M'\n# model_draft = 'D:\\m\\mtp'\nquant = \"X\"\n");
        assert_eq!(crate::vision::installed(&off).unwrap().drafter, None);
        assert!(crate::vision::installed(config).unwrap().drafter.is_some());
        assert_eq!(put_aside(&off), Some(PathBuf::from(r"D:\m\mtp")), "and its folder stays to read");
        assert_eq!(put_aside(config), None, "one that is set is not put aside");
        // (and an earlier line that was put aside is not put aside twice)
        assert_eq!(without_drafter(&off), off);
    }

    #[test]
    fn the_files_are_turned_on_and_off_in_the_settings_and_the_drafter_file_stays() {
        let dir = crate::in_container::tempdir().unwrap();
        let config = dir.path().join("engine.toml");
        let mtp = dir.path().join("Qwen").join("mtp");
        std::fs::write(&config, "model = 'M'\nquant = \"X\"\n").unwrap();
        // nothing built yet: the settings are not changed, whatever was asked
        assert!(turn_on(&config, &mtp, DrafterKind::Mtp).unwrap_err().contains("mtp"));
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "model = 'M'\nquant = \"X\"\n");
        std::fs::create_dir_all(&mtp).unwrap();
        std::fs::write(mtp.join("mtp-bf16.safetensors"), b"x").unwrap();
        assert!(turn_on(&config, &mtp, DrafterKind::Mtp).is_err(), "the tensors it is built from are not the drafter");
        let file = mtp.join(DrafterKind::Mtp.file_name());
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(turn_on(&config, &mtp, DrafterKind::Mtp), Ok(true));
        assert_eq!(turn_on(&config, &mtp, DrafterKind::Mtp), Ok(false), "already so");
        assert!(crate::vision::installed(&std::fs::read_to_string(&config).unwrap()).unwrap().drafter.is_some());
        assert_eq!(turn_off(&config), Ok(true));
        assert_eq!(turn_off(&config), Ok(false), "already so");
        assert_eq!(crate::vision::installed(&std::fs::read_to_string(&config).unwrap()).unwrap().drafter, None);
        assert!(file.is_file(), "its file is the person's disk to free, not this switch's");
        // and back on, with no second line
        assert_eq!(turn_on(&config, &mtp, DrafterKind::Mtp), Ok(true));
        assert_eq!(std::fs::read_to_string(&config).unwrap().matches("model_draft").count(), 1);
    }

    /// DFlash2 is turned on only with its own file, by the name the engine looks for: its tensors, an MTP file or a file by another name in its folder are not it.
    #[test]
    fn dflash2_is_turned_on_with_its_own_file_alone_and_takes_mtps_place() {
        let dir = crate::in_container::tempdir().unwrap();
        let config = dir.path().join("engine.toml");
        let (mtp, dflash2) = (dir.path().join("Qwen").join("mtp"), dir.path().join("Qwen").join("dflash2"));
        std::fs::create_dir_all(&mtp).unwrap();
        std::fs::write(mtp.join(DrafterKind::Mtp.file_name()), b"x").unwrap();
        std::fs::write(&config, format!("model = 'M'\nmodel_draft = '{}'\nquant = \"X\"\n", mtp.display())).unwrap();
        std::fs::create_dir_all(&dflash2).unwrap();
        std::fs::write(dflash2.join("model.safetensors"), b"x").unwrap();
        assert!(turn_on(&config, &dflash2, DrafterKind::Dflash2).unwrap_err().contains("dflash2"), "the tensors are kept with --keep-source, and are not the drafter");
        std::fs::write(dflash2.join(DrafterKind::Mtp.file_name()), b"x").unwrap();
        assert!(turn_on(&config, &dflash2, DrafterKind::Dflash2).is_err(), "nor is MTP's file");
        assert!(!has_drafter(&dflash2, DrafterKind::Dflash2) && has_drafter(&dflash2, DrafterKind::Mtp));
        let before = std::fs::read_to_string(&config).unwrap();
        assert_eq!(crate::vision::installed(&before).unwrap().drafter_kind(), Some(DrafterKind::Mtp), "MTP's stays in use");
        std::fs::write(dflash2.join(DrafterKind::Dflash2.file_name()), b"x").unwrap();
        assert_eq!(turn_on(&config, &dflash2, DrafterKind::Dflash2), Ok(true));
        let after = std::fs::read_to_string(&config).unwrap();
        assert_eq!(after.matches("model_draft").count(), 1, "{after}");
        let read = crate::vision::installed(&after).unwrap();
        assert_eq!((read.drafter.as_deref(), read.drafter_kind()), (Some(dflash2.as_path()), Some(DrafterKind::Dflash2)));
        assert!(mtp.join(DrafterKind::Mtp.file_name()).is_file(), "MTP's file stays where it is");
        // off and on again keeps one line too
        assert_eq!(turn_off(&config), Ok(true));
        assert_eq!(turn_on(&config, &dflash2, DrafterKind::Dflash2), Ok(true));
        assert_eq!(std::fs::read_to_string(&config).unwrap(), after);
    }

    /// None, MTP's, or the recommended one: DFlash2 where this Straydog fetches it for the model, and MTP's where it does not, or where the list names no drafter (setup decides then).
    #[test]
    fn each_choice_means_its_drafter_and_the_recommended_one_is_dflash2_where_it_is_offered() {
        let (mtp, dflash2) = (Some(DrafterKind::Mtp), Some(DrafterKind::Dflash2));
        assert_eq!(Pick::ALL.map(|pick| pick.drafter(dflash2)), [None, mtp, dflash2]);
        assert_eq!(Pick::ALL.map(|pick| pick.drafter(mtp)), [None, mtp, mtp], "a Straydog that does not fetch DFlash2");
        assert_eq!(Pick::ALL.map(|pick| pick.drafter(None)), [None, mtp, mtp], "a list that names no drafter: setup's own rule");
        for drafter in [None, mtp, dflash2] {
            assert_eq!(Pick::of(drafter).drafter(dflash2), drafter, "{drafter:?} stands where it is chosen");
        }
    }

    /// A drafter chosen comes back from the folder it was turned off in, with no download, while its file is there; never fetched, gone, or the other one turned off, it is fetched into its
    /// own folder. A setup writes the settings anew as TOML and keeps no line put aside: each is then its own folder, where the fetch keeps the file that is there.
    #[test]
    fn a_drafter_chosen_comes_from_the_folder_put_aside_while_its_file_is_there() {
        let dir = crate::in_container::tempdir().unwrap();
        let one = installed(&dir.path().join("Qwen").join("IQ2_XS").display().to_string());
        let (mtp, dflash2) = (directory(&one, DrafterKind::Mtp), directory(&one, DrafterKind::Dflash2));
        let fresh = "model = 'M'\nquant = \"X\"\n";
        assert_eq!((folder_for(fresh, &one, DrafterKind::Mtp), folder_for(fresh, &one, DrafterKind::Dflash2)), (mtp.clone(), dflash2.clone()), "never fetched");
        // put aside elsewhere, as a file edited by hand may have it
        let elsewhere = dir.path().join("drafters").join("mtp");
        let off = format!("model = 'M'\n# model_draft = '{}'\nquant = \"X\"\n", elsewhere.display());
        assert_eq!(folder_for(&off, &one, DrafterKind::Mtp), mtp, "its file is gone");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join(DrafterKind::Mtp.file_name()), b"x").unwrap();
        assert_eq!(folder_for(&off, &one, DrafterKind::Mtp), elsewhere, "as it was, with no download");
        assert_eq!(folder_for(&off, &one, DrafterKind::Dflash2), dflash2, "the other one is not taken for it");
        let rewritten = "# Written by `straydog setup`\nmodel = 'M'\nquant = \"X\"\n";
        assert_eq!(put_aside(rewritten), None);
        assert_eq!((folder_for(rewritten, &one, DrafterKind::Mtp), folder_for(rewritten, &one, DrafterKind::Dflash2)), (mtp, dflash2));
    }

    /// A setup for the vision file rewrites the settings with no DFlash2 in them (`--no-mtp`, as `engine::vision_arguments` asks for it): what they named before is put back, once.
    #[test]
    fn dflash2_is_put_back_after_a_setup_of_the_vision_file_rewrote_the_settings() {
        let dir = crate::in_container::tempdir().unwrap();
        let config = dir.path().join("engine.toml");
        let model = dir.path().join("Qwen3.8-Flash-Next").join("UD-IQ1_S");
        let dflash2 = dir.path().join("Qwen3.8-Flash-Next").join("dflash2");
        std::fs::create_dir_all(&dflash2).unwrap();
        std::fs::write(dflash2.join(DrafterKind::Dflash2.file_name()), b"x").unwrap();
        let settings = format!("model = '{}'\nmodel_draft = '{}'\nmodel_name = \"Qwen3.8-Flash-Next\"\nprovider = \"Unsloth\"\nquant = \"UD-IQ1_S\"\n", model.display(), dflash2.display());
        std::fs::write(&config, &settings).unwrap();
        let before = crate::vision::installed(&settings).unwrap();
        assert_eq!(keep(&config, &before), Ok(false), "nothing was lost");
        // setup's own rewrite: no drafter, and the vision file named
        std::fs::write(&config, format!("# Written by `straydog setup`\nmodel = '{}'\nmodel_name = \"Qwen3.8-Flash-Next\"\nprovider = \"Unsloth\"\nquant = \"UD-IQ1_S\"\n", model.display())).unwrap();
        assert_eq!(keep(&config, &before), Ok(true));
        let after = std::fs::read_to_string(&config).unwrap();
        let read = crate::vision::installed(&after).unwrap();
        assert_eq!((read.drafter.as_deref(), read.drafter_kind()), (Some(dflash2.as_path()), Some(DrafterKind::Dflash2)), "{after}");
        assert_eq!(after.matches("model_draft").count(), 1);
        assert!(after.starts_with("# Written by"), "the rest is setup's: {after}");
        // a rewrite that named MTP's is put right too, on the same line
        std::fs::write(&config, format!("model = '{}'\nmodel_draft = 'D:\\elsewhere\\mtp'\nquant = \"UD-IQ1_S\"\n", model.display())).unwrap();
        assert_eq!(keep(&config, &before), Ok(true));
        assert_eq!(crate::vision::installed(&std::fs::read_to_string(&config).unwrap()).unwrap().drafter.as_deref(), Some(dflash2.as_path()));
        // MTP's is setup's own to keep, and a DFlash2 file that has gone is not named again
        let with_mtp = Installed { drafter: Some(dir.path().join("mtp")), ..before.clone() };
        assert_eq!(keep(&config, &with_mtp), Ok(false));
        std::fs::remove_file(dflash2.join(DrafterKind::Dflash2.file_name())).unwrap();
        std::fs::write(&config, format!("model = '{}'\nquant = \"UD-IQ1_S\"\n", model.display())).unwrap();
        assert_eq!(keep(&config, &before), Ok(false));
        assert_eq!(crate::vision::installed(&std::fs::read_to_string(&config).unwrap()).unwrap().drafter, None);
    }

    /// DFlash2 is fetched after a setup of Qwen3.8 only: the folder is where the settings setup wrote put the model, and a DeepSeek has none.
    #[test]
    fn dflash2_follows_the_setup_of_the_model_it_is_made_for_alone() {
        let dir = crate::in_container::tempdir().unwrap();
        let config = dir.path().join("engine.toml");
        assert_eq!(dflash2_after_setup(&config), None, "no settings");
        std::fs::write(&config, "model = 'D:\\models\\Qwen3.8-Flash-Next\\Unsloth-UD-IQ1_S'\nmodel_name = \"Qwen3.8-Flash-Next\"\nprovider = \"Unsloth\"\nquant = \"UD-IQ1_S\"\n").unwrap();
        assert_eq!(dflash2_after_setup(&config), Some(PathBuf::from(r"D:\models\Qwen3.8-Flash-Next\dflash2")));
        std::fs::write(&config, "model = 'D:\\models\\DeepSeek-V4.1-Flash-1214\\Unsloth-UD-IQ1_M'\nmodel_name = \"DeepSeek-V4.1-Flash-1214\"\nprovider = \"Unsloth\"\nquant = \"UD-IQ1_M\"\n").unwrap();
        assert_eq!(dflash2_after_setup(&config), None);
        // (settings of 0.1.3 and before name Qwen3.8 by its quantization alone)
        std::fs::write(&config, "model = 'D:\\m\\Qwen\\IQ2_XS'\nquant = \"IQ2_XS\"\n").unwrap();
        assert_eq!(dflash2_after_setup(&config), Some(PathBuf::from(r"D:\m\Qwen\dflash2")));
    }

    #[test]
    fn qwen4_turn_off_writes_draft_max_zero_and_turn_on_removes_it() {
        let dir = crate::in_container::tempdir().unwrap();
        let model = dir.path().join("Qwen4-35B-A3B").join("Unsloth-UD-Q4_K_XL");
        std::fs::create_dir_all(&model).unwrap();
        std::fs::write(model.join("Qwen4-35B-A3B-UD-Q4_K_XL.gguf"), b"x").unwrap();
        let config = dir.path().join("engine.toml");
        std::fs::write(&config, format!("model = '{}'\nmodel_name = \"Qwen4-35B-A3B\"\nprovider = \"Unsloth\"\nquant = \"UD-Q4_K_XL\"\n", model.display())).unwrap();
        assert_eq!(turn_off(&config), Ok(true));
        let off = std::fs::read_to_string(&config).unwrap();
        assert!(off.contains("draft_max = 0"), "{off}");
        assert!(crate::vision::installed(&off).unwrap().draft_disabled);
        assert_eq!(turn_off(&config), Ok(false), "already off");
        assert_eq!(turn_on(&config, &model, DrafterKind::Mtp), Ok(true));
        let on = std::fs::read_to_string(&config).unwrap();
        assert!(!on.contains("draft_max = 0") && !crate::vision::installed(&on).unwrap().draft_disabled, "{on}");
    }

    /// DeepSeek-V4.1 and Inkling-2-Mini draft with DSpark where its file is beside the bundle: off writes draft_max = 0 (no model_draft to put aside), on takes
    /// it away, and the settings read as DSpark only while the file is there and no zero says otherwise.
    #[test]
    fn dspark_is_turned_off_by_draft_max_zero_and_on_by_taking_it_away() {
        let dir = crate::in_container::tempdir().unwrap();
        for (model, quant, file) in [
            ("DeepSeek-V4.1-Flash-1214", "UD-IQ1_M", "dspark-DeepSeek-V4.1-Flash-1214-Q8_0.gguf"),
            ("Inkling-2-Mini", "UD-Q8_K_XL", "dspark-Inkling-2-Mini-Q8_0.gguf"),
        ] {
            let bundle = dir.path().join(model).join(quant);
            std::fs::create_dir_all(&bundle).unwrap();
            let config = dir.path().join(format!("{model}.toml"));
            std::fs::write(&config, format!("model = '{}'\nmodel_name = \"{model}\"\nprovider = \"Unsloth\"\nquant = \"{quant}\"\n", bundle.display())).unwrap();
            let read = || crate::vision::installed(&std::fs::read_to_string(&config).unwrap()).unwrap();
            assert_eq!((dspark_file(&read()), read().drafter_kind()), (None, None), "{model}: no file, no drafter");
            std::fs::create_dir_all(bundle.join("dspark")).unwrap();
            std::fs::write(bundle.join("dspark").join(file), b"x").unwrap();
            assert_eq!(dspark_file(&read()), Some(bundle.join("dspark").join(file)), "{model}");
            assert_eq!(read().drafter_kind(), Some(DrafterKind::Dspark), "{model}");
            assert_eq!(Pick::of(read().drafter_kind()), Pick::Recommended);
            assert_eq!(turn_off(&config), Ok(true));
            let off = std::fs::read_to_string(&config).unwrap();
            assert!(off.contains("draft_max = 0") && !off.contains("model_draft"), "{off}");
            assert_eq!(read().drafter_kind(), None, "{model}: off");
            assert_eq!(turn_off(&config), Ok(false), "already off");
            assert_eq!(turn_on(&config, &bundle, DrafterKind::Dspark), Ok(true));
            let on = std::fs::read_to_string(&config).unwrap();
            assert!(!on.contains("draft_max") && !on.contains("model_draft"), "{on}");
            assert_eq!(read().drafter_kind(), Some(DrafterKind::Dspark), "{model}: on again");
            assert_eq!(turn_on_dspark(&config), Ok(false), "already on");
        }
        // (in the folder above the bundle, which all its quantizations share, as the engine looks there too;
        // another release's DSpark file is not mistaken for its own, and path-traversal model names are rejected)
        let shared = dir.path().join("DeepSeek-V4.1-Flash-1214").join("dspark");
        std::fs::create_dir_all(&shared).unwrap();
        let other = dir.path().join("DeepSeek-V4.1-Flash-1214").join("UD-IQ2_XXS");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(shared.join("dspark-DeepSeek-V4.1-Flash-other-Q8_0.gguf"), b"x").unwrap();
        let installed = crate::vision::installed(&format!("model = '{}'\nmodel_name = \"DeepSeek-V4.1-Flash-1214\"\nprovider = \"Unsloth\"\nquant = \"UD-IQ2_XXS\"\n", other.display())).unwrap();
        assert_eq!((dspark_file(&installed), installed.drafter_kind()), (None, None));
        std::fs::write(shared.join("dspark-DeepSeek-V4.1-Flash-1214-Q8_0.gguf"), b"x").unwrap();
        assert_eq!(installed.drafter_kind(), Some(DrafterKind::Dspark));
        assert!(!model_has_dspark(Some("DeepSeek-V4.1-Flash-../evil")));
    }

    #[test]
    fn qwen4_dflash2_uses_model_name_argument_and_filename() {
        let dir = crate::in_container::tempdir().unwrap();
        let folder = dir.path().join("dflash2");
        std::fs::create_dir_all(&folder).unwrap();
        assert_eq!(
            fetch_arguments_for(DrafterKind::Dflash2, &folder, Some("Qwen4-35B-A3B")),
            ["fetch-dflash", "--model-name", "Qwen4-35B-A3B", "--model-draft", &folder.display().to_string()]
        );
        std::fs::write(folder.join(DrafterKind::Dflash2.file_name_for(Some("Qwen4-35B-A3B")).as_ref()), b"x").unwrap();
        assert!(has_drafter_for(&folder, DrafterKind::Dflash2, Some("Qwen4-35B-A3B")));
        assert!(has_drafter(&folder, DrafterKind::Dflash2));
    }

    #[test]
    fn qwen4_reconcile_after_setup_restores_dflash2_when_setup_overwrote_model_draft_with_mtp() {
        let dir = crate::in_container::tempdir().unwrap();
        let bundle = dir.path().join("Qwen4-35B-A3B").join("Unsloth-UD-Q4_K_XL");
        let dflash = dir.path().join("Qwen4-35B-A3B").join("dflash2");
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::create_dir_all(&dflash).unwrap();
        std::fs::write(dflash.join(DrafterKind::Dflash2.file_name_for(Some("Qwen4-35B-A3B")).as_ref()), b"x").unwrap();
        let config = dir.path().join("engine.toml");
        // Straydog 0.1.37 `setup --dflash` on Qwen4 writes `model_draft` to the bundle directory (built-in MTP).
        std::fs::write(
            &config,
            format!(
                "model = '{}'\nmodel_name = \"Qwen4-35B-A3B\"\nprovider = \"Unsloth\"\nquant = \"UD-Q4_K_XL\"\nmodel_draft = '{}'\n",
                bundle.display(),
                bundle.display()
            ),
        )
        .unwrap();
        let read = || crate::vision::installed(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(read().drafter_kind(), Some(DrafterKind::Mtp));

        assert_eq!(reconcile_after_setup(&config, Some(DrafterKind::Dflash2)), Ok(true));
        let updated = read();
        assert_eq!(updated.drafter_kind(), Some(DrafterKind::Dflash2));
        assert_eq!(updated.drafter.as_deref(), Some(dflash.as_path()));
        // Reconciling with None still turns drafting off via draft_max = 0.
        assert_eq!(reconcile_after_setup(&config, None), Ok(true));
        assert_eq!(read().drafter_kind(), None);
    }

    #[test]
    fn muse_glimmer_dflash_and_nemochonk_mtp_sidecars_detect_and_toggle_via_draft_max_zero() {
        let dir = crate::in_container::tempdir().unwrap();
        // Muse-Glimmer-1.5-30B: prebuilt DFlash2 GGUF beside the bundle (or in dflash/), no MTP
        let muse_dir = dir.path().join("Muse-Glimmer-1.5-30B").join("UD-Q4_K_XL");
        std::fs::create_dir_all(&muse_dir).unwrap();
        let muse_cfg = dir.path().join("muse.toml");
        std::fs::write(
            &muse_cfg,
            format!("model = '{}'\nmodel_name = \"{MUSE_GLIMMER}\"\nprovider = \"Unsloth\"\nquant = \"UD-Q4_K_XL\"\n", muse_dir.display()),
        )
        .unwrap();
        let read_muse = || crate::vision::installed(&std::fs::read_to_string(&muse_cfg).unwrap()).unwrap();
        assert_eq!(read_muse().drafter_kind(), None, "no sidecar file yet");
        // A Q8_0 DFlash2 file beside UD-Q4_K_XL is NOT matched (engine pins per-quant filename).
        std::fs::write(muse_dir.join("dflash-Muse-Glimmer-1.5-30B-Q8_0.gguf"), b"x").unwrap();
        assert_eq!(bundled_sidecar_file(&read_muse(), DrafterKind::Dflash2), None, "wrong quant sidecar must not match");
        let muse_dflash = muse_dir.join("dflash-Muse-Glimmer-1.5-30B-Q4_K_M.gguf");
        std::fs::write(&muse_dflash, b"x").unwrap();
        assert_eq!(bundled_sidecar_file(&read_muse(), DrafterKind::Dflash2), Some(muse_dflash.clone()));
        assert_eq!(read_muse().drafter_kind(), Some(DrafterKind::Dflash2));
        assert_eq!(dflash2_after_setup(&muse_cfg), None, "Muse fetches DFlash2 in setup, not fetch-dflash");
        assert_eq!(turn_off(&muse_cfg), Ok(true));
        assert!(std::fs::read_to_string(&muse_cfg).unwrap().contains("draft_max = 0"));
        assert_eq!(read_muse().drafter_kind(), None);
        assert_eq!(turn_on(&muse_cfg, &muse_dir, DrafterKind::Dflash2), Ok(true));
        assert_eq!(read_muse().drafter_kind(), Some(DrafterKind::Dflash2));

        // NemoChonk-Nano-95B-A7B-Preview: prebuilt MTP GGUF in mtp/ or beside bundle, no DFlash2
        let nemo_dir = dir.path().join("NemoChonk-Nano-95B-A7B-Preview").join("UD-Q4_K_XL");
        std::fs::create_dir_all(nemo_dir.join("mtp")).unwrap();
        let nemo_cfg = dir.path().join("nemo.toml");
        std::fs::write(
            &nemo_cfg,
            format!("model = '{}'\nmodel_name = \"{NEMOCHONK}\"\nprovider = \"Unsloth\"\nquant = \"UD-Q4_K_XL\"\n", nemo_dir.display()),
        )
        .unwrap();
        let read_nemo = || crate::vision::installed(&std::fs::read_to_string(&nemo_cfg).unwrap()).unwrap();
        assert_eq!(read_nemo().drafter_kind(), None);
        let nemo_mtp = nemo_dir.join("mtp").join("mtp-NemoChonk-Nano-95B-A7B-Preview-Q8_0.gguf");
        std::fs::write(&nemo_mtp, b"x").unwrap();
        assert_eq!(bundled_sidecar_file(&read_nemo(), DrafterKind::Mtp), Some(nemo_mtp));
        assert_eq!(read_nemo().drafter_kind(), Some(DrafterKind::Mtp));
        assert_eq!(turn_off(&nemo_cfg), Ok(true));
        assert!(std::fs::read_to_string(&nemo_cfg).unwrap().contains("draft_max = 0"));
        assert_eq!(read_nemo().drafter_kind(), None);
        assert_eq!(turn_on(&nemo_cfg, &nemo_dir, DrafterKind::Mtp), Ok(true));
        assert_eq!(read_nemo().drafter_kind(), Some(DrafterKind::Mtp));
    }
}
