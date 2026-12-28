//! Image formats beyond PNG and JPEG: GIF, WebP, BMP, TGA and SVG.
//!
//! The bytes come from repositories the user may not trust, and they are decoded by the system
//! webview. Each codec envelope is therefore walked and bounded here first: declared dimensions
//! are checked before anything is retained, every offset is checked before it is read, and only
//! the parts that carry pixels are passed on. Metadata, animation frames and application
//! extensions are dropped. A variant this reader does not know is reported as metadata
//! (`unsupported`) and never reaches a decoder; a file that ends early is `unavailable`.

use std::io::Write;
use std::sync::LazyLock;

use base64::Engine;
use regex::Regex;

use super::file_history::js_trim;
use super::image_diff::{ImageMime, RepositoryImageSide};
use crate::ipc::validate::is_ecmascript_whitespace;

/// The largest width or height handed to the renderer.
const MAXIMUM_DIMENSION: i64 = 8_192;
/// The largest pixel count handed to the renderer (4 megapixels).
const MAXIMUM_PIXELS: i64 = 4_194_304;
/// The largest SVG document inspected.
const MAXIMUM_SVG_BYTES: usize = 1024 * 1024;
/// The most `<` characters, and with them elements, of an SVG document.
const MAXIMUM_SVG_TAGS: usize = 20_000;
/// The largest PNG a TGA image may become.
const MAXIMUM_NORMALIZED_BYTES: usize = 4 * 1024 * 1024;

pub(super) const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

/// The characters JavaScript's `\s` matches, for use inside a character class.
const SPACE: &str = r"\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}";
/// The characters a case-insensitive `\w` matches in the original filter: the ASCII word
/// characters and the two letters that fold to one of them (U+017F and U+212A).
const WORD: &str = r"A-Za-z0-9_\x{17F}\x{212A}";

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("a valid built-in pattern")
}

/// An optional XML declaration, then the root element.
static SVG_START: LazyLock<Regex> =
    LazyLock::new(|| pattern(&format!(r"^(?:[{SPACE}]*<\?xml[^?]*\?>)?[{SPACE}]*<svg[{SPACE}>]")));

/// Document types and entities, event handler attributes, and the elements that run script, embed
/// other documents or reference further resources. Processing instructions are checked in code,
/// by [`has_processing_instruction`].
static SVG_ACTIVE_CONTENT: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&format!(
        r"(?i)<!(?:DOCTYPE|ENTITY)|(?:^|[^{WORD}])on[{WORD}]+[{SPACE}]*=|<(?:script|foreignObject|image|use|style|animate|set|filter|pattern)(?:[^{WORD}]|$)"
    ))
});

static SVG_ROOT: LazyLock<Regex> = LazyLock::new(|| pattern(r"<svg(?:>|[^A-Za-z0-9_>][^>]*>)"));
static SVG_WIDTH: LazyLock<Regex> = LazyLock::new(|| pattern(&format!(r#"[{SPACE}]width=["']([0-9.]+)(?:px)?["']"#)));
static SVG_HEIGHT: LazyLock<Regex> = LazyLock::new(|| pattern(&format!(r#"[{SPACE}]height=["']([0-9.]+)(?:px)?["']"#)));
static SVG_VIEW_BOX: LazyLock<Regex> = LazyLock::new(|| pattern(&format!(r#"[{SPACE}]viewBox=["']([^"']+)["']"#)));
static VIEW_BOX_SEPARATOR: LazyLock<Regex> = LazyLock::new(|| pattern("[ ,]+"));

pub(super) fn u16_le(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at.checked_add(2)?)?.try_into().ok()?))
}

pub(super) fn u16_be(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(bytes.get(at..at.checked_add(2)?)?.try_into().ok()?))
}

pub(super) fn u32_le(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

pub(super) fn u32_be(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

fn i32_le(bytes: &[u8], at: usize) -> Option<i32> {
    Some(i32::from_le_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

fn u24_le(bytes: &[u8], at: usize) -> Option<u32> {
    let value = bytes.get(at..at.checked_add(3)?)?;
    Some(u32::from(value[0]) | u32::from(value[1]) << 8 | u32::from(value[2]) << 16)
}

/// The `N` bytes at `at`, exactly as they are stored.
///
/// A signature or a chunk name is these bytes and nothing else: a decoder compares them bit for
/// bit, so a name that differs in any bit is another name here too. A tag that reaches past the
/// end of the data is `None` and equals nothing.
pub(super) fn tag_at<const N: usize>(bytes: &[u8], at: usize) -> Option<[u8; N]> {
    bytes.get(at..at.checked_add(N)?)?.try_into().ok()
}

fn has_tag<const N: usize>(bytes: &[u8], at: usize, tag: &[u8; N]) -> bool {
    tag_at::<N>(bytes, at).as_ref() == Some(tag)
}

fn put_u32_le(bytes: &mut [u8], at: usize, value: u32) -> Option<()> {
    bytes
        .get_mut(at..at.checked_add(4)?)?
        .copy_from_slice(&value.to_le_bytes());
    Some(())
}

pub(super) fn encode_base64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Why an image of this declared size is not shown, or `None` when it is within the bounds.
///
/// A width or height of zero or less describes no image at all, so the file is damaged
/// (`unavailable`); `too-large` is kept for images that are too large.
fn refused_size(width: i64, height: i64) -> Option<RepositoryImageSide> {
    if width <= 0 || height <= 0 {
        Some(RepositoryImageSide::Unavailable)
    } else if width > MAXIMUM_DIMENSION || height > MAXIMUM_DIMENSION || width * height > MAXIMUM_PIXELS {
        Some(RepositoryImageSide::TooLarge)
    } else {
        None
    }
}

fn ready(bytes: &[u8], mime: ImageMime, width: i64, height: i64) -> RepositoryImageSide {
    if let Some(refused) = refused_size(width, height) {
        return refused;
    }
    match (u32::try_from(width), u32::try_from(height)) {
        (Ok(width), Ok(height)) => RepositoryImageSide::Ready {
            mime,
            width,
            height,
            base64: encode_base64(bytes),
            byte_length: None,
        },
        _ => RepositoryImageSide::TooLarge,
    }
}

/// Inspects an image that is neither PNG nor JPEG.
///
/// GIF, WebP and BMP are recognised by their signatures, TGA (which has none) by the `.tga`
/// extension of `path`, and SVG by its root element. Unknown variants stay metadata.
pub fn additional_image(bytes: &[u8], path: &str) -> RepositoryImageSide {
    let unavailable = RepositoryImageSide::Unavailable;
    if has_tag(bytes, 0, b"GIF87a") || has_tag(bytes, 0, b"GIF89a") {
        return gif(bytes).unwrap_or(unavailable);
    }
    if has_tag(bytes, 0, b"RIFF") && has_tag(bytes, 8, b"WEBP") {
        return webp(bytes).unwrap_or(unavailable);
    }
    if has_tag(bytes, 0, b"BM") {
        return bmp(bytes).unwrap_or(unavailable);
    }
    if has_tga_extension(path) {
        return tga(bytes).unwrap_or(unavailable);
    }
    svg(bytes)
}

fn has_tga_extension(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 4 && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".tga")
}

/// The length of a GIF colour table announced by a packed field.
fn color_table_length(packed: u8) -> usize {
    if packed & 0x80 != 0 {
        3 << ((packed & 7) + 1)
    } else {
        0
    }
}

/// Moves `offset` past a chain of GIF data sub-blocks and its terminator. `false` when the data
/// ends before the terminator.
fn skip_sub_blocks(bytes: &[u8], offset: &mut usize) -> bool {
    while let Some(size) = bytes.get(*offset) {
        *offset += 1;
        if *size == 0 {
            return true;
        }
        *offset += usize::from(*size);
    }
    false
}

/// The header, the graphic control extensions before the first frame, and that frame. `None`
/// stands for a read past the end of the data.
fn gif(bytes: &[u8]) -> Option<RepositoryImageSide> {
    if bytes.len() < 14 {
        return Some(RepositoryImageSide::Unavailable);
    }
    let width = i64::from(u16_le(bytes, 6)?);
    let height = i64::from(u16_le(bytes, 8)?);
    if let Some(refused) = refused_size(width, height) {
        return Some(refused);
    }
    let mut offset = 13 + color_table_length(*bytes.get(10)?);
    let mut output = Vec::with_capacity(bytes.len() + 1);
    output.extend_from_slice(bytes.get(..offset.min(bytes.len()))?);
    while offset < bytes.len() {
        let start = offset;
        let block = *bytes.get(offset)?;
        offset += 1;
        match block {
            0x21 => {
                let extension = bytes.get(offset).copied();
                offset += 1;
                if !skip_sub_blocks(bytes, &mut offset) {
                    return Some(RepositoryImageSide::Unavailable);
                }
                // Preserve transparency/disposal, remove application, comment and plain-text extensions.
                if extension == Some(0xf9) {
                    if offset - start != 8 || bytes.get(start + 2) != Some(&4) {
                        return Some(RepositoryImageSide::Unavailable);
                    }
                    output.extend_from_slice(bytes.get(start..offset)?);
                }
            }
            0x2c => {
                if offset + 9 > bytes.len() {
                    return Some(RepositoryImageSide::Unavailable);
                }
                let x = i64::from(u16_le(bytes, offset)?);
                let y = i64::from(u16_le(bytes, offset + 2)?);
                let frame_width = i64::from(u16_le(bytes, offset + 4)?);
                let frame_height = i64::from(u16_le(bytes, offset + 6)?);
                if frame_width == 0 || frame_height == 0 || x + frame_width > width || y + frame_height > height {
                    return Some(RepositoryImageSide::Unavailable);
                }
                let packed = *bytes.get(offset + 8)?;
                offset += 9 + color_table_length(packed);
                let code_size = bytes.get(offset).copied();
                offset += 1;
                if !matches!(code_size, Some(2..=8)) || !skip_sub_blocks(bytes, &mut offset) {
                    return Some(RepositoryImageSide::Unavailable);
                }
                // Image comparison has a stable first-frame policy; no timers/animated decoding.
                output.extend_from_slice(bytes.get(start..offset)?);
                output.push(0x3b);
                return Some(ready(&output, ImageMime::Gif, width, height));
            }
            _ => return Some(RepositoryImageSide::Unavailable),
        }
    }
    Some(RepositoryImageSide::Unavailable)
}

/// One still frame: the extended header without its metadata flags, the bitstream and its alpha
/// plane. Animations are not supported; colour profiles, EXIF and XMP chunks are dropped.
fn webp(bytes: &[u8]) -> Option<RepositoryImageSide> {
    let length = bytes.len() as u64;
    if bytes.len() < 20 || u64::from(u32_le(bytes, 4)?) + 8 != length {
        return Some(RepositoryImageSide::Unavailable);
    }
    let mut chunks: Vec<u8> = Vec::with_capacity(bytes.len());
    let (mut width, mut height) = (0_i64, 0_i64);
    let mut frames = 0_u32;
    let mut offset = 12_usize;
    while offset < bytes.len() {
        if offset + 8 > bytes.len() {
            return Some(RepositoryImageSide::Unavailable);
        }
        let kind = tag_at::<4>(bytes, offset)?;
        let size = u64::from(u32_le(bytes, offset + 4)?);
        let end = offset as u64 + 8 + size + size % 2;
        if end > length {
            return Some(RepositoryImageSide::Unavailable);
        }
        let end = usize::try_from(end).ok()?;
        let data = offset + 8;
        match &kind {
            b"ANIM" | b"ANMF" => return Some(RepositoryImageSide::Unsupported),
            b"VP8X" => {
                if size != 10 || offset != 12 || bytes.get(data)? & 2 != 0 {
                    return Some(RepositoryImageSide::Unsupported);
                }
                width = i64::from(u24_le(bytes, data + 4)?) + 1;
                height = i64::from(u24_le(bytes, data + 7)?) + 1;
                let flags = chunks.len() + 8;
                chunks.extend_from_slice(bytes.get(offset..end)?);
                // Only the alpha flag describes a chunk that is retained.
                *chunks.get_mut(flags)? &= 16;
            }
            b"VP8 " | b"VP8L" => {
                frames += 1;
                if frames != 1 {
                    return Some(RepositoryImageSide::Unavailable);
                }
                let (frame_width, frame_height) = if &kind == b"VP8 " {
                    if size < 10 || bytes.get(data + 3..data + 6)? != [0x9d, 0x01, 0x2a] {
                        return Some(RepositoryImageSide::Unavailable);
                    }
                    (
                        i64::from(u16_le(bytes, data + 6)? & 0x3fff),
                        i64::from(u16_le(bytes, data + 8)? & 0x3fff),
                    )
                } else {
                    if size < 5 || bytes.get(data) != Some(&0x2f) {
                        return Some(RepositoryImageSide::Unavailable);
                    }
                    let bits = u32_le(bytes, data + 1)?;
                    (i64::from(bits & 0x3fff) + 1, i64::from((bits >> 14) & 0x3fff) + 1)
                };
                if width != 0 && (width != frame_width || height != frame_height) {
                    return Some(RepositoryImageSide::Unavailable);
                }
                width = frame_width;
                height = frame_height;
                chunks.extend_from_slice(bytes.get(offset..end)?);
            }
            b"ALPH" => chunks.extend_from_slice(bytes.get(offset..end)?),
            _ => {}
        }
        offset = end;
    }
    if frames != 1 {
        return Some(RepositoryImageSide::Unavailable);
    }
    let mut output = Vec::with_capacity(12 + chunks.len());
    output.extend_from_slice(bytes.get(..12)?);
    put_u32_le(&mut output, 4, u32::try_from(4 + chunks.len()).ok()?)?;
    output.extend_from_slice(&chunks);
    Some(ready(&output, ImageMime::Webp, width, height))
}

/// Uncompressed 24 and 32 bit bitmaps, reduced to the conventional 40 byte header and the pixels.
fn bmp(bytes: &[u8]) -> Option<RepositoryImageSide> {
    if bytes.len() < 54 {
        return Some(RepositoryImageSide::Unavailable);
    }
    let header_size = u32_le(bytes, 14)?;
    let width = i64::from(i32_le(bytes, 18)?);
    let height = i64::from(i32_le(bytes, 22)?).abs();
    let depth = u16_le(bytes, 28)?;
    let compression = u32_le(bytes, 30)?;
    if ![40, 108, 124].contains(&header_size)
        || u16_le(bytes, 26)? != 1
        || ![24, 32].contains(&depth)
        || compression != 0
    {
        return Some(RepositoryImageSide::Unsupported);
    }
    if let Some(refused) = refused_size(width, height) {
        return Some(refused);
    }
    let start = u64::from(u32_le(bytes, 10)?);
    // Rows are padded to four bytes.
    let size = u64::try_from((width * i64::from(depth) + 31) / 32 * 4 * height).ok()?;
    if start < 14 + u64::from(header_size) || start + size > bytes.len() as u64 {
        return Some(RepositoryImageSide::Unavailable);
    }
    let (start, size) = (usize::try_from(start).ok()?, usize::try_from(size).ok()?);
    // Only the conventional DIB/pixels are retained; do not retain optional profile references.
    let mut output = Vec::with_capacity(54 + size);
    output.extend_from_slice(bytes.get(..54)?);
    put_u32_le(&mut output, 14, 40)?;
    put_u32_le(&mut output, 10, 54)?;
    put_u32_le(&mut output, 2, u32::try_from(54 + size).ok()?)?;
    output.extend_from_slice(bytes.get(start..start + size)?);
    Some(ready(&output, ImageMime::Bmp, width, height))
}

fn png_chunk(output: &mut Vec<u8>, name: &[u8; 4], data: &[u8]) -> Option<()> {
    output.extend_from_slice(&u32::try_from(data.len()).ok()?.to_be_bytes());
    output.extend_from_slice(name);
    output.extend_from_slice(data);
    let mut checksum = crc32fast::Hasher::new();
    checksum.update(name);
    checksum.update(data);
    output.extend_from_slice(&checksum.finalize().to_be_bytes());
    Some(())
}

/// TGA true-color/grayscale, raw or RLE, normalized to inert PNG with both origin bits honored.
fn tga(bytes: &[u8]) -> Option<RepositoryImageSide> {
    let kind = bytes.get(2).copied();
    if bytes.len() < 18 || bytes.get(1) != Some(&0) || !matches!(kind, Some(2 | 3 | 10 | 11)) {
        return Some(RepositoryImageSide::Unsupported);
    }
    let kind = kind?;
    let width = usize::from(u16_le(bytes, 12)?);
    let height = usize::from(u16_le(bytes, 14)?);
    let depth = *bytes.get(16)?;
    let descriptor = *bytes.get(17)?;
    if let Some(refused) = refused_size(i64::try_from(width).ok()?, i64::try_from(height).ok()?) {
        return Some(refused);
    }
    let gray = matches!(kind, 3 | 11);
    let run_length_encoded = kind >= 10;
    let supported_depth = if gray {
        matches!(depth, 8 | 16)
    } else {
        matches!(depth, 24 | 32)
    };
    if !supported_depth || descriptor & 0xc0 != 0 {
        return Some(RepositoryImageSide::Unsupported);
    }
    // One filter byte, then four bytes a pixel.
    let stride = width * 4 + 1;
    let mut rows = vec![0_u8; stride * height];
    let pixels = width * height;
    let step = usize::from(depth / 8);
    let has_alpha = descriptor & 15 != 0 && depth == if gray { 16 } else { 32 };
    let mut offset = 18 + usize::from(*bytes.first()?);
    let mut pixel = 0_usize;
    while pixel < pixels {
        if offset >= bytes.len() {
            return Some(RepositoryImageSide::Unavailable);
        }
        let packet = if run_length_encoded {
            let packet = *bytes.get(offset)?;
            offset += 1;
            packet
        } else {
            0
        };
        let count = if run_length_encoded {
            usize::from(packet & 127) + 1
        } else {
            1
        };
        if pixel + count > pixels {
            return Some(RepositoryImageSide::Unavailable);
        }
        for index in 0..count {
            if offset + step > bytes.len() {
                return Some(RepositoryImageSide::Unavailable);
            }
            let color = bytes.get(offset..offset + step)?;
            let (column, line) = (pixel % width, pixel / width);
            let x = if descriptor & 16 != 0 {
                width - 1 - column
            } else {
                column
            };
            let y = if descriptor & 32 != 0 { line } else { height - 1 - line };
            let at = y * stride + 1 + x * 4;
            let target = rows.get_mut(at..at + 4)?;
            let blue = *color.first()?;
            target[0] = if gray { blue } else { *color.get(2)? };
            target[1] = if gray { blue } else { *color.get(1)? };
            target[2] = blue;
            target[3] = if has_alpha { *color.last()? } else { 255 };
            pixel += 1;
            // A run repeats one stored pixel; a raw packet stores each of its pixels.
            if packet & 128 == 0 || index == count - 1 {
                offset += step;
            }
        }
    }
    let mut header = [0_u8; 13];
    header[..4].copy_from_slice(&u32::try_from(width).ok()?.to_be_bytes());
    header[4..8].copy_from_slice(&u32::try_from(height).ok()?.to_be_bytes());
    header[8] = 8;
    header[9] = 6;
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(1));
    encoder.write_all(&rows).ok()?;
    let compressed = encoder.finish().ok()?;
    let mut output = Vec::with_capacity(compressed.len() + 57);
    output.extend_from_slice(&PNG_SIGNATURE);
    png_chunk(&mut output, b"IHDR", &header)?;
    png_chunk(&mut output, b"IDAT", &compressed)?;
    png_chunk(&mut output, b"IEND", &[])?;
    Some(if output.len() > MAXIMUM_NORMALIZED_BYTES {
        RepositoryImageSide::TooLarge
    } else {
        ready(
            &output,
            ImageMime::Png,
            i64::try_from(width).ok()?,
            i64::try_from(height).ok()?,
        )
    })
}

/// Whether the text holds a processing instruction other than the XML declaration.
///
/// The declaration is `<?xml` in lower case, followed by white space or by `?>`. Anything else
/// that opens with `<?` is refused, also a name that merely begins with `xml`: a style sheet
/// instruction would have the document fetch another resource.
fn has_processing_instruction(text: &str) -> bool {
    text.match_indices("<?").any(|(index, opening)| {
        let declaration = text[index + opening.len()..]
            .strip_prefix("xml")
            .is_some_and(|rest| rest.starts_with("?>") || rest.starts_with([' ', '\t', '\r', '\n']));
        !declaration
    })
}

/// A static SVG document with declared dimensions. The bytes are passed on unchanged.
fn svg(bytes: &[u8]) -> RepositoryImageSide {
    let text = String::from_utf8_lossy(bytes);
    if !SVG_START.is_match(&text) {
        return RepositoryImageSide::Unsupported;
    }
    // SVG is decoded only in secure image mode after the renderer's DOM allowlist check.
    if bytes.len() > MAXIMUM_SVG_BYTES || text.matches('<').count() > MAXIMUM_SVG_TAGS {
        return RepositoryImageSide::TooLarge;
    }
    if SVG_ACTIVE_CONTENT.is_match(&text) || has_processing_instruction(&text) {
        return RepositoryImageSide::Unsupported;
    }
    let root = SVG_ROOT.find(&text).map_or("", |found| found.as_str());
    let first_group = |pattern: &Regex| pattern.captures(root).and_then(|captures| captures.get(1));
    let dimension = |pattern: &Regex| first_group(pattern).map_or(0.0, |value| js_number(value.as_str()));
    let view_box: Option<Vec<f64>> = first_group(&SVG_VIEW_BOX).map(|value| {
        VIEW_BOX_SEPARATOR
            .split(js_trim(value.as_str()))
            .map(js_number)
            .collect()
    });
    // The declared size wins; zero and anything that is not a number fall through to the view box.
    let size = |declared: f64, index: usize| -> f64 {
        let from_view_box = view_box
            .as_ref()
            .and_then(|values| values.get(index))
            .copied()
            .unwrap_or(0.0);
        [declared, from_view_box]
            .into_iter()
            .find(|value| *value != 0.0 && !value.is_nan())
            .unwrap_or(0.0)
            .ceil()
    };
    let width = size(dimension(&SVG_WIDTH), 2);
    let height = size(dimension(&SVG_HEIGHT), 3);
    // A document without a positive size has no pixel size to show it at; that is not damage.
    if width <= 0.0 || height <= 0.0 {
        return RepositoryImageSide::Unsupported;
    }
    let limit = MAXIMUM_DIMENSION as f64;
    if width > limit || height > limit {
        return RepositoryImageSide::TooLarge;
    }
    ready(bytes, ImageMime::Svg, width as i64, height as i64)
}

fn is_decimal_literal(text: &str) -> bool {
    let bytes = text.as_bytes();
    let digits = |from: usize| {
        bytes
            .get(from..)
            .map_or(0, |rest| rest.iter().take_while(|byte| byte.is_ascii_digit()).count())
    };
    let integer = digits(0);
    let mut at = integer;
    let mut fraction = 0;
    if bytes.get(at) == Some(&b'.') {
        fraction = digits(at + 1);
        at += 1 + fraction;
    }
    if integer == 0 && fraction == 0 {
        return false;
    }
    if matches!(bytes.get(at), Some(b'e' | b'E')) {
        at += 1;
        if matches!(bytes.get(at), Some(b'+' | b'-')) {
            at += 1;
        }
        let exponent = digits(at);
        if exponent == 0 {
            return false;
        }
        at += exponent;
    }
    at == bytes.len()
}

/// JavaScript's `Number(text)`: surrounding white space is ignored, the empty string is zero,
/// `0x`, `0o` and `0b` introduce unsigned integers, and anything that is not a complete decimal
/// literal or a signed `Infinity` is NaN.
fn js_number(text: &str) -> f64 {
    let text = text.trim_matches(is_ecmascript_whitespace);
    if text.is_empty() {
        return 0.0;
    }
    for (prefixes, radix) in [(["0x", "0X"], 16_u32), (["0o", "0O"], 8), (["0b", "0B"], 2)] {
        if let Some(digits) = prefixes.iter().find_map(|prefix| text.strip_prefix(prefix)) {
            if digits.is_empty() {
                return f64::NAN;
            }
            return digits
                .chars()
                .try_fold(0.0_f64, |value, character| {
                    character
                        .to_digit(radix)
                        .map(|digit| value * f64::from(radix) + f64::from(digit))
                })
                .unwrap_or(f64::NAN);
        }
    }
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    if unsigned == "Infinity" {
        return if text.starts_with('-') {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    if !is_decimal_literal(unsigned) {
        return f64::NAN;
    }
    text.parse().unwrap_or(f64::NAN)
}

#[cfg(test)]
mod tests;
