use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::json;

use super::fixtures::{
    bmp_fixture, gif_fixture, jpeg_segment, lfs_pointer, png_chunk, png_fixture, png_fixture_of, png_of_rows,
    svg_fixture, tga_fixture,
};
use super::*;
use crate::error::{GitCommandError, OutputStream};
use crate::git::{CommandResult, GitRunner, GitVersion};
use crate::repositories::diff::{
    read_repository_diff, RepositoryDiff, RepositoryDiffBinaryMetadata, RepositoryDiffOptions,
};
use crate::repositories::revision::{read_revision_blob, ReadRevisionBlobInput};
use crate::testing::contract::sample;
use crate::testing::{temporary_directory, TempRepo};

use RepositoryImageSide::{Missing, TooLarge, Unavailable, Unsupported};
use RepositoryWorkingChangeArea::{Ignored, Staged, Unstaged, Untracked};

fn repository_id() -> String {
    format!("repo-{}", "a".repeat(64))
}

fn working(area: RepositoryWorkingChangeArea, path: &str) -> RepositoryDiffTarget {
    RepositoryDiffTarget::Working {
        area,
        path: path.to_owned(),
        previous_path: None,
    }
}

fn commit_target(commit_id: &str, path: &str) -> RepositoryDiffTarget {
    RepositoryDiffTarget::Commit {
        commit_id: commit_id.to_owned(),
        path: path.to_owned(),
        previous_path: None,
    }
}

fn with_images() -> RepositoryDiffOptions {
    RepositoryDiffOptions {
        include_images: Some(true),
        ..RepositoryDiffOptions::default()
    }
}

fn input(cwd: impl Into<PathBuf>, target: RepositoryDiffTarget) -> ReadRepositoryDiffInput {
    ReadRepositoryDiffInput::new(repository_id(), cwd, target)
}

/// The diff of `target` with both images, read with real Git.
async fn diff(repository: &TempRepo, target: RepositoryDiffTarget) -> RepositoryDiff {
    let diff = read_repository_diff(
        &*repository.runner,
        input(&repository.path, target).options(with_images()),
    )
    .await
    .unwrap();
    sample("repositoryDiffSchema", &diff);
    diff
}

fn images(before: RepositoryImageSide, after: RepositoryImageSide) -> Option<RepositoryDiffImages> {
    Some(RepositoryDiffImages { before, after })
}

fn inspect(bytes: &[u8]) -> RepositoryImageSide {
    let side = image_from_bytes(bytes, "");
    sample("repositoryImageSideSchema", &side);
    side
}

fn decoded(side: &RepositoryImageSide) -> Vec<u8> {
    use base64::Engine;
    match side {
        RepositoryImageSide::Ready { base64, .. } => base64::engine::general_purpose::STANDARD.decode(base64).unwrap(),
        other => panic!("expected a ready image, got {other:?}"),
    }
}

/// Retain spaces, Unicode and leading dashes while using a legal native filename.
fn fixture_name(value: &str) -> String {
    if cfg!(windows) {
        value
            .chars()
            .map(|character| {
                if matches!(character, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || character < ' ' {
                    ' '
                } else {
                    character
                }
            })
            .collect()
    } else {
        value.to_owned()
    }
}

fn with_u32_be(mut bytes: Vec<u8>, at: usize, value: u32) -> Vec<u8> {
    bytes[at..at + 4].copy_from_slice(&value.to_be_bytes());
    bytes
}

fn failed(exit_code: i32) -> Error {
    GitError::Command(Box::new(GitCommandError {
        args: Vec::new(),
        exit_code: Some(exit_code),
        signal: None,
        stdout: Vec::new(),
        stderr: String::from("fatal: scripted"),
    }))
    .into()
}

fn succeeded(stdout: impl Into<Vec<u8>>) -> Result<CommandResult> {
    Ok(CommandResult {
        stdout: stdout.into(),
        stderr: String::new(),
        exit_code: 0,
    })
}

type Answer = Box<dyn Fn(&[String]) -> Result<CommandResult> + Send + Sync>;

/// Answers each command from its arguments and records what it was asked to run.
struct Scripted {
    answer: Answer,
    calls: Mutex<Vec<(Vec<String>, RunOptions)>>,
}

impl Scripted {
    fn new(answer: impl Fn(&[String]) -> Result<CommandResult> + Send + Sync + 'static) -> Self {
        Self {
            answer: Box::new(answer),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn commands(&self) -> Vec<Vec<String>> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(args, _)| args.clone())
            .collect()
    }
}

#[async_trait]
impl GitRun for Scripted {
    fn executable(&self) -> String {
        "git".to_owned()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.calls.lock().unwrap().push((args.to_vec(), options));
        (self.answer)(args)
    }

    async fn version(&self) -> Result<GitVersion> {
        Err(Error::internal("The scripted runner has no version."))
    }
}

/// Runs real Git and records the arguments of every command.
struct Recording {
    inner: Arc<GitRunner>,
    commands: Mutex<Vec<Vec<String>>>,
}

#[async_trait]
impl GitRun for Recording {
    fn executable(&self) -> String {
        self.inner.executable()
    }

    async fn run(&self, args: &[String], options: RunOptions) -> Result<CommandResult> {
        self.commands.lock().unwrap().push(args.to_vec());
        self.inner.run(args, options).await
    }

    async fn version(&self) -> Result<GitVersion> {
        self.inner.version().await
    }
}

fn patch(before: &str, after: &str) -> String {
    format!("diff --git a/image.png b/image.png\nindex {before}..{after} 100644\n")
}

fn zeros() -> String {
    "0".repeat(40)
}

// ---------------------------------------------------------------------------------------------
// tests/unit/image-diff.test.ts
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn reads_the_correct_immutable_index_and_worktree_bytes_root_additions_amendments_and_deletions_without_writing_git(
) {
    let repository = TempRepo::init().await;
    let old = png_fixture();
    let staged = png_fixture_of(160, 120, true);
    let local = png_fixture_of(80, 90, true);
    repository.write("image.png", &old);
    repository.git(&["add", "."]).await;
    repository.git(&["commit", "-qm", "root"]).await;
    let root_id = repository.head().await;
    let added = diff(&repository, commit_target(&root_id, "image.png")).await;
    assert_eq!(added.images, images(Missing, inspect(&old)));

    repository.write("image.png", &staged);
    repository.git(&["add", "."]).await;
    repository.write("image.png", &local);
    let status = repository.git(&["status", "--porcelain=v2"]).await;
    let index = repository.git(&["ls-files", "--stage"]).await;
    assert_eq!(
        diff(&repository, working(Staged, "image.png")).await.images,
        images(inspect(&old), inspect(&staged))
    );
    let unstaged = diff(&repository, working(Unstaged, "image.png")).await;
    assert_eq!(unstaged.images, images(inspect(&staged), inspect(&local)));
    assert_eq!(
        unstaged.binary_metadata,
        Some(RepositoryDiffBinaryMetadata {
            before_bytes: Some(staged.len() as u64),
            after_bytes: Some(local.len() as u64),
        })
    );
    let amended = diff(
        &repository,
        RepositoryDiffTarget::Amend {
            path: "image.png".to_owned(),
            previous_path: None,
        },
    )
    .await;
    assert_eq!(amended.images, images(Missing, inspect(&staged)));
    assert_eq!(repository.git(&["status", "--porcelain=v2"]).await, status);
    assert_eq!(repository.git(&["ls-files", "--stage"]).await, index);

    repository.git(&["commit", "-qm", "second"]).await;
    let id = repository.head().await;
    assert_eq!(
        diff(&repository, commit_target(&id, "image.png")).await.images,
        images(inspect(&old), inspect(&staged))
    );
    std::fs::remove_file(repository.path.join("image.png")).unwrap();
    assert_eq!(
        diff(&repository, working(Unstaged, "image.png")).await.images,
        images(inspect(&staged), Missing)
    );
    repository.git(&["add", "-u"]).await;
    assert_eq!(
        diff(&repository, working(Staged, "image.png"))
            .await
            .images
            .unwrap()
            .after,
        Missing
    );
}

#[tokio::test]
async fn an_image_whose_folder_became_a_file_is_missing_not_unavailable() {
    let repository = TempRepo::init().await;
    let png = png_fixture();
    repository.write("folder/image.png", &png);
    repository.git(&["add", "."]).await;
    repository.git(&["commit", "-qm", "base"]).await;
    std::fs::remove_dir_all(repository.path.join("folder")).unwrap();
    repository.write("folder", "a file\n");
    assert_eq!(
        diff(&repository, working(Unstaged, "folder/image.png")).await.images,
        images(inspect(&png), Missing)
    );
}

#[tokio::test]
async fn handles_untracked_ignored_unusual_paths_and_a_changed_rename() {
    let repository = TempRepo::init().await;
    let path = fixture_name("-snow \u{2603}\n.png");
    let png = png_fixture();
    repository.write(&path, &png);
    assert_eq!(
        diff(&repository, working(Untracked, &path)).await.images,
        images(Missing, inspect(&png))
    );
    repository.write(".gitignore", "*.ignored\n");
    repository.write("sample.ignored", &png);
    assert_eq!(
        diff(&repository, working(Ignored, "sample.ignored"))
            .await
            .images
            .unwrap()
            .after,
        inspect(&png)
    );
    repository.git(&["add", "--", &path]).await;
    repository.git(&["commit", "-qm", "base"]).await;
    std::fs::rename(repository.path.join(&path), repository.path.join("image.png")).unwrap();
    // Add ancillary metadata to retain rename similarity while changing raw content.
    let end = png.len() - 12;
    repository.write(
        "image.png",
        [&png[..end], &png_chunk(b"tEXt", b"note\0changed"), &png[end..]].concat(),
    );
    repository.git(&["add", "-A"]).await;
    let renamed = diff(
        &repository,
        RepositoryDiffTarget::Working {
            area: Staged,
            path: "image.png".to_owned(),
            previous_path: Some(path),
        },
    )
    .await;
    assert_eq!(renamed.images, images(inspect(&png), inspect(&png)));
}

#[tokio::test]
async fn bounds_byte_and_pixel_reads_and_preserves_unsupported_content_as_metadata() {
    let repository = TempRepo::init().await;
    repository.write("image.png", vec![0_u8; IMAGE_BYTE_LIMIT + 1]);
    assert_eq!(
        diff(&repository, working(Untracked, "image.png"))
            .await
            .images
            .unwrap()
            .after,
        TooLarge
    );
    let huge = with_u32_be(png_fixture(), 16, 9000);
    assert_eq!(inspect(&huge), TooLarge);
    let huge = with_u32_be(with_u32_be(huge, 16, 3000), 20, 3000);
    assert_eq!(inspect(&huge), TooLarge);
    assert_eq!(inspect(b"<svg onload=\"alert(1)\"></svg>"), Unsupported);
    assert_eq!(inspect(&png_fixture()[..40]), Unavailable);
    let png = png_fixture();
    assert_eq!(
        inspect(&[&png[..33], &png_chunk(b"acTL", &[0; 8]), &png[33..]].concat()),
        Unsupported
    );
    repository.write("image.png", [0_u8, 1, 2, 3]);
    assert_eq!(
        diff(&repository, working(Untracked, "image.png"))
            .await
            .images
            .unwrap()
            .after,
        Unsupported
    );
}

#[tokio::test]
async fn refuses_symlink_content_escaped_parent_directories_and_ambiguous_multiple_patches() {
    let repository = TempRepo::init().await;
    let runner = &*repository.runner;
    let outside = temporary_directory("git-workbench-image-outside-");
    std::fs::write(outside.path().join("image.png"), png_fixture()).unwrap();
    let patch = format!("diff --git a/image.png b/image.png\nindex {}..{}\n", zeros(), zeros());
    let read = |path: &str, patch: String| {
        let input = input(&repository.path, working(Untracked, path));
        async move { read_diff_images(runner, &input, &patch).await.unwrap() }
    };
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.path().join("image.png"), repository.path.join("image.png")).unwrap();
        assert_eq!(read("image.png", patch.clone()).await.after, Unavailable);
        std::os::unix::fs::symlink(outside.path(), repository.path.join("linked")).unwrap();
        assert_eq!(read("linked/image.png", patch.clone()).await.after, Unavailable);
    }
    assert_eq!(read("image.png", format!("{patch}{patch}")).await.before, Unavailable);
    std::fs::create_dir(repository.path.join("directory")).unwrap();
    assert_eq!(read("directory", patch.clone()).await.after, Unsupported);
}

#[tokio::test]
async fn propagates_cancellation_of_a_blob_read_and_rejects_unbounded_or_executable_image_dtos() {
    let runner = Scripted::new(|_| Err(GitError::Cancelled.into()));
    let error = read_diff_images(
        &runner,
        &input("/unused", commit_target(&"a".repeat(40), "image.png")),
        &patch(&"a".repeat(40), &"b".repeat(40)),
    )
    .await
    .unwrap_err();
    assert!(error.is_cancelled());

    let ready = sample("repositoryImageSideSchema", &inspect(&png_fixture()));
    let altered = |key: &str, value: serde_json::Value| {
        let mut document = ready.clone();
        document[key] = value;
        serde_json::from_value::<RepositoryImageSide>(document)
    };
    assert!(serde_json::from_value::<RepositoryImageSide>(ready.clone()).is_ok());
    assert!(altered("mime", json!("text/html")).is_err());
    assert!(
        altered("width", json!(8192)).is_ok(),
        "8192 by 120 is within the bounds"
    );
    let mut square = ready.clone();
    square["width"] = json!(8192);
    square["height"] = json!(8192);
    assert!(serde_json::from_value::<RepositoryImageSide>(square).is_err());
    assert!(altered("base64", json!("file:///etc/passwd")).is_err());
}

#[test]
fn checks_jpeg_frames_across_scans_and_strips_metadata_before_sandboxed_decoding() {
    // Header-level fixture; real JPEG decoding is exercised in the desktop scenario.
    let start = [0xff_u8, 0xd8];
    let frame = jpeg_segment(0xc2, &[8, 0, 10, 0, 20, 1, 1, 0x11, 0]);
    let scan = jpeg_segment(0xda, &[1, 1, 0, 0, 63, 0]);
    let end = vec![0xff, 0xd9];
    let body = vec![23, 0xff, 0, 17, 0xff, 0xd0, 42];
    let clean = [&start[..], &frame, &scan, &body, &scan, &body, &end].concat();
    let metadata = jpeg_segment(0xe1, &[69, 88, 73, 70, 0]);
    let tagged = [
        &start[..],
        &metadata,
        &frame,
        &scan,
        &body,
        &metadata,
        &scan,
        &body,
        &end,
    ]
    .concat();
    let side = inspect(&tagged);
    assert_eq!(decoded(&side), clean);
    assert_eq!(
        side,
        RepositoryImageSide::Ready {
            mime: ImageMime::Jpeg,
            width: 20,
            height: 10,
            base64: encode_base64(&clean),
            byte_length: None,
        }
    );
    assert_eq!(
        inspect(&[&start[..], &frame, &scan, &body, &frame, &end].concat()),
        Unavailable
    );
    assert_eq!(
        inspect(&[&start[..], &frame, &scan, &body, &jpeg_segment(0xdc, &[20, 20]), &end].concat()),
        Unsupported
    );
    assert_eq!(inspect(&clean[..clean.len() - 2]), Unavailable);
}

// ---------------------------------------------------------------------------------------------
// tests/unit/p10-images.test.ts
// ---------------------------------------------------------------------------------------------

/// Places `bytes` in the repository's local LFS cache, as a download would have.
fn cache(repository: &TempRepo, bytes: &[u8]) -> PathBuf {
    let oid = hex::encode(Sha256::digest(bytes));
    let directory = repository
        .git_dir()
        .join("lfs/objects")
        .join(&oid[..2])
        .join(&oid[2..4]);
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join(oid);
    std::fs::write(&path, bytes).unwrap();
    path
}

fn with_byte_length(side: RepositoryImageSide, length: usize) -> RepositoryImageSide {
    match side {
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
            byte_length: Some(length as u32),
        },
        other => panic!("expected a ready image, got {other:?}"),
    }
}

#[tokio::test]
async fn compares_exact_cached_historical_lfs_images_and_preserves_missing_payloads_without_executing_lfs_or_downloading(
) {
    let repository = TempRepo::init().await;
    let git = Recording {
        inner: repository.runner.clone(),
        commands: Mutex::new(Vec::new()),
    };
    let old = png_fixture();
    let next = png_fixture_of(160, 120, true);
    cache(&repository, &old);
    let next_cache = cache(&repository, &next);
    repository.write("image.png", lfs_pointer(&old));
    repository.write("shape.svg", svg_fixture());
    repository.git(&["add", "."]).await;
    repository.git(&["commit", "-qm", "old"]).await;
    repository.write("image.png", lfs_pointer(&next));
    repository.git(&["add", "."]).await;
    repository.git(&["commit", "-qm", "new"]).await;
    let head = repository.head().await;
    let request = |target: RepositoryDiffTarget| input(&repository.path, target).options(with_images());

    let compared = read_repository_diff(&git, request(commit_target(&head, "image.png")))
        .await
        .unwrap();
    sample("repositoryDiffSchema", &compared);
    assert_eq!(
        compared.images,
        images(
            with_byte_length(inspect(&old), old.len()),
            with_byte_length(inspect(&next), next.len())
        )
    );
    std::fs::remove_file(next_cache).unwrap();
    let missing = read_repository_diff(&git, request(commit_target(&head, "image.png")))
        .await
        .unwrap();
    assert_eq!(missing.images.unwrap().after, Unavailable);
    assert!(!git
        .commands
        .lock()
        .unwrap()
        .iter()
        .any(|args| args.first().map(String::as_str) == Some("lfs")));
    assert_eq!(repository.read("image.png"), lfs_pointer(&next));

    let blob = read_revision_blob(
        &git,
        ReadRevisionBlobInput {
            repository_id: repository_id(),
            cwd: repository.path.clone(),
            commit_id: head.clone(),
            path: "shape.svg".to_owned(),
        },
    )
    .await
    .unwrap();
    sample("repositoryRevisionBlobSchema", &blob);
    assert!(matches!(
        blob.image,
        Some(RepositoryImageSide::Ready {
            mime: ImageMime::Svg,
            ..
        })
    ));
    assert_eq!(repository.git(&["status", "--porcelain"]).await, "");

    repository.git(&["mv", "shape.svg", "renamed.svg"]).await;
    let renamed = read_repository_diff(
        &git,
        request(RepositoryDiffTarget::Working {
            area: Staged,
            path: "renamed.svg".to_owned(),
            previous_path: Some("shape.svg".to_owned()),
        }),
    )
    .await
    .unwrap();
    sample("repositoryDiffSchema", &renamed);
    assert_eq!(renamed.images, images(inspect(&svg_fixture()), inspect(&svg_fixture())));
    assert_eq!(
        renamed.binary_metadata,
        Some(RepositoryDiffBinaryMetadata {
            before_bytes: Some(svg_fixture().len() as u64),
            after_bytes: Some(svg_fixture().len() as u64),
        })
    );
}

// ---------------------------------------------------------------------------------------------
// PNG: hostile and truncated input
// ---------------------------------------------------------------------------------------------

/// A small PNG with a palette, transparency and several kinds of metadata around its pixels.
fn annotated_png() -> (Vec<u8>, Vec<u8>) {
    let png = png_of_rows(2, 1, &[0, 1, 2, 3, 4, 5, 6, 7, 8]);
    let header = &png[..33];
    let pixels = &png[33..png.len() - 12];
    let end = &png[png.len() - 12..];
    let palette = png_chunk(b"PLTE", &[1, 2, 3, 4, 5, 6]);
    let transparency = png_chunk(b"tRNS", &[0, 255]);
    let annotated = [
        header,
        &png_chunk(b"iCCP", b"profile\0\0compressed"),
        &png_chunk(b"gAMA", &[0, 1, 134, 160]),
        &palette,
        &transparency,
        &png_chunk(b"tEXt", b"Comment\0hello"),
        pixels,
        &png_chunk(b"eXIf", b"II*\0"),
        &png_chunk(b"zTXt", b"k\0\0x"),
        end,
    ]
    .concat();
    let reduced = [header, &palette, &transparency, pixels, end].concat();
    (annotated, reduced)
}

#[test]
fn reduces_a_png_to_the_chunks_that_carry_pixels() {
    let (annotated, reduced) = annotated_png();
    let side = inspect(&annotated);
    assert_eq!(decoded(&side), reduced);
    assert!(matches!(
        side,
        RepositoryImageSide::Ready {
            mime: ImageMime::Png,
            width: 2,
            height: 1,
            byte_length: None,
            ..
        }
    ));
    // An image without metadata is passed on byte for byte.
    let plain = png_fixture();
    let side = inspect(&plain);
    assert_eq!(decoded(&side), plain);
    assert!(matches!(
        side,
        RepositoryImageSide::Ready {
            width: 160,
            height: 120,
            ..
        }
    ));
    // The path plays no part for a format with a signature.
    assert_eq!(image_from_bytes(&plain, "image.tga"), side);
}

#[test]
fn no_prefix_of_a_png_or_jpeg_is_passed_on() {
    let (annotated, _) = annotated_png();
    let jpeg = [
        vec![0xff, 0xd8],
        jpeg_segment(0xe0, b"JFIF\0"),
        jpeg_segment(0xdb, &[0; 65]),
        jpeg_segment(0xc0, &[8, 0, 10, 0, 20, 1, 1, 0x11, 0]),
        jpeg_segment(0xc4, &[0; 20]),
        jpeg_segment(0xda, &[1, 1, 0, 0, 63, 0]),
        vec![23, 0xff, 0, 17, 0xff, 0xd0, 42],
        vec![0xff, 0xd9],
    ]
    .concat();
    for bytes in [png_fixture(), annotated, jpeg] {
        assert!(inspect(&bytes).is_ready());
        for length in 0..bytes.len() {
            let side = image_from_bytes(&bytes[..length], "");
            assert!(
                matches!(side, Unavailable | Unsupported),
                "cut to {length} of {} bytes is {side:?}",
                bytes.len()
            );
        }
    }
}

#[test]
fn refuses_malformed_png_structure() {
    let png = png_fixture();
    let header = &png[..33];
    let pixels = &png[33..png.len() - 12];
    let end = &png[png.len() - 12..];
    let rebuilt = |parts: &[&[u8]]| inspect(&parts.concat());
    assert!(rebuilt(&[header, pixels, end]).is_ready());

    // The first chunk must be a 13 byte header, and there is only one.
    assert_eq!(inspect(&with_u32_be(png.clone(), 8, 12)), Unavailable);
    let mut renamed = png.clone();
    renamed[12..16].copy_from_slice(b"IDAT");
    assert_eq!(inspect(&renamed), Unavailable);
    assert_eq!(rebuilt(&[header, &header[8..], pixels, end]), Unavailable);
    assert_eq!(inspect(&png[..32]), Unavailable);
    // A chunk that claims more than there is, or nearly four gibibytes.
    assert_eq!(inspect(&with_u32_be(png.clone(), 33, u32::MAX)), Unavailable);
    assert_eq!(
        inspect(&with_u32_be(png.clone(), 33, (pixels.len() - 12 + 13) as u32)),
        Unavailable
    );
    // Without an end, with data after the end, or with an end that carries data.
    assert_eq!(rebuilt(&[header, pixels]), Unavailable);
    assert_eq!(rebuilt(&[header, pixels, end, &[0]]), Unavailable);
    assert_eq!(rebuilt(&[header, pixels, end, end]), Unavailable);
    assert_eq!(rebuilt(&[header, pixels, &png_chunk(b"IEND", &[1])]), Unavailable);
    // Dimensions of zero.
    assert_eq!(inspect(&with_u32_be(png.clone(), 16, 0)), Unavailable);
    assert_eq!(inspect(&with_u32_be(png.clone(), 20, 0)), Unavailable);
    // Each side and the product are bounded.
    assert_eq!(inspect(&with_u32_be(png.clone(), 16, 8193)), TooLarge);
    assert_eq!(inspect(&with_u32_be(png.clone(), 20, u32::MAX)), TooLarge);
    assert_eq!(
        inspect(&with_u32_be(with_u32_be(png.clone(), 16, 8192), 20, 513)),
        TooLarge
    );
    assert!(inspect(&with_u32_be(with_u32_be(png.clone(), 16, 8192), 20, 512)).is_ready());
    // Animation, and chunks a decoder must understand but this reader does not know.
    for kind in [b"acTL", b"fcTL", b"fdAT"] {
        assert_eq!(rebuilt(&[header, &png_chunk(kind, &[0; 8]), pixels, end]), Unsupported);
    }
    for kind in [b"CgBI", b"JHDR", b"IDAX", b"\0\0\0\0", b"[abc", b"1abc"] {
        assert_eq!(
            rebuilt(&[header, &png_chunk(kind, &[0; 4]), pixels, end]),
            Unsupported,
            "{kind:?}"
        );
    }
    // Nothing is left of the signature alone.
    assert_eq!(inspect(&png[..8]), Unavailable);
}

/// Where each chunk of a PNG begins and ends.
fn png_chunks(png: &[u8]) -> Vec<std::ops::Range<usize>> {
    let mut chunks = Vec::new();
    let mut offset = 8;
    while offset < png.len() {
        let length = u32::from_be_bytes(png[offset..offset + 4].try_into().unwrap()) as usize;
        chunks.push(offset..offset + 12 + length);
        offset += 12 + length;
    }
    chunks
}

#[test]
fn a_png_chunk_whose_name_differs_in_one_high_bit_is_not_that_chunk() {
    // Names are compared byte for byte, as a decoder compares them. Nothing is passed on under a
    // name this reader took for another: `C9 48 44 52` is not `IHDR`.
    let png = png_fixture();
    let mut odd = png.clone();
    odd[12] = 0xc9;
    assert_eq!(&odd[12..16], [0xc9, 0x48, 0x44, 0x52]);
    assert_eq!(inspect(&odd), Unavailable);
    // The eight bytes that begin the file are no different.
    for at in 0..8 {
        let mut odd = png.clone();
        odd[at] ^= 0x80;
        assert_eq!(inspect(&odd), Unsupported, "byte {at}");
    }
    // The pixels and the end under an odd name are chunks a decoder must know and this reader
    // does not.
    for name in [37, png.len() - 8] {
        for at in name..name + 4 {
            let mut odd = png.clone();
            odd[at] |= 0x80;
            assert_eq!(inspect(&odd), Unsupported, "byte {at}");
        }
    }

    // Every byte of every name of a file with a palette, transparency and metadata. The image
    // is refused, or it is what it would be without that chunk; the odd name is never passed on.
    let (annotated, _) = annotated_png();
    assert!(inspect(&annotated).is_ready());
    let mut dropped = 0;
    for chunk in png_chunks(&annotated) {
        let without = [&annotated[..chunk.start], &annotated[chunk.end..]].concat();
        for at in chunk.start + 4..chunk.start + 8 {
            let mut odd = annotated.clone();
            odd[at] |= 0x80;
            let name = odd[chunk.start + 4..chunk.start + 8].to_vec();
            let side = inspect(&odd);
            match &side {
                Unavailable | Unsupported => {}
                ready => {
                    assert_eq!(ready, &inspect(&without), "byte {at}");
                    assert!(!decoded(ready).windows(4).any(|window| window == name.as_slice()));
                    dropped += 1;
                }
            }
        }
    }
    // Only a name that still marks its chunk as one a decoder may skip is left out silently:
    // the last three bytes of the six ancillary chunks of the fixture.
    assert_eq!(dropped, 18);
    let transparency = png_chunks(&annotated)[4].start + 4;
    assert_eq!(&annotated[transparency..transparency + 4], b"tRNS");
    let mut odd = annotated.clone();
    odd[transparency] |= 0x80;
    assert_eq!(inspect(&odd), Unsupported);
}

// ---------------------------------------------------------------------------------------------
// JPEG: hostile and truncated input
// ---------------------------------------------------------------------------------------------

#[test]
fn refuses_malformed_jpeg_structure() {
    let start = [0xff_u8, 0xd8];
    let frame = jpeg_segment(0xc0, &[8, 0, 10, 0, 20, 1, 1, 0x11, 0]);
    let scan = jpeg_segment(0xda, &[1, 1, 0, 0, 63, 0]);
    let end = vec![0xff, 0xd9];
    let body = vec![23, 0xff, 0, 17];
    let build = |parts: &[&[u8]]| inspect(&parts.concat());
    assert!(build(&[&start, &frame, &scan, &body, &end]).is_ready());

    // No frame before the scan, no scan, no end, data after the end.
    assert_eq!(build(&[&start, &scan, &body, &end]), Unavailable);
    assert_eq!(build(&[&start, &frame, &end]), Unavailable);
    assert_eq!(build(&[&start, &frame, &scan, &body]), Unavailable);
    assert_eq!(build(&[&start, &frame, &scan, &body, &end, &[0]]), Unavailable);
    assert_eq!(build(&[&start]), Unavailable);
    assert_eq!(build(&[&start, &[0x00]]), Unavailable);
    assert_eq!(build(&[&start, &[0xff]]), Unavailable);
    assert_eq!(build(&[&start, &[0xff, 0xff, 0xff]]), Unavailable);
    assert_eq!(build(&[&start, &[0xff, 0xc0, 0]]), Unavailable);
    // Segment lengths below two or past the end.
    assert_eq!(build(&[&start, &[0xff, 0xdb, 0, 1], &end]), Unavailable);
    assert_eq!(build(&[&start, &[0xff, 0xdb, 0xff, 0xff], &end]), Unavailable);
    // A frame that is too short, not eight bits deep, or empty.
    assert_eq!(
        build(&[&start, &jpeg_segment(0xc0, &[8, 0, 10, 0]), &scan, &body, &end]),
        Unavailable
    );
    assert_eq!(
        build(&[
            &start,
            &jpeg_segment(0xc0, &[12, 0, 10, 0, 20, 1, 1, 0x11, 0]),
            &scan,
            &body,
            &end
        ]),
        Unavailable
    );
    assert_eq!(
        build(&[
            &start,
            &jpeg_segment(0xc0, &[8, 0, 0, 0, 20, 1, 1, 0x11, 0]),
            &scan,
            &body,
            &end
        ]),
        Unavailable
    );
    assert_eq!(
        build(&[
            &start,
            &jpeg_segment(0xc0, &[8, 0, 10, 0, 0, 1, 1, 0x11, 0]),
            &scan,
            &body,
            &end
        ]),
        Unavailable
    );
    // Arithmetic, lossless, hierarchical and other markers stay metadata.
    for marker in [0xc1, 0xc3, 0xc5, 0xc9, 0xcc, 0xde, 0xf0, 0x01, 0xd0, 0xd8] {
        assert_eq!(
            build(&[&start, &jpeg_segment(marker, &[8, 0, 10, 0, 20, 1, 1, 0x11, 0]), &end]),
            Unsupported,
            "marker {marker:#x}"
        );
    }
    // Each side and the product are bounded.
    let sized = |height: u16, width: u16| {
        let [height_high, height_low] = height.to_be_bytes();
        let [width_high, width_low] = width.to_be_bytes();
        let frame = jpeg_segment(
            0xc0,
            &[8, height_high, height_low, width_high, width_low, 1, 1, 0x11, 0],
        );
        build(&[&start, &frame, &scan, &body, &end])
    };
    assert!(sized(512, 8192).is_ready());
    assert_eq!(sized(513, 8192), TooLarge);
    assert_eq!(sized(1, 8193), TooLarge);
    assert_eq!(sized(65_535, 65_535), TooLarge);
}

#[test]
fn a_jpeg_marker_that_differs_in_one_high_bit_is_not_that_marker() {
    let parts = [
        vec![0xff, 0xd8],
        jpeg_segment(0xdb, &[0; 65]),
        jpeg_segment(0xc0, &[8, 0, 10, 0, 20, 1, 1, 0x11, 0]),
        jpeg_segment(0xc4, &[0; 20]),
        jpeg_segment(0xda, &[1, 1, 0, 0, 63, 0]),
        vec![23, 42, 17],
        vec![0xff, 0xd9],
    ];
    let jpeg = parts.concat();
    assert!(inspect(&jpeg).is_ready());
    // Both bytes of the signature and of every marker.
    let mut start = 0;
    for part in &parts {
        if part.first() == Some(&0xff) {
            for at in [start, start + 1] {
                let mut odd = jpeg.clone();
                odd[at] &= 0x7f;
                let side = inspect(&odd);
                assert!(matches!(side, Unavailable | Unsupported), "byte {at} gives {side:?}");
            }
        }
        start += part.len();
    }
    // `7F D8` and `FF 58` do not begin a JPEG.
    assert_eq!(inspect(&[&[0x7f, 0xd8][..], &jpeg[2..]].concat()), Unsupported);
    assert_eq!(inspect(&[&[0xff, 0x58][..], &jpeg[2..]].concat()), Unsupported);
}

#[test]
fn drops_jpeg_comments_and_application_segments_and_keeps_fill_bytes_and_restart_markers() {
    let start = [0xff_u8, 0xd8];
    let frame = jpeg_segment(0xc0, &[8, 0, 10, 0, 20, 1, 1, 0x11, 0]);
    let tables = jpeg_segment(0xdb, &[0; 5]);
    let interval = jpeg_segment(0xdd, &[0, 4]);
    let scan = jpeg_segment(0xda, &[1, 1, 0, 0, 63, 0]);
    let body = vec![1, 0xff, 0xd3, 2, 0xff, 0, 3];
    let end = vec![0xff, 0xd9];
    // Fill bytes before a marker belong to the segment that follows them.
    let padded_tables = [&[0xff_u8, 0xff][..], &tables].concat();
    let tagged = [
        &start[..],
        &jpeg_segment(0xe0, b"JFIF\0"),
        &jpeg_segment(0xef, b"vendor"),
        &jpeg_segment(0xfe, b"a comment"),
        &padded_tables,
        &frame,
        &interval,
        &scan,
        &body,
        &jpeg_segment(0xe2, b"ICC_PROFILE\0"),
        &end,
    ]
    .concat();
    let clean = [&start[..], &padded_tables, &frame, &interval, &scan, &body, &end].concat();
    assert_eq!(decoded(&inspect(&tagged)), clean);
}

// ---------------------------------------------------------------------------------------------
// The contract type
// ---------------------------------------------------------------------------------------------

#[test]
fn writes_and_reads_an_image_side_as_the_contract_describes_it() {
    for (side, name) in [
        (Missing, "missing"),
        (Unsupported, "unsupported"),
        (TooLarge, "too-large"),
        (Unavailable, "unavailable"),
    ] {
        let document = sample("repositoryImageSideSchema", &side);
        assert_eq!(document, json!({ "state": name }));
        assert_eq!(serde_json::from_value::<RepositoryImageSide>(document).unwrap(), side);
    }
    let ready = RepositoryImageSide::Ready {
        mime: ImageMime::Webp,
        width: 2,
        height: 3,
        base64: "AAAA".to_owned(),
        byte_length: None,
    };
    let document = sample("repositoryImageSideSchema", &ready);
    assert_eq!(
        document,
        json!({ "state": "ready", "mime": "image/webp", "width": 2, "height": 3, "base64": "AAAA" })
    );
    assert_eq!(
        serde_json::to_string(&ready).unwrap(),
        r#"{"state":"ready","mime":"image/webp","width":2,"height":3,"base64":"AAAA"}"#
    );
    assert_eq!(serde_json::from_value::<RepositoryImageSide>(document).unwrap(), ready);
    let measured = RepositoryImageSide::Ready {
        mime: ImageMime::Svg,
        width: 8192,
        height: 512,
        base64: "AA==".to_owned(),
        byte_length: Some(4 * 1024 * 1024),
    };
    let document = sample("repositoryImageSideSchema", &measured);
    assert_eq!(document["byteLength"], json!(4_194_304));
    assert_eq!(document["mime"], json!("image/svg+xml"));
    assert_eq!(
        serde_json::from_value::<RepositoryImageSide>(document).unwrap(),
        measured
    );
    for (mime, name) in [
        (ImageMime::Png, "image/png"),
        (ImageMime::Jpeg, "image/jpeg"),
        (ImageMime::Gif, "image/gif"),
        (ImageMime::Webp, "image/webp"),
        (ImageMime::Bmp, "image/bmp"),
        (ImageMime::Svg, "image/svg+xml"),
    ] {
        assert_eq!(serde_json::to_value(mime).unwrap(), json!(name));
    }
    sample(
        "repositoryDiffSchema",
        &json!({
            "repositoryId": repository_id(),
            "target": { "kind": "amend", "path": "a.png", "previousPath": null },
            "state": "binary",
            "content": "",
            "byteLength": 0,
            "message": null,
            "snapshot": null,
            "images": RepositoryDiffImages { before: ready, after: measured },
        }),
    );
}

#[test]
fn refuses_an_image_side_the_contract_refuses() {
    let ready = json!({ "state": "ready", "mime": "image/png", "width": 2, "height": 3, "base64": "AAAA" });
    let altered = |key: &str, value: serde_json::Value| {
        let mut document = ready.clone();
        document[key] = value;
        serde_json::from_value::<RepositoryImageSide>(document).is_ok()
    };
    assert!(serde_json::from_value::<RepositoryImageSide>(ready.clone()).is_ok());
    for mime in ["text/html", "image/tga", "image/x-icon", "IMAGE/PNG", ""] {
        assert!(!altered("mime", json!(mime)), "{mime}");
    }
    for size in [json!(0), json!(-1), json!(8193), json!(1.5), json!("2"), json!(null)] {
        assert!(!altered("width", size.clone()), "width {size}");
        assert!(!altered("height", size.clone()), "height {size}");
    }
    for content in [
        "",
        "=",
        "A===",
        "AA=A",
        "a b",
        "file:///etc/passwd",
        "AAAA\n",
        "data:image/png;base64,AAAA",
    ] {
        assert!(!altered("base64", json!(content)), "{content:?}");
    }
    for content in ["A", "AA==", "AAA=", "+/09azAZ"] {
        assert!(altered("base64", json!(content)), "{content:?}");
    }
    assert!(!altered("base64", json!("A".repeat(5_592_409))));
    assert!(altered("base64", json!("A".repeat(5_592_408))));
    assert!(altered("byteLength", json!(0)));
    assert!(altered("byteLength", json!(4_194_304)));
    for length in [json!(4_194_305), json!(-1), json!(0.5), json!(null), json!("1")] {
        assert!(!altered("byteLength", length.clone()), "byteLength {length}");
    }
    assert!(!altered("state", json!("loading")));
    assert!(!altered("url", json!("file:///secret")));
    for missing in ["state", "mime", "width", "height", "base64"] {
        let mut document = ready.clone();
        document.as_object_mut().unwrap().remove(missing);
        assert!(
            serde_json::from_value::<RepositoryImageSide>(document).is_err(),
            "without {missing}"
        );
    }
    // 4,194,304 pixels are the most.
    let sized = |width: u32, height: u32| {
        let mut document = ready.clone();
        document["width"] = json!(width);
        document["height"] = json!(height);
        serde_json::from_value::<RepositoryImageSide>(document).is_ok()
    };
    assert!(sized(8192, 512) && sized(2048, 2048) && sized(1, 8192));
    assert!(!sized(8192, 513) && !sized(2049, 2048) && !sized(8192, 8192));
    // Only a ready image carries anything.
    for state in ["missing", "unsupported", "too-large", "unavailable"] {
        assert!(serde_json::from_value::<RepositoryImageSide>(json!({ "state": state })).is_ok());
        for (key, value) in [
            ("mime", json!("image/png")),
            ("width", json!(1)),
            ("base64", json!("AAAA")),
            ("byteLength", json!(1)),
            ("extra", json!(true)),
        ] {
            let mut document = json!({ "state": state });
            document[key] = value;
            assert!(
                serde_json::from_value::<RepositoryImageSide>(document).is_err(),
                "{state} with {key}"
            );
        }
    }
    assert!(serde_json::from_value::<RepositoryDiffImages>(json!({ "before": { "state": "missing" } })).is_err());
    assert!(serde_json::from_value::<RepositoryDiffImages>(
        json!({ "before": { "state": "missing" }, "after": { "state": "missing" }, "third": 1 })
    )
    .is_err());
}

#[test]
fn recognises_the_extensions_of_the_formats_it_reads() {
    for path in [
        "a.png",
        "a.PNG",
        "a.jpg",
        "a.jpeg",
        "a.JpEg",
        "a.gif",
        "a.webp",
        "a.bmp",
        "a.tga",
        "a.svg",
        ".svg",
        "folder.d/b c.Svg",
        "a.txt.png",
        "line\nbreak.png",
        // Case is folded as the `u` flag of the original pattern folds it.
        "a.\u{17f}vg",
    ] {
        assert!(has_image_extension(path), "{path}");
    }
    for path in [
        "", "png", "a.png ", "a.png\n", "a.pngx", "a.jpe", "a.jpgg", "a.tiff", "a.ico", "a.svgz", "a.png/b", "a_png",
        "a.avif",
    ] {
        assert!(!has_image_extension(path), "{path:?}");
    }
}

// ---------------------------------------------------------------------------------------------
// Which blobs a patch compares
// ---------------------------------------------------------------------------------------------

async fn blob_ids(runner: &Scripted, target: RepositoryDiffTarget, content: &str) -> Option<DiffBlobIds> {
    read_diff_blob_ids(runner, &input("/unused", target), content)
        .await
        .unwrap()
}

fn ids(before: &str, after: &str) -> Option<DiffBlobIds> {
    Some(DiffBlobIds {
        before: before.to_owned(),
        after: after.to_owned(),
    })
}

#[tokio::test]
async fn takes_the_blob_ids_from_the_index_line_of_a_single_patch() {
    let silent = Scripted::new(|_| Err(Error::internal("Git must not be asked.")));
    let target = || working(Staged, "image.png");
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    assert_eq!(blob_ids(&silent, target(), &patch(&a, &b)).await, ids(&a, &b));
    // Abbreviated and SHA-256 IDs are returned as they are written; the mode is not part of them.
    let long = "c".repeat(64);
    let content = format!("diff --git a/x b/x\nnew file mode 100644\nindex 0000000..{long}\n--- /dev/null\n");
    assert_eq!(blob_ids(&silent, target(), &content).await, ids("0000000", &long));
    // Line endings of every kind end a header line.
    for terminator in ["\r\n", "\r", "\u{2028}", "\u{2029}"] {
        let content = format!("diff --git a/x b/x{terminator}index {a}..{b} 100644{terminator}");
        assert_eq!(
            blob_ids(&silent, target(), &content).await,
            ids(&a, &b),
            "{terminator:?}"
        );
    }
    // No patch, two patches, two index lines, or an index line that is not at the start of a line.
    for content in [
        String::new(),
        format!("index {a}..{b}\n"),
        format!("{}{}", patch(&a, &b), patch(&a, &b)),
        format!("{}index {b}..{a}\n", patch(&a, &b)),
        format!("diff --git a/x b/x\n index {a}..{b}\n"),
        format!("diff --git a/x b/x\nindex {a}...{b}\n"),
        format!("diff --git a/x b/x\nindex ..{b}\n"),
        format!("diff --git a/x b/x\nindex {a}..\n"),
        format!("diff --git a/x b/x\nindex {}..{b}\n", "A".repeat(40)),
        "diff --git a/x b/x\nsimilarity index 100%\n".to_owned(),
    ] {
        assert_eq!(blob_ids(&silent, target(), &content).await, None, "{content:?}");
    }
    assert!(silent.commands().is_empty());
}

#[tokio::test]
async fn resolves_the_blob_of_a_rename_without_changes_from_the_new_path() {
    let blob = "d".repeat(40);
    let rename_only = "diff --git a/old.png b/new.png\nsimilarity index 100%\nrename from old.png\nrename to new.png\n";
    let renamed = |commit: Option<&str>| {
        let (path, previous_path) = ("new.png".to_owned(), Some("old.png".to_owned()));
        match commit {
            Some(commit_id) => RepositoryDiffTarget::Commit {
                commit_id: commit_id.to_owned(),
                path,
                previous_path,
            },
            None => RepositoryDiffTarget::Working {
                area: Staged,
                path,
                previous_path,
            },
        }
    };
    let answer = {
        let blob = blob.clone();
        move |_: &[String]| succeeded(format!("{blob}\n"))
    };

    let runner = Scripted::new(answer.clone());
    assert_eq!(blob_ids(&runner, renamed(None), rename_only).await, ids(&blob, &blob));
    let commit = "e".repeat(40);
    assert_eq!(
        blob_ids(&runner, renamed(Some(&commit)), rename_only).await,
        ids(&blob, &blob)
    );
    let amended = RepositoryDiffTarget::Amend {
        path: "new.png".to_owned(),
        previous_path: Some("old.png".to_owned()),
    };
    assert_eq!(blob_ids(&runner, amended, rename_only).await, ids(&blob, &blob));
    {
        let calls = runner.calls.lock().unwrap();
        let objects: Vec<&[String]> = calls.iter().map(|(args, _)| args.as_slice()).collect();
        assert_eq!(
            objects,
            [
                ["rev-parse", "--verify", "--end-of-options", ":new.png"].map(String::from),
                [
                    "rev-parse",
                    "--verify",
                    "--end-of-options",
                    &format!("{commit}:new.png")
                ]
                .map(String::from),
                ["rev-parse", "--verify", "--end-of-options", ":new.png"].map(String::from),
            ]
        );
        for (_, options) in calls.iter() {
            assert_eq!(options.cwd, PathBuf::from("/unused"));
            assert_eq!(options.timeout_ms, Some(10_000));
            assert_eq!(options.max_output_bytes, Some(1_024));
            assert_eq!(options.env, vec![("GIT_NO_LAZY_FETCH".to_owned(), "1".into())]);
            assert!(options.stdin.is_none());
        }
    }

    // Without a previous path, with a similarity below 100%, or with other text on that line,
    // the patch names no pair.
    let silent = Scripted::new(|_| Err(Error::internal("Git must not be asked.")));
    assert_eq!(blob_ids(&silent, working(Staged, "new.png"), rename_only).await, None);
    let empty_previous = RepositoryDiffTarget::Working {
        area: Staged,
        path: "new.png".to_owned(),
        previous_path: Some(String::new()),
    };
    assert_eq!(blob_ids(&silent, empty_previous, rename_only).await, None);
    for line in [
        "similarity index 99%",
        "similarity index 100% ",
        " similarity index 100%",
    ] {
        let content = format!("diff --git a/old.png b/new.png\n{line}\n");
        assert_eq!(blob_ids(&silent, renamed(None), &content).await, None, "{line:?}");
    }
    assert!(silent.commands().is_empty());

    // What Git answers must be one full object ID.
    for output in ["", "HEAD\n", "abc123\n", &format!("{blob} {blob}\n"), &"D".repeat(40)] {
        let output = output.to_owned();
        let runner = Scripted::new(move |_| succeeded(output.clone()));
        assert_eq!(blob_ids(&runner, renamed(None), rename_only).await, None);
    }
    let padded = format!("\u{feff} {blob}\r\n\n");
    let runner = Scripted::new(move |_| succeeded(padded.clone()));
    assert_eq!(blob_ids(&runner, renamed(None), rename_only).await, ids(&blob, &blob));
    // A path Git does not have is no pair; any other failure is passed on.
    let runner = Scripted::new(|_| Err(failed(128)));
    assert_eq!(blob_ids(&runner, renamed(None), rename_only).await, None);
    for (error, check) in [
        (GitError::Cancelled, Error::is_cancelled as fn(&Error) -> bool),
        (GitError::Timeout, Error::is_timeout),
        (GitError::OutputLimit(OutputStream::Stdout), Error::is_output_limit),
    ] {
        let runner = Scripted::new(move |_| Err(error.clone().into()));
        let failure = read_diff_blob_ids(&runner, &input("/unused", renamed(None)), rename_only)
            .await
            .unwrap_err();
        assert!(check(&failure), "{failure:?}");
    }
}

#[tokio::test]
async fn passes_the_cancellation_token_to_every_image_command() {
    let token = CancellationToken::new();
    let blob = "d".repeat(40);
    let answer = {
        let blob = blob.clone();
        move |args: &[String]| match args.first().map(String::as_str) {
            Some("rev-parse") => succeeded(format!("{blob}\n")),
            _ => succeeded(png_fixture()),
        }
    };
    let runner = Scripted::new(answer);
    let target = RepositoryDiffTarget::Commit {
        commit_id: "e".repeat(40),
        path: "new.png".to_owned(),
        previous_path: Some("old.png".to_owned()),
    };
    let request = input("/unused", target).cancel(Some(token.clone()));
    let read = read_diff_images(
        &runner,
        &request,
        "diff --git a/old.png b/new.png\nsimilarity index 100%\n",
    )
    .await
    .unwrap();
    assert_eq!(read, images(inspect(&png_fixture()), inspect(&png_fixture())).unwrap());
    {
        // The blob is identified once and, being on both sides, read once.
        let calls = runner.calls.lock().unwrap();
        let commands: Vec<&str> = calls.iter().map(|(args, _)| args[0].as_str()).collect();
        assert_eq!(commands, ["rev-parse", "cat-file"]);
        for (_, options) in calls.iter() {
            assert!(options.cancel.is_some());
        }
    }

    // A read that ends after the request was cancelled is not handed out.
    token.cancel();
    let error = read_diff_images(&runner, &request, &patch(&blob, &blob))
        .await
        .unwrap_err();
    assert!(error.is_cancelled());
}

// ---------------------------------------------------------------------------------------------
// Blobs
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn reads_a_blob_image_locally_within_the_byte_limit() {
    let (a, b) = ("a".repeat(40), "b".repeat(64));
    let old = png_fixture();
    let new = bmp_fixture();
    let answer = {
        let (a, old, new) = (a.clone(), old.clone(), new.clone());
        move |args: &[String]| succeeded(if args[2] == a { old.clone() } else { new.clone() })
    };
    let runner = Scripted::new(answer);
    let request = input("/unused", commit_target(&"c".repeat(40), "image.png"));
    let read = read_diff_images(&runner, &request, &patch(&a, &b)).await.unwrap();
    assert_eq!(read, images(inspect(&old), inspect(&new)).unwrap());
    let calls = runner.calls.lock().unwrap();
    assert_eq!(
        calls.iter().map(|(args, _)| args.clone()).collect::<Vec<_>>(),
        [["cat-file", "blob", &a], ["cat-file", "blob", &b]].map(|args| args.map(String::from).to_vec())
    );
    for (_, options) in calls.iter() {
        assert_eq!(options.timeout_ms, Some(10_000));
        assert_eq!(options.max_output_bytes, Some(IMAGE_BYTE_LIMIT));
        assert_eq!(options.env, vec![("GIT_NO_LAZY_FETCH".to_owned(), "1".into())]);
        assert!(options.cancel.is_none());
    }
}

#[tokio::test]
async fn answers_for_a_blob_that_is_absent_unnamed_oversized_or_unreadable_without_failing() {
    let a = "a".repeat(40);
    let silent = Scripted::new(|_| Err(Error::internal("Git must not be asked.")));
    let request = input("/unused", commit_target(&"c".repeat(40), "image.png"));
    // IDs of zeros are a side that does not exist; an abbreviated ID is not looked up.
    let read = read_diff_images(&silent, &request, &patch(&zeros(), &"0".repeat(64)))
        .await
        .unwrap();
    assert_eq!(read, images(Missing, Missing).unwrap());
    let read = read_diff_images(&silent, &request, &patch("abc1234", "0"))
        .await
        .unwrap();
    assert_eq!(read, images(Unavailable, Missing).unwrap());
    assert!(silent.commands().is_empty());

    let oversized = Scripted::new(|_| Err(GitError::OutputLimit(OutputStream::Stdout).into()));
    let read = read_diff_images(&oversized, &request, &patch(&a, &zeros()))
        .await
        .unwrap();
    assert_eq!(read, images(TooLarge, Missing).unwrap());
    // A blob that is not in the object database, as in a partial clone.
    let absent = Scripted::new(|_| Err(failed(128)));
    let read = read_diff_images(&absent, &request, &patch(&zeros(), &a)).await.unwrap();
    assert_eq!(read, images(Missing, Unavailable).unwrap());
    let timed_out = Scripted::new(|_| Err(GitError::Timeout.into()));
    assert!(read_diff_images(&timed_out, &request, &patch(&a, &a))
        .await
        .unwrap_err()
        .is_timeout());
    // A staged change takes its second image from the index, never from the file.
    let staged = input("/unused", working(Staged, "image.png"));
    let index = Scripted::new(|_| succeeded(gif_fixture()));
    let read = read_diff_images(&index, &staged, &patch(&zeros(), &a)).await.unwrap();
    assert_eq!(read, images(Missing, inspect(&gif_fixture())).unwrap());
    assert_eq!(index.commands(), [["cat-file", "blob", &a].map(String::from).to_vec()]);
}

#[tokio::test]
async fn selects_the_tga_reader_by_the_path_of_the_target() {
    let a = "a".repeat(40);
    let runner = Scripted::new(|_| succeeded(tga_fixture(true)));
    let read = |path: &'static str| {
        let request = input("/unused", commit_target(&"c".repeat(40), path));
        let patch = patch(&zeros(), &a);
        let runner = &runner;
        async move { read_diff_images(runner, &request, &patch).await.unwrap().after }
    };
    assert_eq!(
        read("texture.TGA").await,
        image_from_bytes(&tga_fixture(false), "a.tga")
    );
    assert!(read("texture.TGA").await.is_ready());
    assert_eq!(read("texture.png").await, Unsupported);
}

// ---------------------------------------------------------------------------------------------
// Working-tree files
// ---------------------------------------------------------------------------------------------

async fn working_side(repository: &TempRepo, path: &str) -> RepositoryImageSide {
    let request = input(&repository.path, working(Untracked, path));
    read_diff_images(&*repository.runner, &request, &patch(&zeros(), &zeros()))
        .await
        .unwrap()
        .after
}

#[tokio::test]
async fn reads_the_working_tree_file_of_an_unstaged_untracked_or_ignored_change() {
    let repository = TempRepo::init().await;
    repository.write("nested/deep/image.png", png_fixture());
    repository.write("empty.png", []);
    repository.write("exact.png", vec![0_u8; IMAGE_BYTE_LIMIT]);
    let silent = Scripted::new(|_| Err(Error::internal("Git must not be asked.")));
    for area in [Unstaged, Untracked, Ignored] {
        let request = input(&repository.path, working(area, "nested/deep/image.png"));
        let read = read_diff_images(&silent, &request, &patch(&zeros(), &"a".repeat(40)))
            .await
            .unwrap();
        assert_eq!(read, images(Missing, inspect(&png_fixture())).unwrap(), "{area:?}");
    }
    assert!(silent.commands().is_empty());
    assert_eq!(working_side(&repository, "absent.png").await, Missing);
    assert_eq!(working_side(&repository, "absent/image.png").await, Missing);
    assert_eq!(working_side(&repository, "empty.png").await, Unsupported);
    assert_eq!(working_side(&repository, "exact.png").await, Unsupported);
    assert_eq!(working_side(&repository, "nested").await, Unsupported);
    // Nothing is below a file.
    assert_eq!(working_side(&repository, "empty.png/image.png").await, Missing);
}

#[tokio::test]
async fn does_not_leave_the_working_tree_through_the_path_of_a_target() {
    let repository = TempRepo::init().await;
    std::fs::write(repository.sibling("outside.png"), png_fixture()).unwrap();
    repository.write("inside.png", png_fixture());
    // The contract refuses such a path; the reader does not rely on that.
    assert_eq!(working_side(&repository, "../outside.png").await, Unavailable);
    assert_eq!(working_side(&repository, "nested/../../outside.png").await, Unavailable);
    let absolute = repository.sibling("outside.png");
    assert_eq!(working_side(&repository, absolute.to_str().unwrap()).await, Unavailable);
    assert!(working_side(&repository, "nested/../inside.png").await.is_ready());
}

#[cfg(unix)]
#[tokio::test]
async fn refuses_links_and_entries_that_are_not_regular_files() {
    use std::os::unix::fs::symlink;
    let repository = TempRepo::init().await;
    repository.write("real/image.png", png_fixture());
    // A link that stays inside the working tree: the entry is still not a regular file.
    symlink("real/image.png", repository.path.join("link.png")).unwrap();
    assert_eq!(working_side(&repository, "link.png").await, Unsupported);
    // A linked directory inside the working tree leads to a regular file.
    symlink("real", repository.path.join("alias")).unwrap();
    assert!(working_side(&repository, "alias/image.png").await.is_ready());
    // A link to nothing, and a link to itself.
    symlink("nowhere.png", repository.path.join("dangling.png")).unwrap();
    assert_eq!(working_side(&repository, "dangling.png").await, Missing);
    symlink("loop.png", repository.path.join("loop.png")).unwrap();
    assert_eq!(working_side(&repository, "loop.png").await, Unavailable);
    // A named pipe would block a reader that opened it.
    let pipe = repository.path.join("pipe.png");
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &pipe,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .unwrap();
    assert_eq!(working_side(&repository, "pipe.png").await, Unsupported);
    // A file that cannot be opened.
    use std::os::unix::fs::PermissionsExt;
    let secret = repository.write("secret.png", png_fixture());
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::File::open(&secret).is_err() {
        assert_eq!(working_side(&repository, "secret.png").await, Unavailable);
    }
}

#[tokio::test]
async fn stops_reading_a_working_tree_file_when_cancelled() {
    let repository = TempRepo::init().await;
    repository.write("image.png", png_fixture());
    let token = CancellationToken::new();
    token.cancel();
    let request = input(&repository.path, working(Untracked, "image.png")).cancel(Some(token));
    let error = read_diff_images(&*repository.runner, &request, &patch(&zeros(), &zeros()))
        .await
        .unwrap_err();
    assert!(error.is_cancelled());
}

// ---------------------------------------------------------------------------------------------
// Git LFS pointers
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn resolves_a_pointer_in_the_working_tree_from_the_local_cache() {
    let repository = TempRepo::init().await;
    let payload = png_fixture();
    let cached = cache(&repository, &payload);
    repository.write("image.png", lfs_pointer(&payload));
    assert_eq!(
        working_side(&repository, "image.png").await,
        with_byte_length(inspect(&payload), payload.len())
    );

    // The cached object must be exactly what the pointer names.
    let mut altered = payload.clone();
    *altered.last_mut().unwrap() ^= 1;
    std::fs::write(&cached, &altered).unwrap();
    assert_eq!(working_side(&repository, "image.png").await, Unavailable);
    std::fs::write(&cached, &payload[..payload.len() - 1]).unwrap();
    assert_eq!(working_side(&repository, "image.png").await, Unavailable);
    std::fs::write(&cached, [&payload[..], &[0]].concat()).unwrap();
    assert_eq!(working_side(&repository, "image.png").await, Unavailable);
    std::fs::remove_file(&cached).unwrap();
    assert_eq!(working_side(&repository, "image.png").await, Unavailable);

    // A payload that is not an image keeps its own answer and no size.
    let text = b"plain text payload".to_vec();
    cache(&repository, &text);
    repository.write("image.png", lfs_pointer(&text));
    assert_eq!(working_side(&repository, "image.png").await, Unsupported);
    // A TGA payload is read under the path of the pointer file.
    let tga = tga_fixture(false);
    cache(&repository, &tga);
    repository.write("texture.tga", lfs_pointer(&tga));
    assert_eq!(
        working_side(&repository, "texture.tga").await,
        with_byte_length(image_from_bytes(&tga, "a.tga"), tga.len())
    );
}

#[tokio::test]
async fn bounds_the_payload_a_pointer_may_name() {
    let repository = TempRepo::init().await;
    let pointer = |size: u64| {
        format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {size}\n",
            "ab".repeat(32)
        )
    };
    let silent = Scripted::new(|_| Err(Error::internal("Git must not be asked.")));
    let side = |content: String| {
        repository.write("image.png", content);
        let request = input(&repository.path, working(Untracked, "image.png"));
        let silent = &silent;
        async move {
            read_diff_images(silent, &request, &patch(&zeros(), &zeros()))
                .await
                .map(|images| images.after)
        }
    };
    // Larger than an image may be: refused before the cache is looked at.
    assert_eq!(side(pointer(IMAGE_BYTE_LIMIT as u64 + 1)).await.unwrap(), TooLarge);
    assert_eq!(side(pointer(1_000_000_000_000)).await.unwrap(), TooLarge);
    assert!(silent.commands().is_empty());
    // Within the limit the cache is located through Git. A lookup that fails leaves the side
    // without an image and does not fail the read.
    assert_eq!(side(pointer(IMAGE_BYTE_LIMIT as u64)).await.unwrap(), Unavailable);
    assert_eq!(silent.commands().len(), 1);
    // More than 1,024 bytes are never a pointer.
    let padded = format!("{}x-padding {}\n", pointer(10), "p".repeat(1_024));
    assert_eq!(side(padded).await.unwrap(), Unsupported);
    assert_eq!(silent.commands().len(), 1);
}

#[tokio::test]
async fn reports_an_uncached_payload_as_unavailable() {
    let repository = TempRepo::init().await;
    repository.write("image.png", lfs_pointer(&png_fixture()));
    assert_eq!(working_side(&repository, "image.png").await, Unavailable);
    repository.git(&["add", "image.png"]).await;
    repository.git(&["commit", "-qm", "pointer"]).await;
    let head = repository.head().await;
    let read = diff(&repository, commit_target(&head, "image.png")).await;
    assert_eq!(read.images, images(Missing, Unavailable));
}

/// A commit diff whose two blobs are LFS pointers, with a lookup of the cache that ends as
/// `lookup` says. The blobs themselves are read without trouble.
async fn images_with_lookup(
    lookup: impl Fn() -> Result<CommandResult> + Send + Sync + 'static,
    token: Option<CancellationToken>,
) -> (Result<RepositoryDiffImages>, Vec<Vec<String>>) {
    let pointer = lfs_pointer(&png_fixture());
    let runner = Scripted::new(move |args: &[String]| match args.first().map(String::as_str) {
        Some("cat-file") => succeeded(pointer.clone()),
        _ => lookup(),
    });
    let request = input("/unused", commit_target(&"c".repeat(40), "image.png")).cancel(token);
    let read = read_diff_images(&runner, &request, &patch(&"a".repeat(40), &"b".repeat(40))).await;
    (read, runner.commands())
}

#[tokio::test]
async fn leaves_a_side_unavailable_when_its_payload_cannot_be_looked_up() {
    // Whatever goes wrong while the cache is located, the other side and the diff are still read.
    let failures: [fn() -> Error; 4] = [
        || GitError::Timeout.into(),
        || GitError::OutputLimit(OutputStream::Stdout).into(),
        || Error::internal("The lookup broke."),
        || std::io::Error::other("The lookup could not start.").into(),
    ];
    for failure in failures {
        let (read, commands) = images_with_lookup(move || Err(failure()), None).await;
        assert_eq!(read.unwrap(), images(Unavailable, Unavailable).unwrap());
        // Both blobs were read, and the cache was looked for on behalf of each.
        let blobs = commands.iter().filter(|args| args[0] == "cat-file").count();
        assert_eq!(blobs, 2);
        assert!(commands.len() > blobs);
    }
    // Git refusing the lookup, as outside a repository, is no different.
    let (read, _) = images_with_lookup(|| Err(failed(128)), None).await;
    assert_eq!(read.unwrap(), images(Unavailable, Unavailable).unwrap());
}

#[tokio::test]
async fn passes_on_a_cancelled_payload_lookup() {
    let (read, commands) = images_with_lookup(|| Err(GitError::Cancelled.into()), None).await;
    assert!(read.unwrap_err().is_cancelled());
    // Nothing was started for the second image.
    assert_eq!(commands.iter().filter(|args| args[0] == "cat-file").count(), 1);

    // A lookup that fails for another reason after the request was cancelled ends the read too.
    let token = CancellationToken::new();
    token.cancel();
    let (read, commands) = images_with_lookup(|| Err(GitError::Timeout.into()), Some(token)).await;
    assert!(read.unwrap_err().is_cancelled());
    assert_eq!(commands.iter().filter(|args| args[0] == "cat-file").count(), 1);
}

#[tokio::test]
async fn does_not_look_a_payload_up_for_a_read_that_was_cancelled() {
    // The owner cancels while the blob, a pointer, is being read. The lookup of the cache would
    // run Git without the token, so it is not started at all.
    let token = CancellationToken::new();
    let pointer = lfs_pointer(&png_fixture());
    let runner = {
        let token = token.clone();
        Scripted::new(move |args: &[String]| match args.first().map(String::as_str) {
            Some("cat-file") => {
                token.cancel();
                succeeded(pointer.clone())
            }
            _ => Err(Error::internal("Git must not be asked.")),
        })
    };
    let request = input("/unused", commit_target(&"c".repeat(40), "image.png")).cancel(Some(token));
    let error = read_diff_images(&runner, &request, &patch(&"a".repeat(40), &"b".repeat(40)))
        .await
        .unwrap_err();
    assert!(error.is_cancelled(), "{error:?}");
    assert_eq!(
        runner.commands(),
        [["cat-file", "blob", &"a".repeat(40)].map(String::from).to_vec()]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn leaves_a_side_unavailable_when_its_payload_cannot_be_opened() {
    use std::os::unix::fs::PermissionsExt;
    let repository = TempRepo::init().await;
    let old = png_fixture();
    let new = png_fixture_of(160, 120, true);
    cache(&repository, &old);
    let locked = cache(&repository, &new);
    repository.write("image.png", lfs_pointer(&old));
    repository.git(&["add", "."]).await;
    repository.git(&["commit", "-qm", "old"]).await;
    repository.write("image.png", lfs_pointer(&new));
    repository.git(&["add", "."]).await;
    repository.git(&["commit", "-qm", "new"]).await;
    let head = repository.head().await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::File::open(&locked).is_ok() {
        // Nothing is closed to this user; the case cannot be staged.
        return;
    }

    // The object is there and has the right size, but does not open. The other image, the sizes
    // and the text of the diff are read all the same.
    let read = diff(&repository, commit_target(&head, "image.png")).await;
    assert_eq!(
        read.images,
        images(with_byte_length(inspect(&old), old.len()), Unavailable)
    );
    assert_eq!(read.state, crate::repositories::diff::RepositoryDiffState::Text);
    assert!(read.content.contains("oid sha256:"));
    repository.write("image.png", lfs_pointer(&new));
    assert_eq!(working_side(&repository, "image.png").await, Unavailable);
}
