//! Segment-local omissions. A false positive can only widen a candidate set.
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::io::Write;

use super::Segment;

// Keep the same dimensions across segments so compaction can union filters.
const BYTES: usize = 8192;
const DIGEST: usize = 32;

#[derive(Default, Clone)]
pub struct Omissions(Vec<u8>);

impl Omissions {
    // Gram hashes are already distributed across the u32 key space.
    fn positions(key: u32) -> impl Iterator<Item = usize> {
        let step = (key >> 16) | 1;
        (0..4).map(move |i| (key.wrapping_add(i * step) as usize) % (BYTES * 8))
    }

    fn insert(&mut self, key: u32) {
        if self.0.is_empty() {
            self.0.resize(BYTES, 0);
        }
        for bit in Self::positions(key) {
            self.0[bit / 8] |= 1 << (bit % 8);
        }
    }

    pub(super) fn contains(&self, key: u32) -> bool {
        !self.0.is_empty()
            && Self::positions(key).all(|bit| self.0[bit / 8] & (1 << (bit % 8)) != 0)
    }

    pub(super) fn union(&mut self, other: &Self) {
        if self.0.is_empty() {
            self.0.clone_from(&other.0);
        } else {
            for (a, b) in self.0.iter_mut().zip(&other.0) {
                *a |= b;
            }
        }
    }

    pub(super) fn append(&self, writer: &mut impl Write) -> Result<()> {
        if !self.0.is_empty() {
            writer.write_all(&self.0)?;
            writer.write_all(&Sha256::digest(&self.0))?;
        }
        Ok(())
    }

    pub(super) fn read(lookup: &[u8]) -> Result<(Self, usize)> {
        if !lookup.starts_with(super::FILTERED_MAGIC) {
            return Ok((Self::default(), lookup.len()));
        }
        ensure!(
            lookup.len() >= super::HEADER_SIZE + BYTES + DIGEST,
            "truncated omission filter"
        );
        let end = lookup.len() - BYTES - DIGEST;
        let (bits, checksum) = lookup[end..].split_at(BYTES);
        ensure!(
            Sha256::digest(bits)[..] == *checksum,
            "invalid omission filter"
        );
        Ok((Self(bits.to_vec()), end))
    }

    pub(super) fn magic(&self) -> &'static [u8] {
        if self.0.is_empty() {
            super::LOOKUP_MAGIC
        } else {
            super::FILTERED_MAGIC
        }
    }
}

/// Count distinct IDs after deduplication against the entire snapshot size.
pub struct Frequency {
    limit: usize,
    pub(super) inherited: Omissions,
}

impl Frequency {
    pub fn new(files: usize) -> Self {
        Self {
            limit: (files / 4).max(32),
            inherited: Omissions::default(),
        }
    }

    pub fn merging(files: usize, inputs: &[Segment]) -> Self {
        let mut policy = Self::new(files);
        for segment in inputs {
            policy.inherited.union(&segment.omissions);
        }
        policy
    }

    pub(super) fn omit(&self, key: u32, count: usize, omitted: &mut Omissions) -> bool {
        if count > self.limit || self.inherited.contains(key) {
            omitted.insert(key);
            true
        } else {
            false
        }
    }

    /// Compact the sorted slice in place so the direct writer knows its key count.
    pub fn retain(&self, records: &mut Vec<(u32, u32)>) -> (u64, Omissions) {
        let mut omitted = Omissions::default();
        let (mut start, mut kept, mut keys) = (0, 0, 0);
        while start < records.len() {
            let key = records[start].0;
            let mut end = start + 1;
            while end < records.len() && records[end].0 == key {
                end += 1;
            }
            if !self.omit(key, end - start, &mut omitted) {
                if start != kept {
                    records.copy_within(start..end, kept);
                }
                kept += end - start;
                keys += 1;
            }
            start = end;
        }
        records.truncate(kept);
        (keys, omitted)
    }
}
