//! The boot logo: the picture iBoot shows on a Mac, which macOS never draws
//! itself. Ambrosia has none of its own. macOS keeps one in the Preboot
//! volume, among the pictures of the login window an Intel Mac's firmware
//! shows ([`PATH`]), and Ambrosia draws that one.
//!
//! The file is a resource file: a 16-bit version, a 16-bit count, then for
//! each picture a name of 64 bytes padded with zeroes and its PNG's offset
//! and length, 32 bits each, all little-endian. The logo is white with the
//! shape in its alpha, at two sizes. The PNGs are 8-bit RGBA, not
//! interlaced, and this reads no other kind. A file that is missing or in
//! another form costs the picture, not the boot.

use crate::img4;
use alloc::vec;
use alloc::vec::Vec;

/// The logo's file, under the install's directory in the Preboot volume.
pub const PATH: &str = "usr/standalone/i386/EfiLoginUI/appleLogo.efires";

/// From this many rows on a screen takes the larger logo.
const LARGE_FROM: u32 = 1600;
/// The most pixels a side a logo may have. The file's are 84 by 103 and 168
/// by 206; this only bounds a corrupt header's, which sizes a buffer.
const MAX_SIDE: usize = 1024;

/// The logo, as how white each pixel is on black.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Logo {
    /// Its width in pixels.
    pub width: usize,
    /// Its height in pixels.
    pub height: usize,
    /// Its rows from the top, a byte a pixel, 0 for black and 255 for white.
    pub white: Vec<u8>,
}

impl Logo {
    /// The logo in `file`, [`PATH`]'s bytes, for a screen of `rows` rows.
    pub fn read(file: &[u8], rows: u32) -> Result<Logo, &'static str> {
        let name: &[u8] = if rows >= LARGE_FROM {
            b"appleLogo_apple@2x.png"
        } else {
            b"appleLogo_apple.png"
        };
        png(resource(file, name).ok_or("its file has no such picture")?)
    }
}

/// The 32-bit little-endian word at `at`.
fn word(b: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_le_bytes(*b.get(at..)?.first_chunk()?) as usize)
}

/// The resource file's picture of this name.
fn resource<'f>(file: &'f [u8], name: &[u8]) -> Option<&'f [u8]> {
    let count = word(file, 0)? >> 16;
    let entry = file
        .get(4..)?
        .as_chunks::<72>()
        .0
        .iter()
        .take(count)
        .find(|e| e[..64].starts_with(name) && e[name.len()..64].iter().all(|&b| b == 0))?;
    file.get(word(entry, 64)?..)?.get(..word(entry, 68)?)
}

/// The alpha of an 8-bit RGBA PNG.
fn png(file: &[u8]) -> Result<Logo, &'static str> {
    const CUT: &str = "its PNG is cut short";
    let mut rest = file
        .strip_prefix(b"\x89PNG\r\n\x1a\n")
        .ok_or("its picture is no PNG")?;
    let (mut size, mut packed) = ((0, 0), Vec::new());
    // A chunk is its length, its type, its data and a CRC, big-endian. IHDR
    // comes first.
    while let Some(len) = rest.first_chunk() {
        let len = u32::from_be_bytes(*len) as usize;
        let kind = rest.get(4..8).ok_or(CUT)?;
        let data = rest.get(8..).and_then(|r| r.get(..len)).ok_or(CUT)?;
        match kind {
            b"IHDR" => {
                let side = |at| Some(u32::from_be_bytes(*data.get(at..)?.first_chunk()?) as usize);
                size = side(0).zip(side(4)).ok_or(CUT)?;
                if data[8..] != [8, 6, 0, 0, 0] {
                    return Err("its PNG is not 8-bit RGBA");
                }
            }
            b"IDAT" => packed.extend_from_slice(data),
            b"IEND" => break,
            _ => {}
        }
        rest = rest.get(12 + len..).ok_or(CUT)?;
    }
    let (width, height) = size;
    if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
        return Err("its PNG has a bad size");
    }
    let stride = 4 * width;
    let mut rows = vec![0; (1 + stride) * height];
    img4::decode(compcol::zlib::Decoder::new(), &packed, &mut rows)
        .map_err(|_| "its PNG can't be unpacked")?;

    // Each row starts with its filter, by which its bytes are kept less what
    // the bytes to the left, above, and above to the left foretell.
    let mut above = vec![0; stride];
    let mut white = Vec::with_capacity(width * height);
    for line in rows.chunks_exact_mut(1 + stride) {
        let (filter, row) = line.split_at_mut(1);
        for i in 0..stride {
            let (a, c) = if i < 4 {
                (0, 0)
            } else {
                (row[i - 4], above[i - 4])
            };
            let b = above[i];
            let guess = match filter[0] {
                0 => 0,
                1 => a,
                2 => b,
                3 => ((u16::from(a) + u16::from(b)) / 2) as u8,
                4 => paeth(a, b, c),
                _ => return Err("its PNG has a bad filter"),
            };
            row[i] = row[i].wrapping_add(guess);
        }
        above.copy_from_slice(row);
        white.extend(row.iter().skip(3).step_by(4));
    }
    Ok(Logo {
        width,
        height,
        white,
    })
}

/// PNG's Paeth predictor: whichever of left, above and above left is
/// nearest to left + above - above left.
fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = i16::from(a) + i16::from(b) - i16::from(c);
    // The first of the nearest, in this order, is the one PNG takes.
    [a, b, c]
        .into_iter()
        .min_by_key(|&v| (p - i16::from(v)).abs())
        .unwrap_or(a)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PNG of `rows`, each a filter and its filtered bytes, in one stored
    /// block. The CRCs are zero, which the reader does not look at.
    fn picture(width: u32, rows: &[Vec<u8>]) -> Vec<u8> {
        let raw = rows.concat();
        let len = raw.len() as u16;
        let mut z = vec![0x78, 0x01, 1];
        z.extend([len.to_le_bytes(), (!len).to_le_bytes()].concat());
        z.extend(&raw);
        let (mut a, mut b) = (1u32, 0u32);
        for &v in &raw {
            a = (a + u32::from(v)) % 65521;
            b = (b + a) % 65521;
        }
        z.extend((b << 16 | a).to_be_bytes());
        let mut ihdr = width.to_be_bytes().to_vec();
        ihdr.extend((rows.len() as u32).to_be_bytes());
        ihdr.extend([8, 6, 0, 0, 0]);
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        // The data in two chunks, as a PNG may split it.
        let (z0, z1) = z.split_at(5);
        for (kind, data) in [
            (b"IHDR", &ihdr[..]),
            (b"sRGB", &[0]),
            (b"IDAT", z0),
            (b"IDAT", z1),
            (b"IEND", &[]),
        ] {
            png.extend((data.len() as u32).to_be_bytes());
            png.extend(kind);
            png.extend(data);
            png.extend([0; 4]);
        }
        png
    }

    /// A row of this filter whose pixels' four bytes are all `values`' one.
    fn row(filter: u8, values: &[u8]) -> Vec<u8> {
        let mut r = vec![filter];
        r.extend(values.iter().flat_map(|&v| [v; 4]));
        r
    }

    /// A resource file of these pictures.
    fn resources(pictures: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut f = vec![2, 0, pictures.len() as u8, 0];
        let mut at = 4 + 72 * pictures.len();
        for (name, data) in pictures {
            let mut entry = name.as_bytes().to_vec();
            entry.resize(64, 0);
            entry.extend((at as u32).to_le_bytes());
            entry.extend((data.len() as u32).to_le_bytes());
            f.extend(entry);
            at += data.len();
        }
        f.extend(pictures.iter().flat_map(|(_, d)| d.clone()));
        f
    }

    #[test]
    fn undoes_every_filter() {
        // Each row is 10, 200, 30 before its filter.
        let rows = [
            row(0, &[10, 200, 30]),
            row(1, &[10, 190, 86]),
            row(2, &[0, 0, 0]),
            row(3, &[5, 95, 171]),
            row(4, &[0, 0, 0]),
        ];
        let logo = png(&picture(3, &rows)).unwrap();
        assert_eq!((logo.width, logo.height), (3, 5));
        assert_eq!(logo.white, [10, 200, 30].repeat(5));
        assert_eq!(paeth(10, 20, 10), 20);
        assert_eq!(paeth(20, 10, 10), 20);
        assert_eq!(paeth(10, 30, 20), 20);
    }

    #[test]
    fn takes_the_picture_of_the_screen_s_size() {
        let file = resources(&[
            ("appleLogo_apple_gray.png", picture(1, &[row(0, &[1])])),
            ("appleLogo_apple.png", picture(1, &[row(0, &[2])])),
            ("appleLogo_apple@2x.png", picture(1, &[row(0, &[3])])),
        ]);
        assert_eq!(Logo::read(&file, 1599).unwrap().white, [2]);
        assert_eq!(Logo::read(&file, 1600).unwrap().white, [3]);
    }

    #[test]
    fn a_bad_file_is_an_error_and_no_panic() {
        let good = resources(&[("appleLogo_apple.png", picture(1, &[row(0, &[7])]))]);
        for len in 0..good.len() {
            assert!(Logo::read(&good[..len], 0).is_err(), "cut at {len}");
        }
        assert!(Logo::read(&good, 1600).is_err(), "no large one");
        for (rows, width) in [
            (vec![row(5, &[7])], 1),
            (vec![row(0, &[7])], 2),
            (vec![row(0, &[7])], 0),
            (vec![row(0, &[7])], u32::MAX),
        ] {
            assert!(png(&picture(width, &rows)).is_err(), "width {width}");
        }
    }
}
