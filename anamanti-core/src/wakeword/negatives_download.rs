//! The optional "extra training data": a slice of openWakeWord's precomputed
//! negative features (ACAV100M, ~2,000 hours of varied audio) plus its validation
//! set, downloaded once into `cache/acav/` and used by every later training run.
//!
//! Off unless a household turns it on in the admin console, because the data is
//! licensed **CC BY-NC-SA 4.0 (non-commercial)** and models trained with it are
//! marked as such. The full file is 17.3 GB; we fetch evenly spaced 64 MB ranges
//! (4 GB) for variety. The rows are the same `[16, 96]` float16 features
//! `features.rs` computes (upstream framing), so they're read in place.
//!
//! Downloads resume: finished blocks are recorded in `state.json`, and a block cut
//! short is fetched again from its start.

use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};

use super::store::{read_json, write_json};
use super::windows::{parse_npy_header, ROW_BYTES};

pub const TRAIN_URL: &str = "https://huggingface.co/datasets/davidscripka/openwakeword_features/resolve/main/openwakeword_features_ACAV100M_2000_hrs_16bit.npy";
pub const VALIDATION_URL: &str =
    "https://huggingface.co/datasets/davidscripka/openwakeword_features/resolve/main/validation_set_features.npy";
pub const LICENSE: &str = "CC BY-NC-SA 4.0 (non-commercial use only)";

/// How many evenly spaced pieces of the training file to fetch, and their size.
const BLOCKS: u64 = 64;
const BLOCK_ROWS: u64 = (64 * 1024 * 1024) / ROW_BYTES as u64;
/// One request may take this long (a 64 MB block on a slow link).
const BLOCK_TIMEOUT: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DownloadState {
    pub blocks_done: u64,
    pub total_rows: u64,
    /// Bytes of `.npy` header before the first row.
    pub header_len: u64,
    pub validation_done: bool,
}

/// Where the downloaded data lives and how far along it is.
pub struct ExtraData {
    dir: PathBuf,
}

impl ExtraData {
    pub fn new(cache_dir: &Path) -> Self {
        Self {
            dir: cache_dir.join("acav"),
        }
    }

    pub fn slice_path(&self) -> PathBuf {
        self.dir.join("slice.f16")
    }

    pub fn validation_path(&self) -> PathBuf {
        self.dir.join("validation.npy")
    }

    pub fn state(&self) -> DownloadState {
        read_json(&self.dir.join("state.json")).unwrap_or_default()
    }

    fn save(&self, s: &DownloadState) -> Result<()> {
        write_json(&self.dir.join("state.json"), s)
    }

    /// Everything downloaded.
    pub fn ready(&self) -> bool {
        let s = self.state();
        s.blocks_done == BLOCKS && s.validation_done
    }

    /// Bytes this download takes when finished.
    pub fn total_bytes() -> u64 {
        BLOCKS * BLOCK_ROWS * ROW_BYTES as u64 + 185 * 1024 * 1024
    }

    /// Bytes on disk now.
    pub fn bytes_on_disk(&self) -> u64 {
        [self.slice_path(), self.validation_path()]
            .iter()
            .filter_map(|p| fs::metadata(p).ok())
            .map(|m| m.len())
            .sum()
    }

    pub fn delete(&self) -> Result<()> {
        if self.dir.exists() {
            fs::remove_dir_all(&self.dir)?;
        }
        Ok(())
    }

    /// Fetch whatever is missing. `progress` gets 0..1; stops early (keeping what
    /// finished) when `cancel` is set.
    pub async fn download(
        &self,
        cancel: &AtomicBool,
        progress: &(dyn Fn(f32) + Sync),
    ) -> Result<()> {
        fs::create_dir_all(&self.dir)?;
        let mut state = self.state();
        if state.total_rows == 0 {
            let head = fetch_range(TRAIN_URL, 0, 4095).await?;
            let header = parse_npy_header(&head)
                .context("the downloaded data isn't in the expected format")?;
            state.total_rows = header.rows as u64;
            state.header_len = header.data_offset as u64;
            self.save(&state)?;
        }
        let header_len = state.header_len;
        let stride = state.total_rows / BLOCKS;
        ensure!(
            stride >= BLOCK_ROWS,
            "the downloaded data is smaller than expected"
        );
        let block_bytes = BLOCK_ROWS * ROW_BYTES as u64;

        // Trim any block cut short last time, then append the rest in order.
        let mut slice = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(self.slice_path())?;
        slice.set_len(state.blocks_done * block_bytes)?;
        slice.seek(SeekFrom::End(0))?;
        let total = (BLOCKS * block_bytes) as f32 + 185.0 * 1024.0 * 1024.0;
        while state.blocks_done < BLOCKS {
            if cancel.load(Ordering::Relaxed) {
                bail!("cancelled");
            }
            let start = header_len + state.blocks_done * stride * ROW_BYTES as u64;
            let base = state.blocks_done * block_bytes;
            stream_range(
                TRAIN_URL,
                start,
                start + block_bytes - 1,
                &mut slice,
                cancel,
                &|got| progress((base + got) as f32 / total),
            )
            .await?;
            slice.sync_all()?;
            state.blocks_done += 1;
            self.save(&state)?;
        }

        if !state.validation_done {
            let mut f = File::create(self.validation_path())?;
            let base = BLOCKS * block_bytes;
            stream_range(VALIDATION_URL, 0, u64::MAX, &mut f, cancel, &|got| {
                progress((base + got) as f32 / total)
            })
            .await?;
            f.sync_all()?;
            state.validation_done = true;
            self.save(&state)?;
        }
        progress(1.0);
        Ok(())
    }
}

async fn fetch_range(url: &str, start: u64, end: u64) -> Result<Vec<u8>> {
    let req = crate::http::get(url, "wakeword").header("Range", format!("bytes={start}-{end}"));
    let resp = crate::http::send_ok(req, Duration::from_secs(60), "wake-word data").await?;
    Ok(resp.bytes().await?.to_vec())
}

/// Append bytes `start..=end` of `url` to `out` (`end = u64::MAX` for the rest).
async fn stream_range(
    url: &str,
    start: u64,
    end: u64,
    out: &mut File,
    cancel: &AtomicBool,
    progress: &(dyn Fn(u64) + Sync),
) -> Result<()> {
    let range = if end == u64::MAX {
        format!("bytes={start}-")
    } else {
        format!("bytes={start}-{end}")
    };
    let req = crate::http::get(url, "wakeword").header("Range", range);
    let mut resp = crate::http::send_ok(req, BLOCK_TIMEOUT, "wake-word data").await?;
    let want = (end != u64::MAX).then(|| end - start + 1);
    let mut got = 0u64;
    while let Some(chunk) = resp.chunk().await? {
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        out.write_all(&chunk)?;
        got += chunk.len() as u64;
        progress(got);
    }
    if let Some(w) = want {
        ensure!(got == w, "the download was cut short ({got} of {w} bytes)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_state_round_trip() {
        let dir = std::env::temp_dir().join(format!(
            "ww-acav-{}-{:?}",
            std::process::id(),
            std::time::Instant::now()
        ));
        let x = ExtraData::new(&dir);
        assert!(!x.ready());
        fs::create_dir_all(&x.dir).unwrap();
        let s = DownloadState {
            blocks_done: BLOCKS,
            total_rows: 5_625_000,
            header_len: 128,
            validation_done: true,
        };
        x.save(&s).unwrap();
        assert_eq!(x.state(), s);
        assert!(x.ready());
        // About 4 GB of features plus the validation set.
        let gb = ExtraData::total_bytes() as f64 / 1e9;
        assert!((4.0..5.0).contains(&gb), "{gb}");
        x.delete().unwrap();
        assert!(!x.ready());
    }
}
