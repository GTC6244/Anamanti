//! End-to-end pipeline integration tests (Plan.MD Phase 4).
//!
//! These wire the orchestrator against in-memory mock Whisper (STT) and Piper
//! (TTS) servers plus a mock Echo Show, and drive a full turn through the real
//! [`Pipeline`] — proving STT relay, memory policy, LLM reply, and TTS playback
//! interoperate over the exact Wyoming wire format the device speaks, without any
//! external services.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use tokio::io::{split, BufReader, DuplexStream};

use anamanti_core::config::FollowUpConfig;
use anamanti_core::llm::mock::MockLlm;
use anamanti_core::llm::{LlmBackend, LlmTurn, ReplyStream};
use anamanti_core::memory::chatlog::now_secs;
use anamanti_core::memory::{ChatLog, ChatLogRecord, MemoryKind, MemoryScope, MemoryStore};
use anamanti_core::orchestrator::{Pipeline, ServiceConnector, TurnEvent, TurnOutcome, TurnStart};
use anamanti_core::server;
use anamanti_core::settings::{Household, HouseholdMember};
use anamanti_core::speaker::{
    MockSpeakerEmbedder, SpeakerContext, SpeakerRegistry, SpeakerResolution, SpeakerService,
    SpeakerThresholds,
};
use anamanti_core::wyoming::protocol::{read_event, types, write_event, AudioFormat, WyomingEvent};
use anamanti_core::wyoming::DynConnection;
use serde_json::json;

/// The mock display's opening `audio-start`. Like every real display it names itself
/// (`device_id`), which is where its timers ring.
fn test_start(fmt: AudioFormat) -> WyomingEvent {
    WyomingEvent::audio_start(fmt, 0).with_device_id("dev-test")
}

/// A connector backed by in-process mock STT/TTS servers over duplex pipes.
struct MockConnector {
    transcript: String,
    /// Captures, in order, each chunk of text the TTS server was asked to
    /// synthesize. With streaming TTS a turn produces one entry per spoken
    /// sentence; a single-chunk reply produces exactly one entry.
    synthesized: Arc<Mutex<Vec<String>>>,
}

impl MockConnector {
    fn new(transcript: &str) -> Self {
        Self {
            transcript: transcript.to_string(),
            synthesized: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait]
impl ServiceConnector for MockConnector {
    async fn connect_stt(&self) -> Result<DynConnection> {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let transcript = self.transcript.clone();
        tokio::spawn(mock_stt(server, transcript));
        let (r, w) = split(client);
        Ok(DynConnection::from_io(r, w))
    }

    async fn connect_tts(&self) -> Result<DynConnection> {
        let (client, server) = tokio::io::duplex(64 * 1024);
        // One connect per spoken chunk (streaming TTS); each pushes its text.
        let captured = self.synthesized.clone();
        tokio::spawn(mock_tts(server, captured));
        let (r, w) = split(client);
        Ok(DynConnection::from_io(r, w))
    }
}

/// Read frames until the device's `audio-start`, parse it with `TurnStart::from_event`,
/// and run the turn through `server::drive_turn` — exactly what the production
/// connection handler does.
async fn run_turn(
    pipeline: &Pipeline,
    device: &mut DynConnection,
    connector: &dyn ServiceConnector,
    on_event: &mut (dyn FnMut(TurnEvent) + Send),
) -> Result<TurnOutcome> {
    loop {
        let Some(ev) = device.read().await? else {
            return Ok(TurnOutcome::Disconnected);
        };
        if let Some(start) = TurnStart::from_event(&ev) {
            return server::drive_turn(pipeline, device, connector, start, None, on_event).await;
        }
    }
}

/// Mock Whisper: reads `transcribe`/`audio-start`, and once the first forwarded
/// `audio-chunk` arrives (server-side VAD firing) emits the final `transcript`.
async fn mock_stt(server: DuplexStream, transcript: String) {
    let (r, w) = split(server);
    let mut reader = BufReader::new(r);
    let mut writer = w;
    while let Ok(Some(ev)) = read_event(&mut reader).await {
        if ev.event_type == types::AUDIO_CHUNK {
            let _ = write_event(&mut writer, &WyomingEvent::transcript(&transcript)).await;
            break;
        }
    }
    // Stay alive (draining) until the orchestrator drops the connection.
    while let Ok(Some(_)) = read_event(&mut reader).await {}
}

/// Mock Piper: reads the `synthesize` request, records the text, and emits a short
/// audio stream (`audio-start` → one `audio-chunk` → `audio-stop`).
async fn mock_tts(server: DuplexStream, captured: Arc<Mutex<Vec<String>>>) {
    let (r, w) = split(server);
    let mut reader = BufReader::new(r);
    let mut writer = w;
    if let Ok(Some(ev)) = read_event(&mut reader).await {
        if ev.event_type == types::SYNTHESIZE {
            let text = ev
                .data
                .get("text")
                .and_then(|t| t.as_str())
                .unwrap_or_default()
                .to_string();
            captured.lock().unwrap().push(text);
            let fmt = AudioFormat::PCM_16K_MONO;
            for e in [
                WyomingEvent::audio_start(fmt, 0),
                WyomingEvent::audio_chunk(fmt, 0, vec![0u8; 8]),
                WyomingEvent::audio_stop(20),
            ] {
                let _ = write_event(&mut writer, &e).await;
            }
        }
    }
}

/// Drive the device side of a turn: stream audio, then read the relayed transcript,
/// the streamed reply tokens, and the returned TTS audio frames. Returns
/// `(transcript_seen, reply_text, tts_event_kinds)`.
async fn drive_device(io: DuplexStream) -> (String, String, Vec<String>) {
    let (r, w) = split(io);
    let mut reader = BufReader::new(r);
    let mut writer = w;
    let fmt = AudioFormat::PCM_16K_MONO;

    write_event(&mut writer, &test_start(fmt)).await.unwrap();
    write_event(
        &mut writer,
        // Voiced audio (clears the energy gate for MIN_SPEECH_ONSET) so the
        // orchestrator latches `speech_started` and accepts the transcript. A
        // sub-threshold chunk would now be treated as a no-speech finalize and the
        // transcript discarded as a likely STT hallucination (see stream_to_transcript).
        &WyomingEvent::audio_chunk(fmt, 0, voiced_chunk_bytes(180.0, 1500)),
    )
    .await
    .unwrap();
    write_event(
        &mut writer,
        &WyomingEvent::audio_chunk(fmt, 20, vec![3, 0, 4, 0]),
    )
    .await
    .unwrap();

    // The relayed transcript arrives first.
    let ev = read_event(&mut reader).await.unwrap().unwrap();
    let transcript = ev.transcript_text().unwrap_or_default().to_string();
    // Real device ends its input stream once it has the transcript.
    write_event(&mut writer, &WyomingEvent::audio_stop(40))
        .await
        .unwrap();

    // Then the streamed reply tokens (Phase 5) arrive, followed by the synthesized
    // reply audio. Accumulate the reply text and collect the TTS frame kinds.
    let mut reply = String::new();
    let mut kinds = Vec::new();
    while let Some(ev) = read_event(&mut reader).await.unwrap() {
        if let Some(tok) = ev.reply_token_text() {
            reply.push_str(tok);
            continue;
        }
        // Every reply now ends with a follow-up-listen frame (before the audio-stop);
        // it isn't part of the TTS stream this helper reports on, so skip it.
        if ev.event_type == types::LISTEN {
            continue;
        }
        let t = ev.event_type.clone();
        kinds.push(t.clone());
        if t == types::AUDIO_STOP {
            break;
        }
    }
    (transcript, reply, kinds)
}

/// Like [`drive_device`] but drains every frame until the pipeline closes the
/// socket. Returns `(transcript, reply_text, audio_start_count, audio_stop_count)`.
/// The device-facing audio is coalesced into a single stream, so a well-formed
/// turn yields exactly one `audio-start` and one `audio-stop` however many
/// sentences were synthesized.
async fn drive_device_until_close(io: DuplexStream) -> (String, String, usize, usize) {
    let (r, w) = split(io);
    let mut reader = BufReader::new(r);
    let mut writer = w;
    let fmt = AudioFormat::PCM_16K_MONO;

    write_event(&mut writer, &test_start(fmt)).await.unwrap();
    write_event(
        &mut writer,
        // Voiced audio (clears the energy gate for MIN_SPEECH_ONSET) so the
        // orchestrator latches `speech_started` and accepts the transcript. A
        // sub-threshold chunk would now be treated as a no-speech finalize and the
        // transcript discarded as a likely STT hallucination (see stream_to_transcript).
        &WyomingEvent::audio_chunk(fmt, 0, voiced_chunk_bytes(180.0, 1500)),
    )
    .await
    .unwrap();

    let ev = read_event(&mut reader).await.unwrap().unwrap();
    let transcript = ev.transcript_text().unwrap_or_default().to_string();
    write_event(&mut writer, &WyomingEvent::audio_stop(40))
        .await
        .unwrap();

    let mut reply = String::new();
    let mut audio_starts = 0;
    let mut audio_stops = 0;
    while let Some(ev) = read_event(&mut reader).await.unwrap() {
        if let Some(tok) = ev.reply_token_text() {
            reply.push_str(tok);
        } else if ev.event_type == types::AUDIO_START {
            audio_starts += 1;
        } else if ev.event_type == types::AUDIO_STOP {
            audio_stops += 1;
        }
    }
    (transcript, reply, audio_starts, audio_stops)
}

/// Drive the device side of a *silent* turn: stream room-noise-level audio that
/// never clears the energy gate, then drain the relayed frames until the socket
/// closes. Returns `(relayed_transcript, reply_text, saw_listen)`.
async fn drive_device_silent(io: DuplexStream) -> (String, String, bool) {
    let (r, w) = split(io);
    let mut reader = BufReader::new(r);
    let mut writer = w;
    let fmt = AudioFormat::PCM_16K_MONO;

    write_event(&mut writer, &test_start(fmt)).await.unwrap();
    // Sub-threshold audio: below `voice_rms_threshold`, so the orchestrator's VAD
    // never latches speech and this finalizes as a no-speech turn — even though the
    // mock STT still "hears" (hallucinates) a transcript from it.
    write_event(
        &mut writer,
        &WyomingEvent::audio_chunk(fmt, 0, vec![1, 0, 2, 0]),
    )
    .await
    .unwrap();

    let mut transcript = String::new();
    let mut reply = String::new();
    let mut saw_listen = false;
    while let Some(ev) = read_event(&mut reader).await.unwrap() {
        if ev.is_transcript() {
            transcript = ev.transcript_text().unwrap_or_default().to_string();
            continue;
        }
        if let Some(tok) = ev.reply_token_text() {
            reply.push_str(tok);
            continue;
        }
        if ev.event_type == types::LISTEN {
            saw_listen = true;
        }
        // The orchestrator ends a silent turn with an `audio-stop` (and no
        // `ambient-listen`); that's our cue that the turn is over.
        if ev.event_type == types::AUDIO_STOP {
            break;
        }
    }
    (transcript, reply, saw_listen)
}

/// Drive the device side of a turn while the **audio-diagnostics** screen is up: the
/// `audio-start` carries a `screen: {kind: "diagnostics"}` block, and the audio is voiced
/// so a real transcript is produced. Drains relayed frames until the socket's turn ends.
/// Returns `(relayed_transcript, reply_text, saw_listen)`. A diagnostics turn must echo
/// the transcript and then stop — no reply tokens, no follow-up listen.
async fn drive_device_diagnostics(io: DuplexStream) -> (String, String, bool) {
    let (r, w) = split(io);
    let mut reader = BufReader::new(r);
    let mut writer = w;
    let fmt = AudioFormat::PCM_16K_MONO;

    // Stamp the diagnostics display context onto the turn's `audio-start`, exactly as the
    // device does when the Audio Diagnostics screen is foreground.
    let mut start = test_start(fmt);
    start.data["screen"] = json!({ "kind": "diagnostics" });
    write_event(&mut writer, &start).await.unwrap();
    // Voiced audio so the VAD latches speech and STT returns a real transcript.
    write_event(
        &mut writer,
        &WyomingEvent::audio_chunk(fmt, 0, voiced_chunk_bytes(180.0, 1500)),
    )
    .await
    .unwrap();

    let mut transcript = String::new();
    let mut reply = String::new();
    let mut saw_listen = false;
    while let Some(ev) = read_event(&mut reader).await.unwrap() {
        if ev.is_transcript() {
            transcript = ev.transcript_text().unwrap_or_default().to_string();
            // Like the real device: take the transcript and end the mic stream.
            write_event(&mut writer, &WyomingEvent::audio_stop(40))
                .await
                .unwrap();
            continue;
        }
        if let Some(tok) = ev.reply_token_text() {
            reply.push_str(tok);
            continue;
        }
        if ev.event_type == types::LISTEN {
            saw_listen = true;
        }
        // The diagnostics turn ends with a bare `audio-stop` (no reply, no listen).
        if ev.event_type == types::AUDIO_STOP {
            break;
        }
    }
    (transcript, reply, saw_listen)
}

fn build_pipeline(memory: Arc<MemoryStore>) -> Pipeline {
    Pipeline::new(
        Arc::new(MockLlm::new("You said: {msg}")),
        memory,
        "test persona",
        None,
        Duration::from_secs(5),
    )
}

async fn run_one_turn(
    pipeline: &Pipeline,
    connector: &MockConnector,
) -> ((String, String, Vec<String>), Vec<TurnEvent>) {
    let (dev_pipeline, dev_test) = tokio::io::duplex(64 * 1024);
    let (pr, pw) = split(dev_pipeline);
    let mut device = DynConnection::from_io(pr, pw);

    let device_task = tokio::spawn(drive_device(dev_test));

    let mut events = Vec::new();
    {
        let mut on_event = |e: TurnEvent| events.push(e);
        run_turn(pipeline, &mut device, connector, &mut on_event)
            .await
            .expect("turn runs");
    }

    let device_out = device_task.await.unwrap();
    (device_out, events)
}

/// An out-of-band `ambient-speak` announcement (a fired timer's "Time's up …")
/// synthesizes the phrase with Piper and streams one self-contained audio stream
/// (`audio-start` → `audio-chunk`… → `audio-stop`) back to the device, outside any
/// voice turn.
#[tokio::test]
async fn announce_synthesizes_and_streams_audio_to_device() {
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = build_pipeline(memory);
    let connector = MockConnector::new(""); // transcript unused for announce

    let (dev_pipeline, dev_test) = tokio::io::duplex(64 * 1024);
    let (pr, pw) = split(dev_pipeline);
    let mut device = DynConnection::from_io(pr, pw);

    // Device side: collect the streamed announcement audio frame kinds until stop.
    let reader_task = tokio::spawn(async move {
        let (r, _w) = split(dev_test);
        let mut reader = BufReader::new(r);
        let mut kinds = Vec::new();
        while let Ok(Some(ev)) = read_event(&mut reader).await {
            let kind = ev.event_type.clone();
            kinds.push(kind.clone());
            if kind == types::AUDIO_STOP {
                break;
            }
        }
        kinds
    });

    pipeline
        .announce(&mut device, &connector, "Time's up for pasta")
        .await
        .expect("announce streams audio");
    drop(device); // close the writer so the reader task can finish

    let kinds = reader_task.await.unwrap();
    assert_eq!(kinds.first().map(String::as_str), Some(types::AUDIO_START));
    assert!(
        kinds.iter().any(|k| k == types::AUDIO_CHUNK),
        "got some audio: {kinds:?}"
    );
    assert_eq!(kinds.last().map(String::as_str), Some(types::AUDIO_STOP));

    // Exactly the requested phrase was synthesized by Piper.
    assert_eq!(
        *connector.synthesized.lock().unwrap(),
        vec!["Time's up for pasta".to_string()]
    );
}

#[tokio::test]
async fn full_turn_streams_transcript_reply_and_tts_audio() {
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = build_pipeline(memory.clone());
    let connector = MockConnector::new("turn on the lights");

    let ((transcript, reply, tts_kinds), events) = run_one_turn(&pipeline, &connector).await;

    assert_eq!(transcript, "turn on the lights");
    // The reply was relayed to the device token-by-token (Phase 5) and reassembles
    // to the full LLM reply.
    assert_eq!(reply, "You said: turn on the lights");
    assert_eq!(
        tts_kinds,
        vec![
            types::AUDIO_START.to_string(),
            types::AUDIO_CHUNK.to_string(),
            types::AUDIO_STOP.to_string(),
        ],
        "device receives a complete TTS audio stream"
    );

    assert!(events.contains(&TurnEvent::Transcript("turn on the lights".to_string())));
    assert!(events.contains(&TurnEvent::Reply(
        "You said: turn on the lights".to_string()
    )));
    assert!(events.contains(&TurnEvent::Speaking));
    assert_eq!(events.last(), Some(&TurnEvent::Finished));

    // Piper was asked to synthesize exactly the LLM reply. This reply has no
    // sentence-terminal punctuation, so it flushes as a single chunk at end of
    // stream.
    assert_eq!(
        *connector.synthesized.lock().unwrap(),
        vec!["You said: turn on the lights".to_string()]
    );
}

/// A silent room must not produce a phantom turn. The STT server hallucinates
/// "Thank you." on the forwarded silence (as faster-whisper does on non-speech
/// audio), but because the orchestrator's energy VAD never detected speech, that
/// transcript is discarded: no reply, no TTS, and — crucially — no `ambient-listen`,
/// so the follow-up chain terminates instead of looping on its own hallucinations.
#[tokio::test]
async fn silent_turn_discards_stt_hallucination_and_ends_the_chain() {
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = build_pipeline(memory);
    // The canonical Whisper-on-silence hallucination.
    let connector = MockConnector::new("Thank you.");

    let (dev_pipeline, dev_test) = tokio::io::duplex(64 * 1024);
    let (pr, pw) = split(dev_pipeline);
    let mut device = DynConnection::from_io(pr, pw);
    let device_task = tokio::spawn(drive_device_silent(dev_test));

    let mut events = Vec::new();
    {
        let mut on_event = |e: TurnEvent| events.push(e);
        run_turn(&pipeline, &mut device, &connector, &mut on_event)
            .await
            .expect("turn runs");
    }
    let (transcript, reply, saw_listen) = device_task.await.unwrap();

    // The hallucinated text never reaches the device as a real transcript…
    assert_eq!(transcript, "", "hallucinated transcript must be discarded");
    // …no reply is generated or spoken…
    assert_eq!(reply, "", "no reply for a discarded no-speech turn");
    assert!(
        connector.synthesized.lock().unwrap().is_empty(),
        "TTS must not run for a discarded no-speech turn"
    );
    // …and no follow-up listen is issued, so a quiet room can't self-perpetuate.
    assert!(
        !saw_listen,
        "no ambient-listen after a discarded no-speech turn"
    );
    // The pipeline still completes cleanly (sleeps on silence).
    assert_eq!(events.last(), Some(&TurnEvent::Finished));
}

/// When the Audio Diagnostics screen is foreground, a wake-word turn must transcribe
/// speech and echo the words to the device for display, but the audio must NOT be
/// processed any further: no LLM, no TTS, no speaker ID, no follow-up listen. The screen
/// is a diagnostic surface only.
#[tokio::test]
async fn diagnostics_screen_transcribes_but_never_invokes_the_llm() {
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = build_pipeline(memory);
    let connector = MockConnector::new("testing one two three");

    let (dev_pipeline, dev_test) = tokio::io::duplex(64 * 1024);
    let (pr, pw) = split(dev_pipeline);
    let mut device = DynConnection::from_io(pr, pw);
    let device_task = tokio::spawn(drive_device_diagnostics(dev_test));

    let mut events = Vec::new();
    {
        let mut on_event = |e: TurnEvent| events.push(e);
        run_turn(&pipeline, &mut device, &connector, &mut on_event)
            .await
            .expect("turn runs");
    }
    let (transcript, reply, saw_listen) = device_task.await.unwrap();

    // The words are transcribed and echoed to the screen…
    assert_eq!(
        transcript, "testing one two three",
        "diagnostics turn must echo the STT transcript to the device"
    );
    // …but nothing is sent to the LLM / spoken back…
    assert_eq!(reply, "", "diagnostics turn must not produce an LLM reply");
    assert!(
        connector.synthesized.lock().unwrap().is_empty(),
        "diagnostics turn must not run TTS"
    );
    // …and no follow-up listen is issued (it is not a conversational turn).
    assert!(
        !saw_listen,
        "diagnostics turn must not issue ambient-listen"
    );

    // The orchestrator never ran the LLM/speaker/reply stages — only Streaming,
    // Transcript, and a clean Finished.
    assert!(
        events
            .iter()
            .any(|e| matches!(e, TurnEvent::Transcript(t) if t == "testing one two three")),
        "the transcript event still fires for display"
    );
    assert!(
        !events.iter().any(|e| matches!(
            e,
            TurnEvent::ReplyToken(_)
                | TurnEvent::Reply(_)
                | TurnEvent::Speaker(_)
                | TurnEvent::Speaking
                | TurnEvent::MemoryStored(_)
        )),
        "no LLM/speaker/TTS/memory stages run on a diagnostics turn"
    );
    assert_eq!(events.last(), Some(&TurnEvent::Finished));
}

#[tokio::test]
async fn two_devices_share_one_pipeline_and_each_reply_goes_to_its_own_socket() {
    // Multiple displays attach to a single orchestrator. The shared `Pipeline`
    // is reused across connections, but each turn drives its own borrowed socket,
    // so a reply must land on the device that asked — never cross-routed to the
    // other display. Run two turns concurrently through one shared pipeline with
    // distinct transcripts and assert each device sees only its own transcript +
    // reply.
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = build_pipeline(memory);

    let connector_a = MockConnector::new("device A question");
    let connector_b = MockConnector::new("device B question");

    let ((out_a, _ev_a), (out_b, _ev_b)) = tokio::join!(
        run_one_turn(&pipeline, &connector_a),
        run_one_turn(&pipeline, &connector_b),
    );

    let (transcript_a, reply_a, _) = out_a;
    let (transcript_b, reply_b, _) = out_b;

    assert_eq!(transcript_a, "device A question");
    assert_eq!(reply_a, "You said: device A question");
    assert_eq!(transcript_b, "device B question");
    assert_eq!(reply_b, "You said: device B question");

    // Cross-routing check: neither device saw the other's content.
    assert!(
        !reply_a.contains('B'),
        "device A reply leaked device B: {reply_a:?}"
    );
    assert!(
        !reply_b.contains('A'),
        "device B reply leaked device A: {reply_b:?}"
    );
}

/// An LLM that emits one complete sentence and then hangs forever, so a turn is
/// still generating when a barge-in arrives — letting us prove the orchestrator
/// aborts the in-flight reply instead of blocking on the stalled backend.
struct FirstThenHangLlm;

#[async_trait]
impl anamanti_core::llm::LlmBackend for FirstThenHangLlm {
    fn name(&self) -> &str {
        "first-then-hang"
    }
    async fn respond(
        &self,
        _turn: anamanti_core::llm::LlmTurn,
    ) -> Result<anamanti_core::llm::ReplyStream> {
        use futures_util::stream::{self, StreamExt};
        let s = stream::iter(vec![Ok("First sentence. ".to_string())]).chain(stream::pending());
        Ok(Box::pin(s))
    }
}

/// Drive the device side of a barge-in: stream audio, read the transcript, then —
/// after the first spoken sentence's audio arrives — send an `ambient-interrupt`
/// and keep draining until the socket closes.
async fn drive_device_and_barge_in(io: DuplexStream) {
    let (r, w) = split(io);
    let mut reader = BufReader::new(r);
    let mut writer = w;
    let fmt = AudioFormat::PCM_16K_MONO;

    write_event(&mut writer, &test_start(fmt)).await.unwrap();
    write_event(
        &mut writer,
        // Voiced audio (clears the energy gate for MIN_SPEECH_ONSET) so the
        // orchestrator latches `speech_started` and accepts the transcript. A
        // sub-threshold chunk would now be treated as a no-speech finalize and the
        // transcript discarded as a likely STT hallucination (see stream_to_transcript).
        &WyomingEvent::audio_chunk(fmt, 0, voiced_chunk_bytes(180.0, 1500)),
    )
    .await
    .unwrap();

    // Transcript, then end our mic input (STREAMING → SPEAKING).
    let _ = read_event(&mut reader).await.unwrap().unwrap();
    write_event(&mut writer, &WyomingEvent::audio_stop(40))
        .await
        .unwrap();

    // Once the first sentence's audio starts arriving, barge in. (Per-sentence
    // audio-stops are coalesced away now, so trigger on the first audio-chunk.)
    while let Some(ev) = read_event(&mut reader).await.unwrap() {
        if ev.event_type == types::AUDIO_CHUNK {
            write_event(&mut writer, &WyomingEvent::interrupt())
                .await
                .unwrap();
            break;
        }
    }
    // Drain anything still in flight until the server closes.
    while (read_event(&mut reader).await).unwrap_or(None).is_some() {}
}

#[tokio::test]
async fn barge_in_aborts_an_in_flight_reply() {
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = Pipeline::new(
        Arc::new(FirstThenHangLlm),
        memory,
        "test persona",
        None,
        Duration::from_secs(30),
    );
    let connector = MockConnector::new("say something");

    let (dev_pipeline, dev_test) = tokio::io::duplex(64 * 1024);
    let (pr, pw) = split(dev_pipeline);
    let mut device = DynConnection::from_io(pr, pw);
    let device_task = tokio::spawn(drive_device_and_barge_in(dev_test));

    // The turn must return promptly on barge-in even though the LLM never finishes.
    let mut on_event = |_e: TurnEvent| {};
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        run_turn(&pipeline, &mut device, &connector, &mut on_event),
    )
    .await
    .expect("barge-in aborts the turn instead of hanging on the stalled LLM");
    outcome.expect("turn runs");
    drop(device);
    device_task.await.unwrap();

    // Only the first sentence was ever synthesized; the hung remainder was aborted.
    assert_eq!(
        *connector.synthesized.lock().unwrap(),
        vec!["First sentence.".to_string()],
    );
}

#[tokio::test]
async fn multi_sentence_reply_is_synthesized_sentence_by_sentence() {
    // A reply with two sentences should be flushed to Piper as two separate
    // `synthesize` chunks (streaming TTS), producing two audio bursts — not one
    // whole-reply synthesis. This is what lets playback of sentence 1 begin before
    // sentence 2 has finished generating.
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = Pipeline::new(
        Arc::new(MockLlm::new("First part. Second part.")),
        memory,
        "test persona",
        None,
        Duration::from_secs(5),
    );
    let connector = MockConnector::new("say something");

    let (dev_pipeline, dev_test) = tokio::io::duplex(64 * 1024);
    let (pr, pw) = split(dev_pipeline);
    let mut device = DynConnection::from_io(pr, pw);
    let device_task = tokio::spawn(drive_device_until_close(dev_test));

    {
        let mut on_event = |_e: TurnEvent| {};
        run_turn(&pipeline, &mut device, &connector, &mut on_event)
            .await
            .expect("turn runs");
    }
    drop(device); // close the socket so the device driver sees EOF

    let (transcript, reply, audio_starts, audio_stops) = device_task.await.unwrap();
    assert_eq!(transcript, "say something");
    assert_eq!(reply, "First part. Second part.");
    assert_eq!(
        *connector.synthesized.lock().unwrap(),
        vec!["First part.".to_string(), "Second part.".to_string()],
        "each sentence is synthesized as its own Piper chunk (streaming TTS)"
    );
    // ...but the device sees one coalesced audio stream, so its turn state machine
    // (which ends on the first audio-stop) plays the whole reply, not just sentence 1.
    assert_eq!(audio_starts, 1, "one coalesced audio-start for the turn");
    assert_eq!(audio_stops, 1, "one coalesced audio-stop for the turn");
}

#[tokio::test]
async fn inferred_facts_are_persisted_across_a_turn() {
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = build_pipeline(memory.clone());
    let connector = MockConnector::new("my name is Sam");

    let (_, events) = run_one_turn(&pipeline, &connector).await;

    assert!(events
        .iter()
        .any(|e| matches!(e, TurnEvent::MemoryStored(c) if c == "The user's name is Sam")));
    let stored = memory.list().unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].content, "The user's name is Sam");
    assert_eq!(stored[0].kind, MemoryKind::Fact);
}

// ---- Phase B: per-person identification end to end -------------------------

/// Synthesize `ms` of a pure tone at `hz` as little-endian PCM16 bytes — a mock
/// "voice" loud enough to pass the orchestrator's energy gate and long enough to
/// clear the speaker-ID minimum-speech floor.
fn voiced_chunk_bytes(hz: f32, ms: usize) -> Vec<u8> {
    let n = 16_000usize * ms / 1000;
    let mut out = Vec::with_capacity(n * 2);
    for t in 0..n {
        let x = (std::f32::consts::TAU * hz * t as f32 / 16_000.0).sin();
        out.extend_from_slice(&((x * 8000.0) as i16).to_le_bytes());
    }
    out
}

/// Like [`drive_device`] but streams a single ~1.5 s voiced chunk at pitch `hz`
/// (so speaker ID runs), returning `(transcript_seen, reply_text)`.
async fn drive_device_voiced(io: DuplexStream, hz: f32, followup_depth: u32) -> (String, String) {
    let (r, w) = split(io);
    let mut reader = BufReader::new(r);
    let mut writer = w;
    let fmt = AudioFormat::PCM_16K_MONO;

    let mut start = test_start(fmt);
    if followup_depth > 0 {
        if let serde_json::Value::Object(map) = &mut start.data {
            map.insert("followup".into(), json!(true));
            map.insert("followup_depth".into(), json!(followup_depth));
        }
    }
    write_event(&mut writer, &start).await.unwrap();
    write_event(
        &mut writer,
        &WyomingEvent::audio_chunk(fmt, 0, voiced_chunk_bytes(hz, 2600)),
    )
    .await
    .unwrap();

    let ev = read_event(&mut reader).await.unwrap().unwrap();
    let transcript = ev.transcript_text().unwrap_or_default().to_string();
    write_event(&mut writer, &WyomingEvent::audio_stop(2620))
        .await
        .unwrap();

    let mut reply = String::new();
    while let Some(ev) = read_event(&mut reader).await.unwrap() {
        if let Some(tok) = ev.reply_token_text() {
            reply.push_str(tok);
            continue;
        }
        if ev.event_type == types::AUDIO_STOP {
            break;
        }
    }
    (transcript, reply)
}

/// Drive one voiced turn at pitch `hz` through a speaker-enabled pipeline.
async fn run_voiced_turn(
    pipeline: &Pipeline,
    transcript: &str,
    hz: f32,
) -> (String, Vec<TurnEvent>) {
    run_voiced_turn_at_depth(pipeline, transcript, hz, 0).await
}

/// [`run_voiced_turn`] as a follow-up turn of the given `followup_depth`.
async fn run_voiced_turn_at_depth(
    pipeline: &Pipeline,
    transcript: &str,
    hz: f32,
    followup_depth: u32,
) -> (String, Vec<TurnEvent>) {
    let connector = MockConnector::new(transcript);
    let (dev_pipeline, dev_test) = tokio::io::duplex(256 * 1024);
    let (pr, pw) = split(dev_pipeline);
    let mut device = DynConnection::from_io(pr, pw);
    let device_task = tokio::spawn(drive_device_voiced(dev_test, hz, followup_depth));

    let mut events = Vec::new();
    {
        let mut on_event = |e: TurnEvent| events.push(e);
        run_turn(pipeline, &mut device, &connector, &mut on_event)
            .await
            .expect("turn runs");
    }
    let (_, reply) = device_task.await.unwrap();
    (reply, events)
}

/// Pull the identified [`SpeakerContext`] out of a turn's events.
fn speaker_of(events: &[TurnEvent]) -> SpeakerContext {
    events
        .iter()
        .find_map(|e| match e {
            TurnEvent::Speaker(s) => Some(s.clone()),
            _ => None,
        })
        .expect("a Speaker event was emitted")
}

/// TODO.md §5.1: an unmatched voice on a follow-up turn is unknown — it never mints a
/// new anonymous cluster — while the same voice on a fresh turn does.
#[tokio::test]
async fn follow_up_turn_never_mints_a_new_voice() {
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let speaker = Arc::new(SpeakerService::new(
        Arc::new(MockSpeakerEmbedder::default()),
        SpeakerRegistry::open_in_memory().unwrap(),
        SpeakerThresholds::default(),
    ));
    let pipeline = Pipeline::new(
        Arc::new(MockLlm::new("ok")),
        memory,
        "test persona",
        None,
        Duration::from_secs(5),
    )
    .with_speaker(speaker.clone());

    let (_, ev) = run_voiced_turn(&pipeline, "what's the weather", 150.0).await;
    assert!(speaker_of(&ev).is_new);
    assert_eq!(speaker.registry().count().unwrap(), 1);

    // A follow-up in a voice that matches nobody: unknown, nothing minted, and the
    // nearest score is still recorded.
    let (_, ev) = run_voiced_turn_at_depth(&pipeline, "and tomorrow?", 600.0, 1).await;
    let s = speaker_of(&ev);
    assert!(s.is_unknown(), "{s:?}");
    assert!(
        !s.inherited,
        "a compared, unmatched voice is never inherited"
    );
    assert_eq!(s.confidence, 0.0, "no score for an unattributed voice");
    assert!(
        s.nearest.is_some(),
        "the nearest voiceprint's score is kept"
    );
    assert_eq!(speaker.registry().count().unwrap(), 1);

    // The same voice opening a fresh turn is a new voice.
    let (_, ev) = run_voiced_turn(&pipeline, "hello", 600.0).await;
    assert!(speaker_of(&ev).is_new);
    assert_eq!(speaker.registry().count().unwrap(), 2);
}

#[tokio::test]
async fn per_person_identification_scopes_memory_and_context() {
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let speaker = Arc::new(SpeakerService::new(
        Arc::new(MockSpeakerEmbedder::default()),
        SpeakerRegistry::open_in_memory().unwrap(),
        SpeakerThresholds::default(),
    ));
    // The reply echoes the system prompt so we can assert the identity line.
    let pipeline = Pipeline::new(
        Arc::new(MockLlm::new("[{sys}]")),
        memory.clone(),
        "test persona",
        None,
        Duration::from_secs(5),
    )
    .with_speaker(speaker.clone());

    // Turn 1 — a brand-new voice says its name. A cluster is minted, but a new voice
    // is not a confident identity: the name fact is kept *unattributed* (best guess =
    // the new cluster) and the voiceprint is not named by speech.
    let (reply1, ev1) = run_voiced_turn(&pipeline, "my name is Sam", 180.0).await;
    let sam = speaker_of(&ev1);
    assert!(sam.is_new, "first voice creates a cluster");
    assert_eq!(sam.resolution, SpeakerResolution::New);
    assert!(reply1.contains("I don't know your voice yet"), "{reply1:?}");
    assert_eq!(
        speaker
            .registry()
            .get(&sam.speaker_id)
            .unwrap()
            .unwrap()
            .name,
        None
    );
    let pending = memory.list_unknown().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].content, "The user's name is Sam");
    assert_eq!(
        pending[0].candidate_speaker_id.as_deref(),
        Some(sam.speaker_id.as_str())
    );

    // Name the cluster on the People screen (an admin rename).
    speaker.registry().rename(&sam.speaker_id, "Sam").unwrap();

    // Turn 2 — same voice, confidently identified: the preference is Sam's, and the
    // system prompt greets him by name.
    let (reply2, ev2) = run_voiced_turn(&pipeline, "I like jazz", 180.0).await;
    let sam2 = speaker_of(&ev2);
    assert_eq!(sam2.speaker_id, sam.speaker_id, "same voice re-identifies");
    assert_eq!(sam2.resolution, SpeakerResolution::Identified);
    assert!(
        reply2.contains("You are speaking with Sam."),
        "identity line reached the LLM: {reply2:?}"
    );

    // Turn 3 — a different voice (high pitch): a distinct, new cluster whose personal
    // fact is unattributed; turn 4 — the same voice again, now identified.
    let (_, ev3) = run_voiced_turn(&pipeline, "I like tea", 600.0).await;
    let dana = speaker_of(&ev3);
    assert_ne!(
        dana.speaker_id, sam.speaker_id,
        "different voice, new cluster"
    );
    assert!(dana.is_new);
    let (_, ev4) = run_voiced_turn(&pipeline, "I like tea", 600.0).await;
    assert_eq!(speaker_of(&ev4).resolution, SpeakerResolution::Identified);

    // Memory is per-person: Sam's scope has jazz, never Dana's tea, and never the
    // unattributed name fact.
    let hits = |reader: Option<&str>, q: &str| -> Vec<String> {
        memory
            .search_scoped(q, reader, 10)
            .unwrap()
            .into_iter()
            .map(|m| m.content)
            .collect()
    };
    let sam_hits = hits(Some(&sam.speaker_id), "jazz tea Sam name");
    assert!(sam_hits.iter().any(|c| c.contains("jazz")));
    assert!(!sam_hits.iter().any(|c| c.contains("tea")));
    assert!(!sam_hits.iter().any(|c| c.contains("name is Sam")));
    let dana_hits = hits(Some(&dana.speaker_id), "jazz tea");
    assert!(dana_hits.iter().any(|c| c.contains("tea")));
    assert!(!dana_hits.iter().any(|c| c.contains("jazz")));
    assert!(
        hits(None, "jazz tea Sam name").is_empty(),
        "an unknown voice sees nothing personal"
    );

    assert_eq!(speaker.registry().count().unwrap(), 2, "exactly two people");
}

/// The reported bug (SpeakerScopedMemoryPlan.md §0): "I am Brendan" said by one voice
/// must not make "who am I?" answer "Brendan" for another voice — and an unrecognized
/// voice must be told so instead of being guessed.
#[tokio::test]
async fn who_am_i_depends_on_the_voice_not_on_remembered_text() {
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let speaker = Arc::new(SpeakerService::new(
        Arc::new(MockSpeakerEmbedder::default()),
        SpeakerRegistry::open_in_memory().unwrap(),
        SpeakerThresholds::default(),
    ));
    let pipeline = Pipeline::new(
        Arc::new(MockLlm::new("[{sys}]")),
        memory.clone(),
        "test persona",
        None,
        Duration::from_secs(5),
    )
    .with_speaker(speaker.clone());
    pipeline.settings().apply_household(&Household {
        members: vec![
            HouseholdMember {
                name: "Brendon".into(),
                relationship: Some("Father".into()),
                ..Default::default()
            },
            HouseholdMember {
                name: "Kristina".into(),
                relationship: Some("Mother".into()),
                ..Default::default()
            },
        ],
        ..Default::default()
    });

    // An unattributed "my name is Brendan" from before (the production row).
    memory
        .add_in(
            MemoryKind::Fact,
            "The user's name is Brendan",
            anamanti_core::memory::MemorySource::Explicit,
            &MemoryScope::Unknown { candidate: None },
            &Default::default(),
        )
        .unwrap();

    // Both people have voiceprints: Brendon's was named by speech with the STT
    // spelling, Kristina's ("Christina") renamed on the People screen.
    let (_, ev) = run_voiced_turn(&pipeline, "hello there", 180.0).await;
    let brendon = speaker_of(&ev).speaker_id;
    let (_, ev) = run_voiced_turn(&pipeline, "hello there", 600.0).await;
    let kristina = speaker_of(&ev).speaker_id;
    speaker.registry().rename(&kristina, "Christina").unwrap();

    // Brendon, now confidently identified and still anonymous, says his name: the
    // voiceprint is labelled with the roster spelling.
    let (reply, _) = run_voiced_turn(&pipeline, "My name is Brendan.", 180.0).await;
    assert!(reply.contains("Nice to meet you, Brendon!"), "{reply:?}");
    assert_eq!(
        speaker
            .registry()
            .get(&brendon)
            .unwrap()
            .unwrap()
            .name
            .as_deref(),
        Some("Brendon")
    );

    // Each voice gets its own answer, in the roster's spelling.
    let (reply, _) = run_voiced_turn(&pipeline, "Who am I?", 600.0).await;
    assert_eq!(reply, "You're Kristina.");
    let (reply, _) = run_voiced_turn(&pipeline, "What's my name?", 180.0).await;
    assert_eq!(reply, "You're Brendon.");

    // Kristina's System-2 prompt never carries Brendon's name fact, and names her.
    let (prompt, _) = run_voiced_turn(&pipeline, "tell me something about my name", 600.0).await;
    assert!(
        prompt.contains("You are speaking with Kristina (Mother), who lives here."),
        "{prompt}"
    );
    assert!(!prompt.contains("name is Brendan"), "{prompt}");

    // Kristina saying "my name is Brendan" can't relabel either voiceprint.
    let (reply, _) = run_voiced_turn(&pipeline, "my name is Brendan", 600.0).await;
    assert!(
        reply.contains("I know your voice as Christina"),
        "{reply:?}"
    );
    assert_eq!(
        speaker
            .registry()
            .get(&brendon)
            .unwrap()
            .unwrap()
            .name
            .as_deref(),
        Some("Brendon")
    );
}

// ---- Follow-up listening (question → reopen mic + history) ------------------

/// Drive the device side of a turn whose opening `audio-start` carries the given
/// follow-up `depth` (0 = an ordinary wake-word turn). Returns `(frame types in order
/// with reply-tokens filtered out, the `wait_secs` of the first `ambient-listen` seen)`.
async fn drive_device_collect_kinds(
    io: DuplexStream,
    followup_depth: u32,
) -> (Vec<String>, Option<u32>) {
    drive_device_collect_kinds_from(io, followup_depth, test_start(AudioFormat::PCM_16K_MONO)).await
}

/// [`drive_device_collect_kinds`] opening with `start` (e.g. a display that sends no
/// `device_id`).
async fn drive_device_collect_kinds_from(
    io: DuplexStream,
    followup_depth: u32,
    mut start: WyomingEvent,
) -> (Vec<String>, Option<u32>) {
    let (r, w) = split(io);
    let mut reader = BufReader::new(r);
    let mut writer = w;
    let fmt = AudioFormat::PCM_16K_MONO;

    if followup_depth > 0 {
        if let serde_json::Value::Object(map) = &mut start.data {
            map.insert("followup".into(), json!(true));
            map.insert("followup_depth".into(), json!(followup_depth));
        }
    }
    write_event(&mut writer, &start).await.unwrap();
    write_event(
        &mut writer,
        // Voiced audio (clears the energy gate for MIN_SPEECH_ONSET) so the
        // orchestrator latches `speech_started` and accepts the transcript. A
        // sub-threshold chunk would now be treated as a no-speech finalize and the
        // transcript discarded as a likely STT hallucination (see stream_to_transcript).
        &WyomingEvent::audio_chunk(fmt, 0, voiced_chunk_bytes(180.0, 1500)),
    )
    .await
    .unwrap();

    let ev = read_event(&mut reader).await.unwrap().unwrap();
    assert!(ev.is_transcript());
    // A turn that ends straight after the transcript (a follow-up "thanks") may already
    // have closed the socket, so this stop can fail harmlessly.
    write_event(&mut writer, &WyomingEvent::audio_stop(40))
        .await
        .ok();

    let mut kinds = Vec::new();
    let mut listen_wait: Option<u32> = None;
    while let Some(ev) = read_event(&mut reader).await.unwrap() {
        if ev.reply_token_text().is_some() {
            continue;
        }
        if ev.event_type == types::LISTEN && listen_wait.is_none() {
            listen_wait = Some(
                ev.data
                    .get("wait_secs")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32,
            );
        }
        kinds.push(ev.event_type.clone());
    }
    (kinds, listen_wait)
}

#[tokio::test]
async fn question_reply_reopens_the_mic_with_the_long_window() {
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    // A reply that ends in a question mark gets the longer (10 s) listen window.
    let pipeline = Pipeline::new(
        Arc::new(MockLlm::new("Which one?")),
        memory,
        "test persona",
        None,
        Duration::from_secs(5),
    );
    let connector = MockConnector::new("play some music");

    let (dev_pipeline, dev_test) = tokio::io::duplex(64 * 1024);
    let (pr, pw) = split(dev_pipeline);
    let mut device = DynConnection::from_io(pr, pw);
    let device_task = tokio::spawn(drive_device_collect_kinds(dev_test, 0));

    {
        let mut on_event = |_e: TurnEvent| {};
        run_turn(&pipeline, &mut device, &connector, &mut on_event)
            .await
            .expect("turn runs");
    }
    drop(device);
    let (kinds, listen_wait) = device_task.await.unwrap();

    // The device got an `ambient-listen` frame, before the final audio-stop (the
    // device ends its turn on the first audio-stop), with the 10 s question window.
    let listen = kinds
        .iter()
        .position(|k| k == types::LISTEN)
        .unwrap_or_else(|| panic!("expected an ambient-listen frame; saw {kinds:?}"));
    let stop = kinds
        .iter()
        .rposition(|k| k == types::AUDIO_STOP)
        .expect("audio-stop sent");
    assert!(
        listen < stop,
        "listen must precede audio-stop; saw {kinds:?}"
    );
    assert_eq!(listen_wait, Some(10), "question → 10 s window");
}

#[tokio::test]
async fn statement_reply_reopens_the_mic_with_the_short_window() {
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    // Every reply now reopens the mic; a non-question reply gets the shorter (5 s) window.
    let pipeline = build_pipeline(memory);
    let connector = MockConnector::new("turn on the lights");

    let (dev_pipeline, dev_test) = tokio::io::duplex(64 * 1024);
    let (pr, pw) = split(dev_pipeline);
    let mut device = DynConnection::from_io(pr, pw);
    let device_task = tokio::spawn(drive_device_collect_kinds(dev_test, 0));

    {
        let mut on_event = |_e: TurnEvent| {};
        run_turn(&pipeline, &mut device, &connector, &mut on_event)
            .await
            .expect("turn runs");
    }
    drop(device);
    let (kinds, listen_wait) = device_task.await.unwrap();

    assert!(
        kinds.iter().any(|k| k == types::LISTEN),
        "every reply reopens the mic; saw {kinds:?}"
    );
    assert_eq!(listen_wait, Some(5), "non-question → 5 s window");
}

#[tokio::test]
async fn followup_chain_stops_at_max_chain_when_capped() {
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    // With an explicit non-zero cap, an incoming turn already at the cap must NOT
    // reopen the mic again (the default cap is 0 = unlimited; here we set 2).
    let pipeline = Pipeline::new(
        Arc::new(MockLlm::new("Which one?")),
        memory,
        "test persona",
        None,
        Duration::from_secs(5),
    )
    .with_follow_up(FollowUpConfig {
        enabled: true,
        max_chain: 2,
        question_wait_secs: 10,
        reply_wait_secs: 5,
        history_turns: 5,
        history_window_secs: 600,
        end_after_task: true,
    });
    let connector = MockConnector::new("play some music");

    let (dev_pipeline, dev_test) = tokio::io::duplex(64 * 1024);
    let (pr, pw) = split(dev_pipeline);
    let mut device = DynConnection::from_io(pr, pw);
    // Incoming depth already at the cap (2).
    let device_task = tokio::spawn(drive_device_collect_kinds(dev_test, 2));

    {
        let mut on_event = |_e: TurnEvent| {};
        run_turn(&pipeline, &mut device, &connector, &mut on_event)
            .await
            .expect("turn runs");
    }
    drop(device);
    let (kinds, _) = device_task.await.unwrap();

    assert!(
        !kinds.iter().any(|k| k == types::LISTEN),
        "the chain must stop at max_chain; saw {kinds:?}"
    );
}

/// An LLM backend that records the [`LlmTurn`] it was handed (so a test can assert
/// what history the pipeline fed it) and replies with a fixed, non-question phrase.
struct CapturingLlm {
    seen: Arc<Mutex<Option<LlmTurn>>>,
}

#[async_trait]
impl LlmBackend for CapturingLlm {
    fn name(&self) -> &str {
        "capturing"
    }
    async fn respond(&self, turn: LlmTurn) -> Result<ReplyStream> {
        *self.seen.lock().unwrap() = Some(turn);
        use futures_util::stream::{self};
        Ok(Box::pin(stream::once(async { Ok("Got it.".to_string()) })))
    }
}

#[tokio::test]
async fn follow_up_turn_includes_recent_history_in_the_prompt() {
    // Pre-populate a chat log with a recent turn, then drive a FOLLOW-UP turn and
    // assert the pipeline replayed that turn as conversation history to the LLM.
    let dir = std::env::temp_dir().join(format!("ambient_followup_hist_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("chatlog.jsonl");
    let _ = std::fs::remove_file(&path);
    let log = Arc::new(ChatLog::open(&path).unwrap());
    log.append(&ChatLogRecord {
        id: log.next_id(),
        turn_id: None,
        ts: now_secs(),
        session_id: "s-prev".to_string(),
        transcript: "what's the weather".to_string(),
        reply: "Where are you?".to_string(),
        memories_written: vec![],
        llm_backend: "mock".to_string(),
        model: None,
        speaker_id: "household".to_string(),
        speaker_name: None,
        timing: None,
        ..Default::default()
    })
    .unwrap();

    let seen = Arc::new(Mutex::new(None));
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = Pipeline::new(
        Arc::new(CapturingLlm { seen: seen.clone() }),
        memory,
        "test persona",
        None,
        Duration::from_secs(5),
    )
    .with_chatlog(log.clone());
    let connector = MockConnector::new("in Austin");

    let (dev_pipeline, dev_test) = tokio::io::duplex(64 * 1024);
    let (pr, pw) = split(dev_pipeline);
    let mut device = DynConnection::from_io(pr, pw);
    // depth 1 → this is a follow-up turn, so history should be included.
    let device_task = tokio::spawn(drive_device_collect_kinds(dev_test, 1));

    {
        let mut on_event = |_e: TurnEvent| {};
        run_turn(&pipeline, &mut device, &connector, &mut on_event)
            .await
            .expect("turn runs");
    }
    drop(device);
    device_task.await.unwrap();

    let turn = seen.lock().unwrap().take().expect("LLM was called");
    assert_eq!(
        turn.history,
        // Each replayed user message is labelled with who said it (decision D3); with
        // speaker ID off, every speaker is unknown.
        vec![(
            "[unknown speaker]: what's the weather".to_string(),
            "Where are you?".to_string()
        )],
        "the follow-up turn replays the recent turn as history"
    );
    assert_eq!(turn.user_message, "in Austin");

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn ordinary_turn_carries_no_history() {
    // The same chat log, but an ORDINARY turn (depth 0) must stay single-turn.
    let dir = std::env::temp_dir().join(format!("ambient_nohist_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("chatlog.jsonl");
    let _ = std::fs::remove_file(&path);
    let log = Arc::new(ChatLog::open(&path).unwrap());
    log.append(&ChatLogRecord {
        id: log.next_id(),
        turn_id: None,
        ts: now_secs(),
        session_id: "s-prev".to_string(),
        transcript: "hello".to_string(),
        reply: "Hi there.".to_string(),
        memories_written: vec![],
        llm_backend: "mock".to_string(),
        model: None,
        speaker_id: "household".to_string(),
        speaker_name: None,
        timing: None,
        ..Default::default()
    })
    .unwrap();

    let seen = Arc::new(Mutex::new(None));
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = Pipeline::new(
        Arc::new(CapturingLlm { seen: seen.clone() }),
        memory,
        "test persona",
        None,
        Duration::from_secs(5),
    )
    .with_chatlog(log.clone());
    let connector = MockConnector::new("what's up");

    let (dev_pipeline, dev_test) = tokio::io::duplex(64 * 1024);
    let (pr, pw) = split(dev_pipeline);
    let mut device = DynConnection::from_io(pr, pw);
    let device_task = tokio::spawn(drive_device_collect_kinds(dev_test, 0));

    {
        let mut on_event = |_e: TurnEvent| {};
        run_turn(&pipeline, &mut device, &connector, &mut on_event)
            .await
            .expect("turn runs");
    }
    drop(device);
    device_task.await.unwrap();

    let turn = seen.lock().unwrap().take().expect("LLM was called");
    assert!(
        turn.history.is_empty(),
        "an ordinary turn stays single-turn (no history)"
    );

    std::fs::remove_dir_all(&dir).ok();
}

/// A System-2 turn writes ONE turn id to both its chat-log record and its prompt-log
/// record, so the console's Conversations view can show the exact prompt for a turn
/// (plans/CoreWebUIPlan.md, decision: join prompts to turns via `turn_id`).
#[tokio::test]
async fn chatlog_and_promptlog_share_the_turn_id() {
    use anamanti_core::memory::{chatlog, promptlog, PromptLog};
    let dir = std::env::temp_dir().join(format!("anamanti_turnid_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let chat_path = dir.join("chatlog.jsonl");
    let prompt_path = dir.join("promptlog.jsonl");
    let _ = std::fs::remove_file(&chat_path);
    let _ = std::fs::remove_file(&prompt_path);

    let seen = Arc::new(Mutex::new(None));
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = Pipeline::new(
        Arc::new(CapturingLlm { seen: seen.clone() }),
        memory,
        "test persona",
        None,
        Duration::from_secs(5),
    )
    .with_chatlog(Arc::new(ChatLog::open(&chat_path).unwrap()))
    .with_promptlog(Arc::new(PromptLog::open(&prompt_path).unwrap()));
    let connector = MockConnector::new("what is two plus two");

    let (dev_pipeline, dev_test) = tokio::io::duplex(64 * 1024);
    let (pr, pw) = split(dev_pipeline);
    let mut device = DynConnection::from_io(pr, pw);
    let device_task = tokio::spawn(drive_device_collect_kinds(dev_test, 0));
    {
        let mut on_event = |_e: TurnEvent| {};
        run_turn(&pipeline, &mut device, &connector, &mut on_event)
            .await
            .expect("turn runs");
    }
    drop(device);
    device_task.await.unwrap();

    let turns = chatlog::read_tail(&chat_path, 10).unwrap();
    let prompts = promptlog::read_tail(&prompt_path, 10).unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(prompts.len(), 1);
    let id = turns[0]
        .turn_id
        .clone()
        .expect("the chat record carries a turn id");
    assert!(id.starts_with("t-"), "turn id {id}");
    assert_eq!(prompts[0].turn_id.as_deref(), Some(id.as_str()));
    assert_eq!(prompts[0].user_message, "what is two plus two");

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn the_chat_log_records_how_each_turn_was_started() {
    // Issue #206: a touch-started turn sends the same `audio-start` as a wake-word one
    // plus `wake: "touch"`; the Core records it so Conversations can tell them apart.
    use anamanti_core::memory::chatlog;
    use anamanti_core::wyoming::protocol::{WAKE_TOUCH, WAKE_WORD};
    let dir = std::env::temp_dir().join(format!("anamanti_wake_src_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let chat_path = dir.join("chatlog.jsonl");
    let _ = std::fs::remove_file(&chat_path);
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline =
        build_pipeline(memory).with_chatlog(Arc::new(ChatLog::open(&chat_path).unwrap()));
    let connector = MockConnector::new("what is two plus two");

    for wake in [WAKE_TOUCH, WAKE_WORD, ""] {
        let (dev_pipeline, dev_test) = tokio::io::duplex(64 * 1024);
        let (pr, pw) = split(dev_pipeline);
        let mut device = DynConnection::from_io(pr, pw);
        let start = test_start(AudioFormat::PCM_16K_MONO).with_wake(wake);
        let device_task = tokio::spawn(drive_device_collect_kinds_from(dev_test, 0, start));
        {
            let mut on_event = |_e: TurnEvent| {};
            run_turn(&pipeline, &mut device, &connector, &mut on_event)
                .await
                .expect("turn runs");
        }
        drop(device);
        device_task.await.unwrap();
    }

    // Newest first: the unstamped (older display) turn, then word, then touch.
    let turns = chatlog::read_tail(&chat_path, 10).unwrap();
    let wakes: Vec<Option<String>> = turns
        .iter()
        .map(|t| t.timing.as_ref().and_then(|t| t.wake.clone()))
        .collect();
    assert_eq!(
        wakes,
        vec![None, Some("word".to_string()), Some("touch".to_string())]
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn explicit_remember_command_short_circuits_the_llm() {
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = build_pipeline(memory.clone());
    let connector = MockConnector::new("remember I like my coffee black");

    let (_, events) = run_one_turn(&pipeline, &connector).await;

    // The reply is the confirmation, not the mock LLM's "You said: …" echo.
    assert!(events.contains(&TurnEvent::Reply("Okay, I'll remember that.".to_string())));
    // The confirmation is what gets synthesized (one chunk).
    assert_eq!(
        *connector.synthesized.lock().unwrap(),
        vec!["Okay, I'll remember that.".to_string()]
    );

    let stored = memory.list().unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].content, "I like my coffee black");
    assert_eq!(stored[0].kind, MemoryKind::Preference);
}

/// System-1 fast path: when the decision engine resolves the `weather` intent, the
/// pipeline fetches the forecast, shows the full-screen weather widget, and speaks a
/// templated summary — **without** ever calling the LLM (System-2). A panicking LLM
/// backend proves the LLM is skipped. (plans/system1-fast-decisions.md, M1)
#[tokio::test]
async fn system1_weather_resolve_shows_widget_and_skips_the_llm() {
    use anamanti_core::settings::Household;
    use anamanti_core::system1::mock::MockDecider;
    use anamanti_core::weather::{CurrentConditions, WeatherProvider, WeatherReport};

    // Reaching System-2 on a resolved weather turn is a bug — panic loudly if it does.
    struct PanicLlm;
    #[async_trait]
    impl LlmBackend for PanicLlm {
        fn name(&self) -> &str {
            "panic"
        }
        async fn respond(&self, _turn: LlmTurn) -> Result<ReplyStream> {
            panic!("System-2 LLM must not run when System-1 resolves the weather intent");
        }
    }

    struct FakeWeather;
    #[async_trait]
    impl WeatherProvider for FakeWeather {
        async fn fetch(
            &self,
            location: &str,
            imperial: bool,
            _when: anamanti_core::weather::ForecastWhen,
        ) -> Result<WeatherReport> {
            Ok(WeatherReport {
                location_label: location.to_string(),
                units: if imperial {
                    "imperial".into()
                } else {
                    "metric".into()
                },
                when_label: String::new(),
                current: CurrentConditions {
                    temp: 18,
                    feels_like: 17,
                    weather_code: 3,
                    is_day: true,
                    high: 21,
                    low: 12,
                    description: "Partly cloudy".into(),
                },
                hourly: Vec::new(),
                ..Default::default()
            })
        }
    }

    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = Pipeline::new(
        Arc::new(PanicLlm),
        memory,
        "test persona",
        None,
        Duration::from_secs(5),
    )
    .with_system1(Arc::new(MockDecider::resolve("weather", 0.99)))
    .with_weather(Some(Arc::new(FakeWeather)));

    // The weather fast path needs a home location; set it on the live settings.
    let hh = Household {
        address: anamanti_core::household::HomeAddress {
            city: Some("Austin".to_string()),
            state: Some("Texas".to_string()),
            ..Default::default()
        },
        location: None,
        weather_units: Some("imperial".to_string()),
        members: Vec::new(),
    };
    pipeline.settings().apply_household(&hh);

    let connector = MockConnector::new("what's the weather");
    let ((transcript, reply, kinds), _events) = run_one_turn(&pipeline, &connector).await;

    assert_eq!(transcript, "what's the weather");
    // The device was shown the full-screen weather widget.
    assert!(
        kinds.iter().any(|k| k == types::WEATHER),
        "expected an anamanti-weather frame, got {kinds:?}"
    );
    // The spoken reply is the templated forecast (a System-2 reply would not name the
    // location/high, and PanicLlm would have panicked).
    assert!(reply.contains("Austin, Texas"), "reply was: {reply:?}");
    assert!(reply.contains("high"), "reply was: {reply:?}");
    // Exactly the summary was synthesized by Piper.
    let synths = connector.synthesized.lock().unwrap().clone();
    assert_eq!(synths.len(), 1, "one TTS chunk, got {synths:?}");
    assert!(synths[0].contains("Austin, Texas"));
    // A well-formed turn ends with a single coalesced audio-stop.
    assert_eq!(kinds.last().map(String::as_str), Some(types::AUDIO_STOP));
}

/// System-1 fast path, future day: "what's the weather tomorrow" must fetch *tomorrow's*
/// forecast (not today's) and speak that day — the regression where every System-1
/// weather turn was hard-wired to `ForecastWhen::Now`. A vague future ask with no
/// readable day ("this weekend") defers to System-2 instead of showing today.
#[tokio::test]
async fn system1_weather_tomorrow_fetches_tomorrows_forecast() {
    use anamanti_core::settings::Household;
    use anamanti_core::system1::{mock::MockDecider, Temporal};
    use anamanti_core::weather::{CurrentConditions, ForecastWhen, WeatherProvider, WeatherReport};

    /// Records every `when` it was asked for; labels a future-day report like the
    /// real providers do.
    #[derive(Default)]
    struct RecordingWeather {
        asked: std::sync::Mutex<Vec<ForecastWhen>>,
    }
    #[async_trait]
    impl WeatherProvider for RecordingWeather {
        async fn fetch(
            &self,
            location: &str,
            _imperial: bool,
            when: ForecastWhen,
        ) -> Result<WeatherReport> {
            self.asked.lock().unwrap().push(when);
            Ok(WeatherReport {
                location_label: location.to_string(),
                units: "imperial".into(),
                when_label: match when {
                    ForecastWhen::Now => String::new(),
                    ForecastWhen::Day(d) => d.format("%a, %b %-d").to_string(),
                },
                current: CurrentConditions {
                    high: 64,
                    low: 48,
                    description: "light rain".into(),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let hh = Household {
        address: anamanti_core::household::HomeAddress {
            city: Some("Austin".to_string()),
            state: Some("Texas".to_string()),
            ..Default::default()
        },
        location: None,
        weather_units: Some("imperial".to_string()),
        members: Vec::new(),
    };
    let build = |weather: Arc<RecordingWeather>| {
        let p = Pipeline::new(
            Arc::new(MockLlm::new("You said: {msg}")),
            Arc::new(MemoryStore::open_in_memory().unwrap()),
            "test persona",
            None,
            Duration::from_secs(5),
        )
        .with_system1(Arc::new(MockDecider::resolve_with_temporal(
            "weather",
            0.99,
            Temporal::Future,
        )))
        .with_weather(Some(weather));
        p.settings().apply_household(&hh);
        p
    };

    // "tomorrow" → one fetch for tomorrow's date, and the reply names that day.
    let weather = Arc::new(RecordingWeather::default());
    let pipeline = build(weather.clone());
    let connector = MockConnector::new("what's the weather tomorrow");
    let ((_, reply, kinds), _) = run_one_turn(&pipeline, &connector).await;
    let tomorrow = chrono::Local::now().date_naive() + chrono::Duration::days(1);
    assert_eq!(
        *weather.asked.lock().unwrap(),
        vec![ForecastWhen::Day(tomorrow)]
    );
    assert!(kinds.iter().any(|k| k == types::WEATHER), "{kinds:?}");
    let label = tomorrow.format("%a, %b %-d").to_string();
    assert!(reply.starts_with(&label), "reply was: {reply:?}");
    assert!(!reply.contains("Today"), "reply was: {reply:?}");

    // "this weekend" → no fast-path fetch at all; System-2 (the mock LLM) answers.
    let weather = Arc::new(RecordingWeather::default());
    let pipeline = build(weather.clone());
    let connector = MockConnector::new("what's the weather this weekend");
    let ((_, reply, _), _) = run_one_turn(&pipeline, &connector).await;
    assert!(weather.asked.lock().unwrap().is_empty());
    assert!(
        reply.contains("You said"),
        "expected a System-2 reply, got {reply:?}"
    );
}

/// System-1 fast path: a clear "set a timer for N" resolves on the fast path (a timer in
/// the Core's list + spoken confirmation) without the LLM; an unclear timer request would defer. A
/// panicking LLM proves System-2 is skipped. (plans/system1-fast-decisions.md, M3)
#[tokio::test]
async fn system1_timer_resolve_starts_timer_and_skips_the_llm() {
    use anamanti_core::system1::mock::MockDecider;

    struct PanicLlm;
    #[async_trait]
    impl LlmBackend for PanicLlm {
        fn name(&self) -> &str {
            "panic"
        }
        async fn respond(&self, _turn: LlmTurn) -> Result<ReplyStream> {
            panic!("System-2 LLM must not run when System-1 resolves a clear timer");
        }
    }

    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = Pipeline::new(
        Arc::new(PanicLlm),
        memory,
        "test persona",
        None,
        Duration::from_secs(5),
    )
    .with_system1(Arc::new(MockDecider::resolve("timer", 0.99)));

    let connector = MockConnector::new("set a timer for 10 minutes");
    let ((transcript, reply, kinds), _events) = run_one_turn(&pipeline, &connector).await;

    assert_eq!(transcript, "set a timer for 10 minutes");
    let timers = pipeline.settings().timers().list();
    assert_eq!(timers.len(), 1, "expected a timer in the Core's list");
    assert_eq!(timers[0].duration_secs, 600);
    assert_eq!(reply, "Timer set for 10 minutes.");
    assert_eq!(kinds.last().map(String::as_str), Some(types::AUDIO_STOP));
}

/// System-1 resolves a `time` clock query entirely from the wall clock: it speaks a
/// short reply and never runs the LLM. (plans/system1-fast-decisions.md, M5.2)
#[tokio::test]
async fn system1_time_resolve_speaks_the_clock_and_skips_the_llm() {
    use anamanti_core::system1::mock::MockDecider;

    struct PanicLlm;
    #[async_trait]
    impl LlmBackend for PanicLlm {
        fn name(&self) -> &str {
            "panic"
        }
        async fn respond(&self, _turn: LlmTurn) -> Result<ReplyStream> {
            panic!("System-2 LLM must not run when System-1 resolves a clock query");
        }
    }

    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = Pipeline::new(
        Arc::new(PanicLlm),
        memory,
        "test persona",
        None,
        Duration::from_secs(5),
    )
    .with_system1(Arc::new(MockDecider::resolve("time", 0.99)));

    let connector = MockConnector::new("what time is it");
    let ((transcript, reply, kinds), _events) = run_one_turn(&pipeline, &connector).await;

    assert_eq!(transcript, "what time is it");
    assert!(
        reply.starts_with("It's "),
        "expected a spoken time reply, got {reply:?}"
    );
    assert!(
        kinds.iter().any(|k| k == types::AUDIO_START),
        "expected TTS audio, got {kinds:?}"
    );
    assert_eq!(kinds.last().map(String::as_str), Some(types::AUDIO_STOP));
}

/// An `LlmBackend` that panics if invoked — proves System-2 was skipped.
struct PanicLlm;
#[async_trait]
impl LlmBackend for PanicLlm {
    fn name(&self) -> &str {
        "panic"
    }
    async fn respond(&self, _turn: LlmTurn) -> Result<ReplyStream> {
        panic!("System-2 LLM must not run when System-1 resolves");
    }
}

/// A pipeline whose System-2 LLM panics and whose System-1 always resolves `intent`.
fn panic_llm_system1(intent: &str) -> Pipeline {
    use anamanti_core::system1::mock::MockDecider;
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    Pipeline::new(
        Arc::new(PanicLlm),
        memory,
        "test persona",
        None,
        Duration::from_secs(5),
    )
    .with_system1(Arc::new(MockDecider::resolve(intent, 0.99)))
}

/// Drive a turn stamping an optional `screen` context block (e.g. active timers) on the
/// audio-start, and report whether a follow-up `listen` frame was seen. Returns
/// `(transcript, reply_text, tts_kinds, saw_listen)`.
async fn drive_device_ctx(
    io: DuplexStream,
    screen: Option<serde_json::Value>,
) -> (String, String, Vec<String>, bool) {
    let (r, w) = split(io);
    let mut reader = BufReader::new(r);
    let mut writer = w;
    let fmt = AudioFormat::PCM_16K_MONO;

    let mut start = test_start(fmt);
    if let (Some(s), serde_json::Value::Object(map)) = (screen, &mut start.data) {
        map.insert("screen".into(), s);
    }
    write_event(&mut writer, &start).await.unwrap();
    write_event(
        &mut writer,
        &WyomingEvent::audio_chunk(fmt, 0, voiced_chunk_bytes(180.0, 1500)),
    )
    .await
    .unwrap();

    let ev = read_event(&mut reader).await.unwrap().unwrap();
    let transcript = ev.transcript_text().unwrap_or_default().to_string();
    write_event(&mut writer, &WyomingEvent::audio_stop(40))
        .await
        .unwrap();

    let mut reply = String::new();
    let mut kinds = Vec::new();
    let mut saw_listen = false;
    while let Some(ev) = read_event(&mut reader).await.unwrap() {
        if let Some(tok) = ev.reply_token_text() {
            reply.push_str(tok);
            continue;
        }
        if ev.event_type == types::LISTEN {
            saw_listen = true;
            continue;
        }
        let t = ev.event_type.clone();
        kinds.push(t.clone());
        if t == types::AUDIO_STOP {
            break;
        }
    }
    (transcript, reply, kinds, saw_listen)
}

/// Run a turn against `pipeline` with a device that stamps `screen` on its audio-start.
async fn run_turn_with_screen(
    pipeline: &Pipeline,
    connector: &MockConnector,
    screen: Option<serde_json::Value>,
) -> (String, String, Vec<String>, bool) {
    let (dev_pipeline, dev_test) = tokio::io::duplex(64 * 1024);
    let (pr, pw) = split(dev_pipeline);
    let mut device = DynConnection::from_io(pr, pw);
    let task = tokio::spawn(drive_device_ctx(dev_test, screen));
    {
        let mut on_event = |_e: TurnEvent| {};
        run_turn(pipeline, &mut device, connector, &mut on_event)
            .await
            .expect("turn runs");
    }
    task.await.unwrap()
}

/// Start a timer in the pipeline's (Core-owned) timer list, `secs` from now.
fn seed_timer(pipeline: &Pipeline, secs: u64) {
    pipeline
        .settings()
        .timers()
        .start("dev-test", None, secs, anamanti_core::timer::now_ms());
}

/// `timer_cancel` cancels a running timer (ground truth from the Core's timer list) and
/// speaks a confirmation, skipping the LLM. (plans/system1-fast-decisions.md, M5.2)
#[tokio::test]
async fn system1_timer_cancel_cancels_running_timer_and_skips_the_llm() {
    let pipeline = panic_llm_system1("timer_cancel");
    seed_timer(&pipeline, 300);
    let connector = MockConnector::new("cancel my timer");
    let (transcript, reply, kinds, _listen) =
        run_turn_with_screen(&pipeline, &connector, None).await;

    assert_eq!(transcript, "cancel my timer");
    assert!(
        pipeline.settings().timers().list().is_empty(),
        "the timer should be cancelled"
    );
    assert!(reply.contains("cancelled"), "got {reply:?}");
    assert_eq!(kinds.last().map(String::as_str), Some(types::AUDIO_STOP));
}

/// `timer_query` answers from the Core's timer list, and says so when there are no
/// timers instead of deferring. (M5.2)
#[tokio::test]
async fn system1_timer_query_answers_from_the_core_timer_list() {
    let pipeline = panic_llm_system1("timer_query");
    let connector = MockConnector::new("how much time is left");
    let (_transcript, reply, _kinds, _listen) =
        run_turn_with_screen(&pipeline, &connector, None).await;
    assert_eq!(reply, "You don't have any timers running.");

    seed_timer(&pipeline, 120);
    let (_transcript, reply, kinds, _listen) =
        run_turn_with_screen(&pipeline, &connector, None).await;
    assert!(
        reply.contains("left"),
        "expected a remaining-time reply, got {reply:?}"
    );
    assert_eq!(kinds.last().map(String::as_str), Some(types::AUDIO_STOP));
}

/// The `stop_dismiss` ladder: a bare "stop" with a running timer cancels the timer. (M5.2)
#[tokio::test]
async fn system1_stop_dismiss_ladder_cancels_running_timer() {
    let pipeline = panic_llm_system1("stop_dismiss");
    seed_timer(&pipeline, 300);
    let connector = MockConnector::new("stop");
    let (_transcript, _reply, _kinds, _listen) =
        run_turn_with_screen(&pipeline, &connector, None).await;

    assert!(
        pipeline.settings().timers().list().is_empty(),
        "stop with a running timer should cancel it"
    );
}

/// `end_session` ends the follow-up chain: a brief ack and NO `listen` frame, so the
/// device returns to IDLE / wake-word-waiting. (M5.2)
#[tokio::test]
async fn system1_end_session_ends_chain_without_listen() {
    let pipeline = panic_llm_system1("end_session");
    let connector = MockConnector::new("that's all");
    let (_transcript, reply, kinds, saw_listen) =
        run_turn_with_screen(&pipeline, &connector, None).await;

    assert_eq!(reply, "Okay.");
    assert!(!saw_listen, "end_session must NOT reopen the mic");
    assert_eq!(kinds.last().map(String::as_str), Some(types::AUDIO_STOP));
}

/// The ground-truth veto: `stop_dismiss` with nothing active and no follow-up defers to
/// System-2 rather than guessing. (M5.2)
#[tokio::test]
async fn system1_stop_dismiss_defers_when_nothing_active() {
    use anamanti_core::system1::mock::MockDecider;
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline =
        build_pipeline(memory).with_system1(Arc::new(MockDecider::resolve("stop_dismiss", 0.99)));
    let connector = MockConnector::new("stop");
    let ((transcript, reply, _kinds), _events) = run_one_turn(&pipeline, &connector).await;

    assert_eq!(transcript, "stop");
    // Veto → System-2 (the MockLlm echo) answers.
    assert_eq!(reply, "You said: stop");
}

/// `place_dismiss` is routed directly (it used to be reachable only through the
/// `stop_dismiss` ladder): with the place card open it closes it on the fast path.
#[tokio::test]
async fn system1_place_dismiss_closes_the_place_card() {
    let pipeline = panic_llm_system1("place_dismiss");
    let connector = MockConnector::new("close the place card");
    let screen = json!({ "kind": "place", "place": { "name": "Cafe Uno" } });
    let (_transcript, reply, kinds, _listen) =
        run_turn_with_screen(&pipeline, &connector, Some(screen)).await;

    assert_eq!(reply, "Okay.");
    assert!(
        kinds.iter().any(|k| k == types::PLACE),
        "expected an anamanti-place (dismiss) frame, got {kinds:?}"
    );
    assert_eq!(kinds.last().map(String::as_str), Some(types::AUDIO_STOP));
}

// ---------------------------------------------------------------------------
// Turn exit paths: ducking restore, timeouts, fast-path barge-in, disconnects.
// ---------------------------------------------------------------------------

/// Records every duck/restore the per-connection ducking task applies, in order.
#[derive(Default)]
struct RecordingDucker(Mutex<Vec<&'static str>>);

#[async_trait]
impl server::Ducker for RecordingDucker {
    async fn duck(&self) -> Result<()> {
        self.0.lock().unwrap().push("duck");
        Ok(())
    }
    async fn restore(&self) -> Result<()> {
        self.0.lock().unwrap().push("restore");
        Ok(())
    }
}

/// Wait (bounded) until the ducking task has applied exactly `want`.
async fn await_duck_ops(ducker: &RecordingDucker, want: &[&str]) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if ducker.0.lock().unwrap().as_slice() == want {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "ducking ops: got {:?}, want {want:?}",
            ducker.0.lock().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Run one turn through `server::drive_turn` with music ducking wired, the device side
/// driven by `device`. Returns the turn result and the device task's output.
async fn run_ducked_turn<F, T>(
    pipeline: &Pipeline,
    connector: &dyn ServiceConnector,
    ducker: Arc<RecordingDucker>,
    device: impl FnOnce(DuplexStream) -> F,
) -> (Result<TurnOutcome>, T)
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let (dev_pipeline, dev_test) = tokio::io::duplex(64 * 1024);
    let (pr, pw) = split(dev_pipeline);
    let mut conn = DynConnection::from_io(pr, pw);
    let device_task = tokio::spawn(device(dev_test));
    let ducking = server::ConnectionDucking::spawn(ducker);
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        let ev = conn.read().await?.expect("device sends audio-start");
        let start = TurnStart::from_event(&ev).expect("an audio-start");
        let mut on_event = |_e: TurnEvent| {};
        server::drive_turn(
            pipeline,
            &mut conn,
            connector,
            start,
            Some(&ducking),
            &mut on_event,
        )
        .await
    })
    .await
    .expect("the turn must end instead of hanging");
    // Keep our end open until the device side is done, so its writes never race the
    // socket closing.
    let out = device_task.await.unwrap();
    drop(conn);
    (result, out)
}

/// A connector whose STT works but whose Piper is unreachable.
struct NoTtsConnector(MockConnector);

#[async_trait]
impl ServiceConnector for NoTtsConnector {
    async fn connect_stt(&self) -> Result<DynConnection> {
        self.0.connect_stt().await
    }
    async fn connect_tts(&self) -> Result<DynConnection> {
        anyhow::bail!("Piper is down")
    }
}

/// Device side that tolerates the server ending the turn early: stream audio, take
/// the transcript, then collect frame kinds until `audio-stop` or the socket closes.
async fn drive_device_lenient(io: DuplexStream) -> Vec<String> {
    let (r, w) = split(io);
    let mut reader = BufReader::new(r);
    let mut writer = w;
    let fmt = AudioFormat::PCM_16K_MONO;
    let _ = write_event(&mut writer, &test_start(fmt)).await;
    let _ = write_event(
        &mut writer,
        &WyomingEvent::audio_chunk(fmt, 0, voiced_chunk_bytes(180.0, 1500)),
    )
    .await;
    let mut kinds = Vec::new();
    while let Some(ev) = read_event(&mut reader).await.unwrap_or(None) {
        if ev.is_transcript() {
            // Like the real device: take the transcript and end the mic stream.
            let _ = write_event(&mut writer, &WyomingEvent::audio_stop(40)).await;
        }
        kinds.push(ev.event_type.clone());
        if ev.event_type == types::AUDIO_STOP {
            break;
        }
    }
    kinds
}

#[tokio::test]
async fn music_is_restored_when_tts_fails_after_speaking() {
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = build_pipeline(memory);
    let connector = NoTtsConnector(MockConnector::new("hello there"));
    let ducker = Arc::new(RecordingDucker::default());

    let (result, kinds) =
        run_ducked_turn(&pipeline, &connector, ducker.clone(), drive_device_lenient).await;

    assert!(result.is_err(), "a hard TTS failure still fails the turn");
    // The device was told the turn is over…
    assert_eq!(kinds.last().map(String::as_str), Some(types::AUDIO_STOP));
    // …and the music came back up, in order, even though `Finished` never fired.
    await_duck_ops(&ducker, &["duck", "restore"]).await;
}

/// An LLM that speaks one sentence and then fails.
struct FirstThenErrorLlm;

#[async_trait]
impl LlmBackend for FirstThenErrorLlm {
    fn name(&self) -> &str {
        "first-then-error"
    }
    async fn respond(&self, _turn: LlmTurn) -> Result<ReplyStream> {
        let s = futures_util::stream::iter(vec![
            Ok("First sentence. ".to_string()),
            Err(anyhow::anyhow!("provider exploded")),
        ]);
        Ok(Box::pin(s))
    }
}

#[tokio::test]
async fn music_is_restored_when_the_llm_errors_after_speaking() {
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = Pipeline::new(
        Arc::new(FirstThenErrorLlm),
        memory,
        "test persona",
        None,
        Duration::from_secs(5),
    );
    let connector = MockConnector::new("say something");
    let ducker = Arc::new(RecordingDucker::default());

    let (result, (_t, reply, kinds)) =
        run_ducked_turn(&pipeline, &connector, ducker.clone(), drive_device).await;

    assert!(result.is_err());
    assert_eq!(reply, "First sentence. ");
    assert_eq!(kinds.last().map(String::as_str), Some(types::AUDIO_STOP));
    await_duck_ops(&ducker, &["duck", "restore"]).await;
}

#[tokio::test]
async fn a_stalled_llm_stream_ends_the_turn_cleanly() {
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = Pipeline::new(
        Arc::new(FirstThenHangLlm),
        memory,
        "test persona",
        None,
        Duration::from_secs(30),
    )
    .with_llm_idle_timeout(Duration::from_millis(200));
    let connector = MockConnector::new("say something");
    let ducker = Arc::new(RecordingDucker::default());

    let (result, (_t, reply, kinds)) =
        run_ducked_turn(&pipeline, &connector, ducker.clone(), drive_device).await;

    // A stall is not a failure: what was said stands and the turn completes.
    assert_eq!(result.unwrap(), TurnOutcome::Completed);
    assert_eq!(reply, "First sentence. ");
    assert_eq!(kinds.last().map(String::as_str), Some(types::AUDIO_STOP));
    assert_eq!(
        *connector.synthesized.lock().unwrap(),
        vec!["First sentence.".to_string()]
    );
    await_duck_ops(&ducker, &["duck", "restore"]).await;
}

/// A connector whose Piper accepts the request and then never answers.
struct HangingTtsConnector(MockConnector);

#[async_trait]
impl ServiceConnector for HangingTtsConnector {
    async fn connect_stt(&self) -> Result<DynConnection> {
        self.0.connect_stt().await
    }
    async fn connect_tts(&self) -> Result<DynConnection> {
        let (client, server) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let (r, _w) = split(server);
            let mut reader = BufReader::new(r);
            let _ = read_event(&mut reader).await;
            std::future::pending::<()>().await;
        });
        let (r, w) = split(client);
        Ok(DynConnection::from_io(r, w))
    }
}

/// Device side of a fast-path barge-in: stream audio, take the transcript, and as soon
/// as the reply text shows up, interrupt.
async fn drive_device_interrupt_on_reply(io: DuplexStream) {
    let (r, w) = split(io);
    let mut reader = BufReader::new(r);
    let mut writer = w;
    let fmt = AudioFormat::PCM_16K_MONO;
    write_event(&mut writer, &test_start(fmt)).await.unwrap();
    write_event(
        &mut writer,
        &WyomingEvent::audio_chunk(fmt, 0, voiced_chunk_bytes(180.0, 1500)),
    )
    .await
    .unwrap();
    let _transcript = read_event(&mut reader).await.unwrap().unwrap();
    write_event(&mut writer, &WyomingEvent::audio_stop(40))
        .await
        .unwrap();
    while let Some(ev) = read_event(&mut reader).await.unwrap_or(None) {
        if ev.reply_token_text().is_some() {
            write_event(&mut writer, &WyomingEvent::interrupt())
                .await
                .unwrap();
            break;
        }
    }
}

#[tokio::test]
async fn a_system1_fast_reply_can_be_barged_in() {
    let pipeline = panic_llm_system1("time");
    let connector = HangingTtsConnector(MockConnector::new("what time is it"));
    let ducker = Arc::new(RecordingDucker::default());
    let started = std::time::Instant::now();

    let (result, ()) = run_ducked_turn(
        &pipeline,
        &connector,
        ducker.clone(),
        drive_device_interrupt_on_reply,
    )
    .await;

    assert_eq!(result.unwrap(), TurnOutcome::Completed);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the interrupt must cut the stalled synthesis short"
    );
    await_duck_ops(&ducker, &["duck", "restore"]).await;
}

/// Device side that hangs up as soon as the reply's audio starts.
async fn drive_device_hang_up_mid_reply(io: DuplexStream) {
    let (r, w) = split(io);
    let mut reader = BufReader::new(r);
    let mut writer = w;
    let fmt = AudioFormat::PCM_16K_MONO;
    write_event(&mut writer, &test_start(fmt)).await.unwrap();
    write_event(
        &mut writer,
        &WyomingEvent::audio_chunk(fmt, 0, voiced_chunk_bytes(180.0, 1500)),
    )
    .await
    .unwrap();
    let _transcript = read_event(&mut reader).await.unwrap().unwrap();
    write_event(&mut writer, &WyomingEvent::audio_stop(40))
        .await
        .unwrap();
    while let Some(ev) = read_event(&mut reader).await.unwrap_or(None) {
        if ev.event_type == types::AUDIO_CHUNK {
            break; // drop both halves: the socket closes
        }
    }
}

#[tokio::test]
async fn a_device_that_hangs_up_mid_reply_reports_disconnected() {
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = Pipeline::new(
        Arc::new(FirstThenHangLlm),
        memory,
        "test persona",
        None,
        Duration::from_secs(30),
    );
    let connector = MockConnector::new("say something");
    let ducker = Arc::new(RecordingDucker::default());

    let (result, ()) = run_ducked_turn(
        &pipeline,
        &connector,
        ducker.clone(),
        drive_device_hang_up_mid_reply,
    )
    .await;

    assert_eq!(result.unwrap(), TurnOutcome::Disconnected);
    await_duck_ops(&ducker, &["duck", "restore"]).await;
}

/// A recipe screen context as a device with the new fields stamps it.
fn salsa_screen(highlighted_step: u32) -> serde_json::Value {
    json!({
        "kind": "recipe",
        "recipe": {
            "title": "Salsa",
            "tab": "steps",
            "ingredient_count": 3,
            "step_count": 4,
            "highlighted_step": highlighted_step,
            "ingredients": ["4 ripe tomatoes, chopped", "1 small red onion", "1 lime"],
            "steps": ["Chop.", "Mix.", "Season.", "Serve."],
        },
    })
}

/// System-1 `recipe_step`: "next step" with step 2 highlighted jumps to step 3 on the
/// fast path (no LLM), reads step 3 aloud, and relays an `anamanti-recipe` step frame.
#[tokio::test]
async fn system1_recipe_step_jumps_to_the_next_step() {
    let pipeline = panic_llm_system1("recipe_step");
    let connector = MockConnector::new("next step");
    let (_transcript, reply, kinds, _listen) =
        run_turn_with_screen(&pipeline, &connector, Some(salsa_screen(2))).await;

    assert_eq!(reply, "Step 3. Season.");
    assert!(
        kinds.iter().any(|k| k == types::RECIPE),
        "expected an anamanti-recipe (step) frame, got {kinds:?}"
    );
}

/// System-1 `recipe_ingredient`: the conditional lookup answers from the ingredient
/// lines in the recipe screen context, without the LLM.
#[tokio::test]
async fn system1_recipe_ingredient_answers_from_the_screen() {
    let pipeline = panic_llm_system1("recipe_ingredient");
    let connector = MockConnector::new("how many tomatoes do I need");
    let (_transcript, reply, kinds, _listen) =
        run_turn_with_screen(&pipeline, &connector, Some(salsa_screen(0))).await;

    assert_eq!(reply, "The recipe calls for 4 ripe tomatoes, chopped.");
    assert!(
        !kinds.iter().any(|k| k == types::RECIPE),
        "a lookup must not drive the screen, got {kinds:?}"
    );
}

/// …and an ingredient the recipe doesn't have defers to System-2 (the MockLlm echo).
#[tokio::test]
async fn system1_recipe_ingredient_defers_when_nothing_matches() {
    use anamanti_core::system1::mock::MockDecider;
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = build_pipeline(memory)
        .with_system1(Arc::new(MockDecider::resolve("recipe_ingredient", 0.99)));
    let connector = MockConnector::new("how much butter");
    let (_transcript, reply, _kinds, _listen) =
        run_turn_with_screen(&pipeline, &connector, Some(salsa_screen(0))).await;

    assert_eq!(reply, "You said: how much butter");
}

// ---------------------------------------------------------------------------
// Ending the conversation (orchestrator::closing): when the mic stays closed.
// ---------------------------------------------------------------------------

/// An LLM backend that "ran" the given tools (reporting each outcome the way the rig
/// engine does) and then replied with `reply`.
struct ToolOutcomeLlm {
    reply: &'static str,
    outcomes: Vec<anamanti_core::llm::ToolOutcome>,
}

#[async_trait]
impl LlmBackend for ToolOutcomeLlm {
    fn name(&self) -> &str {
        "tool-outcomes"
    }
    async fn respond(&self, turn: LlmTurn) -> Result<ReplyStream> {
        if let Some(sink) = &turn.outcomes {
            for o in &self.outcomes {
                sink.send(o.clone()).unwrap();
            }
        }
        let reply = self.reply.to_string();
        Ok(Box::pin(futures_util::stream::once(
            async move { Ok(reply) },
        )))
    }
}

fn outcome(
    tool: &str,
    kind: anamanti_core::llm::ToolKind,
    ok: bool,
) -> anamanti_core::llm::ToolOutcome {
    anamanti_core::llm::ToolOutcome {
        tool: tool.into(),
        kind,
        ok,
    }
}

/// Drive one turn (at follow-up `depth`) and return the frame kinds the device saw
/// plus every sentence Piper was asked to speak.
async fn kinds_and_speech(
    llm: Arc<dyn LlmBackend>,
    transcript: &str,
    depth: u32,
) -> (Vec<String>, Vec<String>) {
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = Pipeline::new(llm, memory, "test persona", None, Duration::from_secs(5));
    let connector = MockConnector::new(transcript);
    let (dev_pipeline, dev_test) = tokio::io::duplex(64 * 1024);
    let (pr, pw) = split(dev_pipeline);
    let mut device = DynConnection::from_io(pr, pw);
    let device_task = tokio::spawn(drive_device_collect_kinds(dev_test, depth));
    {
        let mut on_event = |_e: TurnEvent| {};
        run_turn(&pipeline, &mut device, &connector, &mut on_event)
            .await
            .expect("turn runs");
    }
    drop(device);
    let (kinds, _) = device_task.await.unwrap();
    let spoken = connector.synthesized.lock().unwrap().clone();
    (kinds, spoken)
}

#[tokio::test]
async fn a_successful_task_closes_the_mic_and_a_failed_one_keeps_it_open() {
    use anamanti_core::llm::ToolKind;
    let done = Arc::new(ToolOutcomeLlm {
        reply: "Playing Abbey Road.",
        outcomes: vec![outcome("spotify_control", ToolKind::Task, true)],
    });
    let (kinds, _) = kinds_and_speech(done, "play abbey road", 0).await;
    assert!(!kinds.iter().any(|k| k == types::LISTEN), "saw {kinds:?}");
    assert_eq!(kinds.last().map(String::as_str), Some(types::AUDIO_STOP));

    let failed = Arc::new(ToolOutcomeLlm {
        reply: "I couldn't find that on Spotify.",
        outcomes: vec![outcome("spotify_control", ToolKind::Task, false)],
    });
    let (kinds, _) = kinds_and_speech(failed, "play abbey road", 0).await;
    assert!(kinds.iter().any(|k| k == types::LISTEN), "saw {kinds:?}");
}

#[tokio::test]
async fn end_conversation_closes_the_mic_after_a_lookup() {
    use anamanti_core::llm::ToolKind;
    let llm = Arc::new(ToolOutcomeLlm {
        reply: "It's 72 and sunny.",
        outcomes: vec![
            outcome("weather_lookup", ToolKind::Info, true),
            outcome("end_conversation", ToolKind::EndConversation, true),
        ],
    });
    let (kinds, _) = kinds_and_speech(llm, "what's the weather", 0).await;
    assert!(!kinds.iter().any(|k| k == types::LISTEN), "saw {kinds:?}");
}

#[tokio::test]
async fn a_stock_closer_is_not_spoken_and_closes_the_mic() {
    let llm = Arc::new(MockLlm::new(
        "It's 72 and sunny. Is there anything else I can help you with?",
    ));
    let (kinds, spoken) = kinds_and_speech(llm, "what's the weather", 0).await;
    assert_eq!(spoken, vec!["It's 72 and sunny.".to_string()]);
    assert!(!kinds.iter().any(|k| k == types::LISTEN), "saw {kinds:?}");
}

#[tokio::test]
async fn a_reply_that_is_only_a_closer_says_nothing_and_still_closes_the_turn() {
    let llm = Arc::new(MockLlm::new("Is there anything else I can help you with?"));
    let (kinds, spoken) = kinds_and_speech(llm, "hmm", 0).await;
    assert!(spoken.is_empty(), "spoke {spoken:?}");
    assert!(!kinds.iter().any(|k| k == types::LISTEN), "saw {kinds:?}");
    assert_eq!(kinds.last().map(String::as_str), Some(types::AUDIO_STOP));
}

#[tokio::test]
async fn thanks_on_a_follow_up_ends_quietly_without_the_llm() {
    struct PanicLlm;
    #[async_trait]
    impl LlmBackend for PanicLlm {
        fn name(&self) -> &str {
            "panic"
        }
        async fn respond(&self, _turn: LlmTurn) -> Result<ReplyStream> {
            panic!("a follow-up \"thanks\" must not reach the LLM");
        }
    }
    let (kinds, spoken) = kinds_and_speech(Arc::new(PanicLlm), "Thanks!", 1).await;
    assert!(spoken.is_empty());
    assert_eq!(kinds, vec![types::AUDIO_STOP.to_string()]);
}

#[tokio::test]
async fn system1_timer_closes_the_mic() {
    use anamanti_core::system1::mock::MockDecider;
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = Pipeline::new(
        Arc::new(MockLlm::new("unused")),
        memory,
        "test persona",
        None,
        Duration::from_secs(5),
    )
    .with_system1(Arc::new(MockDecider::resolve("timer", 0.99)));
    let connector = MockConnector::new("set a timer for 10 minutes");
    let (dev_pipeline, dev_test) = tokio::io::duplex(64 * 1024);
    let (pr, pw) = split(dev_pipeline);
    let mut device = DynConnection::from_io(pr, pw);
    let device_task = tokio::spawn(drive_device_collect_kinds(dev_test, 0));
    {
        let mut on_event = |_e: TurnEvent| {};
        run_turn(&pipeline, &mut device, &connector, &mut on_event)
            .await
            .expect("turn runs");
    }
    drop(device);
    let (kinds, _) = device_task.await.unwrap();
    assert!(!kinds.iter().any(|k| k == types::LISTEN), "saw {kinds:?}");
}

/// Every System-2 prompt carries the live timer block (or "No timers are running.") and
/// the instruction not to end a reply by offering more help.
#[tokio::test]
async fn the_prompt_lists_live_timers_and_forbids_stock_closers() {
    let seen = Arc::new(Mutex::new(None));
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = Pipeline::new(
        Arc::new(CapturingLlm { seen: seen.clone() }),
        memory,
        "test persona",
        None,
        Duration::from_secs(5),
    );
    let connector = MockConnector::new("what timers are running");
    run_one_turn(&pipeline, &connector).await;
    let prompt = seen.lock().unwrap().take().unwrap().system_prompt;
    assert!(prompt.contains("# Timers right now"), "{prompt}");
    assert!(prompt.contains("No timers are running."), "{prompt}");
    assert!(
        prompt.contains("Never end a reply by offering more help"),
        "{prompt}"
    );

    seed_timer(&pipeline, 300);
    run_one_turn(&pipeline, &connector).await;
    let prompt = seen.lock().unwrap().take().unwrap().system_prompt;
    assert!(
        prompt.contains(": unnamed timer (set for 5 minutes): "),
        "{prompt}"
    );
    assert!(prompt.contains("- id "), "{prompt}");
    assert!(prompt.contains("on this display"), "{prompt}");
}

/// A display that doesn't send its `device_id` can't ring a timer, so the System-1 timer
/// fast path defers instead of setting a timer that would never ring.
#[tokio::test]
async fn system1_timer_from_an_anonymous_display_sets_no_timer() {
    use anamanti_core::system1::mock::MockDecider;
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let pipeline = Pipeline::new(
        Arc::new(MockLlm::new("Sorry, I can't set a timer on this display.")),
        memory,
        "test persona",
        None,
        Duration::from_secs(5),
    )
    .with_system1(Arc::new(MockDecider::resolve("timer", 0.99)));
    let connector = MockConnector::new("set a timer for 10 minutes");
    let (dev_pipeline, dev_test) = tokio::io::duplex(64 * 1024);
    let (pr, pw) = split(dev_pipeline);
    let mut device = DynConnection::from_io(pr, pw);
    let anonymous = WyomingEvent::audio_start(AudioFormat::PCM_16K_MONO, 0);
    let device_task = tokio::spawn(drive_device_collect_kinds_from(dev_test, 0, anonymous));
    {
        let mut on_event = |_e: TurnEvent| {};
        run_turn(&pipeline, &mut device, &connector, &mut on_event)
            .await
            .expect("turn runs");
    }
    drop(device);
    device_task.await.unwrap();
    assert!(pipeline.settings().timers().list().is_empty());
    let spoken = connector.synthesized.lock().unwrap().clone();
    assert_eq!(
        spoken,
        vec!["Sorry, I can't set a timer on this display.".to_string()]
    );
}

/// The stop ladder end to end: "stop" with a weather screen open here and a countdown
/// on another display closes the screen and leaves the other display's timer alone.
#[tokio::test]
async fn stop_here_never_cancels_another_displays_timer() {
    let pipeline = panic_llm_system1("stop_dismiss");
    pipeline.settings().timers().start(
        "dev-other",
        Some("pasta"),
        1200,
        anamanti_core::timer::now_ms(),
    );
    let connector = MockConnector::new("stop");
    let screen = json!({ "kind": "weather", "weather": { "location": "Austin", "units": "imperial", "temp": 90, "description": "sunny" } });
    let (_t, _reply, kinds, _listen) =
        run_turn_with_screen(&pipeline, &connector, Some(screen)).await;
    assert!(
        kinds.iter().any(|k| k == types::WEATHER),
        "the weather screen is dismissed: {kinds:?}"
    );
    assert_eq!(
        pipeline.settings().timers().list().len(),
        1,
        "pasta keeps counting"
    );
}

/// Seed a one-off alarm on `device_id` that is ringing right now (issue #212).
fn seed_ringing_alarm(pipeline: &Pipeline, device_id: &str) -> u32 {
    use chrono::Timelike;
    let now = chrono::Local::now();
    let mut a = anamanti_core::wyoming::protocol::SharedAlarm::new(
        0,
        now.hour() as u8,
        now.minute() as u8,
        0,
        0,
    );
    a.date = now.format("%Y-%m-%d").to_string();
    let timers = pipeline.settings().timers();
    timers.display_seen(device_id, device_id);
    timers
        .add_alarm(a, device_id, now.timestamp_millis() - 120_000)
        .unwrap()
        .id
}

/// Whether alarm `id` is ringing right now.
fn alarm_ringing(pipeline: &Pipeline, id: u32) -> bool {
    use anamanti_core::wyoming::protocol::{alarm, AlarmStatus};
    let now = chrono::Local::now().timestamp_millis();
    pipeline
        .settings()
        .timers()
        .alarms(now)
        .iter()
        .find(|a| a.id == id)
        .is_some_and(|a| {
            matches!(
                alarm::status_at(a, now, &chrono::Local),
                AlarmStatus::Ringing { .. }
            )
        })
}

/// The alarm fast path (issue #212): a bare "stop" said to this display turns off the
/// alarm ringing **here**, with no LLM.
#[tokio::test]
async fn alarm_fast_path_stops_this_displays_ringing_alarm() {
    let pipeline = build_pipeline(Arc::new(MemoryStore::open_in_memory().unwrap()));
    let id = seed_ringing_alarm(&pipeline, "dev-test");
    assert!(alarm_ringing(&pipeline, id));
    let connector = MockConnector::new("stop");
    let ((_t, reply, _kinds), _events) = run_one_turn(&pipeline, &connector).await;
    assert_eq!(reply, "Alarm off.");
    assert!(!alarm_ringing(&pipeline, id));
}

/// A bare "stop" said in the kitchen while the **bedroom** alarm rings is an ordinary
/// stop, not the alarm's: the bedroom alarm keeps ringing and the turn goes on to the
/// other paths (here the LLM).
#[tokio::test]
async fn a_bare_stop_never_turns_off_another_displays_alarm() {
    let pipeline = build_pipeline(Arc::new(MemoryStore::open_in_memory().unwrap()));
    let id = seed_ringing_alarm(&pipeline, "dev-bedroom");
    let connector = MockConnector::new("stop");
    let ((_t, reply, _kinds), _events) = run_one_turn(&pipeline, &connector).await;
    assert_ne!(reply, "Alarm off.");
    assert!(
        alarm_ringing(&pipeline, id),
        "the bedroom alarm still rings"
    );

    // Naming the alarm reaches it from any display.
    let connector = MockConnector::new("stop the alarm");
    let ((_t, reply, _kinds), _events) = run_one_turn(&pipeline, &connector).await;
    assert_eq!(reply, "Alarm off.");
    assert!(!alarm_ringing(&pipeline, id));
}

// ---------------------------------------------------------------------------
// Touch to stop listening: a tap that races the transcript drops the turn.
// ---------------------------------------------------------------------------

/// An `LlmBackend` that counts its calls and echoes a fixed reply.
struct CountingLlm(Arc<std::sync::atomic::AtomicUsize>);

#[async_trait]
impl LlmBackend for CountingLlm {
    fn name(&self) -> &str {
        "counting"
    }
    async fn respond(&self, _turn: LlmTurn) -> Result<ReplyStream> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Box::pin(futures_util::stream::once(async {
            Ok("Okay.".to_string())
        })))
    }
}

/// Device side of a tap that stopped listening while the transcript was in flight: it
/// streams speech, and when the transcript lands (already STOPPED on its side) the Core
/// sees one last in-flight mic chunk, then either the display's stop sequence
/// (`anamanti-interrupt`, `audio-stop`, close) or, with `interrupt` false, just the
/// socket closing.
async fn drive_device_stops_listening(io: DuplexStream, interrupt: bool) {
    let (r, w) = split(io);
    let mut reader = BufReader::new(r);
    let mut writer = w;
    let fmt = AudioFormat::PCM_16K_MONO;
    write_event(&mut writer, &test_start(fmt)).await.unwrap();
    write_event(
        &mut writer,
        &WyomingEvent::audio_chunk(fmt, 0, voiced_chunk_bytes(180.0, 1500)),
    )
    .await
    .unwrap();
    let ev = read_event(&mut reader).await.unwrap().unwrap();
    assert!(ev.is_transcript());
    write_event(
        &mut writer,
        &WyomingEvent::audio_chunk(fmt, 1500, vec![0u8; 640]),
    )
    .await
    .unwrap();
    if interrupt {
        write_event(&mut writer, &WyomingEvent::interrupt())
            .await
            .unwrap();
        write_event(&mut writer, &WyomingEvent::audio_stop(1520))
            .await
            .unwrap();
    }
    // Both halves drop here: the socket closes.
}

/// A pipeline whose System-1 resolves a timer and whose LLM counts its calls, logging
/// turns to `chat_path`.
fn stop_listening_pipeline(
    llm_calls: Arc<std::sync::atomic::AtomicUsize>,
    chat_path: &std::path::Path,
) -> Pipeline {
    use anamanti_core::system1::mock::MockDecider;
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    Pipeline::new(
        Arc::new(CountingLlm(llm_calls)),
        memory,
        "test persona",
        None,
        Duration::from_secs(5),
    )
    .with_system1(Arc::new(MockDecider::resolve("timer", 0.99)))
    .with_chatlog(Arc::new(ChatLog::open(chat_path).unwrap()))
}

/// A tap to stop listening between end-of-speech and the transcript: the Core has
/// already finalized STT, but the device answers the relayed transcript with
/// `anamanti-interrupt` (or just hangs up), so nothing acts on it — no System-1 timer,
/// no LLM, no speaker ID, no chat-log turn — and the turn ends as disconnected.
#[tokio::test]
async fn a_tap_that_stops_listening_before_the_reply_drops_the_turn() {
    use anamanti_core::memory::chatlog;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = std::env::temp_dir().join(format!("anamanti_stop_listen_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    for interrupt in [true, false] {
        let chat_path = dir.join(format!("chatlog-{interrupt}.jsonl"));
        let _ = std::fs::remove_file(&chat_path);
        let llm_calls = Arc::new(AtomicUsize::new(0));
        let pipeline = stop_listening_pipeline(llm_calls.clone(), &chat_path);
        let connector = MockConnector::new("set a timer for 10 minutes");

        let (dev_pipeline, dev_test) = tokio::io::duplex(64 * 1024);
        let (pr, pw) = split(dev_pipeline);
        let mut device = DynConnection::from_io(pr, pw);
        let device_task = tokio::spawn(drive_device_stops_listening(dev_test, interrupt));
        let mut events = Vec::new();
        let outcome = {
            let mut on_event = |e: TurnEvent| events.push(e);
            tokio::time::timeout(
                Duration::from_secs(5),
                run_turn(&pipeline, &mut device, &connector, &mut on_event),
            )
            .await
            .expect("the turn ends")
            .expect("turn runs")
        };
        device_task.await.unwrap();

        assert_eq!(outcome, TurnOutcome::Disconnected, "interrupt={interrupt}");
        assert!(
            pipeline.settings().timers().list().is_empty(),
            "no timer may be set (interrupt={interrupt})"
        );
        assert_eq!(llm_calls.load(Ordering::SeqCst), 0, "interrupt={interrupt}");
        assert!(
            connector.synthesized.lock().unwrap().is_empty(),
            "nothing is spoken (interrupt={interrupt})"
        );
        assert!(
            !events.iter().any(|e| matches!(
                e,
                TurnEvent::Speaker(_)
                    | TurnEvent::ReplyToken(_)
                    | TurnEvent::Reply(_)
                    | TurnEvent::Speaking
                    | TurnEvent::MemoryStored(_)
            )),
            "no stage past the transcript runs (interrupt={interrupt}): {events:?}"
        );
        assert!(
            chatlog::read_tail(&chat_path, 10)
                .unwrap_or_default()
                .is_empty(),
            "no chat-log turn (interrupt={interrupt})"
        );
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// The same turn with a device that takes the transcript (`audio-stop`, as the real
/// display does) runs as usual: the System-1 timer is set.
#[tokio::test]
async fn a_device_that_takes_the_transcript_keeps_the_turn() {
    use anamanti_core::memory::chatlog;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = std::env::temp_dir().join(format!("anamanti_kept_turn_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let chat_path = dir.join("chatlog.jsonl");
    let _ = std::fs::remove_file(&chat_path);
    let llm_calls = Arc::new(AtomicUsize::new(0));
    let pipeline = stop_listening_pipeline(llm_calls.clone(), &chat_path);
    let connector = MockConnector::new("set a timer for 10 minutes");

    let (dev_pipeline, dev_test) = tokio::io::duplex(64 * 1024);
    let (pr, pw) = split(dev_pipeline);
    let mut device = DynConnection::from_io(pr, pw);
    let device_task = tokio::spawn(drive_device_collect_kinds(dev_test, 0));
    let outcome = {
        let mut on_event = |_e: TurnEvent| {};
        run_turn(&pipeline, &mut device, &connector, &mut on_event)
            .await
            .expect("turn runs")
    };
    drop(device);
    device_task.await.unwrap();

    assert_eq!(outcome, TurnOutcome::Completed);
    assert_eq!(
        pipeline.settings().timers().list().len(),
        1,
        "the timer is set"
    );
    assert_eq!(llm_calls.load(Ordering::SeqCst), 0, "System-1 answered");
    assert_eq!(chatlog::read_tail(&chat_path, 10).unwrap().len(), 1);
    std::fs::remove_dir_all(&dir).ok();
}
