//! External postings start with an absolute ID. Positive deltas leave the
//! single byte 0 available as an escape for a packed block in CODERGP5 and CODERGP6.
use super::{read_varint, write_varint};
use anyhow::{Context, Result, bail};
use std::io::Write;

pub(super) const COUNT: usize = 16;
const BUFFER_BYTES: usize = 64 * 1024;

pub(super) struct Encoder {
    output: Vec<u8>,
    deltas: Vec<u32>,
}

impl Encoder {
    pub(super) fn new() -> Self {
        Self {
            output: Vec::with_capacity(BUFFER_BYTES),
            deltas: Vec::with_capacity(COUNT),
        }
    }

    pub(super) fn write_list(
        &mut self,
        writer: &mut impl Write,
        (key, first): (u32, u32),
        next: &mut Option<(u32, u32)>,
        records: &mut impl Iterator<Item = Result<(u32, u32)>>,
    ) -> Result<u64> {
        self.output.clear();
        write_varint(first.into(), &mut self.output);
        let mut written = 0;
        let mut previous = first;
        while let Some((hash, id)) = *next {
            if hash != key {
                break;
            }
            if id <= previous {
                bail!("posting IDs are not strictly increasing");
            }
            self.deltas.push(id - previous);
            previous = id;
            *next = records.next().transpose()?;
            if self.deltas.len() == COUNT {
                self.flush_block();
                // Leave room for a whole block of five-byte u32 varints.
                if self.output.len() > BUFFER_BYTES - 5 * COUNT {
                    writer.write_all(&self.output)?;
                    written += self.output.len() as u64;
                    self.output.clear();
                }
            }
        }
        self.flush_block();
        writer.write_all(&self.output)?;
        Ok(written + self.output.len() as u64)
    }

    fn flush_block(&mut self) {
        if self.deltas.len() != COUNT || !pack(&self.deltas, &mut self.output) {
            for &delta in &self.deltas {
                write_varint(delta.into(), &mut self.output);
            }
        }
        self.deltas.clear();
    }
}

fn pack(deltas: &[u32], output: &mut Vec<u8>) -> bool {
    // Subtract one so a run of consecutive IDs needs no payload.
    let max = *deltas.iter().max().unwrap();
    let width = u32::BITS - (max - 1).leading_zeros();
    if width == 32 {
        return false;
    }
    let packed_bytes = 2 + COUNT * width as usize / 8;
    if packed_bytes >= COUNT {
        let varint_bytes: usize = deltas.iter().map(|d| (d.ilog2() / 7 + 1) as usize).sum();
        if packed_bytes >= varint_bytes {
            return false;
        }
    }
    output.extend_from_slice(&[0, width as u8]);
    let mut bits = 0u64;
    let mut used = 0;
    for &delta in deltas {
        bits |= u64::from(delta - 1) << used;
        used += width;
        while used >= 8 {
            output.push(bits as u8);
            bits >>= 8;
            used -= 8;
        }
    }
    true
}

#[derive(Default)]
pub(super) struct Decoder<'a> {
    bytes: &'a [u8],
    block_len: u8,
    previous: Option<u32>,
    remaining: u8,
    width: u8,
    bits: u64,
    available: u8,
}

impl<'a> Decoder<'a> {
    pub(super) fn new(bytes: &'a [u8], block_len: u8) -> Self {
        Self {
            bytes,
            block_len,
            ..Self::default()
        }
    }

    pub(super) fn next_id(&mut self) -> Result<Option<u32>> {
        if self.remaining == 0 {
            let Some(&byte) = self.bytes.first() else {
                return Ok(None);
            };
            if byte != 0 || self.previous.is_none() || self.block_len == 0 {
                let value = u32::try_from(read_varint(&mut self.bytes)?)
                    .context("invalid posting delta")?;
                return self.advance(value);
            }
            let [_, width, rest @ ..] = self.bytes else {
                bail!("truncated packed posting header");
            };
            if *width > 31 || rest.len() < usize::from(self.block_len) * usize::from(*width) / 8 {
                bail!("invalid packed posting block");
            }
            self.bytes = rest;
            self.width = *width;
            self.remaining = self.block_len;
        }
        // Each block consumes a whole number of bytes, including width 0.
        while self.available < self.width {
            self.bits |= u64::from(self.bytes[0]) << self.available;
            self.available += 8;
            self.bytes = &self.bytes[1..];
        }
        let delta = (self.bits as u32 & ((1u32 << self.width) - 1)) + 1;
        self.bits >>= self.width;
        self.available -= self.width;
        self.remaining -= 1;
        self.advance(delta)
    }

    fn advance(&mut self, delta: u32) -> Result<Option<u32>> {
        let id = match self.previous {
            Some(previous) => previous
                .checked_add(delta)
                .filter(|&id| id > previous)
                .context("invalid or overflowing posting delta")?,
            None => delta,
        };
        self.previous = Some(id);
        Ok(self.previous)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(deltas: &[u32]) -> Vec<u8> {
        let mut ids = vec![0u32];
        for delta in deltas {
            ids.push(ids.last().unwrap() + delta);
        }
        let mut records = ids.iter().skip(1).map(|&id| Ok((7, id)));
        let mut next = records.next().transpose().unwrap();
        let mut bytes = Vec::new();
        let len = Encoder::new()
            .write_list(&mut bytes, (7, 0), &mut next, &mut records)
            .unwrap();
        assert_eq!(len, bytes.len() as u64);
        let mut decoder = Decoder::new(&bytes, COUNT as u8);
        for id in ids {
            assert_eq!(decoder.next_id().unwrap(), Some(id));
        }
        assert_eq!(decoder.next_id().unwrap(), None);
        bytes
    }

    #[test]
    fn consecutive_ids_and_short_tails() {
        assert_eq!(round_trip(&[1; COUNT - 1]).len(), COUNT);
        assert_eq!(round_trip(&[1; COUNT]), [0, 0, 0]);
        assert_eq!(round_trip(&[1; COUNT + 1]), [0, 0, 0, 1]);
    }

    #[test]
    fn mixed_blocks_use_varints_when_packing_costs_more() {
        let mut deltas = vec![1; COUNT * 3];
        deltas[0] = 5;
        deltas[COUNT] = 16_384;
        deltas[2 * COUNT..].fill(256);
        let bytes = round_trip(&deltas);
        assert_eq!(&bytes[..4], &[0, 0, 3, 4]);
        let second = 3 + COUNT * 3 / 8;
        assert_eq!(&bytes[second..second + 3], &[128, 128, 1]);
        let third = second + COUNT + 2;
        assert_eq!(&bytes[third..third + 2], &[0, 8]);
        assert_eq!(bytes.len(), third + 2 + COUNT);
    }

    #[test]
    fn varying_widths_round_trip_across_byte_boundaries() {
        for width in 1..=24 {
            let deltas: Vec<_> = (0..COUNT as u32)
                .map(|i| (1 << width) - (i % (1 << (width - 1))))
                .collect();
            let bytes = round_trip(&deltas);
            assert_eq!(&bytes[..3], &[0, 0, width]);
        }
    }

    #[test]
    fn keep_varints_when_header_cancels_savings() {
        let bytes = round_trip(&[127; 16]);
        assert_eq!(&bytes[1..], &[127; 16]);
    }

    #[test]
    fn invalid_blocks_and_overflow_are_errors() {
        for bytes in [
            &[0, 0][..],
            &[0, 0, 32],
            &[0, 0, 1, 1],
            &[255, 255, 255, 255, 15, 0, 0],
        ] {
            let mut decoder = Decoder::new(bytes, COUNT as u8);
            decoder.next_id().unwrap();
            assert!(decoder.next_id().is_err());
        }
        let mut legacy = Decoder::new(&[0, 0, 0], 0);
        assert_eq!(legacy.next_id().unwrap(), Some(0));
        assert!(legacy.next_id().is_err());
    }
}
