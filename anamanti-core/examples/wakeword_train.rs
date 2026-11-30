//! Train a custom wake word from a folder of recordings, without a display: the
//! same job the studio runs, for development and for checking a phrase.
//!
//! ```bash
//! cargo run --release --example wakeword_train -- <data dir> "Okay Brutus" <takes dir> \
//!     [background.wav [speech.wav …]]
//! ```
//!
//! `<takes dir>` holds 16 kHz mono WAVs named `<person>_<anything>.wav`, one take
//! each. `background.wav` is room noise; each `speech.wav` is a household member
//! talking normally (the wizard's read-aloud step), and a file named `near*.wav` is
//! one saying the near-misses (the wizard's "say these" step). Synthetic voices come from a studio Piper on 127.0.0.1:10210
//! (`en_US-libritts_r-medium`), falling back to the live Piper on :10200.
//!
//! Development knobs (environment): `WW_RETRAIN=<project id>` retrains an existing
//! project in `<data dir>` reusing its synthesized clips (other arguments ignored);
//! `WW_STEPS`, `WW_NEG_WEIGHT` and `WW_PARTIAL_REAL=1` override the job config.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use anamanti_core::wakeword::job::{self, JobConfig, Progress};
use anamanti_core::wakeword::phrase;
use anamanti_core::wakeword::store::{Store, UploadKind};
use anamanti_core::wakeword::synth::PiperSynth;
use anyhow::{Context, Result};

fn read_wav(path: &std::path::Path) -> Result<Vec<i16>> {
    let mut r =
        hound::WavReader::open(path).with_context(|| format!("opening {}", path.display()))?;
    let spec = r.spec();
    anyhow::ensure!(
        spec.sample_rate == 16_000 && spec.channels == 1 && spec.bits_per_sample == 16,
        "{} must be 16 kHz mono 16-bit",
        path.display()
    );
    Ok(r.samples::<i16>().collect::<Result<_, _>>()?)
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::init();
    let args: Vec<String> = std::env::args().collect();
    anyhow::ensure!(
        args.len() >= 4,
        "usage: wakeword_train <data dir> <phrase> <takes dir> [background.wav]"
    );
    let store = Store::open(&PathBuf::from(&args[1]))?;
    let env = |k: &str| std::env::var(k).ok();
    let mut cfg = JobConfig::default();
    if let Some(v) = env("WW_STEPS") {
        cfg.train.steps = v.parse()?;
    }
    if let Some(v) = env("WW_NEG_WEIGHT") {
        cfg.train.max_negative_weight = v.parse()?;
    }
    cfg.partial_from_real = env("WW_PARTIAL_REAL").is_some_and(|v| v == "1");
    let synth = PiperSynth::pick(
        Some(("127.0.0.1:10210".parse()?, "en_US-libritts_r-medium".into())),
        "127.0.0.1:10200".parse()?,
    )
    .await;
    if let Some(id) = env("WW_RETRAIN") {
        let work = store.work_dir(&id)?;
        for f in [
            "feat",
            "features.json",
            "train.done",
            "best.bin",
            "ckpt.bin",
        ] {
            let p = work.join(f);
            let _ = std::fs::remove_dir_all(&p).or_else(|_| std::fs::remove_file(&p));
        }
        let mut p = store.load(&id)?;
        p.model_version = 0;
        store.save(&p)?;
        return train(&store, &id, &synth, &cfg, true).await;
    }
    let check = phrase::check_phrase(&args[2]);
    anyhow::ensure!(check.ok, "{:?}", check.warnings);
    for w in &check.warnings {
        println!("note: {w}");
    }
    let seed = anamanti_core::clock::now_millis() as u64;
    let p = store.create(&check.phrase, &check.slug, seed)?;

    let mut files: Vec<PathBuf> = std::fs::read_dir(&args[3])?
        .flatten()
        .map(|e| e.path())
        .collect();
    files.sort();
    let mut index = std::collections::HashMap::<String, usize>::new();
    for f in files
        .iter()
        .filter(|f| f.extension().is_some_and(|e| e == "wav"))
    {
        let stem = f.file_stem().unwrap().to_string_lossy().to_string();
        let person = stem.split('_').next().unwrap_or("someone").to_string();
        let i = index.entry(person.clone()).or_default();
        store.put_audio(&p.id, UploadKind::Positive, &person, *i, 0, &read_wav(f)?)?;
        *i += 1;
    }
    for (k, path) in args.iter().skip(4).enumerate() {
        let pcm = read_wav(&PathBuf::from(path))?;
        let name = PathBuf::from(path)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let (kind, rec) = if k == 0 {
            (UploadKind::Background, 0)
        } else if name.starts_with("near") {
            (UploadKind::Near, k - 1)
        } else {
            (UploadKind::Speech, k - 1)
        };
        for (seq, chunk) in pcm.chunks(16_000 * 30).enumerate() {
            store.put_audio(&p.id, kind, "household", rec, seq, chunk)?;
        }
    }
    println!(
        "{} takes from {} people",
        store.load(&p.id)?.counts.total_takes(),
        index.len()
    );
    train(&store, &p.id, &synth, &cfg, false).await
}

async fn train(
    store: &Store,
    id: &str,
    synth: &PiperSynth,
    cfg: &JobConfig,
    resume: bool,
) -> Result<()> {
    println!("project {id}; synthetic voice variety: {:?}", synth.variety);
    let started = std::time::Instant::now();
    let last = std::sync::Mutex::new(String::new());
    let reporter = Arc::new(move |p: Progress| {
        let line = format!("{:>3.0}% {:?}: {}", p.fraction * 100.0, p.state, p.message);
        let mut l = last.lock().unwrap();
        if *l != line {
            println!("{line}");
            *l = line;
        }
    });
    let meta = job::run(
        store,
        id,
        synth,
        cfg,
        resume,
        Arc::new(AtomicBool::new(false)),
        reporter,
    )
    .await?;
    println!("done in {:.0}s", started.elapsed().as_secs_f32());
    println!("{}", serde_json::to_string_pretty(&meta)?);
    println!(
        "model: {}",
        store.model_paths(id, meta.version)?.0.display()
    );
    Ok(())
}
