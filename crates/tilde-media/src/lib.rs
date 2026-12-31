//! Attachment sniffing, validation, normalization and clipboard access.
//!
//! Accepts images (PNG, JPEG, WebP, GIF) and PDF documents. The attachment
//! envelope is modality-agnostic, so later modalities add a validation arm
//! here without changing the message schema or UI plumbing.

use std::fmt;
use std::fs;
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::Arc;

use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, Rgb, RgbImage};
use tilde_core::AttachmentBlock;

/// Largest input file or clipboard payload read into memory.
pub const MAX_INPUT_BYTES: u64 = 32 * 1024 * 1024;
/// Longest image edge after normalization.
pub const MAX_IMAGE_EDGE: u32 = 2000;
/// Base64 payload budget per image (4.5 MiB).
pub const MAX_IMAGE_BASE64_BYTES: usize = 4_718_592;
/// Base64 payload budget per PDF document (10 MiB).
pub const MAX_DOCUMENT_BASE64_BYTES: usize = 10 * 1024 * 1024;
/// Attachments accepted in one prompt.
pub const MAX_ATTACHMENTS_PER_MESSAGE: usize = 8;
/// Total base64 payload budget for one prompt (20 MiB).
pub const MAX_TOTAL_BASE64_BYTES: usize = 20 * 1024 * 1024;

const MAX_DECODE_ALLOC_BYTES: u64 = 128 * 1024 * 1024;
const DEFAULT_QUALITY: u8 = 80;
const QUALITY_LADDER: [u8; 4] = [85, 70, 55, 40];
const MAX_RESIZE_ROUNDS: usize = 24;

/// Supported image MIME types.
pub const SUPPORTED_IMAGE_MIMES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];
/// Supported document MIME types.
pub const SUPPORTED_DOCUMENT_MIMES: &[&str] = &["application/pdf"];
/// Human-readable supported attachment list for error messages.
pub const SUPPORTED_ATTACHMENTS_HINT: &str = "PNG, JPEG, WebP, GIF images and PDF documents";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaError {
    Io(String),
    TooLarge(String),
    Unsupported {
        mime: Option<String>,
        hint: Option<&'static str>,
    },
    Invalid(String),
    Limit(String),
    Clipboard(String),
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(message) => write!(f, "{message}"),
            Self::TooLarge(message) => write!(f, "{message}"),
            Self::Unsupported { mime, hint } => {
                match mime {
                    Some(mime) => write!(f, "unsupported attachment type: {mime}")?,
                    None => write!(f, "unsupported attachment type")?,
                }
                if let Some(hint) = hint {
                    write!(f, " — {hint}")?;
                }
                Ok(())
            }
            Self::Invalid(message) => write!(f, "invalid image: {message}"),
            Self::Limit(message) => write!(f, "{message}"),
            Self::Clipboard(message) => write!(f, "clipboard unavailable: {message}"),
        }
    }
}

impl std::error::Error for MediaError {}

#[derive(Debug, Clone)]
pub struct NormalizedAttachment {
    pub block: AttachmentBlock,
    pub hints: Vec<String>,
}

fn base64_len(bytes: usize) -> usize {
    bytes.div_ceil(3) * 4
}

/// Recognizes image formats from magic bytes.
pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

/// Best-effort MIME sniff for error messages and paste/drag classification.
pub fn sniff_mime(bytes: &[u8]) -> Option<&'static str> {
    if let Some(mime) = sniff_image_mime(bytes) {
        return Some(mime);
    }
    if bytes.starts_with(b"%PDF-") {
        return Some("application/pdf");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return Some("audio/wav");
    }
    if bytes.starts_with(b"ID3") || (bytes.len() > 1 && bytes[0] == 0xff && bytes[1] & 0xe0 == 0xe0)
    {
        return Some("audio/mpeg");
    }
    if bytes.starts_with(b"OggS") {
        return Some("application/ogg");
    }
    if bytes.starts_with(b"fLaC") {
        return Some("audio/flac");
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        return Some("video/mp4");
    }
    if bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        return Some("video/webm");
    }
    if looks_like_text(bytes) {
        return Some("text/plain");
    }
    None
}

fn looks_like_text(bytes: &[u8]) -> bool {
    let probe = &bytes[..bytes.len().min(512)];
    if probe.is_empty() || probe.contains(&0) {
        return false;
    }
    let text = String::from_utf8_lossy(probe);
    let replacements = text.chars().filter(|ch| *ch == '\u{fffd}').count();
    if replacements * 8 > text.chars().count() {
        return false;
    }
    text.chars()
        .all(|ch| !ch.is_control() || matches!(ch, '\n' | '\r' | '\t'))
}

pub fn extension_for_mime(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "application/pdf" => "pdf",
        _ => "bin",
    }
}

/// Cheap extension check used by the `@` palette before reading a file.
pub fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif"
            )
        })
        .unwrap_or(false)
}

/// Cheap extension check for PDF documents.
pub fn is_document_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
}

/// Cheap extension check used by the `@` palette and paste/drag handling.
pub fn is_attachment_path(path: &Path) -> bool {
    is_image_path(path) || is_document_path(path)
}

/// MIME types accepted by [`normalize_attachment`].
pub fn is_supported_attachment_mime(mime: &str) -> bool {
    SUPPORTED_IMAGE_MIMES.contains(&mime) || SUPPORTED_DOCUMENT_MIMES.contains(&mime)
}

pub fn sniff_file_mime(path: &Path) -> Result<Option<&'static str>, MediaError> {
    let mut file = fs::File::open(path).map_err(|error| MediaError::Io(error.to_string()))?;
    let mut probe = [0u8; 512];
    let read = file
        .read(&mut probe)
        .map_err(|error| MediaError::Io(error.to_string()))?;
    Ok(sniff_mime(&probe[..read]))
}

fn unsupported_for(bytes: &[u8]) -> MediaError {
    match sniff_mime(bytes) {
        Some("text/plain") => MediaError::Unsupported {
            mime: Some("text/plain".to_string()),
            hint: Some("text files: use @path or the read tool"),
        },
        Some(mime) => MediaError::Unsupported {
            mime: Some(mime.to_string()),
            hint: Some(SUPPORTED_ATTACHMENTS_HINT),
        },
        None => MediaError::Unsupported {
            mime: None,
            hint: Some(SUPPORTED_ATTACHMENTS_HINT),
        },
    }
}

/// Reads and normalizes one file as an attachment.
pub fn load_attachment_file(path: &Path) -> Result<NormalizedAttachment, MediaError> {
    let metadata = fs::metadata(path).map_err(|error| MediaError::Io(error.to_string()))?;
    if metadata.len() > MAX_INPUT_BYTES {
        return Err(MediaError::TooLarge(format!(
            "{} is {} bytes; the limit is {} MiB",
            path.display(),
            metadata.len(),
            MAX_INPUT_BYTES / (1024 * 1024)
        )));
    }
    let bytes = fs::read(path).map_err(|error| MediaError::Io(error.to_string()))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(ToString::to_string);
    normalize_attachment(&bytes, name.as_deref())
}

/// Normalizes bytes into an inline attachment: images are resized/re-encoded,
/// PDFs are validated and capped by base64 size.
pub fn normalize_attachment(
    bytes: &[u8],
    name: Option<&str>,
) -> Result<NormalizedAttachment, MediaError> {
    if bytes.len() as u64 > MAX_INPUT_BYTES {
        return Err(MediaError::TooLarge(format!(
            "input is {} bytes; the limit is {} MiB",
            bytes.len(),
            MAX_INPUT_BYTES / (1024 * 1024)
        )));
    }
    match sniff_mime(bytes) {
        Some("application/pdf") => normalize_document(bytes, name),
        Some(mime) if mime.starts_with("image/") => normalize_image(bytes, name),
        _ => Err(unsupported_for(bytes)),
    }
}

/// PDF normalization: magic bytes are already checked; enforce the per-document
/// base64 budget and store the raw PDF inline.
fn normalize_document(
    bytes: &[u8],
    name: Option<&str>,
) -> Result<NormalizedAttachment, MediaError> {
    let encoded_len = base64_len(bytes.len());
    if encoded_len > MAX_DOCUMENT_BASE64_BYTES {
        return Err(MediaError::Limit(format!(
            "PDF exceeds the {} MiB base64 attachment limit",
            MAX_DOCUMENT_BASE64_BYTES / (1024 * 1024)
        )));
    }
    let name = name.filter(|name| !name.is_empty()).map(Arc::<str>::from);
    Ok(NormalizedAttachment {
        block: AttachmentBlock {
            mime: Arc::from("application/pdf"),
            data: Arc::from(base64::engine::general_purpose::STANDARD.encode(bytes)),
            name,
            width: None,
            height: None,
            bytes: bytes.len() as u64,
        },
        hints: Vec::new(),
    })
}

/// Image-specific normalization: sniff, EXIF orientation, cap edge at 2000 px
/// and base64 payload at 4.5 MiB with a PNG/JPEG quality ladder.
pub fn normalize_image(
    bytes: &[u8],
    name: Option<&str>,
) -> Result<NormalizedAttachment, MediaError> {
    if bytes.len() as u64 > MAX_INPUT_BYTES {
        return Err(MediaError::TooLarge(format!(
            "input is {} bytes; the limit is {} MiB",
            bytes.len(),
            MAX_INPUT_BYTES / (1024 * 1024)
        )));
    }
    let mime = sniff_image_mime(bytes).ok_or_else(|| unsupported_for(bytes))?;
    let decoded = decode_image(bytes)?;
    let original_width = decoded.width();
    let original_height = decoded.height();
    let name = name.filter(|name| !name.is_empty()).map(Arc::<str>::from);

    if original_width <= MAX_IMAGE_EDGE
        && original_height <= MAX_IMAGE_EDGE
        && base64_len(bytes.len()) <= MAX_IMAGE_BASE64_BYTES
    {
        return Ok(NormalizedAttachment {
            block: AttachmentBlock {
                mime: Arc::from(mime),
                data: Arc::from(base64::engine::general_purpose::STANDARD.encode(bytes)),
                name,
                width: Some(original_width),
                height: Some(original_height),
                bytes: bytes.len() as u64,
            },
            hints: Vec::new(),
        });
    }

    let (target_width, target_height) = fit_within(
        original_width,
        original_height,
        MAX_IMAGE_EDGE,
        MAX_IMAGE_EDGE,
    );
    let mut current = decoded.resize_exact(target_width, target_height, FilterType::Lanczos3);
    for _ in 0..MAX_RESIZE_ROUNDS {
        let (width, height) = (current.width(), current.height());
        if let Some((encoded, encoded_mime)) = best_encoding(&current) {
            let mut hints = Vec::new();
            if width != original_width || height != original_height {
                hints.push(format!(
                    "resized {original_width}×{original_height} → {width}×{height}"
                ));
            }
            if encoded_mime != mime {
                hints.push(format!("encoded as {encoded_mime}"));
            }
            return Ok(NormalizedAttachment {
                block: AttachmentBlock {
                    mime: Arc::from(encoded_mime),
                    data: Arc::from(base64::engine::general_purpose::STANDARD.encode(&encoded)),
                    name,
                    width: Some(width),
                    height: Some(height),
                    bytes: encoded.len() as u64,
                },
                hints,
            });
        }
        if width == 1 && height == 1 {
            break;
        }
        let next_width = if width == 1 {
            1
        } else {
            ((width as f64 * 0.75).floor() as u32).max(1)
        };
        let next_height = if height == 1 {
            1
        } else {
            ((height as f64 * 0.75).floor() as u32).max(1)
        };
        if next_width == width && next_height == height {
            break;
        }
        current = current.resize_exact(next_width, next_height, FilterType::Lanczos3);
    }
    Err(MediaError::Limit(format!(
        "image could not be reduced below {} MiB base64",
        MAX_IMAGE_BASE64_BYTES / (1024 * 1024)
    )))
}

/// Validates an attachment set against the per-prompt limits.
pub fn validate_limits(attachments: &[AttachmentBlock]) -> Result<(), MediaError> {
    let mut total = 0usize;
    for (index, attachment) in attachments.iter().enumerate() {
        check_attachment_budget(index, total, attachment.data.len())?;
        total += attachment.data.len();
    }
    Ok(())
}

/// Incremental form of [`validate_limits`] used while building a draft.
pub fn check_attachment_budget(
    existing_count: usize,
    existing_base64: usize,
    incoming_base64: usize,
) -> Result<(), MediaError> {
    if existing_count >= MAX_ATTACHMENTS_PER_MESSAGE {
        return Err(MediaError::Limit(format!(
            "too many attachments (max {MAX_ATTACHMENTS_PER_MESSAGE} per prompt)"
        )));
    }
    if existing_base64.saturating_add(incoming_base64) > MAX_TOTAL_BASE64_BYTES {
        return Err(MediaError::Limit(format!(
            "attachments exceed the {} MiB total base64 limit",
            MAX_TOTAL_BASE64_BYTES / (1024 * 1024)
        )));
    }
    Ok(())
}

fn fit_within(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    if width <= max_width && height <= max_height {
        return (width.max(1), height.max(1));
    }
    let scale = (max_width as f64 / width as f64).min(max_height as f64 / height as f64);
    let target_width = ((width as f64 * scale).round() as u32).clamp(1, max_width);
    let target_height = ((height as f64 * scale).round() as u32).clamp(1, max_height);
    (target_width, target_height)
}

fn decode_image(bytes: &[u8]) -> Result<DynamicImage, MediaError> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| MediaError::Invalid(error.to_string()))?;
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    reader.limits(limits);
    let mut decoder = reader
        .into_decoder()
        .map_err(|error| MediaError::Invalid(error.to_string()))?;
    let orientation = decoder.orientation().ok();
    let mut image = DynamicImage::from_decoder(decoder)
        .map_err(|error| MediaError::Invalid(error.to_string()))?;
    if let Some(orientation) = orientation {
        image.apply_orientation(orientation);
    }
    Ok(image)
}

/// Picks the smallest fitting encoding: PNG vs JPEG at default quality first,
/// then the JPEG quality ladder. Mirrors pi's normalization strategy.
fn best_encoding(image: &DynamicImage) -> Option<(Vec<u8>, &'static str)> {
    let mut initial: Vec<(Vec<u8>, &'static str)> = Vec::new();
    if let Some(png) = encode_png(image) {
        initial.push((png, "image/png"));
    }
    if let Some(jpeg) = encode_jpeg(image, DEFAULT_QUALITY) {
        initial.push((jpeg, "image/jpeg"));
    }
    if let Some((bytes, mime)) = initial
        .into_iter()
        .filter(|(bytes, _)| base64_len(bytes.len()) <= MAX_IMAGE_BASE64_BYTES)
        .min_by_key(|(bytes, _)| bytes.len())
    {
        return Some((bytes, mime));
    }
    for quality in QUALITY_LADDER {
        if let Some(jpeg) = encode_jpeg(image, quality) {
            if base64_len(jpeg.len()) <= MAX_IMAGE_BASE64_BYTES {
                return Some((jpeg, "image/jpeg"));
            }
        }
    }
    None
}

fn encode_png(image: &DynamicImage) -> Option<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    image.write_to(&mut out, ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

fn encode_jpeg(image: &DynamicImage, quality: u8) -> Option<Vec<u8>> {
    let rgb = if image.color().has_alpha() {
        let rgba = image.to_rgba8();
        let mut rgb = RgbImage::new(rgba.width(), rgba.height());
        for (x, y, pixel) in rgba.enumerate_pixels() {
            let [r, g, b, a] = pixel.0;
            let blend = |channel: u8| -> u8 {
                ((u32::from(channel) * u32::from(a) + 255 * (255 - u32::from(a))) / 255) as u8
            };
            rgb.put_pixel(x, y, Rgb([blend(r), blend(g), blend(b)]));
        }
        rgb
    } else {
        image.to_rgb8()
    };
    let mut out = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut out, quality);
    encoder.encode_image(&rgb).ok()?;
    Some(out)
}

#[derive(Debug, PartialEq, Eq)]
pub enum ClipboardContent {
    Image(Vec<u8>),
    Text(String),
    Empty,
}

/// Reads an image from the system clipboard, falling back to text when the
/// clipboard holds no image. Encoding clipboard bitmaps to PNG keeps the
/// downstream normalization path identical to file attachments.
pub fn read_clipboard() -> Result<ClipboardContent, String> {
    let mut clipboard = arboard::Clipboard::new().map_err(|error| error.to_string())?;
    match clipboard.get_image() {
        Ok(image) => {
            let width = u32::try_from(image.width)
                .map_err(|_| "clipboard image width overflow".to_string())?;
            let height = u32::try_from(image.height)
                .map_err(|_| "clipboard image height overflow".to_string())?;
            let rgba = image::RgbaImage::from_raw(width, height, image.bytes.into_owned())
                .ok_or_else(|| "clipboard image buffer size mismatch".to_string())?;
            let mut png = Cursor::new(Vec::new());
            DynamicImage::ImageRgba8(rgba)
                .write_to(&mut png, ImageFormat::Png)
                .map_err(|error| format!("failed to encode clipboard image: {error}"))?;
            Ok(ClipboardContent::Image(png.into_inner()))
        }
        Err(arboard::Error::ContentNotAvailable) => match clipboard.get_text() {
            Ok(text) if !text.is_empty() => Ok(ClipboardContent::Text(text)),
            Ok(_) | Err(arboard::Error::ContentNotAvailable) => Ok(ClipboardContent::Empty),
            Err(error) => Err(error.to_string()),
        },
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let image = DynamicImage::new_rgb8(width, height);
        let mut out = Cursor::new(Vec::new());
        image.write_to(&mut out, ImageFormat::Png).unwrap();
        out.into_inner()
    }

    fn jpeg_bytes(width: u32, height: u32) -> Vec<u8> {
        let image = DynamicImage::new_rgb8(width, height);
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, 80)
            .encode_image(&image.to_rgb8())
            .unwrap();
        out
    }

    #[test]
    fn sniffs_supported_image_formats() {
        assert_eq!(sniff_image_mime(&png_bytes(2, 2)), Some("image/png"));
        assert_eq!(sniff_image_mime(&jpeg_bytes(2, 2)), Some("image/jpeg"));
        assert_eq!(sniff_image_mime(b"GIF89a...."), Some("image/gif"));
        assert_eq!(
            sniff_image_mime(b"RIFF\x00\x00\x00\x00WEBPVP8 "),
            Some("image/webp")
        );
        assert_eq!(sniff_image_mime(b"%PDF-1.7"), None);
    }

    #[test]
    fn sniffs_non_image_types_for_messages() {
        assert_eq!(sniff_mime(b"%PDF-1.7\n"), Some("application/pdf"));
        assert_eq!(sniff_mime(b"hello world\n"), Some("text/plain"));
        assert_eq!(
            sniff_mime(b"RIFF\x00\x00\x00\x00WAVEfmt "),
            Some("audio/wav")
        );
        assert_eq!(sniff_mime(b"\x00\x00\x00\x18ftypmp42"), Some("video/mp4"));
    }

    #[test]
    fn normalizes_small_png_without_reencoding() {
        let bytes = png_bytes(4, 3);
        let normalized = normalize_image(&bytes, Some("shot.png")).unwrap();
        assert_eq!(normalized.block.mime.as_ref(), "image/png");
        assert_eq!(normalized.block.name.as_deref(), Some("shot.png"));
        assert_eq!(normalized.block.width, Some(4));
        assert_eq!(normalized.block.height, Some(3));
        assert_eq!(normalized.block.bytes, bytes.len() as u64);
        let label = normalized.block.card_label();
        assert!(label.starts_with("shot.png 4×3 "), "{label}");
        assert!(label.ends_with(" B"), "{label}");
        assert!(normalized.hints.is_empty());
    }

    #[test]
    fn resizes_images_to_the_edge_cap() {
        let bytes = png_bytes(2100, 100);
        let normalized = normalize_image(&bytes, Some("wide.png")).unwrap();
        assert_eq!(normalized.block.width, Some(2000));
        assert_eq!(normalized.block.height, Some(95));
        assert!(normalized
            .hints
            .iter()
            .any(|hint| hint.contains("2100×100 → 2000×95")));
        assert!(base64::engine::general_purpose::STANDARD
            .decode(normalized.block.data.as_ref())
            .is_ok());
    }

    #[test]
    fn accepts_pdf_and_rejects_other_types_with_actionable_hints() {
        let text = normalize_attachment(b"fn main() {}\n", Some("main.rs")).unwrap_err();
        let message = text.to_string();
        assert!(message.contains("text/plain"), "{message}");
        assert!(message.contains("@path"), "{message}");

        let pdf = normalize_attachment(b"%PDF-1.7\n", Some("spec.pdf")).unwrap();
        assert_eq!(pdf.block.mime.as_ref(), "application/pdf");
        assert_eq!(pdf.block.name.as_deref(), Some("spec.pdf"));
        assert_eq!(pdf.block.width, None);
        assert_eq!(pdf.block.height, None);
        assert_eq!(pdf.block.bytes, 9);
        assert_eq!(pdf.block.card_label(), "spec.pdf 9 B");
        assert!(pdf.hints.is_empty());

        let audio = normalize_attachment(b"RIFF\x00\x00\x00\x00WAVEfmt ", None).unwrap_err();
        let message = audio.to_string();
        assert!(message.contains("audio/wav"), "{message}");
        assert!(message.contains("PDF documents"), "{message}");
    }

    #[test]
    fn classifies_attachment_paths_and_mimes() {
        assert!(is_image_path(Path::new("a.PNG")));
        assert!(is_document_path(Path::new("spec.PDF")));
        assert!(is_attachment_path(Path::new("spec.pdf")));
        assert!(!is_attachment_path(Path::new("main.rs")));
        assert!(is_supported_attachment_mime("application/pdf"));
        assert!(is_supported_attachment_mime("image/webp"));
        assert!(!is_supported_attachment_mime("audio/wav"));
        assert_eq!(extension_for_mime("application/pdf"), "pdf");
    }

    #[test]
    fn rejects_invalid_image_bytes_and_oversized_inputs() {
        assert!(matches!(
            normalize_attachment(b"not an image", None),
            Err(MediaError::Unsupported { .. })
        ));
        let mut png = png_bytes(2, 2);
        png.extend(std::iter::repeat_n(0u8, MAX_INPUT_BYTES as usize));
        assert!(matches!(
            normalize_attachment(&png, None),
            Err(MediaError::TooLarge(_))
        ));
    }

    #[test]
    fn enforces_prompt_attachment_limits() {
        let block = AttachmentBlock {
            mime: Arc::from("image/png"),
            data: Arc::from("QUJD"),
            name: None,
            width: Some(1),
            height: Some(1),
            bytes: 3,
        };
        let many = vec![block.clone(); MAX_ATTACHMENTS_PER_MESSAGE];
        assert!(validate_limits(&many).is_ok());
        let mut too_many = many;
        too_many.push(block.clone());
        assert!(matches!(
            validate_limits(&too_many),
            Err(MediaError::Limit(_))
        ));
        assert!(check_attachment_budget(1, MAX_TOTAL_BASE64_BYTES, 4).is_err());
    }

    #[test]
    fn attachment_modality_and_card_line_come_from_mime() {
        use tilde_core::Modality;
        let image = AttachmentBlock {
            mime: Arc::from("image/png"),
            data: Arc::from("QUJD"),
            name: Some(Arc::from("shot.png")),
            width: Some(1440),
            height: Some(900),
            bytes: 312 * 1024,
        };
        assert_eq!(image.modality(), Modality::Image);
        assert_eq!(
            image.card_line(0),
            "[attachment 1: shot.png 1440×900 312 KB]"
        );
        let pdf = AttachmentBlock {
            mime: Arc::from("application/pdf"),
            data: Arc::from(""),
            name: None,
            width: None,
            height: None,
            bytes: 10,
        };
        assert_eq!(pdf.modality(), Modality::Document);
    }
}
