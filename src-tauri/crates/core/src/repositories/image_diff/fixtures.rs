//! Independently generated images for tests. No reference artwork is used.

use std::io::{Read, Write};

use sha2::{Digest, Sha256};

pub(crate) const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

pub(crate) fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut chunk = (data.len() as u32).to_be_bytes().to_vec();
    chunk.extend_from_slice(kind);
    chunk.extend_from_slice(data);
    let mut checksum = crc32fast::Hasher::new();
    checksum.update(kind);
    checksum.update(data);
    chunk.extend_from_slice(&checksum.finalize().to_be_bytes());
    chunk
}

fn deflate(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

/// A PNG of the given unfiltered RGBA rows (each row led by its filter byte).
pub(crate) fn png_of_rows(width: u32, height: u32, rows: &[u8]) -> Vec<u8> {
    let mut header = [0_u8; 13];
    header[..4].copy_from_slice(&width.to_be_bytes());
    header[4..8].copy_from_slice(&height.to_be_bytes());
    header[8] = 8;
    header[9] = 6;
    [
        PNG_SIGNATURE.to_vec(),
        png_chunk(b"IHDR", &header),
        png_chunk(b"IDAT", &deflate(rows)),
        png_chunk(b"IEND", &[]),
    ]
    .concat()
}

/// A lossless RGBA image: two vertical bands and a square, which `changed` moves and recolours.
pub(crate) fn png_fixture_of(width: u32, height: u32, changed: bool) -> Vec<u8> {
    let stride = (width * 4 + 1) as usize;
    let mut rows = vec![0_u8; stride * height as usize];
    for y in 0..height {
        for x in 0..width {
            let block = x > 30 && x < 70 && y > 30 && y < 70;
            let edge = f64::from(width) * if changed { 0.6 } else { 0.5 };
            let color: [u8; 4] = if block {
                if changed {
                    [225, 90, 70, 128]
                } else {
                    [195, 25, 90, 255]
                }
            } else if f64::from(x) > edge {
                [240, 175, 35, 255]
            } else {
                [35, 95, 165, 255]
            };
            let at = y as usize * stride + 1 + x as usize * 4;
            rows[at..at + 4].copy_from_slice(&color);
        }
    }
    png_of_rows(width, height, &rows)
}

/// The 160 by 120 image most tests use.
pub(crate) fn png_fixture() -> Vec<u8> {
    png_fixture_of(160, 120, false)
}

/// An uncompressed 24 bit bitmap of one colour.
pub(crate) fn bmp_fixture() -> Vec<u8> {
    let (width, height) = (32_usize, 24_usize);
    let stride = (width * 3).div_ceil(4) * 4;
    let mut bytes = vec![0_u8; 54 + stride * height];
    bytes[..2].copy_from_slice(b"BM");
    let length = bytes.len() as u32;
    bytes[2..6].copy_from_slice(&length.to_le_bytes());
    bytes[10..14].copy_from_slice(&54_u32.to_le_bytes());
    bytes[14..18].copy_from_slice(&40_u32.to_le_bytes());
    bytes[18..22].copy_from_slice(&(width as i32).to_le_bytes());
    bytes[22..26].copy_from_slice(&(height as i32).to_le_bytes());
    bytes[26..28].copy_from_slice(&1_u16.to_le_bytes());
    bytes[28..30].copy_from_slice(&24_u16.to_le_bytes());
    for y in 0..height {
        for x in 0..width {
            let at = 54 + stride * y + x * 3;
            bytes[at..at + 3].copy_from_slice(&[165, 95, 35]);
        }
    }
    bytes
}

/// A 4 by 2, 32 bit, top-left TGA of one translucent colour, raw or as one run.
pub(crate) fn tga_fixture(run_length_encoded: bool) -> Vec<u8> {
    let mut bytes = vec![0_u8; 18];
    bytes[2] = if run_length_encoded { 10 } else { 2 };
    bytes[12..14].copy_from_slice(&4_u16.to_le_bytes());
    bytes[14..16].copy_from_slice(&2_u16.to_le_bytes());
    bytes[16] = 32;
    bytes[17] = 0x28;
    if run_length_encoded {
        bytes.extend_from_slice(&[0x87, 165, 95, 35, 128]);
    } else {
        for _ in 0..8 {
            bytes.extend_from_slice(&[165, 95, 35, 128]);
        }
    }
    bytes
}

/// A separately authored 1×1 red GIF with a two-entry palette and one LZW literal.
pub(crate) fn gif_fixture() -> Vec<u8> {
    vec![
        71, 73, 70, 56, 57, 97, 1, 0, 1, 0, 0x80, 0, 0, 255, 0, 0, 0, 0, 0, 0x2c, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2,
        0x44, 1, 0, 0x3b,
    ]
}

pub(crate) fn svg_fixture() -> Vec<u8> {
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="160" height="120" viewBox="0 0 160 120"><rect width="160" height="120" fill="#235fa5"/><circle cx="60" cy="60" r="20" fill="#f0af23"/></svg>"##.to_vec()
}

/// A RIFF container of the given WebP chunks.
pub(crate) fn riff(chunks: &[Vec<u8>]) -> Vec<u8> {
    let body = chunks.concat();
    let mut bytes = b"RIFF".to_vec();
    bytes.extend_from_slice(&(4 + body.len() as u32).to_le_bytes());
    bytes.extend_from_slice(b"WEBP");
    bytes.extend_from_slice(&body);
    bytes
}

/// One RIFF chunk, padded to an even length.
pub(crate) fn riff_chunk(name: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut chunk = name.to_vec();
    chunk.extend_from_slice(&(data.len() as u32).to_le_bytes());
    chunk.extend_from_slice(data);
    if data.len() % 2 == 1 {
        chunk.push(0);
    }
    chunk
}

/// One JPEG segment with its length.
pub(crate) fn jpeg_segment(marker: u8, contents: &[u8]) -> Vec<u8> {
    let mut segment = vec![0xff, marker];
    segment.extend_from_slice(&(contents.len() as u16 + 2).to_be_bytes());
    segment.extend_from_slice(contents);
    segment
}

/// The Git LFS pointer file of a payload.
pub(crate) fn lfs_pointer(bytes: &[u8]) -> String {
    format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
        hex::encode(Sha256::digest(bytes)),
        bytes.len()
    )
}

/// The dimensions and unfiltered rows of a PNG made of one `IHDR`, `IDAT` chunks and `IEND`.
pub(crate) fn decode_png(bytes: &[u8]) -> (u32, u32, Vec<u8>) {
    assert_eq!(&bytes[..8], &PNG_SIGNATURE);
    let (mut width, mut height) = (0, 0);
    let mut compressed = Vec::new();
    let mut offset = 8;
    while offset < bytes.len() {
        let length = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        let kind = &bytes[offset + 4..offset + 8];
        let data = &bytes[offset + 8..offset + 8 + length];
        let mut checksum = crc32fast::Hasher::new();
        checksum.update(kind);
        checksum.update(data);
        assert_eq!(
            checksum.finalize().to_be_bytes(),
            bytes[offset + 8 + length..offset + 12 + length],
            "the checksum of {kind:?}"
        );
        match kind {
            b"IHDR" => {
                width = u32::from_be_bytes(data[..4].try_into().unwrap());
                height = u32::from_be_bytes(data[4..8].try_into().unwrap());
                assert_eq!(&data[8..], [8, 6, 0, 0, 0], "eight bit RGBA, not interlaced");
            }
            b"IDAT" => compressed.extend_from_slice(data),
            b"IEND" => assert!(data.is_empty()),
            other => panic!("unexpected chunk {other:?}"),
        }
        offset += 12 + length;
    }
    let mut rows = Vec::new();
    flate2::read::ZlibDecoder::new(compressed.as_slice())
        .read_to_end(&mut rows)
        .unwrap();
    (width, height, rows)
}
