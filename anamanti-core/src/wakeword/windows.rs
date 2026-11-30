//! Classifier training windows on disk: rows of `[16, 96]` f16 features.
//!
//! Every feature set the trainer reads (synthetic positives, near-misses, household
//! audio, the optional downloaded set) is one file of rows, memory-mapped so a
//! multi-GB set never has to fit in RAM. The optional download is a numpy `.npy`
//! file, which is the same row layout behind a header, so it is read in place.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use half::f16;
use memmap2::Mmap;

use super::features::WINDOW_LEN;

/// Bytes in one stored window.
pub const ROW_BYTES: usize = WINDOW_LEN * 2;

/// Something the trainer can draw windows from.
pub trait WindowSource: Sync {
    fn rows(&self) -> usize;
    /// Copy row `i` into `out` (`WINDOW_LEN` values).
    fn read(&self, i: usize, out: &mut [f32]);
}

/// A memory-mapped file of f16 rows, starting `offset` bytes in.
pub struct MappedWindows {
    map: Option<Mmap>,
    offset: usize,
    rows: usize,
}

impl MappedWindows {
    /// A plain rows file written by [`WindowWriter`].
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_at(path, 0)
    }

    /// A numpy `.npy` file of shape `(N, 16, 96)`, dtype `<f2`.
    pub fn open_npy(path: &Path) -> Result<Self> {
        let mut head = vec![0u8; 4096];
        let n = File::open(path)?.read(&mut head)?;
        let header = parse_npy_header(&head[..n])?;
        let me = Self::open_at(path, header.data_offset)?;
        ensure!(
            me.rows <= header.rows,
            "{} is shorter than its header claims",
            path.display()
        );
        Ok(me)
    }

    fn open_at(path: &Path, offset: usize) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let len = file.metadata()?.len() as usize;
        ensure!(len >= offset, "{} is truncated", path.display());
        let rows = (len - offset) / ROW_BYTES;
        // An empty file can't be mapped on every platform; it simply has no rows.
        let map = if rows == 0 {
            None
        } else {
            // SAFETY: the Core only maps files it wrote and finished (atomic rename)
            // or the downloaded set, and never truncates them while mapped.
            Some(unsafe { Mmap::map(&file)? })
        };
        Ok(Self { map, offset, rows })
    }
}

impl WindowSource for MappedWindows {
    fn rows(&self) -> usize {
        self.rows
    }

    fn read(&self, i: usize, out: &mut [f32]) {
        let map = self.map.as_ref().expect("read from an empty window set");
        let start = self.offset + i * ROW_BYTES;
        let bytes = &map[start..start + ROW_BYTES];
        for (dst, b) in out.iter_mut().zip(bytes.chunks_exact(2)) {
            *dst = f16::from_le_bytes([b[0], b[1]]).to_f32();
        }
    }
}

/// Windows held in memory (tests, and small sets built on the fly).
pub struct MemWindows(pub Vec<[f32; WINDOW_LEN]>);

impl WindowSource for MemWindows {
    fn rows(&self) -> usize {
        self.0.len()
    }

    fn read(&self, i: usize, out: &mut [f32]) {
        out.copy_from_slice(&self.0[i]);
    }
}

/// Appends windows to a rows file, written under a temporary name and renamed into
/// place by [`finish`](Self::finish) so a crash never leaves a half file looking done.
pub struct WindowWriter {
    file: BufWriter<File>,
    tmp: PathBuf,
    path: PathBuf,
    rows: usize,
}

impl WindowWriter {
    pub fn create(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("f16.tmp");
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)?;
        Ok(Self {
            file: BufWriter::new(file),
            tmp,
            path: path.to_path_buf(),
            rows: 0,
        })
    }

    pub fn push(&mut self, window: &[f32]) -> Result<()> {
        debug_assert_eq!(window.len(), WINDOW_LEN);
        for &v in window {
            self.file.write_all(&f16::from_f32(v).to_le_bytes())?;
        }
        self.rows += 1;
        Ok(())
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn finish(mut self) -> Result<usize> {
        self.file.flush()?;
        self.file.get_ref().sync_all()?;
        std::fs::rename(&self.tmp, &self.path)?;
        Ok(self.rows)
    }
}

/// What a `.npy` header says about the feature rows behind it.
#[derive(Debug, PartialEq)]
pub struct NpyHeader {
    pub rows: usize,
    pub data_offset: usize,
}

/// Parse a numpy v1/v2 header and check it is `<f2` rows of `(16, 96)`.
pub fn parse_npy_header(bytes: &[u8]) -> Result<NpyHeader> {
    ensure!(
        bytes.len() >= 10 && &bytes[..6] == b"\x93NUMPY",
        "not a .npy file"
    );
    let (len, start) = match bytes[6] {
        1 => (u16::from_le_bytes([bytes[8], bytes[9]]) as usize, 10),
        2 | 3 => {
            ensure!(bytes.len() >= 12, "truncated .npy header");
            (
                u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize,
                12,
            )
        }
        v => bail!("unsupported .npy version {v}"),
    };
    ensure!(bytes.len() >= start + len, "truncated .npy header");
    let dict = std::str::from_utf8(&bytes[start..start + len])?;
    ensure!(
        dict.contains("'descr': '<f2'"),
        "expected float16 features: {dict}"
    );
    ensure!(
        dict.contains("'fortran_order': False"),
        "expected C order: {dict}"
    );
    let shape = dict
        .split("'shape': (")
        .nth(1)
        .and_then(|s| s.split(')').next())
        .context("no shape in .npy header")?;
    let dims: Vec<usize> = shape
        .split(',')
        .filter_map(|d| d.trim().parse().ok())
        .collect();
    ensure!(
        dims.len() == 3 && dims[1] == 16 && dims[2] == 96,
        "expected (N, 16, 96), got ({shape})"
    );
    Ok(NpyHeader {
        rows: dims[0],
        data_offset: start + len,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ww-windows-{name}-{}-{:?}",
            std::process::id(),
            std::time::Instant::now()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rows_round_trip_through_a_file() {
        let path = temp("rt").join("set.f16");
        let mut w = WindowWriter::create(&path).unwrap();
        let a = [0.5f32; WINDOW_LEN];
        let mut b = [0f32; WINDOW_LEN];
        b[0] = -3.25;
        b[WINDOW_LEN - 1] = 100.0;
        w.push(&a).unwrap();
        w.push(&b).unwrap();
        assert_eq!(w.finish().unwrap(), 2);

        let set = MappedWindows::open(&path).unwrap();
        assert_eq!(set.rows(), 2);
        let mut out = [0f32; WINDOW_LEN];
        set.read(1, &mut out);
        assert_eq!(out[0], -3.25);
        assert_eq!(out[WINDOW_LEN - 1], 100.0);
    }

    #[test]
    fn an_unfinished_writer_leaves_no_file() {
        let path = temp("tmp").join("set.f16");
        let mut w = WindowWriter::create(&path).unwrap();
        w.push(&[1.0; WINDOW_LEN]).unwrap();
        drop(w);
        assert!(!path.exists());
    }

    #[test]
    fn reads_the_openwakeword_npy_header() {
        // The real header of openwakeword_features_ACAV100M_2000_hrs_16bit.npy.
        let dict = "{'descr': '<f2', 'fortran_order': False, 'shape': (5625000, 16, 96), }";
        let mut bytes = b"\x93NUMPY\x01\x00".to_vec();
        let padded = format!("{dict:<117}\n");
        bytes.extend((padded.len() as u16).to_le_bytes());
        bytes.extend(padded.as_bytes());
        assert_eq!(
            parse_npy_header(&bytes).unwrap(),
            NpyHeader {
                rows: 5_625_000,
                data_offset: 128
            }
        );
        let wrong = bytes.clone();
        let wrong = String::from_utf8_lossy(&wrong).replace("<f2", "<f4");
        assert!(parse_npy_header(wrong.as_bytes()).is_err());
    }

    #[test]
    fn opens_npy_rows_in_place() {
        let path = temp("npy").join("set.npy");
        let dict = "{'descr': '<f2', 'fortran_order': False, 'shape': (2, 16, 96), }";
        let padded = format!("{dict:<117}\n");
        let mut bytes = b"\x93NUMPY\x01\x00".to_vec();
        bytes.extend((padded.len() as u16).to_le_bytes());
        bytes.extend(padded.as_bytes());
        for row in 0..2 {
            for _ in 0..WINDOW_LEN {
                bytes.extend(f16::from_f32(row as f32 + 0.5).to_le_bytes());
            }
        }
        std::fs::write(&path, bytes).unwrap();
        let set = MappedWindows::open_npy(&path).unwrap();
        assert_eq!(set.rows(), 2);
        let mut out = [0f32; WINDOW_LEN];
        set.read(1, &mut out);
        assert_eq!(out[7], 1.5);
    }
}
