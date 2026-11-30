//! Custom wake words, display side (`plans/WakeWordTrainingPlan.md`): the calls the
//! Settings → Wake word wizard makes. Recording reuses the training-sample recorder
//! (a tap on the existing capture path); everything else is a request to the Core's
//! wake-word studio over the control protocol. The household's chosen wake word and
//! training progress arrive on the persistent `wakeword` channel
//! (`api::engine::start_wakeword_channel`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use flutter_rust_bridge::frb;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::engine::sample_recorder;
use crate::wyoming::control;
use crate::wyoming::discovery::{EndpointCache, DEFAULT_DISCOVERY_TIMEOUT};
use crate::wyoming::protocol::WyomingEvent;

/// Most requests are quick; a preview waits for Piper and an upload for the disk.
const QUICK: Duration = Duration::from_secs(10);
const SLOW: Duration = Duration::from_secs(60);
/// Recordings go up in pieces this big (the protocol caps one frame at 8 MiB).
const UPLOAD_CHUNK_BYTES: usize = 1024 * 1024;
/// Model files written by [`wakeword_download_model`] start with this.
pub const CUSTOM_PREFIX: &str = "custom_";

fn timeout(secs: u64) -> Duration {
    if secs == 0 {
        DEFAULT_DISCOVERY_TIMEOUT
    } else {
        Duration::from_secs(secs)
    }
}

fn preferred(key: &str) -> Option<&str> {
    Some(key.trim()).filter(|k| !k.is_empty())
}

fn block_on<F: std::future::Future<Output = Result<T>>, T>(fut: F) -> Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(fut)
}

fn request(
    orchestrator_key: &str,
    discovery_timeout_secs: u64,
    ev: WyomingEvent,
    budget: Duration,
) -> Result<WyomingEvent> {
    block_on(async {
        let cache = EndpointCache::new();
        control::wakeword(
            &cache,
            timeout(discovery_timeout_secs),
            preferred(orchestrator_key),
            ev,
            budget,
        )
        .await
    })
}

/// Send one wake-word request (`action` with `fields_json`, a JSON object) and return
/// the result's data as JSON. A rejected request is an error with the Core's message.
pub fn wakeword_call(
    orchestrator_key: String,
    discovery_timeout_secs: u64,
    action: String,
    fields_json: String,
) -> Result<String> {
    let fields: Value = serde_json::from_str(&fields_json).unwrap_or_else(|_| json!({}));
    let resp = request(
        &orchestrator_key,
        discovery_timeout_secs,
        WyomingEvent::wakeword_request(&action, fields, None),
        QUICK,
    )?;
    Ok(resp.data.to_string())
}

/// Upload a recording made with `start_sample_recording` (a take, or a speech or
/// background recording) to a project, then delete the local file. Long recordings
/// go up in 1 MiB pieces. Returns the project as JSON.
pub fn wakeword_upload(
    orchestrator_key: String,
    discovery_timeout_secs: u64,
    project_id: String,
    kind: String,
    person: String,
    index: u32,
    path: String,
) -> Result<String> {
    let pcm = sample_recorder::read_wav(Path::new(&path))?;
    ensure!(!pcm.is_empty(), "That recording was empty.");
    let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
    let mut last = String::new();
    for (seq, chunk) in bytes.chunks(UPLOAD_CHUNK_BYTES).enumerate() {
        let fields = json!({
            "project_id": project_id, "kind": kind, "person": person,
            "index": index, "seq": seq, "rate": 16_000,
        });
        let resp = request(
            &orchestrator_key,
            discovery_timeout_secs,
            WyomingEvent::wakeword_request("upload", fields, Some(chunk.to_vec())),
            SLOW,
        )?;
        last = resp.data.to_string();
    }
    let _ = std::fs::remove_file(&path);
    Ok(last)
}

/// Have the Core say `phrase` in its reply voice and play it, so a household can
/// hear how its wake word will be pronounced.
pub fn wakeword_preview(
    orchestrator_key: String,
    discovery_timeout_secs: u64,
    phrase: String,
) -> Result<()> {
    let sink = crate::engine::playback_sink()
        .ok_or_else(|| anyhow!("audio output isn't available right now"))?;
    let resp = request(
        &orchestrator_key,
        discovery_timeout_secs,
        WyomingEvent::wakeword_request("preview", json!({ "phrase": phrase }), None),
        SLOW,
    )?;
    let bytes = resp.payload.unwrap_or_default();
    let pcm: Vec<i16> = bytes
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect();
    std::thread::spawn(move || {
        sink.clear();
        sink.submit_pcm(&pcm, 16_000);
    });
    Ok(())
}

/// Download a trained wake word into `models_dir` as `custom_<slug>_v<version>.onnx`
/// (plus its `.json` metadata), after checking it arrived intact and was trained for
/// this app's feature models. Keeps the two newest versions of each wake word.
/// Returns the metadata JSON with `model_name` (the file stem) added.
pub fn wakeword_download_model(
    orchestrator_key: String,
    discovery_timeout_secs: u64,
    id: String,
    version: u32,
    models_dir: String,
) -> Result<String> {
    let resp = request(
        &orchestrator_key,
        discovery_timeout_secs,
        WyomingEvent::wakeword_request("get_model", json!({ "id": id, "version": version }), None),
        SLOW,
    )?;
    let onnx = resp
        .payload
        .ok_or_else(|| anyhow!("the Core sent no model"))?;
    let mut meta = resp.data;
    install_model(Path::new(&models_dir), &onnx, &mut meta)?;
    Ok(meta.to_string())
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Verify and write a downloaded model; adds `model_name` to `meta`.
fn install_model(dir: &Path, onnx: &[u8], meta: &mut Value) -> Result<()> {
    let s = |k: &str| {
        meta.get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    ensure!(
        sha256_hex(onnx) == s("sha256"),
        "The wake word didn't download correctly. Try again."
    );
    for (file, key) in [
        ("melspectrogram.onnx", "mel_sha256"),
        ("embedding_model.onnx", "emb_sha256"),
    ] {
        let have = std::fs::read(dir.join(file)).with_context(|| format!("reading {file}"))?;
        ensure!(
            sha256_hex(&have) == s(key),
            "This wake word was trained for a different version of the app. Update the app and try again."
        );
    }
    let slug: String = s("slug")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    ensure!(!slug.is_empty(), "the Core sent a model with no name");
    let version = meta.get("version").and_then(Value::as_u64).unwrap_or(0);
    let name = format!("{CUSTOM_PREFIX}{slug}_v{version}");
    write_atomic(&dir.join(format!("{name}.onnx")), onnx)?;
    meta["model_name"] = json!(name);
    write_atomic(
        &dir.join(format!("{name}.json")),
        meta.to_string().as_bytes(),
    )?;
    prune_versions(dir, &slug, version)?;
    Ok(())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("download");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Remove all but the two newest versions of `slug`'s model files.
fn prune_versions(dir: &Path, slug: &str, newest: u64) -> Result<()> {
    let prefix = format!("{CUSTOM_PREFIX}{slug}_v");
    for e in std::fs::read_dir(dir)?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let Some(rest) = name.strip_prefix(&prefix) else {
            continue;
        };
        let v: u64 = rest
            .split('.')
            .next()
            .and_then(|v| v.parse().ok())
            .unwrap_or(u64::MAX);
        if v + 1 < newest {
            let _ = std::fs::remove_file(e.path());
        }
    }
    Ok(())
}

/// Custom wake words already downloaded into `models_dir`: each one's metadata JSON
/// (with `model_name`), as a JSON array.
pub fn installed_custom_wake_words(models_dir: String) -> Result<String> {
    let mut out: Vec<Value> = Vec::new();
    let dir = PathBuf::from(models_dir);
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with(CUSTOM_PREFIX) && name.ends_with(".json") {
                let onnx = dir.join(name.replace(".json", ".onnx"));
                if let (true, Ok(text)) = (onnx.exists(), std::fs::read_to_string(e.path())) {
                    if let Ok(v) = serde_json::from_str::<Value>(&text) {
                        out.push(v);
                    }
                }
            }
        }
    }
    out.sort_by_key(|v| {
        v.get("model_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    });
    Ok(Value::Array(out).to_string())
}

/// How a recorded take sounds (see `sample_recorder::analyze`).
pub struct TakeCheck {
    pub ok: bool,
    pub reason: String,
    pub voiced_ms: u32,
    pub peak_dbfs: f32,
}

/// Check a take recorded with `start_sample_recording` before uploading it.
pub fn check_wake_take(path: String) -> Result<TakeCheck> {
    let q = sample_recorder::analyze(&sample_recorder::read_wav(Path::new(&path))?);
    Ok(TakeCheck {
        ok: q.ok,
        reason: q.reason,
        voiced_ms: q.voiced_ms,
        peak_dbfs: q.peak_dbfs,
    })
}

/// While on, a detected wake word starts no turn (the wizard's Test step).
#[frb(sync)]
pub fn set_wake_test_mode(on: bool) {
    crate::engine::set_wake_test_mode(on);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "ww-install-{name}-{}-{:?}",
            std::process::id(),
            std::time::Instant::now()
        ));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("melspectrogram.onnx"), b"mel").unwrap();
        std::fs::write(d.join("embedding_model.onnx"), b"emb").unwrap();
        d
    }

    fn meta(onnx: &[u8], version: u64) -> Value {
        json!({
            "slug": "okay_brutus", "version": version, "sha256": sha256_hex(onnx),
            "mel_sha256": sha256_hex(b"mel"), "emb_sha256": sha256_hex(b"emb"),
            "phrase": "Okay Brutus", "threshold": 0.6,
        })
    }

    #[test]
    fn installs_a_checked_model_and_keeps_two_versions() {
        let d = dir("ok");
        for v in 1..=3 {
            let onnx = format!("model {v}").into_bytes();
            let mut m = meta(&onnx, v);
            install_model(&d, &onnx, &mut m).unwrap();
            assert_eq!(m["model_name"], format!("custom_okay_brutus_v{v}"));
        }
        assert!(!d.join("custom_okay_brutus_v1.onnx").exists());
        assert!(d.join("custom_okay_brutus_v2.onnx").exists());
        assert_eq!(
            std::fs::read(d.join("custom_okay_brutus_v3.onnx")).unwrap(),
            b"model 3"
        );
        let listed: Vec<Value> =
            serde_json::from_str(&installed_custom_wake_words(d.display().to_string()).unwrap())
                .unwrap();
        assert_eq!(listed.len(), 2);
    }

    #[test]
    fn rejects_a_damaged_or_mismatched_model() {
        let d = dir("bad");
        let mut m = meta(b"good", 1);
        assert!(install_model(&d, b"damaged", &mut m).is_err());
        let mut m = meta(b"good", 1);
        m["mel_sha256"] = json!("something else");
        let err = install_model(&d, b"good", &mut m).unwrap_err();
        assert!(err.to_string().contains("different version"));
        assert!(!d.join("custom_okay_brutus_v1.onnx").exists());
    }
}
