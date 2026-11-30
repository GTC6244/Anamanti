//! Synthetic training speech from Piper.
//!
//! The trainer talks to a **studio** Piper: its own wyoming-piper instance running
//! a multi-speaker voice (`en_US-libritts_r-medium`, ~900 speakers), so every clip
//! can be a different talker. It is separate from the Piper that speaks replies
//! because wyoming-piper holds one loaded voice behind one lock; asking the live
//! server for other voices would stall the household's turns.
//!
//! Without a studio server the trainer falls back to the live server's own voice,
//! never switching it. Training still works, with far less voice variety, and the
//! model is marked as such.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::augment::{resample, RATE};
use crate::wyoming::protocol::{audio_format, types, WyomingEvent};
use crate::wyoming::DynConnection;

/// How varied the synthetic voices were, recorded with each model.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Variety {
    /// Many speakers from the studio voice.
    High,
    /// The live voice alone.
    Low,
}

#[async_trait]
pub trait Synth: Send + Sync {
    /// Speaker ids to spread clips across; empty means the one default voice.
    async fn speakers(&self) -> Result<Vec<String>>;
    /// 16 kHz samples (i16 range) of `text`, said by `speaker`.
    async fn say(&self, text: &str, speaker: Option<&str>) -> Result<Vec<f32>>;
    fn variety(&self) -> Variety;
}

/// A wyoming-piper server.
pub struct PiperSynth {
    pub addr: SocketAddr,
    /// The voice to request; `None` uses the server's default and never switches it.
    pub voice: Option<String>,
    pub variety: Variety,
}

/// The first read waits for a voice to load (or download) on first use.
const FIRST_READ: Duration = Duration::from_secs(60);
const READ: Duration = Duration::from_secs(10);
const CONNECT: Duration = Duration::from_secs(3);

impl PiperSynth {
    /// The studio server if it answers and has its voice, else the live server's
    /// default voice.
    pub async fn pick(studio: Option<(SocketAddr, String)>, live: SocketAddr) -> Self {
        if let Some((addr, voice)) = studio {
            let s = Self {
                addr,
                voice: Some(voice),
                variety: Variety::High,
            };
            match s.speakers().await {
                Ok(sp) if !sp.is_empty() => return s,
                Ok(_) => log::warn!(
                    "wake-word studio voice at {addr} has no speakers; using the live voice"
                ),
                Err(e) => log::warn!(
                    "wake-word studio voice at {addr} unavailable ({e:#}); using the live voice"
                ),
            }
        }
        Self {
            addr: live,
            voice: None,
            variety: Variety::Low,
        }
    }

    async fn connect(&self) -> Result<DynConnection> {
        DynConnection::connect_tcp_within(self.addr, CONNECT).await
    }
}

#[async_trait]
impl Synth for PiperSynth {
    async fn speakers(&self) -> Result<Vec<String>> {
        let Some(voice) = &self.voice else {
            return Ok(Vec::new());
        };
        let mut conn = self.connect().await?;
        conn.send(&WyomingEvent::new(types::DESCRIBE)).await?;
        loop {
            let ev = tokio::time::timeout(READ, conn.read())
                .await
                .map_err(|_| anyhow!("Piper describe timed out"))??
                .ok_or_else(|| anyhow!("Piper closed without an info reply"))?;
            if ev.event_type == types::INFO {
                return Ok(voice_speakers(&ev.data, voice));
            }
        }
    }

    async fn say(&self, text: &str, speaker: Option<&str>) -> Result<Vec<f32>> {
        let mut conn = self.connect().await?;
        conn.send(&WyomingEvent::synthesize_with(
            text,
            self.voice.as_deref(),
            speaker,
        ))
        .await?;
        let mut rate = None;
        let mut pcm: Vec<f32> = Vec::new();
        let mut budget = FIRST_READ;
        loop {
            let ev = tokio::time::timeout(budget, conn.read())
                .await
                .map_err(|_| anyhow!("Piper stalled synthesizing {text:?}"))??
                .ok_or_else(|| anyhow!("Piper closed mid-synthesis"))?;
            budget = READ;
            match ev.event_type.as_str() {
                types::AUDIO_START => {
                    let fmt = audio_format(&ev.data).context("audio-start without a format")?;
                    if fmt.width_bytes != 2 || fmt.channels != 1 {
                        bail!(
                            "Piper sent {}-byte {}-channel audio",
                            fmt.width_bytes,
                            fmt.channels
                        );
                    }
                    rate = Some(fmt.rate);
                }
                types::AUDIO_CHUNK => {
                    if let Some(p) = &ev.payload {
                        pcm.extend(
                            p.chunks_exact(2)
                                .map(|b| f32::from(i16::from_le_bytes([b[0], b[1]]))),
                        );
                    }
                }
                types::AUDIO_STOP => break,
                "error" => bail!("Piper error: {}", ev.data),
                _ => {}
            }
        }
        let rate = rate.ok_or_else(|| anyhow!("Piper sent no audio-start"))?;
        Ok(resample(&pcm, rate, RATE))
    }

    fn variety(&self) -> Variety {
        self.variety
    }
}

/// Speaker names of `voice` in a Piper `info` reply.
fn voice_speakers(info: &Value, voice: &str) -> Vec<String> {
    let mut out = Vec::new();
    for program in info
        .get("tts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        for v in program
            .get("voices")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if v.get("name").and_then(Value::as_str) != Some(voice) {
                continue;
            }
            for s in v
                .get("speakers")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(name) = s.get("name").and_then(Value::as_str) {
                    out.push(name.to_string());
                }
            }
        }
    }
    out
}

/// A synth for tests: a tone per speaker, so clips differ by "voice".
#[cfg(test)]
pub struct FakeSynth {
    pub speakers: Vec<String>,
}

#[cfg(test)]
#[async_trait]
impl Synth for FakeSynth {
    async fn speakers(&self) -> Result<Vec<String>> {
        Ok(self.speakers.clone())
    }

    async fn say(&self, text: &str, speaker: Option<&str>) -> Result<Vec<f32>> {
        let pitch = 150.0 + speaker.map_or(0.0, |s| (s.len() * 37 % 200) as f32);
        let words = text.split_whitespace().count().max(1);
        let n = 4000 * words;
        let seed = text.bytes().map(f32::from).sum::<f32>();
        Ok((0..n)
            .map(|i| {
                let t = i as f32 / RATE as f32;
                (2.0 * std::f32::consts::PI * (pitch + seed % 300.0) * t).sin() * 8000.0
            })
            .collect())
    }

    fn variety(&self) -> Variety {
        Variety::High
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anamanti_protocol::{read_event, write_event, AudioFormat};
    use tokio::io::{split, BufReader};
    use tokio::net::TcpListener;

    #[test]
    fn finds_a_voices_speakers() {
        let info = serde_json::json!({"tts": [{"voices": [
            {"name": "en_US-amy-medium", "speakers": null},
            {"name": "en_US-libritts_r-medium", "speakers": [{"name": "3922"}, {"name": "8699"}]},
        ]}]});
        assert_eq!(
            voice_speakers(&info, "en_US-libritts_r-medium"),
            vec!["3922", "8699"]
        );
        assert!(voice_speakers(&info, "en_US-amy-medium").is_empty());
    }

    /// A one-shot Piper: answers one synthesize with 22.05 kHz audio.
    async fn fake_piper() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = split(stream);
            let mut r = BufReader::new(r);
            let req = read_event(&mut r).await.unwrap().unwrap();
            assert_eq!(req.data["voice"]["speaker"], "42");
            let fmt = AudioFormat {
                rate: 22_050,
                width_bytes: 2,
                channels: 1,
            };
            write_event(&mut w, &WyomingEvent::audio_start(fmt, 0))
                .await
                .unwrap();
            let pcm: Vec<u8> = (0..22_050).flat_map(|_| 1000i16.to_le_bytes()).collect();
            write_event(&mut w, &WyomingEvent::audio_chunk(fmt, 0, pcm))
                .await
                .unwrap();
            write_event(&mut w, &WyomingEvent::audio_stop(0))
                .await
                .unwrap();
        });
        addr
    }

    #[tokio::test]
    async fn says_text_at_16k() {
        let s = PiperSynth {
            addr: fake_piper().await,
            voice: Some("studio".into()),
            variety: Variety::High,
        };
        let pcm = s.say("okay brutus", Some("42")).await.unwrap();
        assert!((pcm.len() as i32 - 16_000).abs() < 2);
        assert!((pcm[8000] - 1000.0).abs() < 5.0);
    }

    #[tokio::test]
    async fn falls_back_to_the_live_voice_when_the_studio_is_down() {
        // Nothing listens on this port.
        let dead: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let live: SocketAddr = "127.0.0.1:10200".parse().unwrap();
        let s = PiperSynth::pick(Some((dead, "en_US-libritts_r-medium".into())), live).await;
        assert_eq!(s.addr, live);
        assert_eq!(s.voice, None);
        assert_eq!(s.variety(), Variety::Low);
        assert!(s.speakers().await.unwrap().is_empty());
    }
}
