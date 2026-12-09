//! The `tokio` Wyoming connection + turn driver (Plan.MD §3, Phase 3;
//! architecture.md §4).
//!
//! [`WyomingConnection`] is the "connection-state struct over
//! `tokio::net::TcpStream`" the plan calls for: it owns the split read/write
//! halves and knows the PCM format so callers send audio without re-passing the
//! rate/width/channels each time. It is generic over the underlying IO so the
//! turn driver can be tested against an in-memory duplex pipe with a mock server
//! — no real network required.
//!
//! [`run_turn`] is the async realization of the pure [`Session`] state machine:
//! it feeds the machine [`ControlInput`]s from real events (socket opened,
//! `transcript` received, idle timeout) and executes the [`Action`]s it returns
//! (send `audio-start`, stream chunks, send `audio-stop`, close). The PCM to
//! stream arrives on an mpsc channel fed by the engine's capture loop, so the
//! `!Send` `cpal` stream stays on its own thread while the network runs on the
//! tokio runtime.

use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::{AsyncBufRead, AsyncWrite, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::discovery::WyomingEndpoint;
use super::protocol::{self, WyomingEvent};
use super::state::{Action, ControlInput, Session, SessionState};

/// PCM format streamed to the Wyoming STT server: 16 kHz mono 16-bit, matching
/// the capture/resample pipeline (`audio::TARGET_SAMPLE_RATE`).
#[derive(Debug, Clone, Copy)]
pub struct AudioFormat {
    pub rate: u32,
    pub width_bytes: u16,
    pub channels: u16,
}

impl Default for AudioFormat {
    fn default() -> Self {
        Self {
            rate: crate::audio::TARGET_SAMPLE_RATE,
            width_bytes: 2, // i16
            channels: crate::audio::TARGET_CHANNELS,
        }
    }
}

impl From<AudioFormat> for protocol::AudioFormat {
    fn from(f: AudioFormat) -> Self {
        Self {
            rate: f.rate,
            width_bytes: f.width_bytes,
            channels: f.channels,
        }
    }
}

/// Upper bound on dialing the Core. Without it a dial to an unreachable host (the
/// Mac asleep, a stale cached address) waits out the OS SYN retries (~1–2 min),
/// holding the turn — and so the engine's raised in-turn wake-word threshold —
/// for that whole time.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How many times a voice turn dials the Core before giving up ([`WyomingConnection::
/// connect_with_retry`]). A dial that times out lost its SYNs (the Core never saw it);
/// one more dial on a fresh socket, after [`TURN_CONNECT_RETRY_PAUSE`], rides out a short
/// loss on the LAN instead of failing the wake word at the first miss.
pub const TURN_CONNECT_ATTEMPTS: u32 = 2;

/// Pause between two turn dials.
pub const TURN_CONNECT_RETRY_PAUSE: Duration = Duration::from_millis(500);

/// Upper bound on any single frame write. A peer that stops reading (but keeps the
/// socket open) fills the TCP send buffer and parks the write forever; because the
/// write runs inside `run_turn`'s `select!` arm, the idle watchdog can't preempt it,
/// so the turn — and the raised in-turn threshold — would be stuck. A timed-out
/// write aborts the turn (the socket is dropped, so a partial frame is harmless).
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// A live Wyoming connection: buffered reader + writer halves plus the PCM format
/// for outgoing audio frames. Generic over the IO so it works with a real
/// `TcpStream` in production and a duplex pipe in tests.
pub struct WyomingConnection<R, W> {
    reader: R,
    writer: W,
    format: AudioFormat,
    /// Per-write deadline ([`WRITE_TIMEOUT`] by default; shortened in tests).
    write_timeout: Duration,
    timestamp_ms: u64,
    /// Follow-up chain depth to stamp on this turn's `audio-start` (0 = an ordinary
    /// wake-word turn; >0 = the device auto-opened this turn after a reply, so the
    /// orchestrator includes recent history and bounds the chain).
    followup_depth: u32,
    /// Listen window (seconds) echoed on a follow-up turn's `audio-start`, so the
    /// orchestrator sizes that turn's no-speech VAD window to match. 0 on an ordinary
    /// turn.
    followup_wait_secs: u32,
    /// The display context — what the device is currently showing (e.g. the recipe
    /// screen's tab + scroll state) — stamped in the `screen` block of this turn's
    /// `audio-start` so the orchestrator's LLM knows what the display is showing and can
    /// drive it (switch tabs / scroll / close). `None` on an idle screen. A general,
    /// per-screen concept — see `plans/architecture.md` §4 ("Display context").
    display_context: Option<serde_json::Value>,
    /// Font-scaling state (`scalable` + current global `scale`), stamped as `screen.font`
    /// — **orthogonal** to `display_context`: it describes whether a
    /// resizable text surface is on screen regardless of which widget is foreground, so it
    /// is emitted even on an idle screen. Lets the Core resolve "increase/decrease font"
    /// only when there is something to resize. `None` when never set.
    font_context: Option<serde_json::Value>,
    /// This display's stable `device_id`, stamped as the top-level `device_id` of this
    /// turn's `audio-start` so the Core knows which display is speaking (e.g. to show
    /// requested music full screen here). Blank = omitted.
    device_id: String,
    /// How this turn was started — `"word"` (wake word) or `"touch"` (long-press / mic
    /// button / touch barge-in, issue #206) — stamped as `wake` on its `audio-start` so
    /// the Core's Conversations can tell them apart. `None` (a follow-up turn) omits it.
    wake: Option<&'static str>,
}

impl WyomingConnection<BufReader<tokio::net::tcp::OwnedReadHalf>, tokio::net::tcp::OwnedWriteHalf> {
    /// Dial the resolved Wyoming endpoint and wrap the socket. `TCP_NODELAY` is
    /// set so the tiny newline-delimited control frames flush immediately rather
    /// than waiting on Nagle's algorithm.
    pub async fn connect(endpoint: &WyomingEndpoint, format: AudioFormat) -> Result<Self> {
        let stream = dial(endpoint, CONNECT_TIMEOUT).await?;
        stream.set_nodelay(true).ok();
        let (read_half, write_half) = stream.into_split();
        Ok(Self::from_halves(
            BufReader::new(read_half),
            write_half,
            format,
        ))
    }

    /// [`Self::connect`], tried up to `attempts` times with `pause` between tries. Used
    /// by the voice turn: only the dial is retried (nothing has been sent yet, so the
    /// Core can't see a turn twice). The error's outer message (what the UI shows)
    /// names the host and how many dials failed; the chain carries the last one's cause.
    pub async fn connect_with_retry(
        endpoint: &WyomingEndpoint,
        format: AudioFormat,
        attempts: u32,
        pause: Duration,
    ) -> Result<Self> {
        let attempts = attempts.max(1);
        let mut attempt = 1;
        loop {
            match Self::connect(endpoint, format).await {
                Ok(conn) => {
                    if attempt > 1 {
                        log::info!("turn: connected on dial {attempt} of {attempts}");
                    }
                    return Ok(conn);
                }
                Err(e) if attempt < attempts => {
                    log::warn!("turn: dial {attempt} of {attempts} failed: {e:#}; retrying");
                    tokio::time::sleep(pause).await;
                    attempt += 1;
                }
                Err(e) => {
                    return Err(e.context(format!(
                        "Wyoming host {endpoint}: {attempts} dial(s) failed"
                    )))
                }
            }
        }
    }
}

/// Dial `endpoint`, bounded by `timeout` (see [`CONNECT_TIMEOUT`]). Shared by the voice
/// turn and the persistent push channels.
pub async fn dial(endpoint: &WyomingEndpoint, timeout: Duration) -> Result<TcpStream> {
    tokio::time::timeout(timeout, TcpStream::connect(endpoint.socket_addr()))
        .await
        .map_err(|_| anyhow::anyhow!("timed out after {timeout:?}"))
        .and_then(|r| r.map_err(anyhow::Error::from))
        .with_context(|| format!("dialing Wyoming host {endpoint}"))
}

impl<R, W> WyomingConnection<R, W>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    /// Wrap already-split IO halves (used by tests with `tokio::io::duplex`).
    pub fn from_halves(reader: R, writer: W, format: AudioFormat) -> Self {
        Self {
            reader,
            writer,
            format,
            write_timeout: WRITE_TIMEOUT,
            timestamp_ms: 0,
            followup_depth: 0,
            followup_wait_secs: 0,
            display_context: None,
            font_context: None,
            device_id: String::new(),
            wake: None,
        }
    }

    /// Override the per-write deadline (tests use a short one).
    #[cfg(test)]
    fn set_write_timeout(&mut self, timeout: Duration) {
        self.write_timeout = timeout;
    }

    /// Write one frame, bounded by [`Self::write_timeout`] (see [`WRITE_TIMEOUT`]).
    async fn write(&mut self, ev: &WyomingEvent, what: &'static str) -> Result<()> {
        tokio::time::timeout(
            self.write_timeout,
            protocol::write_event(&mut self.writer, ev),
        )
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "timed out after {:?} (peer not reading)",
                self.write_timeout
            )
        })
        .and_then(|r| r.map_err(anyhow::Error::from))
        .context(what)
    }

    /// Set the display context stamped on this turn's `audio-start` (in the `screen`
    /// block) so the orchestrator's LLM knows what the display is showing. `None`
    /// clears it (idle screen). Call before [`Self::send_audio_start`].
    pub fn set_display_context(&mut self, screen: Option<serde_json::Value>) {
        self.display_context = screen;
    }

    /// Set the font-scaling context stamped as `screen.font` on this turn's `audio-start`
    /// (`scalable` + current global `scale` + at-min/at-max). `None` leaves it off.
    /// Orthogonal to [`Self::set_display_context`] — both may be set. Call before
    /// [`Self::send_audio_start`].
    pub fn set_font_context(&mut self, font: Option<serde_json::Value>) {
        self.font_context = font;
    }

    /// Set this display's `device_id`, stamped on this turn's `audio-start`. Blank leaves
    /// it off. Call before [`Self::send_audio_start`].
    pub fn set_device_id(&mut self, device_id: impl Into<String>) {
        self.device_id = device_id.into();
    }

    /// Set how this turn was started ([`protocol::WAKE_WORD`] / [`protocol::WAKE_TOUCH`]),
    /// stamped as `wake` on its `audio-start`. `None` leaves it off (a follow-up turn).
    /// Call before [`Self::send_audio_start`].
    pub fn set_wake(&mut self, wake: Option<&'static str>) {
        self.wake = wake;
    }

    /// Mark this turn as a **follow-up** (the device auto-opened the mic after a reply,
    /// no wake word) so its `audio-start` carries `followup_depth` + the `wait_secs`
    /// listen window to echo back. `depth == 0` leaves it an ordinary turn. Call before
    /// [`Self::send_audio_start`].
    pub fn set_followup(&mut self, depth: u32, wait_secs: u32) {
        self.followup_depth = depth;
        self.followup_wait_secs = wait_secs;
    }

    /// Send the `audio-start` header that opens the outbound audio stream. On a
    /// follow-up turn it also stamps the chain depth + listen window so the orchestrator
    /// includes recent history, bounds the chain, and sizes its no-speech window.
    pub async fn send_audio_start(&mut self) -> Result<()> {
        let mut ev = WyomingEvent::audio_start_followup(
            self.format.into(),
            self.timestamp_ms,
            self.followup_depth,
            self.followup_wait_secs,
        )
        .with_device_id(&self.device_id)
        .with_wake(self.wake.unwrap_or(""));
        // Stamp the turn's `screen` block: the foreground widget context (e.g. recipe
        // tab/scroll state) so the orchestrator's LLM can drive the display. (The Core
        // owns the timers, so they are not reported here.)
        let mut screen = self
            .display_context
            .as_ref()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        // The orthogonal font-scaling state (resizable? current scale?) — also reported
        // regardless of the foreground widget, so "increase/decrease font" can resolve.
        if let Some(font) = &self.font_context {
            screen.insert("font".into(), font.clone());
        }
        if !screen.is_empty() {
            if let serde_json::Value::Object(map) = &mut ev.data {
                map.insert("screen".into(), serde_json::Value::Object(screen));
            }
        }
        self.write(&ev, "sending audio-start").await
    }

    /// Send one `audio-chunk` carrying `samples` as little-endian `i16` PCM. The
    /// stream timestamp advances by the chunk's duration so the server can align
    /// frames.
    pub async fn send_chunk(&mut self, samples: &[i16]) -> Result<()> {
        let mut pcm = Vec::with_capacity(samples.len() * 2);
        for &s in samples {
            pcm.extend_from_slice(&s.to_le_bytes());
        }
        let ev = WyomingEvent::audio_chunk(self.format.into(), self.timestamp_ms, pcm);
        // Advance the running timestamp by this chunk's wall-clock duration (ms).
        let frames = samples.len() as u64 / self.format.channels.max(1) as u64;
        self.timestamp_ms += frames * 1000 / self.format.rate.max(1) as u64;
        self.write(&ev, "sending audio-chunk").await
    }

    /// Send the `audio-stop` footer that ends the outbound audio stream.
    pub async fn send_audio_stop(&mut self) -> Result<()> {
        let ev = WyomingEvent::audio_stop(self.timestamp_ms);
        self.write(&ev, "sending audio-stop").await
    }

    /// Send an `anamanti-interrupt` (barge-in) frame so the orchestrator aborts the
    /// in-flight reply's LLM generation + TTS at once, rather than only noticing
    /// when the socket is torn down.
    pub async fn send_interrupt(&mut self) -> Result<()> {
        self.write(&WyomingEvent::interrupt(), "sending interrupt")
            .await
    }

    /// Read the next event from the server, or `None` on a clean close.
    pub async fn read_event(&mut self) -> Result<Option<WyomingEvent>> {
        protocol::read_event(&mut self.reader)
            .await
            .context("reading Wyoming event")
    }
}

/// Updates surfaced from a turn as it progresses. The engine translates these
/// into FRB events for the UI (transcript render, reply text, connection status).
#[derive(Debug, Clone, PartialEq)]
pub enum TurnUpdate {
    /// The socket opened and `audio-start` was sent; now streaming PCM.
    Streaming,
    /// A (final) transcript arrived from the STT server.
    Transcript(String),
    /// One streamed LLM reply-token fragment (Phase 5). The UI appends these to
    /// render the reply token-by-token.
    ReplyToken(String),
    /// The reply's TTS audio has started arriving and is now being played back
    /// through the speakers (Phase 5 SPEAKING).
    Speaking,
    /// A device-action **recipe** command relayed from the orchestrator: show a
    /// parsed recipe on the recipe-mode screen, or dismiss it. Handled by the UI
    /// (the recipe screen outlives the turn's socket), so it does not change the
    /// turn's state machine.
    Recipe(protocol::RecipeCommand),
    /// A device-action **weather** command relayed from the orchestrator: show the
    /// forecast full-screen, refresh the ambient indicator, or dismiss. Handled by the
    /// UI (the weather screen outlives the turn's socket), so it does not change the
    /// turn's state machine.
    Weather(protocol::WeatherCommand),
    /// A device-action **place** command relayed from the orchestrator: show a place
    /// card full-screen, or dismiss it. Handled by the UI (the place card outlives the
    /// turn's socket), so it does not change the turn's state machine.
    Place(protocol::PlaceCommand),
    /// A device-action **camera** command relayed from the orchestrator: open the live
    /// camera view of a named camera, or close it (`plans/CameraPlan.md`). Handled by
    /// the UI (the camera view outlives the turn's socket), so it does not change the
    /// turn's state machine. Carries only the camera's display name, never a URL.
    Camera(protocol::CameraCommand),
    /// A device-action **music screen** command relayed from the orchestrator's
    /// `music_screen` tool: which music screen to show (`"now_playing"` / `"up_next"` /
    /// `"hidden"`). Handled by the UI (the music player outlives the turn's socket), so it
    /// does not change the turn's state machine.
    Music(String),
    /// A device-action **font** command relayed from the orchestrator: step the global
    /// on-screen font scale up or down. Handled by the UI (device-local, persisted), so it
    /// does not change the turn's state machine.
    Font(protocol::FontCommand),
    /// A device-action **do-not-disturb** command relayed from the orchestrator's
    /// `do_not_disturb` tool (issue #213): this display's manual setting or meeting.
    /// Handled by the UI (which owns and combines the inputs), so it does not change the
    /// turn's state machine.
    Dnd(protocol::DndCommand),
    /// The orchestrator asked the device to **listen for a follow-up** after its reply.
    /// The payload is `(depth, wait_secs)`: the chain depth the follow-up turn should
    /// carry, and how long to keep the mic open for input before sleeping (longer after
    /// a question). Does not change this turn's state machine — the engine reopens the
    /// mic (no wake word) once the reply audio finishes draining. See `plans/Plan.MD`.
    ListenFollowup(u32, u32),
    /// The orchestrator's reply to a guided voice-enrollment capture (sample or verify;
    /// SpeakerEnrollmentPlan.md Phase 2), relayed on the voice-turn socket. The payload
    /// is the raw `anamanti-enroll-result` data block as a JSON string; the enrollment
    /// screen (which outlives the turn) parses it to show progress / the verify result.
    /// Does not change the turn's state machine.
    EnrollResult(String),
    /// The turn ended cleanly and the client is back to idle.
    Finished,
}

/// How long to wait with no server events before defensively abandoning a turn.
pub const DEFAULT_TURN_TIMEOUT: Duration = Duration::from_secs(15);

/// Drive one voice turn over an already-connected [`WyomingConnection`], applying
/// the pure [`Session`] state machine. Streams PCM pulled from `pcm_rx` up to the
/// server, reads `transcript` / `reply-token` / TTS-audio events down, reporting
/// progress via `on_update` and handing decoded playback PCM to `on_audio`.
///
/// `on_audio(pcm, rate)` receives each TTS `audio-chunk` as little-endian `i16`
/// samples plus the stream's sample rate; the engine forwards it to the speaker
/// playback sink. `interrupt` is the barge-in channel: a message on it (a new
/// wake word fired mid-turn) injects a `Stop`, cutting the turn short so a fresh
/// one can begin.
///
/// The caller has already opened the socket, so the machine starts by consuming a
/// synthetic `WakeWord`→`Connected` pair; from there real IO drives it. Returns
/// when the turn reaches [`SessionState::Idle`] again.
#[allow(clippy::too_many_arguments)]
pub async fn run_turn<R, W>(
    conn: &mut WyomingConnection<R, W>,
    mut pcm_rx: mpsc::Receiver<Vec<i16>>,
    mut on_update: impl FnMut(TurnUpdate),
    mut on_audio: impl FnMut(&[i16], u32),
    mut interrupt: mpsc::Receiver<()>,
    timeout: Duration,
) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut session = Session::new();
    // The engine only calls this after a wake word fired and the socket opened.
    session.on_input(ControlInput::WakeWord); // → OpenConnection (already done)
    run_actions(
        conn,
        session.on_input(ControlInput::Connected),
        &mut on_update,
    )
    .await?;
    on_update(TurnUpdate::Streaming);

    // Sample rate of the inbound TTS stream, learned from its `audio-start`.
    let mut playback_rate: u32 = crate::audio::TARGET_SAMPLE_RATE;
    let mut deadline = Instant::now() + timeout;

    while session.state().is_active() {
        tokio::select! {
            biased;

            // Barge-in: a new wake word (or on-device VAD) fired mid-turn → tell the
            // orchestrator to abort the in-flight reply, then stop this turn so a
            // fresh one can start. The engine has already flushed local playback.
            // Sending here is cancellation-safe: this arm is mutually exclusive with
            // the `read_event` arm, so no partially-read frame is dropped. A failed
            // send (socket already gone) is fine — we tear the turn down regardless.
            _ = interrupt.recv() => {
                let _ = conn.send_interrupt().await;
                let actions = session.on_input(ControlInput::Stop);
                run_actions(conn, actions, &mut on_update).await?;
            }

            // Idle watchdog: no server activity for `timeout` → abandon the turn.
            _ = tokio::time::sleep_until(deadline) => {
                let actions = session.on_input(ControlInput::Timeout);
                run_actions(conn, actions, &mut on_update).await?;
                deadline = Instant::now() + timeout;
            }

            // Downstream: transcript / reply-token / TTS-audio events.
            event = conn.read_event() => {
                deadline = Instant::now() + timeout;
                match event? {
                    Some(ev) => {
                        handle_server_event(
                            &mut session, conn, ev,
                            &mut playback_rate, &mut on_update, &mut on_audio,
                        ).await?
                    }
                    None => {
                        // Peer closed the socket.
                        let actions = session.on_input(ControlInput::Closed);
                        run_actions(conn, actions, &mut on_update).await?;
                    }
                }
            }

            // Upstream: a captured PCM chunk to forward — only while STREAMING.
            //
            // The `if session.is_streaming()` precondition is load-bearing, not just
            // an optimization: `conn.read_event()` above is NOT cancellation-safe
            // (it interleaves `read_line` + `read_exact`), so if this branch fired
            // and won the `select!` while a read was suspended mid-frame, that
            // partially-read event would be dropped and the next read would resume in
            // the middle of a binary PCM payload ("stream did not contain valid
            // UTF-8"). During SPEAKING the capture thread keeps pushing mic PCM here
            // (dropped anyway), so leaving the branch enabled would corrupt every TTS
            // audio-chunk read. Disabling it while not streaming keeps the socket
            // reader the only consumer during playback.
            chunk = pcm_rx.recv(), if session.is_streaming() => {
                match chunk {
                    Some(samples) => {
                        conn.send_chunk(&samples).await?;
                    }
                    None => {
                        // Capture side hung up: stop the turn gracefully.
                        let actions = session.on_input(ControlInput::Stop);
                        run_actions(conn, actions, &mut on_update).await?;
                    }
                }
            }
        }

        // Once CLOSING has drained its `audio-stop`, finish the teardown.
        if session.state() == SessionState::Closing {
            let actions = session.on_input(ControlInput::Closed);
            run_actions(conn, actions, &mut on_update).await?;
        }
    }

    on_update(TurnUpdate::Finished);
    Ok(())
}

/// Handle one inbound server event.
///
/// - `transcript` (server-side VAD end-of-speech) → render it and transition
///   `STREAMING → SPEAKING` (sends the mic `audio-stop`).
/// - `reply-token` (Phase 5) → surface the streamed reply fragment.
/// - TTS `audio-start` → note the playback rate and report `Speaking`.
/// - TTS `audio-chunk` → decode the little-endian `i16` payload and hand it to
///   `on_audio` for playback.
/// - TTS `audio-stop` → `PlaybackFinished`, ending the turn.
async fn handle_server_event<R, W>(
    session: &mut Session,
    conn: &mut WyomingConnection<R, W>,
    event: WyomingEvent,
    playback_rate: &mut u32,
    on_update: &mut impl FnMut(TurnUpdate),
    on_audio: &mut impl FnMut(&[i16], u32),
) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    use protocol::types;

    if let Some(text) = event.transcript_text() {
        on_update(TurnUpdate::Transcript(text.to_string()));
        let actions = session.on_input(ControlInput::EndOfSpeech);
        run_actions(conn, actions, on_update).await?;
        return Ok(());
    }
    if let Some(text) = event.reply_token_text() {
        on_update(TurnUpdate::ReplyToken(text.to_string()));
        return Ok(());
    }

    match event.event_type.as_str() {
        types::AUDIO_START => {
            if let Some(fmt) = protocol::audio_format(&event.data) {
                *playback_rate = fmt.rate;
            }
            on_update(TurnUpdate::Speaking);
        }
        types::AUDIO_CHUNK => {
            if let Some(payload) = &event.payload {
                let pcm = decode_pcm_i16(payload);
                if !pcm.is_empty() {
                    on_audio(&pcm, *playback_rate);
                }
            }
        }
        types::AUDIO_STOP => {
            let actions = session.on_input(ControlInput::PlaybackFinished);
            run_actions(conn, actions, on_update).await?;
        }
        // A device action (recipe show/dismiss) relayed from the orchestrator. The
        // recipe screen is owned by the UI and outlives the turn, so just surface it
        // and keep going.
        types::RECIPE => {
            if let Some(cmd) = event.recipe_command() {
                on_update(TurnUpdate::Recipe(cmd));
            }
        }
        // A device action (weather show/dismiss) relayed on the voice-turn socket. The
        // weather screen is owned by the UI and outlives the turn, so just surface it
        // and keep going. (Ambient `current` refreshes ride the persistent channel.)
        types::WEATHER => {
            if let Some(cmd) = event.weather_command() {
                on_update(TurnUpdate::Weather(cmd));
            }
        }
        // A device action (place show/dismiss) relayed on the voice-turn socket. The
        // place card is owned by the UI and outlives the turn, so just surface it.
        types::PLACE => {
            if let Some(cmd) = event.place_command() {
                on_update(TurnUpdate::Place(cmd));
            }
        }
        // A device action (camera show/dismiss) relayed on the voice-turn socket. The
        // camera view is owned by the UI and outlives the turn, so just surface it.
        types::CAMERA => {
            if let Some(cmd) = event.camera_command() {
                on_update(TurnUpdate::Camera(cmd));
            }
        }
        // A voice `music_screen` command relayed on the voice-turn socket (show/hide the
        // now-playing / up-next screens). Only `screen` commands arrive here; the
        // now_playing/dismiss pushes ride the persistent music channel. The music player
        // is owned by the UI and outlives the turn, so just surface it.
        types::MUSIC => {
            if let Some(protocol::MusicCommand::Screen(screen)) = event.music_command() {
                on_update(TurnUpdate::Music(screen));
            }
        }
        // A device action (font increase/decrease) relayed on the voice-turn socket. The
        // global font scale is owned by the UI (device-local, persisted), so just surface it.
        types::FONT => {
            if let Some(cmd) = event.font_command() {
                on_update(TurnUpdate::Font(cmd));
            }
        }
        // A voice do-not-disturb / meeting command for this display (issue #213). The UI
        // owns the setting, so just surface it.
        types::DND => {
            if let Some(cmd) = event.dnd_command_of() {
                on_update(TurnUpdate::Dnd(cmd));
            }
        }
        // The orchestrator's reply to an enrollment capture (sample/verify). The enroll
        // screen owns the flow and outlives the turn, so just surface the raw result.
        types::ENROLL_RESULT => {
            on_update(TurnUpdate::EnrollResult(event.data.to_string()));
        }
        // Follow-up-listen request (the reply was a question). Surface it without
        // touching the turn state — it arrives mid-SPEAKING, and the engine reopens
        // the mic only once the reply audio has drained (see engine/net.rs).
        types::LISTEN => {
            if let Some((depth, wait_secs)) = event.listen_params() {
                on_update(TurnUpdate::ListenFollowup(depth, wait_secs));
            }
        }
        // voice-started / info / etc. don't change the turn.
        _ => {}
    }
    Ok(())
}

/// Decode a little-endian `i16` PCM payload into samples. A trailing odd byte
/// (never expected from a well-formed server) is ignored.
fn decode_pcm_i16(bytes: &[u8]) -> Vec<i16> {
    bytes
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect()
}

/// Execute the side effects a transition asked for.
async fn run_actions<R, W>(
    conn: &mut WyomingConnection<R, W>,
    actions: Vec<Action>,
    _on_update: &mut impl FnMut(TurnUpdate),
) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    for action in actions {
        match action {
            // The connection is opened by the caller before `run_turn`; the
            // machine still emits these for symmetry, so they're no-ops here.
            Action::OpenConnection => {}
            Action::Close => {}
            Action::SendAudioStart => conn.send_audio_start().await?,
            Action::SendAudioStop => conn.send_audio_stop().await?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wyoming::protocol::{read_event, types};
    use serde_json::json;
    use std::net::IpAddr;
    use tokio::io::BufReader as TokioBufReader;
    use tokio::net::TcpListener;

    /// The PCM format a mock Piper TTS reply arrives in (22.05 kHz mono 16-bit).
    const TTS_22K: protocol::AudioFormat = protocol::AudioFormat {
        rate: 22_050,
        width_bytes: 2,
        channels: 1,
    };

    /// Send an `audio-start` through a duplex pipe and return its parsed frame.
    async fn audio_start_frame(
        conn: WyomingConnection<impl AsyncBufRead + Unpin, impl AsyncWrite + Unpin>,
        server_io: tokio::io::DuplexStream,
    ) -> WyomingEvent {
        let mut conn = conn;
        conn.send_audio_start().await.unwrap();
        drop(conn); // close writer so the read hits EOF cleanly
        let (sr, _sw) = tokio::io::split(server_io);
        let mut server = TokioBufReader::new(sr);
        let start = read_event(&mut server).await.unwrap().unwrap();
        assert_eq!(start.event_type, types::AUDIO_START);
        start
    }

    fn duplex_conn() -> (
        WyomingConnection<
            TokioBufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
            tokio::io::WriteHalf<tokio::io::DuplexStream>,
        >,
        tokio::io::DuplexStream,
    ) {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (cr, cw) = tokio::io::split(client_io);
        (
            WyomingConnection::from_halves(TokioBufReader::new(cr), cw, AudioFormat::default()),
            server_io,
        )
    }

    #[tokio::test]
    async fn audio_start_carries_the_widget_context() {
        let (mut conn, server_io) = duplex_conn();
        conn.set_display_context(Some(
            json!({ "kind": "recipe", "recipe": { "tab": "steps" } }),
        ));
        let start = audio_start_frame(conn, server_io).await;
        assert_eq!(start.data["screen"]["kind"], json!("recipe"));
        assert_eq!(start.data["screen"]["recipe"]["tab"], json!("steps"));
        assert!(start.data["screen"].get("timers").is_none());
    }

    #[tokio::test]
    async fn audio_start_stamps_font_context_even_on_idle_screen() {
        // Font state is orthogonal to the foreground widget: the `screen` block carries
        // `font` even with no `kind`.
        let (mut conn, server_io) = duplex_conn();
        conn.set_font_context(Some(json!({
            "scalable": true, "scale": 1.1, "at_min": false, "at_max": false
        })));
        let start = audio_start_frame(conn, server_io).await;
        assert_eq!(start.data["screen"]["font"]["scalable"], json!(true));
        assert_eq!(start.data["screen"]["font"]["scale"], json!(1.1));
        assert!(start.data["screen"].get("kind").is_none());
    }

    #[tokio::test]
    async fn audio_start_stamps_the_device_id_when_known() {
        let (mut conn, server_io) = duplex_conn();
        conn.set_device_id("anamanti-140ac5942aca");
        let start = audio_start_frame(conn, server_io).await;
        assert_eq!(start.data["device_id"], json!("anamanti-140ac5942aca"));
        let (conn, server_io) = duplex_conn();
        let start = audio_start_frame(conn, server_io).await;
        assert!(start.data.get("device_id").is_none());
    }

    #[tokio::test]
    async fn audio_start_omits_screen_block_when_no_context() {
        let (conn, server_io) = duplex_conn();
        let start = audio_start_frame(conn, server_io).await;
        assert!(start.data.get("screen").is_none());
    }

    #[tokio::test]
    async fn connection_sends_well_formed_audio_frames() {
        // Client writes into one end of a duplex; the "server" reads the frames.
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (cr, cw) = tokio::io::split(client_io);
        let mut conn =
            WyomingConnection::from_halves(TokioBufReader::new(cr), cw, AudioFormat::default());

        conn.send_audio_start().await.unwrap();
        conn.send_chunk(&[1, -1, 2, -2]).await.unwrap();
        conn.send_audio_stop().await.unwrap();
        drop(conn); // close writer so reads hit EOF

        let (sr, _sw) = tokio::io::split(server_io);
        let mut server = TokioBufReader::new(sr);

        let start = read_event(&mut server).await.unwrap().unwrap();
        assert_eq!(start.event_type, types::AUDIO_START);

        let chunk = read_event(&mut server).await.unwrap().unwrap();
        assert_eq!(chunk.event_type, types::AUDIO_CHUNK);
        // 4 samples × 2 bytes little-endian.
        assert_eq!(
            chunk.payload.as_deref(),
            Some(
                [1i16, -1, 2, -2]
                    .iter()
                    .flat_map(|s| s.to_le_bytes())
                    .collect::<Vec<_>>()
                    .as_slice()
            )
        );

        let stop = read_event(&mut server).await.unwrap().unwrap();
        assert_eq!(stop.event_type, types::AUDIO_STOP);
    }

    #[tokio::test]
    async fn run_turn_streams_transcript_reply_and_plays_tts() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (cr, cw) = tokio::io::split(client_io);
        let mut conn =
            WyomingConnection::from_halves(TokioBufReader::new(cr), cw, AudioFormat::default());

        // Mock orchestrator: read audio-start + a mic chunk, return a transcript,
        // read the device's audio-stop, then stream a reply token and a TTS
        // audio-start → audio-chunk → audio-stop back for playback.
        let server = tokio::spawn(async move {
            let (sr, sw) = tokio::io::split(server_io);
            let mut reader = TokioBufReader::new(sr);
            let mut writer = sw;

            let start = read_event(&mut reader).await.unwrap().unwrap();
            assert_eq!(start.event_type, types::AUDIO_START);
            let chunk = read_event(&mut reader).await.unwrap().unwrap();
            assert_eq!(chunk.event_type, types::AUDIO_CHUNK);

            let transcript =
                WyomingEvent::with_data(types::TRANSCRIPT, json!({ "text": "hello world" }));
            protocol::write_event(&mut writer, &transcript)
                .await
                .unwrap();

            // Device stops its mic stream once it sees the transcript.
            let stop = read_event(&mut reader).await.unwrap().unwrap();
            assert_eq!(stop.event_type, types::AUDIO_STOP);

            // Reply token + TTS audio back to the device.
            protocol::write_event(&mut writer, &WyomingEvent::reply_token("Hi "))
                .await
                .unwrap();
            protocol::write_event(&mut writer, &WyomingEvent::reply_token("there"))
                .await
                .unwrap();
            let tts_pcm: Vec<u8> = [100i16, -100, 200, -200]
                .iter()
                .flat_map(|s| s.to_le_bytes())
                .collect();
            for ev in [
                WyomingEvent::audio_start(TTS_22K, 0),
                WyomingEvent::audio_chunk(TTS_22K, 0, tts_pcm),
                WyomingEvent::audio_stop(0),
            ] {
                protocol::write_event(&mut writer, &ev).await.unwrap();
            }
        });

        let (pcm_tx, pcm_rx) = mpsc::channel::<Vec<i16>>(8);
        pcm_tx.send(vec![7i16; 160]).await.unwrap();
        let (_int_tx, int_rx) = mpsc::channel::<()>(1);

        let mut updates = Vec::new();
        let mut played: Vec<i16> = Vec::new();
        let mut played_rate = 0u32;
        run_turn(
            &mut conn,
            pcm_rx,
            |u| updates.push(u),
            |pcm, rate| {
                played.extend_from_slice(pcm);
                played_rate = rate;
            },
            int_rx,
            Duration::from_secs(5),
        )
        .await
        .unwrap();

        drop(pcm_tx);
        server.await.unwrap();

        assert!(updates.contains(&TurnUpdate::Streaming));
        assert!(updates.contains(&TurnUpdate::Transcript("hello world".to_string())));
        assert!(updates.contains(&TurnUpdate::ReplyToken("Hi ".to_string())));
        assert!(updates.contains(&TurnUpdate::ReplyToken("there".to_string())));
        assert!(updates.contains(&TurnUpdate::Speaking));
        assert_eq!(updates.last(), Some(&TurnUpdate::Finished));
        assert_eq!(played, vec![100, -100, 200, -200]);
        assert_eq!(played_rate, 22_050);
    }

    #[tokio::test]
    async fn follow_up_listen_frame_surfaces_before_the_turn_ends() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (cr, cw) = tokio::io::split(client_io);
        let mut conn =
            WyomingConnection::from_halves(TokioBufReader::new(cr), cw, AudioFormat::default());

        // Mock orchestrator: transcript → reply → TTS audio, then an `anamanti-listen`
        // (question reply) BEFORE the final audio-stop — the device ends its turn on
        // the first audio-stop, so the listen frame must arrive first.
        let server = tokio::spawn(async move {
            let (sr, sw) = tokio::io::split(server_io);
            let mut reader = TokioBufReader::new(sr);
            let mut writer = sw;

            let _ = read_event(&mut reader).await.unwrap().unwrap(); // audio-start
            protocol::write_event(
                &mut writer,
                &WyomingEvent::with_data(types::TRANSCRIPT, json!({ "text": "what time is it" })),
            )
            .await
            .unwrap();
            let _ = read_event(&mut reader).await.unwrap().unwrap(); // device audio-stop

            protocol::write_event(
                &mut writer,
                &WyomingEvent::reply_token("Morning or evening?"),
            )
            .await
            .unwrap();
            protocol::write_event(&mut writer, &WyomingEvent::audio_start(TTS_22K, 0))
                .await
                .unwrap();
            // The follow-up signal (depth 2, 10 s window), then the terminating audio-stop.
            protocol::write_event(&mut writer, &WyomingEvent::listen(2, 10))
                .await
                .unwrap();
            protocol::write_event(&mut writer, &WyomingEvent::audio_stop(0))
                .await
                .unwrap();
        });

        let (_pcm_tx, pcm_rx) = mpsc::channel::<Vec<i16>>(8);
        let (_int_tx, int_rx) = mpsc::channel::<()>(1);
        let mut updates = Vec::new();
        run_turn(
            &mut conn,
            pcm_rx,
            |u| updates.push(u),
            |_, _| {},
            int_rx,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        server.await.unwrap();

        // The follow-up-listen request surfaced with its depth + window, and the turn
        // still ended cleanly on the audio-stop that followed it.
        assert!(updates.contains(&TurnUpdate::ListenFollowup(2, 10)));
        assert_eq!(updates.last(), Some(&TurnUpdate::Finished));
        let listen_pos = updates
            .iter()
            .position(|u| matches!(u, TurnUpdate::ListenFollowup(..)))
            .unwrap();
        let finish_pos = updates.len() - 1;
        assert!(listen_pos < finish_pos, "listen must precede the turn end");
    }

    #[tokio::test]
    async fn camera_frames_surface_as_turn_updates() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (cr, cw) = tokio::io::split(client_io);
        let mut conn =
            WyomingConnection::from_halves(TokioBufReader::new(cr), cw, AudioFormat::default());

        // Mock orchestrator: transcript, then a camera show + dismiss, then the TTS
        // audio-start/stop that ends the turn.
        let server = tokio::spawn(async move {
            let (sr, sw) = tokio::io::split(server_io);
            let mut reader = TokioBufReader::new(sr);
            let mut writer = sw;

            let _ = read_event(&mut reader).await.unwrap().unwrap(); // audio-start
            protocol::write_event(
                &mut writer,
                &WyomingEvent::with_data(types::TRANSCRIPT, json!({ "text": "show the door" })),
            )
            .await
            .unwrap();
            let _ = read_event(&mut reader).await.unwrap().unwrap(); // device audio-stop
            for ev in [
                WyomingEvent::camera_show("Front Door"),
                WyomingEvent::camera_dismiss(),
                WyomingEvent::audio_start(TTS_22K, 0),
                WyomingEvent::audio_stop(0),
            ] {
                protocol::write_event(&mut writer, &ev).await.unwrap();
            }
        });

        let (_pcm_tx, pcm_rx) = mpsc::channel::<Vec<i16>>(8);
        let (_int_tx, int_rx) = mpsc::channel::<()>(1);
        let mut updates = Vec::new();
        run_turn(
            &mut conn,
            pcm_rx,
            |u| updates.push(u),
            |_, _| {},
            int_rx,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        server.await.unwrap();

        assert!(
            updates.contains(&TurnUpdate::Camera(protocol::CameraCommand::Show(
                "Front Door".to_string()
            )))
        );
        assert!(updates.contains(&TurnUpdate::Camera(protocol::CameraCommand::Dismiss)));
        assert_eq!(updates.last(), Some(&TurnUpdate::Finished));
    }

    #[tokio::test]
    async fn audio_start_stamps_the_camera_display_context() {
        let (mut conn, server_io) = duplex_conn();
        conn.set_display_context(Some(
            json!({ "kind": "camera", "camera": { "name": "Front Door" } }),
        ));
        let start = audio_start_frame(conn, server_io).await;
        assert_eq!(start.data["screen"]["kind"], json!("camera"));
        assert_eq!(start.data["screen"]["camera"]["name"], json!("Front Door"));
    }

    #[tokio::test]
    async fn follow_up_turn_stamps_the_audio_start_depth_and_window() {
        // A follow-up turn's `audio-start` carries `followup: true` + `followup_depth`
        // + `wait_secs` so the orchestrator includes history, bounds the chain, and
        // sizes its no-speech window.
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (cr, cw) = tokio::io::split(client_io);
        let mut conn =
            WyomingConnection::from_halves(TokioBufReader::new(cr), cw, AudioFormat::default());
        conn.set_followup(3, 5);
        conn.send_audio_start().await.unwrap();
        drop(conn);

        let (sr, _sw) = tokio::io::split(server_io);
        let mut server = TokioBufReader::new(sr);
        let start = read_event(&mut server).await.unwrap().unwrap();
        assert_eq!(start.event_type, types::AUDIO_START);
        assert_eq!(
            start.data.get("followup").and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(
            start.data.get("followup_depth").and_then(|v| v.as_u64()),
            Some(3)
        );
        assert_eq!(
            start.data.get("wait_secs").and_then(|v| v.as_u64()),
            Some(5)
        );
    }

    #[tokio::test]
    async fn barge_in_interrupt_ends_the_turn() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (cr, cw) = tokio::io::split(client_io);
        let mut conn =
            WyomingConnection::from_halves(TokioBufReader::new(cr), cw, AudioFormat::default());

        // Server accepts audio-start then goes quiet, so only the interrupt can end
        // the turn. It must stay alive so the client's reads block (not EOF). It
        // records every frame type it sees so we can assert the barge-in frame was
        // relayed to the orchestrator.
        let server = tokio::spawn(async move {
            let (sr, _sw) = tokio::io::split(server_io);
            let mut reader = TokioBufReader::new(sr);
            let mut seen = Vec::new();
            while let Ok(Some(ev)) = read_event(&mut reader).await {
                seen.push(ev.event_type);
            }
            seen
        });

        let (_pcm_tx, pcm_rx) = mpsc::channel::<Vec<i16>>(8);
        let (int_tx, int_rx) = mpsc::channel::<()>(1);
        // Fire the barge-in immediately.
        int_tx.send(()).await.unwrap();

        let mut updates = Vec::new();
        run_turn(
            &mut conn,
            pcm_rx,
            |u| updates.push(u),
            |_, _| {},
            int_rx,
            Duration::from_secs(30),
        )
        .await
        .unwrap();

        // The interrupt cut the turn short well before the 30 s watchdog.
        assert_eq!(updates.last(), Some(&TurnUpdate::Finished));
        drop(conn);
        // The device relayed an `anamanti-interrupt` frame so the orchestrator can
        // abort the reply gracefully (not just learn of it via the socket drop).
        let seen = server.await.unwrap();
        assert!(
            seen.iter().any(|t| t == types::INTERRUPT),
            "barge-in should send an interrupt frame; saw {seen:?}"
        );
    }

    #[tokio::test]
    async fn connect_dials_a_real_tcp_endpoint() {
        // Bind a loopback listener and point a WyomingEndpoint at it to exercise
        // the production `TcpStream` dial path (not just the duplex pipe).
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (sr, _sw) = stream.into_split();
            let mut reader = TokioBufReader::new(sr);
            let start = read_event(&mut reader).await.unwrap().unwrap();
            assert_eq!(start.event_type, types::AUDIO_START);
        });

        let endpoint = WyomingEndpoint {
            address: IpAddr::from([127, 0, 0, 1]),
            port: addr.port(),
            hostname: "localhost.".to_string(),
            key: "test-orch".to_string(),
            name: "Test Orchestrator".to_string(),
        };
        let mut conn = WyomingConnection::connect(&endpoint, AudioFormat::default())
            .await
            .expect("dial loopback");
        conn.send_audio_start().await.unwrap();

        server.await.unwrap();
    }

    fn loopback_endpoint(port: u16) -> WyomingEndpoint {
        WyomingEndpoint {
            address: IpAddr::from([127, 0, 0, 1]),
            port,
            hostname: "localhost.".to_string(),
            key: "test-orch".to_string(),
            name: "Test Orchestrator".to_string(),
        }
    }

    /// A free loopback port nobody listens on (bound, then released).
    async fn closed_port() -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    }

    /// The Office display's wake words failed on the first missed dial: the Core was
    /// back a moment later, but the turn had already gone offline. The turn dial now
    /// tries again, so a Core that answers the second dial gets the turn.
    #[tokio::test]
    async fn a_turn_dial_that_misses_once_connects_on_the_retry() {
        let port = closed_port().await;
        let endpoint = loopback_endpoint(port);
        // The Core comes up between the first dial (refused) and the retry.
        let server = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            let (sr, _sw) = stream.into_split();
            let start = read_event(&mut TokioBufReader::new(sr))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(start.event_type, types::AUDIO_START);
        });

        let mut conn = WyomingConnection::connect_with_retry(
            &endpoint,
            AudioFormat::default(),
            TURN_CONNECT_ATTEMPTS,
            Duration::from_millis(400),
        )
        .await
        .expect("the retry reaches the Core");
        conn.send_audio_start().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_core_that_never_answers_fails_after_every_dial() {
        let endpoint = loopback_endpoint(closed_port().await);
        let started = Instant::now();
        let Err(err) = WyomingConnection::connect_with_retry(
            &endpoint,
            AudioFormat::default(),
            3,
            Duration::from_millis(30),
        )
        .await
        else {
            panic!("nobody is listening");
        };
        // The outer message alone (what the offline status shows) names the host.
        let outer = err.to_string();
        assert!(outer.contains(&endpoint.to_string()), "{outer}");
        assert!(outer.contains("3 dial(s) failed"), "{outer}");
        let msg = format!("{err:#}");
        assert!(msg.contains("dialing Wyoming host"), "{msg}");
        // Two pauses between three refused dials: quick, not a timeout.
        assert!(started.elapsed() >= Duration::from_millis(60));
        assert!(started.elapsed() < CONNECT_TIMEOUT);
    }

    #[tokio::test]
    async fn run_turn_times_out_when_server_is_silent() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (cr, cw) = tokio::io::split(client_io);
        let mut conn =
            WyomingConnection::from_halves(TokioBufReader::new(cr), cw, AudioFormat::default());

        // Server reads audio-start but never replies with a transcript. It must
        // stay alive so the client's reads block (rather than hitting EOF), so
        // the *timeout* path is what ends the turn.
        let server = tokio::spawn(async move {
            let (sr, _sw) = tokio::io::split(server_io);
            let mut reader = TokioBufReader::new(sr);
            // Drain whatever the client sends until it closes.
            while read_event(&mut reader).await.transpose().is_some() {}
        });

        let (_pcm_tx, pcm_rx) = mpsc::channel::<Vec<i16>>(8);
        let (_int_tx, int_rx) = mpsc::channel::<()>(1);

        let mut updates = Vec::new();
        run_turn(
            &mut conn,
            pcm_rx,
            |u| updates.push(u),
            |_, _| {},
            int_rx,
            Duration::from_millis(50),
        )
        .await
        .unwrap();

        assert_eq!(updates.last(), Some(&TurnUpdate::Finished));
        drop(conn);
        let _ = server.await;
    }

    /// A peer that keeps the socket open but stops reading fills the send buffer.
    /// Previously the blocked `send_chunk` (inside the `select!` arm) also starved the
    /// idle watchdog, so the turn — and the engine's raised in-turn wake-word
    /// threshold — stuck indefinitely. The per-write deadline must abort the turn.
    #[tokio::test]
    async fn run_turn_aborts_when_peer_stops_reading() {
        // A tiny pipe whose server end is held but never read: writes soon block.
        let (client_io, _server_io) = tokio::io::duplex(256);
        let (cr, cw) = tokio::io::split(client_io);
        let mut conn =
            WyomingConnection::from_halves(TokioBufReader::new(cr), cw, AudioFormat::default());
        conn.set_write_timeout(Duration::from_millis(50));

        let (pcm_tx, pcm_rx) = mpsc::channel::<Vec<i16>>(8);
        let (_int_tx, int_rx) = mpsc::channel::<()>(1);
        // Keep feeding PCM so the turn has something to (try to) stream.
        let feeder =
            tokio::spawn(async move { while pcm_tx.send(vec![0i16; 1024]).await.is_ok() {} });

        // Long idle watchdog: only the write deadline can end this turn in time.
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            run_turn(
                &mut conn,
                pcm_rx,
                |_| {},
                |_, _| {},
                int_rx,
                Duration::from_secs(60),
            ),
        )
        .await
        .expect("run_turn must not hang on a peer that stopped reading");

        let err = result.expect_err("a stalled write should abort the turn");
        assert!(
            format!("{err:#}").contains("timed out"),
            "unexpected error: {err:#}"
        );
        feeder.abort();
    }
}
