//! Straydog as a program beside this one. The app knows it by its command line and its HTTP API, and nothing of what is
//! inside it, so that a new `straydog.exe` is all an update takes.

use crate::lang::{t, tf};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use dogmind_agent::llm::{Client, Health};
use serde_json::Value;

use crate::drafter::DrafterKind;
use crate::settings::Settings;

/// `straydog.exe`: the one the settings name, beside this executable, or on PATH.
pub fn find(settings: &Settings) -> Option<PathBuf> {
    let beside = std::env::current_exe().ok().and_then(|exe| exe.parent().map(|folder| folder.join("straydog.exe")));
    let on_path = std::env::var_os("PATH").and_then(|path| std::env::split_paths(&path).map(|folder| folder.join("straydog.exe")).find(|file| file.is_file()));
    // (an engine fetched and selected comes before one beside the app: an app that comes without one has only the fetched one)
    settings.straydog.clone().filter(|file| file.is_file())
        .or_else(|| crate::engine_updates::selected(&crate::settings::data_folder()))
        .or(beside.filter(|file| file.is_file())).or(on_path)
}

const QWEN: &str = "Qwen3.8-Flash-Next";
const ISTA_DASLAB: &str = "ISTA-DASLab";
const UNSLOTH: &str = "Unsloth";

/// A model bundle by Straydog's three labels: its model, who quantized it, and its quantization. None of the three names a bundle alone: Qwen3.8 and
/// DeepSeek each have a `UD-IQ1_M`, and ISTA-DASLab and Unsloth may each quantize a model to a name the other has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bundle {
    /// `model` and `provider` are `None` only for settings an older setup wrote of a bundle that `legacy_labels` does not know: such a bundle is
    /// found, and set up, by its quantization alone.
    pub model: Option<String>,
    pub provider: Option<String>,
    pub quant: String,
}

impl Bundle {
    pub fn new(model: &str, provider: &str, quant: &str) -> Bundle {
        Bundle { model: Some(model.to_string()), provider: Some(provider.to_string()), quant: quant.to_string() }
    }

    /// The bundle the settings name, in `model_name`, `provider` and `quant`. Settings written up to 0.1.3 have no `model_name` and no `provider`, and
    /// the quantization names of those versions: `legacy_labels` reads them.
    pub fn from_settings(model_name: Option<&str>, provider: Option<&str>, quant: &str) -> Bundle {
        match model_name.is_none().then(|| legacy_labels(quant)).flatten() {
            Some((model, old_provider, quant)) => Bundle::new(model, provider.unwrap_or(old_provider), quant),
            None => Bundle { model: model_name.map(str::to_string), provider: provider.map(str::to_string), quant: quant.to_string() },
        }
    }

    /// Whether `set_up`, what the settings name, is this bundle. A label that one of the two lacks is not compared.
    pub fn is(&self, set_up: &Bundle) -> bool {
        let same = |mine: &Option<String>, theirs: &Option<String>| mine.is_none() || theirs.is_none() || mine == theirs;
        self.quant == set_up.quant && same(&self.model, &set_up.model) && same(&self.provider, &set_up.provider)
    }

    /// Whether DFlash2 is made for this bundle's model: Qwen3.8-Flash-Next, Qwen4-35B-A3B, and Muse-Glimmer-1.5-30B.
    pub fn has_dflash2(&self) -> bool {
        matches!(self.model.as_deref(), Some(QWEN) | Some("Qwen4-35B-A3B") | Some(crate::drafter::MUSE_GLIMMER))
    }

    /// What a person reads as its name: the labels it has, in order.
    fn name(&self) -> String {
        [self.model.as_deref(), self.provider.as_deref(), Some(self.quant.as_str())].into_iter().flatten().collect::<Vec<_>>().join(" · ")
    }

    /// What `setup` is given to choose it: each label that is known.
    fn arguments(&self) -> Vec<String> {
        let labels = [("--model-name", self.model.as_deref()), ("--provider", self.provider.as_deref()), ("--quant", Some(self.quant.as_str()))];
        labels.into_iter().filter_map(|(flag, value)| Some([flag.to_string(), value?.to_string()])).flatten().collect()
    }
}

/// A bundle named by its quantization alone, as settings written up to 0.1.3 name it, by the three labels Straydog gives it now, with the quantization
/// under its name now. This table is frozen at 0.1.3 and never grows: a setup after it writes all three labels, and no other bundle was named by the
/// quantization alone.
fn legacy_labels(quant: &str) -> Option<(&str, &str, &str)> {
    Some(match quant {
        "Q2_0" | "IQ2_XS" | "IQ3_XXS" | "IQ3_S" => (QWEN, ISTA_DASLAB, quant),
        _ => return None,
    })
}

/// Whose model it is, and who made this file of it: its `creator` as Straydog says it (none, for a bundle that has none), and who quantized it.
fn origin(creator: &str, provider: &str) -> String {
    if creator.is_empty() { format!("quantized by {provider}") } else { format!("by {creator}, quantized by {provider}") }
}

/// A model's own terms, for the person to read before the download, as Straydog says them of the bundle: the licence's name, and the address of its terms
/// (a quantized file has its base model's).
#[derive(Debug, Clone, PartialEq)]
pub struct ModelLicence {
    pub name: String,
    pub terms: String,
}

/// The licence a bundle says it has, in `license` and `license_url`. A bundle that says neither has no line, as Straydog's own choice has none; nor has one
/// whose address is not an `https` one, for the address is opened in the browser.
fn licence_in(bundle: &Value) -> Option<ModelLicence> {
    let word = |name: &str| bundle.get(name).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let (name, terms) = (word("license"), word("license_url"));
    (!name.is_empty() && terms.starts_with("https://")).then_some(ModelLicence { name, terms })
}

#[derive(Debug, Clone, PartialEq)]
pub struct CatalogEntry {
    /// `None`: Straydog picks the best for this PC.
    pub bundle: Option<Bundle>,
    /// The bundle's labels, `model · provider · quant`.
    pub name: String,
    /// Whose model it is, and who made this file of it.
    pub origin: String,
    pub detail: String,
    /// The most this model takes on this machine, when Straydog says.
    pub context: Option<u64>,
    /// The engine's model limit, independent of what fits on this machine. Older engines omit it.
    pub context_max: Option<u64>,
    /// What it takes on the drive once it is all there, when Straydog says.
    pub disk_bytes: Option<u64>,
    /// `None` for Straydog's own choice, which is not yet a model.
    pub licence: Option<ModelLicence>,
    /// What it all takes to download, and of that the vision file and the MTP drafter, when Straydog says.
    pub download_bytes: Option<u64>,
    pub vision_bytes: Option<u64>,
    pub drafter_bytes: Option<u64>,
    /// What DFlash2 takes to download, where the list names it (as `dflash2` or `dflash`). The total does not count it: it is had in MTP's place, when it is asked for.
    pub dflash_bytes: Option<u64>,
    /// DFlash2 is this bundle's drafter here: this Straydog fetches it, and it is made for the bundle's model (`offer_dflash2`).
    pub dflash: bool,
    /// DFlash2 is included in `download_bytes` by default (Muse-Glimmer-1.5-30B's prebuilt companion GGUF), rather than opt-in via `--dflash`.
    pub dflash_bundled: bool,
    /// The model's own file holds its MTP layer (Qwen4's): MTP drafts with no download, the settings' `model_draft` naming the model's own folder.
    pub mtp_in_model: bool,
    /// What DSpark takes to download, where the list names it (DeepSeek-V4.1's and Inkling-2-Mini's drafter, beside the bundle). The total counts it, as setup
    /// gets it unless told `--no-dspark`.
    pub dspark_bytes: Option<u64>,
    /// Straydog says it runs on this PC as it is now. One that does not is short of graphics memory: shown greyed, and set up only when chosen.
    pub runs: bool,
}

impl CatalogEntry {
    /// Whether this is the bundle set up, by what the settings name.
    pub fn is(&self, set_up: &Bundle) -> bool {
        self.bundle.as_ref().is_some_and(|bundle| bundle.is(set_up))
    }

    /// The line before a long download, as a link to the terms.
    pub fn licence_line(&self) -> Option<String> {
        self.licence.as_ref().map(|licence| tf("This model's licence: {0}. Read its terms", &[&licence.name]))
    }

    /// The drafter this app recommends for the bundle: DFlash2 where this Straydog fetches it, or else MTP's where the list names it; none for a model that has neither.
    pub fn drafter(&self) -> Option<DrafterKind> {
        if self.dflash {
            Some(DrafterKind::Dflash2)
        } else if self.mtp_in_model {
            Some(DrafterKind::Mtp)
        } else if self.dspark_bytes.is_some() {
            Some(DrafterKind::Dspark)
        } else {
            self.drafter_bytes.map(|_| DrafterKind::Mtp)
        }
    }

    /// Resolves a UI `drafter::Pick` for this bundle so selecting `Pick::Mtp` on a model without MTP
    /// (such as Muse-Glimmer-1.5-30B or DeepSeek-V4.1) maps to its recommended drafter rather than an unsupported MTP choice,
    /// while preserving `Mtp` for the legacy `parse_catalog` auto-choice entry (`bundle: None`).
    pub fn resolve_pick(&self, pick: crate::drafter::Pick) -> Option<DrafterKind> {
        match pick {
            crate::drafter::Pick::Off => None,
            crate::drafter::Pick::Recommended => self.drafter().or_else(|| self.bundle.is_none().then_some(DrafterKind::Mtp)),
            crate::drafter::Pick::Mtp => {
                if self.drafter_bytes.is_some() || self.mtp_in_model || self.bundle.is_none() {
                    Some(DrafterKind::Mtp)
                } else {
                    self.drafter()
                }
            }
        }
    }

    /// What a drafter takes to download: DFlash2's as the list says it, or the size of the tensors it is made from; MTP's as the list says it.
    pub fn drafter_download(&self, kind: DrafterKind) -> Option<u64> {
        match kind {
            DrafterKind::Dflash2 => Some(self.dflash_bytes.unwrap_or(crate::drafter::DFLASH2_DOWNLOAD_BYTES)),
            DrafterKind::Mtp if self.mtp_in_model => Some(0),
            DrafterKind::Mtp => self.drafter_bytes,
            DrafterKind::Dspark => self.dspark_bytes,
        }
    }

    /// What it all takes to download, with the vision file or without, and with the drafter chosen or none. The list's total counts the extras setup adds unless it is told not to
    /// (MTP, DSpark, and Muse-Glimmer's bundled DFlash2; Qwen's opt-in DFlash2 is not in the total): default drafter bytes are taken out, and the drafter chosen is counted once.
    pub fn download(&self, vision: bool, drafter: Option<DrafterKind>) -> Option<u64> {
        let mut total = self.download_bytes?;
        if !vision {
            total = total.saturating_sub(self.vision_bytes.unwrap_or(0));
        }
        total = total.saturating_sub(self.drafter_bytes.unwrap_or(0)).saturating_sub(self.dspark_bytes.unwrap_or(0));
        if self.dflash_bundled {
            total = total.saturating_sub(self.dflash_bytes.unwrap_or(0));
        }
        if let Some(kind) = drafter {
            total += self.drafter_download(kind).unwrap_or(0);
        }
        Some(total)
    }
}

/// Why this PC cannot run a model itself, for the person who has to do something about it.
#[derive(Debug, Clone, PartialEq)]
pub enum Refusal {
    /// There is no NVIDIA driver: another maker's GPU, or none.
    NoNvidia,
    /// An NVIDIA driver is there and CUDA refuses it, or finds no card: what it said.
    Driver(String),
    /// A GPU, with less memory than the smallest model takes: both as Straydog says them.
    TooLittleMemory { needs: String, has: String },
    /// A card this build of the engine has no code for: a driver would not change that.
    OldCard,
    /// `straydog.exe` does not begin at all, and why.
    DoesNotStart(String),
}

impl Refusal {
    /// In a line of a list.
    pub fn short(&self) -> &'static str {
        match self {
            Refusal::NoNvidia => t("Cannot run here: this PC has no NVIDIA GPU"),
            Refusal::Driver(_) => t("Cannot run here yet: the NVIDIA driver needs updating"),
            Refusal::TooLittleMemory { .. } => t("Cannot run here: too little graphics memory"),
            Refusal::OldCard => t("Cannot run here: this GPU is too old"),
            Refusal::DoesNotStart(_) => t("Straydog cannot start on this PC"),
        }
    }

    /// In full, with what to do.
    pub fn words(&self) -> String {
        match self {
            Refusal::NoNvidia => t("Straydog needs an NVIDIA GPU with its driver, and this PC has none (an AMD or Intel GPU does not work). You can still use a model on another computer, an online service, Codex or Claude.").to_string(),
            Refusal::Driver(said) => tf("CUDA cannot use this PC's NVIDIA GPU: {0}. Install the newest driver from nvidia.com and try again, or use a model on another computer, an online service, Codex or Claude.", &[&said]),
            Refusal::TooLittleMemory { needs, has } => tf("These models need {0} of graphics memory, and this PC's GPU has {1}. You can still use a model on another computer, an online service, Codex or Claude.", &[&needs, &has]),
            Refusal::OldCard => t("Straydog runs on an NVIDIA GeForce RTX 20 series or newer, and this PC's GPU is older. You can still use a model on another computer, an online service, Codex or Claude.").to_string(),
            Refusal::DoesNotStart(why) => why.clone(),
        }
    }
}

/// What Straydog says of this PC and what it can run on it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Catalog {
    pub entries: Vec<CatalogEntry>,
    /// This PC's GPU and memory in a line, when Straydog says.
    pub machine: String,
    /// The smallest card's physical memory. A single --vram value is a per-GPU budget.
    pub gpu_vram_bytes: Option<u64>,
    /// When nothing can run here. `entries` has only bundles short of graphics memory then, if any.
    pub refusal: Option<Refusal>,
}

/// The bundles `straydog fetch --help` offers, for a Straydog without `setup --list`: `Model: QUANT (68.0 GB), QUANT (75.8 GB); Model: ...`, in the
/// quantization names of 0.1.3 and before, which `legacy_labels` reads. What it does not say or does not read is not offered, and Straydog's own choice
/// always is. It says no creator and no licence of a bundle.
pub fn parse_catalog(help: &str) -> Vec<CatalogEntry> {
    let mut entries = vec![CatalogEntry { download_bytes: None, vision_bytes: None, drafter_bytes: None, dflash_bytes: None, dflash: false, dflash_bundled: false, mtp_in_model: false, dspark_bytes: None, bundle: None, name: t("The best for this PC").into(), origin: String::new(), detail: t("Straydog looks at this machine and chooses").into(), context: None, context_max: None, disk_bytes: None, licence: None, runs: true }];
    for line in help.lines().filter(|line| line.contains(" GB)")) {
        let line = line.split(". ").next().unwrap_or(line);
        for part in line.split(';') {
            let Some((model, bundles)) = part.split_once(':') else { continue };
            // The first model follows the option's own name on its line.
            let model = model.split_whitespace().last().unwrap_or("");
            for bundle in bundles.split("),") {
                let bundle = bundle.trim().trim_end_matches(')');
                let Some((quant, size)) = bundle.split_once(" (") else { continue };
                if quant.is_empty() || quant.contains(' ') || !size.ends_with("GB") {
                    continue;
                }
                let Some((labelled, provider, quant)) = legacy_labels(quant).filter(|(labelled, ..)| labelled.starts_with(model)) else { continue };
                let bundle = Bundle::new(labelled, provider, quant);
                entries.push(CatalogEntry { download_bytes: None, vision_bytes: None, drafter_bytes: None, dflash_bytes: None, dflash: false, dflash_bundled: false, mtp_in_model: false, dspark_bytes: None, name: bundle.name(), bundle: Some(bundle), origin: origin("", provider), detail: size.to_string(), context: None, context_max: None, disk_bytes: None, licence: None, runs: true });
            }
        }
    }
    entries
}

fn hidden(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
}

/// The size of a download or of what is on a drive, in the units Straydog gives sizes in (10^9 bytes, which it writes "GB": its help, its progress and its words of the disk), so that the list of
/// models, the progress and Straydog's own words agree on one number. (Explorer counts a file in 2^30, and shows the same file as a smaller number.)
pub fn gb(bytes: u64) -> String {
    format!("{:.0} GB", bytes as f64 / 1e9)
}

/// The size of a file of about a gigabyte, which `gb` would call nothing or one.
pub fn gb_file(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1e9)
}

/// The memory of the PC and of its graphics card as Windows counts it: in units of 2^30, which it writes "GB" (Task Manager, the box of the card): a card of 8 GiB reads 8 GB, and a PC of 32 GiB
/// 32 GB. (Straydog's words of memory, on the same line, are in GiB.)
pub fn memory_gb(bytes: u64) -> String {
    format!("{:.0} GB", bytes as f64 / (1u64 << 30) as f64)
}

/// What the verdict of `setup --list` means for the person choosing, in words of theirs: Straydog's own speak of its experts.
fn how_it_runs(fit: &str) -> &'static str {
    match fit {
        "vram" => t("Runs on the graphics card alone: fastest"),
        "ram" => t("Part of it waits in memory: a little slower"),
        "drive" => t("Part of it is read from the drive: slower"),
        _ => "",
    }
}

/// Straydog's words for too little graphics memory: `needs 10 GiB of VRAM; this machine has 6 GiB`, or as it says it now,
/// `needs 14.8 GiB of VRAM free, with what `auto` leaves for the desktop; this machine has 12.2 GiB for it`.
fn memory_short(note: &str) -> Option<(String, String)> {
    let (needs, rest) = note.strip_prefix("needs ")?.split_once(" of VRAM")?;
    let has = rest.split_once("this machine has ")?.1;
    let has = has.strip_suffix(" for it").unwrap_or(has);
    Some((needs.to_string(), has.to_string()))
}

/// Whether an NVIDIA driver is on this PC at all: CUDA says the same of an old driver and of none.
pub fn nvidia_driver_is_here() -> bool {
    // (walking the screens of a PC without one, on a PC with one)
    if cfg!(debug_assertions) && std::env::var_os("DOGMIND_TEST_NO_NVIDIA").is_some() {
        return false;
    }
    std::env::var_os("SystemRoot").is_some_and(|root| Path::new(&root).join("System32").join("nvcuda.dll").is_file())
}

/// The CUDA version (as `cuDriverGetVersion` gives it: 13000 is 13.0) that the engine's build needs of the driver.
pub const CUDA_NEEDED: u32 = 13000;

/// Whether this PC's NVIDIA driver can run what the engine is built on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Driver {
    /// No `nvcuda.dll`, or it does not answer: no NVIDIA driver.
    Missing,
    /// A driver that supports up to this CUDA version, which is less than the engine needs.
    TooOld(u32),
    /// A driver that supports this CUDA version or a newer one.
    Fine(u32),
}

/// What the driver's CUDA version (`None`: there is no driver, or it did not answer) means for the engine.
pub fn classify_driver(version: Option<u32>) -> Driver {
    match version {
        None | Some(0) => Driver::Missing,
        Some(version) if version < CUDA_NEEDED => Driver::TooOld(version),
        Some(version) => Driver::Fine(version),
    }
}

/// A CUDA version as people write it: 12080 is "12.8".
pub fn cuda_version_words(version: u32) -> String {
    format!("{}.{}", version / 1000, version % 1000 / 10)
}

impl Driver {
    /// What to tell the person when the engine cannot run on this driver; `None` when it can.
    pub fn problem(&self) -> Option<String> {
        match self {
            Driver::Fine(_) => None,
            Driver::Missing => Some(t("No NVIDIA driver was found on this PC. To run a model on this PC you need an NVIDIA GPU and a driver that supports CUDA 13. Another computer or an online service can be used too.").to_string()),
            Driver::TooOld(version) => Some(tf("The NVIDIA driver is too old (it supports CUDA up to {0}), so this PC cannot run the model. Update the NVIDIA driver to the latest version and try again (a version that supports CUDA 13 is needed).", &[&cuda_version_words(*version)])),
        }
    }
}

/// The CUDA version the installed NVIDIA driver supports, asked of `nvcuda.dll` in the system folder alone (a copy beside this app or on PATH is no driver). `cuDriverGetVersion` needs no
/// initialization of CUDA, so this touches no GPU. `None` when there is no such library, no such function, or the call fails.
fn driver_cuda_version() -> Option<u32> {
    use windows_sys::Win32::Foundation::FreeLibrary;
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
    if cfg!(debug_assertions) {
        if std::env::var_os("DOGMIND_TEST_NO_NVIDIA").is_some() {
            return None;
        }
        if let Some(version) = std::env::var("DOGMIND_TEST_CUDA_DRIVER").ok().and_then(|text| text.parse().ok()) {
            return Some(version);
        }
    }
    let name: Vec<u16> = "nvcuda.dll".encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: the library is the system's; the one function asked of it has this signature in CUDA's driver API, and it is not called after the library is freed.
    unsafe {
        let library = LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if library.is_null() {
            return None;
        }
        let version = GetProcAddress(library, c"cuDriverGetVersion".as_ptr().cast()).and_then(|function| {
            let function: unsafe extern "system" fn(*mut i32) -> i32 = std::mem::transmute(function);
            let mut version = 0i32;
            (function(&mut version) == 0).then_some(version).and_then(|version| u32::try_from(version).ok())
        });
        FreeLibrary(library);
        version
    }
}

/// What a check found that was fine: it does not change while this app runs, so it is not made again.
static DRIVER_FINE: Mutex<Option<Driver>> = Mutex::new(None);

/// Whether the NVIDIA driver can run the engine. A driver that was fine is remembered; one that was not is looked at again each time, as a person who has just updated it presses the button
/// again. `fresh` looks again whatever was found.
pub fn check_driver(fresh: bool) -> Driver {
    let mut remembered = DRIVER_FINE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let (false, Some(found)) = (fresh, *remembered) {
        return found;
    }
    let found = classify_driver(driver_cuda_version());
    *remembered = matches!(found, Driver::Fine(_)).then_some(found);
    found
}

/// The words for a driver that cannot run the engine, now; `None` when it can. For another thread: loading the driver's library takes a moment.
pub fn driver_problem(fresh: bool) -> Option<String> {
    check_driver(fresh).problem()
}

/// Whether a line is Straydog's own report of crashing on a null pointer: what an engine that cannot get a CUDA device count from a missing or old driver ends with
/// (`Straydog crashed: access violation (0xC0000005) reading 0x0 at straydog.exe+0xD5FC81, called from ...`).
pub fn is_null_read_crash(line: &str) -> bool {
    line.contains("Straydog crashed: access violation") && line.contains("reading 0x0 at ")
}

/// Keeps a line in the engine's log, under this app's name: what was shown in other words is still there for whoever reads the log.
pub fn keep_in_log(folder: &Path, line: &str) {
    use std::io::Write;
    if let Ok(mut log) = std::fs::OpenOptions::new().create(true).append(true).open(log_path(folder)) {
        let _ = writeln!(log, "[Dogmind] {line}");
    }
}

/// The driver's words in place of a null-read crash line, when the driver was found not to be able to run the engine; the line itself otherwise.
pub fn crash_in_driver_words(line: &str, driver: Driver) -> String {
    match driver.problem().filter(|_| is_null_read_crash(line)) {
        Some(words) => words,
        None => line.to_string(),
    }
}

/// What `straydog setup --list` says of this PC and of the bundles this app offers, the recommended first: `None` when it is not that JSON
/// (an older `straydog.exe`).
pub fn parse_list(json: &str, driver_here: bool) -> Option<Catalog> {
    let value: Value = serde_json::from_str(json.trim()).ok()?;
    let word = |item: &Value, name: &str| item.get(name).and_then(Value::as_str).unwrap_or("").to_string();
    let bundles = value.get("bundles")?.as_array()?;
    let mut entries = Vec::new();
    // Those short of graphics memory as this PC is now: after the rest, greyed and not recommended, and there to choose for whoever wants to
    // try (with what else holds the card closed, it may start).
    let mut short_entries = Vec::new();
    let mut shortest: Option<(f64, String, String)> = None;
    for bundle in bundles {
        let (model, provider, quant) = (word(bundle, "model"), word(bundle, "provider"), word(bundle, "quant"));
        // (a bundle with no provider is an older Straydog's: it has no name here)
        // (every bundle the list has is offered: which come first, and which is recommended, is Straydog's to say)
        if quant.is_empty() || provider.is_empty() {
            continue;
        }
        let runs = bundle.get("runs").and_then(Value::as_bool).unwrap_or(false);
        let short = if runs { None } else { memory_short(&word(bundle, "note")) };
        if let Some((needs, has)) = &short {
            let amount = needs.split(' ').next().and_then(|number| number.parse().ok()).unwrap_or(f64::MAX);
            if shortest.as_ref().is_none_or(|(least, ..)| amount < *least) {
                shortest = Some((amount, needs.clone(), has.clone()));
            }
        }
        // (one that needs a GPU this PC has not, or a newer one, is not offered at all)
        if !runs && short.is_none() {
            continue;
        }
        let download = bundle.get("download_bytes").and_then(Value::as_u64).unwrap_or(0);
        let disk_bytes = bundle.get("disk_bytes").and_then(Value::as_u64);
        let recommended = runs && bundle.get("recommended").and_then(Value::as_bool).unwrap_or(false);
        let size = match disk_bytes {
            Some(disk) => tf("{0} to download, {1} on the drive", &[&gb(download), &gb(disk)]),
            None => tf("{0} to download", &[&gb(download)]),
        };
        let how = match &short {
            Some((needs, has)) => tf("Not recommended: it needs {0} of graphics memory free, and this PC has {1} for it", &[needs, has]),
            None => how_it_runs(&word(bundle, "fit")).to_string(),
        };
        let extra = |name: &str| bundle.get("extras").and_then(Value::as_array).into_iter().flatten().find(|extra| word(extra, "name") == name).and_then(|extra| extra.get("download_bytes")).and_then(Value::as_u64);
        let named = Bundle::new(&model, &provider, &quant);
        let dflash_bytes = extra("dflash2").or_else(|| extra("dflash"));
        let dflash_bundled = crate::drafter::model_has_bundled_dflash(Some(&model)) && dflash_bytes.is_some();
        let entry = CatalogEntry {
            download_bytes: Some(download),
            vision_bytes: extra("vision"),
            drafter_bytes: extra("mtp"),
            dflash_bytes,
            dflash: dflash_bundled,
            dflash_bundled,
            mtp_in_model: bundle.get("mtp_in_model").and_then(Value::as_bool).unwrap_or(false),
            dspark_bytes: extra("dspark"),
            name: named.name(),
            licence: licence_in(bundle),
            origin: origin(&word(bundle, "creator"), &provider),
            detail: if short.is_some() {
                format!("{how}  ·  {size}")
            } else {
                format!("{}{size}{}{how}", if recommended { t("Recommended for this PC  ·  ") } else { "" }, if how.is_empty() { "" } else { "  ·  " })
            },
            bundle: Some(named),
            context: bundle.get("context").and_then(Value::as_u64),
            context_max: bundle.get("context_max").and_then(Value::as_u64),
            disk_bytes,
            runs,
        };
        if !runs {
            short_entries.push(entry);
        } else if recommended {
            entries.insert(0, entry);
        } else {
            entries.push(entry);
        }
    }
    let runnable = !entries.is_empty();
    // Unsloth's bundles first, the ones supported first; in each part, the recommended first and then the list's order (a stable sort)
    let unsloth_last = |entry: &CatalogEntry| !entry.bundle.as_ref().is_some_and(|bundle| bundle.provider.as_deref() == Some(UNSLOTH));
    entries.sort_by_key(unsloth_last);
    short_entries.sort_by_key(unsloth_last);
    entries.extend(short_entries);
    let machine = value.get("machine");
    let gpu_values = machine.and_then(|machine| machine.get("gpus")).and_then(Value::as_array);
    let gpu_vram_bytes = gpu_values.into_iter().flatten().filter_map(|gpu| gpu.get("total_bytes").and_then(Value::as_u64)).filter(|&bytes| bytes > 0).min();
    let gpus: Vec<String> = gpu_values.into_iter().flatten().map(|gpu| {
        format!("{} ({})", word(gpu, "name"), memory_gb(gpu.get("total_bytes").and_then(Value::as_u64).unwrap_or(0)))
    }).collect();
    let ram = machine.and_then(|machine| machine.get("ram_bytes")).and_then(Value::as_u64).unwrap_or(0);
    // (what is free now, when Straydog says: what other programs hold decides whether a model's experts stay in memory)
    let free_ram = machine.and_then(|machine| machine.get("free_ram_bytes")).and_then(Value::as_u64);
    let mut parts = gpus.clone();
    if ram > 0 {
        parts.push(match free_ram {
            Some(free) => tf("{0} of memory, {1} free now", &[&memory_gb(ram), &memory_gb(free)]),
            None => tf("{0} of memory", &[&memory_gb(ram)]),
        });
    }
    // (said whether or not the list has some that are short: they are there to try, and not what this PC runs)
    let refusal = if runnable {
        None
    } else if gpus.is_empty() {
        let said = machine.map_or(String::new(), |machine| word(machine, "gpu_error"));
        Some(if said.contains(NO_CODE) { Refusal::OldCard } else if driver_here { Refusal::Driver(if said.is_empty() { t("it finds no GPU").to_string() } else { said }) } else { Refusal::NoNvidia })
    } else {
        shortest.map(|(_, needs, has)| Refusal::TooLittleMemory { needs, has })
    };
    Some(Catalog { entries, machine: parts.join("  ·  "), gpu_vram_bytes, refusal })
}

/// What `straydog --version` says.
pub fn version(straydog: &Path) -> Option<String> {
    let mut command = Command::new(straydog);
    command.arg("--version").stdin(Stdio::null());
    hidden(&mut command);
    let output = command.output().ok()?;
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string()).filter(|text| !text.is_empty())
}

/// Windows ended a program before its first line: what that was, by the status it gave.
pub fn why_it_did_not_begin(code: Option<i32>) -> Option<String> {
    match code? as u32 {
        // STATUS_DLL_NOT_FOUND, and its library's entry point or image being wrong.
        0xC000_0135 => Some(t("A library Straydog needs is missing from its folder (cublas64_13.dll, cublasLt64_13.dll). Extract the whole zip again, and keep its files together.").to_string()),
        0xC000_0139 | 0xC000_007B | 0xC000_0142 => Some(t("A library beside Straydog is damaged or from another version. Extract the whole zip again, over the old folder.").to_string()),
        0xC000_0022 => Some(t("Windows refused to run straydog.exe (access denied). An antivirus or a policy on this PC may be blocking it.").to_string()),
        _ => None,
    }
}

/// Why a program could not be started at all, for a person: the ones Windows gives when something on the PC stands in the way.
pub fn start_failure(program: &Path, error: &std::io::Error) -> String {
    match error.raw_os_error() {
        // ERROR_VIRUS_INFECTED, ERROR_VIRUS_DELETED, ERROR_ACCESS_DISABLED_BY_POLICY, ERROR_SYSTEM_INTEGRITY_POLICY_VIOLATION, ERROR_ACCESS_DENIED
        Some(225 | 226 | 1260 | 4551 | 5) => tf("Windows refused to run {0}. Smart App Control, an antivirus or a policy on this PC may be blocking it: this app is not signed yet.", &[&program.display()]),
        _ => format!("{}: {error}", program.display()),
    }
}

/// Whether this program runs from a temporary folder: Explorer's way of running what is inside a zip, with nothing beside it.
fn started_inside_a_zip() -> bool {
    let exe = std::env::current_exe().ok().map(|exe| exe.display().to_string().to_lowercase());
    let temporary = std::env::var_os("TEMP").map(|folder| folder.to_string_lossy().to_lowercase());
    matches!((exe, temporary), (Some(exe), Some(temporary)) if !temporary.is_empty() && exe.starts_with(&temporary))
}

/// `straydog.exe` was not found: why that may be and what to do.
pub fn not_found_words() -> &'static str {
    if started_inside_a_zip() {
        t("This program was started from inside its zip file. Extract the whole zip to a folder, and start it there.")
    } else {
        t("straydog.exe was not found beside this app. Keep all the files of the zip together, or choose another way.")
    }
}

/// The same in a line of a list.
/// Whether the engine is fetched when "Straydog on this PC" is asked for ([`crate::engine_updates::fetch_first`]): none is found, the app was not
/// started from inside its zip, and the person named no program of their own. An app that comes without one has none until then.
pub fn fetches_engine(settings: &Settings) -> bool {
    find(settings).is_none() && !started_inside_a_zip() && settings.straydog.is_none()
}

pub fn not_found_short() -> &'static str {
    if started_inside_a_zip() { t("Started from inside the zip: extract it first") } else { t("straydog.exe is not beside this app") }
}

/// What `setup --list --held` is told of the memory this app's engine holds ([`Client::gpus_held`]): GiB a GPU, in the order of the
/// GPUs' numbers up to the last it uses, 0 for one it does not; None when it holds none. Setup counts that memory as free, as it is once
/// the engine stops for another model, and the list shown while a conversation runs does not call every model too big for the card.
pub fn held_argument(held: &[(usize, u64)]) -> Option<String> {
    let last = held.iter().filter(|(_, bytes)| *bytes > 0).map(|(device, _)| *device).max()?;
    let mut each = vec![0u64; last + 1];
    for &(device, bytes) in held.iter().filter(|(device, _)| *device <= last) {
        each[device] += bytes;
    }
    let gib = |bytes: u64| if bytes == 0 { "0".to_string() } else { format!("{:.2}", bytes as f64 / (1u64 << 30) as f64) };
    Some(each.into_iter().map(gib).collect::<Vec<_>>().join(","))
}

/// [`held_argument`] for this app's own engine on `port`, asked now: None with no engine, or one that does not say (still loading, or older).
pub fn held_by_engine(port: Option<u16>) -> Option<String> {
    held_argument(&client(port?).gpus_held().ok()?)
}

/// What Straydog can run here, `held` ([`held_argument`]) counted as free where this Straydog takes it. For another thread: it looks at
/// the GPU, which takes a moment.
pub fn load_catalog(straydog: &Path, held: Option<&str>) -> Result<Catalog, String> {
    let run = |args: &[&str]| {
        let mut command = Command::new(straydog);
        command.args(args).stdin(Stdio::null());
        hidden(&mut command);
        command.output().map_err(|error| start_failure(straydog, &error))
    };
    let mut list = vec!["setup", "--list"];
    if let Some(held) = held.filter(|_| setup_takes(straydog, "--held")) {
        list.extend(["--held", held]);
    }
    let listed = run(&list)?;
    if let Some(why) = why_it_did_not_begin(listed.status.code()) {
        return Err(why);
    }
    if listed.status.success() {
        if let Some(mut catalog) = parse_list(&String::from_utf8_lossy(&listed.stdout), nvidia_driver_is_here()) {
            if !catalog.entries.is_empty() || catalog.refusal.is_some() {
                if has_fetch_dflash(straydog) {
                    offer_dflash2(&mut catalog);
                }
                return Ok(catalog);
            }
        }
    }
    let help = run(&["fetch", "--help"])?;
    Ok(Catalog { entries: parse_catalog(&String::from_utf8_lossy(&help.stdout)), ..Catalog::default() })
}

/// The catalog of a Straydog that fetches DFlash2: it is the drafter of Qwen3.8 / Qwen4 bundles that have one (or any bundle advertising `dflash` / `dflash2` in extras),
/// and of Straydog's own choice. Another model's bundles are as the list has them.
pub fn offer_dflash2(catalog: &mut Catalog) {
    for entry in &mut catalog.entries {
        let made_for_it = match &entry.bundle {
            None => true,
            Some(bundle) => entry.dflash_bytes.is_some() || (bundle.has_dflash2() && (entry.drafter_bytes.is_some() || entry.mtp_in_model)),
        };
        entry.dflash |= made_for_it;
    }
}

/// The engine's settings file, this app's own: a `straydog` server the person runs keeps its own.
pub fn config_path(folder: &Path) -> PathBuf {
    folder.join("engine.toml")
}

pub fn log_path(folder: &Path) -> PathBuf {
    folder.join("engine.log")
}

pub fn is_set_up(folder: &Path) -> bool {
    config_path(folder).is_file()
}

/// Valid `--expert-keep` range `(min, max)` for models that support routed-expert pruning in Straydog `0.1.35`.
/// Values equal to `max` keep all experts (equivalent to omitting the flag); unsupported models return `None`.
pub fn expert_keep_bounds(model: Option<&str>) -> Option<(u32, u32)> {
    match model {
        Some(QWEN) => Some((256, 512)),
        Some("DeepSeek-V4.1-Flash-1214") => Some((256, 384)),
        _ => None,
    }
}

/// UI presets for `--expert-keep` (excluding the default "All"), ordered from most conservative to most aggressive.
pub fn expert_keep_presets(model: Option<&str>) -> &'static [u32] {
    match model {
        Some(QWEN) => &[480, 320, 256],
        Some("DeepSeek-V4.1-Flash-1214") => &[320, 256],
        _ => &[],
    }
}

/// Validates `keep` against `model`'s supported `--expert-keep` bounds; returns `None` when unset, unsupported, out of range, or equal to full expert count.
pub fn effective_expert_keep(keep: Option<u32>, model: Option<&str>) -> Option<u32> {
    let n = keep?;
    let (min, max) = expert_keep_bounds(model)?;
    (n >= min && n < max).then_some(n)
}

/// Normalizes a `--parallel` setting (`"auto"` or integer `1..=16`); returns `None` for empty/invalid input so Straydog uses its default (`auto`).
pub fn valid_parallel(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("auto") {
        return Some("auto".to_string());
    }
    let parsed: u32 = trimmed.parse().ok()?;
    (1..=16).contains(&parsed).then(|| parsed.to_string())
}

/// Reads the installed model's canonical name from `engine.toml` in `folder`, if set up.
pub fn installed_model_name(folder: &Path) -> Option<String> {
    let text = std::fs::read_to_string(config_path(folder)).ok()?;
    crate::vision::installed(&text)?.bundle.model
}

/// Whether `straydog` supports `--expert-keep` for `model`.
/// DeepSeek-V4.1-Flash-1214 gained `--expert-keep` in 0.1.34; Qwen3.8-Flash-Next gained it in 0.1.35 alongside `--parallel`,
/// so probing `--parallel` prevents passing `--expert-keep` for Qwen3.8 to an older 0.1.34 `straydog.exe` that would refuse to start.
pub fn server_supports_expert_keep(straydog: &Path, model: Option<&str>) -> bool {
    if !server_takes(straydog, "--expert-keep") {
        return false;
    }
    match model {
        Some("DeepSeek-V4.1-Flash-1214") => true,
        Some(QWEN) => server_takes(straydog, "--parallel"),
        _ => false,
    }
}

/// Filters `settings` to the CLI flags supported by `straydog` and the model installed in `folder`.
pub fn resolved_settings_for(straydog: &Path, settings: &Settings, folder: &Path) -> Settings {
    let installed_model = installed_model_name(folder);
    let mut expert_keep = std::collections::BTreeMap::new();
    if let (Some(model), true) = (installed_model.as_deref(), server_supports_expert_keep(straydog, installed_model.as_deref())) {
        if let Some(keep) = effective_expert_keep(settings.expert_keep_for(Some(model)), Some(model)) {
            expert_keep.insert(model.to_string(), keep);
        }
    }
    Settings {
        keep_conversation: settings.keep_conversation && server_takes(straydog, "--keep-conversation"),
        speed_first: settings.speed_first && server_takes(straydog, "--expert-floor"),
        qwen4_ja_lora: settings.qwen4_ja_lora
            && crate::lora::supports_ja_lora(installed_model.as_deref())
            && server_takes(straydog, "--lora"),
        expert_keep,
        parallel: valid_parallel(settings.parallel.as_deref())
            .filter(|_| server_takes(straydog, "--parallel")),
        no_prefix_cache: settings.no_prefix_cache && server_takes(straydog, "--no-prefix-cache"),
        gpu: settings.gpu.clone().filter(|_| server_takes(straydog, "--gpu")),
        split_mode: settings.split_mode.clone().filter(|_| server_takes(straydog, "--split-mode")),
        ..settings.clone()
    }
}

pub fn engine_arguments(settings: &Settings, folder: &Path) -> Vec<String> {
    let mut args: Vec<String> = vec!["--config".into(), config_path(folder).display().to_string(),
        "--host".into(), "127.0.0.1".into(), "--port".into(), settings.port.to_string(), "--log-file".into(), log_path(folder).display().to_string()];
    if let Some(gpu) = settings.gpu.as_deref().map(str::trim).filter(|g| !g.is_empty()) {
        args.extend(["--gpu".to_string(), gpu.to_string()]);
    }
    if let Some(per_gpu) = settings.vram_per_gpu.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        args.extend(["--vram".to_string(), per_gpu.to_string()]);
    } else if let Some(vram) = settings.vram {
        args.extend(["--vram".to_string(), vram.to_string()]);
    }
    if let Some(split) = settings.split_mode.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        args.extend(["--split-mode".to_string(), split.to_string()]);
    }
    if let Some(context) = settings.context {
        args.extend(["--ctx-size".to_string(), context.to_string()]);
    }
    if settings.speed_first {
        args.extend(["--expert-floor".to_string(), SPEED_FIRST_FLOOR.to_string()]);
    }
    if settings.qwen4_ja_lora {
        if let Some(installed) = std::fs::read_to_string(config_path(folder)).ok().and_then(|c| crate::vision::installed(&c)) {
            if let Some(lora_path) = crate::lora::find_ja(&installed) {
                args.extend(["--lora".to_string(), lora_path.display().to_string()]);
            }
        }
    }
    let installed_model = installed_model_name(folder);
    if let Some(keep) = effective_expert_keep(settings.expert_keep_for(installed_model.as_deref()), installed_model.as_deref()) {
        args.extend(["--expert-keep".to_string(), keep.to_string()]);
    }
    if let Some(parallel) = valid_parallel(settings.parallel.as_deref()) {
        args.extend(["--parallel".to_string(), parallel]);
    }
    if settings.no_prefix_cache {
        args.push("--no-prefix-cache".to_string());
    }
    if settings.keep_conversation {
        // (the engine keeps the conversation's state when it stops on purpose, and this app stops it by a line on the pipe only it holds: `Engine::stop`)
        args.extend(["--keep-conversation".to_string(), "--stop-on-stdin".to_string()]);
    }
    args
}

/// The expert floor speed first starts the engine with: Straydog's measure (Qwen3.8, a partially resident model) put the loss at 0.04 about
/// that of a smaller engram table (mean KL 0.0020), and found it five times as large at 0.06.
const SPEED_FIRST_FLOOR: &str = "0.04";

/// For a model that is there and has no vision file: setup does not fetch again what it has, and checks it. The drafter stays as the settings have it, for setup rewrites them; a DeepSeek drafter that is not there is not wanted here.
/// Setup keeps MTP's when asked to, and knows nothing of DFlash2's: that one is left out of setup's own rewrite (`--no-mtp`, which fetches nothing), and put back after it (`drafter::keep`).
pub fn vision_arguments(installed: &crate::vision::Installed, config: &Path) -> Vec<String> {
    let model = installed.bundle.model.as_deref();
    let drafter = installed.drafter_kind().filter(|kind| {
        *kind == DrafterKind::Mtp || (*kind == DrafterKind::Dflash2 && crate::drafter::model_has_bundled_dflash(model))
    });
    let mut args = setup_arguments(Some(&installed.bundle), &installed.model, config, drafter, true);
    // (the model is there: without this its shards are all read again, for one small file)
    if !args.iter().any(|arg| arg == "--no-dspark") {
        args.push("--no-dspark".into());
    }
    args.push("--vision-only".into());
    args
}

/// What this Straydog prints for `args` (its help), asked once for each program, by its path, time and size: each start of the engine asked it again, 120 to
/// 320 ms each (1.5 s the first time, its cuBLAS loading). Runs outside the cache mutex and only caches successful non-empty outputs.
fn help_of(straydog: &Path, args: &[&str]) -> Option<String> {
    type Kept = Vec<(PathBuf, Vec<String>, std::time::SystemTime, u64, String)>;
    static KEPT: std::sync::Mutex<Kept> = std::sync::Mutex::new(Vec::new());
    let found = std::fs::metadata(straydog).ok()?;
    let (modified, size) = (found.modified().ok()?, found.len());
    let asked: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    {
        let kept = KEPT.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((_, _, _, _, said)) = kept.iter().find(|(at, with, when, length, _)| at == straydog && *with == asked && *when == modified && *length == size) {
            return Some(said.clone());
        }
    }
    let mut command = Command::new(straydog);
    command.args(args).stdin(Stdio::null());
    hidden(&mut command);
    let output = command.output().ok()?;
    let said = String::from_utf8_lossy(&output.stdout).into_owned();
    if output.status.success() && !said.is_empty() {
        let mut kept = KEPT.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        kept.retain(|(at, with, _, _, _)| !(at == straydog && *with == asked));
        kept.push((straydog.to_path_buf(), asked, modified, size, said.clone()));
    }
    Some(said)
}

/// Whether this Straydog's setup takes `--force`: a bundle it finds too big for this PC, set up because the person chose it.
pub fn setup_can_force(straydog: &Path) -> bool {
    help_of(straydog, &["setup", "--help"]).is_some_and(|help| help.contains("--force"))
}

/// Whether this Straydog's setup takes `option`, by the words of its help: `--mtp` is newer than the `straydog.exe` of 0.1.6, and an option setup does not know is refused.
pub fn setup_takes(straydog: &Path, option: &str) -> bool {
    help_of(straydog, &["setup", "--help"]).is_some_and(|help| help_has(&help, option))
}

/// Whether this Straydog's server takes `option`, by the words of its help: `--keep-conversation` is newer than the `straydog.exe` of 0.1.7, and an option the server does not
/// know ends it before it starts.
pub fn server_takes(straydog: &Path, option: &str) -> bool {
    help_of(straydog, &["--help"]).is_some_and(|help| help_has(&help, option))
}

/// Whether this Straydog fetches DFlash2 alone (`straydog fetch-dflash`), by the commands its help lists: one older than DFlash2 fetches MTP's alone, and no other.
pub fn has_fetch_dflash(straydog: &Path) -> bool {
    help_of(straydog, &["--help"]).is_some_and(|help| help_has(&help, "fetch-dflash"))
}

/// Whether a help text lists `option` as an option of its own, at the start of a line (after a short form, if it has one): `--no-mtp` is not `--mtp`, and a sentence that names it is not its line.
fn help_has(help: &str, option: &str) -> bool {
    help.lines().any(|line| line.split_whitespace().take(2).any(|word| word.trim_end_matches(',') == option))
}

/// The arguments of a setup or drafter fetch as this Straydog takes them. `--dflash` stays for one whose setup lists it; one that fetches DFlash2 alone sets the model up with no drafter (`--no-mtp`), and
/// DFlash2 is fetched after it (`dflash_after_setup`); one older than DFlash2 is asked for MTP's, as it was before. `--mtp` and `--vision-only` are stripped for older versions that do not know them,
/// and `--vision-only` gets `--force` when supported so an already-installed model can add vision even under tight transient VRAM.
pub fn for_this_straydog(straydog: &Path, args: Vec<String>) -> Vec<String> {
    if args.first().is_some_and(|first| first == "fetch-dflash") {
        if args.iter().any(|arg| arg == "--model-name") && !help_of(straydog, &["fetch-dflash", "--help"]).is_some_and(|help| help_has(&help, "--model-name")) {
            let mut filtered = Vec::with_capacity(args.len());
            let mut iter = args.into_iter();
            while let Some(arg) = iter.next() {
                if arg == "--model-name" {
                    let _ = iter.next();
                    continue;
                }
                filtered.push(arg);
            }
            return filtered;
        }
        return args;
    }
    if !args.first().is_some_and(|first| first == "setup") {
        return args;
    }
    let mut args = args;
    if args.iter().any(|arg| arg == "--dflash") && !setup_takes(straydog, "--dflash") {
        let instead = if has_fetch_dflash(straydog) { "--no-mtp" } else { "--mtp" };
        args = args.into_iter().map(|arg| if arg == "--dflash" { instead.to_string() } else { arg }).collect();
    }
    if args.iter().any(|arg| arg == "--no-dflash") && !setup_takes(straydog, "--no-dflash") {
        args.retain(|arg| arg != "--no-dflash");
    }
    if args.iter().any(|arg| arg == "--no-dspark") && !setup_takes(straydog, "--no-dspark") {
        args.retain(|arg| arg != "--no-dspark");
    }
    if args.iter().any(|arg| arg == "--mtp") && !setup_takes(straydog, "--mtp") {
        args.retain(|arg| arg != "--mtp");
    }
    if args.iter().any(|arg| arg == "--vision-only") {
        if !setup_takes(straydog, "--vision-only") {
            args.retain(|arg| arg != "--vision-only");
        } else if !args.iter().any(|arg| arg == "--force") && setup_can_force(straydog) {
            args.push("--force".to_string());
        }
    }
    args
}

/// Whether DFlash2 is fetched after this setup, by `straydog fetch-dflash`: it was asked for (`--dflash`), and this Straydog fetches it alone but its setup does not get it
/// (`for_this_straydog`). The arguments are those asked for, before `for_this_straydog`.
pub fn dflash_after_setup(straydog: &Path, args: &[String]) -> bool {
    args.first().is_some_and(|first| first == "setup") && args.iter().any(|arg| arg == "--dflash") && !setup_takes(straydog, "--dflash") && has_fetch_dflash(straydog)
}

/// `bundle` names the bundle by all three labels, or only those it has (settings an older setup wrote); `None` leaves the choice to Straydog. With `drafter` that drafter is asked for
/// whatever the graphics memory (setup's own rule would leave it out on a small card, and the person has said they want it), and without, left out. DFlash2 is `--dflash`, which
/// `for_this_straydog` makes what this Straydog takes.
pub fn setup_arguments(bundle: Option<&Bundle>, folder: &Path, config: &Path, drafter: Option<DrafterKind>, vision: bool) -> Vec<String> {
    let mut args: Vec<String> = vec!["setup".into(), "--yes".into(), "--dir".into(), folder.display().to_string(), "--config".into(), config.display().to_string()];
    if let Some(bundle) = bundle {
        args.extend(bundle.arguments());
    }
    let model = bundle.and_then(|b| b.model.as_deref());
    if crate::drafter::model_has_bundled_dflash(model) {
        // Muse-Glimmer-1.5-30B ships a prebuilt DFlash2 GGUF on by default (no MTP); opt out via `--no-dflash`.
        if drafter != Some(DrafterKind::Dflash2) {
            args.push("--no-dflash".into());
        }
    } else {
        args.push(match drafter {
            Some(DrafterKind::Mtp) => "--mtp",
            Some(DrafterKind::Dflash2) => "--dflash",
            Some(DrafterKind::Dspark) | None => "--no-mtp",
        }.into());
        // When Straydog chooses the bundle itself (`bundle = None`) and the user opted out of drafters,
        // pass `--no-dflash` and `--no-dspark` too so neither Muse-Glimmer's DFlash2 nor DeepSeek's DSpark is downloaded
        // (`for_this_straydog` strips unsupported flags on older builds).
        if bundle.is_none() && drafter.is_none() {
            args.push("--no-dflash".into());
            args.push("--no-dspark".into());
        }
    }
    // (DSpark, which setup gets for its models unless told not to: left out where it is not the drafter chosen)
    if drafter != Some(DrafterKind::Dspark) && crate::drafter::model_has_dspark(model) {
        args.push("--no-dspark".into());
    }
    if !vision {
        args.push("--no-vision".into());
    }
    args
}

/// Ends with this app, whichever way it ends, with everything it started.
struct Job(windows_sys::Win32::Foundation::HANDLE);

// A handle is valid on any thread.
unsafe impl Send for Job {}

impl Job {
    fn holding(child: &Child) -> Result<Job, String> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::*;
        // SAFETY: the structure is as long as the call is told, and the handles are live.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err("no Job Object".into());
            }
            // (held at once, so that every way out below closes it)
            let held = Job(job);
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(job, JobObjectExtendedLimitInformation, std::ptr::addr_of!(limits).cast(), std::mem::size_of_val(&limits) as u32) == 0 {
                return Err(format!("the job's limit could not be set: {}", std::io::Error::last_os_error()));
            }
            if AssignProcessToJobObject(job, child.as_raw_handle() as _) == 0 {
                return Err(format!("the process could not be put in the job: {}", std::io::Error::last_os_error()));
            }
            Ok(held)
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: the handle is this value's; closing it ends what is in the job.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

/// What an engine wrote to its error stream: its last lines, and whether the stream has ended.
#[derive(Default)]
struct Heard {
    lines: std::collections::VecDeque<String>,
    /// Read to its end: every process that held it has ended.
    at_end: bool,
}

type Said = std::sync::Arc<std::sync::Mutex<Heard>>;

/// How long the last lines of an engine that has ended are waited for, when its stream has not ended with it (a worker of its may hold it a moment longer).
const LAST_WORDS: Duration = Duration::from_secs(2);

/// How many of those lines are kept: a panic is three lines, and what an engine says after it is little.
const LINES_KEPT: usize = 20;

/// Reads an engine's error stream, all the time and to its end: a pipe nobody reads fills up, and the engine, its worker with it, then stops at its next line. Keeps the last lines.
fn listen(stderr: std::process::ChildStderr) -> Said {
    let said = Said::default();
    let kept = said.clone();
    std::thread::spawn(move || {
        use std::io::BufRead;
        let mut reader = std::io::BufReader::new(stderr);
        let mut line = Vec::new();
        while matches!(reader.read_until(b'\n', &mut line), Ok(count) if count > 0) {
            let text = String::from_utf8_lossy(&line);
            if !text.trim().is_empty() {
                let mut heard = kept.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                heard.lines.push_back(text.trim_end().to_string());
                while heard.lines.len() > LINES_KEPT {
                    heard.lines.pop_front();
                }
            }
            line.clear();
        }
        kept.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).at_end = true;
    });
    said
}

/// Why an engine that ended did, from the last lines it wrote. A panic is its place and its message: Rust writes `thread 'main' (4412) panicked at src\main.rs:3:5:` and then the message (older
/// Rust, `thread 'main' panicked at ...:` and the message, and older still, the message on that line), and after them `note: run with `RUST_BACKTRACE=1` ...`, which says nothing of what went
/// wrong and was all that was shown. Anything else is the last line, as an error that `main` returns is written in one; the note is not taken for that either.
fn why_it_said(lines: &[String]) -> Option<String> {
    if let Some(at) = lines.iter().rposition(|line| line.trim_start().starts_with("thread '") && line.contains(" panicked at ")) {
        let message = lines[at + 1..].iter().map(|line| line.trim()).take_while(|line| !is_backtrace_note(line) && !line.starts_with("stack backtrace")).take(3);
        return Some(std::iter::once(lines[at].trim()).chain(message).collect::<Vec<_>>().join(" "));
    }
    lines.iter().rev().map(|line| line.trim()).find(|line| !line.is_empty() && !is_backtrace_note(line)).map(str::to_string)
}

fn is_backtrace_note(line: &str) -> bool {
    line.starts_with("note: run with `RUST_BACKTRACE")
}

pub struct Engine {
    /// None once it has been handed to the thread that ends it (`Drop`).
    child: Option<Child>,
    _job: Option<Job>,
    /// The pipe to its standard input, when it was started to keep the conversation (`--stop-on-stdin`): a line `stop` on it ends the engine, once it
    /// has kept the state. No one else holds it.
    stop: Option<ChildStdin>,
    /// How long it is given to end after it was asked to stop.
    stop_limit: Duration,
    /// Why it is not held by a job, when it is not: it then does not end with this app if the app is killed, and the trajectory says so.
    pub not_held: Option<String>,
    /// The last lines it wrote to its error stream (see `listen`).
    said: Said,
    /// How it ended, and when that was seen: why is said once its last lines have been read.
    exited: Option<(std::process::ExitStatus, std::time::Instant)>,
    /// Where it listens: not always the port asked for.
    pub port: u16,
}

/// Rotates `engine.log` to `engine.log.old` when it exceeds 10 MiB so unbounded logs never fill disk.
fn rotate_log_if_large(folder: &Path) {
    const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;
    let path = log_path(folder);
    if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > MAX_LOG_BYTES) {
        let old = folder.join("engine.log.old");
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(&path, &old);
    }
}

impl Engine {
    pub fn start(straydog: &Path, settings: &Settings, folder: &Path) -> Result<Engine, String> {
        std::fs::create_dir_all(folder).map_err(|error| format!("{}: {error}", folder.display()))?;
        rotate_log_if_large(folder);
        // (a Straydog that does not know an option, or an installed model that does not support it, starts without it)
        let settings = &resolved_settings_for(straydog, settings, folder);
        let mut command = Command::new(straydog);
        command.args(engine_arguments(settings, folder)).stdin(if settings.keep_conversation { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::null()).stderr(Stdio::piped());
        hidden(&mut command);
        let mut child = command.spawn().map_err(|error| start_failure(straydog, &error))?;
        let (job, not_held) = match Job::holding(&child) {
            Ok(job) => (Some(job), None),
            Err(why) => (None, Some(why)),
        };
        let said = child.stderr.take().map_or_else(Said::default, listen);
        let stop = child.stdin.take();
        Ok(Engine { child: Some(child), _job: job, stop, stop_limit: ENGINE_STOP, not_held, said, exited: None, port: settings.port })
    }

    /// Its process number: an installer that is to replace its files waits for it to end.
    pub fn id(&self) -> u32 {
        self.child.as_ref().map_or(0, Child::id)
    }

    /// Whether it is stopped by asking, to keep the conversation's state: the window waits for it when Windows is ending the session.
    pub fn stops_gracefully(&self) -> bool {
        self.stop.is_some()
    }

    /// Why it ended, once it has and its last lines have been read: until its error stream has been read to its end (or for [`LAST_WORDS`], if a process of its
    /// holds it longer), None. It is asked on a timer, and its last words come after its end on the thread that reads them: a tenth of a second's wait, the
    /// window's, was not always enough for them, and the reason then said nothing of what had happened.
    pub fn ended(&mut self) -> Option<String> {
        if self.exited.is_none() {
            let status = self.child.as_mut()?.try_wait().ok()??;
            self.exited = Some((status, std::time::Instant::now()));
        }
        let (status, seen) = self.exited?;
        let heard = self.said.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !heard.at_end && seen.elapsed() < LAST_WORDS {
            return None;
        }
        let lines: Vec<String> = heard.lines.iter().cloned().collect();
        drop(heard);
        Some(why_it_did_not_begin(status.code()).or_else(|| why_it_said(&lines)).unwrap_or_else(|| format!("the engine ended ({status})")))
    }
}

impl Drop for Engine {
    /// An engine that is not to keep the conversation is killed, and has ended when this returns. One that is (`stop`) is asked to stop, and given
    /// [`ENGINE_STOP`] to end by itself, on a thread of its own, killed after that: a window that changes the engine's settings goes on meanwhile,
    /// and a start of the next engine waits for this one as it waits for any (`wait_for_others`). The end of the app, and what needs the engine gone
    /// (its files, the card), wait for it: [`wait_for_endings`].
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else { return };
        let job = self._job.take();
        let Some(stop) = self.stop.take() else {
            let _ = child.kill();
            let _ = child.wait();
            drop(job);
            return;
        };
        let limit = self.stop_limit;
        let counted = Ending::begin();
        // (if the thread cannot be made, the closure is dropped unrun: the job it held ends the engine, and the count goes down with it)
        let _ = std::thread::Builder::new().name("engine-stop".into()).spawn(move || {
            // (counted down last, after the end and the job, a panic too: whoever waits sees the engine gone. Moved into locals declared after it, the
            // child and the job are dropped before it when a panic unwinds; left as the closure's captures, they would be dropped after its locals.)
            let _counted = counted;
            let mut child = child;
            let job = job;
            end_gracefully(&mut child, stop, limit);
            let _ = child.wait();
            drop(child);
            // (the job is let go once it has ended: until then, an app that is killed takes the engine with it)
            drop(job);
        });
    }
}

/// One engine asked to stop whose end has not been seen yet, counted in [`ENDING`] from `begin` until this is dropped.
struct Ending;

impl Ending {
    fn begin() -> Ending {
        *ENDING.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) += 1;
        Ending
    }
}

impl Drop for Ending {
    fn drop(&mut self) {
        let (count, changed) = &ENDING;
        let mut left = count.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *left -= 1;
        changed.notify_all();
    }
}

/// How long an engine that was asked to stop is given to end by itself, with the state of the conversation kept: the server seals and writes a
/// state of tens of thousands of tokens in seconds, and the worker hands back its memory and the card. Past this it is killed, as every engine is
/// when the app is not to keep the conversation.
pub const ENGINE_STOP: Duration = Duration::from_secs(20);

/// How many engines asked to stop have not ended yet (each is waited for on a thread of its own), and the signal that the count went down. A count, and
/// not the threads to join: two that wait at once (a vision switch and a setup started after it) both wait for every one of them, where taking the threads
/// let the second go at once, with the engine still holding its files and the card.
static ENDING: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

/// Wait until every engine that was asked to stop has ended (at most [`ENGINE_STOP`] after it was asked): at the end of the app, which a job would
/// otherwise take the engine from in the middle of its keeping, and before anything that needs the engine's files or the card.
pub fn wait_for_endings() {
    let (count, changed) = &ENDING;
    let mut left = count.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    while *left > 0 {
        left = changed.wait(left).unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}

/// Ask the engine to stop: a line `stop` on the pipe to its standard input, which it reads as it reads Ctrl+C (no console, no address and no key
/// to reach it by: the pipe is held by this process alone). Then wait for it to end, up to `limit`, and kill it after that, as an engine that was never
/// asked. Whether it ended by itself.
fn end_gracefully(child: &mut Child, mut stop: ChildStdin, limit: Duration) -> bool {
    use std::io::Write;
    let asked = stop.write_all(b"stop\n").and_then(|()| stop.flush());
    // (the pipe stays open until it has ended: an engine that sees it close is not asked to do anything by that)
    if asked.is_ok() {
        let began = std::time::Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return true,
                Ok(None) if began.elapsed() < limit => std::thread::sleep(Duration::from_millis(50)),
                _ => break,
            }
        }
    }
    drop(stop);
    let _ = child.kill();
    false
}

/// How long an engine that was just stopped has to go: a worker takes seconds to hand back its memory and the GPU.
pub const ENGINE_EXIT: Duration = Duration::from_secs(30);

/// One at a time: a start waits for the one before it, so that it sees that one's processes.
static STARTING: Mutex<()> = Mutex::new(());

/// The `straydog.exe` processes of this app's own that are no engine, while they run: the drafter's fetch (`drafter::is_fetch`) takes no card and reads no shard, so an engine may
/// start beside it.
static BESIDE_ENGINES: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// Held while one of them runs.
struct BesideEngines(u32);

impl BesideEngines {
    fn process(id: u32) -> BesideEngines {
        BESIDE_ENGINES.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(id);
        BesideEngines(id)
    }
}

impl Drop for BesideEngines {
    fn drop(&mut self) {
        let mut beside = BESIDE_ENGINES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(at) = beside.iter().position(|&id| id == self.0) {
            beside.remove(at);
        }
    }
}

/// The processes found, without those that are no engine.
fn only_engines(found: Vec<u32>, beside: &[u32]) -> Vec<u32> {
    found.into_iter().filter(|id| !beside.contains(id)).collect()
}

/// Every `straydog.exe` on this PC that is an engine, this app's or not: two on one card fight over its memory and the machine's.
pub fn running_engines() -> Vec<u32> {
    // (a test's stand-in has nothing to do with an engine someone is running on this machine)
    #[cfg(debug_assertions)]
    if std::env::var_os("DOGMIND_TEST_IGNORE_ENGINES").is_some() {
        return Vec::new();
    }
    let beside = BESIDE_ENGINES.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
    only_engines(straydog_processes(), &beside)
}

/// Every `straydog.exe` on this PC.
fn straydog_processes() -> Vec<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
    let mut found = Vec::new();
    // SAFETY: the snapshot is this function's, and the entry is as long as it says.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return found;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snapshot, &mut entry) != 0;
        while more {
            let length = entry.szExeFile.iter().position(|&unit| unit == 0).unwrap_or(entry.szExeFile.len());
            if String::from_utf16_lossy(&entry.szExeFile[..length]).eq_ignore_ascii_case("straydog.exe") {
                found.push(entry.th32ProcessID);
            }
            more = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    found
}

/// Waits for the other engines to end, for as long as `patience`; one still there is the person's to deal with.
pub fn wait_for_others(keep_going: &dyn Fn() -> bool, running: &dyn Fn() -> Vec<u32>, patience: Duration, say: &mut dyn FnMut(String)) -> Result<(), String> {
    let began = std::time::Instant::now();
    let mut said = false;
    loop {
        let others = running();
        if others.is_empty() {
            return Ok(());
        }
        if !keep_going() {
            return Err("superseded".into());
        }
        if began.elapsed() >= patience {
            let names: Vec<String> = others.iter().map(u32::to_string).collect();
            return Err(tf("another Straydog is running on this PC (process {0}). Two on one GPU fight over its memory and the machine's, so this one was not started. Close it and restart the engine, or reach it as an OpenAI-compatible provider.", &[&names.join(", ")]));
        }
        if !said {
            say("waiting for the last engine to end".to_string());
            said = true;
        }
        std::thread::sleep(Duration::from_millis(250).min(patience));
    }
}

/// What the engine says of a card its build has no code for.
const NO_CODE: &str = "has no GPU code for";

/// What the GPU's library says, as a person can act on it; anything else as it is.
pub fn in_plain_words(error: &str) -> String {
    if error.contains(NO_CODE) {
        return Refusal::OldCard.words();
    }
    // (a crash on a null pointer, as the driver that is missing or too old makes it: looked at again now, as it is the driver that is in question)
    if is_null_read_crash(error) {
        return crash_in_driver_words(error, check_driver(true));
    }
    let lower = error.to_lowercase();
    if lower.contains("driver version is insufficient") || lower.contains("no cuda-capable device") || lower.contains("cuda initialization") {
        return if nvidia_driver_is_here() { Refusal::Driver(error.trim().to_string()).words() } else { Refusal::NoNvidia.words() };
    }
    error.to_string()
}

/// How many ports after the one asked for are tried: nothing but this app uses the engine's, so any free one will do.
const PORTS_TRIED: u16 = 64;

/// A port for the engine: this one, or the next that is free, as the app would otherwise take a stranger for its engine.
pub fn free_port(port: u16, is_free: &dyn Fn(u16) -> bool) -> Result<u16, String> {
    (0..PORTS_TRIED).filter_map(|step| port.checked_add(step)).find(|&candidate| is_free(candidate))
        .ok_or_else(|| tf("port {0} on this PC is taken. Choose another port for the engine in settings.json, or close what holds it.", &[&port]))
}

pub fn port_is_free(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// The engine, once no other engine and nothing else is in its way. For another thread: it can wait for half a minute.
pub fn start_alone(straydog: &Path, settings: &Settings, folder: &Path, keep_going: &dyn Fn() -> bool, say: &mut dyn FnMut(String)) -> Result<Engine, String> {
    let _turn = STARTING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    wait_for_others(keep_going, &running_engines, ENGINE_EXIT, say)?;
    if !keep_going() {
        return Err("superseded".into());
    }
    let settings = Settings { port: free_port(settings.port, &port_is_free)?, ..settings.clone() };
    Engine::start(straydog, &settings, folder)
}

pub fn client(port: u16) -> Client {
    Client { own_engine: true, ..Client::new(&format!("http://127.0.0.1:{port}/v1"), None).expect("the URL is well formed") }
}

/// What `/health`'s loading progress says, in a line.
pub fn progress_text(progress: &Value) -> String {
    let stage = t(progress.get("stage").and_then(Value::as_str).unwrap_or("loading"));
    match (progress.get("done").and_then(Value::as_f64), progress.get("total").and_then(Value::as_f64)) {
        (Some(done), Some(total)) if total > 0.0 => format!("{stage} {:.0}%", 100.0 * done / total),
        _ => stage.to_string(),
    }
}

/// How many polls in a row may fail, once the engine has answered, before it is said to have stopped. A poll gives up after 20 seconds, so an engine that goes silent ends the wait in
/// about a minute, and one that is gone (the connection refused) in the few seconds three refusals and the pauses between them take. One that is slow for a moment, loading a model on a
/// machine that is short of memory, is waited for.
const FAILED_POLLS_IN_A_ROW: usize = 3;

/// Maximum time to wait for a newly spawned local engine to open its HTTP port before giving up.
const INITIAL_REACH_LIMIT: Duration = Duration::from_secs(120);

/// Waits for the server. `say` hears its loading; ends when it is ready or cannot be.
pub fn wait_ready(client: &Client, keep_going: &dyn Fn() -> bool, say: &mut dyn FnMut(String)) -> Result<(), String> {
    wait_until_ready(&mut || client.health(), Duration::from_millis(500), false, INITIAL_REACH_LIMIT, keep_going, say)
}

/// Waits for a server whose `/health` endpoint has already answered (such as a remote `Kind::Server` returning `Loading`),
/// so dropping the connection immediately counts toward `FAILED_POLLS_IN_A_ROW` instead of looping forever.
pub fn wait_ready_reached(client: &Client, keep_going: &dyn Fn() -> bool, say: &mut dyn FnMut(String)) -> Result<(), String> {
    wait_until_ready(&mut || client.health(), Duration::from_millis(500), true, INITIAL_REACH_LIMIT, keep_going, say)
}

/// `wait_ready` for any way of asking after `/health`, and any pause between two asks.
fn wait_until_ready(ask: &mut dyn FnMut() -> Result<Health, String>, pause: Duration, already_reached: bool, reach_limit: Duration, keep_going: &dyn Fn() -> bool, say: &mut dyn FnMut(String)) -> Result<(), String> {
    let mut reached = already_reached;
    let mut failed_in_a_row = 0;
    let started = std::time::Instant::now();
    while keep_going() {
        match ask() {
            Ok(Health::Ready) => return Ok(()),
            Ok(Health::Loading(progress)) => {
                (reached, failed_in_a_row) = (true, 0);
                say(progress_text(&progress));
            }
            Ok(Health::Failed(message)) => return Err(message),
            Err(_) if reached => {
                failed_in_a_row += 1;
                if failed_in_a_row >= FAILED_POLLS_IN_A_ROW {
                    return Err(t("the engine stopped answering: /log shows why, and writing again tries once more").to_string());
                }
            }
            Err(_) => {
                if started.elapsed() >= reach_limit {
                    return Err(t("the engine stopped answering: /log shows why, and writing again tries once more").to_string());
                }
                say(t("starting the engine").to_string());
            }
        }
        std::thread::sleep(pause);
    }
    Err("stopped".into())
}

#[derive(Debug, Clone, PartialEq)]
pub enum SetupLine {
    Progress { stage: String, done: f64, total: f64 },
    Text(String),
}

/// What `straydog setup` has said of the whole, across its stages: each stage and file counts from nothing by itself, so a bar that follows them starts again at every one.
/// Summed from what it says: the bundle's size and what is here already in its first lines, and each download's bytes as they come. A run after a dropped connection says them anew.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SetupTally {
    /// In GB, as Straydog gives them.
    total: f64,
    already_here: f64,
    /// Each file being or been downloaded in this run: its name, where it started (what had come of it is in `already_here`) and how far it is.
    files: Vec<(String, f64, f64)>,
}

impl SetupTally {
    pub fn hear(&mut self, line: &SetupLine) {
        match line {
            SetupLine::Text(text) => {
                if let Some((total, here)) = parse_setup_sizes(text) {
                    *self = SetupTally { total, already_here: here, files: Vec::new() };
                }
            }
            SetupLine::Progress { stage, done, .. } if stage.starts_with("downloading ") => match self.files.iter_mut().find(|(name, ..)| name == stage) {
                Some((_, _, latest)) => *latest = latest.max(*done),
                None => self.files.push((stage.clone(), *done, *done)),
            },
            SetupLine::Progress { .. } => {}
        }
    }

    /// GB there and GB in all, once Straydog has said the size. Hashing and building add nothing to it: those bytes are there.
    pub fn overall(&self) -> Option<(f64, f64)> {
        (self.total > 0.0).then(|| ((self.already_here + self.files.iter().map(|(_, first, latest)| latest - first).sum::<f64>()).min(self.total), self.total))
    }
}

/// `  12.3 GB of 75.0 GB download, 62.7 GB already here (resumed or verified)` or `  75.0 GB to download, 76.0 GB on the disk once done`: the size of the whole and how much is here.
fn parse_setup_sizes(line: &str) -> Option<(f64, f64)> {
    let amount = |text: &str| text.trim().strip_suffix(" GB").and_then(|number| number.parse::<f64>().ok());
    let line = line.trim();
    if let Some((left, rest)) = line.split_once(" of ") {
        if rest.contains(" already here") {
            let total = amount(rest.split_once(" download,")?.0)?;
            return Some((total, (total - amount(left)?).max(0.0)));
        }
    }
    let (total, rest) = line.split_once(" to download,")?;
    rest.contains("on the disk").then_some(())?;
    Some((amount(total)?, 0.0))
}

/// The stage of `fetch-dflash` that converts DFlash2's tensors: `building DFlash2 drafter (Q8_0)`.
const BUILDING_DFLASH2: &str = "building DFlash2 drafter";

/// Whether a stage counts values and not bytes: the building of a drafter, MTP's or DFlash2's.
fn counts_values(stage: &str) -> bool {
    stage.starts_with("building the drafter") || stage.starts_with(BUILDING_DFLASH2)
}

/// The bar's place and the line under it for a line of progress: the whole where it is known, and always what is going on now.
pub fn setup_progress(stage: &str, done: f64, total: f64, tally: &SetupTally) -> (f64, String) {
    let words = stage_words(stage);
    // (a drafter counts values and not bytes)
    let now = if counts_values(stage) { format!("{words}: {:.0}%", 100.0 * done / total.max(0.001)) } else { format!("{words}: {done:.1} / {total:.1} GB") };
    match tally.overall() {
        Some((here, whole)) => (here / whole, format!("{now}  ·  {}", tf("{0} of {1} GB in all ({2}%)", &[&format!("{here:.1}"), &format!("{whole:.1}"), &format!("{:.0}", 100.0 * here / whole)]))),
        None => (done / total.max(0.001), now),
    }
}

/// A stage of `straydog setup` in the person's language: what is left is the name of a file.
pub fn stage_words(stage: &str) -> String {
    for (english, words) in [("downloading ", t("Downloading {0}")), ("checking the partial ", t("Checking what has arrived of {0}")), ("authenticating ", t("Checking {0}")), ("building the verity tree of ", t("Preparing {0}")), ("building the drafter", t("Building the faster-writing data {0}")), (BUILDING_DFLASH2, t("Building the faster-writing data {0}"))] {
        if let Some(rest) = stage.strip_prefix(english) {
            return words.replace("{0}", rest.trim()).trim_end().to_string();
        }
    }
    stage.to_string()
}

/// Whether a failed setup may go on by itself: a network that came back, a server that was busy. A drive too small or a model that cannot run stay as they are.
pub fn setup_may_recover(error: &str) -> bool {
    let lower = error.to_lowercase();
    ["download ended early", "timed out", "timeout", "connection", "connect", "dns", "resolve", "network", "unexpected model response status", "resume range mismatch", "os error 100", "os error 110", "unexpected end of file", "reset"].iter().any(|words| lower.contains(words))
}

/// What a setup's failure is, in words for the person: what has come stays.
pub fn setup_failure_words(error: &str) -> String {
    if setup_may_recover(error) {
        tf("The download stopped and could not go on: {0}. What has arrived stays in the folder, and downloading again goes on from there.", &[&error])
    } else {
        in_plain_words(error)
    }
}

/// A line of `straydog setup`: its progress reads `stage: 1.2/3.4 GB`.
pub fn parse_setup_line(line: &str) -> SetupLine {
    let parsed = line.strip_suffix(" GB").and_then(|rest| {
        let (stage, numbers) = rest.rsplit_once(": ")?;
        let (done, total) = numbers.split_once('/')?;
        Some(SetupLine::Progress { stage: stage.to_string(), done: done.parse().ok()?, total: total.parse().ok()? })
    });
    parsed.unwrap_or_else(|| SetupLine::Text(line.to_string()))
}

/// Runs `straydog setup`, sending each line of it; `Ok` when the model is ready to serve. `cancel` ends it and all it started;
/// what it downloaded stays, and the next run goes on from there.
pub fn run_setup(straydog: &Path, args: &[String], lines: &Sender<SetupLine>, wake: &(dyn Fn() + Send + Sync), cancel: &AtomicBool) -> Result<(), String> {
    let mut command = Command::new(straydog);
    command.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    hidden(&mut command);
    let mut child = command.spawn().map_err(|error| start_failure(straydog, &error))?;
    // (the fetch of the drafter is no engine: one that starts while it runs need not wait for it to end)
    let _beside = crate::drafter::is_fetch(args).then(|| BesideEngines::process(child.id()));
    let job = Mutex::new(Job::holding(&child).ok());
    let mut stdout = child.stdout.take().ok_or("no stdout")?;
    let mut stderr = child.stderr.take().ok_or("no stderr")?;
    let mut last_error = String::new();
    let finished = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let (job, finished, running) = (&job, &finished, &mut child);
        scope.spawn(move || {
            while !finished.load(Ordering::Relaxed) {
                if cancel.load(Ordering::Relaxed) {
                    let _ = running.kill();
                    // Closing the job ends what straydog started, which holds the pipes open too.
                    drop(job.lock().map(|mut held| held.take()));
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        let out = lines.clone();
        scope.spawn(move || {
            use std::io::BufRead;
            // As it comes: its first lines say how large the whole is, which the bar wants now and not at the end.
            let mut reader = std::io::BufReader::new(&mut stdout);
            let mut line = Vec::new();
            while matches!(reader.read_until(b'\n', &mut line), Ok(count) if count > 0) {
                let _ = out.send(SetupLine::Text(String::from_utf8_lossy(&line).trim().to_string()));
                wake();
                line.clear();
            }
        });
        // Progress rewrites its line with `\r`.
        let mut pending = Vec::new();
        let mut block = [0u8; 4096];
        while let Ok(count) = stderr.read(&mut block) {
            if count == 0 {
                break;
            }
            pending.extend_from_slice(&block[..count]);
            while let Some(at) = pending.iter().position(|&byte| byte == b'\r' || byte == b'\n') {
                let line: Vec<u8> = pending.drain(..=at).collect();
                let line = String::from_utf8_lossy(&line[..line.len() - 1]).trim().to_string();
                if !line.is_empty() {
                    let parsed = parse_setup_line(&line);
                    if matches!(parsed, SetupLine::Text(_)) {
                        last_error = line;
                    }
                    let _ = lines.send(parsed);
                    wake();
                }
            }
        }
        finished.store(true, Ordering::Relaxed);
    });
    let status = child.wait().map_err(|error| error.to_string())?;
    drop(job);
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".to_string());
    }
    if status.success() {
        Ok(())
    } else if let Some(why) = why_it_did_not_begin(status.code()) {
        Err(why)
    } else {
        Err(if last_error.is_empty() { format!("setup ended ({status})") } else { last_error })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn what_the_engine_holds_is_told_a_gpu_at_a_time_in_the_order_of_their_numbers() {
        const GIB: u64 = 1 << 30;
        // (nothing held, or nothing said: setup is not told)
        assert_eq!(held_argument(&[]), None);
        assert_eq!(held_argument(&[(0, 0)]), None);
        assert_eq!(held_argument(&[(0, 9 * GIB + GIB / 2)]).as_deref(), Some("9.50"));
        // (the second GPU alone: the first is there, and holds nothing of this engine's)
        assert_eq!(held_argument(&[(1, 9 * GIB + GIB / 2)]).as_deref(), Some("0,9.50"));
        assert_eq!(held_argument(&[(1, 12 * GIB), (0, 14 * GIB)]).as_deref(), Some("14.00,12.00"));
        // (a GPU after the last that holds anything is left out, as one it does not use)
        assert_eq!(held_argument(&[(0, 3 * GIB), (1, 0)]).as_deref(), Some("3.00"));
        // With no engine there is nothing to ask.
        assert_eq!(held_by_engine(None), None);
    }

    /// The quantizations of the bundles an entry list has, and the names it shows.
    fn quants(entries: &[CatalogEntry]) -> Vec<&str> {
        entries.iter().filter_map(|entry| entry.bundle.as_ref()).map(|bundle| bundle.quant.as_str()).collect()
    }

    fn names(entries: &[CatalogEntry]) -> Vec<&str> {
        entries.iter().map(|entry| entry.name.as_str()).collect()
    }

    /// A bundle as `setup --list` says it, with its model's creator and licence.
    fn listed(model: &str, provider: &str, quant: &str) -> String {
        let (creator, license, url) = if model.starts_with("DeepSeek") {
            ("DeepSeek", "MIT", "https://huggingface.co/deepseek-ai/DeepSeek-V4.1-Flash-1214/blob/main/LICENSE")
        } else {
            ("Qwen", "Qwen Community License 1.0", "https://huggingface.co/Qwen/Qwen3.8-Flash-Next/blob/main/LICENSE")
        };
        format!(r#"{{"model":"{model}","provider":"{provider}","quant":"{quant}","creator":"{creator}","license":"{license}","license_url":"{url}","download_bytes":1,"runs":true,"note":"n"}}"#)
    }

    #[test]
    fn a_vision_file_alone_keeps_the_rest_as_the_settings_have_it() {
        let installed = crate::vision::Installed { model: PathBuf::from(r"D:\models\Qwen\IQ2_XS"), bundle: Bundle::from_settings(None, None, "IQ2_XS"), drafter: Some(PathBuf::from(r"D:\models\Qwen\mtp")), named: None, draft_disabled: false };
        let args = vision_arguments(&installed, Path::new("C"));
        let joined = args.join(" ");
        assert!(joined.contains(r"--dir D:\models\Qwen\IQ2_XS"), "the bundle's own folder, which setup then does not put a level down: {joined}");
        assert!(joined.contains("--model-name Qwen3.8-Flash-Next --provider ISTA-DASLab --quant IQ2_XS") && !joined.contains("--no-vision") && !joined.contains("--no-mtp") && joined.contains("--no-dspark"), "{joined}");
        assert!(args.contains(&"--vision-only".to_string()) && args.contains(&"--mtp".to_string()), "the drafter it has is kept whatever the graphics memory: {joined}");
        let without = vision_arguments(&crate::vision::Installed { drafter: None, ..installed.clone() }, Path::new("C"));
        assert!(without.contains(&"--no-mtp".to_string()) && !without.contains(&"--mtp".to_string()), "a drafter it has not got is not fetched now");
        // DFlash2's is setup's to know nothing of: it is not swapped for MTP's, and is put back after setup's rewrite (`drafter::keep`)
        let dflash2 = vision_arguments(&crate::vision::Installed { drafter: Some(PathBuf::from(r"D:\models\Qwen\dflash2")), ..installed }, Path::new("C"));
        assert!(dflash2.contains(&"--no-mtp".to_string()) && dflash2.contains(&"--vision-only".to_string()), "{dflash2:?}");
        assert!(!dflash2.iter().any(|arg| arg == "--mtp" || arg == "--dflash"), "nothing fetched but the vision file: {dflash2:?}");
    }

    /// A model with DFlash2 in its settings gets its vision file, and keeps DFlash2: setup is asked for no drafter, its rewrite of the settings drops DFlash2's line, and that line
    /// comes back as it was.
    #[test]
    fn a_vision_file_for_a_model_with_dflash2_leaves_dflash2_in_use() {
        let dir = crate::in_container::tempdir().unwrap();
        let config = dir.path().join("engine.toml");
        let model = dir.path().join("Qwen3.8-Flash-Next").join("Unsloth-UD-IQ1_S");
        let dflash2 = dir.path().join("Qwen3.8-Flash-Next").join("dflash2");
        std::fs::create_dir_all(&dflash2).unwrap();
        std::fs::write(dflash2.join(DrafterKind::Dflash2.file_name()), b"x").unwrap();
        let settings = format!("model = '{}'\nmodel_draft = '{}'\nmodel_name = \"Qwen3.8-Flash-Next\"\nprovider = \"Unsloth\"\nquant = \"UD-IQ1_S\"\n", model.display(), dflash2.display());
        std::fs::write(&config, &settings).unwrap();
        let before = crate::vision::installed(&settings).unwrap();
        assert_eq!(before.drafter_kind(), Some(DrafterKind::Dflash2));
        let args = vision_arguments(&before, &config);
        assert!(args.contains(&"--no-mtp".to_string()) && !args.contains(&"--mtp".to_string()), "MTP is not fetched over it: {args:?}");
        // what setup writes when it is told --no-mtp
        std::fs::write(&config, format!("# Written by `straydog setup`\nmodel = '{}'\nmodel_name = \"Qwen3.8-Flash-Next\"\nprovider = \"Unsloth\"\nquant = \"UD-IQ1_S\"\n", model.display())).unwrap();
        assert_eq!(crate::drafter::keep(&config, &before), Ok(true));
        let after = crate::vision::installed(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!((after.drafter, after.bundle), (before.drafter, before.bundle));
    }

    #[test]
    fn the_list_says_what_each_extra_takes() {
        let list = r#"{"machine": {"gpus": [], "ram_bytes": 0}, "bundles": [
            {"model": "Qwen3.8-Flash-Next", "provider": "ISTA-DASLab", "creator": "Qwen", "license": "Qwen Community License 1.0", "license_url": "https://huggingface.co/Qwen/Qwen3.8-Flash-Next/blob/main/LICENSE", "quant": "IQ2_XS", "runs": true, "recommended": true, "fit": "fits", "download_bytes": 1000, "disk_bytes": 2000,
             "extras": [{"name": "mtp", "download_bytes": 300}, {"name": "vision", "download_bytes": 100}]},
            {"model": "DeepSeek-V4.1-Flash-1214", "provider": "Unsloth", "creator": "DeepSeek", "license": "MIT", "license_url": "https://huggingface.co/deepseek-ai/DeepSeek-V4.1-Flash-1214/blob/main/LICENSE", "quant": "UD-IQ1_M", "runs": true, "fit": "fits", "download_bytes": 5000, "disk_bytes": 6000, "extras": []}]}"#;
        let catalog = parse_list(list, true).unwrap();
        let of = |quant: &str| catalog.entries.iter().find(|entry| entry.bundle.as_ref().is_some_and(|bundle| bundle.quant == quant));
        let Some(first) = of("IQ2_XS") else { return };
        assert_eq!((first.download_bytes, first.vision_bytes, first.drafter_bytes), (Some(1000), Some(100), Some(300)));
        if let Some(second) = of("UD-IQ1_M") {
            assert_eq!(second.vision_bytes, None, "no file for it: no row for it");
        }
    }

    #[test]
    fn an_engine_waits_for_the_last_one_and_refuses_one_that_stays() {
        let yes = || true;
        let mut said = Vec::new();
        assert!(wait_for_others(&yes, &Vec::new, Duration::from_secs(5), &mut |text| said.push(text)).is_ok());
        assert!(said.is_empty(), "nothing to wait for, nothing to say");

        let left = std::cell::Cell::new(2);
        let going = || {
            left.set(left.get() - 1);
            if left.get() > 0 { vec![7u32] } else { Vec::new() }
        };
        assert!(wait_for_others(&yes, &going, Duration::from_secs(5), &mut |text| said.push(text)).is_ok());
        assert_eq!(said.len(), 1);

        let error = wait_for_others(&yes, &|| vec![7u32, 9], Duration::ZERO, &mut |_| {}).unwrap_err();
        assert!(error.contains("process 7, 9"), "{error}");
        assert_eq!(wait_for_others(&|| false, &|| vec![7u32], Duration::from_secs(5), &mut |_| {}).unwrap_err(), "superseded");
    }

    #[test]
    fn the_drafter_s_fetch_is_no_engine_for_the_one_that_starts_beside_it() {
        // (numbers no process of this PC has: the list of what runs is the machine's, and only the filter is tried)
        let (fetch, engine) = (0xFFFF_FF01u32, 0xFFFF_FF02u32);
        let found = vec![fetch, engine];
        assert_eq!(only_engines(found.clone(), &[]), found, "nothing is beside the engines until a fetch runs");
        {
            let _running = BesideEngines::process(fetch);
            let beside = BESIDE_ENGINES.lock().unwrap().clone();
            assert!(beside.contains(&fetch));
            assert_eq!(only_engines(found.clone(), &beside), vec![engine], "another engine is still one");
        }
        assert!(!BESIDE_ENGINES.lock().unwrap().contains(&fetch), "the number is no exception once the fetch has ended: Windows gives it to another process later");
        // two fetches that end in turn each take only their own number away
        let (first, second) = (BesideEngines::process(fetch), BesideEngines::process(engine));
        drop(first);
        assert_eq!(BESIDE_ENGINES.lock().unwrap().iter().filter(|&&id| id == engine).count(), 1);
        drop(second);
        assert!(!BESIDE_ENGINES.lock().unwrap().iter().any(|&id| id == fetch || id == engine));
    }

    #[test]
    fn a_taken_port_gives_way_to_the_next_free_one() {
        let holder = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = holder.local_addr().unwrap().port();
        assert!(!port_is_free(port));
        drop(holder);
        assert!(port_is_free(port));
        assert_eq!(free_port(18480, &|_| true), Ok(18480));
        assert_eq!(free_port(18480, &|port| port >= 18483), Ok(18483));
        assert!(free_port(18480, &|_| false).unwrap_err().contains("18480"), "none free is said");
        assert!(free_port(65535, &|_| false).is_err(), "and the numbers end");
    }

    #[test]
    fn a_program_that_does_not_begin_is_told_from_one_that_failed() {
        assert!(why_it_did_not_begin(Some(0xC000_0135u32 as i32)).unwrap().contains("cublas64_13.dll"));
        assert!(why_it_did_not_begin(Some(0xC000_0022u32 as i32)).unwrap().contains("access denied"));
        assert_eq!(why_it_did_not_begin(Some(1)), None);
        assert_eq!(why_it_did_not_begin(None), None);
        let blocked = start_failure(Path::new("straydog.exe"), &std::io::Error::from_raw_os_error(4551));
        assert!(blocked.contains("Smart App Control"), "{blocked}");
        assert!(start_failure(Path::new("x"), &std::io::Error::from_raw_os_error(2)).starts_with("x: "));
    }

    #[test]
    fn a_network_failure_goes_on_and_a_refusal_does_not() {
        for error in ["size mismatch: a.gguf.part (the download ended early; run again to resume)", "Connection reset by peer (os error 10054)", "timeout: global", "unexpected model response status", "dns failed"] {
            assert!(setup_may_recover(error), "{error}");
            assert!(setup_failure_words(error).contains("goes on from there"));
        }
        for error in ["Qwen3.8-Flash-Next IQ2_XS cannot run on this machine: needs 10 GiB of VRAM; this machine has 6 GiB", "Qwen3.8-Flash-Next IQ2_XS needs 75.1 GB more on the disk of D:\\m, which has 3.0 GB free.", "unknown bundle Q8", "none of the models can run here", "cancelled"] {
            assert!(!setup_may_recover(error), "{error}");
        }
    }

    #[test]
    fn what_cuda_says_is_put_in_words_a_person_can_act_on() {
        let said = "CUDA driver version is insufficient for CUDA runtime version";
        let words = in_plain_words(said);
        assert!(words.contains("NVIDIA"), "{words}");
        assert_eq!(in_plain_words("a folder could not be opened"), "a folder could not be opened");
    }

    #[test]
    fn the_whole_download_is_summed_across_its_files_and_does_not_start_again() {
        let mut tally = SetupTally::default();
        assert_eq!(tally.overall(), None, "nothing said yet");
        let (fraction, words) = setup_progress("downloading a.gguf", 1.0, 2.0, &tally);
        assert_eq!(fraction, 0.5, "by the stage, as long as the whole is not known");
        assert_eq!(words, "Downloading a.gguf: 1.0 / 2.0 GB");
        let progress = |stage: &str, done: f64, total: f64| SetupLine::Progress { stage: stage.into(), done, total };

        tally.hear(&SetupLine::Text("  75.0 GB to download, 76.0 GB on the disk once done".into()));
        assert_eq!(tally.overall(), Some((0.0, 75.0)));
        for line in [progress("downloading a.gguf", 0.0, 40.0), progress("downloading a.gguf", 40.0, 40.0), progress("downloading b.gguf", 0.0, 30.0)] {
            tally.hear(&line);
        }
        assert_eq!(tally.overall(), Some((40.0, 75.0)), "the second file adds to the first");
        tally.hear(&progress("downloading b.gguf", 10.0, 30.0));
        tally.hear(&progress("authenticating a.gguf", 3.0, 40.0));
        assert_eq!(tally.overall(), Some((50.0, 75.0)), "checking what has come is not more come");
        let (fraction, words) = setup_progress("building the verity tree of a.gguf", 3.0, 40.0, &tally);
        assert!((fraction - 50.0 / 75.0).abs() < 1e-9, "the bar stays where it was: {fraction}");
        assert_eq!(words, "Preparing a.gguf: 3.0 / 40.0 GB  ·  50.0 of 75.0 GB in all (67%)");
    }

    #[test]
    fn a_resumed_download_counts_what_is_here_once() {
        let mut tally = SetupTally::default();
        // A dropped connection: the next run says it all again, the partial file among what is here, and goes on from its end.
        tally.hear(&SetupLine::Text("  12.0 GB of 75.0 GB download, 63.0 GB already here (resumed or verified)".into()));
        assert_eq!(tally.overall(), Some((63.0, 75.0)));
        tally.hear(&SetupLine::Progress { stage: "downloading a.gguf".into(), done: 28.0, total: 40.0 });
        assert_eq!(tally.overall(), Some((63.0, 75.0)), "those 28 GB are among the 63");
        tally.hear(&SetupLine::Progress { stage: "downloading a.gguf".into(), done: 30.0, total: 40.0 });
        assert_eq!(tally.overall(), Some((65.0, 75.0)));
        tally.hear(&SetupLine::Text("  10.0 GB of 75.0 GB download, 65.0 GB already here (resumed or verified)".into()));
        assert_eq!(tally.overall(), Some((65.0, 75.0)), "a new run begins again from what it says");
        // Trees are counted among what is there, and can pass the download itself.
        let mut full = SetupTally::default();
        full.hear(&SetupLine::Text("  0.0 GB of 75.0 GB download, 75.6 GB already here (resumed or verified)".into()));
        assert_eq!(full.overall(), Some((75.0, 75.0)));
        full.hear(&SetupLine::Text("Setting up Qwen in D:\\m of the disk".into()));
        assert_eq!(full.overall(), Some((75.0, 75.0)), "another line changes nothing");
    }

    #[test]
    fn the_drivers_cuda_version_is_told_apart_from_none_and_from_too_old() {
        assert_eq!(classify_driver(None), Driver::Missing);
        assert_eq!(classify_driver(Some(0)), Driver::Missing, "a driver that says it supports nothing is no driver");
        assert_eq!(classify_driver(Some(11040)), Driver::TooOld(11040));
        assert_eq!(classify_driver(Some(12080)), Driver::TooOld(12080));
        assert_eq!(classify_driver(Some(12999)), Driver::TooOld(12999));
        assert_eq!(classify_driver(Some(13000)), Driver::Fine(13000));
        assert_eq!(classify_driver(Some(13030)), Driver::Fine(13030));
        assert_eq!(classify_driver(Some(14000)), Driver::Fine(14000));
        assert_eq!(cuda_version_words(12080), "12.8");
        assert_eq!(cuda_version_words(11040), "11.4");
        assert_eq!(cuda_version_words(12000), "12.0");
        assert_eq!(cuda_version_words(12060), "12.6");
    }

    #[test]
    fn a_driver_that_cannot_run_the_engine_is_said_in_words_that_mean_it() {
        assert_eq!(Driver::Fine(13000).problem(), None);
        let none = Driver::Missing.problem().unwrap();
        assert!(none.contains("CUDA 13") && none.contains("NVIDIA"), "{none}");
        let old = Driver::TooOld(12080).problem().unwrap();
        assert!(old.contains("12.8") && old.contains("CUDA 13"), "{old}");
        assert_ne!(none, old);
        // Said as the failure of a setup, they stay as they are, and a setup is not run again on their account.
        for words in [&none, &old] {
            assert!(!setup_may_recover(words), "{words}");
            assert_eq!(&setup_failure_words(words), words);
            assert_eq!(&in_plain_words(words), words);
        }
    }

    #[test]
    fn a_crash_on_a_null_pointer_is_the_drivers_words_only_where_the_driver_cannot_run_the_engine() {
        let crash = "Straydog crashed: access violation (0xC0000005) reading 0x0 at straydog.exe+0xD5FC81, called from straydog.exe+0xC7EFC8 < straydog.exe+0xC7E000";
        assert!(is_null_read_crash(crash));
        assert!(!is_null_read_crash("Straydog crashed: access violation (0xC0000005) reading 0x10 at nvcuda64.dll+0x1A2B3C"));
        assert!(!is_null_read_crash("Straydog crashed: access violation (0xC0000005) writing 0x0 at straydog.exe+0x40"));
        assert!(!is_null_read_crash("Straydog crashed: illegal instruction (0xC000001D) at straydog.exe+0x1234"));
        assert_eq!(crash_in_driver_words(crash, Driver::Missing), Driver::Missing.problem().unwrap());
        assert_eq!(crash_in_driver_words(crash, Driver::TooOld(12080)), Driver::TooOld(12080).problem().unwrap());
        assert_eq!(crash_in_driver_words(crash, Driver::Fine(13000)), crash, "with a driver that can run it, the crash is the crash");
        let other = "Straydog crashed: access violation (0xC0000005) reading 0x10 at nvcuda64.dll+0x1A2B3C";
        assert_eq!(crash_in_driver_words(other, Driver::Missing), other);
        assert_eq!(crash_in_driver_words("disk full", Driver::Missing), "disk full");
    }

    #[test]
    fn the_drivers_check_runs_here_and_says_the_same_to_both_questions() {
        let found = check_driver(true);
        assert_eq!(check_driver(false), found);
        assert_eq!(driver_problem(false), found.problem());
    }

    #[test]
    fn a_setups_first_lines_come_while_it_runs() {
        let (lines, seen) = std::sync::mpsc::channel();
        let cancel = AtomicBool::new(false);
        let args = ["/c", "echo   75.0 GB to download, 76.0 GB on the disk once done"].map(String::from);
        assert_eq!(run_setup(Path::new("cmd.exe"), &args, &lines, &|| {}, &cancel), Ok(()));
        drop(lines);
        let mut tally = SetupTally::default();
        for line in seen {
            tally.hear(&line);
        }
        assert_eq!(tally.overall(), Some((0.0, 75.0)));
    }

    #[test]
    fn a_model_says_its_licence_before_it_is_fetched() {
        let list = format!(r#"{{"bundles":[{},{},
            {{"model":"Qwen3.8-Flash-Next","provider":"Unsloth","quant":"UD-IQ1_M","creator":"Qwen","download_bytes":1,"runs":true}},
            {{"model":"Qwen3.8-Flash-Next","provider":"ISTA-DASLab","quant":"IQ3_S","license":"Qwen Community License 1.0","license_url":"file:///C:/Windows/System32/calc.exe","download_bytes":1,"runs":true}}]}}"#,
            listed("Qwen3.8-Flash-Next", "ISTA-DASLab", "IQ2_XS"), listed("DeepSeek-V4.1-Flash-1214", "ISTA-DASLab", "IQ2_XS"));
        let entries = parse_list(&list, true).unwrap().entries;
        // (Unsloth's first: then the list's order)
        assert_eq!(entries.len(), 4);
        let qwen = entries[1].licence.clone().unwrap();
        assert_eq!(qwen.name, "Qwen Community License 1.0");
        assert!(qwen.terms.starts_with("https://huggingface.co/Qwen/"), "the base model's terms, which the quantized file inherits");
        assert_eq!(entries[2].licence.clone().unwrap().name, "MIT");
        assert!(entries[1].licence_line().unwrap().contains("Qwen Community License 1.0"));
        assert_eq!(entries[0].licence, None, "a bundle that says no licence has no line");
        assert_eq!(entries[3].licence, None, "an address that is no web address is not one to open in a browser");
        let help = parse_catalog("      --quant <NAME>  Qwen3.8-Flash-Next: IQ2_XS (68.0 GB). x\n");
        assert_eq!(help[0].licence_line(), None, "Straydog's own choice is no model yet");
        assert_eq!(help[1].licence, None, "the help of an older Straydog says none");
    }

    #[test]
    fn a_stage_of_setup_is_said_with_its_file() {
        assert_eq!(stage_words("downloading a.gguf"), "Downloading a.gguf");
        assert_eq!(stage_words("something new"), "something new");
    }

    #[test]
    fn the_bundles_come_from_straydogs_own_help() {
        let help = "Download and authenticate a model bundle\n\nOptions:\n  -m, --model <DIR>  The bundle directory\n      --quant <NAME>  Qwen3.8-Flash-Next: Q2_0 (66.4 GB), IQ2_XS (68.0 GB); Qwen3.6-35B-A3B: UD-Q8_K_XL (38.5 GB). `straydog setup` chooses for you\n";
        let entries = parse_catalog(help);
        assert_eq!(entries[0].bundle, None);
        assert_eq!(quants(&entries), ["Q2_0", "IQ2_XS"]);
        assert_eq!(entries[2].detail, "68.0 GB");
        assert_eq!(entries[2].name, "Qwen3.8-Flash-Next · ISTA-DASLab · IQ2_XS");
        assert_eq!(entries[2].origin, "quantized by ISTA-DASLab", "it says no creator");
        // (what the table does not know, and what it gives to another model, are left out)
        let left_out = parse_catalog("      --quant <NAME>  Qwen3.8-Flash-Next: Qwen-UD-IQ1_M (68.0 GB), UD-IQ1_M (68.0 GB); DeepSeek-V4.1-Flash: UD-IQ2_XXS (1.0 GB), IQ3_S (1.0 GB). x\n");
        assert_eq!(names(&left_out), ["The best for this PC"]);
        assert_eq!(parse_catalog("something else entirely").len(), 1, "an unknown help still offers Straydog's choice");
    }

    #[test]
    fn a_card_without_code_is_too_old_and_not_a_driver_to_update() {
        let error = "GPU 0: this Straydog build has no GPU code for sm_61; build it for this GPU";
        let json = format!(r#"{{"machine":{{"gpus":[],"gpu_error":"{error}","ram_bytes":1}},"bundles":[]}}"#);
        assert_eq!(parse_list(&json, true).unwrap().refusal, Some(Refusal::OldCard));
        assert_eq!(in_plain_words(error), Refusal::OldCard.words());
    }

    #[test]
    fn the_list_puts_the_recommended_first_and_leaves_out_what_cannot_run() {
        let list = r#"{"machine":{"backend":"cuda"},"bundles":[
            {"model":"Qwen3.8-Flash-Next","provider":"ISTA-DASLab","creator":"Qwen","license":"Qwen Community License 1.0","license_url":"https://huggingface.co/Qwen/Qwen3.8-Flash-Next/blob/main/LICENSE","quant":"IQ3_S","download_bytes":83600000000,"runs":true,"recommended":false,"note":"slow"},
            {"model":"Qwen3.8-Flash-Next","provider":"ISTA-DASLab","creator":"Qwen","license":"Qwen Community License 1.0","license_url":"https://huggingface.co/Qwen/Qwen3.8-Flash-Next/blob/main/LICENSE","quant":"IQ2_XS","download_bytes":68000000000,"runs":true,"recommended":true,"note":"fits","context":262144},
            {"model":"DeepSeek-V4.1-Flash-1214","provider":"Unsloth","creator":"DeepSeek","license":"MIT","license_url":"https://huggingface.co/deepseek-ai/DeepSeek-V4.1-Flash-1214/blob/main/LICENSE","quant":"UD-IQ1_M","download_bytes":250400000000,"runs":false,"recommended":false,"note":"too little VRAM"}]}"#;
        let catalog = parse_list(list, true).unwrap();
        let entries = &catalog.entries;
        assert_eq!(quants(entries), ["IQ2_XS", "IQ3_S"]);
        assert!(entries[0].detail.starts_with("Recommended for this PC  ·  68 GB to download") && !entries[1].detail.contains("Recommended"), "{}", entries[0].detail);
        assert_eq!(entries[0].origin, "by Qwen, quantized by ISTA-DASLab");
        assert_eq!(entries[0].context, Some(262144));
        assert_eq!(catalog.refusal, None);
        assert!(parse_list("error: unexpected argument '--list'", true).is_none());
        assert!(parse_list("{}", true).is_none());
    }

    #[test]
    fn the_bundle_set_up_is_found_by_all_three_labels() {
        // Qwen3.8 and DeepSeek each have a UD-IQ1_M, and ISTA-DASLab and Unsloth each have a bundle of a name the other has
        let list = format!(r#"{{"bundles":[{}]}}"#, [
            listed("Qwen3.8-Flash-Next", "Unsloth", "UD-IQ1_M"), listed("Qwen3.8-Flash-Next", "ISTA-DASLab", "IQ2_XS"), listed("Qwen3.8-Flash-Next", "Unsloth", "IQ2_XS"),
            listed("DeepSeek-V4.1-Flash-1214", "ISTA-DASLab", "IQ2_XS"),
        ].join(","));
        let entries = parse_list(&list, true).unwrap().entries;
        let found = |set_up: &Bundle| -> Vec<&str> { entries.iter().filter(|entry| entry.is(set_up)).map(|entry| entry.name.as_str()).collect() };
        assert_eq!(found(&Bundle::new("Qwen3.8-Flash-Next", "Unsloth", "UD-IQ1_M")), ["Qwen3.8-Flash-Next · Unsloth · UD-IQ1_M"]);
        assert!(found(&Bundle::new("DeepSeek-V4.1-Flash-1214", "Unsloth", "UD-IQ1_M")).is_empty(), "DeepSeek's UD-IQ1_M is not Qwen's, and is not offered");
        assert_eq!(found(&Bundle::new("Qwen3.8-Flash-Next", "ISTA-DASLab", "IQ2_XS")), ["Qwen3.8-Flash-Next · ISTA-DASLab · IQ2_XS"]);
        assert_eq!(found(&Bundle::new("Qwen3.8-Flash-Next", "Unsloth", "IQ2_XS")), ["Qwen3.8-Flash-Next · Unsloth · IQ2_XS"], "an ISTA-DASLab bundle is not an Unsloth one of its name");
        assert_eq!(found(&Bundle::new("DeepSeek-V4.1-Flash-1214", "ISTA-DASLab", "IQ2_XS")), ["DeepSeek-V4.1-Flash-1214 · ISTA-DASLab · IQ2_XS"], "nor is Qwen's one of DeepSeek's");
        // a label the settings lack is not compared: a bundle of a name they do not know is found by its quantization alone, as it was
        let odd = |model: Option<&str>, provider: Option<&str>| Bundle { model: model.map(str::to_string), provider: provider.map(str::to_string), quant: "IQ2_XS".into() };
        assert_eq!(found(&odd(None, None)).len(), 3);
        assert_eq!(found(&odd(Some("Qwen3.8-Flash-Next"), None)).len(), 2);
        assert_eq!(found(&odd(None, Some("Unsloth"))), ["Qwen3.8-Flash-Next · Unsloth · IQ2_XS"]);
        assert!(found(&Bundle::from_settings(None, None, "Q8_0")).is_empty());
        // Straydog's own choice is no bundle yet
        assert!(!parse_catalog("x")[0].is(&Bundle::from_settings(None, None, "IQ2_XS")));
    }

    #[test]
    fn settings_written_up_to_0_1_3_are_read_by_the_table_frozen_there() {
        let read = |quant: &str| Bundle::from_settings(None, None, quant);
        let (deepseek, qwen) = ("DeepSeek-V4.1-Flash-1214", "Qwen3.8-Flash-Next");
        for quant in ["Q2_0", "IQ2_XS", "IQ3_XXS", "IQ3_S"] {
            assert_eq!(read(quant), Bundle::new(qwen, "ISTA-DASLab", quant), "{quant}");
        }
        // anything else keeps its quantization, and its model and provider are unknown
        assert_eq!(read("Qwen-UD-IQ1_M"), Bundle { model: None, provider: None, quant: "Qwen-UD-IQ1_M".into() });
        assert_eq!(read("UD-IQ1_M"), Bundle { model: None, provider: None, quant: "UD-IQ1_M".into() });
        // a setup that says its model is not read by the table: UD-IQ1_M of DeepSeek's is not Qwen's
        assert_eq!(Bundle::from_settings(Some(deepseek), Some("Unsloth"), "UD-IQ1_M"), Bundle::new(deepseek, "Unsloth", "UD-IQ1_M"));
        assert_eq!(Bundle::from_settings(Some(qwen), Some("Unsloth"), "UD-IQ1_M"), Bundle::new(qwen, "Unsloth", "UD-IQ1_M"));
        assert_eq!(Bundle::from_settings(Some(qwen), None, "UD-IQ1_M"), Bundle { model: Some(qwen.into()), provider: None, quant: "UD-IQ1_M".into() }, "what it does not say is not guessed");
    }

    #[test]
    fn setup_is_told_the_model_the_provider_and_the_quantization() {
        let whole = |bundle: Option<&Bundle>| setup_arguments(bundle, Path::new("M"), Path::new("C"), Some(DrafterKind::Mtp), true).join(" ");
        let args = whole(Some(&Bundle::new("Qwen3.8-Flash-Next", "Unsloth", "UD-IQ1_M")));
        assert!(args.contains("--model-name Qwen3.8-Flash-Next --provider Unsloth --quant UD-IQ1_M"), "{args}");
        // only the ones known, for a bundle an older setup wrote that no table knows
        let odd = whole(Some(&Bundle::from_settings(None, None, "Q8_0")));
        assert!(odd.contains("--quant Q8_0") && !odd.contains("--model-name") && !odd.contains("--provider"), "{odd}");
        // and none for Straydog's own choice
        let own = whole(None);
        assert!(!own.contains("--model-name") && !own.contains("--provider") && !own.contains("--quant"), "{own}");
        // the vision file of a DeepSeek bundle passes all three labels and --no-dspark once
        let installed = crate::vision::Installed { model: PathBuf::from(r"D:\m\UD-IQ1_M"), bundle: Bundle::new("DeepSeek-V4.1-Flash-1214", "Unsloth", "UD-IQ1_M"), drafter: None, named: None, draft_disabled: false };
        let vision = vision_arguments(&installed, Path::new("C")).join(" ");
        assert!(vision.contains("--model-name DeepSeek-V4.1-Flash-1214 --provider Unsloth --quant UD-IQ1_M"), "{vision}");
        assert_eq!(vision.matches("--no-dspark").count(), 1, "said once: {vision}");
    }

    /// A model with DSpark beside its bundle: setup is told `--no-dspark` where DSpark is not the drafter chosen, and nothing where it is (setup gets it by
    /// itself); the list's total, which counts DSpark, counts it once whichever is chosen.
    #[test]
    fn dspark_is_asked_of_setup_and_counted_once() {
        let deepseek = Bundle::new("DeepSeek-V4.1-Flash-1214", "Unsloth", "UD-IQ1_M");
        let args = |drafter| setup_arguments(Some(&deepseek), Path::new("M"), Path::new("C"), drafter, true);
        assert_eq!(args(None).iter().filter(|arg| *arg == "--no-dspark").count(), 1, "{:?}", args(None));
        assert!(!args(Some(DrafterKind::Dspark)).contains(&"--no-dspark".to_string()), "{:?}", args(Some(DrafterKind::Dspark)));
        let list = r#"{"bundles":[{"model":"DeepSeek-V4.1-Flash-1214","provider":"Unsloth","quant":"UD-IQ1_M","download_bytes":100,"runs":true,
            "extras":[{"name":"dspark","download_bytes":8},{"name":"vision","download_bytes":2}]}]}"#;
        let entry = parse_list(list, true).unwrap().entries.into_iter().find(|entry| entry.bundle.is_some()).unwrap();
        assert_eq!((entry.drafter(), entry.dspark_bytes), (Some(DrafterKind::Dspark), Some(8)));
        assert_eq!(entry.download(true, Some(DrafterKind::Dspark)), Some(100));
        assert_eq!(entry.download(true, None), Some(92));
        assert_eq!(entry.download(false, None), Some(90));
        let qwen = setup_arguments(Some(&Bundle::new("Qwen3.8-Flash-Next", "Unsloth", "UD-IQ1_M")), Path::new("M"), Path::new("C"), None, true);
        assert!(!qwen.contains(&"--no-dspark".to_string()), "no DSpark to leave out: {qwen:?}");
    }

    #[test]
    fn a_bundle_is_shown_by_its_three_labels_and_says_who_made_it_and_who_quantized_it() {
        let list = format!(r#"{{"bundles":[{},{},
            {{"model":"Qwen3.8-Flash-Next","provider":"ISTA-DASLab","quant":"IQ2_XS","download_bytes":1,"runs":true}}]}}"#,
            listed("Qwen3.8-Flash-Next", "Unsloth", "UD-IQ1_M"), listed("DeepSeek-V4.1-Flash-1214", "ISTA-DASLab", "IQ2_XXS"));
        let entries = parse_list(&list, true).unwrap().entries;
        assert_eq!(names(&entries), ["Qwen3.8-Flash-Next · Unsloth · UD-IQ1_M", "DeepSeek-V4.1-Flash-1214 · ISTA-DASLab · IQ2_XXS", "Qwen3.8-Flash-Next · ISTA-DASLab · IQ2_XS"]);
        assert_eq!(entries[0].origin, "by Qwen, quantized by Unsloth");
        assert_eq!(entries[1].origin, "by DeepSeek, quantized by ISTA-DASLab");
        assert_eq!(entries[2].origin, "quantized by ISTA-DASLab", "a bundle with no creator says only who quantized it");
        assert_eq!(origin("Qwen", "ISTA-DASLab"), "by Qwen, quantized by ISTA-DASLab");
        assert_eq!(origin("", "Unsloth"), "quantized by Unsloth");
    }

    #[test]
    fn all_the_list_has_is_offered_unsloths_first() {
        let (qwen, deepseek) = ("Qwen3.8-Flash-Next", "DeepSeek-V4.1-Flash-1214");
        let list = format!(r#"{{"bundles":[{}]}}"#, [
            listed(deepseek, "ISTA-DASLab", "IQ2_XXS"), listed(deepseek, "ISTA-DASLab", "IQ2_XS"), listed(deepseek, "Unsloth", "UD-IQ2_XXS"), listed(deepseek, "Unsloth", "UD-IQ1_M"),
            listed(qwen, "ISTA-DASLab", "IQ3_S"), listed(qwen, "ISTA-DASLab", "IQ3_XXS"), listed(qwen, "ISTA-DASLab", "IQ2_XS"), listed(qwen, "ISTA-DASLab", "Q2_0"), listed(qwen, "Unsloth", "UD-IQ1_M"),
            listed("Qwen3.6-35B-A3B", "Unsloth", "UD-Q8_K_XL"),
            // (a list of a Straydog that does not say who quantized)
            format!(r#"{{"model":"{qwen}","quant":"Q2_0","download_bytes":1,"runs":true}}"#),
        ].join(","));
        let entries = parse_list(&list, true).unwrap().entries;
        // (a model Straydog lists that this app has never heard of needs nothing of it; one without a provider is an older Straydog's;
        // Unsloth's come first, each part in the list's order)
        assert_eq!(names(&entries), [
            "DeepSeek-V4.1-Flash-1214 · Unsloth · UD-IQ2_XXS", "DeepSeek-V4.1-Flash-1214 · Unsloth · UD-IQ1_M",
            "Qwen3.8-Flash-Next · Unsloth · UD-IQ1_M", "Qwen3.6-35B-A3B · Unsloth · UD-Q8_K_XL",
            "DeepSeek-V4.1-Flash-1214 · ISTA-DASLab · IQ2_XXS", "DeepSeek-V4.1-Flash-1214 · ISTA-DASLab · IQ2_XS",
            "Qwen3.8-Flash-Next · ISTA-DASLab · IQ3_S", "Qwen3.8-Flash-Next · ISTA-DASLab · IQ3_XXS", "Qwen3.8-Flash-Next · ISTA-DASLab · IQ2_XS", "Qwen3.8-Flash-Next · ISTA-DASLab · Q2_0"]);
        // one ISTA-DASLab's that Straydog recommends comes after Unsloth's, first of its own; and so with those short of graphics memory
        let recommended = listed(qwen, "ISTA-DASLab", "IQ3_XXS").replace(r#""runs":true"#, r#""runs":true,"recommended":true"#);
        let short = |provider: &str, quant: &str| listed(qwen, provider, quant).replace(r#""runs":true,"note":"n""#, r#""runs":false,"note":"needs 20 GiB of VRAM; this machine has 16 GiB""#);
        let list = format!(r#"{{"bundles":[{}]}}"#, [listed(qwen, "ISTA-DASLab", "IQ2_XS"), recommended, listed(qwen, "Unsloth", "UD-IQ1_M"), short("ISTA-DASLab", "IQ3_S"), short("Unsloth", "UD-IQ3_XXS")].join(","));
        assert_eq!(names(&parse_list(&list, true).unwrap().entries), [
            "Qwen3.8-Flash-Next · Unsloth · UD-IQ1_M", "Qwen3.8-Flash-Next · ISTA-DASLab · IQ3_XXS", "Qwen3.8-Flash-Next · ISTA-DASLab · IQ2_XS",
            "Qwen3.8-Flash-Next · Unsloth · UD-IQ3_XXS", "Qwen3.8-Flash-Next · ISTA-DASLab · IQ3_S"]);
    }

    #[test]
    fn a_pc_that_can_run_nothing_is_told_why_and_how() {
        let nothing = r#"{"machine":{"backend":"CUDA","gpus":[],"gpu_error":"CUDA driver version is insufficient for CUDA runtime version","ram_bytes":34359738368},"bundles":[
            {"model":"Qwen3.8-Flash-Next","provider":"ISTA-DASLab","creator":"Qwen","license":"Qwen Community License 1.0","license_url":"https://huggingface.co/Qwen/Qwen3.8-Flash-Next/blob/main/LICENSE","quant":"IQ2_XS","download_bytes":75000000000,"runs":false,"recommended":false,"fit":"no_gpu","note":"needs a GPU"}]}"#;
        assert_eq!(parse_list(nothing, false).unwrap().refusal, Some(Refusal::NoNvidia), "an AMD or Intel PC has no driver of NVIDIA's");
        let old = parse_list(nothing, true).unwrap();
        assert!(matches!(&old.refusal, Some(Refusal::Driver(said)) if said.contains("insufficient")), "{old:?}");
        assert!(old.refusal.unwrap().words().contains("newest driver"));
        assert!(old.entries.is_empty());
        let small = r#"{"machine":{"gpus":[{"ordinal":0,"name":"RTX 2060","total_bytes":6442450944,"free_bytes":5000000000}],"gpu_error":null,"ram_bytes":34359738368},"bundles":[
            {"model":"Qwen3.8-Flash-Next","provider":"ISTA-DASLab","creator":"Qwen","license":"Qwen Community License 1.0","license_url":"https://huggingface.co/Qwen/Qwen3.8-Flash-Next/blob/main/LICENSE","quant":"IQ3_S","download_bytes":1,"runs":false,"note":"needs 11 GiB of VRAM; this machine has 6 GiB"},
            {"model":"Qwen3.8-Flash-Next","provider":"ISTA-DASLab","creator":"Qwen","license":"Qwen Community License 1.0","license_url":"https://huggingface.co/Qwen/Qwen3.8-Flash-Next/blob/main/LICENSE","quant":"Q2_0","download_bytes":1,"runs":false,"note":"needs 10 GiB of VRAM; this machine has 6 GiB"},
            {"model":"DeepSeek-V4.1-Flash-1214","provider":"Unsloth","creator":"DeepSeek","license":"MIT","license_url":"https://huggingface.co/deepseek-ai/DeepSeek-V4.1-Flash-1214/blob/main/LICENSE","quant":"UD-IQ1_M","download_bytes":1,"runs":false,"note":"needs 30 GiB of VRAM; this machine has 6 GiB"}]}"#;
        let small = parse_list(small, true).unwrap();
        assert_eq!(small.refusal, Some(Refusal::TooLittleMemory { needs: "10 GiB".into(), has: "6 GiB".into() }), "the least it would take");
        assert_eq!(small.machine, "RTX 2060 (6 GB)  ·  32 GB of memory");
        // (a Straydog that measures what is free says so too)
        let free = r#"{"machine":{"gpus":[{"ordinal":0,"name":"RTX 5070 Ti","total_bytes":17066033152}],"ram_bytes":66126708736,"free_ram_bytes":30064771072},"bundles":[]}"#;
        assert_eq!(parse_list(free, true).unwrap().machine, "RTX 5070 Ti (16 GB)  ·  62 GB of memory, 28 GB free now");
    }

    /// A server that has the option lists it in its help as an option of its own at the start of a line; one that only talks of it, or lists another, does not.
    #[test]
    fn a_server_that_lists_the_option_is_the_one_that_takes_it() {
        let help = "Options:
  -m, --model <DIR>
      --keep-conversation
          Windows: with --keep-conversation the state is kept.
      --stop-on-stdin
";
        assert!(help_has(help, "--keep-conversation") && help_has(help, "--stop-on-stdin"));
        assert!(!help_has("  --model <DIR>
      --stop-on-stdin
          turn it on with --keep-conversation
", "--keep-conversation"));
        assert!(!server_takes(Path::new(r"C:\no\such\straydog.exe"), "--keep-conversation"));
    }

    /// The option reaches the engine's command line with the pipe it is stopped by, and without it neither is there.
    #[test]
    fn the_option_reaches_the_engine_with_the_pipe_it_is_stopped_by() {
        let on = engine_arguments(&Settings { keep_conversation: true, ..Settings::default() }, Path::new("D"));
        assert!(on.contains(&"--keep-conversation".to_string()) && on.contains(&"--stop-on-stdin".to_string()), "{on:?}");
        let off = engine_arguments(&Settings::default(), Path::new("D"));
        assert!(!off.iter().any(|argument| argument.contains("keep-conversation") || argument.contains("stop-on-stdin")), "{off:?}");
        // (the rest of the command line is the same)
        let rest: Vec<&String> = on.iter().filter(|argument| *argument != "--keep-conversation" && *argument != "--stop-on-stdin").collect();
        assert_eq!(rest, off.iter().collect::<Vec<_>>());
    }

    /// A stand-in for an engine that is stopped by a line on its input: it reads a line (as the engine reads `stop`) and ends, or, `stubborn`, goes on
    /// for half a minute whatever it is told.
    fn stoppable(stubborn: bool) -> (Child, ChildStdin) {
        let mut command = Command::new("cmd.exe");
        command.args(["/c", if stubborn { "ping -n 30 127.0.0.1 > nul" } else { "set /p line= & exit /b 0" }]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
        hidden(&mut command);
        let mut child = command.spawn().unwrap();
        let stop = child.stdin.take().unwrap();
        (child, stop)
    }

    /// A process held by a handle of the test's own, opened while it runs. Its id is not given to another process while the handle is held, and the handle
    /// tells the end of this process and of no other: Windows gives an ended process's id to the next ones soon, and a look by id alone (the task list) once
    /// found a process that came after it, while a build was starting processes beside the tests.
    struct Watched(windows_sys::Win32::Foundation::HANDLE);

    impl Watched {
        fn new(id: u32) -> Watched {
            use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};
            // SAFETY: a handle opened here, closed when this is dropped.
            let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, id) };
            assert!(!handle.is_null(), "the process {id} could not be opened");
            Watched(handle)
        }

        fn has_ended(&self) -> bool {
            use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
            use windows_sys::Win32::System::Threading::WaitForSingleObject;
            // SAFETY: the handle is open until this is dropped.
            unsafe { WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 }
        }
    }

    impl Drop for Watched {
        fn drop(&mut self) {
            // SAFETY: opened in `new`, closed once.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
        }
    }

    /// An engine that is asked to stop is waited for: it ends by itself, and is not killed (it exits with the code it chose, which a killed process does not); one
    /// that does not end within the limit is killed after the limit, and not before.
    #[test]
    fn a_graceful_stop_waits_for_the_engine_and_kills_it_after_the_limit() {
        if crate::in_container::cannot_run(crate::in_container::PROGRAMS) {
            return;
        }
        let (mut child, stop) = stoppable(false);
        let began = std::time::Instant::now();
        assert!(end_gracefully(&mut child, stop, Duration::from_secs(20)), "an engine that ends when told is waited for");
        assert!(began.elapsed() < Duration::from_secs(10), "{:?}", began.elapsed());
        assert_eq!(child.wait().unwrap().code(), Some(0), "it ended by itself");
        let (mut child, stop) = stoppable(true);
        let limit = Duration::from_millis(700);
        let began = std::time::Instant::now();
        assert!(!end_gracefully(&mut child, stop, limit), "an engine that does not end is not said to have");
        assert!(began.elapsed() >= limit && began.elapsed() < Duration::from_secs(10), "waited the limit, then killed it: {:?}", began.elapsed());
        let status = child.wait().unwrap();
        assert_ne!(status.code(), Some(0), "it was killed: {status:?}");
        // an engine that has gone already (its pipe broken) is no one to wait for
        let (mut child, stop) = stoppable(false);
        child.kill().unwrap();
        child.wait().unwrap();
        let began = std::time::Instant::now();
        assert!(!end_gracefully(&mut child, stop, Duration::from_secs(20)));
        assert!(began.elapsed() < Duration::from_secs(5));
    }

    /// Dropping an engine that keeps the conversation does not hold the window up: the end is waited for on a thread of its own, and `wait_for_endings` (the end
    /// of the app, what needs the engine gone) waits for it; an engine that is not to keep it is killed at once, as it was.
    #[test]
    fn a_dropped_engine_that_keeps_the_conversation_ends_on_its_own_and_is_waited_for() {
        if crate::in_container::cannot_run(crate::in_container::PROGRAMS) {
            return;
        }
        let (child, stop) = stoppable(false);
        let watched = Watched::new(child.id());
        let engine = Engine { child: Some(child), _job: None, stop: Some(stop), stop_limit: Duration::from_secs(20), not_held: None, said: Said::default(), exited: None, port: 0 };
        assert!(engine.stops_gracefully());
        let began = std::time::Instant::now();
        drop(engine);
        assert!(began.elapsed() < Duration::from_secs(2), "the drop waited {:?}", began.elapsed());
        wait_for_endings();
        assert!(watched.has_ended(), "it has ended by the time the app may go");
        // one that does not end: killed after the limit it was given
        let (child, stop) = stoppable(true);
        let engine = Engine { child: Some(child), _job: None, stop: Some(stop), stop_limit: Duration::from_millis(500), not_held: None, said: Said::default(), exited: None, port: 0 };
        let began = std::time::Instant::now();
        drop(engine);
        wait_for_endings();
        assert!(began.elapsed() >= Duration::from_millis(500) && began.elapsed() < Duration::from_secs(10), "{:?}", began.elapsed());
        // not asked to keep it: killed at once
        let (child, _) = stoppable(true);
        let engine = Engine { child: Some(child), _job: None, stop: None, stop_limit: ENGINE_STOP, not_held: None, said: Said::default(), exited: None, port: 0 };
        assert!(!engine.stops_gracefully());
        let began = std::time::Instant::now();
        drop(engine);
        assert!(began.elapsed() < Duration::from_secs(5), "{:?}", began.elapsed());
    }

    /// Two waits at once, as when a vision switch and then a setup each wait on a thread of their own for the engine they stopped: the second, begun while the
    /// first is waiting, waits as well for that engine, and returns only once it has ended (it was let go at once, while the engine still held its files and
    /// the card).
    #[test]
    fn a_second_wait_begun_while_the_first_is_waiting_waits_for_the_same_engine() {
        if crate::in_container::cannot_run(crate::in_container::PROGRAMS) {
            return;
        }
        let (child, stop) = stoppable(true);
        let watched = Watched::new(child.id());
        let engine = Engine { child: Some(child), _job: None, stop: Some(stop), stop_limit: Duration::from_millis(1500), not_held: None, said: Said::default(), exited: None, port: 0 };
        drop(engine);
        let first = std::thread::spawn(wait_for_endings);
        // (the first has begun to wait well before this: it is killed only after the limit)
        std::thread::sleep(Duration::from_millis(300));
        wait_for_endings();
        assert!(watched.has_ended(), "the second wait returned while the engine was still running");
        first.join().unwrap();
    }

    /// An engine stand-in: a program that writes `lines` to its error stream and exits with `code`, listened to as the engine is.
    fn stand_in(lines: &[&str], code: i32) -> Engine {
        let mut steps: Vec<String> = lines.iter().map(|line| format!("echo {line} 1>&2")).collect();
        steps.push(format!("exit /b {code}"));
        let mut command = Command::new("cmd.exe");
        command.args(["/c", &steps.join(" & ")]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
        hidden(&mut command);
        let mut child = command.spawn().unwrap();
        let said = child.stderr.take().map_or_else(Said::default, listen);
        Engine { child: Some(child), _job: None, stop: None, stop_limit: ENGINE_STOP, not_held: None, said, exited: None, port: 0 }
    }

    fn why_it_ended(lines: &[&str], code: i32) -> String {
        let mut engine = stand_in(lines, code);
        for _ in 0..100 {
            if let Some(why) = engine.ended() {
                return why;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the stand-in did not end");
    }

    /// An engine that panics is shown the panic and its message, and not the note about a backtrace that comes last; one that writes an error and ends is shown that, as before.
    #[test]
    fn an_engine_that_panicked_is_shown_why_and_not_the_note_that_follows() {
        let note = "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace";
        let now = why_it_ended(&["thread 'main' (4412) panicked at src\\main.rs:3:5:", "index out of bounds: the len is 3 but the index is 7", note], 101);
        assert_eq!(now, "thread 'main' (4412) panicked at src\\main.rs:3:5: index out of bounds: the len is 3 but the index is 7");
        let before = why_it_ended(&["Straydog loading", "thread 'main' panicked at src\\main.rs:3:5:", "no such expert", note], 101);
        assert_eq!(before, "thread 'main' panicked at src\\main.rs:3:5: no such expert");
        // a worker's panic, the engine going on after it
        let worker = why_it_ended(&["thread 'worker-1' (77) panicked at gpu.rs:9:1:", "CUDA out of memory", note, "worker 1 exited with code 101"], 1);
        assert!(worker.contains("CUDA out of memory") && !worker.contains("RUST_BACKTRACE"), "{worker}");
        // an error that main returns is one line, and is the reason as it was
        assert_eq!(why_it_ended(&["Straydog loading", "Error: no model in D:\\m"], 1), "Error: no model in D:\\m");
        assert_eq!(why_it_ended(&[], 3).starts_with("the engine ended ("), true, "nothing said");
    }

    #[test]
    fn only_the_last_lines_are_kept_and_the_note_is_never_the_reason() {
        let note = "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace".to_string();
        // the panic scrolled out, and its note alone is left: the line before it
        assert_eq!(why_it_said(&["the last thing it said".to_string(), note.clone()]).as_deref(), Some("the last thing it said"));
        assert_eq!(why_it_said(&[note.clone()]), None);
        assert_eq!(why_it_said(&[]), None);
        // the last panic of several, and a backtrace that is not cut by the note
        let two: Vec<String> = ["thread 'a' panicked at x.rs:1:1:", "first", "thread 'b' (2) panicked at y.rs:2:2:", "second", "stack backtrace:", "   0: frame"].map(String::from).to_vec();
        assert_eq!(why_it_said(&two).as_deref(), Some("thread 'b' (2) panicked at y.rs:2:2: second"));
        // the oldest form has its message on the line
        assert_eq!(why_it_said(&["thread 'main' panicked at 'boom', src/main.rs:3:5".to_string(), note]).as_deref(), Some("thread 'main' panicked at 'boom', src/main.rs:3:5"));
        // twenty lines are kept of thirty
        let many: Vec<String> = (1..=30).map(|at| format!("line {at}")).collect();
        let mut engine = stand_in(&many.iter().map(String::as_str).collect::<Vec<_>>(), 1);
        while engine.ended().is_none() {
            std::thread::sleep(Duration::from_millis(50));
        }
        let kept: Vec<String> = engine.said.lock().unwrap().lines.iter().cloned().collect();
        assert_eq!((kept.len(), kept.first().map(String::as_str), kept.last().map(String::as_str)), (LINES_KEPT, Some("line 11"), Some("line 30")));
    }

    /// Memory is shown as Windows shows it (units of 2^30, written GB), and the sizes of downloads as Straydog writes them (10^9).
    #[test]
    fn memory_is_counted_as_windows_counts_it() {
        let machine = |card: u64, ram: u64| parse_list(&format!(r#"{{"machine":{{"gpus":[{{"ordinal":0,"name":"Card","total_bytes":{card}}}],"ram_bytes":{ram}}},"bundles":[]}}"#), true).unwrap().machine;
        // as CUDA gives them: an 8 GiB card reads 8 GB (9 when divided by 10^9), and so on up
        assert_eq!(machine(8_585_216_000, 34_359_738_368), "Card (8 GB)  ·  32 GB of memory");
        for (card, wanted) in [(4_294_967_296u64, "4 GB"), (6_442_450_944, "6 GB"), (8_589_934_592, "8 GB"), (12_884_901_888, "12 GB"), (17_171_480_576, "16 GB"), (25_757_220_864, "24 GB")] {
            assert_eq!(machine(card, 1 << 34), format!("Card ({wanted})  ·  16 GB of memory"));
        }
        assert_eq!(memory_gb(34_359_738_368), "32 GB");
        assert_eq!(memory_gb(0), "0 GB");
        // a download is as Straydog says it: 75 GB is 75, and not 70
        assert_eq!(gb(75_000_000_000), "75 GB");
        assert_eq!(gb_file(1_800_000_000), "1.8 GB");
    }

    /// What Straydog 0.1.1 says on a 16 GB card: DeepSeek does not run. It is in the list after the rest, greyed and not recommended, with why,
    /// for whoever wants to try.
    #[test]
    fn a_model_short_of_graphics_memory_is_listed_after_the_rest_not_recommended() {
        let note = |needs: &str| format!("needs {needs} GiB of VRAM free, with what `auto` leaves for the desktop; this machine has 12.2 GiB for it");
        let list = format!(r#"{{"machine":{{"gpus":[{{"name":"RTX 5070 Ti","total_bytes":17179869184}}],"ram_bytes":66571993088}},"bundles":[
            {{"model":"DeepSeek-V4.1-Flash-1214","provider":"Unsloth","creator":"DeepSeek","license":"MIT","license_url":"https://huggingface.co/deepseek-ai/DeepSeek-V4.1-Flash-1214/blob/main/LICENSE","quant":"UD-IQ1_M","download_bytes":1,"runs":false,"fit":"too_little_vram","note":"{}"}},
            {{"model":"DeepSeek-V4.1-Flash-1214","provider":"Unsloth","creator":"DeepSeek","license":"MIT","license_url":"https://huggingface.co/deepseek-ai/DeepSeek-V4.1-Flash-1214/blob/main/LICENSE","quant":"UD-IQ2_XXS","download_bytes":1,"runs":false,"fit":"too_little_vram","note":"{}"}},
            {{"model":"Qwen3.8-Flash-Next","provider":"ISTA-DASLab","creator":"Qwen","license":"Qwen Community License 1.0","license_url":"https://huggingface.co/Qwen/Qwen3.8-Flash-Next/blob/main/LICENSE","quant":"IQ2_XS","download_bytes":1,"runs":true,"fit":"ram"}}]}}"#, note("16.9"), note("14.8"));
        let catalog = parse_list(&list, true).unwrap();
        let names: Vec<(&str, bool)> = catalog.entries.iter().map(|entry| (entry.name.as_str(), entry.runs)).collect();
        assert_eq!(names, [("Qwen3.8-Flash-Next · ISTA-DASLab · IQ2_XS", true), ("DeepSeek-V4.1-Flash-1214 · Unsloth · UD-IQ1_M", false), ("DeepSeek-V4.1-Flash-1214 · Unsloth · UD-IQ2_XXS", false)]);
        assert_eq!(catalog.refusal, None);
        assert!(catalog.entries[1].detail.contains("16.9 GiB") && catalog.entries[1].detail.contains("12.2 GiB") && !catalog.entries[1].detail.starts_with("Recommended"), "{}", catalog.entries[1].detail);
        // (and with nothing that runs, the least of it is the refusal's, in these words too; what is short is still there to try)
        let none = list.replace(r#""runs":true"#, &format!(r#""runs":false,"note":"{}""#, note("11.0")));
        let none = parse_list(&none, true).unwrap();
        assert_eq!(none.refusal, Some(Refusal::TooLittleMemory { needs: "11.0 GiB".into(), has: "12.2 GiB".into() }));
        assert_eq!(none.entries.len(), 3);
        // (one that needs a GPU this PC has not is not offered at all)
        let no_gpu = list.replace(&note("16.9"), "needs a GPU");
        assert_eq!(parse_list(&no_gpu, true).unwrap().entries.len(), 2);
    }

    #[test]
    fn a_setup_can_be_cancelled_with_all_it_started() {
        if crate::in_container::cannot_run(crate::in_container::PROGRAMS) {
            return;
        }
        let (lines, _seen) = std::sync::mpsc::channel();
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            flag.store(true, Ordering::Relaxed);
        });
        let started = std::time::Instant::now();
        // A command that would take a minute, through a shell, as what is started by what was started must end too.
        let args = ["/c", "ping", "-n", "60", "127.0.0.1"].map(String::from);
        let result = run_setup(Path::new("cmd.exe"), &args, &lines, &|| {}, &cancel);
        assert_eq!(result, Err("cancelled".to_string()));
        assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
    }

    #[test]
    fn progress_lines_are_told_from_the_rest() {
        assert_eq!(parse_setup_line("IQ2_XS: 1.5/68.0 GB"), SetupLine::Progress { stage: "IQ2_XS".into(), done: 1.5, total: 68.0 });
        assert_eq!(parse_setup_line("verified a: b"), SetupLine::Text("verified a: b".into()));
        assert_eq!(parse_setup_line("not enough space: 5/x GB"), SetupLine::Text("not enough space: 5/x GB".into()));
    }

    #[test]
    fn the_engine_is_started_with_this_apps_settings() {
        let settings = Settings { vram: Some(5.0), context: Some(262144), ..Settings::default() };
        let args = engine_arguments(&settings, Path::new("D"));
        assert!(args.windows(2).any(|pair| pair == ["--vram", "5"]), "{args:?}");
        assert!(args.windows(2).any(|pair| pair == ["--ctx-size", "262144"]), "{args:?}");
        assert!(args.windows(2).any(|pair| pair[0] == "--host" && pair[1] == "127.0.0.1"), "only this machine reaches it: {args:?}");
        let plain = engine_arguments(&Settings::default(), Path::new("D"));
        assert!(!plain.iter().any(|arg| arg == "--vram" || arg == "--ctx-size" || arg == "--expert-floor"), "speed first is off unless chosen");
        let fast = engine_arguments(&Settings { speed_first: true, ..Settings::default() }, Path::new("D"));
        assert!(fast.windows(2).any(|pair| pair == ["--expert-floor", "0.04"]), "{fast:?}");
    }

    #[test]
    fn setup_asks_nothing_and_writes_this_apps_file() {
        let args = setup_arguments(Some(&Bundle::new("Qwen3.8-Flash-Next", "ISTA-DASLab", "IQ2_XS")), Path::new("M"), Path::new("C"), None, true);
        assert_eq!(&args[..2], ["setup", "--yes"]);
        assert!(args.contains(&"--no-mtp".to_string()) && args.contains(&"IQ2_XS".to_string()));
        assert!(!args.contains(&"--mtp".to_string()), "left out: setup refuses both");
        let chosen = setup_arguments(None, Path::new("M"), Path::new("C"), Some(DrafterKind::Mtp), false);
        assert!(chosen.contains(&"--no-vision".to_string()), "left out when asked");
        assert!(!chosen.contains(&"--no-mtp".to_string()) && !chosen.contains(&"--quant".to_string()));
        assert!(!chosen.contains(&"--vision-only".to_string()), "only for a model already there");
    }

    /// The row on asks for the drafter whatever the graphics memory, with a bundle named and with Straydog's own choice; off, it is left out.
    #[test]
    fn the_drafter_is_asked_for_when_it_is_wanted_and_left_out_when_it_is_not() {
        let count = |args: &[String], option: &str| args.iter().filter(|arg| *arg == option).count();
        for bundle in [Some(Bundle::new("Qwen3.8-Flash-Next", "Unsloth", "UD-IQ1_S")), None] {
            let on = setup_arguments(bundle.as_ref(), Path::new("M"), Path::new("C"), Some(DrafterKind::Mtp), true);
            assert_eq!((count(&on, "--mtp"), count(&on, "--no-mtp"), count(&on, "--dflash")), (1, 0, 0), "{on:?}");
            let dflash2 = setup_arguments(bundle.as_ref(), Path::new("M"), Path::new("C"), Some(DrafterKind::Dflash2), true);
            assert_eq!((count(&dflash2, "--mtp"), count(&dflash2, "--no-mtp"), count(&dflash2, "--dflash")), (0, 0, 1), "{dflash2:?}");
            let off = setup_arguments(bundle.as_ref(), Path::new("M"), Path::new("C"), None, true);
            assert_eq!((count(&off, "--mtp"), count(&off, "--no-mtp"), count(&off, "--dflash")), (0, 1, 0), "{off:?}");
        }
    }

    #[test]
    fn an_option_is_in_a_help_when_it_has_a_line_of_its_own() {
        let old = "Options:\n      --no-vision           Leave out the vision encoder\n      --vision-only         Fetch only the vision encoder, for a model already set up: its shards are not\n                            read again\n      --no-mtp              Leave out the MTP drafter (Qwen3.8)\n  -y, --yes                 Ask nothing\n";
        assert!(!help_has(old, "--mtp"), "--no-mtp is another option");
        assert!(help_has(old, "--no-mtp") && help_has(old, "--yes"), "after a short form too");
        let new = format!("{old}      --mtp                 Get the MTP drafter (Qwen3.8) even where this machine's VRAM would leave it out\n");
        assert!(help_has(&new, "--mtp"));
        // a sentence that names an option is not the option
        assert!(!help_has("      --force  Set up; with --mtp or not\n", "--mtp"));
    }

    /// A Straydog is asked what its setup takes: a program that prints a help, here a batch file. `--mtp` stays for one that lists it, and goes for one that does not, which decides the
    /// drafter itself, as it always did; every other argument stays, and so do the arguments of a program that is not setup.
    #[test]
    fn an_option_an_older_straydog_does_not_know_is_not_passed_to_it() {
        let dir = crate::in_container::tempdir().unwrap();
        let program = |name: &str, lines: &[&str]| {
            let file = dir.path().join(format!("{name}.cmd"));
            std::fs::write(&file, format!("@echo off\r\n{}\r\n", lines.iter().map(|line| format!("echo {line}")).collect::<Vec<_>>().join("\r\n"))).unwrap();
            file
        };
        let old = program("old", &["Options:", "      --no-mtp    Leave out the MTP drafter", "      --force     With --quant"]);
        let new = program("new", &["Options:", "      --no-mtp    Leave out the MTP drafter", "      --mtp       Get the MTP drafter"]);
        let args = |drafter: bool| setup_arguments(Some(&Bundle::new("Qwen3.8-Flash-Next", "Unsloth", "UD-IQ1_S")), Path::new("M"), Path::new("C"), drafter.then_some(DrafterKind::Mtp), true);
        assert!(!setup_takes(&old, "--mtp") && setup_takes(&new, "--mtp") && setup_takes(&old, "--force"));
        let (for_old, for_new) = (for_this_straydog(&old, args(true)), for_this_straydog(&new, args(true)));
        assert!(!for_old.contains(&"--mtp".to_string()) && !for_old.contains(&"--no-mtp".to_string()), "setup's own rule: {for_old:?}");
        assert_eq!(for_old.len() + 1, for_new.len(), "only that one is gone");
        assert!(for_new.contains(&"--mtp".to_string()));
        assert_eq!(for_this_straydog(&old, args(false)), args(false), "--no-mtp is old enough for any Straydog");
        let alone = vec!["fetch-mtp".to_string(), "--model-draft".to_string(), "M".to_string()];
        assert_eq!(for_this_straydog(&old, alone.clone()), alone, "not a setup: nothing to ask");
        // a program that cannot be run takes nothing
        assert!(!setup_takes(&dir.path().join("none.exe"), "--mtp"));
        assert!(!has_fetch_dflash(&dir.path().join("none.exe")) && !has_fetch_dflash(&old) && !has_fetch_dflash(&new));
    }

    /// DFlash2 asked for, of each Straydog by what its help says: one whose setup lists `--dflash` gets it; one that fetches it alone sets the model up with no drafter and fetches it
    /// after; one older than DFlash2 gets MTP's as it did, or setup's own rule where it does not know `--mtp` either.
    #[test]
    fn dflash2_is_asked_for_as_each_straydog_can_get_it() {
        let dir = crate::in_container::tempdir().unwrap();
        let program = |name: &str, lines: &[&str]| {
            let file = dir.path().join(format!("{name}.cmd"));
            std::fs::write(&file, format!("@echo off\r\n{}\r\n", lines.iter().map(|line| format!("echo {line}")).collect::<Vec<_>>().join("\r\n"))).unwrap();
            file
        };
        let oldest = program("oldest", &["Commands:", "  setup       Set up a model", "  fetch-mtp   Build the MTP drafter alone", "Options:", "      --no-mtp    Leave out the MTP drafter"]);
        let mtp = program("mtp", &["Commands:", "  setup       Set up a model", "  fetch-mtp   Build the MTP drafter alone", "Options:", "      --no-mtp    Leave out the MTP drafter", "      --mtp       Get the MTP drafter"]);
        let fetches = program("fetches", &["Commands:", "  setup         Set up a model", "  fetch-mtp     Build the MTP drafter alone", "  fetch-dflash  Build the DFlash2 drafter alone", "Options:", "      --no-mtp    Leave out the MTP drafter", "      --mtp       Get the MTP drafter"]);
        let sets_up = program("sets-up", &["Commands:", "  setup         Set up a model", "  fetch-dflash  Build the DFlash2 drafter alone", "Options:", "      --no-mtp    Leave out the MTP drafter", "      --mtp       Get the MTP drafter", "      --dflash    Get the DFlash2 drafter"]);
        assert!(!has_fetch_dflash(&oldest) && !has_fetch_dflash(&mtp) && has_fetch_dflash(&fetches) && has_fetch_dflash(&sets_up));
        assert!(!setup_takes(&fetches, "--dflash") && setup_takes(&sets_up, "--dflash"));
        let asked = setup_arguments(Some(&Bundle::new("Qwen3.8-Flash-Next", "Unsloth", "UD-IQ1_S")), Path::new("M"), Path::new("C"), Some(DrafterKind::Dflash2), true);
        let drafter_of = |args: &[String]| args.iter().filter(|arg| ["--mtp", "--no-mtp", "--dflash"].contains(&arg.as_str())).cloned().collect::<Vec<_>>();
        let gets = |straydog: &Path| (drafter_of(&for_this_straydog(straydog, asked.clone())), dflash_after_setup(straydog, &asked));
        assert_eq!(gets(&sets_up), (vec!["--dflash".to_string()], false), "setup gets it itself");
        assert_eq!(gets(&fetches), (vec!["--no-mtp".to_string()], true), "the model with no drafter, and DFlash2 fetched after it");
        assert_eq!(gets(&mtp), (vec!["--mtp".to_string()], false), "MTP's, as before");
        assert_eq!(gets(&oldest), (Vec::<String>::new(), false), "setup's own rule, as before");
        let asked_len = asked.len();
        assert_eq!(for_this_straydog(&fetches, asked.clone()).len(), asked_len, "only the one is changed");
        // MTP asked for of a Straydog that fetches DFlash2 is MTP still, and nothing comes after it
        let mtp_asked = setup_arguments(None, Path::new("M"), Path::new("C"), Some(DrafterKind::Mtp), true);
        assert_eq!((drafter_of(&for_this_straydog(&fetches, mtp_asked.clone())), dflash_after_setup(&fetches, &mtp_asked)), (vec!["--mtp".to_string()], false));
        // nor after a setup with no drafter, or a run that is not a setup
        let none = setup_arguments(None, Path::new("M"), Path::new("C"), None, true);
        assert!(!dflash_after_setup(&fetches, &none));
        let alone = crate::drafter::fetch_arguments(DrafterKind::Dflash2, Path::new("D"));
        assert_eq!(for_this_straydog(&fetches, alone.clone()), alone);
        assert!(!dflash_after_setup(&fetches, &alone));
    }

    /// The conversion of DFlash2 counts values, as MTP's building does: it is said in percent, in the person's words, and the bar of a file alone follows it.
    #[test]
    fn building_dflash2_is_said_in_percent() {
        let alone = SetupTally::default();
        assert_eq!(stage_words("building DFlash2 drafter (Q8_0)"), "Building the faster-writing data (Q8_0)");
        let (fraction, words) = setup_progress("building DFlash2 drafter (Q8_0)", 0.25, 1.0, &alone);
        assert_eq!((fraction, words.as_str()), (0.25, "Building the faster-writing data (Q8_0): 25%"));
        let (_, words) = setup_progress("building the drafter", 3.0, 4.0, &alone);
        assert_eq!(words, "Building the faster-writing data: 75%", "MTP's as before, with no space where its stage names nothing more");
        // the download before it is in GB, as every download is
        let (_, words) = setup_progress("downloading model.safetensors", 0.6, 1.2, &alone);
        assert_eq!(words, "Downloading model.safetensors: 0.6 / 1.2 GB");
        assert!(matches!(parse_setup_line("building DFlash2 drafter (Q8_0): 120.5/481.0 GB"), SetupLine::Progress { ref stage, .. } if stage == "building DFlash2 drafter (Q8_0)"));
    }

    /// Of a Straydog that fetches DFlash2, Qwen3.8's bundles get it in place of MTP's, with its size where the list does not say it; DeepSeek's are as they were. The total is what is
    /// downloaded with the choices made.
    #[test]
    fn dflash2_is_offered_for_qwen_alone_with_what_it_takes_to_download() {
        let list = r#"{"machine": {"gpus": [], "ram_bytes": 0}, "bundles": [
            {"model": "Qwen3.8-Flash-Next", "provider": "Unsloth", "quant": "UD-IQ1_S", "runs": true, "recommended": true, "download_bytes": 20000000000,
             "extras": [{"name": "mtp", "download_bytes": 5000000000}, {"name": "vision", "download_bytes": 1000000000}]},
            {"model": "Qwen3.8-Flash-Next", "provider": "ISTA-DASLab", "quant": "IQ2_XS", "runs": true, "download_bytes": 20000000000,
             "extras": [{"name": "mtp", "download_bytes": 5000000000}, {"name": "dflash", "download_bytes": 1300000000}]},
            {"model": "DeepSeek-V4.1-Flash-1214", "provider": "Unsloth", "quant": "UD-IQ1_M", "runs": true, "download_bytes": 50000000000, "extras": [{"name": "vision", "download_bytes": 2000000000}]}]}"#;
        let mut catalog = parse_list(list, true).unwrap();
        let of = |catalog: &Catalog, quant: &str| catalog.entries.iter().find(|entry| entry.bundle.as_ref().is_some_and(|bundle| bundle.quant == quant)).cloned().unwrap();
        // as an older Straydog lists it: MTP's
        let (mtp, dflash2) = (Some(DrafterKind::Mtp), Some(DrafterKind::Dflash2));
        let before = of(&catalog, "UD-IQ1_S");
        assert_eq!((before.drafter(), before.drafter_download(DrafterKind::Mtp)), (mtp, Some(5_000_000_000)));
        assert_eq!(before.download(true, mtp), Some(20_000_000_000));
        assert_eq!(before.download(true, None), Some(15_000_000_000), "as it was without the drafter");
        assert_eq!(before.download(false, None), Some(14_000_000_000));
        offer_dflash2(&mut catalog);
        let qwen = of(&catalog, "UD-IQ1_S");
        assert_eq!((qwen.drafter(), qwen.drafter_download(DrafterKind::Dflash2)), (dflash2, Some(crate::drafter::DFLASH2_DOWNLOAD_BYTES)), "its size where the list does not say it");
        assert_eq!(gb_file(qwen.drafter_download(DrafterKind::Dflash2).unwrap()), "1.2 GB");
        assert_eq!(qwen.download(true, dflash2), Some(15_000_000_000 + crate::drafter::DFLASH2_DOWNLOAD_BYTES), "MTP's is not fetched, DFlash2's is");
        assert_eq!(qwen.download(true, mtp), Some(20_000_000_000), "MTP's, chosen in its place");
        assert_eq!(qwen.download(true, None), Some(15_000_000_000));
        // (the list's total counts the extras setup adds by default, MTP's and the vision file's, and not DFlash2's, as `setup --list` writes it)
        let listed = of(&catalog, "IQ2_XS");
        assert_eq!((listed.drafter(), listed.drafter_download(DrafterKind::Dflash2)), (dflash2, Some(1_300_000_000)), "as the list says it");
        assert_eq!(listed.download(true, dflash2), Some(16_300_000_000), "MTP's taken out of the total, and DFlash2's added");
        assert_eq!(listed.download(true, mtp), Some(20_000_000_000));
        assert_eq!(listed.download(true, None), Some(15_000_000_000), "neither");
        let deepseek = of(&catalog, "UD-IQ1_M");
        assert_eq!((deepseek.drafter(), deepseek.dflash), (None, false), "no drafter for another model");
        assert_eq!((deepseek.download(true, mtp), deepseek.download(false, mtp)), (Some(50_000_000_000), Some(48_000_000_000)));
        // Straydog's own choice may be Qwen3.8: DFlash2 is fetched after it only then
        let mut chosen = Catalog { entries: parse_catalog(""), ..Catalog::default() };
        assert_eq!(chosen.entries[0].drafter(), None);
        offer_dflash2(&mut chosen);
        assert_eq!(chosen.entries[0].drafter(), dflash2);
        assert_eq!(chosen.entries[0].download(true, dflash2), None, "it is not known what it takes");
    }

    #[test]
    fn loading_reads_in_a_line() {
        assert_eq!(progress_text(&json!({"stage": "weights", "done": 1, "total": 4})), "weights 25%");
        assert_eq!(progress_text(&json!(null)), "loading");
    }

    /// An engine at a free port that answers `/health` as `script` says (its loading, then ready), one answer for each connection, each on a thread of its own so that a close it never
    /// hears blocks no other. When the script is over it stops listening, and what comes next is refused. The connections it took are counted.
    ///
    /// (A failed poll is not made with this: on this machine the loopback has a filter that reads the traffic, which turns an answer that is no answer, or a connection that is dropped, into a
    /// page of its own or into a reset that comes or does not. A poll that fails is scripted in `wait_until_ready` below, and a refused connection is a real one.)
    fn engine_that_answers(script: Vec<Health>) -> (Client, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let taken = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = taken.clone();
        std::thread::spawn(move || {
            for step in script {
                let Ok((mut stream, _)) = listener.accept() else { return };
                counted.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let (mut head, mut block) = (Vec::new(), [0u8; 4096]);
                    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                        match stream.read(&mut block) {
                            Ok(0) | Err(_) => return,
                            Ok(count) => head.extend_from_slice(&block[..count]),
                        }
                    }
                    let body = match step {
                        Health::Loading(progress) => json!({"status": "loading", "progress": progress}).to_string(),
                        _ => json!({"status": "ok"}).to_string(),
                    };
                    let _ = stream.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes());
                    // (the client closes first)
                    while matches!(stream.read(&mut block), Ok(count) if count > 0) {}
                });
            }
        });
        (client(port), taken)
    }

    const STOPPED_ANSWERING: &str = "the engine stopped answering: /log shows why, and writing again tries once more";

    fn loading() -> Health {
        Health::Loading(json!({"stage": "weights", "done": 1, "total": 4}))
    }

    /// `wait_until_ready` over a list of what each ask comes to, with no pause: what it comes to, and how many asks were made.
    fn waited_over(asks: Vec<Result<Health, String>>) -> (Result<(), String>, usize, Vec<String>) {
        let (mut asks, mut made, mut said) = (asks.into_iter(), 0, Vec::new());
        let result = wait_until_ready(&mut || { made += 1; asks.next().expect("asked after the list was over") }, Duration::ZERO, false, INITIAL_REACH_LIMIT, &|| true, &mut |line| said.push(line));
        (result, made, said)
    }

    #[test]
    fn once_the_engine_has_answered_one_or_two_failed_polls_in_a_row_do_not_end_the_wait_and_an_answer_clears_the_count() {
        let failed = || Err("no answer".to_string());
        // (four failed polls in all, but never three in a row)
        let (result, made, _) = waited_over(vec![Ok(loading()), failed(), failed(), Ok(loading()), failed(), failed(), Ok(Health::Ready)]);
        assert_eq!((result, made), (Ok(()), 7));
    }

    #[test]
    fn three_failed_polls_in_a_row_after_the_engine_has_answered_end_the_wait_and_it_asks_no_more() {
        let failed = || Err("no answer".to_string());
        let (result, made, _) = waited_over(vec![Ok(loading()), failed(), failed(), failed()]);
        assert_eq!((result, made), (Err(t(STOPPED_ANSWERING).to_string()), 4));
    }

    #[test]
    fn before_the_engine_has_answered_no_number_of_failed_polls_ends_the_wait() {
        let failed = || Err("no answer".to_string());
        let (result, made, said) = waited_over(vec![failed(), failed(), failed(), failed(), failed(), Ok(Health::Ready)]);
        assert_eq!((result, made), (Ok(()), 6));
        assert_eq!(said, vec![t("starting the engine").to_string(); 5], "it says it is starting, as it did");
    }

    #[test]
    fn an_engine_that_answers_loading_and_then_ready_is_waited_for_over_a_real_connection() {
        let (client, taken) = engine_that_answers(vec![loading(), loading(), Health::Ready]);
        assert_eq!(wait_ready(&client, &|| true, &mut |_| {}), Ok(()));
        assert_eq!(taken.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn an_engine_that_has_answered_and_then_stops_listening_ends_the_wait_in_a_moment() {
        let (client, _) = engine_that_answers(vec![loading()]);
        let started = std::time::Instant::now();
        assert_eq!(wait_ready(&client, &|| true, &mut |_| {}), Err(t(STOPPED_ANSWERING).to_string()));
        // (three refused connections and the pauses between them: seconds, as a refused connection takes a couple of seconds to be said on Windows; not the minute of three silent polls)
        assert!(started.elapsed() < Duration::from_secs(30), "{:?}", started.elapsed());
    }

    #[test]
    fn expert_keep_and_parallel_validation_and_arguments() {
        // Model-specific bounds for --expert-keep
        assert_eq!(effective_expert_keep(Some(480), Some("Qwen3.8-Flash-Next")), Some(480));
        assert_eq!(effective_expert_keep(Some(256), Some("Qwen3.8-Flash-Next")), Some(256));
        assert_eq!(effective_expert_keep(Some(512), Some("Qwen3.8-Flash-Next")), None, "full expert count omits flag");
        assert_eq!(effective_expert_keep(Some(255), Some("Qwen3.8-Flash-Next")), None, "below min rejected");
        assert_eq!(effective_expert_keep(Some(320), Some("DeepSeek-V4.1-Flash-1214")), Some(320));
        assert_eq!(effective_expert_keep(Some(384), Some("DeepSeek-V4.1-Flash-1214")), None, "DeepSeek max omits flag");
        assert_eq!(effective_expert_keep(Some(480), Some("DeepSeek-V4.1-Flash-1214")), None, "Qwen3.8 preset out of DeepSeek range");
        assert_eq!(effective_expert_keep(Some(320), Some("Qwen4-35B-A3B")), None, "unsupported model never gets --expert-keep");
        assert_eq!(effective_expert_keep(Some(320), Some(crate::drafter::MUSE_GLIMMER)), None);
        assert_eq!(effective_expert_keep(Some(320), None), None);

        // --parallel validation
        assert_eq!(valid_parallel(None), None);
        assert_eq!(valid_parallel(Some("  ")), None);
        assert_eq!(valid_parallel(Some("AUTO")), Some("auto".into()));
        assert_eq!(valid_parallel(Some("1")), Some("1".into()));
        assert_eq!(valid_parallel(Some("4")), Some("4".into()));
        assert_eq!(valid_parallel(Some("16")), Some("16".into()));
        assert_eq!(valid_parallel(Some("0")), None);
        assert_eq!(valid_parallel(Some("17")), None);
        assert_eq!(valid_parallel(Some("bogus")), None);

        // engine_arguments emits --expert-keep only for the installed model in engine.toml, and --parallel when valid
        let dir = crate::in_container::tempdir().unwrap();
        std::fs::write(
            config_path(dir.path()),
            "model = 'D:\\m\\Qwen3.8'\nmodel_name = \"Qwen3.8-Flash-Next\"\nprovider = \"Unsloth\"\nquant = \"UD-IQ2_XS\"\n",
        )
        .unwrap();
        let mut s = Settings { parallel: Some("2".into()), ..Settings::default() };
        s.set_expert_keep_for("Qwen3.8-Flash-Next", Some(480));
        let args = engine_arguments(&s, dir.path());
        assert!(args.windows(2).any(|w| w == ["--expert-keep", "480"]), "{args:?}");
        assert!(args.windows(2).any(|w| w == ["--parallel", "2"]), "{args:?}");

        // Switching engine.toml to an unsupported model prevents --expert-keep even if Qwen's setting is stored
        std::fs::write(
            config_path(dir.path()),
            "model = 'D:\\m\\Muse'\nmodel_name = \"Muse-Glimmer-1.5-30B\"\nprovider = \"Unsloth\"\nquant = \"UD-Q4_K_XL\"\n",
        )
        .unwrap();
        let muse_args = engine_arguments(&s, dir.path());
        assert!(!muse_args.iter().any(|a| a == "--expert-keep"), "{muse_args:?}");

        // Older v0.1.34 straydog.exe (has --expert-keep, no --parallel) must NOT receive --expert-keep for Qwen3.8,
        // while DeepSeek-V4.1-Flash-1214 still receives it; v0.1.35 (has --parallel) enables both.
        let fake_0134 = dir.path().join("straydog_0134.cmd");
        std::fs::write(&fake_0134, "@echo off\r\necho       --expert-keep ^<EXPERTS^>  DeepSeek only\r\necho       --expert-floor ^<W^>\r\n").unwrap();
        let fake_0135 = dir.path().join("straydog_0135.cmd");
        std::fs::write(&fake_0135, "@echo off\r\necho       --expert-keep ^<EXPERTS^>  DeepSeek and Qwen\r\necho       --parallel ^<MODE^>  Concurrent slots\r\n").unwrap();

        assert!(!server_supports_expert_keep(&fake_0134, Some("Qwen3.8-Flash-Next")));
        assert!(server_supports_expert_keep(&fake_0134, Some("DeepSeek-V4.1-Flash-1214")));
        assert!(server_supports_expert_keep(&fake_0135, Some("Qwen3.8-Flash-Next")));
        assert!(server_supports_expert_keep(&fake_0135, Some("DeepSeek-V4.1-Flash-1214")));

        std::fs::write(
            config_path(dir.path()),
            "model = 'D:\\m\\Qwen3.8'\nmodel_name = \"Qwen3.8-Flash-Next\"\nprovider = \"Unsloth\"\nquant = \"UD-IQ2_XS\"\n",
        )
        .unwrap();
        let res_34 = resolved_settings_for(&fake_0134, &s, dir.path());
        assert!(res_34.expert_keep.is_empty(), "v0.1.34 must drop Qwen3.8 --expert-keep");
        assert_eq!(res_34.parallel, None, "v0.1.34 must drop --parallel");
        let res_35 = resolved_settings_for(&fake_0135, &s, dir.path());
        assert_eq!(res_35.expert_keep_for(Some("Qwen3.8-Flash-Next")), Some(480));
        assert_eq!(res_35.parallel.as_deref(), Some("2"));

        // New UI strings all have Japanese translations
        for key in [
            "All",
            "Auto",
            "Experts kept",
            "Experts kept ({0})",
            "Concurrent requests",
            "Concurrent requests ({0})",
            "Concurrent requests ({0} active)",
            "Leaves out rarely used experts to save graphics memory and read prompts faster; answers may change slightly. Takes effect when the engine starts again.",
            "Concurrent request slots (Auto adapts to free graphics memory; fixed counts may split conversation length or fall back to 1 when memory is tight). Takes effect when the engine starts again.",
        ] {
            assert!(crate::lang::has_japanese(key), "missing Japanese translation for {key}");
        }
    }

    #[test]
    fn muse_glimmer_and_nemochonk_catalog_downloads_and_setup_arguments() {
        let json = r#"{
            "machine": {"gpus": [{"name": "RTX 5070 Ti", "total_bytes": 17066360832}], "ram_bytes": 66126708736},
            "bundles": [
                {
                    "model": "Muse-Glimmer-1.5-30B",
                    "provider": "Unsloth",
                    "quant": "UD-Q4_K_XL",
                    "creator": "Meta",
                    "license": "Apache-2.0",
                    "license_url": "https://huggingface.co/meta-models/Muse-Glimmer-1.5-30B",
                    "download_bytes": 19625558432,
                    "disk_bytes": 19780116896,
                    "extras": [
                        {"name": "dflash", "purpose": "faster replies", "download_bytes": 1883987232},
                        {"name": "vision", "purpose": "image input", "download_bytes": 2055298080}
                    ],
                    "mtp_in_model": false,
                    "context": 262144,
                    "context_max": 1048576,
                    "fit": "ram",
                    "runs": true,
                    "note": "fits",
                    "recommended": false
                },
                {
                    "model": "NemoChonk-Nano-95B-A7B-Preview",
                    "provider": "Unsloth",
                    "quant": "UD-Q4_K_XL",
                    "creator": "Mistral AI",
                    "license": "Mistral-5",
                    "license_url": "https://huggingface.co/mistralai/NemoChonk-Nano-95B-A7B-Preview/blob/main/LICENSE.md",
                    "download_bytes": 60252853984,
                    "disk_bytes": 60727305952,
                    "extras": [
                        {"name": "mtp", "purpose": "faster replies", "download_bytes": 3530492736},
                        {"name": "vision", "purpose": "image input", "download_bytes": 3339516384}
                    ],
                    "mtp_in_model": false,
                    "context": 262144,
                    "context_max": 1048576,
                    "fit": "drive",
                    "runs": true,
                    "note": "fits",
                    "recommended": false
                }
            ]
        }"#;
        let mut catalog = parse_list(json, true).unwrap();
        offer_dflash2(&mut catalog);
        let muse = catalog.entries.iter().find(|e| e.bundle.as_ref().and_then(|b| b.model.as_deref()) == Some(crate::drafter::MUSE_GLIMMER)).unwrap();
        assert!(muse.dflash && muse.dflash_bundled);
        assert_eq!(muse.drafter(), Some(DrafterKind::Dflash2));
        // Bundled DFlash2 is already included in download_bytes: never double-counted when enabled, subtracted when disabled.
        assert_eq!(muse.download(true, Some(DrafterKind::Dflash2)), Some(19_625_558_432));
        assert_eq!(muse.download(true, None), Some(19_625_558_432 - 1_883_987_232));
        assert_eq!(muse.download(false, None), Some(19_625_558_432 - 1_883_987_232 - 2_055_298_080));

        let muse_on = setup_arguments(muse.bundle.as_ref(), Path::new("M"), Path::new("C"), Some(DrafterKind::Dflash2), true);
        assert!(!muse_on.iter().any(|a| a == "--no-dflash" || a == "--no-mtp"), "{muse_on:?}");
        let muse_off = setup_arguments(muse.bundle.as_ref(), Path::new("M"), Path::new("C"), None, true);
        assert!(muse_off.iter().any(|a| a == "--no-dflash") && !muse_off.iter().any(|a| a == "--no-mtp"), "{muse_off:?}");
        // Carrying over Pick::Mtp from Qwen onto Muse-Glimmer maps to DFlash2 instead of unsupported MTP.
        assert_eq!(muse.resolve_pick(crate::drafter::Pick::Mtp), Some(DrafterKind::Dflash2));
        assert_eq!(muse.resolve_pick(crate::drafter::Pick::Off), None);
        // Auto-choice (`bundle = None`) with drafter off passes `--no-mtp`, `--no-dflash`, and `--no-dspark`.
        let auto_off = setup_arguments(None, Path::new("M"), Path::new("C"), None, true);
        assert!(
            auto_off.iter().any(|a| a == "--no-mtp")
                && auto_off.iter().any(|a| a == "--no-dflash")
                && auto_off.iter().any(|a| a == "--no-dspark"),
            "{auto_off:?}"
        );
        // Legacy `parse_catalog` auto-choice entry (`bundle: None`) still resolves `Pick::Recommended` to `Some(...)`.
        let auto_entry = parse_catalog("").into_iter().next().unwrap();
        assert!(auto_entry.bundle.is_none());
        assert!(auto_entry.resolve_pick(crate::drafter::Pick::Recommended).is_some());
        assert_eq!(auto_entry.resolve_pick(crate::drafter::Pick::Off), None);

        let nemo = catalog.entries.iter().find(|e| e.bundle.as_ref().and_then(|b| b.model.as_deref()) == Some(crate::drafter::NEMOCHONK)).unwrap();
        assert!(!nemo.dflash && !nemo.dflash_bundled);
        assert_eq!(nemo.drafter(), Some(DrafterKind::Mtp));
        assert_eq!(nemo.download(true, Some(DrafterKind::Mtp)), Some(60_252_853_984));
        assert_eq!(nemo.download(true, None), Some(60_252_853_984 - 3_530_492_736));
        let nemo_off = setup_arguments(nemo.bundle.as_ref(), Path::new("N"), Path::new("C"), None, true);
        assert!(nemo_off.iter().any(|a| a == "--no-mtp") && !nemo_off.iter().any(|a| a == "--no-dflash"), "{nemo_off:?}");
    }

    #[test]
    fn qwen4_ja_lora_argument_is_passed_only_when_enabled_for_qwen4_and_file_exists() {
        let dir = crate::in_container::tempdir().unwrap();
        let model_dir = dir.path().join("Qwen4-35B-A3B").join("Unsloth-UD-Q4_K_XL");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(
            config_path(dir.path()),
            format!("model = '{}'\nmodel_name = \"Qwen4-35B-A3B\"\nprovider = \"Unsloth\"\nquant = \"UD-Q4_K_XL\"\n", model_dir.display()),
        ).unwrap();

        let enabled = Settings { qwen4_ja_lora: true, ..Settings::default() };
        // Missing LoRA file on disk must not pass `--lora`.
        let without_file = engine_arguments(&enabled, dir.path());
        assert!(!without_file.iter().any(|arg| arg == "--lora"), "{without_file:?}");

        // Present LoRA file beside the model passes `--lora <path>` when enabled, and omits it when disabled.
        let lora_file = crate::lora::target_path(&model_dir);
        std::fs::create_dir_all(lora_file.parent().unwrap()).unwrap();
        std::fs::write(&lora_file, b"gguf").unwrap();
        let with_file = engine_arguments(&enabled, dir.path());
        assert!(
            with_file.windows(2).any(|pair| pair[0] == "--lora" && pair[1] == lora_file.display().to_string()),
            "{with_file:?}"
        );
        let disabled = Settings { qwen4_ja_lora: false, ..Settings::default() };
        let when_off = engine_arguments(&disabled, dir.path());
        assert!(!when_off.iter().any(|arg| arg == "--lora"), "{when_off:?}");

        // Non-Qwen4 models never receive the Qwen4 Japanese-fix LoRA.
        std::fs::write(
            config_path(dir.path()),
            format!("model = '{}'\nmodel_name = \"Qwen3.8-Flash-Next\"\nprovider = \"Unsloth\"\nquant = \"UD-IQ1_S\"\n", model_dir.display()),
        ).unwrap();
        let other_model = engine_arguments(&enabled, dir.path());
        assert!(!other_model.iter().any(|arg| arg == "--lora"), "{other_model:?}");
    }
}
