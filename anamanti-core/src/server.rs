//! The device-facing Wyoming **server**: accepts the Echo Show's TCP connection
//! and drives turns through the [`Pipeline`]. This is the single endpoint the
//! device discovers over mDNS (Plan.MD Phase 4 bullet 5, "frames stream back to
//! the Echo Show over the Wyoming socket").

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use futures_util::StreamExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use crate::app::AppServices;
use crate::control;
use crate::music::{MusicDucker, NowPlayingService};
use crate::notify::NotificationService;
use crate::orchestrator::{Pipeline, ServiceConnector, TurnEvent, TurnOutcome, TurnStart};
use crate::weather::WeatherService;
use crate::wyoming::protocol::{self, types};
use crate::wyoming::DynConnection;

/// Lowers and restores the house music around a spoken reply. Implemented by
/// [`MusicDucker`] (Snapcast); abstracted so the turn wiring is testable.
#[async_trait]
pub trait Ducker: Send + Sync {
    async fn duck(&self) -> Result<()>;
    async fn restore(&self) -> Result<()>;
}

#[async_trait]
impl Ducker for MusicDucker {
    async fn duck(&self) -> Result<()> {
        MusicDucker::duck(self).await
    }
    async fn restore(&self) -> Result<()> {
        MusicDucker::restore(self).await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DuckOp {
    Duck,
    Restore,
}

/// Music ducking for one device connection. Duck/restore requests go down one channel
/// to one task that applies them **in order**, so a restore can never overtake the duck
/// it undoes (two independently spawned tasks could race). Best-effort: a failure is
/// logged and never touches the turn. The task ends once this handle (and every
/// [`TurnDuck`]) is dropped and the queue has drained.
pub struct ConnectionDucking {
    tx: mpsc::UnboundedSender<DuckOp>,
}

impl ConnectionDucking {
    /// Start the per-connection ducking task.
    pub fn spawn(ducker: Arc<dyn Ducker>) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<DuckOp>();
        tokio::spawn(async move {
            while let Some(op) = rx.recv().await {
                let res = match op {
                    DuckOp::Duck => ducker.duck().await,
                    DuckOp::Restore => ducker.restore().await,
                };
                if let Err(e) = res {
                    log::debug!("music {op:?} failed: {e:#}");
                }
            }
        });
        Self { tx }
    }

    /// A guard for one turn: [`TurnDuck::observe`] ducks on the first
    /// [`TurnEvent::Speaking`], and dropping the guard restores — on every exit path
    /// (a finished reply, an error, a timeout, a barge-in, a disconnect, a panic).
    pub fn turn(&self) -> TurnDuck {
        TurnDuck {
            tx: self.tx.clone(),
            ducked: AtomicBool::new(false),
        }
    }
}

/// Per-turn ducking guard (see [`ConnectionDucking::turn`]).
pub struct TurnDuck {
    tx: mpsc::UnboundedSender<DuckOp>,
    ducked: AtomicBool,
}

impl TurnDuck {
    /// Feed a turn event: the first `Speaking` ducks the music.
    pub fn observe(&self, ev: &TurnEvent) {
        if matches!(ev, TurnEvent::Speaking) && !self.ducked.swap(true, Ordering::SeqCst) {
            let _ = self.tx.send(DuckOp::Duck);
        }
    }
}

impl Drop for TurnDuck {
    fn drop(&mut self) {
        if *self.ducked.get_mut() {
            let _ = self.tx.send(DuckOp::Restore);
        }
    }
}

/// Run one voice turn on `device` after its opening `audio-start` has been parsed into
/// `start` — the entry point the connection handler uses (and the pipeline tests
/// drive). Music is ducked while the reply speaks and restored when the turn ends,
/// however it ends; `on_event` sees every [`TurnEvent`].
pub async fn drive_turn(
    pipeline: &Pipeline,
    device: &mut DynConnection,
    connector: &dyn ServiceConnector,
    start: TurnStart,
    ducking: Option<&ConnectionDucking>,
    on_event: &mut (dyn FnMut(TurnEvent) + Send),
) -> Result<TurnOutcome> {
    let duck = ducking.map(ConnectionDucking::turn);
    let mut observe = |ev: TurnEvent| {
        if let Some(d) = duck.as_ref() {
            d.observe(&ev);
        }
        on_event(ev);
    };
    pipeline
        .run_turn_after_start(device, connector, start, &mut observe)
        .await
    // `duck` drops here (or on unwind), restoring the music if this turn ducked it.
}

/// Accept device connections forever, handling each on its own task. Returns only
/// if the listener itself fails.
pub async fn serve(listener: TcpListener, services: Arc<AppServices>) -> Result<()> {
    loop {
        let (stream, peer) = listener.accept().await?;
        log::info!("device connected: {peer}");
        let services = services.clone();
        tokio::spawn(async move {
            match handle_connection(stream, &services).await {
                Ok(()) => log::info!("device disconnected: {peer}"),
                Err(e) => log::warn!("connection {peer} ended with error: {e:#}"),
            }
        });
    }
}

/// Handle one device connection until the device closes the socket. Each inbound
/// frame is routed by type: a Phase-6 `ambient-*` control frame is answered from
/// the memory store / runtime settings; an `audio-start` opens a voice turn. The
/// Phase-3 device opens a fresh connection per turn, but looping here also supports
/// a device that reuses one socket for several turns or control requests.
async fn handle_connection(stream: TcpStream, services: &AppServices) -> Result<()> {
    let pipeline = &services.pipeline;
    let connector = services.connector.as_ref();
    let peer = stream.peer_addr().ok();
    let mut device = DynConnection::from_tcp_stream(stream);
    // Music ducking for this connection's turns, applied in order on one task. Started
    // on the first turn, so control-only and push-channel connections never spawn it.
    let mut ducking: Option<ConnectionDucking> = None;

    loop {
        match device.read().await? {
            None => return Ok(()), // clean close
            Some(ev) if control::is_control_request(&ev.event_type) => {
                log::info!(
                    "[{}] control request: {}",
                    peer_str(peer.as_ref()),
                    ev.event_type
                );
                control::handle_control(&mut device, &ev, services).await?;
            }
            Some(ev) if ev.event_type == types::AUDIO_START => {
                // The opening frame carries the PCM format, the follow-up chain depth +
                // listen window, and the device context (what the display shows, plus
                // background state like running timers).
                let Some(start) = TurnStart::from_event(&ev) else {
                    continue;
                };
                if ducking.is_none() {
                    ducking = services.ducker.clone().map(ConnectionDucking::spawn);
                }
                let mut on_event = |ev: TurnEvent| log_event(peer.as_ref(), &ev);
                match drive_turn(
                    pipeline,
                    &mut device,
                    connector,
                    start,
                    ducking.as_ref(),
                    &mut on_event,
                )
                .await?
                {
                    TurnOutcome::Completed => continue,
                    TurnOutcome::Disconnected => return Ok(()),
                }
            }
            // device → orchestrator: synthesize an out-of-band announcement (e.g. a
            // timer's "Time's up …") in the Piper voice and stream it straight back.
            Some(ev) if ev.event_type == types::SPEAK => {
                let text = ev.speak_text().unwrap_or_default().to_string();
                log::info!("[{}] speak request: {text:?}", peer_str(peer.as_ref()));
                if !text.trim().is_empty() {
                    pipeline.announce(&mut device, connector, &text).await?;
                }
            }
            // device → orchestrator: an alarm was stopped and wants its morning briefing
            // (issue #212): build the templated briefing and stream it back the same way —
            // unless the display is in do-not-disturb (issue #213) for anything but its
            // sleep hours, when it is skipped.
            Some(ev) if ev.event_type == types::BRIEFING => {
                let device_id = ev
                    .data
                    .get("device_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                // No turn precedes it, so it speaks the household's default language.
                let lang = pipeline.default_lang();
                let now_ms = crate::clock::now_millis() as i64;
                match crate::timer::briefing::for_display(
                    services.settings().as_ref(),
                    &device_id,
                    lang,
                    now_ms,
                )
                .await
                {
                    Some(text) => {
                        log::info!(
                            "[{}] briefing for {device_id:?} ({lang}): {text:?}",
                            peer_str(peer.as_ref())
                        );
                        pipeline
                            .announce_in(&mut device, connector, &text, Some(lang))
                            .await?;
                    }
                    // A bare `audio-stop` ends the display's wait at once: no audio, so
                    // it plays nothing.
                    None => {
                        let (_reader, writer) = device.split_mut();
                        let _ =
                            protocol::write_event(writer, &protocol::WyomingEvent::audio_stop(0))
                                .await;
                    }
                }
            }
            // device → orchestrator: open the persistent proactive-notification
            // channel (Approach A). We register it and then hold the socket open,
            // pushing `ambient-notify` frames down it as they are enqueued. This is a
            // long-lived connection, separate from a per-turn voice socket, so it
            // takes over this task until the device closes it.
            Some(ev) if ev.event_type == types::ANAMANTI_HELLO => {
                let device_id = ev.hello_device_id().unwrap_or_default().to_string();
                let device_name = ev.hello_name().unwrap_or_default().to_string();
                // Optional (newer displays): the display's room mode, recorded on its
                // notify channel so Core features can find e.g. the bedroom display.
                let room_mode = ev.hello_room_mode().unwrap_or_default().to_string();
                // The persistent channel serves proactive notifications (`role=notify`,
                // the default), the ambient weather push (`role=weather`), or the music
                // now-playing push (`role=music`); the write pump below is identical for
                // all three — it just drains whichever service's receiver.
                let channel = PushChannel::for_role(ev.hello_role(), services);
                log::info!(
                    "[{}] {} channel opened (device_id={device_id:?}, name={device_name:?}, room={room_mode:?})",
                    peer_str(peer.as_ref()),
                    channel.label(),
                );
                // Optional (newer displays): the display's do-not-disturb state (issue
                // #213), so nothing is routed to it before the Core knows.
                let dnd = ev.hello_dnd();
                let (conn_id, mut rx) = channel.register(&device_id, &device_name, &room_mode, dnd);
                // The room a display announces on its notify channel is remembered with
                // the household timers, so a wake-up alarm set elsewhere can default to the
                // bedroom display even while it is offline (issue #212).
                if matches!(channel, PushChannel::Notify(_)) {
                    services
                        .settings()
                        .timers()
                        .display_room_seen(&device_id, &room_mode);
                }
                // The notify channel carries the display's do-not-disturb updates up and
                // the household quiet time down (re-sent whenever it changes).
                let is_notify = matches!(channel, PushChannel::Notify(_));
                let mut quiet_changes = is_notify.then(|| {
                    let mut rx = services.notify.dnd().subscribe_quiet();
                    rx.borrow_and_update();
                    rx
                });
                // When the household quiet time runs out, anything held for this display
                // goes out (the Core applies the quiet time itself, so the display's own
                // "off" may already have come and gone).
                let quiet_end = |now: i64| {
                    if is_notify {
                        services.notify.dnd().quiet_until(now)
                    } else {
                        None
                    }
                };
                let mut quiet_ends = quiet_end(crate::clock::now_millis() as i64);
                let (reader, writer) = device.split_mut();
                // The timers channel carries the household timer list down to the
                // display (sent now, then on every change) and the display's "Cancel
                // timer" dismissals back up.
                let is_timers = matches!(channel, PushChannel::Timers);
                let timers = services.settings().timers().clone();
                let mut timer_changes = is_timers.then(|| {
                    timers.display_seen(&device_id, &device_name);
                    let mut rx = timers.subscribe();
                    rx.borrow_and_update();
                    rx
                });
                if is_timers
                    && write_timer_lists(&mut *writer, &timers, &device_id)
                        .await
                        .is_err()
                {
                    channel.deregister(conn_id);
                    return Ok(());
                }
                // Pump enqueued pushes out to the device while reading what the device
                // sends up the channel: today only the timers channel's
                // `anamanti-timer-dismiss`; anything else is ignored. `read_event` is not
                // cancellation-safe mid-frame, so the reads run inside a stream whose
                // in-flight read survives the `select!` picking the write branch
                // (`StreamExt::next` is cancellation-safe; the unfold state keeps the
                // partial read).
                let inbound = futures_util::stream::unfold(reader, |r| async move {
                    match protocol::read_event(&mut *r).await {
                        Ok(Some(ev)) => Some((ev, r)),
                        Ok(None) | Err(_) => None, // device closed / errored
                    }
                });
                tokio::pin!(inbound);
                loop {
                    tokio::select! {
                        incoming = inbound.next() => {
                            let Some(ev) = incoming else { break };
                            if is_notify {
                                if let Some(state) = ev.dnd_update_state() {
                                    services.notify.update_dnd(&device_id, state);
                                }
                            }
                            if is_timers {
                                if let Some(ids) = ev.timer_dismiss_ids() {
                                    let n = timers.dismiss(&ids);
                                    log::info!(
                                        "[{}] {device_id:?} dismissed timer(s) {ids:?} ({n} removed)",
                                        peer_str(peer.as_ref()),
                                    );
                                }
                                // Snoozes and stops taken on the display (resent until
                                // the list reflects them; a repeat changes nothing).
                                if let Some(actions) = ev.alarm_action_reports() {
                                    let n = timers.apply_alarm_reports(&actions);
                                    if n > 0 {
                                        log::info!(
                                            "[{}] {device_id:?} alarm action(s) {actions:?} ({n} applied)",
                                            peer_str(peer.as_ref()),
                                        );
                                    }
                                }
                            }
                        }
                        changed = timers_changed(&mut timer_changes) => {
                            if !changed {
                                timer_changes = None; // service gone: stop watching
                                continue;
                            }
                            if write_timer_lists(&mut *writer, &timers, &device_id).await.is_err() {
                                break;
                            }
                        }
                        changed = timers_changed(&mut quiet_changes) => {
                            if !changed {
                                quiet_changes = None;
                                continue;
                            }
                            let now = crate::clock::now_millis() as i64;
                            quiet_ends = quiet_end(now);
                            let frame = services.notify.dnd().quiet_frame(now);
                            if protocol::write_event(&mut *writer, &frame).await.is_err() {
                                break;
                            }
                            // Ended early: release what it held.
                            services.notify.deliver_held_if_free(&device_id);
                        }
                        () = sleep_until_ms(quiet_ends) => {
                            // Re-armed if the wall clock stepped back and it isn't over yet.
                            quiet_ends = quiet_end(crate::clock::now_millis() as i64);
                            services.notify.deliver_held_if_free(&device_id);
                        }
                        outgoing = rx.recv() => {
                            match outgoing {
                                Some(frame) => {
                                    if protocol::write_event(&mut *writer, &frame).await.is_err() {
                                        if is_notify {
                                            services.notify.requeue_undelivered(&device_id, &frame);
                                        }
                                        break;
                                    }
                                }
                                None => break, // notification service dropped
                            }
                        }
                    }
                }
                channel.deregister(conn_id);
                // A "While you were busy" summary still queued for this connection never
                // reached the display: back in the hold queue (issue #213).
                if is_notify {
                    rx.close();
                    while let Ok(frame) = rx.try_recv() {
                        services.notify.requeue_undelivered(&device_id, &frame);
                    }
                }
                log::info!(
                    "[{}] {} channel closed",
                    peer_str(peer.as_ref()),
                    channel.label()
                );
                return Ok(());
            }
            Some(_) => continue, // ignore stray pre-turn frames
        }
    }
}

/// Send a timers channel its two lists, as `device_id` sees them: the household timers
/// (`anamanti-timers`) and the household alarms (`anamanti-alarms`).
async fn write_timer_lists<W>(
    writer: &mut W,
    timers: &crate::timer::TimerService,
    device_id: &str,
) -> std::io::Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let now = crate::timer::now_ms();
    protocol::write_event(writer, &timers.frame_for(device_id, now)).await?;
    protocol::write_event(writer, &timers.alarms_frame_for(device_id, now as i64)).await
}

/// Sleep until the wall-clock time `until_ms` (epoch ms); never resolves for `None`.
/// Cancellation-safe.
async fn sleep_until_ms(until_ms: Option<i64>) {
    match until_ms {
        Some(until) => {
            let left = until
                .saturating_sub(crate::clock::now_millis() as i64)
                .max(0);
            tokio::time::sleep(std::time::Duration::from_millis(left as u64)).await;
        }
        None => std::future::pending().await,
    }
}

/// Wait for a watched list (the timers, the household quiet time) to change (`true`),
/// or `false` once its service is gone. Never resolves for a channel that doesn't carry
/// it. Cancellation-safe.
async fn timers_changed(changes: &mut Option<tokio::sync::watch::Receiver<()>>) -> bool {
    match changes {
        Some(rx) => rx.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

/// The persistent push service an `anamanti-hello` frame opens, looked up by its
/// `role`: `weather` → the ambient weather push, `music` → the now-playing push,
/// `wakeword` → the custom wake word, `timers` → the household timer list, anything else
/// (the default `notify`) → proactive notifications.
enum PushChannel<'a> {
    Notify(&'a NotificationService),
    Weather(&'a WeatherService),
    Music(&'a NowPlayingService),
    /// The household's custom wake word + training progress; `None` when the studio
    /// is off (the channel then stays open but quiet).
    WakeWord(Option<&'a crate::wakeword::Studio>),
    /// The household timer list (`plans/TimersPlan.md`). Its frames come from the
    /// [`crate::timer::TimerService`] change signal, not a push registry.
    Timers,
}

impl<'a> PushChannel<'a> {
    fn for_role(role: &str, services: &'a AppServices) -> Self {
        match role {
            "weather" => PushChannel::Weather(&services.weather),
            "music" => PushChannel::Music(&services.now_playing),
            "wakeword" => PushChannel::WakeWord(services.wakeword.as_deref()),
            "timers" => PushChannel::Timers,
            _ => PushChannel::Notify(&services.notify),
        }
    }

    fn label(&self) -> &'static str {
        match self {
            PushChannel::Notify(_) => "notify",
            PushChannel::Weather(_) => "weather",
            PushChannel::Music(_) => "music",
            PushChannel::WakeWord(_) => "wakeword",
            PushChannel::Timers => "timers",
        }
    }

    /// Register the channel. Notify channels record the device identity for the config
    /// page's connected-devices list and its do-not-disturb state for routing; music
    /// channels record it so each display's push carries its own music widget style.
    fn register(
        &self,
        device_id: &str,
        name: &str,
        room_mode: &str,
        dnd: Option<protocol::DndState>,
    ) -> (
        u64,
        tokio::sync::mpsc::UnboundedReceiver<protocol::WyomingEvent>,
    ) {
        match self {
            PushChannel::Notify(svc) => svc.register_display(device_id, name, room_mode, dnd),
            PushChannel::Weather(svc) => svc.register(),
            PushChannel::Music(svc) => svc.register(device_id, name),
            PushChannel::WakeWord(Some(studio)) => studio.register(),
            PushChannel::WakeWord(None) | PushChannel::Timers => idle_channels().register((), None),
        }
    }

    fn deregister(&self, conn_id: u64) {
        match self {
            PushChannel::Notify(svc) => svc.deregister(conn_id),
            PushChannel::Weather(svc) => svc.deregister(conn_id),
            PushChannel::Music(svc) => svc.deregister(conn_id),
            PushChannel::WakeWord(Some(studio)) => studio.deregister(conn_id),
            PushChannel::WakeWord(None) | PushChannel::Timers => {
                idle_channels().deregister(conn_id)
            }
        }
    }
}

/// Where wake-word channels park when the studio is off: registered so the
/// connection's pump idles normally, and never sent anything.
fn idle_channels() -> &'static crate::notify::ChannelRegistry<()> {
    static IDLE: std::sync::OnceLock<crate::notify::ChannelRegistry<()>> =
        std::sync::OnceLock::new();
    IDLE.get_or_init(Default::default)
}

fn peer_str(peer: Option<&std::net::SocketAddr>) -> String {
    peer.map(|p| p.to_string()).unwrap_or_default()
}

fn log_event(peer: Option<&std::net::SocketAddr>, ev: &TurnEvent) {
    let who = peer.map(|p| p.to_string()).unwrap_or_default();
    match ev {
        TurnEvent::Streaming => log::debug!("[{who}] streaming audio to STT"),
        TurnEvent::Transcript(t) => log::info!("[{who}] transcript: {t:?}"),
        TurnEvent::Speaker(s) => {
            let label = s.name.as_deref().unwrap_or(&s.speaker_id);
            log::info!(
                "[{who}] speaker: {label}{} (confidence {:.2})",
                if s.is_new { " [new]" } else { "" },
                s.confidence
            );
        }
        TurnEvent::MemoryStored(c) => log::info!("[{who}] remembered: {c:?}"),
        TurnEvent::Reply(r) => log::info!("[{who}] reply: {r:?}"),
        TurnEvent::Speaking => log::debug!("[{who}] streaming TTS audio to device"),
        TurnEvent::Finished => log::debug!("[{who}] turn finished"),
        TurnEvent::ReplyToken(_) => {}
    }
}
