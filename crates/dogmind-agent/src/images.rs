//! Pictures in a conversation. The bytes are files in the session's own folder and a message names them: a session file stays small, and
//! a picture goes out the same bytes every time, as the local engine reuses its prefix by each picture's digest. A picture is looked at
//! when it is attached, made smaller only if the provider allows no larger, once, and never encoded again after that.

use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::message::{ImageRef, Message};

/// What the local engine takes, in bytes and in pixels: nothing past this is read by anyone, so nothing past it is decoded. The card in the window holds to the same.
pub const MOST_BYTES: usize = 32 << 20;
pub const MOST_PIXELS: u64 = 64 << 20;
/// How many times a picture still too heavy is made smaller, by three quarters.
const SHRINKS: u32 = 6;
const JPEG_QUALITY: u8 = 85;

// What a person reads when a file is refused. English here as all the agent's words; `lang` in the app has each in Japanese.
pub const NOT_A_PICTURE: &str = "This file is not a picture that can be attached: PNG, JPEG, WebP and GIF can.";
pub const DAMAGED: &str = "This picture cannot be read: the file is damaged or cut short.";
pub const TOO_LARGE: &str = "This picture is too large to attach: at most 32 MB and 64 million pixels.";
pub const UNREADABLE_FILE: &str = "This file could not be opened.";
pub const NOT_SAVED: &str = "The picture could not be saved with the session, so nothing was sent.";
/// Every message above, for the test that each has its Japanese.
pub const WORDS: [&str; 5] = [NOT_A_PICTURE, DAMAGED, TOO_LARGE, UNREADABLE_FILE, NOT_SAVED];

/// What a provider takes of a picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageLimit {
    /// The longest side, in pixels.
    pub side: u32,
    pub bytes: usize,
}

impl ImageLimit {
    /// The services that make a picture smaller themselves take much, and the local engine does too.
    pub const WIDE: ImageLimit = ImageLimit { side: 8000, bytes: 20 << 20 };
}

/// A picture that has been looked at and can be sent: it holds its bytes, so that a pasted one needs no file and a file may go away after attaching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub name: String,
    pub bytes: Vec<u8>,
    pub media_type: String,
    pub width: u32,
    pub height: u32,
}

fn media_type_of(format: ImageFormat) -> Option<&'static str> {
    match format {
        ImageFormat::Png => Some("image/png"),
        ImageFormat::Jpeg => Some("image/jpeg"),
        ImageFormat::WebP => Some("image/webp"),
        ImageFormat::Gif => Some("image/gif"),
        _ => None,
    }
}

fn extension_of(media_type: &str) -> &'static str {
    match media_type {
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "png",
    }
}

/// The whole picture, as a check that it is one: a GIF's first frame. Turned as its EXIF orientation says (a phone's photo is stored as the sensor saw it, and shown upright by
/// the orientation it carries, which a copy made here would lose).
fn decode(bytes: &[u8], format: ImageFormat) -> Result<DynamicImage, String> {
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MOST_PIXELS * 8);
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(|_| DAMAGED.to_string())?;
    // (what a header says, before any of it is decoded: a few kilobytes can declare a picture that takes gigabytes)
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > MOST_PIXELS {
        return Err(TOO_LARGE.to_string());
    }
    let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut picture = DynamicImage::from_decoder(decoder).map_err(|_| DAMAGED.to_string())?;
    picture.apply_orientation(orientation);
    Ok(picture)
}

/// A picture decoded to be looked at, by anyone who does (the card in the window too): turned as its orientation says, and within what is read of any picture.
pub fn decode_picture(bytes: &[u8]) -> Result<DynamicImage, String> {
    if bytes.len() > MOST_BYTES {
        return Err(TOO_LARGE.to_string());
    }
    let format = image::guess_format(bytes).map_err(|_| NOT_A_PICTURE.to_string())?;
    decode(bytes, format)
}

/// A picture from what was pasted or dropped. A plain message when it cannot be one.
pub fn attach_bytes(name: &str, bytes: Vec<u8>) -> Result<Attachment, String> {
    if bytes.len() > MOST_BYTES {
        return Err(TOO_LARGE.to_string());
    }
    let format = image::guess_format(&bytes).map_err(|_| NOT_A_PICTURE.to_string())?;
    let media_type = media_type_of(format).ok_or(NOT_A_PICTURE)?;
    let picture = decode(&bytes, format)?;
    if u64::from(picture.width()) * u64::from(picture.height()) > MOST_PIXELS {
        return Err(TOO_LARGE.to_string());
    }
    Ok(Attachment { name: name.to_string(), media_type: media_type.to_string(), width: picture.width(), height: picture.height(), bytes })
}

/// A picture from a file. A plain message when it cannot be one.
pub fn attach_file(path: &Path) -> Result<Attachment, String> {
    let size = std::fs::metadata(path).map_err(|_| UNREADABLE_FILE.to_string())?.len();
    if size > MOST_BYTES as u64 {
        return Err(TOO_LARGE.to_string());
    }
    let bytes = std::fs::read(path).map_err(|_| UNREADABLE_FILE.to_string())?;
    attach_bytes(&path.file_name().map_or(String::new(), |name| name.to_string_lossy().into_owned()), bytes)
}

/// By its first bytes, whatever the file is called.
pub fn is_picture(path: &Path) -> bool {
    let mut head = [0u8; 32];
    let Ok(mut file) = std::fs::File::open(path) else { return false };
    let Ok(count) = file.read(&mut head) else { return false };
    image::guess_format(&head[..count]).ok().and_then(media_type_of).is_some()
}

/// Copies of what the person attached, as they were, in a folder commands can read: a model can put one in the workspace for a page to show,
/// which it could not from the session's own folder. Named by the session and their place in the message, with a name a command line takes
/// as it is. Copies older than a week go as new ones come.
pub fn copies_for_commands(folder: &Path, session: &str, pictures: &[Attachment]) -> Vec<PathBuf> {
    // (the folder is in the sandbox's temp, where a program can make a junction: nothing is made or written through one)
    let temp = folder.parent().unwrap_or(folder);
    if crate::temp_writes::folder_for(temp, folder).is_err() {
        return Vec::new();
    }
    let week = std::time::Duration::from_secs(7 * 24 * 3600);
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        if entry.metadata().ok().and_then(|data| data.modified().ok()).and_then(|when| when.elapsed().ok()).is_some_and(|age| age > week) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let plain = |text: &str| text.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '-' }).collect::<String>();
    let mut written = Vec::new();
    for (at, picture) in pictures.iter().enumerate() {
        let stem = Path::new(&picture.name).file_stem().map(|stem| plain(&stem.to_string_lossy())).filter(|stem| stem.chars().any(|c| c.is_ascii_alphanumeric())).unwrap_or_else(|| "picture".to_string());
        let path = folder.join(format!("{}-{}-{stem}.{}", plain(session), at + 1, extension_of(&picture.media_type)));
        if crate::temp_writes::write(temp, &path, &picture.bytes).is_ok() {
            written.push(path);
        }
    }
    written
}

/// The folder a session keeps its pictures in: beside its file, and deleted with it.
pub fn folder_of(session: &Path) -> PathBuf {
    session.with_extension("images")
}

/// Where a message's picture is on this computer, to show it.
pub fn file_of(session: &Path, image: &ImageRef) -> PathBuf {
    folder_of(session).join(&image.file)
}

/// As the provider will take it: the very bytes when they fit, and otherwise smaller, as a PNG, or as a JPEG when that is what it was or a PNG is still too heavy.
fn fitted(picture: &Attachment, limit: ImageLimit) -> Result<(Vec<u8>, String, u32, u32), String> {
    if picture.width.max(picture.height) <= limit.side && picture.bytes.len() <= limit.bytes {
        return Ok((picture.bytes.clone(), picture.media_type.clone(), picture.width, picture.height));
    }
    let format = image::guess_format(&picture.bytes).map_err(|_| NOT_A_PICTURE.to_string())?;
    let mut shown = decode(&picture.bytes, format)?;
    if shown.width().max(shown.height()) > limit.side {
        shown = shown.resize(limit.side, limit.side, image::imageops::FilterType::Lanczos3);
    }
    let encode = |image: &DynamicImage, as_jpeg: bool| -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        if as_jpeg {
            let flat = image.to_rgb8();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY).encode_image(&flat).map_err(|_| DAMAGED.to_string())?;
        } else {
            image.write_to(&mut Cursor::new(&mut out), ImageFormat::Png).map_err(|_| DAMAGED.to_string())?;
        }
        Ok(out)
    };
    let mut as_jpeg = picture.media_type == "image/jpeg";
    let mut bytes = encode(&shown, as_jpeg)?;
    if bytes.len() > limit.bytes && !as_jpeg {
        as_jpeg = true;
        bytes = encode(&shown, true)?;
    }
    for _ in 0..SHRINKS {
        if bytes.len() <= limit.bytes {
            break;
        }
        shown = shown.resize((shown.width() * 3 / 4).max(1), (shown.height() * 3 / 4).max(1), image::imageops::FilterType::Lanczos3);
        bytes = encode(&shown, true)?;
    }
    if bytes.len() > limit.bytes {
        return Err(TOO_LARGE.to_string());
    }
    Ok((bytes, if as_jpeg { "image/jpeg" } else { "image/png" }.to_string(), shown.width(), shown.height()))
}

/// Into the session's folder, by what is in it: the same picture twice is one file, so it stays the same bytes. The file is the picture as it is, or, in an encrypted session, the picture
/// sealed whole (`store`).
pub(crate) fn save(session: &Path, picture: &Attachment, limit: ImageLimit) -> Result<ImageRef, String> {
    let (bytes, media_type, width, height) = fitted(picture, limit)?;
    let digest: String = Sha256::digest(&bytes).iter().take(16).map(|byte| format!("{byte:02x}")).collect();
    let file = format!("{digest}.{}", extension_of(&media_type));
    store(session, &file, &bytes).map_err(|_| NOT_SAVED.to_string())?;
    Ok(ImageRef { file, media_type, width, height })
}

/// What starts a picture that is sealed: no picture format starts so.
const SEALED: &[u8; 8] = crate::session::SEALED_MARK;

/// A picture in a session's folder, under its name, if it is not there already: whole or not at all. In an encrypted session it is sealed with the session's id and its own name as
/// additional data, so that it opens only as that session's picture of that name.
pub(crate) fn store(session: &Path, file: &str, bytes: &[u8]) -> Result<(), String> {
    let folder = folder_of(session);
    let target = folder.join(file);
    // (one there already is these bytes, by its name: unless a power cut left it as zeros, and then it is written again)
    if target.exists() && !std::fs::read(&target).is_ok_and(|there| left_by_a_power_cut(&there)) {
        return Ok(());
    }
    let kept = match crate::session::sealed_of(session).map_err(|error| error.to_string())? {
        Some(sealed) => std::borrow::Cow::Owned(sealed.seal_marked("picture", file, bytes)),
        None => std::borrow::Cow::Borrowed(bytes),
    };
    std::fs::create_dir_all(&folder).map_err(|error| error.to_string())?;
    let partial = target.with_extension("partial");
    // (on the disk before it takes the name: otherwise a power cut just after can leave the name with the length and zeros in it)
    let written = std::fs::File::create(&partial).and_then(|mut out| out.write_all(&kept).and_then(|()| out.sync_all()));
    written.map_err(|error| error.to_string())?;
    std::fs::rename(&partial, &target).map_err(|error| error.to_string())
}

/// What a power cut leaves of a file written just before it: nothing in it, or its length and only zeros. Seen on this app's own pictures after one.
pub(crate) fn left_by_a_power_cut(bytes: &[u8]) -> bool {
    bytes.iter().all(|&byte| byte == 0)
}

/// A picture of a session as it was: read from its file, and opened if it is sealed. A file that is not sealed is read as it is, whatever the session is.
pub fn read_stored(path: &Path) -> std::io::Result<Vec<u8>> {
    let bytes = std::fs::read(path)?;
    if !bytes.starts_with(SEALED) {
        return Ok(bytes);
    }
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let session = path.parent().map_or_else(PathBuf::new, |folder| folder.with_extension("jsonl"));
    let sealed = crate::session::sealed_of(&session)?.ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "this picture is sealed, and its conversation is not"))?;
    sealed.open_marked("picture", &name, &bytes).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "this picture does not open: it is damaged, or it is not this conversation's"))
}

/// Whether a picture's file is sealed, by its first bytes.
pub fn is_sealed(path: &Path) -> bool {
    let mut head = [0u8; 8];
    std::fs::File::open(path).and_then(|mut file| file.read_exact(&mut head)).is_ok() && head == *SEALED
}

pub(crate) fn base64(bytes: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for group in bytes.chunks(3) {
        let bits = (u32::from(group[0]) << 16) | (u32::from(*group.get(1).unwrap_or(&0)) << 8) | u32::from(*group.get(2).unwrap_or(&0));
        out.push(char::from(LETTERS[(bits >> 18) as usize & 63]));
        out.push(char::from(LETTERS[(bits >> 12) as usize & 63]));
        out.push(if group.len() > 1 { char::from(LETTERS[(bits >> 6) as usize & 63]) } else { '=' });
        out.push(if group.len() > 2 { char::from(LETTERS[bits as usize & 63]) } else { '=' });
    }
    out
}

/// A picture as a provider is sent it.
pub(crate) struct Loaded {
    pub media_type: String,
    pub data: String,
}

impl Loaded {
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type, self.data)
    }
}

/// A message's pictures read from their files, in order, and its text with a word for any that has gone: the conversation goes on without it.
pub(crate) fn loaded(message: &Message, folder: Option<&Path>) -> (Vec<Loaded>, String) {
    let mut text = message.content.clone().unwrap_or_default();
    let mut pictures = Vec::new();
    for image in &message.images {
        match read_picture(image, folder) {
            Ok(bytes) => pictures.push(Loaded { media_type: image.media_type.clone(), data: base64(&bytes) }),
            Err(note) => add_note(&mut text, &note),
        }
    }
    (pictures, text)
}

/// A picture's bytes from its file, or what is said in its place when it cannot be had.
fn read_picture(image: &ImageRef, folder: Option<&Path>) -> Result<Vec<u8>, String> {
    // (what a power cut can leave, nothing or zeros: a service refuses a picture that is not one, and with it every later request of this conversation)
    match folder.and_then(|folder| read_stored(&folder.join(&image.file)).ok()).filter(|bytes| !left_by_a_power_cut(bytes)) {
        Some(bytes) => Ok(bytes),
        None => {
            // (a file that is there and does not open is not one that is gone: a sealed picture that is damaged, or whose key is not here)
            let there = folder.is_some_and(|folder| std::fs::metadata(folder.join(&image.file)).is_ok_and(|file| file.is_file() && file.len() > 0));
            Err(if there { unreadable_note(&image.file) } else { gone_note(&image.file) })
        }
    }
}

fn add_note(text: &mut String, note: &str) {
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(note);
}

/// What a server that keeps the pictures it was sent (Straydog's `image_digests`) knows a picture by: the SHA-256 of its bytes, 64 lowercase hex digits.
pub(crate) fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The digests of the pictures sent, by their files: a picture's file is never written again once it is, and a picture sent by its digest is then not read at all.
fn known_digests() -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, String>> {
    static KNOWN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<PathBuf, String>>> = std::sync::OnceLock::new();
    KNOWN.get_or_init(Default::default)
}

fn gone_note(file: &str) -> String {
    format!("[A picture that was here, {file}, is no longer on this computer, so it could not be shown.]")
}

fn unreadable_note(file: &str) -> String {
    format!("[A picture that was here, {file}, could not be read, so it could not be shown.]")
}

/// What stands in a message for a picture no longer sent. The file stays.
pub(crate) fn note_for(file: &str, why: &str) -> String {
    format!("[A picture that was here, {file}, is not shown: {why}.]")
}

/// The content of an OpenAI-style message with pictures: they come first, then the words.
#[cfg(test)]
pub(crate) fn openai_content(message: &Message, folder: Option<&Path>) -> Value {
    openai_content_held(message, folder, None)
}

/// `openai_content`, for a server that keeps the pictures it was sent: one of those it holds (`held`, by digest) goes as `sha256:` and its digest, and its file is
/// not read. `sent` is given the digest of every picture that goes, either way.
pub(crate) fn openai_content_held(message: &Message, folder: Option<&Path>, mut held: Option<(&std::collections::HashSet<String>, &mut Vec<String>)>) -> Value {
    let mut text = message.content.clone().unwrap_or_default();
    let mut parts: Vec<Value> = Vec::new();
    for image in &message.images {
        let file = folder.map(|folder| folder.join(&image.file));
        let known = file.as_ref().and_then(|file| known_digests().lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get(file).cloned());
        if let (Some((holds, sent)), Some(digest)) = (held.as_mut(), known.as_ref()) {
            if holds.contains(digest) {
                sent.push(digest.clone());
                parts.push(json!({"type": "image_url", "image_url": {"url": format!("sha256:{digest}")}}));
                continue;
            }
        }
        match read_picture(image, folder) {
            Ok(bytes) => {
                if let Some((_, sent)) = held.as_mut() {
                    let digest = known.unwrap_or_else(|| digest(&bytes));
                    if let Some(file) = file {
                        known_digests().lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(file, digest.clone());
                    }
                    sent.push(digest);
                }
                let picture = Loaded { media_type: image.media_type.clone(), data: base64(&bytes) };
                parts.push(json!({"type": "image_url", "image_url": {"url": picture.data_url()}}));
            }
            Err(note) => add_note(&mut text, &note),
        }
    }
    if parts.is_empty() {
        return Value::String(text);
    }
    // (a message that is only pictures has no text part: some servers refuse an empty one, and anthropic.rs leaves it out as well)
    if !text.is_empty() {
        parts.push(json!({"type": "text", "text": text}));
    }
    Value::Array(parts)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The attachments' folder in the sandbox's temp made a junction to a place outside (as a program in the sandbox could make one): no copy is written there.
    #[cfg(windows)]
    #[test]
    fn no_copy_is_written_through_a_junction_in_the_temp_folder() {
        let temp = crate::in_container::tempdir().unwrap();
        let outside = crate::in_container::tempdir().unwrap();
        let folder = temp.path().join("attachments");
        let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&folder).arg(outside.path()).output().unwrap();
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stdout));
        let picture = Attachment { name: "a.png".into(), bytes: b"png".to_vec(), media_type: "image/png".into(), width: 1, height: 1 };
        assert!(copies_for_commands(&folder, "s", &[picture]).is_empty());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0, "nothing written outside");
    }
    use image::RgbImage;

    /// A JPEG with an EXIF segment that says its orientation (1 to 8), as a phone's photo has: after its SOI, an APP1 with a little-endian TIFF header and one entry.
    pub(crate) fn with_orientation(jpeg: &[u8], orientation: u16) -> Vec<u8> {
        let mut exif = b"Exif\0\0II*\0\x08\0\0\0".to_vec();
        exif.extend_from_slice(&1u16.to_le_bytes());
        exif.extend_from_slice(&0x0112u16.to_le_bytes());
        exif.extend_from_slice(&3u16.to_le_bytes());
        exif.extend_from_slice(&1u32.to_le_bytes());
        exif.extend_from_slice(&orientation.to_le_bytes());
        exif.extend_from_slice(&[0, 0]);
        exif.extend_from_slice(&0u32.to_le_bytes());
        let mut out = jpeg[..2].to_vec();
        out.extend_from_slice(&[0xFF, 0xE1]);
        out.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(&exif);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    /// A wide picture, red on its left half and blue on its right, as a JPEG.
    fn red_then_blue(width: u32, height: u32) -> Vec<u8> {
        let picture = RgbImage::from_fn(width, height, |x, _| if x < width / 2 { image::Rgb([255, 0, 0]) } else { image::Rgb([0, 0, 255]) });
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 95).encode_image(&picture).unwrap();
        out
    }

    /// A photo taken upright is stored on its side with Orientation 6: it is attached as it is shown, and what is shrunk for the model is upright too.
    #[test]
    fn a_photos_orientation_is_applied_to_what_is_attached_and_to_the_shrunk_copy() {
        let plain = attach_bytes("p.jpg", red_then_blue(40, 20)).unwrap();
        assert_eq!((plain.width, plain.height), (40, 20));
        let upright = attach_bytes("u.jpg", with_orientation(&red_then_blue(40, 20), 6)).unwrap();
        assert_eq!((upright.width, upright.height), (20, 40), "width and height are swapped for a quarter turn");
        // (the bytes are the original ones, EXIF and all, when they fit)
        let dir = crate::in_container::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        let kept = save(&session, &upright, ImageLimit::WIDE).unwrap();
        assert_eq!((kept.width, kept.height), (20, 40));
        assert!(std::fs::read(file_of(&session, &kept)).unwrap().windows(4).any(|part| part == b"Exif"), "sent as it is");
        // (made smaller, it is turned: a copy has no EXIF to say it)
        let small = ImageLimit { side: 30, bytes: 20 << 20 };
        let shrunk = save(&session, &upright, small).unwrap();
        assert_eq!((shrunk.width, shrunk.height), (15, 30), "the longest side is 30, of the turned picture");
        let copy = image::load_from_memory(&std::fs::read(file_of(&session, &shrunk)).unwrap()).unwrap().to_rgb8();
        assert_eq!((copy.width(), copy.height()), (15, 30));
        // (Orientation 6 turns it a quarter clockwise: what was its left, red, is now its top)
        let (top, bottom) = (copy.get_pixel(7, 3).0, copy.get_pixel(7, 26).0);
        assert!(top[0] > 200 && top[2] < 60, "red at the top: {top:?}");
        assert!(bottom[2] > 200 && bottom[0] < 60, "blue at the bottom: {bottom:?}");
        // (and a picture with no orientation, or an unreadable one, is as it was)
        let not_turned = save(&session, &plain, small).unwrap();
        assert_eq!((not_turned.width, not_turned.height), (30, 15));
    }

    #[test]
    fn attached_pictures_are_copied_as_they_were_under_names_a_command_takes() {
        let dir = crate::in_container::tempdir().unwrap();
        let picture = |name: &str, bytes: &[u8], media_type: &str| Attachment { name: name.into(), bytes: bytes.to_vec(), media_type: media_type.into(), width: 4, height: 3 };
        let folder = dir.path().join("attachments");
        let written = copies_for_commands(&folder, "20261103-151658", &[picture("レウ の写真.JPG", b"jpeg bytes", "image/jpeg"), picture("", b"png bytes", "image/png"), picture("my photo (2).webp", b"webp", "image/webp")]);
        let names: Vec<String> = written.iter().map(|path| path.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["20261103-151658-1-picture.jpg", "20261103-151658-2-picture.png", "20261103-151658-3-my-photo--2-.webp"]);
        assert_eq!(std::fs::read(&written[0]).unwrap(), b"jpeg bytes", "the very bytes, not what a provider was sent");
    }

    pub(crate) fn encoded(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
        // Not flat, so that a picture has a real size to shrink.
        let picture = RgbImage::from_fn(width, height, |x, y| image::Rgb([(x * 7 % 251) as u8, (y * 13 % 241) as u8, ((x ^ y) * 3 % 239) as u8]));
        let mut out = Vec::new();
        DynamicImage::ImageRgb8(picture).write_to(&mut Cursor::new(&mut out), format).unwrap();
        out
    }

    /// A PNG that is its header and the start of its data and declares this size: a few hundred bytes.
    pub(crate) fn png_declaring(width: u32, height: u32) -> Vec<u8> {
        fn crc(bytes: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for byte in bytes {
                crc ^= u32::from(*byte);
                for _ in 0..8 {
                    crc = if crc & 1 == 1 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
                }
            }
            !crc
        }
        fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
            let mut out = (data.len() as u32).to_be_bytes().to_vec();
            let mut body = kind.to_vec();
            body.extend_from_slice(data);
            out.extend_from_slice(&body);
            out.extend_from_slice(&crc(&body).to_be_bytes());
            out
        }
        let mut header = width.to_be_bytes().to_vec();
        header.extend_from_slice(&height.to_be_bytes());
        header.extend_from_slice(&[8, 6, 0, 0, 0]);
        let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        out.extend(chunk(b"IHDR", &header));
        out.extend(chunk(b"IDAT", &[0x78, 0x9C, 0x62, 0x00, 0x00, 0x00, 0x02, 0x00, 0x01]));
        out.extend(chunk(b"IEND", &[]));
        out
    }

    /// The size a header declares is looked at before anything is decoded: a picture of 30000 by 30000 is a few hundred bytes in the file and gigabytes decoded.
    #[test]
    fn a_picture_that_declares_more_pixels_than_are_taken_is_refused_from_its_header() {
        let huge = png_declaring(30_000, 30_000);
        assert!(huge.len() < 1000, "{}", huge.len());
        assert_eq!(decode_picture(&huge).unwrap_err(), TOO_LARGE);
        assert_eq!(attach_bytes("h.png", huge).unwrap_err(), TOO_LARGE);
        // (and what is within the limit is read as ever)
        assert!(decode_picture(&encoded(30, 20, ImageFormat::Png)).is_ok());
        assert_eq!(decode_picture(&vec![0u8; MOST_BYTES + 1]).unwrap_err(), TOO_LARGE, "past the size, before any look at it");
        assert_eq!(decode_picture(b"not a picture at all").unwrap_err(), NOT_A_PICTURE);
    }

    #[test]
    fn a_message_of_only_pictures_has_no_empty_text_part() {
        let dir = crate::in_container::tempdir().unwrap();
        std::fs::write(dir.path().join("a.png"), encoded(4, 4, ImageFormat::Png)).unwrap();
        let image = ImageRef { file: "a.png".into(), media_type: "image/png".into(), width: 4, height: 4 };
        let only = Message { images: vec![image.clone()], ..Message::text("user", "") };
        let parts = openai_content(&only, Some(dir.path()));
        let kinds: Vec<&str> = parts.as_array().unwrap().iter().map(|part| part["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["image_url"], "{parts}");
        let with_words = Message { images: vec![image], ..Message::text("user", "what is this") };
        let kinds: Vec<String> = openai_content(&with_words, Some(dir.path())).as_array().unwrap().iter().map(|part| part["type"].as_str().unwrap().to_string()).collect();
        assert_eq!(kinds, ["image_url", "text"], "the words still follow the pictures");
    }

    #[test]
    fn a_picture_with_nothing_in_it_goes_as_one_that_has_gone() {
        let dir = crate::in_container::tempdir().unwrap();
        std::fs::write(dir.path().join("a.png"), "").unwrap();
        let message = Message { images: vec![ImageRef { file: "a.png".into(), media_type: "image/png".into(), width: 1, height: 1 }], ..Message::text("user", "look") };
        let (pictures, text) = loaded(&message, Some(dir.path()));
        assert!(pictures.is_empty(), "a service refuses it, and all that comes after it");
        assert!(text.contains("no longer on this computer"), "{text}");
    }

    /// What a power cut left of two pictures of a session written just before it: their length, all zeros. Such a one is not sent, and saved again it is written over.
    #[test]
    fn a_picture_a_power_cut_left_as_zeros_is_not_sent_and_saved_again_is_written_over() {
        let dir = crate::in_container::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        let picture = attach_bytes("a.png", encoded(8, 8, ImageFormat::Png)).unwrap();
        let kept = save(&session, &picture, ImageLimit::WIDE).unwrap();
        let file = file_of(&session, &kept);
        let length = std::fs::metadata(&file).unwrap().len() as usize;
        std::fs::write(&file, vec![0u8; length]).unwrap();
        let message = Message { images: vec![kept.clone()], ..Message::text("user", "look") };
        let (pictures, text) = loaded(&message, Some(&folder_of(&session)));
        assert!(pictures.is_empty(), "a service refuses it, and all that comes after it");
        assert!(text.contains("could not be read"), "{text}");
        assert_eq!(save(&session, &picture, ImageLimit::WIDE).unwrap(), kept);
        let (pictures, _) = loaded(&message, Some(&folder_of(&session)));
        assert_eq!(pictures.len(), 1, "written over, it is sent again");
        assert!(!dir.path().join("s.images").join(format!("{}.partial", kept.file.trim_end_matches(".png"))).exists());
    }

    #[test]
    fn each_kind_of_picture_is_taken_and_says_what_it_is() {
        for (format, media_type) in [(ImageFormat::Png, "image/png"), (ImageFormat::Jpeg, "image/jpeg"), (ImageFormat::WebP, "image/webp"), (ImageFormat::Gif, "image/gif")] {
            let picture = attach_bytes("a", encoded(40, 30, format)).unwrap();
            assert_eq!((picture.media_type.as_str(), picture.width, picture.height), (media_type, 40, 30));
        }
    }

    #[test]
    fn what_is_no_picture_is_refused_in_plain_words() {
        assert_eq!(attach_bytes("a", b"hello there, this is text".to_vec()).unwrap_err(), NOT_A_PICTURE);
        let mut cut = encoded(200, 200, ImageFormat::Png);
        cut.truncate(cut.len() / 2);
        assert_eq!(attach_bytes("a", cut).unwrap_err(), DAMAGED);
        assert_eq!(attach_bytes("a", vec![0; MOST_BYTES + 1]).unwrap_err(), TOO_LARGE);
        assert_eq!(attach_file(Path::new("no/such/file.png")).unwrap_err(), UNREADABLE_FILE);
    }

    #[test]
    fn a_file_is_told_by_its_bytes_and_keeps_its_name() {
        let dir = crate::in_container::tempdir().unwrap();
        let (picture, text) = (dir.path().join("named.txt"), dir.path().join("a.png"));
        std::fs::write(&picture, encoded(8, 8, ImageFormat::Png)).unwrap();
        std::fs::write(&text, "not a picture").unwrap();
        assert!(is_picture(&picture) && !is_picture(&text) && !is_picture(&dir.path().join("none")));
        assert_eq!(attach_file(&picture).unwrap().name, "named.txt");
    }

    #[test]
    fn a_picture_that_fits_is_the_same_bytes_and_one_that_does_not_is_made_smaller_once() {
        let dir = crate::in_container::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        let bytes = encoded(300, 100, ImageFormat::Png);
        let picture = attach_bytes("a", bytes.clone()).unwrap();
        let kept = save(&session, &picture, ImageLimit::WIDE).unwrap();
        assert_eq!(std::fs::read(file_of(&session, &kept)).unwrap(), bytes, "never encoded again");
        assert_eq!(save(&session, &picture, ImageLimit::WIDE).unwrap(), kept, "the same picture is the same file");
        // (a PNG encoded again can come out the same: a JPEG never does, nor a GIF as itself)
        for format in [ImageFormat::Jpeg, ImageFormat::Gif, ImageFormat::WebP] {
            let bytes = encoded(64, 64, format);
            let kept = save(&session, &attach_bytes("a", bytes.clone()).unwrap(), ImageLimit::WIDE).unwrap();
            assert_eq!(std::fs::read(file_of(&session, &kept)).unwrap(), bytes, "{format:?}");
        }
        let small = save(&session, &picture, ImageLimit { side: 150, bytes: 20 << 20 }).unwrap();
        assert_eq!((small.width, small.height), (150, 50));
        assert_ne!(small.file, kept.file);
        assert!(attach_file(&file_of(&session, &small)).is_ok(), "what was made is a picture");
    }

    #[test]
    fn a_picture_too_heavy_goes_as_a_jpeg_and_smaller_until_it_fits() {
        let dir = crate::in_container::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        let picture = attach_bytes("a", encoded(600, 600, ImageFormat::Png)).unwrap();
        let most = picture.bytes.len() / 8;
        let kept = save(&session, &picture, ImageLimit { side: 8000, bytes: most }).unwrap();
        assert_eq!(kept.media_type, "image/jpeg");
        assert!(kept.file.ends_with(".jpg"));
        assert!(std::fs::read(file_of(&session, &kept)).unwrap().len() <= most);
    }

    #[test]
    fn base64_is_the_standard_one() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(&[0xfb, 0xff, 0xfe]), "+//+");
    }

    #[test]
    fn a_message_goes_pictures_first_and_a_lost_picture_is_said_in_words() {
        let dir = crate::in_container::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        let bytes = encoded(8, 8, ImageFormat::Png);
        let kept = save(&session, &attach_bytes("a", bytes.clone()).unwrap(), ImageLimit::WIDE).unwrap();
        let message = Message { images: vec![kept.clone()], ..Message::text("user", "what is this") };
        let content = openai_content(&message, Some(&folder_of(&session)));
        assert_eq!(content[0]["type"], "image_url");
        assert_eq!(content[0]["image_url"]["url"], format!("data:image/png;base64,{}", base64(&bytes)));
        assert_eq!(content[1], json!({"type": "text", "text": "what is this"}));
        std::fs::remove_file(file_of(&session, &kept)).unwrap();
        let content = openai_content(&message, Some(&folder_of(&session)));
        let said = content.as_str().unwrap();
        assert!(said.starts_with("what is this\n") && said.contains("no longer on this computer"), "{said}");
    }
}
