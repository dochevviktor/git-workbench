//! The two images of a diff, and the inspection every image passes before the renderer decodes it.
//!
//! Image bytes are repository content and may be hostile. They are bounded in bytes and in pixels,
//! reduced to the chunks that carry pixels, and labelled with a media type from a closed list; the
//! renderer receives nothing else. Reading is local only: a blob is never fetched from a promisor
//! remote, a Git LFS pointer is resolved from the local object cache without starting Git LFS, and
//! a working-tree file is read without following a link out of the working tree.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::additional_image_formats::{additional_image, encode_base64, tag_at, u16_be, u32_be, PNG_SIGNATURE};
use super::diff::{ReadRepositoryDiffInput, RepositoryDiffTarget};
use super::file_history::js_trim;
use super::lfs_payload::{locate_payload, parse_lfs_pointer, RepositoryLfsPointer};
use super::signing::resolve;
use super::working_tree::RepositoryWorkingChangeArea;
use crate::error::{Error, GitError, Result};
use crate::git::{GitRun, RunOptions};
use crate::git_args;
use crate::ipc::strict;
use crate::ipc::validate::is_object_id;
use crate::process::canonicalize_blocking;

/// The largest image, in bytes, that is read or handed to the renderer.
pub const IMAGE_BYTE_LIMIT: usize = 4 * 1024 * 1024;
const PIXEL_LIMIT: u64 = 4_194_304;
const DIMENSION_LIMIT: u64 = 8_192;
const IMAGE_READ_TIMEOUT_MS: u64 = 10_000;
/// The longest `base64` text the contract accepts: the encoding of [`IMAGE_BYTE_LIMIT`] bytes.
const BASE64_LIMIT: usize = 5_592_408;
const READ_CHUNK: usize = 64 * 1024;

static IMAGE_EXTENSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\.(?:png|jpe?g|gif|webp|bmp|tga|svg)$").expect("a valid built-in pattern"));

/// Whether `path` has an extension of a format [`image_from_bytes`] reads.
pub(super) fn has_image_extension(path: &str) -> bool {
    IMAGE_EXTENSION.is_match(path)
}

/// The media types an inspected image can have. The renderer decodes these and nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ImageMime {
    #[serde(rename = "image/png")]
    Png,
    #[serde(rename = "image/jpeg")]
    Jpeg,
    #[serde(rename = "image/gif")]
    Gif,
    #[serde(rename = "image/webp")]
    Webp,
    #[serde(rename = "image/bmp")]
    Bmp,
    #[serde(rename = "image/svg+xml")]
    Svg,
}

/// `repositoryImageSideSchema`: one side of an image comparison.
///
/// Deserialization enforces every bound of the schema, so a value of this type is always one the
/// renderer accepts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "state",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    try_from = "ImageSideDocument"
)]
pub enum RepositoryImageSide {
    /// An inspected image. At most 8,192 pixels on each side and 4,194,304 in all.
    Ready {
        mime: ImageMime,
        width: u32,
        height: u32,
        /// The bytes for the renderer's decoder, at most [`IMAGE_BYTE_LIMIT`] before encoding.
        base64: String,
        /// Original local LFS payload size, when the Git blob itself is only a pointer.
        #[serde(skip_serializing_if = "Option::is_none")]
        byte_length: Option<u32>,
    },
    /// That side does not exist: the file was added, deleted, or is gone from the working tree.
    Missing,
    /// Not an image this reader passes on; the comparison shows metadata only.
    Unsupported,
    /// Over the byte, dimension or pixel limit.
    TooLarge,
    /// Truncated or inconsistent content, or content that could not be read safely.
    Unavailable,
}

impl RepositoryImageSide {
    pub fn is_ready(&self) -> bool {
        matches!(self, RepositoryImageSide::Ready { .. })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum ImageSideState {
    Ready,
    Missing,
    Unsupported,
    TooLarge,
    Unavailable,
}

/// The strict object form of an image side, as the schema describes it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ImageSideDocument {
    state: ImageSideState,
    #[serde(default, deserialize_with = "strict::optional")]
    mime: Option<ImageMime>,
    #[serde(default, deserialize_with = "strict::optional")]
    width: Option<u32>,
    #[serde(default, deserialize_with = "strict::optional")]
    height: Option<u32>,
    #[serde(default, deserialize_with = "strict::optional")]
    base64: Option<String>,
    #[serde(default, deserialize_with = "strict::optional")]
    byte_length: Option<u32>,
}

impl TryFrom<ImageSideDocument> for RepositoryImageSide {
    type Error = &'static str;

    fn try_from(document: ImageSideDocument) -> std::result::Result<Self, Self::Error> {
        let ImageSideDocument {
            state,
            mime,
            width,
            height,
            base64,
            byte_length,
        } = document;
        let state = match state {
            ImageSideState::Ready => {
                let (Some(mime), Some(width), Some(height), Some(base64)) = (mime, width, height, base64) else {
                    return Err("a ready image needs a media type, dimensions and content");
                };
                let side = RepositoryImageSide::Ready {
                    mime,
                    width,
                    height,
                    base64,
                    byte_length,
                };
                return if side.satisfies_contract() {
                    Ok(side)
                } else {
                    Err("the image exceeds the bounds of the contract")
                };
            }
            ImageSideState::Missing => RepositoryImageSide::Missing,
            ImageSideState::Unsupported => RepositoryImageSide::Unsupported,
            ImageSideState::TooLarge => RepositoryImageSide::TooLarge,
            ImageSideState::Unavailable => RepositoryImageSide::Unavailable,
        };
        if mime.is_some() || width.is_some() || height.is_some() || base64.is_some() || byte_length.is_some() {
            return Err("only a ready image carries content");
        }
        Ok(state)
    }
}

impl RepositoryImageSide {
    /// Whether the value is within every bound of `repositoryImageSideSchema`.
    pub(super) fn satisfies_contract(&self) -> bool {
        let RepositoryImageSide::Ready {
            width,
            height,
            base64,
            byte_length,
            ..
        } = self
        else {
            return true;
        };
        let (width, height) = (u64::from(*width), u64::from(*height));
        let content = base64.trim_end_matches('=');
        (1..=DIMENSION_LIMIT).contains(&width)
            && (1..=DIMENSION_LIMIT).contains(&height)
            && width * height <= PIXEL_LIMIT
            && byte_length.is_none_or(|length| length as usize <= IMAGE_BYTE_LIMIT)
            && base64.len() <= BASE64_LIMIT
            && base64.len() - content.len() <= 2
            && !content.is_empty()
            && content
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/')
    }
}

/// The `before` and `after` images of one diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryDiffImages {
    pub before: RepositoryImageSide,
    pub after: RepositoryImageSide,
}

/// The two blobs a single-file patch compares, as its `index` line names them. An ID of zeros
/// stands for a side that does not exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffBlobIds {
    pub before: String,
    pub after: String,
}

/// Inspect before decoding. Additional formats normalize or use the restricted image-only path.
///
/// `path` only selects the TGA reader, which has no signature to go by; pass `""` when there is
/// none. The result never carries more than [`IMAGE_BYTE_LIMIT`] bytes or 4,194,304 pixels.
pub fn image_from_bytes(bytes: &[u8], path: &str) -> RepositoryImageSide {
    if bytes.len() > IMAGE_BYTE_LIMIT {
        return RepositoryImageSide::TooLarge;
    }
    if bytes.get(..8) == Some(&PNG_SIGNATURE[..]) {
        return png(bytes).unwrap_or(RepositoryImageSide::Unavailable);
    }
    if bytes.first() == Some(&0xff) && bytes.get(1) == Some(&0xd8) {
        return jpeg(bytes).unwrap_or(RepositoryImageSide::Unavailable);
    }
    additional_image(bytes, path)
}

fn inspected(bytes: &[u8], mime: ImageMime, width: u64, height: u64) -> RepositoryImageSide {
    if width == 0 || height == 0 {
        return RepositoryImageSide::Unavailable;
    }
    match (u32::try_from(width), u32::try_from(height)) {
        (Ok(pixel_width), Ok(pixel_height))
            if width <= DIMENSION_LIMIT && height <= DIMENSION_LIMIT && width * height <= PIXEL_LIMIT =>
        {
            RepositoryImageSide::Ready {
                mime,
                width: pixel_width,
                height: pixel_height,
                base64: encode_base64(bytes),
                byte_length: None,
            }
        }
        _ => RepositoryImageSide::TooLarge,
    }
}

/// Strip metadata and reject animation/duplicate headers. Keep only raster-bearing chunks; no
/// compressed text/ICC metadata is passed to the renderer's decoder. Chunk names are compared byte
/// for byte, so that a chunk is passed on only under the name the decoder will read. `None` stands
/// for a read past the end of the data.
fn png(bytes: &[u8]) -> Option<RepositoryImageSide> {
    if bytes.len() < 33 || u32_be(bytes, 8)? != 13 || tag_at::<4>(bytes, 12)? != *b"IHDR" {
        return Some(RepositoryImageSide::Unavailable);
    }
    let width = u64::from(u32_be(bytes, 16)?);
    let height = u64::from(u32_be(bytes, 20)?);
    let mut output = Vec::with_capacity(bytes.len());
    output.extend_from_slice(bytes.get(..8)?);
    let mut ended = false;
    let mut offset = 8_usize;
    while offset < bytes.len() {
        if offset + 12 > bytes.len() {
            return Some(RepositoryImageSide::Unavailable);
        }
        let length = u64::from(u32_be(bytes, offset)?);
        let kind = tag_at::<4>(bytes, offset + 4)?;
        let end = offset as u64 + 12 + length;
        if end > bytes.len() as u64 || (&kind == b"IHDR" && offset != 8) {
            return Some(RepositoryImageSide::Unavailable);
        }
        let end = usize::try_from(end).ok()?;
        match &kind {
            b"acTL" | b"fcTL" | b"fdAT" => return Some(RepositoryImageSide::Unsupported),
            b"IHDR" | b"PLTE" | b"tRNS" | b"IDAT" | b"IEND" => output.extend_from_slice(bytes.get(offset..end)?),
            // An unknown chunk is skipped only when its name marks it as ancillary.
            _ if !kind[0].is_ascii_lowercase() => return Some(RepositoryImageSide::Unsupported),
            _ => {}
        }
        offset = end;
        if &kind == b"IEND" {
            ended = length == 0 && offset == bytes.len();
            break;
        }
    }
    if !ended {
        return Some(RepositoryImageSide::Unavailable);
    }
    Some(inspected(&output, ImageMime::Png, width, height))
}

/// Baseline/progressive JPEG only. Ignore orientation/ICC/EXIF metadata, preserving an unrotated
/// pixel coordinate system and bounding decoding by the SOF dimensions. `None` stands for a read
/// past the end of the data.
fn jpeg(bytes: &[u8]) -> Option<RepositoryImageSide> {
    let (mut width, mut height) = (0_u64, 0_u64);
    let mut output = Vec::with_capacity(bytes.len());
    output.extend_from_slice(bytes.get(..2)?);
    let (mut scanned, mut ended) = (false, false);
    let mut offset = 2_usize;
    while offset < bytes.len() {
        let start = offset;
        if bytes.get(offset) != Some(&0xff) {
            return Some(RepositoryImageSide::Unavailable);
        }
        offset += 1;
        while bytes.get(offset) == Some(&0xff) {
            offset += 1;
        }
        let marker = bytes.get(offset).copied();
        offset += 1;
        if marker == Some(0xd9) {
            ended = offset == bytes.len();
            output.extend_from_slice(bytes.get(start..offset)?);
            break;
        }
        let Some(marker) = marker else {
            return Some(RepositoryImageSide::Unavailable);
        };
        if offset + 2 > bytes.len() {
            return Some(RepositoryImageSide::Unavailable);
        }
        let length = usize::from(u16_be(bytes, offset)?);
        if length < 2 || offset + length > bytes.len() {
            return Some(RepositoryImageSide::Unavailable);
        }
        let application = (0xe0..=0xef).contains(&marker);
        if marker == 0xc0 || marker == 0xc2 {
            if width != 0 || length < 8 || bytes.get(offset + 2) != Some(&8) {
                return Some(RepositoryImageSide::Unavailable);
            }
            height = u64::from(u16_be(bytes, offset + 3)?);
            width = u64::from(u16_be(bytes, offset + 5)?);
        } else if ![0xc4, 0xdb, 0xdd, 0xda, 0xfe].contains(&marker) && !application {
            return Some(RepositoryImageSide::Unsupported);
        }
        if marker == 0xda {
            if width == 0 || height == 0 {
                return Some(RepositoryImageSide::Unavailable);
            }
            scanned = true;
        }
        if !application && marker != 0xfe {
            output.extend_from_slice(bytes.get(start..offset + length)?);
        }
        offset += length;
        if marker == 0xda {
            // Entropy-coded data runs to the next marker that is neither a stuffed byte nor a restart.
            let entropy_start = offset;
            while offset < bytes.len() {
                if bytes.get(offset) != Some(&0xff) {
                    offset += 1;
                    continue;
                }
                match bytes.get(offset + 1) {
                    Some(0 | 0xd0..=0xd7) => offset += 2,
                    _ => break,
                }
            }
            output.extend_from_slice(bytes.get(entropy_start..offset)?);
        }
    }
    if !scanned || !ended {
        return Some(RepositoryImageSide::Unavailable);
    }
    Some(inspected(&output, ImageMime::Jpeg, width, height))
}

fn cancelled(cancel: Option<&CancellationToken>) -> bool {
    cancel.is_some_and(CancellationToken::is_cancelled)
}

/// The JavaScript line terminators, which is where a multi-line pattern of the original anchors.
fn lines(content: &str) -> impl Iterator<Item = &str> {
    content.split(['\n', '\r', '\u{2028}', '\u{2029}'])
}

fn hexadecimal_prefix(value: &str) -> (&str, &str) {
    let end = value
        .bytes()
        .position(|byte| !matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        .unwrap_or(value.len());
    value.split_at(end)
}

/// The IDs of an `index <before>..<after>` line.
fn index_line(line: &str) -> Option<DiffBlobIds> {
    let (before, rest) = hexadecimal_prefix(line.strip_prefix("index ")?);
    let (after, _) = hexadecimal_prefix(rest.strip_prefix("..")?);
    (!before.is_empty() && !after.is_empty()).then(|| DiffBlobIds {
        before: before.to_owned(),
        after: after.to_owned(),
    })
}

fn is_zero_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|byte| byte == b'0')
}

/// Reads both images of the patch in `content`, which is the text diff of `input.target`.
///
/// Identifies the blobs with [`read_diff_blob_ids`] and reads them with
/// [`read_images_of_blobs`]; a caller that already knows the blobs calls the latter.
pub async fn read_diff_images(
    runner: &dyn GitRun,
    input: &ReadRepositoryDiffInput,
    content: &str,
) -> Result<RepositoryDiffImages> {
    let ids = read_diff_blob_ids(runner, input, content).await?;
    read_images_of_blobs(runner, input, ids.as_ref()).await
}

/// Reads both images of the diff of `input.target`, whose blobs are `ids`.
///
/// The `before` image is the blob the patch starts from. The `after` image is the file on disk
/// for an unstaged, untracked or ignored change, and the blob the patch ends at otherwise; a blob
/// that is on both sides is read once. Without `ids`, for a patch that does not name exactly one
/// pair of blobs, both sides are `unavailable`. A side that cannot be read is answered with its
/// state; the read fails only when it is cancelled, times out, or Git cannot be run.
pub async fn read_images_of_blobs(
    runner: &dyn GitRun,
    input: &ReadRepositoryDiffInput,
    ids: Option<&DiffBlobIds>,
) -> Result<RepositoryDiffImages> {
    let Some(ids) = ids else {
        return Ok(RepositoryDiffImages {
            before: RepositoryImageSide::Unavailable,
            after: RepositoryImageSide::Unavailable,
        });
    };
    let before = blob_image(runner, input, &ids.before).await?;
    let after = match &input.target {
        RepositoryDiffTarget::Working { area, .. } if *area != RepositoryWorkingChangeArea::Staged => {
            working_image(runner, input).await?
        }
        _ if ids.after == ids.before => before.clone(),
        _ => blob_image(runner, input, &ids.after).await?,
    };
    if cancelled(input.cancel.as_ref()) {
        return Err(GitError::Cancelled.into());
    }
    Ok(RepositoryDiffImages { before, after })
}

async fn blob_image(runner: &dyn GitRun, input: &ReadRepositoryDiffInput, id: &str) -> Result<RepositoryImageSide> {
    if is_zero_id(id) {
        return Ok(RepositoryImageSide::Missing);
    }
    if !is_object_id(id) {
        return Ok(RepositoryImageSide::Unavailable);
    }
    let options = RunOptions::new(&input.cwd)
        .cancel(input.cancel.clone())
        .timeout_ms(IMAGE_READ_TIMEOUT_MS)
        .max_output_bytes(IMAGE_BYTE_LIMIT)
        .env("GIT_NO_LAZY_FETCH", "1");
    match runner.run(&git_args!["cat-file", "blob", id], options).await {
        Ok(result) => resolve_lfs_image(runner, input, result.stdout).await,
        Err(error) if error.is_output_limit() => Ok(RepositoryImageSide::TooLarge),
        Err(error) if error.is_git_command() => Ok(RepositoryImageSide::Unavailable),
        Err(error) => Err(error),
    }
}

/// The blob IDs of the single file `content` is the patch of, or `None` when the patch does not
/// identify one pair.
pub async fn read_diff_blob_ids(
    runner: &dyn GitRun,
    input: &ReadRepositoryDiffInput,
    content: &str,
) -> Result<Option<DiffBlobIds>> {
    // Multi-parent/multi-patch diffs must not present an arbitrary pair as the whole diff.
    if lines(content).filter(|line| line.starts_with("diff --git ")).count() != 1 {
        return Ok(None);
    }
    let mut indexes = lines(content).filter_map(index_line);
    match (indexes.next(), indexes.next()) {
        (Some(ids), None) => return Ok(Some(ids)),
        (Some(_), Some(_)) => return Ok(None),
        (None, _) => {}
    }
    let previous_path = input.target.previous_path().filter(|path| !path.is_empty());
    if !lines(content).any(|line| line == "similarity index 100%") || previous_path.is_none() {
        return Ok(None);
    }
    // Rename-only patches omit their index line. Both sides are the exact new-path blob in this case.
    let revision = match &input.target {
        RepositoryDiffTarget::Commit { commit_id, .. } => commit_id.as_str(),
        _ => "",
    };
    let object = format!("{revision}:{}", input.target.path());
    let options = RunOptions::new(&input.cwd)
        .timeout_ms(IMAGE_READ_TIMEOUT_MS)
        .max_output_bytes(1_024)
        .cancel(input.cancel.clone())
        .env("GIT_NO_LAZY_FETCH", "1");
    match runner
        .run(&git_args!["rev-parse", "--verify", "--end-of-options", object], options)
        .await
    {
        Ok(result) => {
            let text = result.text();
            let id = js_trim(&text);
            Ok(is_object_id(id).then(|| DiffBlobIds {
                before: id.to_owned(),
                after: id.to_owned(),
            }))
        }
        Err(error) if error.is_git_command() => Ok(None),
        Err(error) => Err(error),
    }
}

/// What reading a file for an image came to.
enum FileRead {
    Content(Vec<u8>),
    State(RepositoryImageSide),
    Cancelled,
}

/// Opens a file for reading without following a link in its place, and without waiting on an entry
/// that is not a regular file after all.
fn open_without_following(path: &Path) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32);
    }
    options.open(path)
}

/// Reads until `capacity` bytes are read or the file ends. `None` when cancelled in between.
fn read_up_to(
    file: &mut File,
    capacity: usize,
    cancel: Option<&CancellationToken>,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut buffer = vec![0_u8; capacity];
    let mut count = 0;
    while count < capacity {
        if cancelled(cancel) {
            return Ok(None);
        }
        let end = capacity.min(count + READ_CHUNK);
        match file.read(&mut buffer[count..end]) {
            Ok(0) => break,
            Ok(read) => count += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    buffer.truncate(count);
    Ok(Some(buffer))
}

/// Where the open file really is. On Linux this asks about the descriptor itself, closing the
/// parent-symlink race.
#[cfg(target_os = "linux")]
fn opened_path(file: &File, _path: &Path) -> std::io::Result<std::path::PathBuf> {
    use std::os::fd::AsRawFd;
    canonicalize_blocking(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(not(target_os = "linux"))]
fn opened_path(_file: &File, path: &Path) -> std::io::Result<std::path::PathBuf> {
    canonicalize_blocking(path)
}

/// Whether the open file is the entry that was examined at `path` before it was opened.
#[cfg(unix)]
fn is_same_file(_path: &Path, selected: &std::fs::Metadata, opened: &File) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let opened = opened.metadata()?;
    Ok(opened.dev() == selected.dev() && opened.ino() == selected.ino())
}

/// Windows tells files apart through a handle, so the entry is opened once more for it.
#[cfg(windows)]
fn is_same_file(path: &Path, _selected: &std::fs::Metadata, opened: &File) -> std::io::Result<bool> {
    let selected = winapi_util::file::information(winapi_util::Handle::from_path_any(path)?)?;
    let opened = winapi_util::file::information(opened)?;
    Ok(
        selected.volume_serial_number() == opened.volume_serial_number()
            && selected.file_index() == opened.file_index(),
    )
}

#[cfg(not(any(unix, windows)))]
fn is_same_file(_path: &Path, _selected: &std::fs::Metadata, _opened: &File) -> std::io::Result<bool> {
    Ok(true)
}

fn read_working_file(cwd: &Path, path: &Path, cancel: Option<&CancellationToken>) -> std::io::Result<FileRead> {
    let outside = || Ok(FileRead::State(RepositoryImageSide::Unavailable));
    let root = canonicalize_blocking(cwd)?;
    if !canonicalize_blocking(path)?.starts_with(&root) {
        return outside();
    }
    let info = std::fs::symlink_metadata(path)?;
    if !info.is_file() {
        return Ok(FileRead::State(RepositoryImageSide::Unsupported));
    }
    let mut file = open_without_following(path)?;
    if !opened_path(&file, path)?.starts_with(&root) {
        return outside();
    }
    let details = file.metadata()?;
    if !details.is_file() || !is_same_file(path, &info, &file)? {
        return outside();
    }
    if details.len() > IMAGE_BYTE_LIMIT as u64 {
        return Ok(FileRead::State(RepositoryImageSide::TooLarge));
    }
    // One byte more than the size, so that a file that grew is noticed rather than cut short.
    let capacity = usize::try_from(details.len()).map_or(IMAGE_BYTE_LIMIT, |size| size.min(IMAGE_BYTE_LIMIT)) + 1;
    let Some(content) = read_up_to(&mut file, capacity, cancel)? else {
        return Ok(FileRead::Cancelled);
    };
    let after = file.metadata()?;
    if content.len() as u64 != details.len() || after.modified()? != details.modified()? || after.len() != details.len()
    {
        return outside();
    }
    Ok(FileRead::Content(content))
}

/// The image in the working tree at the target's path. A file that does not exist is `missing`;
/// anything else that cannot be read as a regular file inside the working tree is refused.
async fn working_image(runner: &dyn GitRun, input: &ReadRepositoryDiffInput) -> Result<RepositoryImageSide> {
    let path = resolve(&input.cwd, Path::new(input.target.path()));
    let cwd = input.cwd.clone();
    let cancel = input.cancel.clone();
    let read = tokio::task::spawn_blocking(move || read_working_file(&cwd, &path, cancel.as_ref()))
        .await
        .map_err(|_| Error::internal("The working-tree image could not be read."))?;
    match read {
        Ok(FileRead::Content(bytes)) => resolve_lfs_image(runner, input, bytes).await,
        Ok(FileRead::State(state)) => Ok(state),
        Ok(FileRead::Cancelled) => Err(GitError::Cancelled.into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(RepositoryImageSide::Missing),
        Err(_) => Ok(RepositoryImageSide::Unavailable),
    }
}

fn read_lfs_payload(
    path: &Path,
    pointer: &RepositoryLfsPointer,
    cancel: Option<&CancellationToken>,
) -> std::io::Result<FileRead> {
    let unavailable = || Ok(FileRead::State(RepositoryImageSide::Unavailable));
    let mut file = open_without_following(path)?;
    let info = file.metadata()?;
    if !info.is_file() || info.len() != pointer.size {
        return unavailable();
    }
    let Ok(size) = usize::try_from(pointer.size) else {
        return unavailable();
    };
    let Some(content) = read_up_to(&mut file, size + 1, cancel)? else {
        return Ok(FileRead::Cancelled);
    };
    let digest = hex::encode(Sha256::digest(&content));
    if content.len() != size || Some(digest.as_str()) != pointer.oid.get(7..) {
        return unavailable();
    }
    Ok(FileRead::Content(content))
}

/// The image in `bytes`, or, when they are a Git LFS pointer, the image in the object it names in
/// the local LFS cache. The object must have the pointer's size and digest. Nothing is downloaded.
/// An object that cannot be found, opened or verified is `unavailable`.
async fn resolve_lfs_image(
    runner: &dyn GitRun,
    input: &ReadRepositoryDiffInput,
    bytes: Vec<u8>,
) -> Result<RepositoryImageSide> {
    let pointer = if bytes.len() <= 1_024 {
        parse_lfs_pointer(&String::from_utf8_lossy(&bytes))
    } else {
        None
    };
    let Some(pointer) = pointer else {
        return Ok(image_from_bytes(&bytes, input.target.path()));
    };
    if pointer.size > IMAGE_BYTE_LIMIT as u64 {
        return Ok(RepositoryImageSide::TooLarge);
    }
    // The lookup runs Git without the token of this read: a read that was cancelled stops here
    // and does not start it.
    if cancelled(input.cancel.as_ref()) {
        return Err(GitError::Cancelled.into());
    }
    // One image that cannot be found or opened must not take the other side and the text of the
    // diff with it. Only a cancelled read ends here.
    let payload = match locate_payload(runner, &input.cwd, &pointer).await {
        Ok(payload) => payload.filter(|payload| payload.byte_length == pointer.size),
        Err(error) if error.is_cancelled() => return Err(error),
        Err(_) if cancelled(input.cancel.as_ref()) => return Err(GitError::Cancelled.into()),
        Err(_) => None,
    };
    let Some(payload) = payload else {
        return Ok(RepositoryImageSide::Unavailable);
    };
    let cancel = input.cancel.clone();
    let expected = pointer.clone();
    let read = tokio::task::spawn_blocking(move || read_lfs_payload(&payload.path, &expected, cancel.as_ref()))
        .await
        .map_err(|_| Error::internal("The LFS image could not be read."))?;
    let Ok(read) = read else {
        return Ok(RepositoryImageSide::Unavailable);
    };
    match read {
        FileRead::Content(content) => Ok(match image_from_bytes(&content, input.target.path()) {
            RepositoryImageSide::Ready {
                mime,
                width,
                height,
                base64,
                ..
            } => RepositoryImageSide::Ready {
                mime,
                width,
                height,
                base64,
                byte_length: u32::try_from(pointer.size).ok(),
            },
            other => other,
        }),
        FileRead::State(state) => Ok(state),
        FileRead::Cancelled => Err(GitError::Cancelled.into()),
    }
}

#[cfg(test)]
pub(crate) mod fixtures;
#[cfg(test)]
mod tests;
