//! AVG32 `PACL` archive reader.

use std::path::Path;

use anyhow::{Context, Result, bail};

const HEADER_SIZE: usize = 0x20;
const ENTRY_SIZE: usize = 0x20;
const PACK_HEADER_SIZE: usize = 0x10;
const LZ_GROUP_TOKENS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaclEntry {
    pub name: String,
    pub offset: u32,
    pub packed_size: u32,
    pub unpacked_size: u32,
}

#[derive(Debug, Clone)]
pub struct PaclArchive {
    bytes: Vec<u8>,
    entries: Vec<PaclEntry>,
    offsets: Vec<usize>,
}

impl PaclArchive {
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let bytes = game_fs::read(path)
            .with_context(|| format!("failed to read AVG32 PACL archive {}", path.display()))?;
        Self::from_bytes(bytes)
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self> {
        if bytes.len() < HEADER_SIZE {
            bail!("avg32: PACL archive is smaller than its header");
        }
        if &bytes[..4] != b"PACL" {
            bail!("avg32: expected PACL archive magic");
        }

        let count = read_u32(&bytes, 0x10)? as usize;
        let table_end = HEADER_SIZE
            .checked_add(
                count
                    .checked_mul(ENTRY_SIZE)
                    .ok_or_else(|| anyhow::anyhow!("avg32: PACL entry table overflows"))?,
            )
            .ok_or_else(|| anyhow::anyhow!("avg32: PACL entry table overflows"))?;
        if table_end > bytes.len() {
            bail!("avg32: PACL entry table exceeds archive size");
        }

        let mut entries = Vec::with_capacity(count);
        for index in 0..count {
            let at = HEADER_SIZE + index * ENTRY_SIZE;
            let name_bytes = &bytes[at..at + 0x10];
            let name_end = name_bytes
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(name_bytes.len());
            if name_end == 0 {
                bail!("avg32: PACL entry {index} has an empty name");
            }
            let name = crate::nls::decode_name(&name_bytes[..name_end]);
            let offset = read_u32(&bytes, at + 0x10)?;
            let packed_size = read_u32(&bytes, at + 0x14)?;
            let unpacked_size = read_u32(&bytes, at + 0x18)?;
            if (offset as usize) < table_end {
                bail!("avg32: PACL entry {name} is outside archive data");
            }
            entries.push(PaclEntry {
                name,
                offset,
                packed_size,
                unpacked_size,
            });
        }

        let mut offsets: Vec<usize> = entries
            .iter()
            .filter(|entry| entry.packed_size != 0)
            .map(|entry| entry.offset as usize)
            .collect();
        offsets.sort_unstable();
        let archive = Self {
            bytes,
            entries,
            offsets,
        };
        for entry in &archive.entries {
            archive.packed_entry(entry)?;
        }
        Ok(archive)
    }

    pub fn entries(&self) -> &[PaclEntry] {
        &self.entries
    }

    pub fn entry(&self, name: &str) -> Option<&PaclEntry> {
        let find = |name: &str| {
            self.entries
                .iter()
                .find(|entry| entry.name.eq_ignore_ascii_case(name))
        };
        find(name).or_else(|| find(&crate::nls::sjis_fallback(name)?))
    }

    /// Reads an entry and expands its `PACK` payload when it is compressed.
    pub fn read(&self, name: &str) -> Result<Vec<u8>> {
        let entry = self
            .entry(name)
            .ok_or_else(|| anyhow::anyhow!("avg32: PACL entry {name:?} was not found"))?;
        self.read_entry(entry)
    }

    pub fn read_entry(&self, entry: &PaclEntry) -> Result<Vec<u8>> {
        let (packed, missing_padding) = self.packed_entry(entry)?;
        if entry.packed_size == entry.unpacked_size {
            return Ok(packed.to_vec());
        }
        if packed.len() < PACK_HEADER_SIZE || &packed[..4] != b"PACK" {
            bail!(
                "avg32: compressed PACL entry {} has no PACK header",
                entry.name
            );
        }
        let declared_unpacked = read_u32(packed, 8)? as usize;
        let declared_packed = read_u32(packed, 12)?;
        if declared_unpacked != entry.unpacked_size as usize || declared_packed != entry.packed_size
        {
            bail!("avg32: PACK sizes disagree with PACL entry {}", entry.name);
        }
        unpack_lz_stream(
            &packed[PACK_HEADER_SIZE..],
            declared_unpacked,
            missing_padding,
        )
        .with_context(|| format!("failed to decompress AVG32 PACL entry {}", entry.name))
    }

    fn packed_entry(&self, entry: &PaclEntry) -> Result<(&[u8], usize)> {
        let start = entry.offset as usize;
        let declared_end = start
            .checked_add(entry.packed_size as usize)
            .ok_or_else(|| anyhow::anyhow!("avg32: PACL entry {} range overflows", entry.name))?;
        let next = self.offsets.partition_point(|&offset| offset <= start);
        let limit = self.offsets.get(next).copied().unwrap_or(self.bytes.len());
        let end = declared_end.min(limit).min(self.bytes.len());
        let missing_padding = declared_end - end;
        // Some compressors count every slot in the final flag byte as a
        // literal, while writing only the bytes needed to finish the entry.
        if missing_padding != 0
            && (entry.packed_size == entry.unpacked_size
                || missing_padding >= LZ_GROUP_TOKENS
                || end.saturating_sub(start) < PACK_HEADER_SIZE)
        {
            bail!("avg32: PACL entry {} is outside archive data", entry.name);
        }
        let packed = self.bytes.get(start..end).ok_or_else(|| {
            anyhow::anyhow!("avg32: PACL entry {} is outside archive data", entry.name)
        })?;
        Ok((packed, missing_padding))
    }
}

/// Expands AVG32's MSB-first LZ stream.  It is also used for `PACK` payloads.
pub fn unpack_lz(input: &[u8], output_len: usize) -> Result<Vec<u8>> {
    unpack_lz_stream(input, output_len, 0)
}

fn unpack_lz_stream(input: &[u8], output_len: usize, missing_padding: usize) -> Result<Vec<u8>> {
    let mut input_at = 0usize;
    let mut output = Vec::with_capacity(output_len);
    let mut unused_literals = 0;

    while output.len() < output_len {
        let flags = *input
            .get(input_at)
            .ok_or_else(|| anyhow::anyhow!("avg32: LZ stream ended before flags"))?;
        input_at += 1;
        for bit in 0..LZ_GROUP_TOKENS {
            if output.len() == output_len {
                let unused = LZ_GROUP_TOKENS - bit;
                let mask = (1 << unused) - 1;
                if flags & mask == mask {
                    unused_literals = unused;
                }
                break;
            }
            if flags & (0x80 >> bit) != 0 {
                output.push(
                    *input
                        .get(input_at)
                        .ok_or_else(|| anyhow::anyhow!("avg32: LZ literal runs past input"))?,
                );
                input_at += 1;
                continue;
            }

            let lo = *input
                .get(input_at)
                .ok_or_else(|| anyhow::anyhow!("avg32: LZ match runs past input"))?;
            let hi = *input
                .get(input_at + 1)
                .ok_or_else(|| anyhow::anyhow!("avg32: LZ match runs past input"))?;
            input_at += 2;
            let token = u16::from_le_bytes([lo, hi]);
            let count = usize::from((token & 0x0f) + 2);
            let distance = usize::from(token >> 4) + 1;
            if distance > output.len() {
                bail!("avg32: LZ match refers before output start");
            }
            let remaining = output_len - output.len();
            if missing_padding != 0 && count > remaining {
                bail!("avg32: LZ match exceeds the declared output size");
            }
            for _ in 0..count.min(remaining) {
                let byte = output[output.len() - distance];
                output.push(byte);
            }
        }
    }
    if missing_padding != 0 && (input_at != input.len() || missing_padding != unused_literals) {
        bail!("avg32: PACK truncation does not match unused final literals");
    }
    Ok(output)
}

fn read_u32(bytes: &[u8], at: usize) -> Result<u32> {
    let slice = bytes
        .get(at..at + 4)
        .ok_or_else(|| anyhow::anyhow!("avg32: truncated u32 at {at:#x}"))?;
    Ok(u32::from_le_bytes(
        slice.try_into().expect("slice has four bytes"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pacl(entries: &[(&str, u32, u32, &[u8])]) -> Vec<u8> {
        let mut bytes = vec![0u8; HEADER_SIZE + entries.len() * ENTRY_SIZE];
        bytes[..4].copy_from_slice(b"PACL");
        bytes[0x10..0x14].copy_from_slice(&(entries.len() as u32).to_le_bytes());
        for (index, &(name, packed, unpacked, payload)) in entries.iter().enumerate() {
            let at = HEADER_SIZE + index * ENTRY_SIZE;
            let offset = bytes.len() as u32;
            bytes[at..at + name.len()].copy_from_slice(name.as_bytes());
            bytes[at + 0x10..at + 0x14].copy_from_slice(&offset.to_le_bytes());
            bytes[at + 0x14..at + 0x18].copy_from_slice(&packed.to_le_bytes());
            bytes[at + 0x18..at + 0x1c].copy_from_slice(&unpacked.to_le_bytes());
            bytes.extend_from_slice(payload);
        }
        bytes
    }

    fn pack(payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0u8; PACK_HEADER_SIZE];
        bytes[..4].copy_from_slice(b"PACK");
        bytes[8..12].copy_from_slice(&3u32.to_le_bytes());
        bytes[12..16].copy_from_slice(&25u32.to_le_bytes());
        bytes.extend_from_slice(payload);
        bytes
    }

    #[test]
    fn unpack_lz_supports_literals_and_overlapping_matches() {
        // Five literals (HELLO), then a five-byte match from five bytes back.
        let bytes = [0b1111_1000, b'H', b'E', b'L', b'L', b'O', 0x43, 0x00];
        assert_eq!(unpack_lz(&bytes, 10).unwrap(), b"HELLOHELLO");
    }

    #[test]
    fn parses_and_reads_a_pacl_archive() {
        let bytes = pacl(&[("A.TXT", 3, 3, b"yes")]);
        let archive = PaclArchive::from_bytes(bytes).unwrap();
        assert_eq!(archive.read("a.txt").unwrap(), b"yes");
    }

    #[test]
    fn reads_packs_with_omitted_final_literals() {
        let bytes = pacl(&[
            ("A.TXT", 25, 3, &pack(b"\xffabc")),
            ("B.TXT", 25, 3, &pack(b"\xffdef")),
        ]);
        let archive = PaclArchive::from_bytes(bytes).unwrap();
        assert_eq!(archive.read("A.TXT").unwrap(), b"abc");
        assert_eq!(archive.read("B.TXT").unwrap(), b"def");
    }

    #[test]
    fn rejects_truncation_within_the_output_and_at_nonliteral_flags() {
        for payload in [b"\xffab".as_slice(), b"\xe0abc", b"\xbfa\x01\x00"] {
            let bytes = pacl(&[("A.TXT", 25, 3, &pack(payload)), ("B.TXT", 3, 3, b"def")]);
            let archive = PaclArchive::from_bytes(bytes).unwrap();
            assert!(archive.read("A.TXT").is_err());
            assert_eq!(archive.read("B.TXT").unwrap(), b"def");
        }
    }

    #[test]
    fn requires_pack_sizes_to_match_the_table() {
        let mut payload = pack(b"\xffabc");
        payload[12..16].copy_from_slice(&20u32.to_le_bytes());
        let archive = PaclArchive::from_bytes(pacl(&[("A.TXT", 25, 3, &payload)])).unwrap();
        assert!(archive.read("A.TXT").is_err());
    }

    #[test]
    fn rejects_raw_entries_that_cross_the_next_entry_or_eof() {
        let truncated = ("A.TXT", 4, 4, b"abc".as_slice());
        assert!(PaclArchive::from_bytes(pacl(&[truncated])).is_err());
        assert!(PaclArchive::from_bytes(pacl(&[truncated, ("B.TXT", 3, 3, b"def")])).is_err());
    }
}
