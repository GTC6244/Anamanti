// The embedded HelixDB engine has deeply nested generic types; computing the
// layout of the async runtime that awaits them needs a higher recursion limit than
// the default 128 (the `db` crate sets the same).
#![recursion_limit = "512"]
//! Ambient Smart Display — Mac Mini assistant orchestrator (Plan.MD Phase 4).
//!
//! Runs the "brain": a Wyoming server the Echo Show discovers over mDNS, wiring
//! downstream Whisper (STT) → a pluggable LLM + persistent SQLite memory → Piper
//! (TTS), and streaming the synthesized reply back to the device.
//!
//! Configuration is loaded from a per-instance JSON file (`anamanti.json` in the
//! working directory by default, overridable with `--config <path>`; see
//! `config.rs`). Only provider API keys/tokens remain environment variables. With
//! the defaults it advertises `_wyoming._tcp` on port 10700 and talks to a local
//! Whisper (10300), Piper (10200), and Ollama (11434).

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::net::TcpListener;

use anamanti_core::app::AppServices;
use anamanti_core::config::{Config, MemoryBackendChoice, SttEngineKind, VadEngineKind};
use anamanti_core::discovery::MdnsAdvertiser;
use anamanti_core::memory::{ChatLog, GraphView, MemoryStore, PromptLog};
use anamanti_core::music::NowPlayingService;
use anamanti_core::notify::NotificationService;
use anamanti_core::orchestrator::{self, Pipeline, TcpConnector};
use anamanti_core::server;
use anamanti_core::weather::WeatherService;
use anamanti_core::webconfig::{self, BootInfo, DebugSources};

/// Worker-thread stack size. The embedded HelixDB engine builds deep async state
/// machines whose stack usage exceeds tokio's 2 MiB default, especially in debug
/// builds; 16 MiB gives comfortable headroom.
const WORKER_STACK_SIZE: usize = 16 * 1024 * 1024;

fn main() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(WORKER_STACK_SIZE)
        .build()
        .context("building tokio runtime")?;
    // Run on a spawned task so all of `run` (including the embedded-HelixDB init)
    // executes on a large-stack worker thread rather than the main thread.
    runtime.block_on(async {
        tokio::spawn(run())
            .await
            .context("orchestrator task panicked")?
    })
}

async fn run() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        // Millisecond timestamps: turn latency is measured in sub-second deltas, so
        // whole-second stamps hide where a turn actually spends its time.
        .format_timestamp_millis()
        .init();

    // Install a process-default rustls CryptoProvider before any TLS client is used.
    // rustls 0.23 is compiled with BOTH the aws-lc-rs and ring providers (pulled in
    // transitively by reqwest and tokio-tungstenite), so it refuses to auto-select a
    // default and `CryptoProvider::get_default()` returns None. tokio-tungstenite's
    // rustls connector — exercised the moment `stt.engine = elevenlabs` dials the
    // Scribe v2 `wss://` endpoint — reads that process default and PANICS when it is
    // unset/ambiguous, aborting the turn (no transcript, no reply, nothing logged).
    // reqwest picks its provider internally, which is why this only surfaced once the
    // ElevenLabs STT engine was selected. Install aws-lc-rs (reqwest's own default) so
    // every TLS client in the process shares one provider. `install_default` errors
    // only if a provider was already installed — harmless, so ignore it.
    if rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .is_err()
    {
        log::debug!("rustls default CryptoProvider was already installed");
    }

    let cli = parse_cli().context("parsing command-line arguments")?;
    let mut config = Config::load(cli.config.as_deref()).context("loading configuration")?;
    // Which file the config came from, for the console's System page: the explicit
    // `--config` path, else the convention `anamanti.json` when present.
    let boot_config_file = cli.config.clone().or_else(|| {
        let p = PathBuf::from("anamanti.json");
        p.exists().then_some(p)
    });
    log::info!(
        "starting orchestrator: name={:?} instance_id={} bind={} stt={} tts={} llm={} db={}",
        config.service_name,
        config.instance_id,
        config.bind_addr,
        config.stt_addr,
        config.tts_addr,
        config.llm_label(),
        config.db_path.display(),
    );

    // Startup model check: when using Ollama, verify the configured model is
    // actually installed. A missing model otherwise fails silently as a per-turn
    // 404 (transcript shows, no reply). Surface it loudly at boot, and fall back
    // to an installed model so the assistant still responds.
    ensure_ollama_model(&mut config).await;

    // Install the per-tool response-cache TTLs process-wide before any provider is built
    // or any turn runs, so weather (and future opted-in tools) cache per their configured
    // TTL (`tool_cache` in the config; weather defaults to 60 min).
    anamanti_core::cache::set_config(config.tool_cache.clone());

    let memory = Arc::new(MemoryStore::open(&config.db_path).context("opening memory store")?);
    log::info!("memory store holds {} entries", memory.count()?);

    // Runtime-swappable settings (Phase 6): the initial backend/voice come from
    // config; the on-device settings screen can change them between turns.
    let settings = config
        .shared_settings()
        .context("initializing LLM backend")?;

    // Household timers (plans/TimersPlan.md): reload the saved list so timers survive a
    // restart; one that came due while the Core was down rings when its display
    // reconnects.
    if let Some(path) = &config.timers_path {
        settings
            .timers()
            .open(path)
            .with_context(|| format!("opening timers file {}", path.display()))?;
        log::info!(
            "timers at {} ({} saved)",
            path.display(),
            settings.timers().list().len()
        );
    }

    // Do not disturb (issue #213): reload the notifications held for displays in
    // do-not-disturb and the household quiet time, so neither is lost on a restart.
    if let Some(path) = &config.dnd_path {
        settings
            .dnd()
            .open(path)
            .with_context(|| format!("opening do-not-disturb file {}", path.display()))?;
        log::info!("do-not-disturb state at {}", path.display());
    }

    // Household languages (plans/BilingualPlan.md): log the live setup and anything it
    // still needs (a missing per-language voice, STT engine setup).
    {
        let snap = settings.snapshot();
        let lang = &snap.language;
        if lang.is_bilingual() {
            let voices: Vec<String> = lang
                .enabled
                .iter()
                .map(|l| {
                    format!(
                        "{l}={}",
                        lang.voice_for(*l, snap.tts_voice.as_deref())
                            .unwrap_or_else(|| "(server default)".to_string())
                    )
                })
                .collect();
            log::info!(
                "bilingual mode: {} (default {}); voices {}",
                lang.enabled
                    .iter()
                    .map(|l| l.code())
                    .collect::<Vec<_>>()
                    .join(" + "),
                lang.default,
                voices.join(", ")
            );
            if config.stt.language.is_some() {
                log::info!(
                    "bilingual mode: stt.language is ignored (the engine detects among the \
                     enabled languages)"
                );
            }
        }
        for w in
            anamanti_core::lang::setup_warnings(lang, snap.tts_voice.as_deref(), snap.stt.engine)
        {
            log::warn!("languages: {w}");
        }
    }

    // Selectable-model catalog for the settings dropdown (device + config page).
    // Live-fetched from the provider APIs (filtered to the last 12 months) with a
    // curated static fallback; shared by both front doors. Credentials are read live
    // from the settings, so keys entered on the config page are used.
    let catalog = Arc::new(config.model_catalog(&settings));

    // Chat log (always on): every completed turn is recorded here, both as the
    // durable source of truth and as the ingestion queue for GraphRAG memory.
    let chatlog = Arc::new(
        ChatLog::open(&config.chatlog_path)
            .with_context(|| format!("opening chat log at {}", config.chatlog_path.display()))?,
    );
    log::info!("chat log at {}", config.chatlog_path.display());

    // Prompt log (always on): the exact assembled LLM prompt per turn, for the
    // orchestrator's debug GUI (`/prompts`). Separate from the chat log, which the
    // GraphRAG ingester consumes.
    let promptlog =
        Arc::new(PromptLog::open(&config.promptlog_path).with_context(|| {
            format!("opening prompt log at {}", config.promptlog_path.display())
        })?);
    log::info!("prompt log at {}", config.promptlog_path.display());

    {
        let v = settings.view();
        log::info!(
            "llm: engine={:?} backend={} web_search={} (change at runtime via the config page)",
            v.engine,
            v.llm_backend,
            v.web_search,
        );
        // Web search only runs on the rig engine; warn if it's on but the engine
        // isn't rig, so the tool would silently never fire.
        if v.web_search && v.engine != anamanti_core::settings::LlmEngine::Rig {
            log::warn!(
                "web_search is on but engine is not rig; the web-search tool only runs on \
                 the rig engine. Set llm.engine=\"rig\" in the config file (or switch it on \
                 the config page)."
            );
        }
    }

    // System-1 fast-decision engine (plans/system1-fast-decisions.md). Default `none`
    // (disabled) reproduces today's behavior; a bad/unimplemented backend fails loudly
    // at boot rather than silently.
    // System-1 fast-decision engine was built inside `shared_settings` (config seed +
    // persisted overlay) and lives in the runtime-swappable settings, so it can be
    // changed live from the config page. Log the selected backend.
    log::info!(
        "system1 decision engine: {}",
        settings.system1_view().backend
    );

    // Forecast provider (Visual Crossing by default, keyless Open-Meteo fallback),
    // built from the live settings so it honors the configured provider + key. Shared
    // by the System-1 weather fast path (wired onto the pipeline below). `None` when
    // weather is disabled. The ambient push rebuilds its own provider each tick from
    // live settings so a config-page provider/key switch retargets it without restart.
    let weather_provider = settings.current_weather_provider();

    // Home Assistant (plans/HomeAssistantPlan.md): the one hub shared by the pipeline's
    // pre-System-1 fast path and the `home_control` tool. Warm its device catalog now so
    // the first spoken command doesn't pay a cold fetch.
    let home_assistant = settings.home_assistant();
    match &home_assistant {
        Some(hub) if hub.is_configured() => {
            log::info!("home assistant: enabled (fast path + home_control tool)");
            hub.prewarm();
        }
        _ => log::info!(
            "home assistant: off until a URL + token are set (config page → Integrations → \
             Home Assistant, or home_assistant.base_url + HOME_ASSISTANT_TOKEN)"
        ),
    }

    // The resolved Anthropic key (env seed overlaid by the settings JSON / config page),
    // captured before `settings` is moved into the pipeline. GraphRAG entity extraction
    // is built outside the LLM factory, so it is seeded from this rather than reading the
    // environment directly — honoring a key stored only in the settings file.
    let graphrag_anthropic_key = settings.current_anthropic_api_key();

    let mut pipeline = Pipeline::with_settings(
        settings,
        memory,
        config.system_prompt.clone(),
        config.turn_timeout,
    )
    .with_chatlog(chatlog.clone())
    .with_promptlog(promptlog.clone())
    .with_follow_up(config.follow_up.clone())
    .with_audio_dump(config.audio_dump_dir.clone())
    .with_weather(weather_provider.clone())
    .with_home_assistant(home_assistant);
    // Home location + household roster are grounded from the runtime settings
    // snapshot each turn (seeded from the config file's home_location at boot, then
    // editable from the config dashboard's Household tab), not fixed onto the pipeline.

    // Read-only handle onto the GraphRAG store for the debug GUI (`/helix`); stays
    // `None` on the SQLite backend or when the graph backend fails to initialize.
    let mut graph_view: Option<Arc<dyn GraphView>> = None;
    // The live-swappable GraphRAG controller (embedding-backend hot-swap from the
    // config page). `None` on the SQLite backend or when GraphRAG init fails.
    let mut graphrag: Option<Arc<anamanti_core::memory::GraphRagController>> = None;

    // Memory retrieval backend: SQLite FTS (default) or embedded HelixDB GraphRAG.
    if config.memory_backend == MemoryBackendChoice::Helix {
        match anamanti_core::memory::GraphRagController::start(
            &config,
            &chatlog,
            graphrag_anthropic_key,
        )
        .await
        {
            Ok(ctrl) => {
                log::info!("memory backend: HelixDB GraphRAG (embedded, in-process)");
                // The orchestrator and the debug GUI hold swappable proxies, so a
                // config-page backend switch retargets them without a restart.
                pipeline = pipeline.with_recall(ctrl.recall());
                graph_view = Some(ctrl.graph_view());
                graphrag = Some(ctrl);
            }
            Err(e) => {
                log::error!("GraphRAG init failed ({e:#}); falling back to SQLite FTS recall");
            }
        }
    } else {
        log::info!("memory backend: SQLite FTS");
    }

    // Per-person speaker identification (opt-in; speaker_id_plan.md). Failure or
    // absence degrades to the shared-household behavior.
    match config.build_speaker_service() {
        Ok(Some(speaker)) => {
            log::info!("speaker identification: enabled (per-person memory + context)");
            pipeline = pipeline.with_speaker(speaker);
        }
        Ok(None) => log::info!("speaker identification: disabled (shared household)"),
        Err(e) => {
            log::error!("speaker ID init failed ({e:#}); continuing with shared household");
        }
    }

    // STT engine (plans/python-to-rust-whisper.md, plans/ElevenLabsSttPlan.md). The live
    // engine is chosen PER TURN from the settings snapshot (`stt.engine`, config-page
    // swappable with no restart), so — like the Silero VAD model — we load the in-process
    // whisper engine at boot whenever it's available (feature compiled + model present),
    // regardless of the seeded engine, so a later swap to whisper-rs works live. Wyoming
    // and ElevenLabs need no boot resource (dialed/connected per turn). The live selection
    // is logged by `build_stt_transcriber` on each turn.
    match config.build_whisper_engine() {
        Ok(Some(engine)) => {
            pipeline = pipeline.with_whisper_engine(engine);
        }
        Ok(None) => {}
        Err(e) => {
            // A present-but-unloadable model is fatal only if whisper-rs is the seeded
            // engine; otherwise warn and continue (wyoming/elevenlabs still work).
            if config.stt.engine == SttEngineKind::WhisperLocal {
                return Err(e).context("loading the seeded in-process whisper STT engine");
            }
            log::warn!("in-process whisper engine failed to load (non-fatal; not the seeded engine): {e:#}");
        }
    }
    log::info!("STT engine (seed): {}", config.stt.engine.as_label());

    // End-of-speech VAD engine (plans/VadSileroPlan.md). The engine is runtime-swappable
    // from the config page / device (energy ⇄ silero), so on a `vad-silero` build we load
    // the Silero model whenever it's available — even when the boot engine is energy — so
    // a later swap works without a restart. `silero` needs the `vad-silero` feature + a
    // model file; loading is fatal only when the *seeded* engine is already silero (a
    // misconfigured production start should fail loud, not silently run energy). The
    // seeded engine already reflects the config seed overlaid by any persisted value.
    let seeded_vad = pipeline.settings().snapshot().vad_engine;
    #[cfg(feature = "vad-silero")]
    {
        let model_path = config.vad.silero.model_path.clone();
        let want_silero = matches!(seeded_vad, VadEngineKind::Silero);
        match anamanti_core::vad::SileroModel::load(&model_path) {
            Ok(model) => {
                log::info!(
                    "Silero VAD model loaded ({}); engine is live-swappable",
                    model_path.display()
                );
                pipeline = pipeline.with_silero(model);
            }
            Err(e) if want_silero => {
                return Err(e)
                    .with_context(|| format!("loading Silero VAD model {}", model_path.display()));
            }
            Err(e) => {
                log::warn!(
                    "Silero VAD model unavailable ({e:#}); energy VAD only — a runtime swap \
                     to silero will fall back until a model exists at {}",
                    model_path.display()
                );
            }
        }
    }
    #[cfg(not(feature = "vad-silero"))]
    if matches!(seeded_vad, VadEngineKind::Silero) {
        anyhow::bail!(
            "vad.engine = silero, but this binary was built without the `vad-silero` \
             feature; rebuild with `--features vad-silero`"
        );
    }
    log::info!("VAD engine (boot): {}", seeded_vad.as_label());

    let connector: Arc<dyn orchestrator::ServiceConnector> = Arc::new(TcpConnector {
        stt_addr: config.stt_addr,
        tts_addr: config.tts_addr,
        tts_addrs: config.tts_addrs.clone(),
    });
    // Bilingual mode: load every language's voice now (one throwaway synthesis each), so
    // the first turn in either language doesn't pay Piper's model load.
    {
        let snap = pipeline.settings().snapshot();
        if snap.language.is_bilingual() {
            let connector = connector.clone();
            let lang = snap.language.clone();
            let global = snap.tts_voice.clone();
            tokio::spawn(async move {
                // The default language last: with a single shared Piper (no `tts_addrs`)
                // it is the voice left loaded.
                let order: Vec<_> = lang
                    .secondary()
                    .chain(std::iter::once(lang.default))
                    .collect();
                for l in order {
                    let voice = lang.voice_for(l, global.as_deref());
                    let t0 = std::time::Instant::now();
                    let warmed = async {
                        let conn = connector.connect_tts_for(Some(l)).await?;
                        let mut tts = anamanti_core::wyoming::tts::TtsSession::begin(
                            conn,
                            "Ok.",
                            voice.as_deref(),
                        )
                        .await?;
                        while tts.next_audio().await?.is_some() {}
                        anyhow::Ok(())
                    };
                    match warmed.await {
                        Ok(()) => log::info!(
                            "languages: {l} voice {} warmed in {}ms",
                            voice.as_deref().unwrap_or("(server default)"),
                            t0.elapsed().as_millis()
                        ),
                        Err(e) => log::warn!("languages: couldn't warm the {l} voice: {e:#}"),
                    }
                }
            });
        }
    }

    // Optional local HTTP config page (no auth; loopback by default). Serves the
    // same runtime-swappable settings the device controls over Wyoming, so you can
    // change the LLM backend/model/voice live from a browser. Best-effort: a bind
    // failure disables the page but never stops the orchestrator.
    // The Music tab's control hub (process supervisor + snapserver/mpv control),
    // shared into the config page. `None` when music is disabled in the config file.
    // House-wide music routing (Snapcast) control plane. Dormant unless music is
    // enabled in the config file; when on, the ducker lowers the music group's volume
    // while the assistant speaks. Best-effort — a missing snapserver never breaks a turn.
    // One instance, shared by the turn pipeline and the hub (manual volume changes).
    let music_ducker = config.build_ducker();
    let music_hub = config.build_hub(music_ducker.clone());

    // Proactive-notification registry (Approach A): shared by the device-facing
    // server (which registers each device's persistent notify channel) and the
    // config page (whose "Notify" tab can push a test notification).
    // Routing honours each display's do-not-disturb through the one DndService the voice
    // tools also reach (via the settings).
    let notify = Arc::new(NotificationService::with_dnd(
        pipeline.settings().dnd().clone(),
    ));

    // Custom wake words: training runs on a background worker; an interrupted job
    // resumes here. A studio that can't open its folder just leaves the feature off.
    let wakeword = config.wakeword_studio_config().and_then(|cfg| {
        let dir = cfg.data_dir.clone();
        match anamanti_core::wakeword::Studio::start(cfg, Some(notify.clone())) {
            Ok(studio) => {
                log::info!("wake-word studio: {}", dir.display());
                Some(studio)
            }
            Err(e) => {
                log::warn!("wake-word studio unavailable: {e:#}");
                None
            }
        }
    });

    // Ambient weather push: the registry of persistent weather channels the device
    // dials, plus a periodic task that fetches current conditions for the household
    // location and fans them out so the icon + temperature beside the idle clock stay
    // fresh. The provider is Visual Crossing by default (keyless Open-Meteo fallback).
    // Dormant (no task) when weather is disabled in the config.
    let weather_svc = Arc::new(WeatherService::new());
    if config.weather.enabled {
        // Each tick reads the live household location + units and builds the provider
        // from the live settings, so a config-page edit of any of them retargets the
        // push without a restart.
        anamanti_core::weather::service::spawn_periodic(
            weather_svc.clone(),
            pipeline.settings().clone(),
            config.weather.refresh_interval(),
        );
        log::info!(
            "weather push: every {}s (provider={})",
            config.weather.refresh_interval().as_secs(),
            config.weather.provider,
        );
    }

    // The household's next calendar event for the displays' clock face, pushed over the
    // same ambient (`role=weather`) channel. Only when a web calendar is configured.
    if let Some(calendar) = pipeline.settings().calendar_source() {
        anamanti_core::weather::service::spawn_agenda_periodic(weather_svc.clone(), calendar);
        log::info!(
            "agenda push: every {}s (next event within {}h)",
            anamanti_core::weather::service::AGENDA_INTERVAL.as_secs(),
            anamanti_core::weather::service::AGENDA_HORIZON.num_hours(),
        );
    }

    // Ambient music now-playing push: the registry of persistent `role="music"` channels
    // the device dials, plus a periodic task that reads the current Spotify playback
    // (track + up-next queue) from the live settings and fans it out so the display's
    // music screen stays fresh without a voice turn. The poll no-ops while Spotify isn't
    // linked, so a later config-page relink activates it with no restart. Dormant (no
    // task) when music is disabled in the config. When the internet-radio player is on
    // (plans/RadioPlan.md) the push reports the playing station instead.
    let radio = pipeline.settings().radio_player();
    // Each display's push carries its own music widget style, from the per-Core session
    // the voice tools also record play requests in (plans/MusicDisplayStylePlan.md).
    let music_svc = Arc::new(
        NowPlayingService::with_radio(radio.clone())
            .with_librespot(pipeline.settings().librespot_account())
            .with_display(pipeline.settings().music_display_router()),
    );
    if config.music.enabled {
        anamanti_core::music::nowplaying_service::spawn_periodic(
            music_svc.clone(),
            pipeline.settings().clone(),
            config.music.nowplaying_refresh(),
        );
        log::info!(
            "music now-playing push: every {}s",
            config.music.nowplaying_refresh().as_secs(),
        );
    }
    let ducker = music_ducker.map(|d| d as Arc<dyn anamanti_core::server::Ducker>);

    // Slideshow photo content filter (issue #237): starts a dedicated scoring worker
    // thread with the vision model + prompt embeddings when enabled + configured. A
    // load error is fatal at boot (fail-loud, like the Silero VAD); disabled /
    // unconfigured / a non-`photo-filter` build ⇒ `None` (the slideshow is unfiltered).
    let photo_filter = anamanti_core::photo_filter::PhotoFilter::try_start(
        &pipeline.settings().photo_filter(),
    )
    .context("starting the slideshow photo content filter")?;

    // Every shared service handle, built once: the device server, its control protocol
    // and the config page all share this one `Arc`.
    let services = Arc::new(
        AppServices::new(pipeline, connector, catalog)
            .with_voices_dir(config.tts_voices_dir.clone())
            .with_notify(notify)
            .with_wakeword(wakeword)
            .with_photo_filter(photo_filter)
            .with_weather(weather_svc)
            .with_now_playing(music_svc)
            .with_graphrag(graphrag)
            .with_ducker(ducker)
            .with_music(music_hub.clone())
            .with_debug(DebugSources {
                chatlog_path: config.chatlog_path.clone(),
                promptlog_path: config.promptlog_path.clone(),
                db_path: config.db_path.clone(),
                helix_path: config.helix_path.clone(),
                memory_backend: match config.memory_backend {
                    MemoryBackendChoice::Helix => "helix",
                    MemoryBackendChoice::Sqlite => "sqlite",
                }
                .to_string(),
                graph: graph_view,
                boot: BootInfo::from_config(&config, boot_config_file.as_deref()),
            }),
    );

    if let Some(config_addr) = config.config_addr {
        match TcpListener::bind(config_addr).await {
            Ok(listener) => {
                let local = listener.local_addr().unwrap_or(config_addr);
                log::info!(
                    "config + debug pages on http://{local}/ \
                     (chat log, prompts, SQLite, HelixDB — no auth, keep it on a trusted network)"
                );
                let services = services.clone();
                tokio::spawn(async move {
                    if let Err(e) = webconfig::serve(listener, services).await {
                        log::error!("config page stopped: {e:#}");
                    }
                });
            }
            Err(e) => log::warn!("config page disabled: could not bind {config_addr}: {e:#}"),
        }
    }

    // The Companion API (the phone app's read-only LAN listener). Its port goes into
    // the mDNS TXT record, so bind it before advertising.
    if let Some(companion_addr) = config.companion_addr {
        match TcpListener::bind(companion_addr).await {
            Ok(listener) => {
                let local = listener.local_addr().unwrap_or(companion_addr);
                anamanti_core::discovery::set_companion_port(local.port());
                log::info!(
                    "companion API on http://{local}/ (read-only: {} — LAN, no auth)",
                    webconfig::COMPANION_ROUTES.join(", ")
                );
                let services = services.clone();
                tokio::spawn(async move {
                    if let Err(e) = webconfig::serve_companion(listener, services).await {
                        log::error!("companion API stopped: {e:#}");
                    }
                });
            }
            Err(e) => {
                log::warn!("companion API disabled: could not bind {companion_addr}: {e:#}")
            }
        }
    }

    let listener = TcpListener::bind(config.bind_addr)
        .await
        .with_context(|| format!("binding device-facing server to {}", config.bind_addr))?;
    let local = listener.local_addr()?;

    // Advertise over mDNS so the Echo Show discovers us without a hardcoded IP.
    // Held for the process lifetime; unregisters on drop.
    let _mdns = MdnsAdvertiser::advertise(&config.service_name, &config.instance_id, local.port())
        .context("advertising Wyoming service over mDNS")?;

    if config.music.enabled {
        log::info!(
            "music routing on: snapserver={} duck_on_speech={} duck_to={}% group={:?}",
            config.music.snapserver_addr,
            config.music.duck_on_speech,
            config.music.duck_percent,
            config.music.group,
        );
        if let Some(p) = &config.music.mpv_ipc {
            log::info!("music web-URL player mpv IPC at {}", p.display());
        }
    }

    // Auto-start the managed music processes (snapserver/librespot/mpv) as part of
    // the orchestrator lifecycle, when enabled. The Music tab's buttons still work.
    if let Some(hub) = &music_hub {
        if config.music.autostart {
            log::info!("music: auto-starting managed music processes");
            hub.start_all().await;
        }
    }
    // Nothing is on the radio at boot (mpv starts idle), so make sure the speakers are
    // on the Spotify stream — a previous run may have left them on `Web`. Best-effort,
    // after a short delay so an autostarted snapserver is listening; a station started
    // in the meantime is left alone.
    if let Some(radio) = radio {
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            radio.reset_routing().await;
        });
    }

    log::info!("orchestrator ready on {local}; waiting for the device");

    let outcome = tokio::select! {
        res = server::serve(listener, services) => {
            res.context("device-facing server stopped")
        }
        _ = tokio::signal::ctrl_c() => {
            log::info!("shutdown signal received; stopping");
            Ok(())
        }
    };

    // On shutdown, stop the processes this orchestrator started (externally-started
    // ones are untracked and left alone).
    if let Some(hub) = &music_hub {
        log::info!("music: stopping managed processes");
        hub.stop_all().await;
    }

    outcome?;
    Ok(())
}

/// Parsed command-line arguments. The only flag is `--config <path>` (or
/// `--config=<path>`), which points at the per-instance JSON config file and
/// overrides the convention `anamanti.json`. Reading argv is not an env-var read, so
/// this is compatible with the JSON-only configuration model.
struct CliArgs {
    config: Option<PathBuf>,
}

/// Hand-rolled argv parser (no `clap` dependency for a single flag).
fn parse_cli() -> Result<CliArgs> {
    let mut config = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if let Some(val) = arg.strip_prefix("--config=") {
            config = Some(PathBuf::from(val));
        } else if arg == "--config" {
            let val = args
                .next()
                .context("--config requires a path argument (e.g. --config ./anamanti.json)")?;
            config = Some(PathBuf::from(val));
        } else if arg == "--help" || arg == "-h" {
            println!("Usage: anamanti-core [--config <path>]");
            std::process::exit(0);
        } else {
            anyhow::bail!("unknown argument `{arg}` (supported: --config <path>)");
        }
    }
    Ok(CliArgs { config })
}

/// Startup model check for the Ollama backend: verify the configured model is
/// installed; if not, fall back to an installed one (with a loud warning) so a
/// misconfigured/absent model fails visibly at boot instead of as a silent
/// per-turn 404. No-op for non-Ollama backends or if Ollama is unreachable.
async fn ensure_ollama_model(config: &mut Config) {
    use anamanti_core::config::LlmChoice;
    use anamanti_core::llm::ollama::{self, ModelCheck};

    let LlmChoice::Ollama { url, model } = &config.llm else {
        return;
    };
    let (url, model) = (url.clone(), model.clone());
    match ollama::available_models(&url).await {
        Ok(models) => match ollama::resolve_model(&model, &models) {
            ModelCheck::Available => log::info!("ollama model '{model}' is installed"),
            ModelCheck::FallBack(fallback) => {
                log::warn!(
                    "ollama model '{model}' is not installed at {url}; falling back to '{fallback}'. \
                     Installed: {models:?}. Set llm.ollama.model in the config file or run \
                     `ollama pull {model}`."
                );
                config.llm = LlmChoice::Ollama {
                    url,
                    model: fallback,
                };
            }
            ModelCheck::NonePulled => log::error!(
                "no models are installed in ollama at {url}; LLM turns will fail until you \
                 `ollama pull {model}` (or start Ollama)."
            ),
        },
        Err(e) => log::warn!(
            "could not query ollama models at {url} ({e:#}); proceeding with '{model}' \
             (turns will fail if it isn't installed)"
        ),
    }
}
