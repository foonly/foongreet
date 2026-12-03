//! Loader for Linux console fonts (PSF1/PSF2, optionally gzipped).

use std::{collections::HashMap, fs, io::Read, path::Path};

pub struct Font {
    pub width: usize,
    pub height: usize,
    bytes_per_row: usize,
    bytes_per_glyph: usize,
    count: usize,
    glyphs: Vec<u8>,
    map: HashMap<char, usize>,
}

impl Font {
    pub fn load(path: &Path) -> Result<Font, String> {
        let raw = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Self::from_bytes(&raw).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn from_bytes(raw: &[u8]) -> Result<Font, String> {
        let decompressed;
        let data = if raw.starts_with(&[0x1f, 0x8b]) {
            let mut out = Vec::new();
            flate2::read::GzDecoder::new(raw)
                .read_to_end(&mut out)
                .map_err(|e| e.to_string())?;
            decompressed = out;
            &decompressed[..]
        } else {
            raw
        };

        if data.starts_with(&[0x36, 0x04]) {
            parse_psf1(data)
        } else if data.starts_with(&[0x72, 0xb5, 0x4a, 0x86]) {
            parse_psf2(data)
        } else {
            Err("not a PSF font".into())
        }
    }

    /// Returns the bitmap rows for `c`, falling back to '?'.
    pub fn glyph(&self, c: char) -> &[u8] {
        let idx = self
            .map
            .get(&c)
            .or_else(|| self.map.get(&'?'))
            .copied()
            .unwrap_or(0);
        let start = idx * self.bytes_per_glyph;
        &self.glyphs[start..start + self.bytes_per_glyph]
    }

    pub fn pixel(&self, glyph: &[u8], x: usize, y: usize) -> bool {
        glyph[y * self.bytes_per_row + x / 8] & (0x80 >> (x % 8)) != 0
    }

    fn identity_map(&mut self) {
        for i in 0..self.count.min(256) {
            self.map.insert(char::from(i as u8), i);
        }
    }
}

fn parse_psf1(d: &[u8]) -> Result<Font, String> {
    if d.len() < 4 {
        return Err("truncated header".into());
    }
    let mode = d[2];
    let height = d[3] as usize;
    if height == 0 {
        return Err("zero glyph height".into());
    }
    let count: usize = if mode & 1 != 0 { 512 } else { 256 };
    let end = count
        .checked_mul(height)
        .and_then(|n| 4usize.checked_add(n))
        .ok_or("font too large")?;
    if d.len() < end {
        return Err("truncated glyph data".into());
    }
    let mut font = Font {
        width: 8,
        height,
        bytes_per_row: 1,
        bytes_per_glyph: height,
        count,
        glyphs: d[4..end].to_vec(),
        map: HashMap::new(),
    };

    if mode & 0x06 != 0 {
        // Unicode table: per glyph, u16 LE codepoints, 0xFFFE starts a
        // combining sequence (skipped), 0xFFFF ends the entry.
        let mut glyph = 0;
        let mut in_seq = false;
        for &pair in d[end..].as_chunks::<2>().0 {
            if glyph >= font.count {
                break;
            }
            match u16::from_le_bytes([pair[0], pair[1]]) {
                0xFFFF => {
                    glyph += 1;
                    in_seq = false;
                }
                0xFFFE => in_seq = true,
                cp if !in_seq => {
                    if let Some(c) = char::from_u32(cp as u32) {
                        font.map.entry(c).or_insert(glyph);
                    }
                }
                _ => {}
            }
        }
    } else {
        font.identity_map();
    }
    Ok(font)
}

fn parse_psf2(d: &[u8]) -> Result<Font, String> {
    if d.len() < 32 {
        return Err("truncated header".into());
    }
    let u = |i: usize| u32::from_le_bytes(d[i..i + 4].try_into().unwrap()) as usize;
    let (header, flags, count, charsize, height, width) = (u(8), u(12), u(16), u(20), u(24), u(28));
    if header < 32 || width == 0 || height == 0 || count == 0 {
        return Err("invalid font header".into());
    }
    let bytes_per_row = width.div_ceil(8);
    let min_charsize = height.checked_mul(bytes_per_row).ok_or("font too large")?;
    if charsize < min_charsize {
        return Err("charsize smaller than glyph bitmap".into());
    }
    let end = count
        .checked_mul(charsize)
        .and_then(|n| header.checked_add(n))
        .ok_or("font too large")?;
    if d.len() < end {
        return Err("truncated glyph data".into());
    }
    let mut font = Font {
        width,
        height,
        bytes_per_row,
        bytes_per_glyph: charsize,
        count,
        glyphs: d[header..end].to_vec(),
        map: HashMap::new(),
    };

    if flags & 1 != 0 {
        // Unicode table: per glyph, UTF-8 strings, 0xFE starts a sequence
        // (skipped), 0xFF ends the entry.
        for (glyph, entry) in d[end..].split(|&b| b == 0xFF).take(font.count).enumerate() {
            let singles = entry.split(|&b| b == 0xFE).next().unwrap_or(&[]);
            for c in String::from_utf8_lossy(singles).chars() {
                font.map.entry(c).or_insert(glyph);
            }
        }
    } else {
        font.identity_map();
    }
    Ok(font)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn psf2(header: u32, flags: u32, count: u32, charsize: u32, height: u32, width: u32, body: &[u8]) -> Vec<u8> {
        let mut out = vec![0x72, 0xb5, 0x4a, 0x86, 0, 0, 0, 0];
        for v in [header, flags, count, charsize, height, width] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn psf1_rejects_malformed_and_clamps_unicode() {
        assert!(Font::from_bytes(&[0x36, 0x04]).is_err());
        assert!(Font::from_bytes(&[0x36, 0x04, 0x00]).is_err());
        assert!(Font::from_bytes(&[0x36, 0x04, 0x00, 0x00]).is_err());

        // Valid PSF1 (256 glyphs, height 1) with an extra out-of-range unicode entry.
        let mut data = vec![0x36, 0x04, 0x02, 1];
        data.resize(4 + 256, 0);
        for _ in 0..256 {
            data.extend_from_slice(&0xFFFFu16.to_le_bytes());
        }
        // Entry for glyph 256 (out of bounds): map 'X' -> should be ignored.
        data.extend_from_slice(&(b'X' as u16).to_le_bytes());
        data.extend_from_slice(&0xFFFFu16.to_le_bytes());
        let font = Font::from_bytes(&data).unwrap();
        assert_eq!(font.glyph('X').len(), 1);
    }

    #[test]
    fn psf2_rejects_malformed_and_clamps_unicode() {
        assert!(Font::from_bytes(&psf2(16, 0, 1, 16, 16, 8, &[0; 16])).is_err());
        assert!(Font::from_bytes(&psf2(32, 0, 0, 16, 16, 8, &[])).is_err());
        assert!(Font::from_bytes(&psf2(32, 0, 1, 16, 0, 8, &[0; 16])).is_err());
        assert!(Font::from_bytes(&psf2(32, 0, 1, 16, 16, 0, &[0; 16])).is_err());
        assert!(Font::from_bytes(&psf2(32, 0, 1, 8, 16, 8, &[0; 8])).is_err());
        assert!(Font::from_bytes(&psf2(32, 0, u32::MAX, u32::MAX, 1, 8, &[])).is_err());

        // Valid 1-glyph PSF2 with an extra unicode entry for glyph 1 (OOB).
        let mut body = vec![0u8; 16];
        body.extend_from_slice(b"A\xffB\xff");
        let font = Font::from_bytes(&psf2(32, 1, 1, 16, 16, 8, &body)).unwrap();
        assert_eq!(font.glyph('A').len(), 16);
        assert_eq!(font.glyph('B').len(), 16);
    }
}
