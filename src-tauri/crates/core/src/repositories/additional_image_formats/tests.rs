use base64::Engine;

use super::*;
use crate::repositories::image_diff::fixtures::{
    bmp_fixture, decode_png, gif_fixture, riff, riff_chunk, svg_fixture, tga_fixture,
};
use crate::repositories::image_diff::image_from_bytes;
use crate::testing::contract::sample;

const READY: &str = "ready";

fn state(side: &RepositoryImageSide) -> &'static str {
    match side {
        RepositoryImageSide::Ready { .. } => READY,
        RepositoryImageSide::Missing => "missing",
        RepositoryImageSide::Unsupported => "unsupported",
        RepositoryImageSide::TooLarge => "too-large",
        RepositoryImageSide::Unavailable => "unavailable",
    }
}

/// The media type, dimensions and decoded bytes of an image that is ready.
fn ready_image(side: &RepositoryImageSide) -> (ImageMime, u32, u32, Vec<u8>) {
    sample("repositoryImageSideSchema", side);
    match side {
        RepositoryImageSide::Ready {
            mime,
            width,
            height,
            base64,
            byte_length: None,
        } => (
            *mime,
            *width,
            *height,
            base64::engine::general_purpose::STANDARD.decode(base64).unwrap(),
        ),
        other => panic!("expected a ready image, got {other:?}"),
    }
}

fn read(bytes: &[u8]) -> RepositoryImageSide {
    image_from_bytes(bytes, "")
}

fn read_svg(text: &str) -> RepositoryImageSide {
    read(text.as_bytes())
}

fn read_tga(bytes: &[u8]) -> RepositoryImageSide {
    image_from_bytes(bytes, "sample.tga")
}

/// A deterministic stream of bytes without structure.
fn noise(length: usize) -> Vec<u8> {
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    (0..length)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 32) as u8
        })
        .collect()
}

fn with_u16_le(mut bytes: Vec<u8>, at: usize, value: u16) -> Vec<u8> {
    bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
    bytes
}

fn with_u32_le(mut bytes: Vec<u8>, at: usize, value: u32) -> Vec<u8> {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    bytes
}

fn with_i32_le(mut bytes: Vec<u8>, at: usize, value: i32) -> Vec<u8> {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    bytes
}

fn with_byte(mut bytes: Vec<u8>, at: usize, value: u8) -> Vec<u8> {
    bytes[at] = value;
    bytes
}

// ---------------------------------------------------------------------------------------------
// tests/unit/p10-images.test.ts
// ---------------------------------------------------------------------------------------------

#[test]
fn bounds_bmp_gif_tga_and_svg_and_normalizes_tga_origins_and_rle_with_identical_pixels() {
    let (mime, width, height, _) = ready_image(&read(&bmp_fixture()));
    assert_eq!((mime, width, height), (ImageMime::Bmp, 32, 24));
    let (mime, width, height, _) = ready_image(&read(&gif_fixture()));
    assert_eq!((mime, width, height), (ImageMime::Gif, 1, 1));
    let (mime, width, height, _) = ready_image(&read(&svg_fixture()));
    assert_eq!((mime, width, height), (ImageMime::Svg, 160, 120));
    assert_eq!(read_tga(&tga_fixture(false)), read_tga(&tga_fixture(true)));

    let bomb = with_i32_le(with_i32_le(bmp_fixture(), 18, 8192), 22, 8192);
    assert_eq!(read(&bomb), RepositoryImageSide::TooLarge);
    let gif = with_u16_le(gif_fixture(), 6, 65_535);
    assert_eq!(read(&gif), RepositoryImageSide::TooLarge);
    assert_eq!(read_tga(&tga_fixture(false)[..20]), RepositoryImageSide::Unavailable);
    for svg in [
        r#"<svg width="20" height="20" onload="alert(1)"/>"#,
        r#"<svg width="20" height="20"><image href="file:///private"/></svg>"#,
        r#"<svg width="20" height="20"><foreignObject/></svg>"#,
        r##"<svg width="20" height="20"><use href="#cycle" id="cycle"/></svg>"##,
    ] {
        assert_eq!(read_svg(svg), RepositoryImageSide::Unsupported, "{svg}");
    }
}

#[test]
fn strips_webp_metadata_bounds_declared_frames_and_rejects_animation_and_mismatched_frame_dimensions() {
    let pixels = riff_chunk(b"VP8L", &[0x2f, 0, 0, 0, 0]);
    let clean = riff(std::slice::from_ref(&pixels));
    assert_eq!(
        read(&riff(&[pixels.clone(), riff_chunk(b"EXIF", b"metadata")])),
        read(&clean)
    );
    let (mime, width, height, bytes) = ready_image(&read(&clean));
    assert_eq!((mime, width, height), (ImageMime::Webp, 1, 1));
    assert_eq!(bytes, clean);
    assert_eq!(
        read(&riff(&[riff_chunk(b"ANIM", &[0; 6]), pixels.clone()])),
        RepositoryImageSide::Unsupported
    );
    let mut dimensions = [0_u8; 10];
    dimensions[4] = 100;
    assert_eq!(
        read(&riff(&[riff_chunk(b"VP8X", &dimensions), pixels])),
        RepositoryImageSide::Unavailable
    );
    assert_eq!(read(&clean[..clean.len() - 1]), RepositoryImageSide::Unavailable);
}

// ---------------------------------------------------------------------------------------------
// Every format: hostile and truncated input
// ---------------------------------------------------------------------------------------------

/// A VP8X image with an alpha plane and every kind of metadata, as an encoder would write it.
fn extended_webp() -> Vec<u8> {
    // Flags: ICC, alpha, EXIF and XMP. Canvas 1 by 1.
    let header = [0x3c, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    riff(&[
        riff_chunk(b"VP8X", &header),
        riff_chunk(b"ICCP", b"profile"),
        riff_chunk(b"ALPH", &[0, 255]),
        riff_chunk(b"VP8L", &[0x2f, 0, 0, 0, 0]),
        riff_chunk(b"EXIF", b"camera"),
        riff_chunk(b"XMP ", b"<x/>"),
    ])
}

/// An animated GIF with a loop extension, a comment, and two frames with their control blocks.
fn animated_gif() -> Vec<u8> {
    let mut bytes = gif_fixture()[..19].to_vec();
    bytes.extend_from_slice(b"\x21\xff\x0bNETSCAPE2.0\x03\x01\x00\x00\x00");
    bytes.extend_from_slice(b"\x21\xfe\x05hello\x00");
    bytes.extend_from_slice(&[0x21, 0xf9, 4, 1, 10, 0, 1, 0]);
    bytes.extend_from_slice(&[0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2, 0x44, 1, 0]);
    bytes.extend_from_slice(&[0x21, 0xf9, 4, 0, 20, 0, 0, 0]);
    bytes.extend_from_slice(&[0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2, 0x4c, 1, 0]);
    bytes.push(0x3b);
    bytes
}

#[test]
fn no_prefix_of_a_binary_image_is_passed_on_or_read_past_its_end() {
    let samples: Vec<(&str, Vec<u8>)> = vec![
        ("image.gif", gif_fixture()),
        ("image.gif", animated_gif()),
        ("image.webp", extended_webp()),
        ("image.bmp", bmp_fixture()),
        ("image.tga", tga_fixture(false)),
        ("image.tga", tga_fixture(true)),
    ];
    for (path, bytes) in samples {
        let whole = image_from_bytes(&bytes, path);
        assert_eq!(state(&whole), READY, "{path}");
        for length in 0..bytes.len() {
            let side = image_from_bytes(&bytes[..length], path);
            // A GIF is complete once its first frame is; what follows is not passed on anyway.
            assert!(
                matches!(
                    side,
                    RepositoryImageSide::Unavailable | RepositoryImageSide::Unsupported
                ) || (path.ends_with(".gif") && side == whole),
                "{path} cut to {length} of {} bytes is {side:?}",
                bytes.len()
            );
        }
    }
}

#[test]
fn a_gif_is_complete_once_its_first_frame_is() {
    let gif = gif_fixture();
    let whole = read(&gif);
    assert_eq!(read(&gif[..gif.len() - 1]), whole, "the trailer is written, not copied");
    assert_eq!(read(&gif[..gif.len() - 2]), RepositoryImageSide::Unavailable);
    let animated = animated_gif();
    let first_frame_end = 19 + 19 + 9 + 8 + 15;
    assert_eq!(read(&animated[..first_frame_end]), read(&animated));
    assert_eq!(read(&animated[..first_frame_end - 1]), RepositoryImageSide::Unavailable);
}

#[test]
fn hostile_bytes_after_each_signature_never_panic() {
    let stream = noise(64 * 1024);
    let headers: [(&str, &[u8]); 7] = [
        ("image.gif", b"GIF89a"),
        ("image.gif", b"GIF87a"),
        ("image.webp", b"RIFF\x20\x00\x00\x00WEBPVP8X\x0a\x00\x00\x00"),
        ("image.webp", b"RIFF\x20\x00\x00\x00WEBPVP8L\xff\xff\xff\xff"),
        ("image.bmp", b"BM"),
        ("image.tga", b"\x00\x00\x0a"),
        ("image.svg", b"<svg "),
    ];
    for (path, header) in headers {
        for (index, window) in stream.chunks(97).enumerate() {
            let mut bytes = header.to_vec();
            bytes.extend_from_slice(window);
            // A RIFF header must state the real length to get past the first check.
            if header.starts_with(b"RIFF") {
                let length = bytes.len() as u32 - 8;
                bytes[4..8].copy_from_slice(&length.to_le_bytes());
            }
            let side = image_from_bytes(&bytes[..bytes.len() - index % 7], path);
            if let RepositoryImageSide::Ready { width, height, .. } = side {
                assert!(width <= 8192 && height <= 8192 && width * height <= 4_194_304);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// GIF
// ---------------------------------------------------------------------------------------------

#[test]
fn passes_a_single_frame_gif_through_unchanged() {
    let (mime, width, height, bytes) = ready_image(&read(&gif_fixture()));
    assert_eq!((mime, width, height), (ImageMime::Gif, 1, 1));
    assert_eq!(bytes, gif_fixture());
    // The older signature is read the same way.
    let older = with_byte(gif_fixture(), 4, b'7');
    assert_eq!(ready_image(&read(&older)).3, older);
}

#[test]
fn keeps_the_first_frame_of_a_gif_and_its_graphic_control_only() {
    let (mime, width, height, bytes) = ready_image(&read(&animated_gif()));
    assert_eq!((mime, width, height), (ImageMime::Gif, 1, 1));
    let mut expected = gif_fixture()[..19].to_vec();
    expected.extend_from_slice(&[0x21, 0xf9, 4, 1, 10, 0, 1, 0]);
    expected.extend_from_slice(&[0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2, 0x44, 1, 0]);
    expected.push(0x3b);
    assert_eq!(bytes, expected);
}

#[test]
fn keeps_a_local_colour_table_of_a_gif_frame() {
    // No global table; the frame brings its own two colours.
    let mut bytes = b"GIF89a\x02\x00\x02\x00\x00\x00\x00".to_vec();
    bytes.extend_from_slice(&[0x2c, 1, 0, 1, 0, 1, 0, 1, 0, 0x80]);
    bytes.extend_from_slice(&[255, 0, 0, 0, 0, 255]);
    bytes.extend_from_slice(&[2, 2, 0x44, 1, 0]);
    let trailing = [bytes.clone(), b"\x21\xfe\x03end\x00\x3b".to_vec()].concat();
    bytes.push(0x3b);
    let (_, width, height, output) = ready_image(&read(&trailing));
    assert_eq!((width, height), (2, 2));
    assert_eq!(output, bytes);
}

#[test]
fn refuses_malformed_gif_blocks() {
    let gif = gif_fixture();
    // The screen descriptor is cut short, or the colour table reaches past the end.
    assert_eq!(read(&gif[..13]), RepositoryImageSide::Unavailable);
    assert_eq!(
        read(&with_byte(gif.clone(), 10, 0x87)),
        RepositoryImageSide::Unavailable
    );
    // An empty logical screen is no image; only a screen over a limit is too large.
    assert_eq!(read(&with_u16_le(gif.clone(), 6, 0)), RepositoryImageSide::Unavailable);
    assert_eq!(read(&with_u16_le(gif.clone(), 8, 0)), RepositoryImageSide::Unavailable);
    assert_eq!(
        read(&with_u16_le(with_u16_le(gif.clone(), 6, 0), 8, 65_535)),
        RepositoryImageSide::Unavailable
    );
    assert_eq!(
        read(&with_u16_le(with_u16_le(gif.clone(), 6, 8192), 8, 513)),
        RepositoryImageSide::TooLarge
    );
    // A frame that is empty or leaves the logical screen.
    for (at, value) in [(24, 0), (26, 0), (24, 2), (26, 2), (20, 1), (22, 1)] {
        assert_eq!(
            read(&with_u16_le(gif.clone(), at, value)),
            RepositoryImageSide::Unavailable,
            "frame field at {at} set to {value}"
        );
    }
    // LZW code sizes outside 2 to 8, an unterminated data stream, an unknown block.
    for code_size in [0, 1, 9, 255] {
        assert_eq!(
            read(&with_byte(gif.clone(), 29, code_size)),
            RepositoryImageSide::Unavailable
        );
    }
    assert_eq!(read(&with_byte(gif.clone(), 30, 200)), RepositoryImageSide::Unavailable);
    assert_eq!(
        read(&with_byte(gif.clone(), 19, 0x3b)),
        RepositoryImageSide::Unavailable
    );
    assert_eq!(
        read(&with_byte(gif.clone(), 19, 0x00)),
        RepositoryImageSide::Unavailable
    );
    // A graphic control extension of the wrong size, and one whose block is not four bytes.
    let prefix = &gif[..19];
    let frame = &gif[19..];
    for control in [
        vec![0x21, 0xf9, 5, 0, 0, 0, 0, 0, 0],
        vec![0x21, 0xf9, 3, 0, 0, 0, 0],
        vec![0x21, 0xf9, 2, 0, 0, 2, 0, 0, 0],
        vec![0x21, 0xf9],
        vec![0x21],
    ] {
        let bytes = [prefix, &control, frame].concat();
        assert_eq!(read(&bytes), RepositoryImageSide::Unavailable, "{control:?}");
    }
}

#[test]
fn a_signature_that_differs_in_one_high_bit_is_not_that_format() {
    // A decoder compares a signature bit for bit, and so does the inspection: such a file is none
    // of the formats and is not passed on.
    let samples: [(&str, Vec<u8>, std::ops::Range<usize>); 5] = [
        ("GIF89a", gif_fixture(), 0..6),
        ("GIF87a", with_byte(gif_fixture(), 4, b'7'), 0..6),
        ("RIFF", extended_webp(), 0..4),
        ("WEBP", extended_webp(), 8..12),
        ("BM", bmp_fixture(), 0..2),
    ];
    for (signature, bytes, positions) in samples {
        assert_eq!(state(&read(&bytes)), READY, "{signature}");
        for at in positions {
            let odd = with_byte(bytes.clone(), at, bytes[at] | 0x80);
            assert_eq!(read(&odd), RepositoryImageSide::Unsupported, "{signature}, byte {at}");
            // Nor under the extension of the one format that has no signature.
            assert_eq!(
                image_from_bytes(&odd, "image.tga"),
                RepositoryImageSide::Unsupported,
                "{signature}, byte {at}"
            );
        }
    }
    assert_eq!(
        read(&[0xc7, 0x49, 0x46, 0x38, 0x39, 0x61, 1, 0, 1, 0, 0, 0, 0, 0x3b]),
        RepositoryImageSide::Unsupported
    );
}

#[test]
fn a_webp_chunk_whose_name_differs_in_one_high_bit_is_not_that_chunk() {
    // Such a chunk is one the reader does not know, like any other: it is left out, and the
    // image is what it would be without that chunk. Its odd name never reaches the decoder.
    let chunks = [
        riff_chunk(b"VP8X", &[0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        riff_chunk(b"ALPH", &[0, 255]),
        riff_chunk(b"VP8L", &[0x2f, 0, 0, 0, 0]),
    ];
    assert_eq!(state(&read(&riff(&chunks))), READY);
    for index in 0..chunks.len() {
        let mut without = chunks.to_vec();
        without.remove(index);
        let expected = read(&riff(&without));
        for at in 0..4 {
            let mut odd = chunks.to_vec();
            odd[index][at] |= 0x80;
            let name = odd[index][..4].to_vec();
            let side = read(&riff(&odd));
            assert_eq!(side, expected, "chunk {index}, byte {at}");
            if side.is_ready() {
                let output = ready_image(&side).3;
                assert!(
                    !output.windows(4).any(|window| window == name.as_slice()),
                    "chunk {index}, byte {at}"
                );
            }
        }
    }
    // Without its frame there is no image; without its header or alpha plane there still is one.
    let without = |index: usize| {
        let mut odd = chunks.to_vec();
        odd[index][0] |= 0x80;
        read(&riff(&odd))
    };
    assert_eq!(without(2), RepositoryImageSide::Unavailable);
    assert_eq!(
        ready_image(&without(0)).3,
        riff(&[chunks[1].clone(), chunks[2].clone()])
    );
    assert_eq!(
        ready_image(&without(1)).3,
        riff(&[chunks[0].clone(), chunks[2].clone()])
    );
    // A lossy frame, and a chunk that would mark an animation under its exact name only.
    for at in 0..4 {
        let mut frame = lossy_frame(4, 4);
        frame[at] |= 0x80;
        assert_eq!(read(&riff(&[frame])), RepositoryImageSide::Unavailable, "byte {at}");
        let mut animation = riff_chunk(b"ANIM", &[0; 6]);
        animation[at] |= 0x80;
        let pixels = chunks[2].clone();
        assert_eq!(
            read(&riff(&[animation, pixels.clone()])),
            read(&riff(&[pixels])),
            "byte {at}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// WebP
// ---------------------------------------------------------------------------------------------

#[test]
fn rebuilds_an_extended_webp_from_its_header_bitstream_and_alpha_plane() {
    let (mime, width, height, bytes) = ready_image(&read(&extended_webp()));
    assert_eq!((mime, width, height), (ImageMime::Webp, 1, 1));
    // Only the alpha flag of the header survives.
    let expected = riff(&[
        riff_chunk(b"VP8X", &[0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        riff_chunk(b"ALPH", &[0, 255]),
        riff_chunk(b"VP8L", &[0x2f, 0, 0, 0, 0]),
    ]);
    assert_eq!(bytes, expected);
}

/// A lossy key frame header for the given 14 bit dimensions.
fn lossy_frame(width: u16, height: u16) -> Vec<u8> {
    let mut data = vec![0x10, 0x02, 0x00, 0x9d, 0x01, 0x2a];
    data.extend_from_slice(&width.to_le_bytes());
    data.extend_from_slice(&height.to_le_bytes());
    data.extend_from_slice(&[1, 2, 3]);
    riff_chunk(b"VP8 ", &data)
}

#[test]
fn reads_the_dimensions_of_lossy_and_lossless_webp_frames() {
    // The two scaling bits above the 14 bit dimensions are not part of them.
    let lossy = riff(&[lossy_frame(640 | 0x4000, 480 | 0xc000)]);
    let (mime, width, height, bytes) = ready_image(&read(&lossy));
    assert_eq!((mime, width, height), (ImageMime::Webp, 640, 480));
    assert_eq!(bytes, lossy, "an odd chunk keeps its padding byte");

    // 14 bits of width minus one, then 14 bits of height minus one.
    let bits = (2047_u32) | (1023 << 14);
    let mut data = vec![0x2f];
    data.extend_from_slice(&bits.to_le_bytes());
    let lossless = riff(&[riff_chunk(b"VP8L", &data)]);
    let (_, width, height, _) = ready_image(&read(&lossless));
    assert_eq!((width, height), (2048, 1024));

    // A canvas the header declares must be the frame's.
    let mut canvas = [0_u8; 10];
    canvas[4..7].copy_from_slice(&639_u32.to_le_bytes()[..3]);
    canvas[7..10].copy_from_slice(&479_u32.to_le_bytes()[..3]);
    let extended = riff(&[riff_chunk(b"VP8X", &canvas), lossy_frame(640, 480)]);
    assert_eq!(state(&read(&extended)), READY);
    canvas[7] = 0;
    let mismatched = riff(&[riff_chunk(b"VP8X", &canvas), lossy_frame(640, 480)]);
    assert_eq!(read(&mismatched), RepositoryImageSide::Unavailable);
}

#[test]
fn bounds_the_declared_size_of_a_webp() {
    let frame = |width: u16, height: u16| read(&riff(&[lossy_frame(width, height)]));
    assert_eq!(state(&frame(8192, 512)), READY);
    assert_eq!(frame(8193, 1), RepositoryImageSide::TooLarge);
    assert_eq!(frame(8192, 513), RepositoryImageSide::TooLarge);
    // A frame without pixels is damaged, not large.
    assert_eq!(frame(0, 16), RepositoryImageSide::Unavailable);
    assert_eq!(frame(16, 0), RepositoryImageSide::Unavailable);
    assert_eq!(frame(0, 0), RepositoryImageSide::Unavailable);
    let bits = 16_383_u32 | (16_383 << 14);
    let mut data = vec![0x2f];
    data.extend_from_slice(&bits.to_le_bytes());
    assert_eq!(
        read(&riff(&[riff_chunk(b"VP8L", &data)])),
        RepositoryImageSide::TooLarge
    );
}

#[test]
fn refuses_malformed_and_animated_webp_containers() {
    let pixels = riff_chunk(b"VP8L", &[0x2f, 0, 0, 0, 0]);
    let clean = riff(std::slice::from_ref(&pixels));
    // The stated length must be the real one, in both directions.
    for delta in [-1_i64, 1, 1 << 31] {
        let stated = (i64::from(u32::from_le_bytes(clean[4..8].try_into().unwrap())) + delta) as u32;
        assert_eq!(
            read(&with_u32_le(clean.clone(), 4, stated)),
            RepositoryImageSide::Unavailable
        );
    }
    assert_eq!(
        read(&with_u32_le(clean.clone(), 4, u32::MAX)),
        RepositoryImageSide::Unavailable
    );
    // Shorter than any image, a chunk header cut short, a chunk that claims more than there is.
    assert_eq!(read(b"RIFF\x04\x00\x00\x00WEBP"), RepositoryImageSide::Unavailable);
    assert_eq!(
        read(&riff(&[pixels.clone(), b"EXIF\x02".to_vec()])),
        RepositoryImageSide::Unavailable
    );
    for claimed in [7_u32, 0x7fff_ffff, u32::MAX] {
        assert_eq!(
            read(&with_u32_le(clean.clone(), 16, claimed)),
            RepositoryImageSide::Unavailable
        );
    }
    // No frame, two frames, a frame without its signature.
    assert_eq!(
        read(&riff(&[riff_chunk(b"EXIF", b"only metadata")])),
        RepositoryImageSide::Unavailable
    );
    assert_eq!(
        read(&riff(&[pixels.clone(), pixels.clone()])),
        RepositoryImageSide::Unavailable
    );
    assert_eq!(
        read(&riff(&[pixels.clone(), lossy_frame(1, 1)])),
        RepositoryImageSide::Unavailable
    );
    assert_eq!(
        read(&riff(&[riff_chunk(b"VP8L", &[0x2e, 0, 0, 0, 0])])),
        RepositoryImageSide::Unavailable
    );
    assert_eq!(
        read(&riff(&[riff_chunk(b"VP8L", &[0x2f, 0, 0, 0])])),
        RepositoryImageSide::Unavailable
    );
    assert_eq!(
        read(&riff(&[riff_chunk(b"VP8 ", &[0, 0, 0, 0x9d, 0x01, 0x2a, 1, 0, 1])])),
        RepositoryImageSide::Unavailable
    );
    assert_eq!(
        read(&riff(&[riff_chunk(b"VP8 ", &[0, 0, 0, 0x9d, 0x01, 0x2b, 1, 0, 1, 0])])),
        RepositoryImageSide::Unavailable
    );
    // Animation, in the header flag or in a chunk, and an extended header that is not first or
    // not ten bytes.
    let animated = [0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    assert_eq!(
        read(&riff(&[riff_chunk(b"VP8X", &animated), pixels.clone()])),
        RepositoryImageSide::Unsupported
    );
    assert_eq!(
        read(&riff(&[pixels.clone(), riff_chunk(b"ANMF", &[0; 16])])),
        RepositoryImageSide::Unsupported
    );
    assert_eq!(
        read(&riff(&[pixels.clone(), riff_chunk(b"VP8X", &[0; 10])])),
        RepositoryImageSide::Unsupported
    );
    assert_eq!(
        read(&riff(&[riff_chunk(b"VP8X", &[0; 12]), pixels])),
        RepositoryImageSide::Unsupported
    );
}

// ---------------------------------------------------------------------------------------------
// BMP
// ---------------------------------------------------------------------------------------------

#[test]
fn passes_a_conventional_bitmap_through_unchanged() {
    let (mime, width, height, bytes) = ready_image(&read(&bmp_fixture()));
    assert_eq!((mime, width, height), (ImageMime::Bmp, 32, 24));
    assert_eq!(bytes, bmp_fixture());
}

/// A 3 by 2 bitmap with a 124 byte header, a gap before its pixels, and bytes after them.
fn extended_bitmap(depth: u16, height: i32) -> (Vec<u8>, Vec<u8>) {
    let stride = (3 * usize::from(depth)).div_ceil(32) * 4;
    let pixels: Vec<u8> = (0..stride * 2).map(|index| index as u8 + 1).collect();
    let start = 14 + 124 + 8;
    let mut bytes = vec![0_u8; start];
    bytes[..2].copy_from_slice(b"BM");
    bytes[10..14].copy_from_slice(&(start as u32).to_le_bytes());
    bytes[14..18].copy_from_slice(&124_u32.to_le_bytes());
    bytes[18..22].copy_from_slice(&3_i32.to_le_bytes());
    bytes[22..26].copy_from_slice(&height.to_le_bytes());
    bytes[26..28].copy_from_slice(&1_u16.to_le_bytes());
    bytes[28..30].copy_from_slice(&depth.to_le_bytes());
    // A profile reference in the part of the header that is not retained.
    bytes[70..78].copy_from_slice(b"PROFILE!");
    bytes.extend_from_slice(&pixels);
    bytes.extend_from_slice(b"embedded profile");
    let total = bytes.len() as u32;
    bytes[2..6].copy_from_slice(&total.to_le_bytes());
    (bytes, pixels)
}

#[test]
fn reduces_an_extended_bitmap_to_the_conventional_header_and_its_pixels() {
    for (depth, height) in [(24_u16, 2_i32), (32, 2), (24, -2), (32, -2)] {
        let (bytes, pixels) = extended_bitmap(depth, height);
        let (mime, width, read_height, output) = ready_image(&read(&bytes));
        assert_eq!((mime, width, read_height), (ImageMime::Bmp, 3, 2));
        let mut expected = bytes[..54].to_vec();
        expected[2..6].copy_from_slice(&(54 + pixels.len() as u32).to_le_bytes());
        expected[10..14].copy_from_slice(&54_u32.to_le_bytes());
        expected[14..18].copy_from_slice(&40_u32.to_le_bytes());
        expected.extend_from_slice(&pixels);
        assert_eq!(output, expected, "{depth} bit, height {height}");
        // The sign of the height, which says where the first row is, is kept.
        assert_eq!(output[22..26], height.to_le_bytes());
    }
}

#[test]
fn refuses_bitmap_variants_and_inconsistent_bitmap_headers() {
    let bitmap = bmp_fixture();
    assert_eq!(read(&bitmap[..53]), RepositoryImageSide::Unavailable);
    // Other headers, planes, depths and compressions stay metadata.
    for header_size in [12, 39, 52, 56, 64, 125] {
        assert_eq!(
            read(&with_u32_le(bitmap.clone(), 14, header_size)),
            RepositoryImageSide::Unsupported
        );
    }
    assert_eq!(
        read(&with_u16_le(bitmap.clone(), 26, 2)),
        RepositoryImageSide::Unsupported
    );
    for depth in [1, 4, 8, 16, 48] {
        assert_eq!(
            read(&with_u16_le(bitmap.clone(), 28, depth)),
            RepositoryImageSide::Unsupported
        );
    }
    for compression in [1, 2, 3, 4, 5] {
        assert_eq!(
            read(&with_u32_le(bitmap.clone(), 30, compression)),
            RepositoryImageSide::Unsupported
        );
    }
    // Sizes that are empty or mirrored describe no image.
    for (width, height) in [
        (0, 24),
        (32, 0),
        (0, 0),
        (-32, 24),
        (-1, 1),
        (i32::MIN, 1),
        (-8193, 8193),
    ] {
        let sized = with_i32_le(with_i32_le(bitmap.clone(), 18, width), 22, height);
        assert_eq!(read(&sized), RepositoryImageSide::Unavailable, "{width} by {height}");
    }
    // Sizes over a limit. A negative height is a top-down image of that height.
    for (width, height) in [
        (8193, 1),
        (1, 8193),
        (4096, 1025),
        (1, i32::MIN),
        (1, -8193),
        (i32::MAX, i32::MAX),
    ] {
        let sized = with_i32_le(with_i32_le(bitmap.clone(), 18, width), 22, height);
        assert_eq!(read(&sized), RepositoryImageSide::TooLarge, "{width} by {height}");
    }
    // Pixels that begin inside the header or end after the file.
    assert_eq!(
        read(&with_u32_le(bitmap.clone(), 10, 53)),
        RepositoryImageSide::Unavailable
    );
    assert_eq!(
        read(&with_u32_le(bitmap.clone(), 10, 55)),
        RepositoryImageSide::Unavailable
    );
    assert_eq!(
        read(&with_u32_le(bitmap.clone(), 10, u32::MAX)),
        RepositoryImageSide::Unavailable
    );
    assert_eq!(
        read(&with_i32_le(bitmap.clone(), 22, 25)),
        RepositoryImageSide::Unavailable
    );
    assert_eq!(read(&bitmap[..bitmap.len() - 1]), RepositoryImageSide::Unavailable);
}

// ---------------------------------------------------------------------------------------------
// TGA
// ---------------------------------------------------------------------------------------------

/// An uncompressed TGA with the given type, size, depth and descriptor.
fn tga(kind: u8, width: u16, height: u16, depth: u8, descriptor: u8, pixels: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0_u8; 18];
    bytes[2] = kind;
    bytes[12..14].copy_from_slice(&width.to_le_bytes());
    bytes[14..16].copy_from_slice(&height.to_le_bytes());
    bytes[16] = depth;
    bytes[17] = descriptor;
    bytes.extend_from_slice(pixels);
    bytes
}

/// The RGBA pixels of a normalized image, row by row from the top.
fn rgba(side: &RepositoryImageSide) -> (u32, u32, Vec<[u8; 4]>) {
    let (mime, width, height, bytes) = ready_image(side);
    assert_eq!(mime, ImageMime::Png);
    let (png_width, png_height, rows) = decode_png(&bytes);
    assert_eq!((png_width, png_height), (width, height));
    let stride = width as usize * 4 + 1;
    assert_eq!(rows.len(), stride * height as usize);
    let mut pixels = Vec::new();
    for row in rows.chunks(stride) {
        assert_eq!(row[0], 0, "rows are stored unfiltered");
        pixels.extend(row[1..].chunks(4).map(|pixel| <[u8; 4]>::try_from(pixel).unwrap()));
    }
    (width, height, pixels)
}

#[test]
fn normalizes_a_tga_to_a_png_with_the_same_pixels() {
    for run_length_encoded in [false, true] {
        let (width, height, pixels) = rgba(&read_tga(&tga_fixture(run_length_encoded)));
        assert_eq!((width, height), (4, 2));
        assert_eq!(pixels, vec![[35, 95, 165, 128]; 8]);
    }
}

#[test]
fn honours_both_origin_bits_of_a_tga() {
    // Six distinct pixels, blue first as the format stores them.
    let stored: Vec<u8> = (1..=6_u8).flat_map(|index| [index, 0, 10 * index]).collect();
    let pixel = |index: u8| [10 * index, 0, index, 255];
    let read_with = |descriptor: u8| rgba(&read_tga(&tga(2, 3, 2, 24, descriptor, &stored))).2;
    // Top to bottom, left to right: as stored.
    assert_eq!(read_with(0x20), [1, 2, 3, 4, 5, 6].map(pixel).to_vec());
    // The default origin is the bottom left corner.
    assert_eq!(read_with(0x00), [4, 5, 6, 1, 2, 3].map(pixel).to_vec());
    assert_eq!(read_with(0x30), [3, 2, 1, 6, 5, 4].map(pixel).to_vec());
    assert_eq!(read_with(0x10), [6, 5, 4, 3, 2, 1].map(pixel).to_vec());
}

#[test]
fn reads_the_alpha_of_a_tga_only_where_the_descriptor_declares_it() {
    let colour = [30, 20, 10, 77];
    let with = |depth: u8, descriptor: u8| {
        rgba(&read_tga(&tga(
            2,
            1,
            1,
            depth,
            descriptor,
            &colour[..usize::from(depth / 8)],
        )))
        .2
    };
    assert_eq!(with(32, 0x28), vec![[10, 20, 30, 77]]);
    assert_eq!(with(32, 0x21), vec![[10, 20, 30, 77]]);
    assert_eq!(with(32, 0x20), vec![[10, 20, 30, 255]]);
    assert_eq!(with(24, 0x28), vec![[10, 20, 30, 255]]);

    let gray = |depth: u8, descriptor: u8| {
        rgba(&read_tga(&tga(
            3,
            1,
            1,
            depth,
            descriptor,
            &[200, 66][..usize::from(depth / 8)],
        )))
        .2
    };
    assert_eq!(gray(8, 0x20), vec![[200, 200, 200, 255]]);
    assert_eq!(gray(8, 0x28), vec![[200, 200, 200, 255]]);
    assert_eq!(gray(16, 0x28), vec![[200, 200, 200, 66]]);
    assert_eq!(gray(16, 0x20), vec![[200, 200, 200, 255]]);
}

#[test]
fn expands_run_length_packets_of_a_tga_and_skips_its_identification() {
    // An identification field, then a run of three, two raw pixels and a run of one.
    let mut bytes = tga(10, 3, 2, 24, 0x20, &[]);
    bytes[0] = 4;
    bytes.extend_from_slice(b"note");
    bytes.extend_from_slice(&[0x82, 1, 2, 3]);
    bytes.extend_from_slice(&[0x01, 4, 5, 6, 7, 8, 9]);
    bytes.extend_from_slice(&[0x80, 10, 11, 12]);
    let (width, height, pixels) = rgba(&read_tga(&bytes));
    assert_eq!((width, height), (3, 2));
    assert_eq!(
        pixels,
        vec![
            [3, 2, 1, 255],
            [3, 2, 1, 255],
            [3, 2, 1, 255],
            [6, 5, 4, 255],
            [9, 8, 7, 255],
            [12, 11, 10, 255],
        ]
    );
    // Gray runs.
    let gray = tga(11, 2, 2, 8, 0x20, &[0x83, 90]);
    assert_eq!(rgba(&read_tga(&gray)).2, vec![[90, 90, 90, 255]; 4]);

    // A packet that runs past the last pixel, and data that ends inside a packet.
    let overrun = tga(10, 3, 2, 24, 0x20, &[0x86, 1, 2, 3]);
    assert_eq!(read_tga(&overrun), RepositoryImageSide::Unavailable);
    let raw_overrun = tga(10, 1, 1, 24, 0x20, &[0x01, 1, 2, 3, 4, 5, 6]);
    assert_eq!(read_tga(&raw_overrun), RepositoryImageSide::Unavailable);
    for length in 18..bytes.len() {
        assert_eq!(
            read_tga(&bytes[..length]),
            RepositoryImageSide::Unavailable,
            "cut to {length}"
        );
    }
}

#[test]
fn refuses_tga_variants_and_oversized_tga_images() {
    let pixel = [1, 2, 3, 4];
    // Shorter than the header, colour-mapped, and types other than true colour and gray.
    assert_eq!(read_tga(&[0; 17]), RepositoryImageSide::Unsupported);
    let mut mapped = tga(2, 1, 1, 32, 0x28, &pixel);
    mapped[1] = 1;
    assert_eq!(read_tga(&mapped), RepositoryImageSide::Unsupported);
    for kind in [0, 1, 4, 9, 12, 32, 255] {
        assert_eq!(
            read_tga(&tga(kind, 1, 1, 32, 0x28, &pixel)),
            RepositoryImageSide::Unsupported
        );
    }
    // Depths that do not belong to the type, and the reserved descriptor bits.
    for (kind, depth) in [(2, 8), (2, 15), (2, 16), (10, 16), (3, 24), (3, 32), (11, 32), (2, 0)] {
        assert_eq!(
            read_tga(&tga(kind, 1, 1, depth, 0x20, &pixel)),
            RepositoryImageSide::Unsupported,
            "type {kind} at {depth} bits"
        );
    }
    for descriptor in [0x40, 0x80, 0xc8] {
        assert_eq!(
            read_tga(&tga(2, 1, 1, 32, descriptor, &pixel)),
            RepositoryImageSide::Unsupported
        );
    }
    // The size is checked before a single pixel is read.
    for (width, height) in [(8193, 1), (1, 8193), (4096, 1025), (65_535, 65_535)] {
        assert_eq!(
            read_tga(&tga(2, width, height, 32, 0x28, &pixel)),
            RepositoryImageSide::TooLarge,
            "{width} by {height}"
        );
    }
    // An image without pixels is damaged, not large.
    for (width, height) in [(0, 1), (1, 0), (0, 0), (0, 65_535)] {
        assert_eq!(
            read_tga(&tga(2, width, height, 32, 0x28, &pixel)),
            RepositoryImageSide::Unavailable,
            "{width} by {height}"
        );
    }
    // Within the size limits but without the pixels: nothing is produced.
    assert_eq!(
        read_tga(&tga(2, 8192, 512, 32, 0x28, &pixel)),
        RepositoryImageSide::Unavailable
    );
}

#[test]
fn reads_a_tga_only_under_its_extension() {
    let bytes = tga_fixture(false);
    for path in ["sample.tga", "Sample.TGA", "folder/a b.Tga", ".tga"] {
        assert_eq!(state(&image_from_bytes(&bytes, path)), READY, "{path}");
    }
    for path in [
        "",
        "sample.png",
        "sample.tga.bak",
        "sampletga",
        "tga",
        "sample.tg\u{e1}",
    ] {
        assert_eq!(
            image_from_bytes(&bytes, path),
            RepositoryImageSide::Unsupported,
            "{path}"
        );
    }
}

#[test]
fn refuses_a_tga_whose_png_would_exceed_the_byte_limit() {
    // Gray noise: a little under four megapixels in a little under four mebibytes, which become
    // four times as many bytes of RGBA that do not compress to a quarter.
    let (width, height) = (2048_u16, 2047_u16);
    let bytes = tga(
        3,
        width,
        height,
        8,
        0x20,
        &noise(usize::from(width) * usize::from(height)),
    );
    assert!(bytes.len() <= 4 * 1024 * 1024);
    assert_eq!(read_tga(&bytes), RepositoryImageSide::TooLarge);
    // The same size in one colour is small.
    let plain = tga(
        3,
        width,
        height,
        8,
        0x20,
        &vec![7; usize::from(width) * usize::from(height)],
    );
    let (png_width, png_height, pixels) = rgba(&read_tga(&plain));
    assert_eq!((png_width, png_height), (2048, 2047));
    assert!(pixels.iter().all(|pixel| *pixel == [7, 7, 7, 255]));
}

// ---------------------------------------------------------------------------------------------
// SVG
// ---------------------------------------------------------------------------------------------

fn svg_size(text: &str) -> Option<(u32, u32)> {
    match read_svg(text) {
        RepositoryImageSide::Ready {
            mime: ImageMime::Svg,
            width,
            height,
            ..
        } => Some((width, height)),
        RepositoryImageSide::Ready { .. } => panic!("{text} is not read as SVG"),
        _ => None,
    }
}

#[test]
fn passes_a_static_svg_on_unchanged() {
    let (mime, width, height, bytes) = ready_image(&read(&svg_fixture()));
    assert_eq!((mime, width, height), (ImageMime::Svg, 160, 120));
    assert_eq!(bytes, svg_fixture());
}

#[test]
fn recognises_an_svg_by_its_declaration_and_root_element() {
    let root = r#"<svg width="3" height="4"></svg>"#;
    for prefix in [
        "",
        "  \n\t",
        "\u{feff}",
        r#"<?xml version="1.0" encoding="UTF-8"?>"#,
        "\u{feff} <?xml version='1.0'?>\r\n\r\n",
        "\u{a0}\u{2028}\u{3000}",
    ] {
        assert_eq!(svg_size(&format!("{prefix}{root}")), Some((3, 4)), "{prefix:?}");
    }
    assert_eq!(svg_size("<svg\nwidth='3'\theight='4'/>"), Some((3, 4)));
    for document in [
        // Anything before the root other than one declaration and white space.
        format!("<!-- note -->{root}"),
        format!("<html>{root}</html>"),
        format!("x{root}"),
        format!("\u{85}{root}"),
        format!("\u{200b}{root}"),
        format!("<?xml version='1.0'?><?xml version='1.0'?>{root}"),
        // Not the element.
        "<svgx width=\"3\" height=\"4\"/>".to_owned(),
        "<SVG width=\"3\" height=\"4\"/>".to_owned(),
        "<svg".to_owned(),
        "<svg/>".to_owned(),
        String::new(),
        "plain text".to_owned(),
    ] {
        assert_eq!(read_svg(&document), RepositoryImageSide::Unsupported, "{document:?}");
    }
    // Bytes that are not UTF-8 do not stop the inspection, and are passed on as they are.
    let mut bytes = b"<svg width=\"3\" height=\"4\"><title>".to_vec();
    bytes.extend_from_slice(&[0xff, 0xfe]);
    bytes.extend_from_slice(b"</title></svg>");
    assert_eq!(ready_image(&read(&bytes)).3, bytes);
}

#[test]
fn takes_the_size_of_an_svg_from_its_root_element() {
    let sized = |attributes: &str| svg_size(&format!("<svg {attributes}></svg>"));
    assert_eq!(sized(r#"width="16" height="9""#), Some((16, 9)));
    assert_eq!(sized(r#"width='16px' height="9px""#), Some((16, 9)));
    assert_eq!(sized(r#"width="15.2" height="8.01""#), Some((16, 9)));
    assert_eq!(sized(r#"width=".5" height="5.""#), Some((1, 5)));
    assert_eq!(sized(r#"viewBox="0 0 16 9""#), Some((16, 9)));
    assert_eq!(sized(r#"viewBox=" 0,0,15.5 , 8.5 ""#), Some((16, 9)));
    assert_eq!(sized(r#"viewBox="0 0 1e1 0x10""#), Some((10, 16)));
    // A declared size wins over the view box, one that is zero or not a number does not.
    assert_eq!(sized(r#"width="4" height="3" viewBox="0 0 16 9""#), Some((4, 3)));
    assert_eq!(sized(r#"width="0" height="0.0" viewBox="0 0 16 9""#), Some((16, 9)));
    assert_eq!(sized(r#"width="1.2.3" height="." viewBox="0 0 16 9""#), Some((16, 9)));
    assert_eq!(sized(r#"width="100%" height="50%" viewBox="0 0 16 9""#), Some((16, 9)));
    assert_eq!(sized(r#"width="2em" height="9" viewBox="0 0 16 9""#), Some((16, 9)));
    // Attributes of other elements, and of other names, are not the root's size.
    assert_eq!(sized(r#"stroke-width="4" data-height="3""#), None);
    assert_eq!(svg_size(r#"<svg><rect width="4" height="3"/></svg>"#), None);
    assert_eq!(sized(""), None);
    assert_eq!(sized(r#"width="16""#), None);
    assert_eq!(sized(r#"viewBox="0 0 16""#), None);
    assert_eq!(sized(r#"viewBox="0 0 16 nine""#), None);
    assert_eq!(sized(r#"viewBox="0	0	16	9""#), None, "tabs do not separate");
    assert_eq!(sized(r#"viewBox="0 0 -0.5 9""#), None, "rounds up to zero");
}

#[test]
fn bounds_the_declared_size_and_the_length_of_an_svg() {
    let sized = |attributes: &str| read_svg(&format!("<svg {attributes}></svg>"));
    assert_eq!(state(&sized(r#"width="8192" height="512""#)), READY);
    for attributes in [
        r#"width="8193" height="1""#,
        r#"width="8192" height="512.5""#,
        r#"width="4096" height="1025""#,
        r#"viewBox="0 0 1e9 1e9""#,
        r#"viewBox="0 0 Infinity 1""#,
    ] {
        assert_eq!(sized(attributes), RepositoryImageSide::TooLarge, "{attributes}");
    }
    // A size below zero is no size, as a size of zero is none; neither is too large.
    for attributes in [
        r#"viewBox="0 0 -16 9""#,
        r#"viewBox="0 0 16 -9""#,
        r#"viewBox="0 0 -Infinity 9""#,
        r#"viewBox="0 0 -1e9 -1e9""#,
        r#"width="0" height="0""#,
    ] {
        assert_eq!(sized(attributes), RepositoryImageSide::Unsupported, "{attributes}");
    }
    let digits = "9".repeat(400);
    assert_eq!(
        sized(&format!(r#"width="{digits}" height="1""#)),
        RepositoryImageSide::TooLarge
    );

    // 20,000 elements are inspected, one more is not.
    let nested = |elements: usize| format!(r#"<svg width="1" height="1">{}"#, "<g>".repeat(elements - 1));
    assert_eq!(state(&read_svg(&nested(20_000))), READY);
    assert_eq!(read_svg(&nested(20_001)), RepositoryImageSide::TooLarge);
    // One mebibyte is inspected, one byte more is not.
    let padded = |length: usize| {
        let head = r#"<svg width="1" height="1">"#;
        format!("{head}{}", " ".repeat(length - head.len()))
    };
    assert_eq!(state(&read_svg(&padded(1024 * 1024))), READY);
    assert_eq!(read_svg(&padded(1024 * 1024 + 1)), RepositoryImageSide::TooLarge);
}

#[test]
fn refuses_svg_content_that_can_run_script_or_reach_other_resources() {
    let wrap = |content: &str| format!(r#"<svg width="20" height="20">{content}</svg>"#);
    for content in [
        "<script>alert(1)</script>",
        "<SCRIPT>alert(1)</SCRIPT>",
        "<script/>",
        "<script\n>",
        "<\u{17f}cript>",
        "<foreignObject><body/></foreignObject>",
        "<foreignobject>",
        "<image href=\"https://example.test/a.png\"/>",
        "<use href=\"other.svg#a\"/>",
        "<style>@import url(https://example.test/a.css);</style>",
        "<animate attributeName=\"href\"/>",
        "<set attributeName=\"href\"/>",
        "<filter id=\"f\"/>",
        "<pattern id=\"p\"/>",
        "<pattern",
        "<rect onclick=\"alert(1)\"/>",
        "<rect ONLOAD = 'alert(1)'/>",
        "<rect onmouseover\n=\"x\"/>",
        "<rect/onfocus=\"x\"/>",
        "<rect on\u{212a}ey=\"x\"/>",
        "<!DOCTYPE svg [<!ENTITY a \"b\">]>",
        "<!doctype svg>",
        "<!ENTITY a SYSTEM \"file:///etc/passwd\">",
        // Every processing instruction but the XML declaration, also one whose name begins
        // with "xml" and the declaration in any other letter case.
        "<?php echo 1 ?>",
        "<?",
        "<?xm",
        "<?xml",
        "<? xml ?>",
        "<?xml-stylesheet type=\"text/css\" href=\"style.css\"?>",
        "<?xml-stylesheet?>",
        "<?XML-STYLESHEET type=\"text/css\" href=\"style.css\"?>",
        "<?Xml-StyleSheet href=\"style.css\"?>",
        "<?xml:namespace prefix=\"o\"?>",
        "<?xmlversion=\"1.0\"?>",
        "<?xml_\u{a0}version=\"1.0\"?>",
        "<?xml\u{a0}version=\"1.0\"?>",
        "<?XML version=\"1.0\"?>",
        "<?Xml version=\"1.0\"?>",
        "<?xML?>",
        "<?\u{17f}ml version=\"1.0\"?>",
    ] {
        assert_eq!(read_svg(&wrap(content)), RepositoryImageSide::Unsupported, "{content}");
    }
    for document in [
        "<?php ?><svg width=\"20\" height=\"20\"/>",
        // The start of a document may look like a declaration and still be something else.
        "<?xml-stylesheet href=\"style.css\"?><svg width=\"20\" height=\"20\"/>",
        "<?xml version=\"1.0\"?><svg width=\"20\" height=\"20\"><?xml-stylesheet href=\"a.css\"?></svg>",
        "<?XML version=\"1.0\"?><svg width=\"20\" height=\"20\"/>",
    ] {
        assert_eq!(read_svg(document), RepositoryImageSide::Unsupported, "{document}");
    }
    assert_eq!(
        read_svg("<svg width=\"20\" height=\"20\" onload=\"alert(1)\"/>"),
        RepositoryImageSide::Unsupported
    );
}

#[test]
fn accepts_svg_content_that_only_resembles_what_is_refused() {
    let wrap = |content: &str| format!(r#"<svg width="20" height="20">{content}</svg>"#);
    for content in [
        "<rect width=\"1\" height=\"1\"/>",
        // Longer element names, and the words inside text and attribute values.
        "<settings/>",
        "<images/>",
        "<user/>",
        "<stylesheet/>",
        "<filters/>",
        "<text>script image use style</text>",
        "<text>on and onward, upon = reflection</text>",
        "<rect fill=\"onyx\"/>",
        "<rect data-condition=\"1\"/>",
        "<g id=\"icon=1\"/>",
        "<!-- a comment -->",
        "<![CDATA[ text ]]>",
        // The XML declaration: the name in lower case, then white space or the end.
        "<?xml version=\"1.0\"?>",
        "<?xml\tversion=\"1.0\"?>",
        "<?xml\r\nversion=\"1.0\" encoding=\"UTF-8\"?>",
        "<?xml?>",
        "<path d=\"M0 0L1 1\"/>",
        "<linearGradient id=\"g\"><stop offset=\"0\"/></linearGradient>",
    ] {
        assert_eq!(state(&read_svg(&wrap(content))), READY, "{content}");
    }
}

// ---------------------------------------------------------------------------------------------
// Numbers as the original read them
// ---------------------------------------------------------------------------------------------

#[test]
fn converts_text_to_a_number_as_javascript_does() {
    for (text, expected) in [
        ("", 0.0),
        ("   ", 0.0),
        ("\u{feff}\n", 0.0),
        ("0", 0.0),
        ("42", 42.0),
        (" 42\t", 42.0),
        ("+42", 42.0),
        ("-42", -42.0),
        ("007", 7.0),
        ("1.5", 1.5),
        (".5", 0.5),
        ("5.", 5.0),
        ("-.5", -0.5),
        ("1e3", 1000.0),
        ("1E3", 1000.0),
        ("1.5e+2", 150.0),
        ("5.e1", 50.0),
        ("25e-1", 2.5),
        ("0x10", 16.0),
        ("0XfF", 255.0),
        ("0o17", 15.0),
        ("0O17", 15.0),
        ("0b101", 5.0),
        ("0B101", 5.0),
        ("Infinity", f64::INFINITY),
        ("+Infinity", f64::INFINITY),
        ("-Infinity", f64::NEG_INFINITY),
        ("1e400", f64::INFINITY),
        ("9007199254740993", 9_007_199_254_740_992.0),
    ] {
        assert_eq!(js_number(text), expected, "{text:?}");
    }
    assert!(js_number("-0").is_sign_negative() && js_number("-0") == 0.0);
    for text in [
        ".", "+", "-", "e3", ".e3", "1e", "1e+", "1.2.3", "1 2", "12px", "1,5", "0x", "0xg", "-0x10", "+0b1", "0o8",
        "0b2", "infinity", "INFINITY", "inf", "nan", "NaN", "1_000", "--1", "1e1.5", "\u{85}1",
    ] {
        assert!(js_number(text).is_nan(), "{text:?}");
    }
}
