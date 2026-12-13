//! L5 keeps the L4 directory stride. The low count byte holds 1..=128;
//! the high byte is zero for tagged varints or 1 + the inline ID width.
use super::{BLOCK_SIZE, read_varint, write_varint};
use anyhow::{Context, Result, bail};

fn varint_len(value: u64) -> usize {
    ((value | 1).ilog2() / 7 + 1) as usize
}

/// Keys and external lengths stay in scan order. A bitmap and dense array
/// precede that stream only when they save space (including byte padding).
pub(super) fn encode(entries: &[(u32, u64)], out: &mut Vec<u8>) -> u8 {
    let mut external = 0u128;
    let mut largest = 0;
    let mut tagged_bytes = 0;
    let mut length_bytes = 0;
    for (i, &(_, value)) in entries.iter().enumerate() {
        tagged_bytes += varint_len(value);
        if value & 1 == 0 {
            largest = largest.max(value >> 1);
        } else {
            external |= 1 << i;
            length_bytes += varint_len(value >> 1);
        }
    }
    let width = (u64::BITS - largest.leading_zeros()) as usize;
    let bitmap_bytes = entries.len().div_ceil(8);
    let count = entries.len() - external.count_ones() as usize;
    let packed = bitmap_bytes + (count * width).div_ceil(8) + length_bytes < tagged_bytes;
    out.clear();
    if packed {
        out.extend_from_slice(&external.to_le_bytes()[..bitmap_bytes]);
        let mut bits = 0u64;
        let mut used = 0;
        for &(_, value) in entries {
            if value & 1 == 0 {
                bits |= (value >> 1) << used;
                used += width;
                while used >= 8 {
                    out.push(bits as u8);
                    bits >>= 8;
                    used -= 8;
                }
            }
        }
        if used != 0 {
            out.push(bits as u8);
        }
    }
    let mut previous = entries[0].0;
    for (i, &(key, value)) in entries.iter().enumerate() {
        if i != 0 {
            write_varint(u64::from(key - previous), out);
        }
        previous = key;
        if !packed {
            write_varint(value, out);
        } else if value & 1 != 0 {
            write_varint(value >> 1, out);
        }
    }
    if packed { width as u8 + 1 } else { 0 }
}

#[derive(Default)]
pub(super) struct Stream<'a> {
    pub(super) bytes: &'a [u8],
    ids: &'a [u8],
    external: u128,
    tag: u8,
    bit: usize,
}

impl<'a> Stream<'a> {
    pub(super) fn new(bytes: &'a [u8], count: usize, tag: u8) -> Result<Self> {
        if !(1..=BLOCK_SIZE).contains(&count) || tag > 33 {
            bail!("invalid lookup count or width");
        }
        if tag == 0 {
            return Ok(Self {
                bytes,
                ..Self::default()
            });
        }
        let (bitmap, rest) = bytes
            .split_at_checked(count.div_ceil(8))
            .context("truncated lookup bitmap")?;
        let mut raw = [0; 16];
        raw[..bitmap.len()].copy_from_slice(bitmap);
        let external = u128::from_le_bytes(raw);
        if count < BLOCK_SIZE && external >> count != 0 {
            bail!("invalid lookup bitmap padding");
        }
        let inline = count - external.count_ones() as usize;
        let bits = inline * usize::from(tag - 1);
        let (ids, bytes) = rest
            .split_at_checked(bits.div_ceil(8))
            .context("truncated inline IDs")?;
        Ok(Self {
            bytes,
            ids,
            external,
            tag,
            bit: 0,
        })
    }

    /// Return the usual tagged descriptor. For keys below the search
    /// target only the external lengths matter, so skip unpacking IDs.
    pub(super) fn descriptor(&mut self, need_id: bool) -> Result<u64> {
        if self.tag == 0 {
            return read_varint(&mut self.bytes);
        }
        let external = self.external & 1 != 0;
        self.external >>= 1;
        if external {
            let len = read_varint(&mut self.bytes)?;
            if len == 0 || len > u64::MAX >> 1 {
                bail!("invalid external posting length");
            }
            return Ok((len << 1) | 1);
        }
        let width = usize::from(self.tag - 1);
        let start = self.bit;
        self.bit += width;
        if !need_id || width == 0 {
            return Ok(0);
        }
        // At most five bytes for an unaligned u32. new() checked the
        // entire array and callers consume exactly one descriptor per key.
        let bytes = &self.ids[start / 8..self.bit.div_ceil(8)];
        let mut word = [0; 8];
        word[..bytes.len()].copy_from_slice(bytes);
        let id = (u64::from_le_bytes(word) >> (start % 8)) & ((1 << width) - 1);
        Ok(id << 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(values: &[u64], expected_tag: u8) {
        let entries: Vec<_> = values
            .iter()
            .enumerate()
            .map(|(i, &value)| (i as u32 * 251, value))
            .collect();
        let mut bytes = Vec::new();
        let tag = encode(&entries, &mut bytes);
        assert_eq!(tag, expected_tag);
        let mut stream = Stream::new(&bytes, entries.len(), tag).unwrap();
        for (i, &value) in values.iter().enumerate() {
            if i > 0 {
                assert_eq!(read_varint(&mut stream.bytes).unwrap(), 251);
            }
            assert_eq!(stream.descriptor(true).unwrap(), value);
        }
        assert!(stream.bytes.is_empty());
    }

    #[test]
    fn inline_widths_and_partial_blocks() {
        check(&[0; 9], 1);
        for width in [1, 3, 5, 10, 13, 17, 19, 24, 29, 31, 32] {
            let largest = (1u64 << width) - 1;
            let values: Vec<_> = (0..127)
                .map(|i| {
                    if i % 7 == 0 {
                        201
                    } else {
                        (largest - (i & (largest >> 1))) << 1
                    }
                })
                .collect();
            check(&values, width as u8 + 1);
        }
        // Removing the type tag makes each external length one byte shorter.
        check(&[201; 128], 1);
    }

    #[test]
    fn keep_varints_on_ties_and_outliers() {
        check(&[0], 0);
        let mut values = [2; 128];
        values[127] = u64::from(u32::MAX) << 1;
        check(&values, 0);
    }

    #[test]
    fn reject_invalid_width_bitmap_ids_and_lengths() {
        for (data, count, tag) in [
            (&[][..], 1, 34),
            (&[0], 9, 1),
            (&[2], 1, 1),
            (&[0, 0], 1, 10),
            (&[0; 17], 129, 1),
        ] {
            assert!(Stream::new(data, count, tag).is_err());
        }
        for data in [&[1][..], &[1, 0], &[1, 128]] {
            let mut stream = Stream::new(data, 1, 1).unwrap();
            assert!(stream.descriptor(true).is_err());
        }
    }
}
