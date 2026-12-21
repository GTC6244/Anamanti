//! The precomputed prompt embeddings the scorer compares each photo against (issue
//! #237).
//!
//! The MobileCLIP2-S0 **text** encoder is run once, offline, over an ordered list of
//! positive ("keep": landscapes, people, pets, events, …) then negative ("clutter":
//! receipts, documents, screenshots, …) prompts by
//! `anamanti-core/scripts/gen-photo-prompts.py`, which L2-normalizes each 512-d vector
//! and serializes them into the little-endian binary format parsed here. The Core
//! loads the file at boot and never ships it to the device; the model + this file are
//! gitignored and fetched/generated out of band.
//!
//! ## Binary format (all integers little-endian)
//! ```text
//! magic            : 4 bytes  = b"ACLP"
//! version          : u32      = 1
//! dim              : u32      (e.g. 512)
//! count            : u32      (total prompts)
//! positive_count   : u32      (leading `count` entries that are "keep" prompts)
//! vectors          : count * dim * f32   (each row an L2-normalized embedding)
//! ```

use anyhow::{bail, Context, Result};
use std::path::Path;

const MAGIC: &[u8; 4] = b"ACLP";
const VERSION: u32 = 1;
const HEADER_LEN: usize = 4 + 4 * 4;

/// The precomputed, L2-normalized prompt embeddings, positives first then negatives.
#[derive(Debug, Clone, PartialEq)]
pub struct PromptEmbeddings {
    /// Embedding dimensionality (512 for MobileCLIP2-S0).
    pub dim: usize,
    /// How many of the leading rows are positive ("keep") prompts.
    pub positive_count: usize,
    /// `count * dim` f32s, row-major; each `dim`-length row is already L2-normalized.
    pub vectors: Vec<f32>,
}

impl PromptEmbeddings {
    /// Total number of prompts (positives + negatives).
    pub fn count(&self) -> usize {
        if self.dim == 0 {
            0
        } else {
            self.vectors.len() / self.dim
        }
    }

    /// The `i`-th prompt embedding row.
    pub fn row(&self, i: usize) -> &[f32] {
        &self.vectors[i * self.dim..(i + 1) * self.dim]
    }

    /// Parse the little-endian binary format (see the module docs).
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < HEADER_LEN {
            bail!("prompt embeddings file too short ({} bytes)", bytes.len());
        }
        if &bytes[0..4] != MAGIC {
            bail!("prompt embeddings: bad magic (expected ACLP)");
        }
        let u32_at = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap());
        let version = u32_at(4);
        if version != VERSION {
            bail!("prompt embeddings: unsupported version {version}");
        }
        let dim = u32_at(8) as usize;
        let count = u32_at(12) as usize;
        let positive_count = u32_at(16) as usize;
        if dim == 0 || count == 0 {
            bail!("prompt embeddings: empty (dim={dim}, count={count})");
        }
        if positive_count == 0 || positive_count >= count {
            bail!(
                "prompt embeddings: positive_count {positive_count} must be in 1..{count} \
                 (need at least one positive and one negative prompt)"
            );
        }
        let want = HEADER_LEN + count * dim * 4;
        if bytes.len() != want {
            bail!(
                "prompt embeddings: expected {want} bytes for {count}x{dim} f32, got {}",
                bytes.len()
            );
        }
        let vectors: Vec<f32> = bytes[HEADER_LEN..]
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        Ok(Self {
            dim,
            positive_count,
            vectors,
        })
    }

    /// Load and parse the embeddings file at `path`.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let bytes = std::fs::read(path)
            .with_context(|| format!("reading prompt embeddings {}", path.display()))?;
        Self::parse(&bytes).with_context(|| format!("parsing prompt embeddings {}", path.display()))
    }
}

#[cfg(test)]
pub(super) fn serialize(emb: &PromptEmbeddings) -> Vec<u8> {
    let count = emb.count() as u32;
    let mut out = Vec::with_capacity(HEADER_LEN + emb.vectors.len() * 4);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&(emb.dim as u32).to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&(emb.positive_count as u32).to_le_bytes());
    for v in &emb.vectors {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> PromptEmbeddings {
        PromptEmbeddings {
            dim: 2,
            positive_count: 1,
            // one positive, two negatives (each already unit-norm)
            vectors: vec![1.0, 0.0, 0.0, 1.0, 0.70710677, 0.70710677],
        }
    }

    #[test]
    fn round_trips_through_the_binary_format() {
        let emb = sample();
        let bytes = serialize(&emb);
        let back = PromptEmbeddings::parse(&bytes).expect("parse");
        assert_eq!(back, emb);
        assert_eq!(back.count(), 3);
        assert_eq!(back.row(1), &[0.0, 1.0]);
    }

    #[test]
    fn rejects_bad_magic_and_sizes() {
        assert!(PromptEmbeddings::parse(b"nope").is_err());
        let mut bytes = serialize(&sample());
        bytes.truncate(bytes.len() - 1);
        assert!(PromptEmbeddings::parse(&bytes).is_err());
    }

    #[test]
    fn rejects_all_positive_or_all_negative() {
        let emb = PromptEmbeddings {
            dim: 2,
            positive_count: 3,
            vectors: vec![1.0, 0.0, 0.0, 1.0, 1.0, 0.0],
        };
        assert!(PromptEmbeddings::parse(&serialize(&emb)).is_err());
    }
}
