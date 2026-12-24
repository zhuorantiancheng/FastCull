//! Bounded single-plane formats selected by the LibRaw bridge. A rejected
//! request leaves only private scratch data, never a partially committed RAW.
use super::{Tables, Tiff, decode_row, decode_tile, huffman, jpeg};
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

#[derive(Clone, Copy, Default)]
#[repr(C)]
pub(crate) struct Layout {
    pub offset: u32,
    pub bytes: u32,
    pub meta: u32,
    pub rows: u32,
    pub tile_width: u32,
    pub tile_height: u32,
    pub slices: u32,
    pub slice_width: u32,
    pub last_width: u32,
}

type Cancel<'a> = &'a (dyn Fn() -> bool + Sync);

pub(crate) fn unpack(
    path: &Path,
    kind: u32,
    layout: Layout,
    width: usize,
    out: &mut [u16],
    cancelled: Cancel<'_>,
) -> Result<usize> {
    ensure!(
        width != 0
            && !out.is_empty()
            && out.len().is_multiple_of(width)
            && out.len() <= 160_000_000,
        "invalid Bayer storage"
    );
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let mut read = |offset: u32, count: usize| -> Result<Vec<u8>> {
        ensure!(
            count > 0 && count <= 256 * 1024 * 1024 && u64::from(offset) + count as u64 <= size,
            "invalid compressed Bayer range"
        );
        file.seek(SeekFrom::Start(u64::from(offset)))?;
        let mut bytes = vec![0; count];
        for chunk in bytes.chunks_mut(1024 * 1024) {
            ensure!(!cancelled(), "cancelled reading Bayer data");
            file.read_exact(chunk)?;
        }
        Ok(bytes)
    };
    match kind {
        3 => {
            let meta = read(layout.meta, 10)?;
            ensure!(&meta[..2] == b"F0", "unsupported Nikon compression variant");
            let first = std::array::from_fn(|row| {
                std::array::from_fn(|col| {
                    let i = 2 + row * 4 + col * 2;
                    u16::from_le_bytes([meta[i], meta[i + 1]])
                })
            });
            let rows = layout.rows as usize;
            ensure!(
                rows > 0 && rows <= out.len() / width && width.is_multiple_of(2),
                "invalid NEF rows"
            );
            let data = read(layout.offset, layout.bytes as usize)?;
            nikon(&data, first, width, &mut out[..rows * width], cancelled)?;
            Ok(1)
        }
        4 => {
            let data = read(layout.offset, layout.bytes as usize)?;
            let tile = jpeg(&data, &mut Tables::new(), out.len(), true)?;
            ensure!(
                tile.bits == 14
                    && tile.channels == 4
                    && tile.width * 4 == width
                    && tile.height == out.len() / width
                    && tile.tables.iter().all(|t| t == &tile.tables[0]),
                "unsupported Canon JPEG layout"
            );
            let mut stream = SensorStream::new(&tile.data, &tile.tables[0])?;
            let mut first = [1 << 13; 4];
            canon_slices(layout, width, out, cancelled, |row| {
                decode_row(row, &mut first, 16383, |_| stream.delta())
            })?;
            Ok(1)
        }
        5 => {
            let (tw, th) = (layout.tile_width as usize, layout.tile_height as usize);
            ensure!(
                (1..=1024).contains(&tw) && (1..=1024).contains(&th) && tw.is_multiple_of(2),
                "unsupported DNG tile size"
            );
            let count = width.div_ceil(tw) * (out.len() / width).div_ceil(th);
            // In the tiled TIFF directory these two offsets locate the LONG
            // arrays for TileOffsets and TileByteCounts respectively.
            ensure!(
                (2..=16384).contains(&count)
                    && u64::from(layout.offset) + 4 * count as u64 == u64::from(layout.bytes),
                "unsupported DNG tile directory"
            );
            let directory = read(layout.offset, 8 * count)?;
            let t = Tiff {
                data: &directory,
                little: true,
            };
            let first = t.u32(0)?;
            let mut end = first as usize;
            let mut ranges = Vec::with_capacity(count);
            for i in 0..count {
                let start = t.u32(4 * i)? as usize;
                let len = t.u32(4 * (count + i))? as usize;
                ensure!(
                    start >= end && start - end <= 4096 && len > 0 && len <= tw * th * 8 + 65536,
                    "unsupported DNG tile order or length"
                );
                end = start.checked_add(len).context("DNG tile end overflow")?;
                ranges.push(start - first as usize..end - first as usize);
            }
            let data = read(first, end - first as usize)?;
            let nx = width.div_ceil(tw);
            crate::raw_parallel::bands(out, width, th, |y, band| {
                let mut cache = Tables::new();
                for (i, range) in ranges[y / th * nx..][..nx].iter().enumerate() {
                    ensure!(!cancelled(), "cancelled DNG tile");
                    let tile = jpeg(&data[range.clone()], &mut cache, tw * th, true)?;
                    ensure!(
                        tile.channels == 2
                            && tile.width * 2 == tw
                            && tile.height == th
                            && tile.bits == 16,
                        "unsupported Bayer DNG tile"
                    );
                    let values = decode_tile(&tile, cancelled)?;
                    let x = i * tw;
                    let n = tw.min(width - x);
                    for (src, dst) in values.chunks_exact(tw).zip(band.chunks_exact_mut(width)) {
                        dst[x..x + n].copy_from_slice(&src[..n]);
                    }
                }
                Ok(())
            })?;
            Ok(count)
        }
        _ => anyhow::bail!("unknown Bayer stream"),
    }
}

// NEF and sliced CR2 use one DC table for millions of consecutive samples.
// Cache total bits consumed and the payload mask together, so the next bit
// position is available immediately after the primary lookup.
struct SensorStream<'a> {
    data: &'a [u8],
    table: &'a [u32],
    codes: Vec<u32>,
    position: usize,
}

impl<'a> SensorStream<'a> {
    fn new(data: &'a [u8], table: &'a [u32]) -> Result<Self> {
        let primary = table.get(..4096).context("short sensor Huffman table")?;
        let codes = primary
            .iter()
            .map(|&code| {
                let prefix = code >> 8;
                let bits = code & 255;
                if (1..=12).contains(&prefix) && bits < 16 {
                    ((prefix + bits) << 16) | ((1 << bits) - 1)
                } else {
                    // Secondary tables, category 16 and invalid codes retain
                    // the ordinary JPEG reader's exact semantics.
                    0
                }
            })
            .collect();
        Ok(Self {
            data,
            table,
            codes,
            position: 0,
        })
    }

    // Keep secondary-code handling out of the per-component decode loop.
    #[cold]
    #[inline(never)]
    fn uncommon(&mut self) -> Result<u16> {
        super::difference(self.data, &mut self.position, self.table)
    }

    #[inline(always)]
    fn delta(&mut self) -> Result<u16> {
        let word = super::bit_window(self.data, self.position);
        let code = self.codes[(word >> 20) as usize];
        if code == 0 {
            return self.uncommon();
        }
        let length = code >> 16;
        self.position += length as usize;
        ensure!(
            self.position <= self.data.len() * 8,
            "truncated sensor stream"
        );
        let mask = code & 65535;
        let value = (word >> (32 - length)) & mask;
        let bias = if value <= mask / 2 { mask } else { 0 };
        Ok(value.wrapping_sub(bias) as u16)
    }
}

fn nikon(
    data: &[u8],
    mut first: [[u16; 2]; 2],
    width: usize,
    out: &mut [u16],
    cancelled: Cancel<'_>,
) -> Result<()> {
    // Nikon 14-bit lossless DC code lengths and categories, in DHT order.
    const DC_14: &[u8] = &[
        0, 0, 1, 4, 2, 2, 3, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 7, 6, 8, 5, 9, 4, 10, 3, 11, 12, 2, 0,
        1, 13, 14,
    ];
    let table = huffman(DC_14, &mut Tables::new())?;
    ensure!(
        width > 0 && out.len().is_multiple_of(width),
        "invalid Nikon rows"
    );
    let mut stream = SensorStream::new(data, &table)?;
    for (y, row) in out.chunks_exact_mut(width).enumerate() {
        ensure!(!cancelled(), "cancelled Nikon decode");
        decode_row(row, &mut first[y & 1], 16383, |_| stream.delta())?;
    }
    Ok(())
}

// Canon predictor state follows JPEG scan order across slice boundaries.
// Copy from a single scan row and preserve any unused tail across slices.
fn canon_slices(
    layout: Layout,
    width: usize,
    dst: &mut [u16],
    cancelled: Cancel<'_>,
    mut decode: impl FnMut(&mut [u16]) -> Result<()>,
) -> Result<()> {
    let (n, w, last) = (
        layout.slices as usize,
        layout.slice_width as usize,
        layout.last_width as usize,
    );
    ensure!(
        n > 0
            && w > 0
            && last > 0
            && n.checked_mul(w).and_then(|a| a.checked_add(last)) == Some(width)
            && !dst.is_empty()
            && dst.len().is_multiple_of(width),
        "invalid Canon slice layout"
    );
    let mut scan = vec![0; width];
    let mut cursor = width;
    for i in 0..=n {
        let step = if i == n { last } else { w };
        let x = i * w;
        for row in dst.chunks_exact_mut(width) {
            let mut line = &mut row[x..x + step];
            while !line.is_empty() {
                if cursor == width {
                    ensure!(!cancelled(), "cancelled Canon slice");
                    decode(&mut scan)?;
                    cursor = 0;
                }
                let count = line.len().min(width - cursor);
                line[..count].copy_from_slice(&scan[cursor..cursor + count]);
                cursor += count;
                line = &mut line[count..];
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensor_codes_match_jpeg_reader_at_every_bit_offset() {
        let mut table = vec![0; 4096];
        for prefix in 1..=12 {
            for category in 0..=16 {
                table.fill(prefix << 8 | category);
                let bytes = [0xe2, 0x00, 0xfd, 0xb5, 0x8b, 0x10, 0x31, 0x00];
                let mut stream = SensorStream::new(&bytes, &table).unwrap();
                for bit in 0..8 {
                    let mut expected = bit;
                    stream.position = bit;
                    let delta = super::super::difference(&bytes, &mut expected, &table).unwrap();
                    assert_eq!(stream.delta().unwrap(), delta);
                    assert_eq!(stream.position, expected);
                }
            }
        }
    }

    #[test]
    fn sensor_codes_handle_secondary_tables_and_truncated_payloads() {
        let mut table = vec![0; 4096 + 16];
        table[0] = 0x8000_0000 | 4096;
        table[4096] = 16 << 8 | 1;
        let mut stream = SensorStream::new(&[0, 0, 128], &table).unwrap();
        assert_eq!(stream.delta().unwrap(), 1);
        assert_eq!(stream.position, 17);
        assert!(SensorStream::new(&[0, 0], &table).unwrap().delta().is_err());
        table[0] = 1 << 8 | 8;
        assert!(SensorStream::new(&[0], &table).unwrap().delta().is_err());
        table[0] = 0;
        assert!(SensorStream::new(&[0; 4], &table).unwrap().delta().is_err());
        assert!(SensorStream::new(&[0; 4], &table[..3000]).is_err());
    }

    #[test]
    fn nikon_retains_four_predictors_and_rejects_short_or_invalid_rows() {
        // Category 1 has code 1111110. The next bit selects +1 or -1.
        let bytes = [0xfd, 0xfc, 0xfd, 0xfc].repeat(3);
        let seeds = [[10, 20], [30, 40]];
        let mut frame = [0; 12];
        nikon(&bytes, seeds, 4, &mut frame, &|| false).unwrap();
        assert_eq!(frame, [11, 19, 12, 18, 31, 39, 32, 38, 12, 18, 13, 17]);
        assert!(nikon(&bytes[..11], seeds, 4, &mut frame, &|| false).is_err());
        assert!(nikon(&bytes, [[0; 2]; 2], 4, &mut frame, &|| false).is_err());
        assert!(nikon(&bytes, seeds, 4, &mut frame, &|| true).is_err());
    }

    #[test]
    fn canon_remaps_the_short_final_slice_without_restarting_the_scan() {
        let mut layout = Layout {
            slices: 2,
            slice_width: 2,
            last_width: 1,
            ..Default::default()
        };
        let mut out = [0; 10];
        let input = std::array::from_fn::<_, 10, _>(|i| i as u16);
        let mut rows = input.chunks_exact(5);
        canon_slices(layout, 5, &mut out, &|| false, |row| {
            row.copy_from_slice(rows.next().unwrap());
            Ok(())
        })
        .unwrap();
        assert!(rows.next().is_none());
        assert_eq!(out, [0, 1, 4, 5, 8, 2, 3, 6, 7, 9]);
        assert!(canon_slices(layout, 5, &mut out, &|| true, |_| unreachable!()).is_err());
        layout.last_width = 2;
        assert!(canon_slices(layout, 5, &mut out, &|| false, |_| unreachable!()).is_err());
    }

    fn tile(delta: u8) -> Vec<u8> {
        // Two components, one sample per component per row, two rows.
        let mut bytes = vec![
            255, 216, 255, 195, 0, 14, 16, 0, 2, 0, 1, 2, 0, 17, 0, 1, 17, 0, 255, 196, 0, 20, 0, 1,
        ];
        bytes.extend([0; 15]);
        bytes.extend([1, 255, 218, 0, 10, 2, 0, 0, 1, 0, 1, 0, 0, delta, 255, 217]);
        bytes
    }

    #[test]
    fn dng_uses_separate_predictors_per_tile_and_crops_both_edges() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiles.bin");
        let size = tile(0).len() as u32;
        let mut bytes = vec![];
        for i in 0..4 {
            bytes.extend((32 + size * i).to_le_bytes());
        }
        for _ in 0..4 {
            bytes.extend(size.to_le_bytes());
        }
        for delta in [0x55, 0, 0, 0x55] {
            bytes.extend(tile(delta));
        }
        std::fs::write(&path, &bytes).unwrap();
        let layout = Layout {
            offset: 0,
            bytes: 16,
            tile_width: 2,
            tile_height: 2,
            ..Default::default()
        };
        let mut out = [0; 9];
        assert_eq!(unpack(&path, 5, layout, 3, &mut out, &|| false).unwrap(), 4);
        assert_eq!(
            out,
            [
                32769, 32769, 32767, 32770, 32770, 32766, 32767, 32767, 32769
            ]
        );
        assert!(unpack(&path, 5, layout, 3, &mut out, &|| true).is_err());
        bytes.pop();
        std::fs::write(&path, &bytes).unwrap();
        assert!(unpack(&path, 5, layout, 3, &mut out, &|| false).is_err());
        bytes[4..8].copy_from_slice(&32_u32.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        assert!(unpack(&path, 5, layout, 3, &mut out, &|| false).is_err());
    }

    #[test]
    fn jpeg_escapes_require_a_complete_nonempty_scan() {
        let mut bytes = tile(255);
        assert!(jpeg(&bytes, &mut Tables::new(), 4, true).is_err());
        bytes.insert(bytes.len() - 2, 0);
        assert_eq!(
            jpeg(&bytes, &mut Tables::new(), 4, true).unwrap().data,
            [255]
        );
        bytes.truncate(bytes.len() - 2);
        assert!(jpeg(&bytes, &mut Tables::new(), 4, true).is_err());
    }
}
