//! System clipboard access.
//!
//! On Wayland the compositor's data-control protocol (`ext-data-control` or
//! `wlr-data-control`) is used to get notified of every change without
//! polling. Elsewhere (X11, or compositors without data-control) we poll.

use std::{
    borrow::Cow,
    fs,
    io::{Cursor, Read},
    sync::{Mutex, OnceLock},
    thread,
    time::Duration,
};

use anyhow::{anyhow, Result};
use wl_clipboard_rs::{copy, paste, watch};

use crate::crypto;

pub const TEXT_MIME: &str = "text/plain";
pub const PNG_MIME: &str = "image/png";
pub const JPEG_MIME: &str = "image/jpeg";
pub const DOCUMENT_MIME: &str = "application/octet-stream";
const URI_LIST_MIME: &str = "text/uri-list";

const WAYLAND_TEXT_MIMES: &[&str] = &[
    URI_LIST_MIME,
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
    "TEXT",
];
const IMAGE_MIMES: &[&str] = &[PNG_MIME, JPEG_MIME];
/// Password managers (KeePassXC, KDE) tag secrets with this so they are not synced.
const PASSWORD_HINT_MIME: &str = "x-kde-passwordManagerHint";

#[derive(Debug, Clone)]
pub struct LocalClip {
    pub mime: String,
    pub data: Vec<u8>,
    /// Original file name for document clips.
    pub name: Option<String>,
}

impl LocalClip {
    /// Documents are non-image files; `name` distinguishes a file named like
    /// plain text from a plain-text clip.
    pub fn is_document(&self) -> bool {
        self.name.is_some() && !self.mime.starts_with("image/")
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_text_bytes: usize,
    pub max_image_bytes: usize,
    pub max_file_bytes: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Backend {
    Wayland,
    Polling,
}

static BACKEND: OnceLock<Backend> = OnceLock::new();
static ARBOARD: Mutex<Option<arboard::Clipboard>> = Mutex::new(None);

/// Starts watching the clipboard on a background thread. `on_change` is called
/// with `initial = true` for whatever is already on the clipboard at startup.
pub fn watch<F>(limits: Limits, on_change: F)
where
    F: FnMut(LocalClip, bool) + Send + 'static,
{
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let watcher = if wayland {
        match watch::Watcher::new(watch::ClipboardType::Regular, paste::Seat::Unspecified) {
            Ok(watcher) => Some(watcher),
            Err(err) => {
                log::warn!("Wayland data-control unavailable ({err}), falling back to polling");
                None
            }
        }
    } else {
        None
    };

    match watcher {
        Some(watcher) => {
            let _ = BACKEND.set(Backend::Wayland);
            log::info!("clipboard backend: wayland data-control");
            thread::Builder::new()
                .name("clipboard-watch".into())
                .spawn(move || wayland_loop(watcher, limits, on_change))
                .expect("spawn clipboard thread");
        }
        None => {
            let _ = BACKEND.set(Backend::Polling);
            log::info!("clipboard backend: polling");
            thread::Builder::new()
                .name("clipboard-poll".into())
                .spawn(move || polling_loop(limits, on_change))
                .expect("spawn clipboard thread");
        }
    }
}

/// Picks what to read from an offer. Text wins when both are offered (e.g.
/// spreadsheet cells come with a rendered image too); image-only offers such
/// as screenshots or "Copy image" in a browser are read as images.
fn choose_mime(offered: &[String]) -> Option<(&'static str, &'static str)> {
    let has = |mime: &str| offered.iter().any(|m| m == mime);
    if let Some(mime) = WAYLAND_TEXT_MIMES.iter().find(|m| has(m)) {
        return Some((mime, TEXT_MIME));
    }
    IMAGE_MIMES
        .iter()
        .find(|m| has(m))
        .map(|mime| (*mime, *mime))
}

/// Turns a copied `file://` URI into the file it points at.
///
/// File managers copy a file as a URI or URI list, not as file bytes. Without
/// this, the phone receives the path as text instead of a document.
fn resolve_file_uri(clip: LocalClip, source_mime: &str, limits: Limits) -> LocalClip {
    if clip.mime != TEXT_MIME {
        return clip;
    }
    let Ok(text) = std::str::from_utf8(&clip.data) else {
        return clip;
    };
    let uri = if source_mime == URI_LIST_MIME {
        text.lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with('#'))
    } else {
        let text = text.trim();
        if text.contains('\n') {
            return clip;
        }
        Some(text)
    };
    let Some(uri) = uri else {
        return clip;
    };
    if !uri.starts_with("file://") {
        return clip;
    }
    let Ok(url) = url::Url::parse(uri) else {
        return clip;
    };
    let Ok(path) = url.to_file_path() else {
        return clip;
    };
    let Ok(metadata) = fs::metadata(&path) else {
        return clip;
    };
    if !metadata.is_file() || metadata.len() > limits.max_file_bytes as u64 {
        return clip;
    }
    let Ok(data) = fs::read(&path) else {
        return clip;
    };
    let image = match image::guess_format(&data) {
        Ok(image::ImageFormat::Png) => Some(PNG_MIME),
        Ok(image::ImageFormat::Jpeg) => Some(JPEG_MIME),
        _ => None,
    };
    if let Some(mime) = image {
        if data.len() > limits.max_image_bytes {
            return clip;
        }
        let name = file_name(&path);
        log::debug!("reading copied image file: {}", path.display());
        return LocalClip {
            mime: mime.into(),
            data,
            name,
        };
    }
    if data.len() > limits.max_file_bytes {
        return clip;
    }
    let name = file_name(&path);
    log::debug!("reading copied document file: {}", path.display());
    LocalClip {
        mime: DOCUMENT_MIME.to_string(),
        data,
        name,
    }
}

fn file_name(path: &std::path::Path) -> Option<String> {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

fn wayland_loop<F>(mut watcher: watch::Watcher, limits: Limits, mut on_change: F)
where
    F: FnMut(LocalClip, bool),
{
    let mut initial = true;
    loop {
        let event = match watcher.next_event() {
            Ok(Some(event)) => event,
            Ok(None) => return,
            Err(err) => {
                log::error!("clipboard watcher stopped: {err}");
                return;
            }
        };
        let watch::ClipboardEvent::Changed {
            mime_types,
            mut offer,
            ..
        } = event
        else {
            continue;
        };
        if mime_types.iter().any(|m| m == PASSWORD_HINT_MIME) {
            log::debug!("skipping clipboard entry marked as a password");
            initial = false;
            continue;
        }
        let Some((source_mime, mime)) = choose_mime(&mime_types) else {
            initial = false;
            continue;
        };
        let max = if mime == TEXT_MIME {
            limits.max_text_bytes
        } else {
            limits.max_image_bytes
        };
        let data = offer
            .receive(source_mime)
            .map_err(anyhow::Error::from)
            .and_then(|pipe| read_limited(pipe, max));
        match data {
            Ok(data) if !data.is_empty() => {
                let clip = resolve_file_uri(
                    LocalClip {
                        mime: mime.into(),
                        data,
                        name: None,
                    },
                    source_mime,
                    limits,
                );
                on_change(clip, initial);
            }
            Ok(_) => {}
            Err(err) => log::warn!("could not read clipboard: {err:#}"),
        }
        initial = false;
    }
}

fn read_limited(reader: impl Read, max_bytes: usize) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    reader
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut data)?;
    if data.len() > max_bytes {
        return Err(anyhow!("clipboard entry larger than {max_bytes} bytes"));
    }
    Ok(data)
}

fn polling_loop<F>(limits: Limits, mut on_change: F)
where
    F: FnMut(LocalClip, bool),
{
    let mut clipboard = match arboard::Clipboard::new() {
        Ok(clipboard) => clipboard,
        Err(err) => {
            log::error!("no clipboard available: {err}");
            return;
        }
    };
    let mut last_text: Option<String> = None;
    let mut last_image: Option<u64> = None;
    let mut initial = true;
    loop {
        if let Ok(text) = clipboard.get_text() {
            if last_text.as_deref() != Some(text.as_str()) {
                if !text.is_empty() && text.len() <= limits.max_text_bytes {
                    let clip = resolve_file_uri(
                        LocalClip {
                            mime: TEXT_MIME.into(),
                            data: text.clone().into_bytes(),
                            name: None,
                        },
                        TEXT_MIME,
                        limits,
                    );
                    on_change(clip, initial);
                }
                last_text = Some(text);
                last_image = None;
            }
        } else if let Ok(image) = clipboard.get_image() {
            let fingerprint = quick_fingerprint(&image.bytes);
            if last_image != Some(fingerprint) {
                last_image = Some(fingerprint);
                last_text = None;
                match encode_png(image.width as u32, image.height as u32, &image.bytes) {
                    Ok(png) if png.len() <= limits.max_image_bytes => on_change(
                        LocalClip {
                            mime: PNG_MIME.into(),
                            data: png,
                            name: None,
                        },
                        initial,
                    ),
                    Ok(_) => log::info!("skipping image larger than the size limit"),
                    Err(err) => log::warn!("could not encode clipboard image: {err:#}"),
                }
            }
        }
        initial = false;
        thread::sleep(Duration::from_millis(600));
    }
}

fn quick_fingerprint(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.len().hash(&mut hasher);
    bytes.iter().step_by(97).for_each(|b| b.hash(&mut hasher));
    hasher.finish()
}

fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    let buffer = image::RgbaImage::from_raw(width, height, rgba.to_vec())
        .ok_or_else(|| anyhow!("invalid image buffer"))?;
    let mut out = Cursor::new(Vec::new());
    buffer.write_to(&mut out, image::ImageFormat::Png)?;
    Ok(out.into_inner())
}

/// Re-encodes an image of any supported format as PNG.
fn encode_png_from_image(data: &[u8]) -> Result<Vec<u8>> {
    let image = image::load_from_memory(data)?;
    let mut out = Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Png)?;
    Ok(out.into_inner())
}

/// Sources offered for an image on Wayland.
///
/// The clipboard is offered as the MIME type that was received, but many
/// applications only read `image/png` (browsers, chat UIs, terminal
/// clipboards). Offering both makes JPEG clips pasteable there too.
fn wayland_image_sources(clip: &LocalClip) -> Vec<copy::MimeSource> {
    let mut sources = vec![copy::MimeSource {
        source: copy::Source::Bytes(clip.data.clone().into_boxed_slice()),
        mime_type: copy::MimeType::Specific(clip.mime.clone()),
    }];
    if clip.mime != PNG_MIME {
        match encode_png_from_image(&clip.data) {
            Ok(png) => sources.push(copy::MimeSource {
                source: copy::Source::Bytes(png.into_boxed_slice()),
                mime_type: copy::MimeType::Specific(PNG_MIME.into()),
            }),
            Err(err) => log::warn!("could not convert clipboard image to PNG: {err:#}"),
        }
    }
    sources
}

/// Replaces the system clipboard contents.
pub fn set(clip: &LocalClip) -> Result<()> {
    if clip.is_document() {
        return set_document(clip);
    }
    let is_text = clip.mime == TEXT_MIME;
    match BACKEND.get().copied().unwrap_or(Backend::Polling) {
        Backend::Wayland => {
            if is_text {
                copy::Options::new().copy(
                    copy::Source::Bytes(clip.data.clone().into_boxed_slice()),
                    copy::MimeType::Text,
                )?;
            } else {
                copy::Options::new().copy_multi(wayland_image_sources(clip))?;
            }
        }
        Backend::Polling => {
            let mut guard = ARBOARD.lock().unwrap();
            if guard.is_none() {
                *guard = Some(arboard::Clipboard::new()?);
            }
            let clipboard = guard.as_mut().unwrap();
            if is_text {
                clipboard.set_text(String::from_utf8_lossy(&clip.data).into_owned())?;
            } else {
                let rgba = image::load_from_memory(&clip.data)?.to_rgba8();
                clipboard.set_image(arboard::ImageData {
                    width: rgba.width() as usize,
                    height: rgba.height() as usize,
                    bytes: Cow::Owned(rgba.into_raw()),
                })?;
            }
        }
    }
    Ok(())
}

/// Puts a document on the clipboard as a file, preserving its file name.
fn set_document(clip: &LocalClip) -> Result<()> {
    let file = write_clipboard_file(clip)?;
    match BACKEND.get().copied().unwrap_or(Backend::Polling) {
        Backend::Wayland => {
            let uri = url::Url::from_file_path(&file)
                .map(|url| url.to_string())
                .map_err(|_| anyhow!("could not make a file URL for {}", file.display()))?;
            let uri_list = format!("{uri}\r\n").into_bytes().into_boxed_slice();
            copy::Options::new().copy_multi(vec![copy::MimeSource {
                source: copy::Source::Bytes(uri_list),
                mime_type: copy::MimeType::Specific(URI_LIST_MIME.into()),
            }])?;
        }
        Backend::Polling => {
            let mut guard = ARBOARD.lock().unwrap();
            if guard.is_none() {
                *guard = Some(arboard::Clipboard::new()?);
            }
            let clipboard = guard.as_mut().unwrap();
            clipboard.set().file_list(&[file])?;
        }
    }
    Ok(())
}

fn write_clipboard_file(clip: &LocalClip) -> Result<std::path::PathBuf> {
    let sha = crypto::sha256_hex(&clip.data);
    let dir = std::env::temp_dir().join("peegel-clipboard").join(&sha);
    fs::create_dir_all(&dir)?;
    let fallback = format!("clip.{}", document_extension(&clip.mime));
    let name = safe_file_name(clip.name.as_deref().unwrap_or(&fallback), &fallback);
    let file = dir.join(name);
    fs::write(&file, &clip.data)?;
    Ok(file)
}

fn document_extension(mime: &str) -> &str {
    match mime {
        "application/pdf" => "pdf",
        "application/octet-stream" => "bin",
        mime => mime.rsplit('/').next().unwrap_or("bin"),
    }
}

fn safe_file_name(name: &str, fallback: &str) -> String {
    let base = name
        .rsplit(|c| c == '/' || c == '\\')
        .next()
        .unwrap_or(name)
        .trim();
    let sanitized: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let sanitized = sanitized.trim_matches('.').trim();
    if sanitized.is_empty() {
        fallback.to_string()
    } else {
        sanitized.to_string()
    }
}

/// Small PNG preview for the history list, as a data URL, plus the original size.
pub fn thumbnail(data: &[u8]) -> Option<(String, u32, u32)> {
    let image = image::load_from_memory(data).ok()?;
    let (width, height) = (image.width(), image.height());
    let thumb = image.thumbnail(160, 160);
    let mut out = Cursor::new(Vec::new());
    thumb.write_to(&mut out, image::ImageFormat::Png).ok()?;
    Some((
        format!(
            "data:image/png;base64,{}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, out.get_ref())
        ),
        width,
        height,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(format: image::ImageFormat) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        image::RgbImage::from_pixel(2, 2, image::Rgb([200, 30, 40]))
            .write_to(&mut out, format)
            .unwrap();
        out.into_inner()
    }

    #[test]
    fn jpeg_clip_offers_png_too() {
        let clip = LocalClip {
            mime: JPEG_MIME.into(),
            data: encode(image::ImageFormat::Jpeg),
            name: None,
        };
        let sources = wayland_image_sources(&clip);
        assert_eq!(sources.len(), 2);
        assert!(matches!(
            &sources[0].mime_type,
            copy::MimeType::Specific(mime) if mime.as_str() == JPEG_MIME
        ));
        assert!(matches!(
            &sources[1].mime_type,
            copy::MimeType::Specific(mime) if mime.as_str() == PNG_MIME
        ));
        let copy::Source::Bytes(png) = &sources[1].source else {
            unreachable!()
        };
        assert!(png.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]));
    }

    #[test]
    fn png_clip_is_offered_once() {
        let clip = LocalClip {
            mime: PNG_MIME.into(),
            data: encode(image::ImageFormat::Png),
            name: None,
        };
        let sources = wayland_image_sources(&clip);
        assert_eq!(sources.len(), 1);
        assert!(matches!(
            &sources[0].mime_type,
            copy::MimeType::Specific(mime) if mime.as_str() == PNG_MIME
        ));
    }

    fn limits() -> Limits {
        Limits {
            max_text_bytes: 1024 * 1024,
            max_image_bytes: 1024 * 1024,
            max_file_bytes: 1024 * 1024,
        }
    }

    fn temp_file(name: &str, data: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("peegel-{}-{name}", std::process::id()));
        std::fs::write(&path, data).unwrap();
        path
    }

    fn file_uri(path: &std::path::Path) -> String {
        url::Url::from_file_path(path).unwrap().to_string()
    }

    #[test]
    fn file_uri_is_read_as_image() {
        let path = temp_file("file-uri.png", &encode(image::ImageFormat::Png));
        let clip = LocalClip {
            mime: TEXT_MIME.into(),
            data: file_uri(&path).into_bytes(),
            name: None,
        };
        let resolved = resolve_file_uri(clip, TEXT_MIME, limits());
        assert_eq!(resolved.mime.as_str(), PNG_MIME);
        assert!(resolved
            .data
            .starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn uri_list_uses_first_image() {
        let first = temp_file("first.jpg", &encode(image::ImageFormat::Jpeg));
        let second = temp_file("second.png", &encode(image::ImageFormat::Png));
        let text = format!(
            "# copied files\r\n{}\r\n{}\r\n",
            file_uri(&first),
            file_uri(&second)
        );
        let clip = LocalClip {
            mime: TEXT_MIME.into(),
            data: text.into_bytes(),
            name: None,
        };
        let resolved = resolve_file_uri(clip, URI_LIST_MIME, limits());
        assert_eq!(resolved.mime.as_str(), JPEG_MIME);
        let _ = std::fs::remove_file(first);
        let _ = std::fs::remove_file(second);
    }

    #[test]
    fn non_image_file_uri_is_read_as_document() {
        let path = temp_file("notes.txt", b"hello");
        let text = file_uri(&path);
        let clip = LocalClip {
            mime: TEXT_MIME.into(),
            data: text.into_bytes(),
            name: None,
        };
        let resolved = resolve_file_uri(clip, TEXT_MIME, limits());
        assert_eq!(resolved.mime.as_str(), DOCUMENT_MIME);
        assert_eq!(resolved.data, b"hello");
        assert_eq!(
            resolved.name.as_deref().map(|n| n.ends_with("notes.txt")),
            Some(true)
        );
        assert!(resolved.is_document());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn plain_text_stays_text() {
        let clip = LocalClip {
            mime: TEXT_MIME.into(),
            data: b"hello".to_vec(),
            name: None,
        };
        let resolved = resolve_file_uri(clip, TEXT_MIME, limits());
        assert_eq!(resolved.mime.as_str(), TEXT_MIME);
        assert_eq!(resolved.data, b"hello".to_vec());
    }
}
