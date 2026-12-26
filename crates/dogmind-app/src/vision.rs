//! Whether the model on this PC reads pictures, from its files: its vision file beside it, or set aside. The engine takes any such file it finds when it starts,
//! and has no word for leaving one alone: a file set aside under another name is not found, is not a thing setup would fetch again while it is left out, and comes back by its own name.

use crate::drafter::DrafterKind;
use crate::engine::Bundle;
use std::path::{Path, PathBuf};

const SET_ASIDE: &str = ".off";

/// What `engine.toml` says of the model set up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    pub model: PathBuf,
    /// The bundle, by `model_name`, `provider` and `quant`: settings an older setup wrote are read as Straydog reads them.
    pub bundle: Bundle,
    /// The folder of the drafter the engine takes, as `model_draft` names it: MTP's, which setup keeps when it is asked to, or DFlash2's, which it does not know (`drafter::keep`).
    pub drafter: Option<PathBuf>,
    /// A file named by hand, in `model_vision`.
    pub named: Option<PathBuf>,
    /// Whether `draft_max = 0` explicitly disables drafting (including built-in MTP such as Qwen4-35B-A3B).
    pub draft_disabled: bool,
}

impl Installed {
    /// Which drafter the settings name, by its folder's name (`DrafterKind::named_by`).
    /// Returns `None` when `draft_max = 0` explicitly turns drafting off.
    /// For models with a built-in MTP layer (such as Qwen4-35B-A3B), an older config with
    /// neither `model_draft` nor `draft_max = 0` still runs built-in MTP, so this reports `Mtp`.
    pub fn drafter_kind(&self) -> Option<DrafterKind> {
        if self.draft_disabled {
            return None;
        }
        self.drafter
            .as_deref()
            .map(DrafterKind::named_by)
            .or_else(|| crate::drafter::model_has_builtin_mtp(self.bundle.model.as_deref()).then_some(DrafterKind::Mtp))
            .or_else(|| crate::drafter::dspark_file(self).map(|_| DrafterKind::Dspark))
            .or_else(|| crate::drafter::bundled_sidecar_file(self, DrafterKind::Dflash2).map(|_| DrafterKind::Dflash2))
            .or_else(|| crate::drafter::bundled_sidecar_file(self, DrafterKind::Mtp).map(|_| DrafterKind::Mtp))
    }
}

/// What is on the disk now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    On(PathBuf),
    /// Set aside: no download to have it again, and the room to win by deleting it.
    Off(PathBuf),
    Absent,
}

/// Strips an inline `#` comment outside single or double quotes.
fn strip_toml_comment(value: &str) -> &str {
    let bytes = value.as_bytes();
    let (mut in_single, mut in_double, mut escaped) = (false, false, false);
    for (idx, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double && b == b'\\' {
            escaped = true;
            continue;
        }
        match b {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'#' if !in_single && !in_double => return value[..idx].trim_end(),
            _ => {}
        }
    }
    value.trim_end()
}

/// Unescapes a TOML basic string (`"..."`) in a single pass.
fn unescape_basic(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('\\') => out.push('\\'),
            Some('"') => out.push('"'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// The value of `key = "..."` or `key = '...'` on a line of its own, tolerating inline `#` comments and escaped quotes.
pub(crate) fn value_of(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            return None;
        }
        let (name, value) = trimmed.split_once('=')?;
        if name.trim() != key {
            return None;
        }
        let value = strip_toml_comment(value.trim());
        let quoted = value.strip_prefix('\'').and_then(|rest| rest.strip_suffix('\''));
        quoted.map(str::to_string).or_else(|| value.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')).map(unescape_basic))
    })
}

/// An integer value of `key = N` on a line of its own (e.g. `draft_max = 0`).
pub(crate) fn int_of(text: &str, key: &str) -> Option<i64> {
    text.lines().find_map(|line| {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            return None;
        }
        let (name, value) = trimmed.split_once('=')?;
        if name.trim() != key {
            return None;
        }
        strip_toml_comment(value.trim()).parse::<i64>().ok()
    })
}

pub fn installed(config: &str) -> Option<Installed> {
    Some(Installed {
        model: PathBuf::from(value_of(config, "model")?),
        bundle: Bundle::from_settings(value_of(config, "model_name").as_deref(), value_of(config, "provider").as_deref(), &value_of(config, "quant")?),
        drafter: value_of(config, "model_draft").map(PathBuf::from),
        named: value_of(config, "model_vision").map(PathBuf::from),
        draft_disabled: int_of(config, "draft_max") == Some(0),
    })
}

/// Whether a file's name is a vision file's: Qwen3.8's `mmproj-*.gguf`, or the one a DeepSeek bundle keeps with its shards.
fn is_vision_file(name: &str) -> bool {
    name.ends_with(".gguf") && (name.starts_with("mmproj") || name.contains("-Vision-"))
}

/// The folder Straydog keeps a projector fetched as it is in (Inkling-2-Mini's mmproj-F16.gguf), in the bundle's folder or the one above.
const PROJECTOR_FOLDER: &str = "mmproj";

/// Where the engine looks, in its order: the projector folder in the bundle's folder and in the one above, then those two folders themselves,
/// which all a model's quantizations share. (Without the projector folder, a projector setup put there was taken for none, and could not be set
/// aside; with it after the others, a file beside the bundle was said to be the one in use when the engine took the one in that folder.)
fn places(installed: &Installed) -> Vec<PathBuf> {
    let around: Vec<PathBuf> = std::iter::once(installed.model.clone()).chain(installed.model.parent().map(Path::to_path_buf)).collect();
    let projectors: Vec<PathBuf> = around.iter().map(|place| place.join(PROJECTOR_FOLDER)).collect();
    projectors.into_iter().chain(around).collect()
}

/// Every file the engine would find, or every one set aside: not the first only.
fn all_found(installed: &Installed, wanted: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = places(installed).into_iter().flat_map(|place| std::fs::read_dir(place).into_iter().flatten().flatten().map(|entry| entry.path()).collect::<Vec<_>>())
        .filter(|path| path.is_file() && path.file_name().and_then(|name| name.to_str()).is_some_and(&wanted)).collect();
    files.sort();
    files.dedup();
    files
}

fn found(installed: &Installed, wanted: impl Fn(&str) -> bool) -> Option<PathBuf> {
    places(installed).into_iter().find_map(|place| {
        let mut files: Vec<PathBuf> = std::fs::read_dir(place).into_iter().flatten().flatten().map(|entry| entry.path())
            .filter(|path| path.is_file() && path.file_name().and_then(|name| name.to_str()).is_some_and(&wanted)).collect();
        files.sort();
        files.into_iter().next()
    })
}

pub fn state(installed: &Installed) -> State {
    if let Some(named) = installed.named.as_ref().filter(|named| named.is_file()) {
        return State::On(named.clone());
    }
    if let Some(on) = found(installed, is_vision_file) {
        return State::On(on);
    }
    match found(installed, |name| name.strip_suffix(SET_ASIDE).is_some_and(is_vision_file)) {
        Some(off) => State::Off(off),
        None => State::Absent,
    }
}

/// The settings with `model_vision` on or off, by a `#` before it: a name left there for a file set aside would stop the engine starting.
fn with_key(config: &str, on: bool) -> String {
    config.lines().map(|line| {
        let bare = line.trim_start().trim_start_matches('#').trim_start();
        if bare.split_once('=').is_some_and(|(name, _)| name.trim() == "model_vision") {
            if on { bare.to_string() } else { format!("# {bare}") }
        } else {
            line.to_string()
        }
    }).collect::<Vec<_>>().join("\n") + "\n"
}

/// For the engine's next start, which is not this one: a running engine has the file open. Whether anything was changed: false when there was no vision file to move and no setting to
/// turn, which is not an error, but is not the same as having done it.
pub fn switch(config_file: &Path, on: bool) -> Result<bool, String> {
    let config = std::fs::read_to_string(config_file).map_err(|error| format!("{}: {error}", config_file.display()))?;
    let mut changed = false;
    if config.lines().any(|line| line.trim_start().trim_start_matches('#').trim_start().split_once('=').is_some_and(|(name, _)| name.trim() == "model_vision")) {
        let written = with_key(&config, on);
        if written.trim_end() != config.trim_end() {
            crate::settings::write_whole(config_file, written.as_bytes())?;
            changed = true;
        }
    }
    let config = std::fs::read_to_string(config_file).map_err(|error| format!("{}: {error}", config_file.display()))?;
    let Some(installed) = installed(&config) else { return Ok(changed) };
    if on {
        // (every one that was set aside, as turning it off sets aside every one the engine would find)
        for off in all_found(&installed, |name| name.strip_suffix(SET_ASIDE).is_some_and(is_vision_file)) {
            let name = off.to_string_lossy().strip_suffix(SET_ASIDE).map(PathBuf::from).unwrap_or_else(|| off.clone());
            // (one by that name is there already: it is the one in use, and the one set aside is not put over it)
            if name.exists() {
                continue;
            }
            std::fs::rename(&off, &name).map_err(|error| format!("{}: {error}", off.display()))?;
            changed = true;
        }
    } else {
        for file in all_found(&installed, is_vision_file) {
            let aside = format!("{}{SET_ASIDE}", file.display());
            std::fs::rename(&file, &aside).map_err(|error| format!("{}: {error}", file.display()))?;
            changed = true;
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"x").unwrap();
    }

    fn setup(dir: &Path, extra: &str) -> (PathBuf, Installed) {
        let model = dir.join("Qwen").join("IQ2_XS");
        std::fs::create_dir_all(&model).unwrap();
        let config = dir.join("engine.toml");
        std::fs::write(&config, format!("# a comment\nmodel = '{}'\nquant = \"IQ2_XS\"\n{extra}", model.display())).unwrap();
        let read = installed(&std::fs::read_to_string(&config).unwrap()).unwrap();
        (config, read)
    }

    #[test]
    fn the_settings_are_read_as_setup_writes_them() {
        // (settings of 0.1.3 and before have no model and no provider: the table read them)
        let read = installed("# Written by setup\nmodel = 'C:\\m\\IQ3_XXS'\nmodel_draft = 'C:\\m\\mtp'\nquant = \"IQ3_XXS\"\n").unwrap();
        assert_eq!(read, Installed { model: PathBuf::from(r"C:\m\IQ3_XXS"), bundle: Bundle::new("Qwen3.8-Flash-Next", "ISTA-DASLab", "IQ3_XXS"), drafter: Some(PathBuf::from(r"C:\m\mtp")), named: None, draft_disabled: false });
        assert_eq!(read.drafter_kind(), Some(DrafterKind::Mtp));
        assert_eq!(installed("port = 9000\n"), None, "no model set up");
        // (a newer setup says whose bundle it is, and who quantized it: two models may each have a UD-IQ1_M)
        let read = installed("model = 'C:\\m\\UD-IQ1_M'\nmodel_name = \"Qwen3.8-Flash-Next\"\nprovider = \"Unsloth\"\nquant = \"UD-IQ1_M\"\n").unwrap();
        assert_eq!(read.bundle, Bundle::new("Qwen3.8-Flash-Next", "Unsloth", "UD-IQ1_M"));
        let deepseek = installed("model = 'C:\\m\\UD-IQ1_M'\nmodel_name = \"DeepSeek-V4.1-Flash-1214\"\nprovider = \"Unsloth\"\nquant = \"UD-IQ1_M\"\n").unwrap();
        assert_eq!(deepseek.bundle, Bundle::new("DeepSeek-V4.1-Flash-1214", "Unsloth", "UD-IQ1_M"));
        assert_eq!((deepseek.drafter.clone(), deepseek.drafter_kind()), (None, None));
    }

    /// The settings with DFlash2 in use: its folder, or its file named by hand, and one put aside by a `#` is none.
    #[test]
    fn the_settings_say_which_drafter_is_in_use() {
        let read = installed("model = 'C:\\m\\Qwen3.8-Flash-Next\\UD-IQ1_S'\nmodel_draft = 'C:\\m\\Qwen3.8-Flash-Next\\dflash2'\nmodel_name = \"Qwen3.8-Flash-Next\"\nprovider = \"Unsloth\"\nquant = \"UD-IQ1_S\"\n").unwrap();
        assert_eq!(read.drafter, Some(PathBuf::from(r"C:\m\Qwen3.8-Flash-Next\dflash2")));
        assert_eq!(read.drafter_kind(), Some(DrafterKind::Dflash2));
        assert_eq!(read.bundle, Bundle::new("Qwen3.8-Flash-Next", "Unsloth", "UD-IQ1_S"));
        let file = installed("model = 'C:\\m\\IQ2_XS'\nmodel_draft = \"C:\\\\d\\\\Qwen3.8-Flash-Next-DFlash2-Q8_0.gguf\"\nquant = \"IQ2_XS\"\n").unwrap();
        assert_eq!(file.drafter_kind(), Some(DrafterKind::Dflash2), "{:?}", file.drafter);
        let aside = installed("model = 'C:\\m\\IQ2_XS'\n# model_draft = 'C:\\m\\dflash2'\nquant = \"IQ2_XS\"\n").unwrap();
        assert_eq!((aside.drafter.clone(), aside.drafter_kind()), (None, None));
    }

    #[test]
    fn the_state_is_what_is_on_the_disk() {
        let dir = crate::in_container::tempdir().unwrap();
        let (_, read) = setup(dir.path(), "");
        assert_eq!(state(&read), State::Absent);
        // Beside the bundle's folder, where setup puts Qwen's.
        let beside = dir.path().join("Qwen").join("mmproj-Qwen3.8-Flash-Next-BF16.gguf");
        file(&beside);
        assert_eq!(state(&read), State::On(beside));
    }

    /// Inkling-2-Mini's projector, which setup puts in a folder of its own beside the bundle, and which its engine finds there alone.
    #[test]
    fn a_projector_in_its_own_folder_counts_and_is_set_aside_there() {
        let dir = crate::in_container::tempdir().unwrap();
        let (config, read) = setup(dir.path(), "");
        let projector = dir.path().join("Qwen").join("mmproj").join("mmproj-F16.gguf");
        std::fs::create_dir_all(projector.parent().unwrap()).unwrap();
        file(&projector);
        assert_eq!(state(&read), State::On(projector.clone()));
        switch(&config, false).unwrap();
        let aside = dir.path().join("Qwen").join("mmproj").join("mmproj-F16.gguf.off");
        assert!(!projector.exists() && aside.is_file());
        assert_eq!(state(&read), State::Off(aside));
        switch(&config, true).unwrap();
        assert_eq!(state(&read), State::On(projector.clone()));
        // A file beside the bundle as well (one fetched by hand) is not the one said to be in use: the engine takes the folder's first.
        let beside = dir.path().join("Qwen").join("mmproj-F16.gguf");
        file(&beside);
        assert_eq!(state(&read), State::On(projector.clone()));
        std::fs::remove_file(&beside).unwrap();
        // And in the bundle's own folder too, before the one above.
        let inside = read.model.join("mmproj").join("mmproj-F16.gguf");
        std::fs::create_dir_all(inside.parent().unwrap()).unwrap();
        file(&inside);
        assert_eq!(state(&read), State::On(inside));
    }

    #[test]
    fn deepseeks_file_with_its_shards_counts_and_an_unfinished_one_does_not() {
        let dir = crate::in_container::tempdir().unwrap();
        let (_, read) = setup(dir.path(), "");
        file(&read.model.join("DeepSeek-V4.1-Flash-1214-Vision-BF16.gguf.part"));
        file(&read.model.join("DeepSeek-V4.1-Flash-1214-UD-IQ1_M-00001-of-00005.gguf"));
        assert_eq!(state(&read), State::Absent);
        let whole = read.model.join("DeepSeek-V4.1-Flash-1214-Vision-BF16.gguf");
        file(&whole);
        assert_eq!(state(&read), State::On(whole));
    }

    #[test]
    fn turning_it_off_keeps_the_file_where_the_engine_will_not_find_it_and_back() {
        let dir = crate::in_container::tempdir().unwrap();
        let (config, read) = setup(dir.path(), "");
        let beside = dir.path().join("Qwen").join("mmproj-x.gguf");
        file(&beside);
        switch(&config, false).unwrap();
        assert!(!beside.exists());
        let aside = dir.path().join("Qwen").join("mmproj-x.gguf.off");
        assert_eq!(state(&read), State::Off(aside.clone()));
        assert!(aside.is_file());
        switch(&config, true).unwrap();
        assert_eq!(state(&read), State::On(beside));
    }

    /// More than one file may be set aside (the model's folder and the one beside it): turning it on puts every one back, as turning it off set every one aside. And a switch that finds
    /// nothing to move says so.
    #[test]
    fn turning_it_on_puts_back_every_file_and_says_when_there_was_nothing_to_do() {
        let dir = crate::in_container::tempdir().unwrap();
        let (config, read) = setup(dir.path(), "");
        let (beside, inside) = (dir.path().join("Qwen").join("mmproj-a.gguf"), read.model.join("mmproj-b.gguf"));
        file(&beside);
        file(&inside);
        assert_eq!(switch(&config, true).unwrap(), false, "both are on: nothing to change");
        assert_eq!(switch(&config, false).unwrap(), true);
        assert!(!beside.exists() && !inside.exists() && dir.path().join("Qwen").join("mmproj-a.gguf.off").is_file() && read.model.join("mmproj-b.gguf.off").is_file());
        assert_eq!(switch(&config, false).unwrap(), false, "both are off: nothing to change");
        assert_eq!(switch(&config, true).unwrap(), true);
        assert!(beside.is_file() && inside.is_file(), "every one is put back, not the first only");
        assert!(!dir.path().join("Qwen").join("mmproj-a.gguf.off").exists() && !read.model.join("mmproj-b.gguf.off").exists());
        assert!(matches!(state(&read), State::On(_)));
        // (one that is there already is the one in use, and what was set aside under its name is not put over it)
        std::fs::write(dir.path().join("Qwen").join("mmproj-a.gguf.off"), b"older").unwrap();
        assert_eq!(switch(&config, true).unwrap(), false);
        assert_eq!(std::fs::read(&beside).unwrap(), b"x");
    }

    #[test]
    fn a_file_named_by_hand_is_turned_off_in_the_settings() {
        let dir = crate::in_container::tempdir().unwrap();
        let elsewhere = dir.path().join("mine").join("encoder.gguf");
        file(&elsewhere);
        let (config, read) = setup(dir.path(), &format!("model_vision = '{}'\n", elsewhere.display()));
        assert_eq!(state(&read), State::On(elsewhere.clone()));
        switch(&config, false).unwrap();
        let text = std::fs::read_to_string(&config).unwrap();
        assert_eq!(installed(&text).unwrap().named, None, "{text}");
        assert!(text.contains("# model_vision"), "kept, for turning it on again");
        assert!(elsewhere.is_file(), "where the person put it");
        switch(&config, true).unwrap();
        assert_eq!(installed(&std::fs::read_to_string(&config).unwrap()).unwrap().named, Some(elsewhere));
    }

    #[test]
    fn value_of_handles_inline_comments_escaped_quotes_and_draft_max_zero() {
        let cfg = "model = 'C:\\m\\Qwen4' # user note\nmodel_name = \"Qwen4-35B-A3B\" # comment\nquant = \"UD-Q4_K_XL\"\nmodel_draft = \"C:\\\\m\\\\quote\\\"dir\" # inline\ndraft_max = 0 # disabled\n";
        let read = installed(cfg).unwrap();
        assert_eq!(read.model, PathBuf::from(r"C:\m\Qwen4"));
        assert_eq!(read.drafter, Some(PathBuf::from(r#"C:\m\quote"dir"#)));
        assert!(read.draft_disabled);
        assert_eq!(read.drafter_kind(), None);
    }

    #[test]
    fn legacy_qwen4_config_without_model_draft_or_draft_max_reports_builtin_mtp_and_turns_off() {
        let dir = crate::in_container::tempdir().unwrap();
        let cfg = dir.path().join("engine.toml");
        // Legacy 0.1.26 config created with --no-mtp: neither model_draft nor draft_max is written,
        // yet Straydog runs Qwen4's built-in MTP layer unless draft_max = 0 is set.
        std::fs::write(&cfg, "model = 'C:\\m\\Qwen4-35B-A3B\\UD-Q4_K_XL'\nmodel_name = \"Qwen4-35B-A3B\"\nprovider = \"Unsloth\"\nquant = \"UD-Q4_K_XL\"\n").unwrap();
        let before = installed(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(before.drafter, None);
        assert!(!before.draft_disabled);
        assert_eq!(before.drafter_kind(), Some(DrafterKind::Mtp));

        assert!(crate::drafter::turn_off(&cfg).unwrap());
        let after_text = std::fs::read_to_string(&cfg).unwrap();
        assert!(after_text.contains("draft_max = 0"), "{after_text}");
        let after = installed(&after_text).unwrap();
        assert!(after.draft_disabled);
        assert_eq!(after.drafter_kind(), None);
    }
}
