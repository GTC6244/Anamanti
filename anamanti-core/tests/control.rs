//! Phase-6 control-protocol integration tests.
//!
//! These drive the *real* device-facing server accept loop over a loopback TCP
//! socket and exercise the project-local `ambient-*` control frames end-to-end:
//! describing + changing runtime settings and listing/deleting persistent memory.
//! No STT/TTS/LLM services are needed — control requests are answered directly
//! from the memory store and the shared settings.

use std::sync::Arc;
use std::time::Duration;

use anamanti_core::llm::anthropic_auth::AnthropicAuth;
use anamanti_core::memory::{MemoryKind, MemorySource, MemoryStore};
use anamanti_core::orchestrator::{Pipeline, ServiceConnector, TcpConnector};
use anamanti_core::settings::{
    AppSaidConfig, CadoraConfig, DriveConfig, Household, LlmEngine, LlmFactory, RuntimeSettings,
    SharedSettings, SpotifyConfig, DEFAULT_END_SILENCE_MS, DEFAULT_SILERO_THRESHOLD,
    DEFAULT_VOICE_RMS_THRESHOLD,
};
use anamanti_core::wyoming::protocol::{read_event, types, write_event, WyomingEvent};
use serde_json::json;
use tokio::io::BufReader;
use tokio::net::{TcpListener, TcpStream};

/// Start the server on a loopback port and return its address + the shared memory
/// store (so the test can assert on persisted state) + settings.
async fn start_server() -> (std::net::SocketAddr, Arc<MemoryStore>, Arc<SharedSettings>) {
    let (addr, memory, settings, _services) = start_server_with_services().await;
    (addr, memory, settings)
}

/// [`start_server`], also returning the shared services (for the notification tests).
async fn start_server_with_services() -> (
    std::net::SocketAddr,
    Arc<MemoryStore>,
    Arc<SharedSettings>,
    Arc<anamanti_core::app::AppServices>,
) {
    let memory = Arc::new(MemoryStore::open_in_memory().unwrap());
    let factory = LlmFactory {
        ollama_url: "http://127.0.0.1:11434".into(),
        anthropic_base_url: "https://api.anthropic.com".into(),
        anthropic_api_key: None,
        anthropic_max_tokens: 128,
        openai_base_url: "https://api.openai.com".into(),
        openai_api_key: None,
        openai_max_tokens: 128,
        anthropic_token: None,
        home_location: anamanti_core::household::LiveHomeLocation::default(),
        spotify: None,
        cadora: None,
        household_apps: None,
        shopping: None,
        appsaid: None,
        calendar: None,
        directions: None,
        directions_provider: String::new(),
        directions_imperial: false,
        weather: None,
        weather_imperial: false,
        weather_enabled: false,
        places: None,
        places_enabled: true,
        places_provider: "google".to_string(),
        radio: None,
        librespot: None,
        home_assistant: None,
        camera: None,
        music_display: Default::default(),
        timers: Default::default(),
        dnd: Default::default(),
    };
    let (llm, backend, model) = factory
        .build(
            LlmEngine::Native,
            false,
            "duckduckgo",
            None,
            "ollama",
            Some("llama3.2"),
            AnthropicAuth::ApiKey,
        )
        .unwrap();
    let settings = SharedSettings::new(
        factory,
        RuntimeSettings {
            llm,
            engine: LlmEngine::Native,
            web_search: false,
            search_provider: "duckduckgo".to_string(),
            search_api_key: None,
            llm_backend: backend,
            llm_model: model,
            anthropic_api_key: None,
            openai_api_key: None,
            anthropic_oauth_token: None,
            mapbox_token: None,
            anthropic_auth: AnthropicAuth::ApiKey,
            tts_voice: None,
            end_silence_ms: DEFAULT_END_SILENCE_MS,
            voice_rms_threshold: DEFAULT_VOICE_RMS_THRESHOLD,
            silero_threshold: DEFAULT_SILERO_THRESHOLD,
            vad_engine: anamanti_core::config::VadEngineKind::Energy,
            stt: anamanti_core::settings::SttRuntime::default(),
            drive: DriveConfig::default(),
            household: Household::default(),
            spotify: SpotifyConfig::default(),
            cadora: CadoraConfig::default(),
            appsaid: AppSaidConfig::default(),
            home_assistant: Default::default(),
            weather_provider: "visualcrossing".to_string(),
            visualcrossing_key: None,
            google_places_key: None,
            system1: anamanti_core::settings::System1Runtime::default(),
            personality: anamanti_core::settings::Personality::default(),
            pronunciations: Vec::new(),
            language: Default::default(),
            music_display_pins: Default::default(),
            radio: Default::default(),
        },
    );
    let pipeline = Pipeline::with_settings(
        settings.clone(),
        memory.clone(),
        "persona",
        Duration::from_secs(5),
    );
    // A connector is required by the API but control requests never touch it.
    let connector: Arc<dyn ServiceConnector> = Arc::new(TcpConnector {
        stt_addr: "127.0.0.1:1".parse().unwrap(),
        tts_addr: "127.0.0.1:1".parse().unwrap(),
        tts_addrs: Default::default(),
    });

    // No provider keys → the catalog serves its static fallback (no network).
    let catalog = Arc::new(anamanti_core::llm::catalog::ModelCatalog::new(
        "http://unused",
        None,
        "http://unused",
        None,
    ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let services = Arc::new(anamanti_core::app::AppServices::new(
        pipeline, connector, catalog,
    ));
    tokio::spawn(anamanti_core::server::serve(listener, services.clone()));
    (addr, memory, settings, services)
}

/// One control request/response round trip over a fresh connection.
async fn round_trip(addr: std::net::SocketAddr, request: WyomingEvent) -> WyomingEvent {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (r, w) = stream.into_split();
    let mut reader = BufReader::new(r);
    let mut writer = w;
    write_event(&mut writer, &request).await.unwrap();
    read_event(&mut reader).await.unwrap().unwrap()
}

#[tokio::test]
async fn describe_then_set_settings_over_the_socket() {
    let (addr, _mem, settings) = start_server().await;

    let described = round_trip(addr, WyomingEvent::new(types::DESCRIBE_SETTINGS)).await;
    assert_eq!(described.event_type, types::SETTINGS);
    assert_eq!(described.data["llm_backend"], json!("ollama"));
    assert_eq!(described.data["tts_voice"], json!(null));

    // Change the model and pin a Piper voice.
    let set = round_trip(
        addr,
        WyomingEvent::with_data(
            types::SET_SETTINGS,
            json!({ "llm_model": "qwen2.5", "tts_voice": "en_US-amy-medium" }),
        ),
    )
    .await;
    assert_eq!(set.data["ok"], json!(true));
    assert_eq!(set.data["llm_model"], json!("qwen2.5"));
    assert_eq!(set.data["tts_voice"], json!("en_US-amy-medium"));

    // The swap is visible on the server's live settings.
    assert_eq!(settings.view().llm_model.as_deref(), Some("qwen2.5"));
    assert_eq!(
        settings.view().tts_voice.as_deref(),
        Some("en_US-amy-medium")
    );
}

#[tokio::test]
async fn list_models_over_the_socket() {
    let (addr, _mem, _settings) = start_server().await;

    let resp = round_trip(addr, WyomingEvent::new(types::LIST_MODELS)).await;
    assert_eq!(resp.event_type, types::MODELS);
    assert_eq!(resp.data["ok"], json!(true));
    let models = resp.data["models"].as_array().unwrap();
    // The static fallback (no keys in the test) includes both providers.
    assert!(models.iter().any(|m| m["id"] == json!("claude-opus-5")));
    assert!(models.iter().any(|m| m["id"] == json!("gpt-4o-mini")));
}

#[tokio::test]
async fn list_and_delete_memories_over_the_socket() {
    let (addr, mem, _settings) = start_server().await;
    let id = mem
        .add(
            MemoryKind::Fact,
            "the user likes tea",
            MemorySource::Explicit,
        )
        .unwrap();
    mem.add(MemoryKind::Preference, "likes jazz", MemorySource::Inferred)
        .unwrap();

    let listed = round_trip(addr, WyomingEvent::new(types::LIST_MEMORIES)).await;
    assert_eq!(listed.event_type, types::MEMORIES);
    let entries = listed.data["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);

    let deleted = round_trip(
        addr,
        WyomingEvent::with_data(types::DELETE_MEMORY, json!({ "id": id })),
    )
    .await;
    assert_eq!(deleted.event_type, types::MEMORY_RESULT);
    assert_eq!(deleted.data["ok"], json!(true));
    assert_eq!(deleted.data["count"], json!(1));
    assert_eq!(mem.count().unwrap(), 1);

    let cleared = round_trip(addr, WyomingEvent::new(types::CLEAR_MEMORIES)).await;
    assert_eq!(cleared.data["count"], json!(1));
    assert_eq!(mem.count().unwrap(), 0);
}

#[tokio::test]
async fn multiple_control_requests_reuse_one_connection() {
    let (addr, mem, _settings) = start_server().await;
    mem.add(MemoryKind::Fact, "one", MemorySource::Explicit)
        .unwrap();

    // Two requests back-to-back on the same socket (the accept loop handles frames
    // one at a time and keeps the connection open).
    let stream = TcpStream::connect(addr).await.unwrap();
    let (r, w) = stream.into_split();
    let mut reader = BufReader::new(r);
    let mut writer = w;

    write_event(&mut writer, &WyomingEvent::new(types::LIST_MEMORIES))
        .await
        .unwrap();
    let first = read_event(&mut reader).await.unwrap().unwrap();
    assert_eq!(first.data["entries"].as_array().unwrap().len(), 1);

    write_event(&mut writer, &WyomingEvent::new(types::DESCRIBE_SETTINGS))
        .await
        .unwrap();
    let second = read_event(&mut reader).await.unwrap().unwrap();
    assert_eq!(second.event_type, types::SETTINGS);
}

/// Read the next frame within 5 s.
async fn next_frame(reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>) -> WyomingEvent {
    tokio::time::timeout(Duration::from_secs(5), read_event(reader))
        .await
        .expect("frame within 5 s")
        .unwrap()
        .expect("socket open")
}

/// Read one timers-channel update: the timer list, then the alarm list.
async fn next_lists(
    reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
) -> (
    Vec<anamanti_core::wyoming::protocol::SharedTimer>,
    Vec<anamanti_core::wyoming::protocol::SharedAlarm>,
) {
    let timers = next_frame(reader)
        .await
        .shared_timers()
        .expect("timer list");
    let alarms = next_frame(reader)
        .await
        .shared_alarms()
        .expect("alarm list");
    (timers, alarms)
}

/// The timers channel (`role=timers`, plans/TimersPlan.md): the list arrives on
/// connect with `own` set for this display, again on every change, and a dismissal from
/// the display removes the timer.
#[tokio::test]
async fn timers_channel_pushes_the_list_and_takes_dismissals() {
    let (addr, _mem, settings) = start_server().await;
    let timers = settings.timers().clone();
    let now = anamanti_core::timer::now_ms();
    timers.start("dev-b", Some("tea"), 600, now);

    let stream = TcpStream::connect(addr).await.unwrap();
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);
    write_event(&mut w, &WyomingEvent::hello_timers("dev-k", "", "Kitchen"))
        .await
        .unwrap();

    // On connect: the house list, none of it ours yet; the display's name is learned.
    let (list, alarms) = next_lists(&mut reader).await;
    assert_eq!(list.len(), 1);
    assert!(alarms.is_empty());
    assert!(!list[0].own && list[0].label == "tea");
    assert_eq!(timers.display_name("dev-k"), "Kitchen");

    // A new timer for this display is pushed with `own` set.
    let pasta = timers.start("dev-k", Some("pasta"), 300, now);
    let (list, _) = next_lists(&mut reader).await;
    let mine: Vec<_> = list.iter().filter(|t| t.own).collect();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].id, pasta.id);

    // The display's "Cancel timer" button: the Core drops it and pushes the new list.
    write_event(&mut w, &WyomingEvent::timer_dismiss(&[pasta.id]))
        .await
        .unwrap();
    let (list, _) = next_lists(&mut reader).await;
    assert!(list.iter().all(|t| t.id != pasta.id));
    assert_eq!(timers.list().len(), 1);
}

/// Alarms ride the timers channel too (issue #212): the list arrives with `own` set,
/// and a snooze reported by the display is applied (once — a resend changes nothing).
#[tokio::test]
async fn timers_channel_pushes_alarms_and_takes_alarm_actions() {
    use anamanti_core::wyoming::protocol::{AlarmAction, AlarmActionReport, SharedAlarm};
    let (addr, _mem, settings) = start_server().await;
    let timers = settings.timers().clone();
    let now = anamanti_core::timer::now_ms() as i64;
    // A one-off alarm for this minute, set two minutes ago: ringing now.
    let local = chrono::Local::now();
    use chrono::Timelike;
    let alarm = timers
        .add_alarm(
            SharedAlarm::new(0, local.hour() as u8, local.minute() as u8, 0, 0),
            "dev-b",
            now - 120_000,
        )
        .unwrap();

    let stream = TcpStream::connect(addr).await.unwrap();
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);
    write_event(&mut w, &WyomingEvent::hello_timers("dev-b", "", "Bedroom"))
        .await
        .unwrap();
    let (_, alarms) = next_lists(&mut reader).await;
    assert_eq!(alarms.len(), 1);
    assert!(alarms[0].own);
    assert_eq!(alarms[0].id, alarm.id);

    let snooze = AlarmActionReport {
        id: alarm.id,
        action: AlarmAction::Snooze,
        at_ms: now,
        minutes: 5,
    };
    write_event(&mut w, &WyomingEvent::alarm_actions(&[snooze]))
        .await
        .unwrap();
    let (_, alarms) = next_lists(&mut reader).await;
    assert_eq!(alarms[0].snoozed_until_ms, now + 5 * 60_000);
    // Resent after a reconnect: nothing changes, so nothing is pushed.
    write_event(&mut w, &WyomingEvent::alarm_actions(&[snooze]))
        .await
        .unwrap();
    let quiet = tokio::time::timeout(Duration::from_millis(300), read_event(&mut reader)).await;
    assert!(quiet.is_err(), "a resent action changes nothing: {quiet:?}");
}

/// The notify channel no longer carries timers: no timer frame arrives on it, and a
/// dismissal sent there is ignored (timers have their own channel).
#[tokio::test]
async fn notify_channel_carries_no_timers() {
    let (addr, _mem, settings) = start_server().await;
    let timers = settings.timers().clone();
    let t = timers.start("dev-k", None, 600, anamanti_core::timer::now_ms());

    let stream = TcpStream::connect(addr).await.unwrap();
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);
    write_event(&mut w, &WyomingEvent::hello("dev-k", "", "Kitchen"))
        .await
        .unwrap();
    write_event(&mut w, &WyomingEvent::timer_dismiss(&[t.id]))
        .await
        .unwrap();
    // The household quiet time (issue #213) is the only frame a notify channel opens with.
    let first = next_frame(&mut reader).await;
    assert_eq!(first.quiet_time_until(), Some(None));
    let got = tokio::time::timeout(Duration::from_millis(300), read_event(&mut reader)).await;
    assert!(
        got.is_err(),
        "nothing is pushed on the notify channel: {got:?}"
    );
    assert_eq!(timers.list().len(), 1, "the dismissal was ignored");
}

// ---------------------------------------------------------------------------
// Do not disturb (issue #213)
// ---------------------------------------------------------------------------

async fn nothing_within<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R, ms: u64) {
    let got = tokio::time::timeout(Duration::from_millis(ms), read_event(reader)).await;
    assert!(got.is_err(), "expected nothing, got {got:?}");
}

fn note(id: &str, priority: &str) -> anamanti_core::notify::Notification {
    anamanti_core::notify::Notification {
        id: id.into(),
        priority: priority.into(),
        title: format!("Note {id}"),
        body: String::new(),
    }
}

/// The acceptance test: a display in DND shows nothing until DND ends, then one
/// summary; an `alert` shows at once.
#[tokio::test]
async fn dnd_holds_notifications_until_it_ends_but_alerts_get_through() {
    use anamanti_core::wyoming::protocol::{dnd::reason, DndState};
    let (addr, _mem, _settings, services) = start_server_with_services().await;
    let stream = TcpStream::connect(addr).await.unwrap();
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);
    let hello = WyomingEvent::hello("dev-o", "", "Office")
        .with_room_mode("office")
        .with_dnd(&DndState::on(reason::MANUAL, None));
    write_event(&mut w, &hello).await.unwrap();
    assert_eq!(next_frame(&mut reader).await.event_type, types::QUIET_TIME);
    // Wait for the registration to land before pushing.
    for _ in 0..50 {
        if services.notify.connected() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let out = services.notify.notify(&note("1", "info"));
    assert_eq!((out.delivered, out.held), (0, 1));
    nothing_within(&mut reader, 300).await;

    let out = services.notify.notify(&note("2", "alert"));
    assert_eq!(out.delivered, 1);
    let alert = next_frame(&mut reader).await;
    assert_eq!(alert.data["priority"], "alert");

    // DND ends on the display: one summary arrives.
    write_event(&mut w, &WyomingEvent::dnd_update(&DndState::off()))
        .await
        .unwrap();
    let summary = next_frame(&mut reader).await;
    assert_eq!(summary.event_type, types::ANAMANTI_NOTIFY);
    assert_eq!(summary.data["title"], "While you were busy: 1 notification");
    let items = summary.notify_items();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].title, "Note 1");
    // And the next push shows straight away.
    services.notify.notify(&note("3", "info"));
    assert_eq!(next_frame(&mut reader).await.data["title"], "Note 3");
}

/// An alarm's morning briefing speaks unprompted, so it goes through the DND spoken-push
/// gate: a display in do-not-disturb gets a bare `audio-stop` (nothing to play, and no
/// spoken refusal) — the alarm itself has already rung.
#[tokio::test]
async fn the_morning_briefing_is_skipped_on_a_display_in_dnd() {
    use anamanti_core::wyoming::protocol::{dnd::reason, DndState};
    let (addr, _mem, settings) = start_server().await;
    let now = anamanti_core::timer::now_ms() as i64;
    settings.dnd().report(
        "dev-b",
        "Bedroom",
        DndState::on(reason::SLEEP_HOURS, None),
        now,
    );
    let reply = round_trip(addr, WyomingEvent::briefing("dev-b")).await;
    assert_eq!(reply.event_type, types::AUDIO_STOP);
    assert!(reply.payload.is_none());
}

/// The household quiet time reaches every connected display when it changes.
#[tokio::test]
async fn quiet_time_is_pushed_to_every_notify_channel() {
    let (addr, _mem, settings) = start_server().await;
    let mut readers = Vec::new();
    for id in ["dev-a", "dev-b"] {
        let stream = TcpStream::connect(addr).await.unwrap();
        let (r, mut w) = stream.into_split();
        write_event(&mut w, &WyomingEvent::hello(id, "", id))
            .await
            .unwrap();
        let mut reader = BufReader::new(r);
        assert_eq!(next_frame(&mut reader).await.quiet_time_until(), Some(None));
        readers.push((reader, w));
    }
    let until = settings
        .dnd()
        .set_quiet_time(Some(45), anamanti_core::timer::now_ms() as i64);
    for (reader, _w) in readers.iter_mut() {
        assert_eq!(next_frame(reader).await.quiet_time_until(), Some(until));
    }
}

/// The household quiet time holds banners for a display that reports do-not-disturb
/// from the moment it starts (before the display has answered), and ending it on the
/// Core releases the summary even though the display had already said it was free.
#[tokio::test]
async fn quiet_time_holds_at_once_and_its_end_on_the_core_releases_the_summary() {
    use anamanti_core::wyoming::protocol::DndState;
    let (addr, _mem, settings, services) = start_server_with_services().await;
    let stream = TcpStream::connect(addr).await.unwrap();
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);
    let hello = WyomingEvent::hello("dev-q", "", "Nursery").with_dnd(&DndState::off());
    write_event(&mut w, &hello).await.unwrap();
    assert_eq!(next_frame(&mut reader).await.quiet_time_until(), Some(None));
    for _ in 0..50 {
        if services.notify.connected() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let now = anamanti_core::timer::now_ms() as i64;
    let until = settings.dnd().set_quiet_time(Some(30), now);
    // Held at once — the display's own update hasn't come back yet.
    assert_eq!(services.notify.notify(&note("q1", "info")).held, 1);
    assert_eq!(
        next_frame(&mut reader).await.quiet_time_until(),
        Some(until)
    );
    // Ended on the Core: the quiet-time push, then the summary.
    settings.dnd().set_quiet_time(None, now);
    assert_eq!(next_frame(&mut reader).await.quiet_time_until(), Some(None));
    let summary = next_frame(&mut reader).await;
    assert_eq!(summary.notify_items()[0].id, "q1");
    drop(w);
}

/// Held notifications are saved: after a Core restart the display still gets its
/// summary when it reconnects out of DND.
#[tokio::test]
async fn held_notifications_survive_a_core_restart() {
    use anamanti_core::wyoming::protocol::{dnd::reason, DndState};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "anamanti-dnd-it-{}-{nanos}.json",
        std::process::id()
    ));
    {
        let (addr, _mem, settings, services) = start_server_with_services().await;
        settings.dnd().open(&path).unwrap();
        let stream = TcpStream::connect(addr).await.unwrap();
        let (r, mut w) = stream.into_split();
        let mut reader = BufReader::new(r);
        let hello = WyomingEvent::hello("dev-b", "", "Bedroom")
            .with_dnd(&DndState::on(reason::SLEEP_HOURS, None));
        write_event(&mut w, &hello).await.unwrap();
        next_frame(&mut reader).await; // quiet time
        for _ in 0..50 {
            if services.notify.connected() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(services.notify.notify(&note("n1", "reminder")).held, 1);
    }
    // A fresh Core on the same file.
    let (addr, _mem, settings) = start_server().await;
    settings.dnd().open(&path).unwrap();
    let stream = TcpStream::connect(addr).await.unwrap();
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);
    let hello = WyomingEvent::hello("dev-b", "", "Bedroom").with_dnd(&DndState::off());
    write_event(&mut w, &hello).await.unwrap();
    assert_eq!(next_frame(&mut reader).await.event_type, types::QUIET_TIME);
    let summary = next_frame(&mut reader).await;
    assert_eq!(summary.notify_items()[0].id, "n1");
    let _ = std::fs::remove_file(&path);
}
