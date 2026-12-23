# Project Blueprint: Anamanti

**Targets:** Echo Show 8 (LineageOS) + M4 Mac Mini

> **Status:** Planning / pre-implementation. Scope confirmed as a **full voice
> assistant** (STT → LLM → TTS) with local wake-word detection on-device.

---

## 0. Confirmed Decisions (2026-09-15)

These answers override any earlier ambiguity in this document:

| Question | Decision |
| --- | --- |
| **Scope** | **Full voice assistant** — wake word → stream audio → STT → LLM → TTS → spoken reply + on-screen text |
| **Service discovery** | **mDNS / Zeroconf** — the Echo Show auto-discovers the Mac Mini's Wyoming service on the LAN |
| **Wake word** | **openWakeWord `.onnx`** model executed on-device via `tract-onnx`. Custom training allowed as of 2026-11-29: households create their own wake word on a display and the Core trains it (`WakeWordTrainingPlan.md`) |
| **LLM runtime** | **Pluggable** — abstracted behind an interface; local (Ollama / llama.cpp) or cloud (Claude / OpenAI) are swappable |
| **TTS** | **Piper** via the Wyoming TTS protocol (local, Wyoming-native) |
| **Playback** | **Rust (cpal / oboe)** plays the returned TTS audio frames — symmetric with capture |
| **Barge-in** | **Full-duplex** — wake word stays active during playback so the user can interrupt at any time |
| **Echo cancellation** | **Deferred for v1** — ship full-duplex without robust AEC; accept some self-triggering and revisit (see §4) |
| **End-of-speech (VAD)** | **Anamanti Core-side, pluggable VAD engine** — neither STT engine does streaming VAD, so the Mac detects end-of-speech and finalizes the transcriber; the device streams until told to stop (device runs no VAD). **Neural Silero is the committed default (flipped 2026-09-30; `vad-silero` feature on by default, requires the v4 model on disk); energy/RMS is the opt-in fallback** — see the *"End-of-speech VAD — pluggable engine + Silero"* row and [`VadSileroPlan.md`](./VadSileroPlan.md) |
| **Conversation memory** | **Persistent**, stored **on the Mac Mini** in **SQLite** (structured facts + preferences across sessions) |
| **Memory policy** | **Explicit + inferred** — remember on request *and* auto-extract facts/prefs from conversation |
| **Memory UX** | Manage via **settings list (view/delete)** + **voice** ("remember…", "forget that") |
| **Resilience** | **Auto-reconnect** with backoff via mDNS + a subtle **disconnected** status; slideshow keeps running |
| **Idle screen** | **Photo slideshow** — two selectable backends: **Google Photos** (Ambient API; ideal, but **partner-program gated**) and **Google Drive** folder (interim, works now); plus local gradients |
| **Photo auth** | **Ambient API:** on-device device-code + QR (`photosambient.mediaitems`) — blocked by Partner Program (`createDevice` 403); TV client baked into the APK. **Drive:** `drive.readonly` consent runs **in the Anamanti Core** (Desktop client, config-page Photos tab) → device pulls the token over Wyoming (`anamanti-get-drive-token`). APK is credential-free for Drive; Mac holds the Drive client (`ANAMANTI_GOOGLE_DRIVE_CLIENT_ID/SECRET`) |
| **Photo content filter (2026-12-21, issue #237)** | Optional Drive-slideshow filter that hides receipts, documents, screenshots/labels and blurry photos while keeping landscapes/people/pets/cities/events. Runs **on the Core**, not the device (the device Rust has no `ort`/`image`): device sends photo bytes up (`anamanti-score-photo`), Core answers a keep/reject verdict (`anamanti-photo-score`). Three stages: Laplacian-variance blur gate → CLIP preprocess → MobileCLIP2-S0 vision encoder scored vs precomputed positive/negative prompt embeddings (softmax). Dedicated `nice +10` worker thread owns the ONNX session. **Fails open** everywhere (Core unreachable / decode or inference error ⇒ show unfiltered). Config under `drive.filter` (Integrations → Drive), device toggle `AppSettings.filterPhotos`; rejects cached + persisted per `file_id`. Model + embeddings never committed (`scripts/fetch-mobileclip-model.sh` + `scripts/gen-photo-prompts.py`) |
| **AEC** | **Ship full-duplex**; raise wake-word confidence **threshold during playback** to suppress self-triggers; real AEC only if still bad |
| **Settings screen** | User-configurable: **LLM backend**, **TTS voice**, **wake word**, **photo source** |
| **Camera proximity (2026-09-21)** | Front camera doubles as a **proximity sensor**: a cheap **frame-motion** detector in **Rust** (no ML, no face recognition) brightens the idle screen on approach and dims it after a quiet spell. Sensing lives in Rust (`camera/presence.rs` + Kotlin `CameraBridge` capture shim, twin of `MicBridge`); **brightness actuation stays in Flutter/Android** (`ScreenBrightnessController` → `MainActivity` `MethodChannel`). Degrades silently if the camera is unavailable (permission denied / **privacy shutter** closed / no camera) — the screen just stays bright. `CAMERA` is granted out-of-band (`pm grant`), like `RECORD_AUDIO` |
| **Night dimming — camera as lux sensor (2026-10-20)** | When the room's lights go off, the backlight drops to **night levels** (awake 0.15 / away 0.02). The Echo Show exposes no ambient-light sensor to apps, so the **existing proximity camera frames** are reused: Kotlin `CameraBridge` adds each frame's AE **exposure time / ISO / aperture** (`CaptureResult`) to the JNI push — mean luma alone can't measure light because auto-exposure normalizes it — and the pure, unit-tested Rust `camera/ambient.rs` estimates lux from the exposure equation, smooths it, and decides dark/lit with **3× hysteresis + dwell** (10 s dark, 2 s lit) so the screen's own glow can't flap it. Falls back to frame brightness if the HAL reports no exposure metadata. New `AmbientLight` event (`dark`, `lux` — FRB `#[frb(default)]` fields, so existing Dart call sites are unchanged). Settings → Display: **Dim at night** (live, default on) + **Lights off means** Pitch dark 3 / Dark 8 / Dim 20 lux (engine restart) with a live lux readout. No new permission, no second camera path. |
| **Covered camera setting (2026-10-20)** | A covered lens (privacy shutter / tape) reads exactly like a pitch-dark, empty room, which with night dimming made the screen dim all day. Rust now flags **`covered`** separately (near-black + near-uniform frames, 10 s / 2 s debounce) and the user chooses what it means — Settings → Display → **Night** → *When the camera is covered*: **Clock mode** (default, the existing behavior: dim away clock) or **Day & night times** (awake at normal brightness by day, dim clock during configurable **night hours**, default 21:00–07:00). Day/night is a **device-local time window**, not sunrise/sunset: the default Visual Crossing weather provider's `is_day` is unreliable (icons without a day/night suffix count as day), and real sun times would need a Core + wire change. Live (no engine restart). |
| **Tool calling / actions** | **rig-core is the default engine** (tool-calling loop); info tools run on the Mac, device actions (timers/alarms) emit `anamanti-*` frames and execute **on-device**. Weather is grounded by a configured **home location** (`ANAMANTI_HOME_LOCATION`). Calendar/reminders designed but deferred. **Spotify** playback is a further tool of this kind — see [`MusicPlan.md`](./MusicPlan.md) (control plane on the Anamanti Core; audio via librespot + Snapcast, not the TTS pipeline). |
| **Canonical household info (2026-09-22)** | Each Anamanti Core holds a persisted **`Household`** record (`settings::Household`) — the home **location + units** and a **roster of people** (name, emails, phones, relationship) — as canonical context for tools + the prompt. Location/units **seed from `ANAMANTI_HOME_LOCATION`/`ANAMANTI_WEATHER_UNITS` at first boot**, then are editable (with the people) from the config page **Household tab** (`/household`, `webconfig.rs`); a persisted value wins over env at the next boot. Stored 0600 (PII) in `anamanti_settings.json` alongside Drive. The prompt reads location + roster from the **per-turn settings snapshot** (`orchestrator::location_line` + `household_line`), so edits apply with no restart. The **directions tool's default origin** reads a shared live handle (`directions::LiveHomeLocation` on `LlmFactory`) that `apply_household` updates, so a location edit re-homes routing with no backend rebuild. An **identified speaker** whose name matches a roster member is reconciled to it (`Household::member_matching`): the identity line then uses the canonical name + relationship. Not yet: the roster isn't surfaced to the device (config-page only). |
| **Shopping list / Cadora integration (2026-09-22)** | The assistant can **add to the household's shared shopping list** via the `shopping_list_add` rig tool. The list lives in **Cadora** — the shared backend behind the family apps (NextHaul et al.), which already ships a headless **voice API** ("one brain, thin front-ends"). The Anamanti Core is a **fourth voice front-end**: it never touches Supabase/RLS directly (Cadora owns member attribution, list creation, dedupe, and the spoken confirmation); it only calls `POST /voice/command` with the canonical `{action:"add_shopping_item",item,quantity}` body over a `vl_…` **voice-link token** (LLM parses intent, so Cadora's NLU is skipped). **Linking**: mint a **6-digit code** in **NextHaul → Settings → Voice & Integrations** (`POST /voice/links/pair`); enter it once on the config page (Household tab), which redeems it (`POST /voice/links/redeem`) for a durable token stored 0600 in `anamanti_settings.json` — the Anamanti Core is the "speaker" that redeems. (A pasted `vl_…` token is also accepted.) Client seam `anamanti-core/src/cadora/` (`GroceryController` trait, mirroring `SpotifyController`); config seed `cadora{base_url,link_token}` (base_url default `https://api.getcadora.com/cadora` since 2026-10-20; was the now-retired `https://cadora-server.fly.dev`). Tool advertised only when linked; relinks/withdraws live like `spotify_control`. **v1 exposes add-only** (Cadora's other voice action, `agenda_today`, is deliberately not exposed — it would collide with this assistant's own `calendar_lookup`). |
| **Cadora / NextHaul saved recipes + signed-in link (2026-10-27)** | The voice-link token (`vl_…`) only authorizes `/cadora/voice/command`; every other route on the shared API wants a 15-minute **user** JWT. So the Core holds its **own identity-api user**: Integrations → Cadora / NextHaul takes each app's 6-digit **family invite code** (the app's Settings → "Invite with a code"), signs in anonymously once and joins that household as a member named **"Anamanti"** (`/identity/households/join`; adult role). Linking Cadora also mints the Core's own voice link (`POST /cadora/voice/links`), so `calendar_add` needs no second code; the old voice pairing code / pasted `vl_…` token stay under *Advanced* (calendar + Cadora list only). Either or both apps may be linked. One `HouseholdApps` hub per process (refresh tokens are single-use) persists each rotation to the 0600 settings file without an LLM rebuild. New **`saved_recipes`** tool (`search` / `show` / `ingredients` / `add_ingredients_to_list`) reads recipes from each app's sync pull (+ Cadora community/global discovery) and fills the existing recipe screen; when both web and saved recipes exist the model checks saved recipes first. `shopping_list_add` writes to the **NextHaul** list (sync push, oldest list, duplicate → quantity bump) when NextHaul is linked, else Cadora (voice API); `cadora.shopping_app` = `auto`/`nexthaul`/`cadora`. No Cadora/NextHaul server change was needed. |
| **Cadora on Cloudflare API + calendar add (2026-10-20)** | Cadora moved off Fly to Workers at `https://api.getcadora.com` (routes under `/cadora/*`); clients reach data only through the API. The Core stays a voice-link API client: phase 1 retargets `cadora.base_url` to `https://api.getcadora.com/cadora` (a stale Fly URL self-heals). **Phase 2 adds `calendar_add`** over Cadora's `add_event` voice action (Cadora #231) on the same `vl_…` token — the Core does not sign in as a household member to use the app sync API. Times are resolved on the Core (`date` + 24-h `start_time`/`end_time` → RFC 3339 with the Core's local offset; bare date = all-day). One-off events only. The seam is `CadoraController` (`AddItem` | `AddEvent`). Details: TODO.md §7. |
| **mDNS advertiser → OS mDNSResponder (2026-09-30)** | The Core advertises `_wyoming._tcp` through Apple's **system `mDNSResponder`** via `DNSServiceRegister` (`astro-dnssd`) on macOS, instead of running a second in-process pure-Rust responder (`mdns-sd`). **Why:** the pure-Rust responder produced a recurring, ~daily "mDNS breaks, only a Core restart fixes it" failure — it pinned a single routable IPv4 and had to re-register on `IpAdd`/`IpDel` events within `mdns-sd`'s ~30 s interface poll, and it could not reliably rejoin multicast groups after the Mac slept, so an overnight sleep/wake (the Core runs detached, no `caffeinate`/launchd yet — see §4) left a zombie record answering nothing. `mDNSResponder` owns address refresh, multicast rejoin, sleep/wake recovery, and collision auto-rename itself. **Protocol unchanged** (same `_wyoming._tcp` + TXT `role=core`/`name`/`instance_id`), so the device browser is untouched — this swaps the implementation, not the locked mDNS/Zeroconf decision or the no-hardcoded-IP rule. **Companion fix:** since `mDNSResponder` advertises *all* host addresses (no single-IPv4 pin), the device now selects a reachable address (`choose_address`: skip loopback/unspecified/link-local, prefer IPv4 over global IPv6) rather than an arbitrary set member. Off macOS (dev/CI) the crate keeps the `mdns-sd` pinned-IPv4 advertiser. `anamanti-core/src/discovery.rs` + `anamanti-display/rust/src/wyoming/discovery.rs`. **Residual:** an `mDNSResponder` restart drops the registration until the Core restarts (rare); launchd + no-sleep for the Core is still open (§4). |
| **Proactive notifications (2026-09-23)** | The Anamanti Core can push notifications to the display **unprompted** (no voice turn) via **Approach A: a persistent, device-dialed Wyoming channel** — the device opens a second long-lived socket to the pinned Anamanti Core (`anamanti-hello` `role=notify`), reconnects with backoff, and receives `anamanti-notify` frames the Mac pushes down it. Chosen over a reverse connection / device listener (keeps the device the dialer; reuses the mDNS + `instance_id` pin and the existing accept loop; no new trust direction) and over a doorbell/long-poll (idle-socket savings are free on a mains-powered display). **Shipped visual-only first**: Rust owns the socket + reconnect (`rust/src/wyoming/notify.rs`, `start_notify_channel`), Flutter shows a dismissible banner (`NotificationController` + `NotificationBanner`); no spoken output, no voice-state-machine interaction. Anamanti Core side: `NotificationService` registry + config-page **Notify** tab test button (`POST /notifications/test`). Deferred: spoken notifications + barge-in, acks/store-and-forward/TTL, per-device targeting, quiet hours, paired/TLS channel. **Device identity (2026-09-30):** each display now announces a **stable, globally-unique `device_id` derived from its Wi-Fi MAC** (`anamanti-<12 hex>`, minted once by `api::engine::device_hardware_id`, persisted; random-id fallback) plus a **human-friendly `name`** set on the Settings screen — both carried in the `anamanti-hello` frame (`data.device_id` + `data.name`). The Core keys each connection by id+name and renders a **"Connected devices" list** on the config-page Notify tab (`/notifications/status.json` → `devices[]`). This unblocks future **per-device targeting** (push fan-out is still to all for now). |
| **STT engine — in-process option (2026-09-25)** | STT sits behind a `Transcriber` seam (`anamanti-core/src/stt/`) with **two interchangeable engines**, chosen by the `stt.engine` config key: **`wyoming`** (default) dials the external `wyoming-faster-whisper` Python server (`stt_addr`); **`whisper-rs`** runs **whisper.cpp in-process** (`stt-whisper-local` feature; `stt-whisper-metal`/`-coreml` for accel), loading a ggml `base`/`small` model and decoding in a `spawn_blocking` task. Same Whisper-class transcript; the Core's energy VAD still decides end-of-speech either way. Motivation is **deploy simplification** (drop the Python STT process/port/venv), *not* speed — the model math is C++ in both. Stages 1–4 landed + verified (incl. a live decode + Metal on an M1 Max dev box); **the committed default stays `wyoming`** — flipping it is **gated on M4 Mac Mini validation** (would otherwise break a default build's boot). Full plan + cutover checklist: [`python-to-rust-whisper.md`](./python-to-rust-whisper.md). |
| **STT engine — ElevenLabs realtime (2026-10-09)** | A **third** STT engine behind the same `Transcriber`/`SttEngine` seam: **ElevenLabs Scribe v2 Realtime** over WebSocket (`wss://api.elevenlabs.io/v1/speech-to-text/realtime`), selected by `stt.engine="elevenlabs"`. **Always compiled** (pure-Rust network client, no feature flag — like the cloud LLM backends), needs the `ELEVENLABS_API_KEY` secret + network. **Runtime hot-swappable** from the config-page **Speech** tab (`/stt`): engine (`wyoming`/`whisper-rs`/`elevenlabs`) + a masked ElevenLabs key, applied live (next turn, no restart) — like the LLM/VAD/weather controls. The live selection + key live in `RuntimeSettings.stt` (seeded from `stt.*` + `ELEVENLABS_API_KEY`, persisted to `settings_path`); the per-turn `Pipeline::build_stt_transcriber(&runtime)` picks the engine from the snapshot (mirrors `build_speech_gate`), and the in-process whisper model is preloaded at boot regardless of selection (mirrors the Silero preload) so a swap to `whisper-rs` is instant. An unavailable selection (whisper-rs with no model, elevenlabs with no key) warns and falls back to Wyoming. **Final-only** transcripts (consume `committed_transcript`, discard partials ⇒ no `orchestrator.rs` pump-loop/display changes), and the Core's VAD remains the segmenter (`commit_strategy=manual`, driven by the existing `audio-stop`/`finish()` path — ElevenLabs' own VAD/turn-prediction unused, so the locked VAD decision is untouched). First STT engine that requires the internet (both others are LAN/in-process) — keep a local engine as the fallback choice. Committed default stays `wyoming`. Full plan: [`ElevenLabsSttPlan.md`](./ElevenLabsSttPlan.md). |
| **Weather tool + display (2026-09-25)** | Asking about the weather brings up a **full-screen forecast** on the device — today's conditions with **big (Material-icon) imagery** + a **7-day row** along the bottom — and the idle/home screen always shows a **small weather icon + current temperature beside the clock**. Three pieces along the locked boundary (recipe mode as the template): (1) a `weather_lookup` / `close_weather` **rig tool** (`llm/rig.rs`) over a `WeatherProvider` trait (`anamanti-core/src/weather/`) with two backends (injected, offline fixture tests): **Visual Crossing** (default, `weather.provider="visualcrossing"`; Timeline API in one keyed request, `VISUALCROSSING_API_KEY` secret, VC-icon→WMO mapping) and the **keyless Open-Meteo** current+7-day forecast + geocoding API (the fallback when the key is absent); units from the household `weather_units`, place defaults to `home_location`. The provider label + Visual Crossing key are **runtime-settable on the config-page Tools tab** (persisted; `apply_weather_tool` rebuilds `weather_lookup` + retargets the ambient push live, mirroring the Mapbox token flow). (2) a new **`anamanti-weather`** frame (byte-identical in both `protocol.rs`; `action` = `show`/`current`/`dismiss`) carrying the structured `WeatherReport`. The voice-triggered **full screen** rides the per-turn socket via `DeviceAction::{ShowWeather,DismissWeather}` → `drain_device_actions` → `TurnUpdate::Weather` → FRB `WakeWordEvent::{show,dismiss}_weather`. The **always-on ambient indicator** is refreshed by a Core **`WeatherService`** that fetches every `weather.refresh_interval_secs` (default 30 min) and broadcasts `current` frames down a **persistent `role=weather` channel** (twin of the notify channel: `rust/src/wyoming/weather.rs` + `start_weather_channel` → `WeatherPush` FRB stream). (3) Flutter: `WeatherView` (today panel + 7-day row) as an `AmbientScreen` layer keyed off `AssistantState.weatherActive` that **auto-dismisses after 60 s** (`AssistantController._weatherAutoClose`; resets on a new forecast, cancelled by an early voice/touch dismiss, leaves the ambient chip up), and the `_AmbientClock` chip (icon + **temperature with units**, e.g. `18°C`) driven by `AssistantState.weatherCurrent`; WMO→icon map in `weather_icons.dart` (bundled Material icons, no raster assets). Config: `weather{enabled,provider,refresh_interval_secs}` + the `VISUALCROSSING_API_KEY` secret. Full design: [`WeatherPlan.md`](./WeatherPlan.md). **Pending on-device QA.** |
| **Places tool + display (2026-09-27)** | Asking about a place — a business, shop, restaurant, cafe, landmark — brings up a **full-screen place card** on the device (name, a hero photo, address, opening hours with an **open-now** chip, rating + review count, phone, website, category, price level). Mirrors the weather triad. (1) a `places_lookup` / `close_places` **rig tool** (`llm/rig.rs`) over a `PlacesProvider` trait (`anamanti-core/src/places/`) backed by the **Google Places API (New)** — a **Text Search** (`places:searchText`) then **Place Details**, biased toward `home_location`; the `GOOGLE_PLACES_API_KEY` secret is sent as the `X-Goog-Api-Key` **header** with a field mask; **no keyless fallback** (mirrors `directions::from_token`: no key ⇒ tool not advertised). The key is **runtime-settable on the config-page Tools tab** (`apply_places_tool` rebuilds the tool live). **Disambiguation**: a single match shows the card; multiple comparable candidates return a spoken candidate list (no card) so the model asks which one and re-calls with the chosen `place_id`. The hero photo is resolved to a **keyless `photoUri`** (`skipHttpRedirect=true`), so the device fetches it directly (like the recipe image) and the APK stays credential-free. (2) a new **`anamanti-place`** frame (byte-identical in both `protocol.rs`; `action` = `show`/`dismiss`) carrying the structured `PlaceReport`, over the per-turn socket via `DeviceAction::{ShowPlace,DismissPlace}` → `drain_device_actions` → `TurnUpdate::Place` → FRB `WakeWordEvent::{show,dismiss}_place`. No ambient push. (3) Flutter: `PlaceView` (photo + details) as an `AmbientScreen` layer keyed off `AssistantState.placeActive`; `place_data.dart` parses the report; `set_place_context` stamps `{kind:"place"}` on `audio-start` so a follow-up ("is it open Sunday?" / "close it") routes in context. Plus a **route-only System-1 `place` intent** (classified, then deferred to System-2 which owns the free-form slot; `system1-fast-decisions.md` §15.2). Config: `places{enabled,provider}` + the `GOOGLE_PLACES_API_KEY` secret. Full design: [`PlacesPlan.md`](./PlacesPlan.md). **Pending on-device QA.** |
| **Doc intent** | Onboarding + AI codegen — docs guide AI agents and humans to build from scratch |
| **Music routing / Snapcast (2026-09-22)** | House-wide music originates on the **Mac Anamanti Core host**, not the Echo Show (offloads the ~1 GB device; **no on-device system-audio capture, no second device audio path**), and reaches synchronized speakers via **Snapcast** (~1 s buffered latency accepted). Two Mac-hosted **external** sources — **librespot** (Spotify Connect, the shared "Home Speakers" device) and a **web-URL/stream player** (mpv/ffmpeg) — each write raw PCM to a **snapfifo**; **snapserver runs on the Mac** and reads the fifos. **PCM never enters `anamanti_core`** — the Anamanti Core only issues control (Web API, mpv IPC, and snapserver **JSON-RPC** for ducking on THINKING/SPEAKING + stream-select). Snapclients: the **Linux main speaker**, other rooms, **and the Echo Show(s)** — the device client is the **prebuilt `snapclient` binary bundled in the existing app but run as a *separate OS process*** (Kotlin foreground service; **not** in the Rust engine, **not** a separate APK), so the app's single locked cpal path (capture + TTS) is untouched. Per-device toggle `ANAMANTI_MUSIC_INCLUDE_DEVICE` (default **off**): the device playing continuous music with **no AEC** worsens wake-word self-triggering, so enable only where needed and hold the raised wake-word threshold while it's in the active group. Full design: [`snapcast_routing_plan.md`](./snapcast_routing_plan.md) (the "Snapcast routing" transport layer) + [`MusicPlan.md`](./MusicPlan.md) (Spotify source + `spotify_control` control plane). |
| **Multi-device / multi-Anamanti Core (2026-09-22)** | (1) **Many displays → one Anamanti Core**: already correct — the accept loop handles each connection independently and replies on that socket; memory + settings are one shared **household** pool (speaker ID scopes per person, not per device). (2) **Many Anamanti Cores → device picks one**: Anamanti Cores advertise TXT `role`/`name`/`instance_id`; the device filters by `role=core` (excludes raw STT/TTS), enumerates all, and pins a chosen `instance_id` from a settings dropdown. `instance_id` resolves env → git **branch code** → sanitized service name, so a copy run from a test worktree self-names by its branch. "Local production" is a copied release binary at `/Volumes/External/DeveloperSupport/Anamanti Core/` that sets `ANAMANTI_INSTANCE_ID` in `~/.zshenv`; test copies run from their worktree on distinct ports. **Strict**: a pinned display stays offline if its Anamanti Core is unreachable (never switches Macs); `"Auto"` = first responder. (3) **Shared backend data**: SQLite in **WAL** mode for cross-process sharing; embedded HelixDB is single-process, so a test instance sharing prod data runs `ANAMANTI_MEMORY_BACKEND=sqlite`. |
| **Follow-up listening — reopen the mic after every reply (2026-09-23; revised same day)** | After **every** spoken reply the device **auto-reopens the mic and listens for more input with no wake word**, then **sleeps if nothing is said**; that follow-up turn's LLM prompt is fed the **recent conversation history** for context. The listen window differs by reply: a **question** (`?`) waits **10 s** (`follow_up.question_wait_secs`), any other reply waits **5 s** (`follow_up.reply_wait_secs`). *(Superseded the initial "questions only" design — every turn now behaves the same, just with a different wait.)* Confirmed design choices: **(a) The Anamanti Core decides + times it** — after the full reply is assembled it always sends the follow-up signal (gated only by `follow_up.enabled`), choosing the wait by whether the reply's last non-whitespace char is `?`. **(b) Signaling reuses the `anamanti-*` device-action pattern**: a project-local **`anamanti-listen`** frame (Anamanti Core → device, `data.depth` + **`data.wait_secs`**) sent **before** the final `audio-stop` (the device ends its turn on the first `audio-stop`). **The Anamanti Core passes the wait time back in this frame.** **(c) The wait is enforced by the Anamanti Core's no-speech VAD** on the follow-up turn (the device has no VAD, so only the Mac can tell silence from a user mid-sentence): the device echoes `wait_secs` on the follow-up `audio-start` (`followup`/`followup_depth`/`wait_secs`), and the Anamanti Core sizes that turn's no-speech-finalize window to it. On silence it relays an empty transcript **plus an `audio-stop`** so the device leaves SPEAKING and sleeps promptly (no 15 s hang), and sends no new `anamanti-listen` — **silence is the terminator.** **(d) The device gates the mic reopen on its own TTS draining** (the `pending()==0` signal, same as `SpeakingDone`) before spawning the follow-up turn (a fresh Wyoming connection via the barge-in-restart path), so the mic never captures the reply's tail; it inherits the raised in-turn wake-word threshold. **(d.1) Speech-onset debounce (2026-09-24 fix):** the `pending()==0` drain gate frees when the *software* playback ring empties, but the OS/hardware output buffer can still play out a residual TTS tail, so the reopened follow-up mic sometimes caught that tail (or room echo). A single such chunk above `voice_rms_threshold` used to latch `speech_started` immediately, collapsing the full `wait_secs` no-speech window into the ~700 ms `end_silence` finalize and cutting the user off (seen in production: a 10 s follow-up that closed after ~1 s with an empty transcript). Fixed by debouncing the onset — `speech_started` now latches only after **`MIN_SPEECH_ONSET` (250 ms) of *consecutive* voiced audio** (`voiced_onset_step` in `orchestrator.rs`); any non-voiced chunk resets the run, so a lone transient can no longer shorten the wait. Real speech clears 250 ms in a single word. **(e) History = the last 5 turns within the last 10 minutes** (`follow_up.history_turns=5`, `follow_up.history_window_secs=600`), from `anamanti_chatlog.jsonl`, injected into follow-up turns **only** — ordinary wake-word turns stay single-turn (locked "single-turn v1" decision unchanged). **(f) `follow_up.max_chain` is now an optional safety ceiling, default `0 = unlimited`** — since silence terminates cleanly, genuine back-and-forth is not artificially capped; a non-zero value re-imposes a hard cap. **Config:** a `follow_up` block in `anamanti.json` (`enabled` on, `max_chain` 0, `question_wait_secs` 10, `reply_wait_secs` 5, `history_turns` 5, `history_window_secs` 600, `end_after_task` true — added 2026-12-05). **Known v1 limitations:** the `?` heuristic can misfire on rhetorical questions; two displays mid-conversation can interleave the recency-only history (a conversation token would fix it — deferred). **When it does not listen (2026-12-05, `orchestrator::closing`):** the mic stays closed after a reply that carried out a request with every tool call succeeding (`follow_up.end_after_task`, default on; a failed call keeps listening), after the model calls `end_conversation`, after a reply that ended with a stock "anything else?" closer (dropped before TTS), and a follow-up "thanks" / "that's all" / "no" ends the conversation silently without System-1 or the LLM. See `EndConversationPlan.md`. |
| **System-1 fast-decision stage (2026-09-25)** | A pluggable **System-1 decision engine** runs on the Anamanti Core **before** memory recall and the LLM, resolving common intents ("show me the weather", timers, recipe nav, music transport, shopping-list add, simple smalltalk) in a **single non-autoregressive forward pass** and only **deferring** the hard turns to today's System-2 path. Targets two measured latency bottlenecks: the default **rig+tools engine defeats token streaming** (`llm/rig.rs:1840` — any tool present ⇒ full blocking completion, up to `MAX_TOOL_ROUNDS=4`), and **memory recall blocks before the LLM** with a network **OpenAI embedding round-trip** (`memory/backend.rs:97`). Both are skipped on a resolved turn. **Pluggable behind a trait like the LLM** (`DecisionEngine`, new `anamanti-core/src/system1/`, held on `RuntimeSettings` beside `llm`, `build_system1()` mirroring `build_llm()`, config-page-selectable + persisted). Uses the shared **`/v1/systemone` wire contract** (typed `choice`/`noul`/`score` answers, calibrated `answer_confidence`), so one HTTP client serves both a local **`laya-serve`** sidecar (the user's [Laya-Decision](https://github.com/GTC6244/Laya-Decision) Rust port) and **Jev on OpenRouter** (`typesafe/jev-1.13`); in-process `laya-decision` (candle/Metal) is an optional escape hatch. **Decided:** shipped default backend = **`laya-serve`** (local, keeps candle out of the Core binary; Jev = cloud fallback); safe merge default = **`none`** (no behavior change until enabled). It is a **router, not a slot extractor** — it answers a fixed routing question set (intent `choice` + `needs_full_understanding` `noul`) gated on a strict `min_confidence`; open-ended args (a non-home city, freeform requests) → Defer. Resolved intents reuse the **existing tools + `DeviceAction`s** (weather → `weather_lookup` → `DeviceAction::ShowWeather`, widget emitted **before** speech) and the existing action-relay loop — no new device protocol. Resolved turns still write the chat log, run inferred-memory capture, and emit the follow-up `listen` window. **Resolved replies are NOT wake-word-interruptible in v1** (the templated line is sub-second; matches the canned remember/forget reply). Seam: `respond_and_speak` after the `parse_command` short-circuit (`orchestrator.rs:605`) and before `build_context` (`:642`). New secret `OPENROUTER_API_KEY` (Jev only). Full design + phasing: [`system1-fast-decisions.md`](./system1-fast-decisions.md). **Status: implemented — M0 scaffold + M1 (`laya-serve`/`jev` HTTP client, `/v1/systemone`, weather intent) + M2 (runtime-swappable + persisted selection via `SharedSettings::apply_system1`; `/system1` config page) + M3 timer intent; default `none` (opt-in via `anamanti.json` or the config page). Deferred: the arg-heavy intents (shopping/recipe/music/smalltalk) — the typed classifier returns an intent, not free-form slots, so those need extra typed sub-questions + on-device QA — and `laya-embedded` (in-process candle). New secret `OPENROUTER_API_KEY` (jev). Toolchain pinned to rustc 1.92 via `rust-toolchain.toml` (deps require ≥1.91).** |
| **End-of-speech VAD — pluggable engine + Silero (2026-09-28)** | The Core's end-of-speech detector becomes **pluggable behind a `SpeechGate` seam** (`anamanti-core/src/vad/`), with the existing hand-rolled **energy/RMS gate as the committed default** and an opt-in **neural Silero VAD** engine (Silero **v4** `silero_vad.onnx` on **onnxruntime via the `ort` crate**, behind the `vad-silero` build feature — the M1 spike proved pure-Rust `tract` **cannot** load stock Silero v4/v5: both embed an ONNX `If` op tract's typed translation rejects, so the neural gate runs on onnxruntime, Core/Mac-side only. On-device testing then found the **v5 export scores ~0 under `ort`** and never fires, so the gate ships the **v4** model). **Why:** an amplitude threshold can't separate far-field speech from a room noise floor (`settings.rs:70-79`), forcing per-device `voice_rms_threshold` babysitting (stalls when too low, dropped quiet speech when too high — see the `TODO.md` AEC field war-story). Silero returns a **calibrated speech probability** that is robust to TV/music/background energy, cutting both failure modes and letting us **safely shorten the dominant latency term, the `end_silence` hangover** (700 ms → target 400–500 ms). **Honest scoping:** Silero is *latency-neutral by itself* (~sub-ms–1 ms/frame on M4, dwarfed by the post-`audio-stop` Whisper decode; one-time boot load) — accuracy is the primary payoff, the latency win comes from **retuning the hangover** on the better confidence, not the detector swap. **Only the per-frame voiced decision changes** — the onset debounce (`MIN_SPEECH_ONSET`), `speech_started` latch, hangover, `no_speech_finalize`, the silence-hallucination guard, and voiced-PCM-for-speaker-ID all stay. **Locked-decision impact:** generalizes *"energy VAD"* to *"pluggable, energy default"*; VAD stays **off-device and on the Core** (unchanged), no new device protocol. **Config:** a `vad` block (`engine: energy|silero`, `silero.{model_path,threshold,min_speech_ms,min_silence_ms}`), `deny_unknown_fields`, defaults preserving today's behavior; `engine=silero` with a missing model is a **hard boot error** (no silent fallback); model fetched by `scripts/fetch-vad-model.sh` (uncommitted, like the ggml models). **Merge-safe like `stt.engine`/`system1.backend`:** committed default stays **energy**; flipping to Silero is **gated on M4 + Echo Show far-field validation** (M3). **Phasing:** M0 seam + `EnergyGate` (pure refactor, no behavior change) → M1 `SileroGate` (onnxruntime/`ort` load of the v4 model, 1536-sample framing, `h`/`c` state threading, config block, boot check, host fixtures) → M2 runtime-settable threshold (mirrors `voice_rms_threshold` relay) + retuned/adaptive hangover → M3 on-device QA + default-flip decision. **Resolved risks (M1):** tract can't load Silero (→ ort) and the v5 export scores ~0 under ort (→ ship v4). Full design + phasing: [`VadSileroPlan.md`](./VadSileroPlan.md). **Status: M0 (seam + `EnergyGate`, behavior-preserving) + M1 (`SileroGate` on `ort`/onnxruntime, `vad` config block, `build_speech_gate` switch, boot-time model check + feature-off/missing-model hard errors, `scripts/fetch-vad-model.sh`) implemented + verified (clippy clean; 335 lib tests; loads model + boots `vad.engine=silero`) and **validated live on the Echo Show 2026-09-28** — "Hey Jarvis / what is the weather" detected (`speech_started=true`), transcript kept, weather spoken + shown; the **v5→v4 model switch** was the key on-device fix. Committed default stays energy; `vad-silero` is off by default. **M2 partial:** the `silero_threshold` **and** `vad_engine` are now live runtime settings (relayed on the device Wyoming path + config page, with a VAD section on the config page; energy⇄silero swap needs no restart, threshold clamped [0,1]) — verified via the config API + unit tests. Deferred: the M2 latency win (Silero-tuned shorter/adaptive `end_silence` hangover) and M3 (M4 + Echo Show far-field accuracy/latency validation, then the default-flip decision) — both need real speech + hardware.** **UPDATE 2026-09-30 — committed default flipped to Silero (ahead of the M3 gate).** Owner-directed after a live background-noise failure of the energy gate (room noise above `voice_rms_threshold` keeps the gate "voiced", so end-of-speech never fires and the turn stalls). Changes: `vad-silero` is now a **default Cargo feature** and `VadConfig::default().engine == Silero`, so a plain `cargo build` + boot runs Silero and **requires the v4 model on disk** (`scripts/fetch-vad-model.sh`; a `silero` boot with no model is a hard error). Energy/RMS is now the opt-in fallback (`vad.engine="energy"` or `--no-default-features`) and the auto-fallback when no model is loaded. The M3 far-field measurements are **still owed** to confirm the flip; revert path = drop `default = ["vad-silero"]` + restore `engine: Energy`. Deployed to local production (rebuilt with the feature + model fetched). |
| **Output personalities (2026-10-01)** | The assistant can speak in a selectable **personality** (overly enthusiastic, heavy sarcasm, depressed, 1940s gangster, Donald Trump — plus the implicit **normal = off**). **Pure output tuning:** a personality only changes how a reply *sounds* (tone, word choice, delivery); it never touches memory, recall, facts, or which tools are called. Architecture = an **on/off switch + a selected type**, both drivable **by voice** via a new always-registered **`set_personality`** rig tool ("talk like a 1940s gangster" / "go back to normal"), which emits a **Core-side** `DeviceAction::SetPersonality { name }` the orchestrator applies to `SharedSettings` (no device frame; resolves the name against the live catalog). Per turn the orchestrator appends a **trailing, fenced style block** to the system prompt (from the snapshot) plus a one-line list of available names + the active one so the model can switch. State + the **editable catalog** (`{key,label,description}`, seeded with the five built-ins) live in the settings overlay (`Personality` in `settings.rs`; persisted to `anamanti_settings.json`, **no `anamanti.json` seed**), changeable from the Core GUI **Personality tab** (`/personality`, full-record save via `apply_personality`, mirroring the Household tab). Changing it **never rebuilds the LLM**. Core-only — nothing crosses Wyoming, no Display UI. Not applied on System-1-resolved turns (those bypass the LLM). **Status: implemented** (settings model + prompt injection + `set_personality` tool + config tab). |
| **Recipe voice navigation + screen context (2026-09-25)** | The guided-recipe screen ([`RecipePlan.md`](./RecipePlan.md)) is now **drivable by voice**: switch tabs (*"show the ingredients"*), scroll the current pane (*"scroll down" / "back to the top"*), and close it — via a new **`recipe_control`** rig tool that emits **`navigate`/`scroll` sub-actions on the `anamanti-recipe` frame** (alongside the existing `show`/`dismiss`). To make this reliable, the device now sends **display context to the Core** — a **general, extensible** mechanism, not recipe-specific: each turn's **`audio-start` carries a `screen` block** discriminated by a `kind` string (today `kind:"recipe"` with title, active tab, scroll at-top/at-bottom, ingredient/step counts), which the orchestrator parses (`protocol::display_context` → a `DisplayContext` enum) and injects as a one-line note into that turn's system prompt (`display_context_line`, one arm per screen) so the model knows what's on screen and which tool to call. This is the **first device→Core context channel**; it piggybacks on `audio-start` (like the follow-up `depth`/`wait_secs` markers), not a new persistent uplink. **Adding another voice-controllable screen** (music, weather, photos) is a `DisplayContext` variant + a prompt-line arm + a device-side `set_<screen>_context` setter — the wire transport is unchanged. Touch (tab taps, drag-scroll) still works and stays in sync via the `RecipeController`/`AssistantState` (`recipeTab` + a scroll-command counter). Still visual-only otherwise — no spoken step read-out. |
| **Recipe go-to-step + recipe questions (2026-10-19)** | *"Go to step 4"* used to page-scroll and seldom landed the step on screen. Now a voice step jump (System-2 `recipe_control` `go_to_step`, or the System-1 **`recipe_step`** fast path) sends a new `anamanti-recipe` **`step`** sub-action; the device switches to Steps, `ensureVisible`s the row and **highlights it as an amber bubble** (tap also highlights). The `kind:"recipe"` display context now also carries **`highlighted_step` + the `ingredients[]`/`steps[]` lines** (capped at 80 × 600 chars Core-side), so the System-2 prompt lists the recipe and the model answers *"how many tomatoes?"* in context, and a System-1 **`recipe_ingredient`** intent is a **conditional lookup** — it string-matches the ingredient against the on-screen lines and speaks "The recipe calls for …", deferring to System-2 on no/ambiguous match or a non-quantity question. Device-sent (not a Core-side recipe cache) because the device owns the screen state. FRB `set_recipe_context` gained 3 params + `WakeWordEventKind.recipeStep` (regenerated). **Redeploy Core + Display together** (an older Display ignores the `step` action). **Step read-out (same day):** the jump also speaks the step's text ("Step 4. Simmer for ten minutes.") — System-1 reads the device-sent `steps[]` line (bare "Here's step N." if absent); the System-2 `go_to_step` tool result tells the model to read it from the steps in the turn prompt. See [`RecipePlan.md`](./RecipePlan.md). |
| **Audio Diagnostics = transcription-only, no LLM (2026-10-11)** | When the on-device **Audio Diagnostics** screen (`AudioDiagnosticsView`, Settings → Audio Diagnostics) is foreground, a voice turn must **show the recognized words but never reach the assistant** — it is a diagnostic surface only. Implemented as a **suppressing display context** on the same `audio-start` `screen` channel as recipe/weather/place: the device stamps `{kind:"diagnostics"}` (new FRB `set_diagnostics_context(active)`, called on page mount/dispose) while the screen is up. The orchestrator parses it to a new unit `DisplayContext::Diagnostics`; STT still runs and the transcript is relayed to the device (so the words display in a new **"Heard words"** card), but `run_turn_after_start` then **short-circuits before speaker ID / System-1 / the LLM / TTS / memory / chat-log**, sending a bare `audio-stop` and no follow-up `listen`. **Reuses the ordinary wake-word turn** — say the wake word, then speak — so there is **no second/continuous audio path** (locked decision intact). `widget_label()` returns `None` for diagnostics so nothing can leak into a System-1 decision or System-2 prompt even if ordering changes. **Status: implemented** (Core `protocol.rs` variant + parse + `orchestrator.rs` short-circuit + pipeline test; device FRB setter + `AudioDiagnosticsView` transcript card + `settings_screen` wiring; `cargo test` + `flutter analyze` clean). |
| **Global voice font scale (2026-10-02)** | *"increase font"* / *"decrease font"* grows/shrinks **all** on-screen text as **one device-wide scale**, persisted across reboots (`AppSettings.fontScale`, clamped `[0.85, 1.6]`, step `0.1`). Flutter's `Text` reads the ambient `MediaQuery.textScaler`, so a **single `TextScaler.linear(fontScale)` override around `AmbientScreen`** scales every hardcoded `fontSize:` at once — no per-widget edits; the pushed `SettingsScreen` route is outside that subtree and stays at the default size. Recognizer = a new **`adjust_font`** rig tool (always advertised; `DeviceAction::AdjustFont` → the new **`anamanti-font`** frame, byte-identical in both `protocol.rs`, → `TurnUpdate::Font` → FRB `WakeWordEvent::fontAdjust` → the controller bumps + persists the scale). **Gated "only when context is provided by the widget"** by extending display context with an **orthogonal `screen.font` sibling** (like `screen.timers`): the device reports `{scalable, scale, at_min, at_max}` every turn; the orchestrator adds the tool's per-turn prompt line only when `scalable`, so a bare "increase font" with nothing on screen is declined. This display always shows text (conversation/cards during a turn, the idle/away clock otherwise), so `scalable` is reported true whenever the UI is up. Core `FontContext` stores `scale` as `u16` permille to keep `DeviceContext`/`DecisionRequest` `Eq`; an optional System-1 `font_increase`/`font_decrease` fast path (ground-truth veto on `font.scalable`) is left as an additive follow-up. Full design: [`FontScalePlan.md`](./FontScalePlan.md). **Pending on-device QA.** |
| **Functions status on the Display (2026-10-11)** | The device Settings screen gains a **read-only "Functions"** category that surfaces what the Anamanti Core is configured to use for each capability — **cloud vs local**, the **model**, and a **red "API key missing"** warning (`Icons.key_off`, a key with a slash) when a required key/credential isn't set on the Core. Mirrors the Core config page's **Config** (LLM + web search + TTS), **Speech** (STT), **Tools** (directions/weather/places + Spotify/shopping list/phone messages/calendar), **System1** (fast decisions), and **Memory→Embedding** tabs — aggregated into one snapshot. **Transport:** a new dedicated request/response control frame **`anamanti-get-functions` → `anamanti-functions`** (byte-identical `types` in both crates; a clone of the `anamanti-get-drive-token` round trip), FRB `get_functions` → `OrchestratorClient.fetchFunctions()`, fetched on page open with its own loading / "Assistant offline" + Retry guard. **Core side:** `control::functions_response` builds one row per capability from the existing `SharedSettings` accessors (`view`/`system1_view`/`stt_view`/weather/places/directions/Spotify/Cadora/AppSaid + the new `calendar_active`) plus the live `GraphRagController::status` for embeddings (threaded into `server::serve`→`handle_control` alongside `catalog`/`notify`/`weather`). **Never carries secret values** — only each key's `*_key_set` bit, exactly like the loopback config page (key entry stays config-page-only). Read-only: no Save wiring, no new locked-decision impact (reuses the FRB boundary + the `anamanti-*` control pattern). **Status: implemented** (both crates `cargo check` clean; Core + Display unit/widget tests). Full on-screen catalog: [`DisplayUI.md`](./DisplayUI.md) §9. |
| **Settings reorganization (2026-10-13)** | The device Settings screen moves from a **13-entry scrolling hub menu** to a **side rail of six sections** — **Assistant** (Brain · Capabilities), **Listening** (Wake word · Microphone · End of speech), **Audio Diagnostics** (kept top-level: used often), **Display** (Screen · Photos), **Household** (buttons opening People / Link a phone / Memory) and **Device** (Connection · Updates · Maintenance) — whose tabs are laid out in two columns to **fit the Echo Show's 960×600 dp screen without scrolling** (1280×800 px at 213 dpi; enforced by a widget test with the real fonts). **Changes apply immediately** (no Save button): device-local changes are debounced (~600 ms) + serialized so a burst costs at most one engine restart; capture gain and **both** wake-word thresholds are live-tuned on the running engine (`update_diagnostics_tuning` gained `active_threshold`, FRB regenerated); Core-managed changes are debounced and **revert on failure**; anything pending is flushed when Settings closes. An engine restart triggered from Settings may drop an in-flight turn — accepted. A new device-local **`AppSettings.advancedMode`** (default **on**) hides the expert controls (smoothing, the Microphone tab, VAD engine/thresholds, ring timing, raw Drive IDs, update URL). Also fixed: capture gain / AudioRecord / platform NS·AGC·AEC changes previously didn't restart the engine. UI-only otherwise — no Wyoming or persistence-format changes. Full plan + owner decisions: [`SettingsReorgPlan.md`](./SettingsReorgPlan.md); catalog: [`DisplayUI.md`](./DisplayUI.md) §9. **Pending on-device QA.** |
| **Phone recipients unified on the household (2026-10-12)** | Phone-message recipients are **the household roster**: each `HouseholdMember` gains an **`appsaid` address** (their `user_key`) alongside emails/phones, editable on the config page → Household tab (paste it) and shown per-person; the `send_phone_message` recipient list is **derived** from members that have one (household = single source of truth). The legacy `appsaid.recipients` config map is folded into the household at boot (one-time seed → members). A household edit now re-derives the roster and rebuilds the LLM so the tool advertises/withdraws to match (`apply_household` gained a best-effort rebuild, like `apply_appsaid`). **Device pairing ties into this:** linking a phone **auto-adds/updates the matching household member** (so a paired person is always in the household). **Status: implemented** (Core: `HouseholdMember.appsaid`, `Household::{appsaid_roster,set_member_appsaid}`, `apply_household` rebuild, boot fold, Household tab field + save/status; device pairing writes the member). |
| **Phone pairing on the Display (2026-10-12)** | The Echo Show gains a **Settings → "Link a phone"** screen (`PairPhoneScreen`) that matches a **4-character AppSaid pairing code** to a **person** (a household member — auto-added if new). The family member shows a code in the AppSaid app ("Link another device"); the user enters a **name + code** on the device, and the device round-trips a new **`anamanti-pair-phone` → `anamanti-pair-result`** control frame (byte-identical `types` in both crates; a mutating clone of the `anamanti-get-drive-token`/`anamanti-get-functions` round trip, answered in the **async** `control::handle_control` since it both calls the network and mutates settings), FRB `pair_phone` → `OrchestratorClient.pairPhone(name, code)`. **Core side:** `appsaid::claim_pairing_code` does the `POST {worker_url}/v1/pair/claim` (400/404/429 → speakable errors) and `SharedSettings::add_appsaid_recipient` upserts the `name → user_key` case-insensitively, persists 0600, and rebuilds the tool live. **Never carries the claimed `user_key` back to the device** — only an `ok`/`message` result, and the message flags when the app token is still unset so a "linked" phone isn't silently unusable. Reuses the FRB boundary + the `anamanti-*` control pattern; no locked-decision impact (recipients stay Core-owned; the device is still the dialer). **Status: implemented** (Core: `claim_pairing_code` + recipient add/remove + `pair_phone_response` + frame wiring, lib tests 430 green; Display: protocol consts, `control::pair_phone`, FRB `pair_phone`, `OrchestratorClient.pairPhone` + fake, `PairPhoneScreen` + Settings menu entry). Full on-screen catalog: [`DisplayUI.md`](./DisplayUI.md) §10. |
| **Admin console → plain HTML + Tailwind (Material) (2026-10-10)** | The Anamanti Core admin UI (the loopback config/debug page, `webconfig.rs` + `src/webconfig/*`) is **plain static HTML in a Material Design layout styled with Tailwind CSS**, served by the existing hand-rolled loopback HTTP server — **no page markup is generated in Rust** (the former `sidebar_html()`/`about_body()`/`page()` string-builders are gone; `page()` is now a pure concat of a static shell). The shell lives in `shell_head.html` (Material top app bar + navigation drawer, `{{TITLE}}` token) + `shell_foot.html`; active-nav highlight + the mobile drawer moved to `shell.js`; `/about` renders build metadata from `/about.json` client-side. **Tailwind is vendored precompiled:** `webconfig/tailwind/input.css` (Material-3 theme on the legacy `--*` palette vars + `@layer components` for the shared `.card`/field/button/table vocabulary) is built by `scripts/build-webui-css.sh` (the `tailwindcss` v4 CLI) into the committed `webconfig/panel.css`. All assets stay compiled in via `include_str!` and are served as their own routes (`GET /panel.css`, `GET /shell.js`) — the single copied release binary still serves the whole UI **offline, no CDN, no in-browser JIT, nothing beside it**. Pure presentation change: every route `href`, element `id`, form field, and `*.json` endpoint is unchanged, and the page bodies kept their semantic class names (re-skinned centrally), so their inline behavior scripts are untouched. **Status: implemented** (shell + all 14 pages + asset routes; `cargo check` clean). |
| **Speaker recognition: real model + active enrollment (2026-10-11)** | Per-person voice ID (the passive subsystem in [`speaker_id_plan.md`](./speaker_id_plan.md)) is **productionized + extended with guided enrollment** ([`SpeakerEnrollmentPlan.md`](./SpeakerEnrollmentPlan.md)). Recognition runs on **every turn's voiced PCM post-STT, independent of the wake word**, scoping memory/prompt per person. **Phase 1 (model):** the always-compiled `OnnxSpeakerEmbedder` now has a proven real model — **WeSpeaker `voxceleb_ECAPA512.onnx`** (192-dim, 80-mel/25ms/10ms fbank) which **pure-Rust `tract-onnx` loads + runs** (verified by `anamanti-core/examples/speaker_smoke.rs`; no onnxruntime), fetched by `scripts/fetch-speaker-model.sh`; per-utterance **mean normalization (CMN)** was added to `features.rs` to match the model. Opt-in via the `speaker{}` block in `anamanti.json` (`enabled`+`model_path`; the old `ANAMANTI_SPEAKER_*` env vars are retired). **Phase 2 (enrollment):** a device **People** screen (Settings → People) with a guided **"Add a person"** flow — name, read a few phrases, verify recognition. Captures reuse the ordinary wake-word turn via a new **`enroll` display context** (`DisplayContext::Enroll`), which the orchestrator **short-circuits before System-1/LLM/TTS/memory** (mirrors the diagnostics screen — **no second audio path**, locked decision intact) and routes the voiced PCM to an in-memory enrollment accumulator; commit/cancel are the **`anamanti-enroll-finish`/`-cancel` → `anamanti-enroll-result`** control frames (byte-identical in both crates), averaging the accepted samples into a named, labeled voiceprint (`SpeakerRegistry::create_labeled`). `widget_label()` returns `None` for enroll (can't leak to the LLM). Unknown voices still passively auto-cluster (owner choice). **Status: implemented** — Core (speaker service + registry + frames + orchestrator short-circuit) + device (FRB `set_enroll_context`/`enroll_finish`/`enroll_cancel`, `WakeWordEvent.enrollResult`, `SpeakerEnrollScreen`); `cargo test` (416) + `cargo clippy` + `flutter test` (144) + `flutter analyze` all clean. **Owed (hardware-gated):** far-field threshold calibration (`match`/`new`/`min_speech_ms`) + EER, and on-device QA of the live capture flow. **2026-10-14 — enroll an existing household member:** the flow (now **"Add a voice"**) lets the user pick an **existing household member** or create a new person. The `anamanti-speakers` reply gains an additive `members` array (roster **names only** — no emails/phones/AppSaid keys leave the Mac; an older device ignores it, an older Core yields an empty picker), read by the new device FRB `list_household_members`. On `anamanti-enroll-finish` the Core resolves the name against the roster (canonical spelling), **auto-adds a new name to the household** on a successful commit (same precedent as phone pairing), and **folds the samples into an existing same-named voiceprint** (`SpeakerRegistry::find_by_name`/`absorb_labeled`, sample-weighted) instead of minting a duplicate; the result carries `updated` + `existing_member`. No new frame. **Add voice samples:** each People row's ⋮ menu offers "Add voice samples" — the guided capture with a visible phrase guide — and `anamanti-enroll-finish` accepts an optional `speaker_id` that folds the session into that exact profile (`SpeakerService::enroll_into`; name kept, anonymous stays anonymous, roster untouched). Device FRB `enroll_finish` gained `speaker_id: Option<String>`. **Capture cues (Display-only):** the enroll capture/verify steps show a live status panel (`EnrollCaptureStatus`) derived from the existing turn phase + mic level — wake word heard / recording with a mic meter / checking / sample captured or not used (with the reason) — so the user can see each step; no new engine events. **Link to household member (2026-10-14):** People rows get "Link to household member…" — new frame **`anamanti-link-speaker {id, member}`** (in `anamanti-protocol`, answered with `anamanti-speaker-result` + `speaker_id`/`name`/`merged`). The Core resolves `member` against its household roster (non-members refused), then **merges** the voice into the member's existing voiceprint (full coordinated merge: voiceprint, memories, clips, graph) or, if none, names it as the member (roster spelling). Rows are badged Household member / Not linked to household. Needs Core + Display redeploy (an older Core ignores the unknown frame, so a new Display's link request fails after its timeout with a "Couldn't link" snackbar — nothing changes). |
| **Speaker-scoped memory: unknown ≠ household (2026-10-14)** | Supersedes the `speaker_id_plan.md` §3.2 rule "no speaker = shared household" (owner-approved, D5 in [`SpeakerScopedMemoryPlan.md`](./SpeakerScopedMemoryPlan.md)). **Why:** an unattributed "my name is Brendan" was stored as a household fact and recalled for every voice, so Kristina was told she was Brendan. **Memory scopes:** `person` (recalled only for that person), `household` (deliberately true for everyone), `unknown` (said about themselves by an unconfirmed voice — kept, **never recalled**, reviewable/attributable on the admin console). `classify_scope` decides personal vs household per fact; every memory records provenance (said-by, resolution, confidence, turn id). **Speaker resolution** per turn: `identified` / `tentative` / `new` / `unknown`; tentative may read but personal writes go to `unknown` with the best guess as candidate (D1); short questions get a **read-only short-clip match** (`speaker.min_identify_ms`, `short_clip_margin`) and short follow-up turns inherit the previous identified speaker as tentative. **Prompt:** identity from the voiceprint name (roster spelling, sound-alike reconciled), never from memory text; "About this person" vs "Household facts" blocks; unknown voices get an explicit don't-guess line; follow-up history keeps every speaker's turns, labelled `[you]`/`[Name]` (D3). **Commands:** deterministic "who am I?"; voice "my name is X" only names an identified, still-anonymous voiceprint with the roster spelling (D7); `speakers.name_source` (`enrolled|admin|spoken`) keeps enrollment-by-name from folding into a spoken-named profile. **Forget:** voice "forget …" only reaches your own memories (household only with "we/our/everyone"); a forgotten voiceprint's memories move to `unknown`, not household. **System-1** receives `speaker_known`/resolution/household name for every engine incl. cloud (D4). **Migration:** legacy speaker-less SQLite rows classified once (personal → unknown, D2); legacy Helix `household` turns + personal memories → unknown (marker node). **Admin console:** speaker tags (live names, match badges) on Memory + Conversations, unknown-fact review queue, turn speaker correction (never trains voiceprints, D6). **Status: implemented** (Core); hardware calibration owed (Phase 0).
| **Share a turn with the household (2026-11-26)** | Refines the 2026-10-14 row (D5: household is deliberate, never inferred). The marker-guarded `household → unknown` graph migration left everything told **before voice ID** unrecallable (the household's cats were the reported case). Rather than reclassify, the admin console's Conversations page gains **Share with household** for any turn (found with a whole-log search, `GET /chatlog.json?q=`): the graph `Turn` gets `shared = true` and is recalled for **every** reader as an earlier conversation (context only, never a household *fact*), while `speaker_id` — who said it — is untouched, so un-sharing is exact. Keyed by chat-log record id (legacy turns have no `turn_id`), persisted in SQLite `shared_turns` with the sayer, honoured by the ingester and replayed onto a store whenever it becomes active. Sharing refuses unknown ids and non-answer turns (never recalled). **Forgetting a voice un-shares that person's turns** (a forgotten person's history must not become the household's); a merge carries them over. See [`SpeakerScopedMemoryPlan.md`](./SpeakerScopedMemoryPlan.md). |
| **Voice-ID: one utterance no longer mints a person (2026-11-26)** | Refines the 2026-10-11 speaker-recognition row (unknown voices still auto-cluster passively). Production had **108 voiceprints for 4 people**: every ≥ 1.2 s utterance scoring below `new_threshold` minted a permanent one-sample cluster. Now a voice that matches nobody mints a cluster only from a clip of at least **`speaker.min_create_ms` (default 2500 ms;** `0` = `min_speech_ms`) and **never on a follow-up turn**; otherwise it is `unknown` and nothing is written. A 1.2–2.5 s clip still matches and trains an existing voiceprint. New/unmatched voices log the nearest existing voiceprint's cosine separately (`speaker_nearest`; `confidence` stays a score for the turn's own speaker) for calibration. The bigger change — a pending pool that clusters only after 2–3 agreeing utterances — is **not** adopted and needs an owner decision ([`TODO.md`](./TODO.md) §5.1). |
| **Non-answer turns excluded from recall (2026-10-12)** | Refines the memory decision: the GraphRAG ingester no longer makes a **non-answer** turn ("I don't know", "I can't find that", "I'm not finding a school by that name", a clarification request) a recallable `Turn` node. **Why:** such turns were embedded like any other and vector-recalled into the prompt's "What you remember about this person" block, where a run of them **few-shot-primes the model to repeat the failure** — a self-reinforcing loop (a mis-transcribed proper noun that fails once then keeps failing; observed with a real school, "Jacob Hespeler Secondary School" in Cambridge, that the assistant kept declining to locate). **Scope is narrowed, not the chat log:** every turn is still appended to `anamanti_chatlog.jsonl` (the auditable source of truth) and any explicit/inferred **facts** it wrote are still ingested as `Memory` nodes — only the raw `transcript\nreply` `Turn` node is withheld from recall. The gate is `is_non_answer(reply)` in `memory/ingester.rs` (a conservative, case-insensitive marker list over the **reply half only**, curly-apostrophe-normalized), applied in `run_once` when building the ingest batch. **Existing graphs are cleaned:** `HelixMemory::purge_non_answer_turns` drops legacy non-answer `Turn` nodes (plus their `SAID`/`MENTIONS`/`KNOWS`/`FOLLOWS` edges and vector-index entries; `Memory` facts untouched), run **once per backend start** from the ingester's `spawn` before its loop — idempotent (nothing new to remove on later starts since the gate stops fresh ones). Classifies only the reply half, so a *user* saying "I don't know" never deletes the turn. **Status: implemented** — gate + purge + unit tests (`memory::ingester` + `memory::helix`); the `/chatlog` log, SQLite facts, and the FTS fallback are unchanged. Heuristic limits: English phrase-matching (a differently-phrased non-answer slips through); a structured LLM self-report flag is the more robust future option. |
| **Device Memory screen: browse + delete GraphRAG memory (2026-10-12)** | The device **Settings → Memory** screen (`lib/src/ui/memory_screen.dart`, now **wired** and reached like People) is a 3-tab surface: **Facts** (the durable SQLite facts/preferences, via the existing `anamanti-list-memories`/`-delete-memory`/`-clear-memories` frames), **Conversations** (GraphRAG `Turn` nodes — transcript+reply, speaker, relative time, mentioned-entity chips — searchable and filterable by person or keyword), and **Keywords** (GraphRAG `Entity` nodes; tap one to see the turns mentioning it). **Why:** the GraphRAG filtering above is automatic; this lets a person *manually* inspect what the assistant remembers and prune bad turns/keywords (e.g. a mis-transcribed proper noun) from the device. **New control frames** (byte-identical both crates): `anamanti-list-turns`→`anamanti-turns`, `anamanti-list-entities`→`anamanti-entities`, `anamanti-delete-graph-node`→`anamanti-graph-result`; the Core answers them in `control::handle_control` (async) via new `GraphView` methods `list_turns`/`list_entities`/`delete_node` on `HelixMemory` (reads mirror `purge_non_answer_turns`/`sample_label`; the delete reuses the same `.drop()`). **Delete depth: Helix-index-only** (decided with the user) — the node + its edges + vector entry are dropped, but the chat-log JSONL (source of truth) is untouched, so a full index rebuild / embedding-backend switch can re-import a deleted turn; surfaced as a UI caption. Needs the HelixDB backend (SQLite recall answers `ok:false`; the tab shows "unavailable"). **Status: implemented** — Core helix query/delete + Display control round-trip tests + the tabbed widget test; FRB regenerated. |
| **Core code-health pass (2026-10-13)** | All 17 proposals in [`CoreCodeHealthReview.md`](./CoreCodeHealthReview.md) implemented. **Bugs fixed:** saving one setting no longer drops/resurrects other LLM tools (one `LlmFactory::for_settings` rebuild for boot + every save); admin console is loopback-only (Host/Origin → 403, non-JSON POST → 415); API keys are redacted from integration/tool error text; speaker merge/delete update registry + SQLite + clips + the Helix graph, with a `speaker_aliases` table so re-ingest / other embedding backends never resurrect a merged id; Wyoming frame sizes capped; music ducking restored on every turn exit; ambient weather push reads live units; calendar never caches a total feed failure; tool-round cap ends with a final answer; settings saved atomically (temp + fsync + rename, corrupt file kept as `.corrupt-<ts>`) under one mutation lock; a secret cleared on the page stays cleared across restart; timeouts on STT/TTS connect + reads, the LLM stream, and every integration HTTP call. **Behaviour changes:** every rig round streams (first audio no longer waits for the full reply); Anthropic subscription auth + OpenAI run on rig (tools + history); `native` engine warns that it lacks both; System-1 adds `place_dismiss`; `system1.device`/`.model` deprecated (accepted, ignored). **Structure:** shared `anamanti-protocol` crate (Core + Display), `orchestrator/` and `llm/rig/` split into modules, a `VoiceTool` registry, `AppServices`, a webconfig route table, `crate::household`, shared HTTP/JSONL/vecmath/db/OAuth-loopback helpers; dead code removed (incl. the example-only `aec` module). New `anamanti-core/scripts/e2e_wyoming_client.py` drives a real turn end-to-end. Wire format unchanged; existing `anamanti.json`, `anamanti_settings.json`, SQLite, Helix and chat-log data load without migration. |
| **Home Assistant — fast path, not Assist (2026-10-15)** | Voice control of the household's Home Assistant (`http://homeassistant.local:8123`). **A Core-side home-command fast path runs before System-1, memory recall and the LLM:** pure string code recognizes an imperative command's shape ("turn off the office lights", "porch lights off", "dim … to 30 percent", "is the porch light on"), resolves the target against a **cached HA device catalog** (one `POST /api/template` call, ~40 ms, pre-warmed at boot, 60 s stale-while-refresh) and carries it out with **one direct REST service call (~25 ms)**, then speaks a fixed confirmation — no model. Anything ambiguous or unknown falls through untouched; the **`home_control` rig tool** (same resolver, same REST calls) is the LLM fallback. **HA's Assist (`/api/conversation/process`) is rejected:** measured 0.52–0.67 s per new phrase on the household's modest HA host, and it answered "what is the temperature" with the time. **Rooms:** a display may send `room` on `audio-start` (device setting, ships with Part B); `home_assistant.default_room` is the Core fallback, and a bare "lights" with no room falls through. **Safety:** `exact_only` devices (default `fireplace`) respond only to their exact name, never to room-wide/"all" commands; unavailable devices are skipped/spoken. Secret `HOME_ASSISTANT_TOKEN` (env); config `home_assistant{base_url,default_room,exact_only,dashboard_path}`. The route-only System-1 `home_control` intent is deferred (the fast path precedes System-1). **Part B (planned):** an opt-in, full-screen, touch-interactive HA dashboard in a WebView, gated on an on-device spike. Full design: [`HomeAssistantPlan.md`](./HomeAssistantPlan.md). **Status: Part A P1 + P2 implemented** (fast path + tool + room parsing + Integrations → Home Assistant page: URL, masked token, default room, read-only Test connection; persisted 0600, hub reconfigured live). Live read-only QA against the real HA passed; production deploy + spoken QA pending. |
| **Live NVR camera view (2026-10-20)** | Show the Reolink RLN8-410's **"Front Door"** camera (NVR channel 5) full screen on the display the user is talking to ([`CameraPlan.md`](./CameraPlan.md)). **Decisions (owner, 2026-10-20):** a dedicated view-only NVR user (`anamanti`, password = `REOLINK_PASSWORD` env secret, boot-time); it's a plain camera (no doorbell event/audio); Reolink is not in Home Assistant, so the Core talks to the NVR config directly; **no NVR polling** — the automatic "someone's at the door" pop-up is deferred; the view opens on **the speaking display only**; **live video is primary** (option B), via a **vendored + patched `video_player_android`** (option A over a hand-written player: same speed, far less code) — patches force RTP over TCP (stock ExoPlayer waits 8 s for UDP) and a 0.5 s start buffer, RTSP only. **Measured (W0 spike):** the stock `textureView` fails on the Echo Show's MTK decoder, so `platformView` is mandatory; ~1–3 s latency, ~10–13 % CPU, ~85 MB PSS. **Transport:** the `anamanti-camera` show frame names the camera only; the device fetches the RTSP URL (credential embedded, LAN only, memory only) via `anamanti-get-camera-stream`. Trigger = a pre-System-1 string-match fast path ("open the front door" is deliberately *not* matched — it could be a lock command) + `show_camera`/`close_camera` tools. Video only. **Deferred:** touch entry/idle icon, a config-page drawer (runtime-settable camera config), the snapshot fallback, the automatic pop-up. |
| **Admin console restructure (2026-10-14)** | The loopback admin console was rebuilt around **user tasks, one screen per page at 1920×1080, and a first-class Local ⇄ Cloud story** ([`CoreWebUIPlan.md`](./CoreWebUIPlan.md)). Sixteen module-shaped tabs became ten pages: **Overview** `/` (live pipeline, each stage tagged **Local / LAN / Cloud** with a health probe; displays; latency; "what leaves the house"), **Voice** `/voice` (STT + VAD + Piper voice + transcript fixes + read-only listening/speaker settings), **Intelligence** `/intelligence` (LLM + keys, System-1, web search, read-only system prompt), **Personality**, **Household** (address + people table), **Integrations** `/integrations` (8 tiles + drawers; Cadora/AppSaid moved here from Household, Spotify from Music, Drive from Photos, Mapbox/Weather/Places from Tools), **Music & Devices** `/devices`, **Memory** `/memory` (Recall settings / Facts / Graph tabs), **Conversations** `/conversations` (chat log + prompts merged), **Keys & Accounts** `/keys`, **System** `/system`. Old page routes 302 to their new homes; all JSON/POST endpoints unchanged. **Decisions (user, 2026-10-14):** keep stock M3 purple; **LAN is its own tier** (classified from the configured address: loopback → local, RFC 1918/`.local` → LAN, else cloud); cloud **entity extraction is disclosed and gets a live toggle** (`graphrag.extract` auto/off seed, `POST /extraction/save`, persisted in `helix_path/extract_mode`); boot-only settings (speaker ID, follow-up, calendar feeds, system prompt, Ollama URL, STT model) stay **read-only** in the console; prompts are joined to turns by a new **`turn_id`** written to both logs; Personality stays its own page; "Sends:" copy chosen per option (`ui.js` `LOCALITY`). Status: implemented. |
| **Wake-word reliability: keep screen on + bounded turn IO (2026-10-15)** | Two causes of "the wake word sometimes doesn't fire, but works as soon as I open Audio Diagnostics": (1) the app never held the screen on, so Android's screen-off timeout slept the device and the mic was blocked (`getInputForAttr permission denied`) until a touch woke it — `MainActivity` now sets `FLAG_KEEP_SCREEN_ON` (the app's own window-brightness dimming / away face still applies); (2) a voice turn could wedge `active=true` — and with it the raised in-turn threshold (0.7 vs 0.5) — because the TCP dial had no timeout and a frame write to a peer that stopped reading blocked inside `run_turn`'s `select!` arm, starving the idle watchdog. The device now bounds the dial (`CONNECT_TIMEOUT`, 5 s) and every frame write (`WRITE_TIMEOUT`, 5 s; a timeout aborts the turn) in `wyoming/client.rs`. |
| **Turn dial retry + push-channel keepalive; duplicate-IP finding (2026-12-09)** | The Office display's wake and touch turns went `connecting` → 5 s → offline with nothing in the Core log. Root cause is the LAN, not the app: the `home-media` box holds a static 192.168.1.25 inside the DHCP pool and the router leased the same address to the display, so the Mac's ARP entry flips and the display's new connections are black-holed for ~20 s of every ~55 s (owner action in TODO.md §4). App-side hardening found on the way: a turn now dials twice (`TURN_CONNECT_ATTEMPTS`, 0.5 s apart); a failed dial no longer clears the shared endpoint cache (it only made the next browse miss fail as "no Wyoming host"); push channels dial with `CONNECT_TIMEOUT` and run TCP keepalive (30 s + 10 s × 3), because a read-only channel whose Core end was closed kept looking open forever. |
| **Snapserver launches the players (2026-10-15)** | On the Mac, snapserver's `pipe://` (named FIFO) reader **stalls**: with no writer it loops open → EOF → close → reopen every 100 ms, which trips macOS kqueue FIFO bugs, so its read never wakes; mpv fills the pipe and blocks in `write()` (its IPC then hangs too). The `Web` stream had never reached "playing" on the Mac. **Decision:** `deploy/snapcast/snapserver.conf` makes snapserver launch librespot (`librespot://`) and the idle mpv (`process://`, `--ao-pcm-file=/dev/stdout`, same IPC socket) and read their stdout; new `music.players_in_snapserver` (default `true`) makes the Core supervise snapserver only. The Core still never touches PCM; radio/volume/ducking are unchanged. Also: mpv IPC + snapserver JSON-RPC calls are now bounded (5 s), and radio Stop is best-effort (always clears + re-routes to Spotify). |
| **Internet radio (2026-10-14)** | Curated internet radio stations, played house-wide on the **same Snapcast output as Spotify** ([`RadioPlan.md`](./RadioPlan.md)). **Decisions (user, 2026-10-14):** output = the existing Snapcast speakers via the snapserver `Web` stream (the existing mpv web player; the Core switches every group between `Spotify` and `Web` with `Group.SetStream` — one audible source at a time, radio pauses Spotify, Spotify play stops radio); logos = **auto-lookup + override** (Radio Browser directory lookup by stream URL → name → call sign derived from the URL, keyless, from the config page only; the logo URL stays editable); scope = web UI + display + voice. Station **ids are call signs** (uppercased, unique) plus a name and spoken aliases; the catalog lives in the settings overlay (`radio.stations`, no `anamanti.json` seed) and a save rebuilds the LLM so `radio_control` lists the stations. **No new wire frame**: radio rides `anamanti-music` `now_playing` with additive `source`/`station_id`/`station_name` (track_title never empty, so older displays still render); the song comes from the stream's ICY metadata via mpv's `metadata` property. Display: LIVE badge + logo (`contain`) + song, no seek bar/queue, stop instead of pause, prev/next = station. Status: implemented; needs a live speaker check. |
| **Music display style (2026-10-15)** | While Spotify or the radio plays the display shows either the **compact bar** (default) or the **full-screen now-playing view**, per one **Core-owned, household-wide, persisted** preference (`music_display_style` in the settings overlay; no `anamanti.json` seed). Set from the config page (Music & Devices → Displays), the display (bar's expand button / full view's minimize button, via `anamanti-music-control` `display_*` actions), or voice (`music_screen` `fullscreen`/`compact` → Core-side persist + `screen` frame). Carried as `display_style` inside every `now_playing` snapshot — **no new frames, no FRB change**. Style-derived full screen yields to Core modes and to away mode (only shown while someone is present); minimizing/closing it switches the preference to compact. See [`MusicDisplayStylePlan.md`](./MusicDisplayStylePlan.md). **Superseded 2026-10-20 by the per-display row below.** |
| **Per-display music style (2026-10-20)** | The music widget is chosen **per display** instead of household-wide. Default: **full screen on the display the play request came from, compact on every other display** (music started outside any display — the Spotify app, the config page — is compact everywhere). Each display can switch itself for the current music (expand/minimize button, or `music_screen` `fullscreen`/`compact` spoken to it); that choice lasts until the music stops or a new `play` starts new music (a `resume` of paused music keeps it). The config page pins a display (Automatic / Small bar / Full screen, persisted as `music_display_pins`). Precedence: session choice > pin > automatic. Core-owned (`MusicDisplayRouter`, one per Core on `LlmFactory`); the Spotify/radio tools record the requesting display **before** issuing the play so the first push is already right. The display now stamps its existing `device_id` on `audio-start` and `anamanti-music-control` (top-level `data.device_id`) — **no new frames, no FRB change**. The old `music_display_style` setting is ignored. See [`MusicDisplayStylePlan.md`](./MusicDisplayStylePlan.md). |
| **Per-device photo rotation time (2026-10-19)** | The time between idle background photos is a **device-by-device** setting (user, 2026-10-19), not a Core/household one: `AppSettings.slideIntervalSecs` in the display's own `settings.json` (default **10 s** = the old fixed cadence, so existing devices are unchanged; clamped 3 s…10 min; amended same day: nothing over 10 min). Set on Settings → Display → Photos ("Change photo every", preset chips 5s/10s/15s/30s/1m/2m/5m/10m) and applied **live** via `SlideshowController.setInterval` (restarts the timer; no engine restart, no wire/Core change). See [`DisplayUI.md`](./DisplayUI.md) §1. |
| **Timer alarm + full-screen timers (2026-10-21)** | User, 2026-10-21. (1) **Full screen when set:** a newly started timer takes the screen in its big presentation right away, replacing the conversation panel mid-turn (`AssistantState.timerSpotlight`), until the user speaks again; full-screen modes still win (user chose this over making timers beat music/recipe/away mode). (2) **Louder, repeating alarm:** the bell is peak-normalised to 0.95 FS (~+8.7 dB) and the alarm (bell + the "Time's up for {name}" Piper voice, synthesized once and cached) **repeats every 5 s until turned off** — no auto-stop. A fired timer now stays registered as *ringing* (counts as running in the turn context, so "stop"/"cancel" reach it); repeats are skipped while a voice turn is in flight; a wake word still flushes the sound instantly. (3) **Turning it off:** the ringing card's **"Cancel timer"** button → new FRB `dismiss_timer(id)`; or by voice — an unlabeled cancel while a timer rings silences **only the ringing timers** (a second "cancel" clears the rest). No wire-protocol change. |
| **Named timers on the System-1 fast path (2026-10-21)** | Bug (user, 2026-10-21): named timers showed on the display as "Timer 1"/"Timer 2" because the System-1 `timer` fast path always sent `StartTimer{label: None}` — only System-2's `set_timer` tool carried the name. **Decision:** the fast path reads the name from the transcript (`system1::parse_timer_name`) and sends it as the label (reply: "Pasta timer set for 10 minutes."); when leftover words can't be read as a name it **defers to System-2** rather than dropping it. No wire/FRB/display change — the display already shows a non-empty label. See [`system1-fast-decisions.md`](./system1-fast-decisions.md). |
| **Cancelling one timer of several; no repeated answers (2026-12-06)** | Bugs (user, 2026-12-06): "cancel the egg timer" with three timers running turned all three off, and "how many timers are running?" was spoken twice. (1) **Timers are picked by id:** the System-2 `# Timers right now` block lists each timer as `id N: <name> (set for <length>): <time left>, <where>`, and `cancel_timer` / `adjust_timer` take `ids`, so the model works out which timers the user means (by name, length, display, time left, or several at once) and only those change. A request with no ids or label that would cancel or adjust **several countdowns** changes nothing and returns the list so the model asks which (turning off several *ringing* timers is still fine). (2) **System-1 only takes bare requests:** the `timer_cancel` fast path commits only when the words are a bare "stop/cancel the timer" (`is_bare_timer_cancel`, en/pt/fr filler) **and** it means the ringing timers or this display's only timer; anything else defers to System-2. `timer_query` defers when more than one timer exists, so "which timers are running?" gets the full list instead of one time left. (3) **No repeated answer:** when a rig round has already produced text and its only tool call is `end_conversation`, the turn ends there instead of running one more round, which used to say the answer again. See `TimersPlan.md`. |
| **Idle-screen chrome cleanup (2026-10-19)** | Display-only polish (user, 2026-10-19): the settings gear is **hidden unless the screen was touched AND no full-screen widget is displayed** (5 s reveal per touch; blocked only by the turn panel, a full-screen mode, or the big idle timers — amended same day: partial overlays like the compact music bar / listening ring must never block it); the "Say the wake word to begin" hint is removed; healthy-idle status is a **bare green dot** (no "Ready" label — Connecting/Processing/etc. still show as labeled pills); the idle time/weather is larger (time 50px, temp 32px). **Bottom-edge layout rule:** no bottom widget may ever cover the time/weather — the bottom edge is one Row (clock left, right-aligned bottom-widget slot in line with it); the compact music bar moved into that slot, and any future bottom widget goes there too. See [`DisplayUI.md`](./DisplayUI.md) §2. |
| **Music now-playing UI (2026-10-01)** | The display gets a **touch music UI** on top of the existing voice `spotify_control` (MusicPlan P6). The Core reads current playback + up-next (`SpotifyController::now_playing` over `GET /v1/me/player` + `/queue`) and a periodic `NowPlayingService` fans it out over a **new persistent `role="music"` channel** (`anamanti-music` `now_playing`/`dismiss` frames) — a twin of the ambient weather push, built on the shared `ChannelRegistry`; gated behind `music.enabled`, no-ops until Spotify is linked and while no display has the channel open (no idle Spotify calls), interval `music.nowplaying_refresh_secs` (default 5). The device renders a compact `MusicControlOverlay` (rides the ambient screen while a track plays), a full `NowPlayingView` (artwork + transport + volume), and a `NextUpView` queue list, folded from `AssistantState.music`. **On-screen controls are the first device→Core *action* uplink**: a short-lived **`anamanti-music-control`** request/response (play/pause→explicit `pause`/`resume`, `next`/`previous`/`volume`), reusing the tested control-frame path (`control::music_control_response`) rather than the per-turn socket or the persistent channel. It parses actions with the same `SpotifyCommand::transport` the `spotify_control` tool uses and reuses the `NowPlayingService`'s cached controller (one token cache for push + taps). The `anamanti-music*` frames live once in the shared `anamanti-protocol` crate; the device's music channel runs on the shared `wyoming::push_channel` driver (as notify/weather now do). Still control-only — no audio on the device. Full stack green (Core + device Rust unit tests, FRB regen, Flutter widget + controller tests). See [`MusicPlan.md`](./MusicPlan.md) §5 P6, [`DisplayUI.md`](./DisplayUI.md) §4b, [`architecture.md`](./architecture.md) §4. **Voice control (same date):** the music screen is drivable by voice, mirroring the recipe voice-nav pattern — a `music_screen` `VoiceTool` (`llm/rig/tools/display.rs`; show now-playing / up-next / close) → `DeviceAction::MusicScreen` → `anamanti-music` `screen` frame → `WakeWordEventKind.musicScreen` (target screen carried in `recipeAction`, like `fontAdjust`), plus a `DisplayContext::Music` block stamped on `audio-start` (`set_music_context`) so the LLM knows what's on the music screen and can answer "what's this song?". Playback-by-voice stays on `spotify_control`. A Core-pushed mode hides the music full screen so they never stack. |
| **Bilingual en + pt-BR (2026-10-19; implemented 2026-10-20)** | The household is **bilingual**: any turn may be English or Brazilian Portuguese. **Owner decisions:** (1) the **reply follows the language spoken on that turn**, using that language's Piper voice; (2) **keep the currently selected STT engine** (production: ElevenLabs Scribe v2 Realtime; bilingual via `secondary_languages` or auto-detect + `include_language_detection`, chosen by measurement; wyoming/whisper-rs also supported); (3) **keep the current memory embedder** (local nomic-embed-text-v1.5, no re-embedding; pt recall is measured, not changed); (4) **both languages must keep working**: English must not regress, and every phase is gated on English non-regression + pt parity. One **`TurnLang`** is resolved after STT (STT-detected language → text ID → tie-breaks: previous turn, speaker preference, default). It drives the prompt's language block, `tts_voices[lang]`, localized fast-path phrases + canned replies (new `lang/` module; fast paths try both languages), and provider `languageCode`s. Config `language{enabled,default}` + `tts_voices{}`; absent ⇒ byte-identical single-language behaviour (rollback). **System-1 will handle pt:** it is skipped for pt turns only in Phase 1, and Phase 2 (required) calibrates and enables it per intent. **2026-10-20 owner decisions:** (5) **the Display is left as is** — no Flutter l10n and no APK release; the chrome stays English, and only the streamed transcript/reply text appears in pt; (6) **weather display content + the ambient push stay English** (the spoken answer to a pt weather question is pt, per (1)); (7) memory facts are **stored as spoken**. No Wyoming wire change, so every phase is a Core-only deploy. **Status: implemented + validated end to end on a test Core (2026-10-20), not yet deployed.** Measured additions: ElevenLabs uses `language_code` + `secondary_languages` (auto-detect altered English); a short-phrase table + a function-word cross-check overrule a mislabelled engine report; whisper-rs reads the language from the existing encoder state (English +~9 ms); optional `tts_addrs` (one Piper per language — wyoming-piper holds one voice, a switch costs ~0.5–1 s); `system1::PT_BR_READY` = 9 intents calibrated on `jev` (weather not yet). **Open:** cross-language memory recall on the kept nomic embedder is weak (en↔pt recall@3 6/12 and 2/12). See [`BilingualPlan.md`](./BilingualPlan.md) §8–§9. |
| **Tap an Up Next track to jump to it (2026-10-21)** | Each row of the display's `NextUpView` is tappable: it sends the existing `anamanti-music-control` with a new action **`skip_to`** and the row's 0-based index as `value` (no new frame or FRB field), then returns to the now-playing view. **Core:** `SpotifyCommand::SkipTo { index }` re-reads `/me/player/queue` + `/me/player` concurrently (so a stale tap past the end errors instead of mis-jumping, and to get the track's URI + name). **Fast path:** when an **album or playlist** context is playing, one `PUT /me/player/play` with `{context_uri, offset:{uri}}` jumps straight to the track and keeps the rest of the context after it. **Fallback:** an artist/no context (Spotify rejects `offset` there) or a failed offset play (e.g. a user-queued track not in the context) → `POST /me/player/next` **`index + 1` times**, in order (bounded by `QUEUE_LIMIT` = 20). **Rejected: playing the track by name/URI alone** (`uris:[…]`) — one call, but it replaces the context so everything after the track is lost, and a name search can pick a different recording. Known nuance of the fast path: user-queued tracks *ahead* of the target aren't consumed (they still play next), unlike skipping. While radio plays `skip_to` is refused (radio has no queue; never skips Spotify underneath). |
| **Anamanti Companion phone app (scaffolded 2026-10-21; v1 2026-10-22)** | New top-level `anamanti-companion/`: an **Android + iOS** Flutter app wrapped around a Rust core (FRB v2.11.1 + cargokit, same split as the Display). It is a **scaled-back display** with no audio, wake word, or TTS. It connects to the Core for **admin tasks**, a **pipeline view**, and **on-screen state such as timers**. Ids: Dart `anamanti_companion`, crate `rust_lib_anamanti_companion`, Android `com.anamanti.anamanti_companion`, iOS `com.anamanti.anamantiCompanion`. `anamanti-protocol` is a path dependency (frame types are never copied). It follows the same locked rules: mDNS `role=core` discovery only, no IP fallback, Rust owns sockets, bindings are generated. **v1 scope (owner, 2026-10-21):** memories (list, delete one, clear all, like the Display), music now playing (read-only), the admin Overview page (system status + pipeline), **timers on every display**, and **home network only**. **Pipeline status comes through the web APIs.** **Built (2026-10-22):** **(1) Core:** a second, LAN HTTP listener, the **Companion API** (`companion_addr`, default `0.0.0.0:8740`, `off` disables; port in the mDNS TXT record as `companion_port`). It serves only `/overview.json`, `/music/nowplaying.json` and the new `/timers.json`, GET only, and refuses any request carrying `Origin`. The loopback admin console is unchanged. **No auth (owner decision 2026-10-22):** it is read-only, and the Wyoming port already accepts memory deletes from the LAN. Pairing must come before any HTTP write. **(2) Protocol + Display:** a new device → Core `anamanti-timers` frame (`ReportedTimer {id, label, duration_secs, remaining_secs, ringing}`, the full list). It is sent up the notify channel after the hello and on every timer change. The Core mirrors it per display in `timer::DisplayTimers`, dropping a display when its channel closes. Displays still own their timers. Both Core and Display read loops on the notify channel are now cancellation-safe. **(3) Companion:** memories list/delete/clear over the existing Wyoming memory frames; Status, Now playing and Timers from the Companion API. **Deploy:** the Core and Display must be redeployed together for timers to appear; an older Display simply reports none. |
| **Always-on, on-device wake-word trace (2026-11-01)** | A missed wake word leaves no event and never reaches the Core, and logcat is a small rolling buffer, so "it missed earlier" could not be diagnosed after the fact. The device now keeps its own trace (`rust/src/engine/wake_trace.rs`): one summary line a second from the engine loop (mic samples, exact-zero samples, RMS, peak + smoothed score, threshold, longest detector pass, ring backlog, turn state) plus events (detections, touches, screen on/off, activity lifecycle, window focus, mic start/stop/read errors, Android silencing the client). **Decisions:** numbers only, never audio or transcripts; always on, no setting; on the device, not the Core, because a miss produces no turn and the network may be part of the failure; two 5 MB rotating files, about a day; a dedicated writer thread fed by `try_send`, so a slow disk drops lines (`dropped=`) and never stalls the wake-word loop; stored in app-external storage because a release build's private files can't be read over adb. OS events cross from Kotlin as integer codes (`MicBridge.nativeTraceEvent`), keeping free text out of the file. Read it with `adb pull`, or Settings → Audio Diagnostics → Wake log. Guide: `wakeword-tuning-guide.md`. |
| **Spotify device renamed + voice reclaims it (2026-11-23)** | The librespot Connect device is now **"Spotify Home"** (was "Ambient"): `devicename=Spotify%20Home` in `snapserver.conf`, and the `spotify.device_name` / `music.spotify_device_name` defaults. **Owner decision:** other household accounts may still cast to it, but a **voice request takes it back**. Cause found live: casting signs librespot in to the caster's account and its cache keeps that login, so the device vanished from the Core's (`brendonp1`) device list for weeks after one cast from another account on 2026-10-30. The Core now pins a copy of librespot's credentials whenever they are its own account's, and when a command can't find the device it restores them and restarts librespot (snapserver respawns it), then waits up to 15 s and retries (`music/librespot.rs`, `SpotifyWebApi::device_id`). Only with `music.players_in_snapserver`. Until the first pin, a miss tells the user to pick the speaker once in their own Spotify app. See [`MusicPlan.md`](./MusicPlan.md) §6. |
| **Spotify device renamed again (2026-11-24)** | **Owner decision:** the librespot Connect device is now **"Home Speakers"** (was "Spotify Home"): `devicename=Home%20Speakers` in `snapserver.conf` and the same defaults. A deployed install also needs its `snapserver.conf` and any stored `spotify.device_name` updated; librespot keeps its login across the rename. Spotify API error bodies are now included in the Core's error text (`http::send_ok`), so a 403 says why (a 403 on every call from 11:41–14:21 UTC that day went unexplained because the body was dropped). |
| **Bedroom: clock face + sleep hours + room mode (2026-12-09, issue #211)** | **Room mode:** a per-display setting Kitchen (default) / Office / Bedroom (Settings → Device → Connection). Picking a room applies its defaults (Bedroom = Clock idle screen + sleep hours on); it is sent as the **optional** `room_mode` field of the notify `anamanti-hello` (omitted when empty, so old Cores/displays interoperate) and the Core keeps it on `ConnectedDevice` (`devices_in_room`) for the alarm clock (#212). **Clock face:** Display → Photos → Idle screen = Photos / Clock / Photos by day, clock by night (the night hours). It shows time, date and status icons — next alarm (slot for #212), current temperature (ambient weather push), next calendar event within 3 h (new `anamanti-agenda` frame on the ambient `role=weather` channel, pushed every 5 min when a web calendar is configured); empty slots hide. **Sleep hours:** per display, over the **same Night hours window** as the covered-camera schedule (one window, not two), whether or not the camera is covered. Blackout (default) or Dim red clock; camera motion ignored; a touch shows a very dim clock for 10 s; a ringing timer/alarm lights the screen; a voice turn shows at the dim peek level with the listening ring hidden (there is no audible listening chime today); banners held and shown after (since #213 by the Core's DND hold, not the display); reply voice at gain 0.35 (new playback reply gain, bells unaffected); a 3-minute eased **sunrise** fade at the end. Reusable APIs: `AssistantController.inSleepHours` / `AssistantState.sleepActive` (#213 DND), `ScreenBrightnessController.startSunrise` (#212). **Darkness:** `FLAG_KEEP_SCREEN_ON` stays (a sleeping screen loses the mic), so blackout = window brightness 0.0 + an all-black frame; measured on the Echo Show (#206, `TouchToTalkPlan.md`): the window override 0.0 reads back as backlight step 1/255, the lowest an app can reach while the touch panel stays awake, so the LCD still glows faintly. Also: a ringing timer now wakes the screen at any time of day (`alarmRinging` in `screenAwake`). |
| **Touch to talk + per-display wake-word switch (2026-12-09, issue #206)** | Long-press anywhere (or the mic button beside the gear; or any tap while a reply is audible = barge-in) starts a turn through the **same** engine path as a wake detection (`start_touch_turn` → `Network::on_wake_word(WakeSource::Touch)`). The `audio-start` gains an optional `wake: "word"|"touch"` (none on follow-ups); the Core records it as `timing.wake` (Conversations chip). Per-display **Listen for the wake word**: Always on / Off (touch only) / Off during meetings / Off during sleep hours (room defaults: Kitchen always, Office meetings, **Bedroom touch only at all hours** — changed after 1.0.36 from "off during sleep hours" when a Bedroom display false-woke on afternoon room talk; a 1.0.36 settings file still on that default is upgraded once via `settingsVersion`, see `DisplayModes.md` §2; *Off (touch only)* stays off even while an alarm rings). Off = **no wake-word inference at all** (`set_wake_word_listening`), mic keeps capturing. Meetings: `AssistantState.inMeeting`, filled by #213 (the manual toggle, or a calendar event happening now where calendar events count). Mic state from `mic_silenced` / `AudioManager.isMicrophoneMute` / the Echo Show `amazon-gating` sysfs `state`; the crown's Mute button is a hardware gate whose input event is `KEY_POWER`, never `KEYCODE_MUTE` (spike in `TouchToTalkPlan.md`). |
| **In the dark: turn screen and mic off (2026-12-09, issue #206)** | Per-display switch under Settings → Display → Night → Sleep hours (`AppSettings.sleepDarkOff`; on by default in the Bedroom room and for older saved bedroom settings; only with the Blackout look). During sleep hours with Blackout, once the room is dark (`AssistantState.lightsOut`: the camera lux sensor, or the night window for a covered camera on the schedule) the display **closes the microphone**, not just the wake word: `micPaused` → `set_mic_paused` (FRB, sync, global). The engine only closes capture while idle (no turn, touch request or wake-word practice) and reopens it itself for a touch request or a turn (`engine/mic_pause.rs`); 3 failed reopens in a row restart the engine. A touch reopens it on pointer-down as the peek clock shows, so press-and-hold still talks; a ringing alarm lights the screen and reopens it. **Backlight:** measured, an installed app can't switch it fully off and keep touch: the darkest is step 1/255 (Android reserves 0 for display-off, which suspends the `fts_ts` touch panel; the sysfs node is `system`-only). A truly-off backlight needs the ROM (`TODO.md`). Details in `TouchToTalkPlan.md`. |
| **Touch to stop listening (2026-12-23)** | **Owner request:** "a touch of the screen while the listening circle shows stops listening". While the display is listening (`AssistantState.listening`: wake word, touch or follow-up listen, through end-of-speech), a **single tap anywhere** on the ambient screen calls the new sync FRB `stop_listening()` (`AssistantController.stopListening`, `AmbientScreen.onStopListening`): the engine flushes playback, sends `anamanti-interrupt` and closes the turn socket with **no barge-in restart and no follow-up**; the controller sets the phase to idle so the ring goes at once. The Core sees the device close mid-listen and drops the turn (`Listen::DeviceClosed` → `TurnOutcome::Disconnected`). **Device acknowledgement handshake (Core):** once the Core's VAD has finalized STT it no longer reads the device, so a tap before the transcript returned still let fast paths/the LLM act. Now, after relaying the transcript, the Core waits briefly (`DEVICE_ACK_TIMEOUT`, ≈500 ms cap) for the device's `audio-stop` (every display already sends it on the transcript, STREAMING→SPEAKING): `DeviceAck::Kept` proceeds; `Stopped` (an `anamanti-interrupt` or a closed socket) drops the turn as `Disconnected` before the memory command, alarm/HA/camera fast paths, System-1 or the LLM; `NoAck` (a client that never acks) proceeds after the cap (`confirm_device_kept_turn`, `orchestrator/vad_loop.rs`, called right after `Listen::Heard`). No new wire frame. **Tap precedence:** reply audible → barge-in (unchanged); else listening → stop; long-press still starts a turn. Applies with the ring hidden too (ring off in settings, sleep hours); the "Stopped listening" note does not show in sleep hours. **Deploy:** Core + displays (an old Core works with new displays but keeps the race). See `TouchToTalkPlan.md`. |
| **Alarm clock (2026-12-09, issue #212)** | Built on the timer design (`TimersPlan.md` § Alarms): the Core owns one household list (time of day + repeat days, saved with the timers), every display gets it on the `role=timers` channel (`anamanti-alarms`), and the display that rings an alarm schedules it itself from a list saved on the device, so it rings with the Core off and after a reboot. **One rule on both sides:** next occurrence, ring/snooze/stop state machine and DST handling live in `anamanti-protocol/src/alarm.rs` (`chrono`; a skipped local time rings at the next valid instant, a repeated one once). **Where:** the named display, else this display if it is the bedroom, else the Bedroom display (rooms from #211's notify hello), else this one; the reply says which. **Ringing:** built-in Bell/Chime/Beeps ramped up over 45 s, or "Play my music" (Spotify resume or the radio on the household speakers; the Bell after 10 s without it); full volume in sleep hours; rings at most 30 min. **Ringing screen:** a big Snooze (a slap anywhere snoozes), Stop needs a 1 s hold or a swipe; a repeating alarm keeps its next day. **Voice:** snooze/stop is a zero-model fast path (en/pt/fr) ahead of HA and System-1, System-1 stop-ladder rung 1 is live; `set_alarm` / `list_alarms` / `cancel_alarm` / `skip_next_alarm` / `pause_alarms_until` tools. **Optional:** a sunrise from 10 min before, and a templated morning briefing after a stop (weather, the first calendar items, today's timers and alarms; no LLM). Managed on the display (Settings → Household → Alarms, or the clock face's alarm), the admin page (Music & Devices → Alarms & timers) and readable in the Companion `/timers.json`. |
| **Do not disturb, per display (2026-12-09, issue #213)** | **Inputs, combined in one place** (`lib/src/engine/dnd.dart` → `AssistantState.dnd`): the manual setting (touch — the moon button beside the gear, Settings → Display → Do not disturb — or voice "do not disturb for two hours"), sleep hours (#211), a meeting (the "I'm in a meeting" toggle, or a household calendar event happening now where calendar events count — on by default in the **Office** room; this fills #206's meeting hook, so *Off during meetings* works) and the household **quiet time** set on the Core (admin page or voice; every display). **Rule** (first match wins): manual ON → DND; quiet time → DND (a display's manual off doesn't end it); else manual wins over the schedule — manual ON until its end or until turned off, manual OFF until the schedule next changes (off during sleep hours = off until they end); else DND during sleep hours or a meeting. **The Core is the source of truth for routing:** optional `dnd` on the notify `anamanti-hello` + `anamanti-dnd-update`; `NotificationService` holds non-`alert` pushes for a display in DND (saved to `dnd_path`, survives a restart) and sends one "While you were busy: N notifications" summary (expandable `items`) when DND ends; **`alert` always gets through** and wakes the screen, even in sleep hours. Routing is serialized (no push is stranded by a racing DND change), the Core applies the quiet time itself at once, an undelivered summary is requeued, and held items expire after 7 days (review #226). This replaces #211's display-side banner hold (one rule, on the Core). On the display: timer/alarm **sound** still plays, a timer's spoken "Time's up" is skipped, and so is the alarm's optional morning briefing unless the DND is only sleep hours (the alarm ended the night; the Core asks `DndService::speech_gate_after_alarm` first; reviews #228, #229); the wake word follows only its own setting. Anything spoken unprompted — the briefing now, spoken pushes and announcements (#214) later — must call `DndService::speech_gate` (refusal "Office is in do-not-disturb." in en/pt-BR/fr-CA). The full meeting UX (#207) stays out of scope. Design: architecture.md §4 *Do not disturb*. |
| **Custom wake words + upstream feature framing (2026-11-29)** | **Owner decisions:** a household creates its own wake word (ours: "Okay Brutus") entirely in the app.<br>• **Display:** the Settings → Wake word → Custom wake words wizard does guided takes (30 per person, each checked on the device), prompted near-misses, a minute of talk and a minute of room noise. All of it uses the existing capture tap (`engine/sample_recorder.rs`); no second audio path.<br>• **Core:** `wakeword::Studio` trains openWakeWord's classifier head in **pure Rust** on the frozen feature models: hand-written backprop, hard-example mining, an exported opset-13 ONNX that is self-tested through tract.<br>• **Voices and data:** synthetic voices are **Piper only**, from a separate studio Piper on :10210 (ElevenLabs excluded: its Prohibited Use Policy §12 forbids training on its output). Negatives are local by default; the ACAV100M slice is an **opt-in download** under CC BY-NC-SA.<br>• **Delivery:** the household's choice is pushed over a new `role="wakeword"` channel, and following displays download (sha256-checked), switch and take the model's thresholds.<br>• **Framing fix:** the display's detector fed mel chunks without upstream's 480-sample context (5 frames/chunk instead of 8) and ended windows mid-chunk; stock `hey_jarvis` scored a mean 0.70 vs 0.999 on 60 Piper takes. It now uses upstream framing, pinned to the Core by a shared fixture.<br>• **Near-misses:** recordings of household voices saying near-misses removed the minimal-pair false wakes in stand-in tests. Calibration is still being tuned. |

---

## 1. System Architecture

```
[ Echo Show 8 (LineageOS) ]                         [ M4 Mac Mini (Wyoming host) ]
┌──────────────────────────┐                        ┌─────────────────────────────┐
│  Flutter UI Layer        │                        │  Wyoming STT (Whisper/CoreML)│
│  (Ambient screen, live   │                        │            │                │
│   transcript, reply text)│                        │            ▼                │
└───────────▲──────────────┘                        │  LLM backend                │
            │ FRB v2 streams / callbacks            │  (pluggable: Ollama / API)  │
┌───────────▼──────────────┐                        │            │                │
│  Rust System Engine      │ ── TCP (Wyoming) ────► │            ▼                │
│  • cpal/oboe capture     │ ◄── transcript ─────── │  Wyoming TTS (Piper)        │
│  • openWakeWord (tract)  │ ◄── synthesize audio ─ │                             │
│  • Wyoming client        │                        └─────────────────────────────┘
│  • cpal/oboe playback    │
└──────────────────────────┘
        ▲ mDNS discovery of _wyoming._tcp on the LAN
```

**End-to-end flow:** idle listening → wake word fires on-device → open Wyoming
socket → stream 16 kHz PCM → receive live `transcript` events (render on screen)
→ silence detected → LLM produces a reply (streamed tokens rendered as text) →
Piper synthesizes speech → audio frames stream back → Rust plays them through the
Echo Show speakers → return to idle.

---

## 2. Technical Stack

- **Frontend:** Flutter — always-on landscape layout, smooth live text rendering,
  simple image/status grids, tuned for the 8-inch display.
- **Systems layer:** Rust cross-compiled for Android. **The Echo Show 8 (`crown`)
  LineageOS build is 32-bit**, so the device target is `armv7-linux-androideabi`
  (armeabi-v7a), not `aarch64` — see Phase 1 ABI note in §3.
- **Interop:** `flutter_rust_bridge` v2 (FRB) — zero-copy Dart↔Rust data flow,
  generated stream sinks and callbacks.
- **Audio capture + playback:** `cpal` crate on the native Android `oboe-shared`
  backend (16 kHz, mono, 16-bit PCM for capture; playback of returned TTS frames).
- **Local wake word:** `tract-onnx` executing an **openWakeWord** `.onnx` model,
  fully offline in a low-overhead Rust thread.
- **Transport:** **Wyoming Protocol** over async `tokio` TCP.
- **Discovery:** mDNS / Zeroconf (`_wyoming._tcp`) to locate the Mac Mini.
- **Mac Mini services:** Wyoming STT (Whisper / CoreML) → pluggable LLM
  Anamanti Core → Wyoming TTS (Piper).

---

## 3. Implementation Phases

### Phase 1 — Workspace Setup & Cross-Compilation ✅ (implemented 2026-09-15)
- Unified monorepo: `/lib` (Flutter) and `/rust` (systems layer). **Done** —
  Flutter app scaffolded (`anamanti_display`, Android-only), FRB v2 integrated via
  `flutter_rust_bridge_codegen integrate` (adds `/rust` cdylib + `rust_builder`
  cargokit plugin).
- Configure `flutter_rust_bridge_codegen` to watch and generate JNI bindings.
  **Done** — `flutter_rust_bridge.yaml` (`rust_input: crate::api`, output
  `lib/src/rust`). Hello-world API in `rust/src/api/engine.rs` (`engine_greeting`,
  `engine_version`); regenerate with `flutter_rust_bridge_codegen generate`.
- Install the NDK target: `rustup target add aarch64-linux-android`. **Done.**
- Validate a hello-world cross-compile onto the LineageOS target via `adb`.
  **Done and verified on real hardware.** Built, installed, and launched on the
  physical Echo Show 8; the on-screen greeting text is returned by the Rust engine
  over the FRB bridge (`android/arm`). Deploy command:
  `adb install -r build/app/outputs/flutter-apk/app-release.apk`.

> **⚠️ ABI correction (measured on-device):** the plan originally assumed
> **`aarch64-linux-android`**, but the real Echo Show 8 (`crown`) LineageOS build
> is **32-bit only** — `ro.product.cpu.abilist = armeabi-v7a,armeabi`, empty
> `abilist64`, **Android 11 (SDK 30)**. An arm64 APK fails to install with
> `INSTALL_FAILED_NO_MATCHING_ABIS`. **The real device target is
> `armv7-linux-androideabi` (armeabi-v7a).** Build with `flutter build apk
> --release --target-platform android-arm` (`rustup target add
> armv7-linux-androideabi`). Keep arm64 only for any future 64-bit device.

> **Toolchain pin (decision):** `flutter create` (Flutter 3.44) scaffolded
> **Gradle 9.1 / AGP 9.0**, but the bundled cargokit Gradle plugin uses the
> legacy AGP variant API + `project.exec` that Gradle 9 removed. Pinned
> `android/settings.gradle.kts` to **AGP 8.7.3 / Kotlin 2.1.0** and the wrapper to
> **Gradle 8.11.1**. Revisit if/when cargokit ships AGP-9 support. NDK in use:
> `28.2.13676358`; Rust `1.94.0`; FRB `2.11.1`.

### Phase 2 — Native Audio & Local Inference (Rust) ✅ (implemented 2026-09-15)
- Initialize `cpal` to pull raw 16 kHz / mono / 16-bit PCM from the mic array.
  **Done** — `rust/src/audio/capture.rs` opens the default input device, downmixes
  interleaved frames to mono `i16` in the (allocation-free) real-time callback,
  and pushes into the ring buffer. Device-native rate is preserved on capture and
  converted to 16 kHz downstream by a linear resampler (`audio/resample.rs`), since
  mic arrays rarely deliver exactly 16 kHz. Requires `RECORD_AUDIO` (added to the
  Android manifest) + the microphone feature.
- Feed the buffer stream through a pre-allocated ring buffer. **Done** —
  `rust/src/audio/ring_buffer.rs` wraps a single-producer/single-consumer
  `ringbuf::HeapRb` (allocated once, ~2 s at 48 kHz) so the RT capture callback and
  the inference loop exchange samples with only atomic index updates — no locks, no
  per-frame heap churn.
- Integrate `tract-onnx` + openWakeWord to score wake-word confidence continuously.
  **Done** — `rust/src/wakeword/detector.rs` runs the full openWakeWord 3-model
  chain on `tract-onnx`: melspectrogram (fixed 1280-sample chunks → 32-bin mel
  frames, `mel/10 + 2`) → feature/embedding (sliding 76-frame window, 8-frame hop →
  96-d embedding) → classifier (last 16 embeddings → confidence). Feeding fixed
  chunks gives every model a concrete input shape so `tract` fully optimizes the
  graph; rolling state is carried across calls for continuous streaming scoring.
- Keep evaluation fully offline in a low-overhead thread loop to respect the 1 GB
  RAM limit. **Done** — `rust/src/engine/mod.rs` owns one background thread that
  holds the `cpal` stream (which is `!Send`) and runs the drain→resample→score
  loop off the RT path. A process-wide start/stop lifecycle is exposed over FRB
  (`start_wake_word_engine` returns a `Stream<WakeWordEvent>`; `stop_wake_word_engine`,
  `is_wake_word_engine_running`). If the model files are absent the engine degrades
  to a capture-only mode that emits RMS levels, so the capture→ring→resample path
  stays observable. Verified on the host via `cargo check`/`cargo clippy` (clean)
  and a release `android-arm` APK cross-compile.

> **Backend note (measured):** the locked decision was "`cpal` on the `oboe`
> backend". The pinned `cpal` 0.18 no longer uses `oboe` — on Android it drives
> the NDK's **AAudio** input directly (via the `ndk` crate). This still honors the
> locked decision's intent (Rust `cpal` is the single audio layer that owns
> capture + playback); only the underlying Android backend changed from oboe →
> AAudio. No app-visible difference. **Consequence:** `cpal` links the NDK
> `-laaudio` library, which exists only at **API level ≥ 26**, so the app's
> `minSdk` was raised to **26** (`android/app/build.gradle.kts`); cargokit
> cross-compiles the Rust `.so` at `minSdk`, and a lower value fails to link with
> `unable to find library -laaudio`. The Echo Show 8 runs Android 11 (SDK 30), so
> 26 is a safe floor.

> **Dep note:** bumped `cc` (build-dependency, transitive via `tract-linalg`) from
> the Phase-1-locked `1.0.83` to `1.4.6`; `tract-linalg` 0.23.7's build script
> calls `cc`'s `cargo_warnings`, which the older `cc` predates. FRB event types use
> a flat struct + unit-only-enum tag (not a data-carrying enum) to avoid pulling
> the Dart `freezed` codegen dependency into the app.

### Phase 3 — Wyoming Client Core Logic (Rust) ✅ (implemented 2026-09-15)
- mDNS discovery of `_wyoming._tcp`; cache the resolved host/port. **Done** —
  `rust/src/wyoming/discovery.rs` browses `_wyoming._tcp.local.` via `mdns-sd`,
  returns the first resolved `WyomingEndpoint` (address/port/hostname) within a
  timeout, and always tears the daemon down. An `EndpointCache` holds the
  last-known host; `resolve()` prefers a fresh browse and falls back to the cache
  when the browse times out (the plan's "cached fallback"; full reconnect/back-off
  is Phase 5). No static IP is ever configured.
- Connection-state struct over `tokio::net::TcpStream`. **Done** —
  `rust/src/wyoming/client.rs` `WyomingConnection` owns the split buffered
  read/write halves plus the PCM format, sets `TCP_NODELAY`, and exposes
  `send_audio_start`/`send_chunk`/`send_audio_stop`/`read_event`. It is generic
  over the IO so the turn driver is testable against an in-memory duplex.
- **State machine.** **Done** — `rust/src/wyoming/state.rs` is a *pure* transition
  function (`Idle → Triggered → Streaming → Closing → Idle`; the plan's
  "Silence/Timeout" is `Closing`). Keeping it side-effect-free makes the whole turn
  lifecycle exhaustively unit-testable. The async driver `client::run_turn` binds
  it to a socket: on connect it sends `audio-start`, streams PCM pulled from an
  mpsc channel as `audio-chunk`s, and reads events back; a server `transcript`
  (server-side VAD's end-of-speech) or an idle timeout drives `audio-stop` +
  teardown.
- **Wire format.** **Done** — `rust/src/wyoming/protocol.rs` encodes/decodes the
  Wyoming framing (newline-delimited JSON header + length-prefixed `data` block +
  binary `payload`), matching the reference `rhasspy/wyoming` implementation so we
  interoperate with off-the-shelf servers (Phase 4).
- **Engine integration.** **Done** — `rust/src/engine/net.rs` bridges the `!Send`
  capture thread to the async client: a single-worker tokio runtime spawns a turn
  task on wake-word detection, and the inference loop forwards resampled 16 kHz PCM
  to it over a bounded channel (drops on overflow — never blocks the RT path).
  Turn progress surfaces to Dart as new `WakeWordEvent` kinds (`Connecting`,
  `Streaming`, `Transcript`, `Disconnected`).
- Wake-word evaluation keeps running **during** a turn (full-duplex). AEC is
  deferred for v1; the interim mitigation is wired here as a configurable
  `active_threshold` — the engine requires a higher wake-word confidence (never
  below the idle `threshold`) whenever a turn is active. **Done.**
- Verified: `cargo test` (25 tests: protocol round-trips, state-machine
  transitions, discovery cache fallback, a duplex mock-server turn, an idle
  timeout, and a real-`TcpStream` loopback dial), `cargo clippy -- -D warnings`
  (clean), `dart analyze` (clean after FRB regen), and a release `android-arm`
  APK cross-compile (25.5 MB) — so `tokio` + `mdns-sd` + `serde` all link on the
  32-bit device target.

> **Dep note (Phase 3):** added `tokio` (rt-multi-thread/net/io-util/sync/time/
> macros), `serde`+`serde_json` (Wyoming JSON framing), and `mdns-sd` 0.11
> (`_wyoming._tcp` discovery). `tokio` was already transitively present via FRB, so
> this only promotes it to a direct dependency. The Wyoming networking uses one
> worker thread to stay light on the ~1 GB budget. `minSdk` is unchanged (still 26,
> set in Phase 2); none of the new crates raise the floor.

### Phase 4 — Assistant Pipeline (Mac Mini) ✅ (implemented 2026-09-15)
Implemented as a new standalone Rust crate in `/mac` (`anamanti_core`,
binary `anamanti-core`) — the "brain". It is a Wyoming **server** to the
Echo Show and a Wyoming **client** to the downstream Whisper (STT) and Piper (TTS)
services, inserting the pluggable LLM + persistent memory between them.
- Wyoming STT (Whisper/CoreML) with **server-side VAD** emits the final transcript.
  **Done** — `anamanti-core/src/wyoming/stt.rs` (`SttSession`) opens a `transcribe` +
  `audio-start` stream to the Whisper service, forwards the device's PCM, and waits
  for the server's `transcript` (server-side VAD end-of-speech) before sending
  `audio-stop`. The Anamanti Core relays that transcript back to the device.
- **Pluggable LLM backend** consumes the transcript, streams reply tokens.
  **Done** — `anamanti-core/src/llm/` defines the `LlmBackend` trait
  (`respond(turn) -> ReplyStream` of reply-token fragments) with three config-
  selected implementations: local `ollama` (streaming NDJSON `/api/chat`), cloud
  `anthropic` (Claude Messages API over SSE via raw HTTP — Rust has no official
  Anthropic SDK), and an offline `mock` echo backend. The pipeline only ever holds
  a `dyn LlmBackend`, so backends swap without touching the turn logic.
- **Persistent memory store** (**SQLite** on the Mac) supplies context and records
  facts/preferences across sessions; feeds the LLM prompt. Policy: **explicit +
  inferred**. **Done** — `anamanti-core/src/memory/` is a `rusqlite` (bundled SQLite) store
  with an **FTS5** index. `parse_command` handles voice "remember…"/"forget…"/
  "forget that" (applied directly with a spoken confirmation, skipping the LLM);
  `infer_memories` auto-extracts facts/prefs from ordinary turns with deterministic
  heuristics (no embedding model, no extra LLM pass in v1). Relevant entries are
  FTS-searched each turn and injected into the LLM system prompt. `list`/`delete`/
  `forget_*`/`clear` back the settings UI (Phase 6).
- Wyoming TTS (Piper) synthesizes the reply into audio frames. **Done** —
  `anamanti-core/src/wyoming/tts.rs` (`TtsSession`) sends one `synthesize` request and reads
  back the `audio-start` → `audio-chunk`… → `audio-stop` stream.
- Frames stream back to the Echo Show over the Wyoming socket. **Done** —
  `anamanti-core/src/orchestrator.rs` (`Pipeline::run_turn`) drives the full turn and relays
  each TTS frame to the device (a device that closed early — Phase-3 clients end on
  the transcript — is tolerated, not an error). `anamanti-core/src/server.rs` accepts device
  connections and `anamanti-core/src/discovery.rs` advertises `_wyoming._tcp` over mDNS so the
  device discovers the host with no hardcoded IP (symmetric with the Phase-3 browse).
- Verified: `cargo test` (28 tests: Wyoming codec round-trips, STT/TTS session
  framing, Ollama-NDJSON + Claude-SSE stream parsing against loopback HTTP servers,
  memory FTS/commands/inference, and three full-pipeline integration tests that
  drive a mock device + mock Whisper/Piper through the real `Pipeline`),
  `cargo clippy --all-targets -- -D warnings` (clean), `cargo fmt --check` (clean),
  and a `--release` build of the `anamanti-core` binary.

> **Config note (Phase 4):** the Anamanti Core is environment-driven
> (`anamanti-core/src/config.rs`). `ANAMANTI_LLM_BACKEND=ollama|anthropic|openai|mock` selects
> the backend (default `ollama`, model `llama3.2`; `anthropic` needs
> `ANTHROPIC_API_KEY`, default model `claude-opus-5`; `openai` needs `OPENAI_API_KEY`,
> default model `gpt-4o-mini`, via `ANAMANTI_OPENAI_MODEL`/`ANAMANTI_OPENAI_MAX_TOKENS`;
> small `max_tokens` for spoken replies).
> `ANAMANTI_STT_ADDR` / `ANAMANTI_TTS_ADDR` point at the Whisper (10300) and Piper
> (10200) Wyoming servers, and the host advertises `_wyoming._tcp` on
> `ANAMANTI_BIND_ADDR` (default `0.0.0.0:10700`). Whisper and Piper themselves are
> **off-the-shelf Wyoming servers** (rhasspy ecosystem); the Anamanti Core is a
> client to them, not a reimplementation.

> **Dep note (Phase 4):** a host-only crate, independent of the device `/rust`
> crate (which is an Android `cdylib` linking `cpal`/`tract`/JNI and cannot be
> shared as a library on the Mac). Uses `tokio`, `serde`/`serde_json`, `reqwest`
> (rustls-tls; NDJSON + SSE streaming), `rusqlite` (bundled SQLite + FTS5),
> `mdns-sd` (advertise), `async-trait`/`async-stream`/`futures-util`, and
> `env_logger`. The Wyoming wire codec is re-implemented in `anamanti-core/src/wyoming/
> protocol.rs` (kept byte-identical to the device's, guarded by round-trip tests)
> rather than shared across the two crates.

### Phase 5 — Reactive UI & Playback (Flutter + Rust) ✅ (implemented 2026-09-15)
- Dart screen state consumes FRB `StreamSink` events (transcript + reply tokens).
  **Done** — `lib/src/engine/assistant_controller.dart` folds the single
  `Stream<WakeWordEvent>` into an observable `AssistantState` (phase, transcript,
  streamed reply, connection status). The engine stream is **injected** so
  widget tests drive synthetic events with no native `.so`.
- Modular responsive 8-inch layout; smooth token-by-token rendering. **Done** —
  `lib/src/ui/`: `ambient_screen.dart` (layered slideshow + scrim + conversation +
  clock + status), `conversation_view.dart` (transcript/reply bubbles with a
  streaming caret, reading-column capped for the 8-inch display),
  `status_indicator.dart`. Reply tokens accumulate into the reply bubble as they
  arrive (`WakeWordEventKind::ReplyToken`). The reply text stays on screen for as
  long as the audio is being read aloud: the device relays audio faster than
  real-time, so the turn returns to idle while the playback ring is still draining;
  Rust tracks ring occupancy (`PlaybackSink::pending()`) and emits a UI-only
  `SpeakingDone` when it empties (or a barge-in flushes it), which is when the UI
  removes the text (`AssistantState.audioPlaying` / `displayActive`).
- **Idle ambient screen:** photo slideshow from a chosen Google Photos/Drive folder
  (**on-device OAuth**). Slideshow keeps running when disconnected. **Done** —
  `lib/src/slideshow/photo_source.dart`: a pluggable `PhotoSource`
  (`LocalPhotoSource` offline ambient gradients + `GooglePhotoSource` seam for the
  Phase-6 on-device OAuth folder picker) driven by a timer-based
  `SlideshowController` that is fully decoupled from connectivity and falls back to
  local imagery if the source fails. *(Per Plan §4, the real Google consent flow +
  folder picker land in the Phase-6 settings screen; the slideshow talks to the
  `GooglePhotoSource` seam.)*
- **Resilience:** auto-reconnect with backoff via mDNS + a subtle **disconnected**
  status indicator; wake words queue until reconnected. **Done** — the controller
  restarts capture with exponential backoff on a fatal engine error/stop (the
  engine-side half); the network-side half is the Rust turn's per-attempt mDNS
  re-discovery + cached fallback. A `disconnected` reason other than "turn
  complete" flags the subtle **Offline** chip while the slideshow keeps running.
- Rust (`cpal`) plays returned TTS audio frames through the speakers. **Done** —
  `rust/src/audio/playback.rs` opens the default output device (AAudio on-device),
  resamples each TTS `audio-chunk` to the output rate, fans mono → N channels, and
  feeds a lock-free ring the RT output callback drains (silence on underrun). The
  `!Send` output stream lives on the engine thread beside capture; the `Send`
  `PlaybackSink` goes to the turn task.
- **Full-duplex barge-in:** a wake word during playback interrupts and starts a new
  turn; **raise the wake-word threshold during playback** to suppress self-triggers.
  **Done** — the device turn state machine gained a `Speaking` state (kept
  `is_active()`, so the higher `active_threshold` stays in force during playback).
  A mid-turn detection calls `Network::on_wake_word`, which flushes playback,
  interrupts the running turn over a channel, and the finishing turn spawns a fresh
  one (`pending_restart`).
- Verified: `cargo test` (device 32 tests incl. playback resample/channel-fan-out,
  the SPEAKING transition, a full transcript→reply-token→TTS-playback turn, and a
  barge-in interrupt; mac 28 tests incl. the reply-token relay), `cargo clippy
  --all-targets -D warnings` + `cargo fmt --check` (both crates clean), FRB
  regenerated, `flutter analyze` clean, `flutter test` (3 reactive-UI widget
  tests), and a release `android-arm` APK cross-compile (26.3 MB) — so cpal's
  AAudio **output** and `path_provider` link on the 32-bit device target.

> **Wire note (Phase 5):** the device↔Mac hop gained one project-local event,
> `reply-token` (`data.text`), so the Anamanti Core streams LLM reply fragments to
> the device for token-by-token rendering. It rides the existing Wyoming framing
> and is only on the device↔Anamanti Core hop (no off-the-shelf server sees it);
> the codec is kept byte-identical on both sides (`rust/` and `mac/`). TTS audio
> continues to use standard `audio-start`/`audio-chunk`/`audio-stop`.

### Phase 6 — Settings & Persistence ✅ (implemented 2026-09-15)
- Settings screen exposing: **LLM backend**, **TTS voice**, **wake word**, and
  **photo source** (with on-device Google auth + folder picker). **Done** —
  `lib/src/ui/settings_screen.dart` groups the four areas. Wake word + detection
  thresholds and photo source are **device-local** (persisted); LLM backend/model
  + TTS voice are **Anamanti Core-managed** (read/changed over the network). Device
  settings persist to a JSON file via `lib/src/settings/settings_store.dart`
  (`AppSettings`, `path_provider`; injectable file path for tests — no
  `shared_preferences` plugin). The Google photo source is wired as a testable
  **seam** (`GoogleAuthenticator` + `photoSourceFromSettings` in
  `photo_source.dart`): the default `StubGoogleAuthenticator` reports honestly that
  real OAuth needs a registered client ID (per Plan §4, the environment can't
  provision one), while the folder-name/link UI and the `GooglePhotoSource` path
  are in place for it.
- **Memory management** in settings: view/delete stored items; voice commands
  ("remember…", "forget that"). **Done** — `lib/src/ui/memory_screen.dart` lists
  the Anamanti Core's stored facts/preferences and deletes individual entries or
  clears all, over the control protocol. The **voice** half already lands on the
  Mac during a turn (Phase 4 `parse_command`); this is the settings-list half.
- Wire settings through FRB to the Rust engine and the Mac Anamanti Core. **Done** —
  two wiring paths:
  - *Device-local → Rust engine:* changing the wake word/thresholds rebuilds the
    `WakeWordConfig` (`buildWakeWordConfigFrom`) and restarts the engine from
    `main.dart`; the photo source change refreshes the slideshow.
  - *Device → Mac Anamanti Core:* a **project-local Wyoming control protocol** on
    the device↔Mac hop (symmetric with the Phase-5 `reply-token` extension). New
    `anamanti-*` frames (`anamanti-describe-settings` / `anamanti-set-settings` /
    `anamanti-list-memories` / `anamanti-delete-memory` / `anamanti-clear-memories`
    and their responses) ride the existing framing. The Anamanti Core's
    `Pipeline` now reads a per-turn snapshot of runtime-swappable
    `SharedSettings` (`anamanti-core/src/settings.rs`), so the LLM backend + Piper voice
    change between turns with **no restart**; `anamanti-core/src/control.rs` answers the
    frames from the memory store + settings, and `anamanti-core/src/server.rs` routes control
    vs. turn frames on one accept loop. The device speaks the protocol from
    `rust/src/wyoming/control.rs`, exposed to Flutter as async FRB functions
    (`rust/src/api/settings.rs`: `fetch_orchestrator_settings`,
    `update_orchestrator_settings`, `list_memories`, `delete_memory`,
    `clear_memories`).
- Verified: `cargo test` (mac 42 tests incl. `SharedSettings` swap/atomic-reject,
  the `control::respond` surface, and a loopback control-protocol integration test;
  device 39 tests incl. control round-trips against a loopback Anamanti Core and a
  real bundled-model load/score on `tract`),
  `cargo clippy --all-targets -- -D warnings` + `cargo fmt --check` (both crates
  clean), FRB regenerated, `flutter analyze` clean (app code), `flutter test`
  (15 tests: settings store round-trip, settings-screen apply/offline/navigation,
  memory view/delete, plus the Phase-5 reactive-UI tests), and a release
  `android-arm` APK cross-compile (31.6 MB, incl. the bundled wake-word models) —
  so the new FRB control functions + settings UI build and link on the 32-bit
  device target.

> **Wake-word models (Phase 6):** the openWakeWord ONNX chain is now **bundled**
> in the app (`assets/models/`: `melspectrogram.onnx`, `embedding_model.onnx`, and
> the `hey_jarvis.onnx` classifier — from the dscripka/openWakeWord v0.5.1 release).
> `lib/src/engine/model_assets.dart` unpacks them to the on-device model dir on
> first run (preserving any user-dropped models), so a fresh install detects the
> wake word with no manual `adb push`. The default wake word is now `hey_jarvis`
> (the bundled classifier); the other names in the settings list work once their
> `<name>.onnx` is dropped in. A device-crate test loads the real bundled chain on
> `tract` and scores a stream, guarding that the shipped models parse and their
> shapes line up. VAD runs off-device on the Anamanti Core, so **no `silero_vad.onnx` is bundled on the device** (the device runs no VAD). (Note: an *opt-in* Silero VAD engine is planned **Core-side** — see the *"End-of-speech VAD — pluggable engine + Silero"* decision row + [`VadSileroPlan.md`](./VadSileroPlan.md); that model would live on the Mac, not in the APK.)

> **Model selector (Phase 6 follow-up):** the assistant's model is chosen from a
> **drop-down of specific Anthropic / OpenAI models released in the last 12 months**
> (superseding the earlier free-text field). A new **OpenAI chat backend**
> (`anamanti-core/src/llm/openai.rs`, streaming `/v1/chat/completions`, `OPENAI_API_KEY`) sits
> behind the same `LlmBackend` trait next to `ollama`/`anthropic`/`mock`, so a picked
> GPT/o-series model drives the real turn. `anamanti-core/src/llm/catalog.rs`
> (`ModelCatalog`) builds the list: it live-queries each provider's `GET /v1/models`,
> filters to the trailing 12 months (Anthropic `created_at`, OpenAI `created` + a
> chat-model filter), caches ~1h, and falls back to a curated built-in list when a
> key is missing/offline. It is exposed to the device via `anamanti-list-models` →
> `anamanti-models` (new FRB `list_models` → `listModels`) and to the browser via
> `GET /models` on the config page. The chosen model flows through the existing
> `SharedSettings::apply` → `LlmFactory::build` path and persists to
> `anamanti_settings.json`; the settings screen shows a dropdown for cloud backends
> and keeps free text for local Ollama tags. Verified: mac `cargo test` (native +
> helix) + clippy/fmt + `--features rig` check, device `cargo test`
> (`list_models` round trip), FRB regen, `flutter analyze` + `flutter test`.

> **TTS voice dropdown (Phase 6 follow-up):** the settings TTS voice field is a
> dropdown of **installed** Piper voices, mirroring the model dropdown. On
> `anamanti-list-voices`, the Anamanti Core queries Piper's advertised catalog (a
> downstream Wyoming `describe` → `info`, parsed in `anamanti-core/src/wyoming/tts.rs`
> `describe_voices`/`parse_voice_catalog`) and, when `ANAMANTI_TTS_VOICES_DIR` is set
> (Piper co-located on the Mac), keeps only voices whose `<name>.onnx` is present on
> disk; unset → the full advertised list. Exposed via `anamanti-list-voices` →
> `anamanti-voices` (new FRB `list_voices` → `listVoices`, `VoiceInfo`/`VoiceOption`)
> and to the browser via `GET /voices` on the config page. Both the device screen
> and the config page show a "Server default" entry, preserve a hand-set voice not
> in the list, and fall back to a free-text field when the list is unavailable.
> Verified: mac
> `cargo test` + clippy, device `cargo test` (`list_voices` round trip) + clippy,
> FRB regen, `flutter analyze` + `flutter test` (voice dropdown + free-text fallback).

> **Anthropic auth mode (Phase 6 follow-up):** cloud Claude can authenticate with an
> **API key** *or* a **Claude subscription (OAuth)**. `anamanti-core/src/llm/anthropic_auth.rs`
> adds `AnthropicAuth` + an `AnthropicTokenProvider` that resolves a subscription
> Bearer token from `ANTHROPIC_OAUTH_TOKEN` (from `claude setup-token`) or a
> configurable token-printing command (`ANAMANTI_ANTHROPIC_TOKEN_CMD`, default the
> `ant` CLI), cached with a short TTL and refreshed on a 401; the subscription path
> sends `Authorization: Bearer` + `anthropic-beta: oauth-2025-04-20` (no `x-api-key`).
> The mode is a per-turn `RuntimeSettings` field, rides the `anamanti-set-settings`
> frame + config page as `anthropic_auth`, persists to `anamanti_settings.json`, and
> is surfaced in the device settings screen (a selector shown for the Anthropic
> backend) and the config page. OpenAI stays API-key-only (no subscription→API path).
> `ANAMANTI_ANTHROPIC_AUTH=apikey|subscription` seeds the initial mode.

> **Debug GUI pages (Phase 6 follow-up):** the loopback config server
> (`anamanti-core/src/webconfig.rs`) now also serves four read-only inspection pages —
> `/chatlog` (recent turns), `/prompts` (the exact assembled LLM prompt per turn,
> captured to a separate `anamanti_promptlog.jsonl` via `memory::PromptLog`, env
> `ANAMANTI_PROMPTLOG_PATH`), `/sqlite` (the memory store rows), and `/helix`
> (HelixDB GraphRAG node counts + a sample of nodes, behind the read-only
> `memory::GraphView` seam; reports "disabled" on the SQLite backend). Each has a
> `*.json` data endpoint and a shared nav bar. Still no auth — loopback only.
> Verified: mac `cargo test` (native + helix) + clippy `-D warnings`, plus an
> end-to-end curl of every page/endpoint against a running mock-backend Anamanti Core.

> **Wire note (Phase 6):** the `anamanti-*` control frames are project-local to the
> device↔Anamanti Core hop (no off-the-shelf Wyoming server sees them), kept
> byte-identical in `rust/` and `mac/` `wyoming::protocol::types` and guarded by
> round-trip tests on both sides. Selecting the cloud (anthropic) backend at
> runtime still requires an API key on the Anamanti Core, but that key no longer has
> to be present at boot (see the runtime-key note below); if none is available the
> change is rejected **in-band** (the response's `ok:false` + message) and the
> previous backend stays in force, so a control error never drops the device
> connection or the turn.

### Camera proximity → screen brightness (post-Phase-6, 2026-09-21)

The Echo Show's **front camera is used as a proximity sensor** to brighten the idle
screen when someone approaches and dim it when the room is quiet — no ML, no face
recognition, no frames ever leave the device.

- **Boundary:** sensing in Rust, actuation in Flutter (per `agents.md`). A Kotlin
  `CameraBridge` (the visual twin of `MicBridge`) opens the front camera via Camera2
  at a tiny resolution (176×144, ~5 fps), pulls the packed **Y (luma)** plane from
  each frame, and pushes it over JNI to `rust/src/camera/bridge.rs`. The pure,
  unit-tested `camera/presence.rs` `PresenceDetector` measures the **mean absolute
  per-pixel luma delta** (frame-to-frame motion); it flips to *present* above a
  motion threshold and back to *absent* after a quiet **release window** (defaults
  2.5 / 20 s, both config-tunable via `WakeWordConfig`). Transitions emit a new
  `WakeWordEventKind::Presence` (`present: bool`) on the existing engine event stream.
- **Actuation (presentation):** `AssistantController` folds `Presence` into
  `AssistantState.userPresent`; `ScreenBrightnessController` crosses a
  `anamanti_display/brightness` `MethodChannel` to `MainActivity`, which sets the
  window `screenBrightness` (near 1.0 / away 0.25, tunable). Starts **bright** and
  stays bright if the camera is unavailable.
- **Away-mode UI:** `userPresent` also drives the ambient screen's presentation, not
  just the backlight — when nobody's in front (and no turn is active), everything
  fades out and only a **large, dimmed, centered clock** remains (`AmbientScreen`
  `offMode = !userPresent && !displayActive`); the slideshow, status chip, settings,
  timers, and wake-word hint all hide. Someone approaching flips it back to the full
  ambient screen. This makes presence visible independent of the (subtle, panel- and
  ambient-light-dependent) backlight change.
- **Lifecycle & failure modes:** the camera is opened alongside the engine and
  released on teardown; it is fully independent of the audio pipeline. It **degrades
  silently** — `CAMERA` permission denied, the **physical privacy shutter** closed
  (frames go black → no motion → treated as absent/quiet), or no front camera — never
  breaks capture, wake-word detection, or a turn. Known v1 limitation: a perfectly
  **still** person eventually reads as absent and the screen dims until the next
  movement (motion-only signal, by design/choice).
- **Permission:** `CAMERA` is a runtime-dangerous permission declared in the
  manifest (`uses-feature` `required=false`) and, like `RECORD_AUDIO`, granted
  out-of-band on the kiosk device: `adb shell pm grant com.anamanti.anamanti_display android.permission.CAMERA`.
- **Dim delay (settings, 2026-09-22):** the **release window** — how long the screen
  stays fully bright after the room goes quiet before dimming to the away-mode clock —
  is now a **device-local setting** (Settings → *Display* → "Stay bright before dim",
  5 s–5 min; default 20 s). Persisted in `AppSettings.dimDelaySecs`, mapped to
  `WakeWordConfig.proximityReleaseSecs`, and applied by restarting the engine on Save
  (so the `PresenceDetector` rebuilds with the new window).
- **Follow-ups (not done):** no settings-screen on/off toggle yet (on by default via
  `WakeWordDefaults.cameraProximity`); brightness levels + motion threshold are still
  compile-time defaults. Could later add a proximity on/off toggle.
- **Night dimming (2026-10-20):** the ambient-light follow-up, done as a dark/lit
  decision rather than a continuous curve. The proximity frames double as a **lux
  sensor** (`camera/ambient.rs`): from the AE's exposure time / ISO / aperture (passed
  per frame by `CameraBridge`) plus the frame's mean luma it estimates illuminance,
  then judges the room **dark** below `nightDarkLux` (default 8 lux) for 10 s and
  **lit** again above 3× that for 2 s. `AmbientLight` events drive
  `AssistantState.roomDark`; `ScreenBrightnessController` then uses night levels
  (0.15 awake / 0.02 away). Settings → *Display*: "Dim at night" (live) and "Lights off
  means" (Pitch dark / Dark / Dim → 3 / 8 / 20 lux, restarts the engine) with a live
  `~N lux (lit|dark)` readout for tuning. The lux figure is an uncalibrated estimate
  (good to a small factor); hardware tuning of the default threshold is still open.
- **Covered camera (2026-10-20):** a covered lens is flagged separately (`covered` on
  `AmbientLight`) and resolved per Settings → *Display* → *Night*: **Clock mode**
  (default — dim away clock, as before) or **Day & night times** (awake by day, dim
  clock during the night hours, default 21:00–07:00). The night settings moved to that
  new *Night* tab. Open: tune the covered thresholds (mean < 12, sd < 6) on hardware —
  `RUST_LOG=debug` logs per-5 s frame stats; a sunset-based schedule would need the Core
  to push sunrise/sunset.

### Tool calling & actions (post-Phase-6)

The assistant can call **tools** to fetch info and take actions. Mechanism: the
LLM is handed tool definitions (name + description + JSON-schema args); if it asks
for one, the Anamanti Core executes it, threads the result back, and the model
answers (`anamanti-core/src/llm/rig.rs`, up to `MAX_TOOL_ROUNDS`). Adding a capability = one
more tool in `Tools`.

- **Engine:** rig-core is **always compiled in** and is the **default** engine
  (`ANAMANTI_LLM_ENGINE=rig`); `native` opts back out to the tool-less HTTP backends.
  Tool turns answer **non-streaming** (rig 0.42's ollama streaming parser drops
  non-final tool calls) — fine, since the reply is spoken whole.
- **Info tools (Mac-side):** `internet_search`, on by default (`llm.web_search`).
  The default provider is now **Tavily** (`llm.search_provider="tavily"`, needs the
  `TAVILY_API_KEY` secret); keyless **DuckDuckGo** is the alternative. **Weather works** via
  this tool; it is grounded by a configured home location + units
  (`ANAMANTI_HOME_LOCATION` / `ANAMANTI_WEATHER_UNITS`), injected into the system
  prompt next to the wall-clock and speaker-identity lines (`location_line`).
  `calendar_lookup` reads connected web `.ics` calendars (`ANAMANTI_CALENDARS`).
  `directions_lookup` returns real distance, travel time, and **live traffic**
  between two places (`anamanti-core/src/directions/`, `DirectionsProvider` trait;
  v1 backend **Mapbox** via `MAPBOX_TOKEN` / `ANAMANTI_DIRECTIONS_PROVIDER`). The
  origin defaults to `ANAMANTI_HOME_LOCATION`; it is **voice-only** in v1 (spoken ETA
  + traffic note; an on-screen route/map is a deferred follow-up). Each info tool is
  advertised only when its config is present.
- **Shopping list (Cadora) — `shopping_list_add`:** adds items to the household's
  **shared Cadora shopping list** (the same backend NextHaul and the family apps use),
  so "add milk to the shopping list" writes to the real list. The Anamanti Core is a
  headless **voice front-end** on Cadora's built-in voice API
  (`anamanti-core/src/cadora/`, `GroceryController` trait): each add is one
  `POST /voice/command` (Bearer `vl_…` voice-link token) with the canonical
  `{action:"add_shopping_item", item, quantity}` body — our LLM has already parsed
  intent, so Cadora's NLU is skipped — and the server's spoken confirmation is relayed.
  It never touches Supabase/RLS directly (Cadora owns member attribution, list
  creation, dedupe). **Linking:** in the **NextHaul** app open **Settings → Voice &
  Integrations**, add a voice assistant to mint a **6-digit code** (`POST
  /voice/links/pair`); enter it on the config page (Household tab → "Shopping list
  (Cadora)"), which redeems it (`POST /voice/links/redeem`) for a durable `vl_…` token
  stored in `anamanti_settings.json` (0600) — the Anamanti Core is the "speaker" that
  redeems, exactly as NextHaul's own client expects. (A directly-pasted token is also
  accepted as a fallback.) Config seed:
  `cadora{base_url,link_token}` (base_url defaults to `https://api.getcadora.com/cadora`
  — Cadora's Workers API, whose routes all sit under `/cadora`; a stale
  `cadora-server.fly.dev` value, the retired Fly server, resolves to the default).
  The tool is advertised only when linked; a change relinks/withdraws it live (no
  restart), exactly like `spotify_control`.
- **Calendar add (Cadora) — `calendar_add`:** adds a one-off event to the household's
  shared Cadora calendar over the same voice-link token, as `POST /voice/command`
  `{action:"add_event", title, starts_at, ends_at?, all_day?, location?, notes?}`
  (Cadora #231). The model gives `date` (YYYY-MM-DD, relative days resolved against the
  prompt's current date) and an optional 24-hour `start_time`/`end_time`;
  `cadora::resolve_event_times` sends a timed event as RFC 3339 with the Core's local
  offset for that date, and an all-day one as a bare date. Advertised with
  `shopping_list_add` whenever Cadora is linked (one `CadoraController`).
- **Saved recipes (Cadora / NextHaul) — `saved_recipes` (2026-10-27):** searches the
  family's recipes saved in NextHaul and/or Cadora (title, category, description and
  ingredient words; Cadora's community/global tiers too), shows one on the display's
  recipe screen, reads its ingredients, or adds its ingredients to the shopping list.
  Needs the signed-in link (Integrations → Cadora / NextHaul → family invite code per
  app; `anamanti-core/src/cadora/apps.rs`). With both linked, `shopping_list_add` goes to
  NextHaul unless `cadora.shopping_app` says `cadora`. The recipe screen's
  `recipe_control` / `close_recipe` are now advertised whenever *either* recipe source is.
  **`shopping_list_read`** reads the list back (NextHaul, or Cadora when linked with a
  family code — the voice link can only add), and both shopping tools take an optional
  `list` name ("add chips to the Costco list"); with no name they use the household's
  oldest list, the apps' default. Confirmations name the list ("…to the NextHaul
  Groceries list") so it's clear where an item went.
- **Phone messages (AppSaid) — `send_phone_message`:** pushes a message — often a
  Google Maps link — to a named family member's phone via **AppSaid**, a self-hosted
  HTML-push service (`anamanti-core/src/appsaid/`, `PhoneMessenger` trait, mirroring
  `GroceryController`). Each send is one `POST {worker_url}/v1/messages` with
  `{token, user, title, body, url, url_title}`: the tool resolves the spoken recipient
  name (case-insensitive) to that person's AppSaid `user_key`, builds a Maps link from a
  `place` when no explicit `url` is given, and speaks back `Sent to <name>.` Config seed
  `appsaid{worker_url, recipients{name:user_key}, default_recipient}`; the sender **app
  token is a SECRET** (`APPSAID_APP_TOKEN` env or config page → Household tab, stored
  0600, never in the JSON). The tool is advertised only when the worker URL + app token +
  at least one recipient are all present; a change re-advertises/withdraws it live (no
  restart), exactly like `spotify_control`. **Recipient pairing (device):** beyond the
  `appsaid.recipients` config seed, a recipient can be added from the Echo Show via
  **Settings → Link a phone** (`PairPhoneScreen`): enter a name + the 4-character AppSaid
  pairing code the person's phone shows ("Link another device"). The device round-trips
  **`anamanti-pair-phone` → `anamanti-pair-result`** to the Core (`get_functions`-style
  control frame + FRB `pair_phone` → `OrchestratorClient.pairPhone`); the Core claims the
  code (`appsaid::claim_pairing_code` → `POST /v1/pair/claim`), learns the `user_key`, and
  stores it with `SharedSettings::add_appsaid_recipient` (persisted, tool rebuilt live). The
  `user_key` never returns to the device.
- **Device actions (implemented, on-device):** the `set_timer` / `cancel_timer` /
  `adjust_timer` tools emit a `DeviceAction` onto a per-turn `ActionSink`
  (`LlmTurn.actions`); the Anamanti Core's reply loop drains it (`drain_device_actions`)
  and relays an `anamanti-timer` frame on the turn socket. The device decodes it
  (`TurnUpdate::Timer`) and its long-lived `TimerManager`
  (`rust/src/engine/timer.rs`) owns each countdown (unlimited, outliving the turn
  socket + surviving a Mac disconnect), sounds a synthesized chime via the shared
  `PlaybackSink`, and emits `WakeWordEventKind.timer{Started,Finished,Cancelled}`.
  `adjust_timer` ("add five minutes", "take a minute off") sends a signed `delta_secs`
  the device applies to the running timer's own deadline (floored at 1s), then re-emits
  `timerStarted` for the same id so Flutter re-anchors the countdown + ring — no new FRB
  event. The compact timer badge is the top-most UI layer so a running timer is never
  hidden behind a full-screen mode or banner.
  Flutter renders a countdown-chip overlay visible during idle + turns. The full
  add-a-capability process is documented in `architecture.md` §8.
- **Calendar / reminders:** calendar shipped (read-only web `.ics`); **reminders**
  designed, **deferred** — backend (macOS EventKit vs Google vs CalDAV) undecided.

> **Runtime provider keys (Phase 6 follow-up):** a cloud API key no longer has to be
> in the environment at launch. `SettingsUpdate` gains optional `anthropic_api_key` /
> `openai_api_key` fields (tri-state like the Tavily search key: absent = keep,
> `null` = clear, value = set); `SharedSettings::apply` builds the backend with a
> factory clone whose keys reflect the target, so a key entered at runtime enables the
> cloud backend **without a restart**. Keys live in `RuntimeSettings` (the env var is
> only the boot seed) and persist to `anamanti_settings.json` (0600); on load a
> persisted key overlays the env key only when present, so a pre-feature settings file
> can't wipe a working env key. Key **entry** is exposed only on the loopback config
> page (`webconfig.rs` — password fields shown per backend); the device/Wyoming
> control path never accepts a provider key, and both surfaces report only
> `anthropic_key_set` / `openai_key_set` (a boolean), never the key value. Endpoints
> (base URLs) stay boot-time env only — deferred. Verified: mac `cargo test`
> (107 unit + integration, incl. runtime-key enable + persist tests) + clippy `-D
> warnings` + fmt.

### In-app APK auto-updater (post-Phase-6, 2026-10-01)

Self-rolled over-the-air updates for the Display, pulling a signed APK +
`latest.json` from a **Cloudflare R2** custom domain — making updates first-party
instead of depending on the third-party **Obtainium** app. Full design, release
runbook, and follow-ups: [`UpdaterPlan.md`](./UpdaterPlan.md).

Decisions (confirmed with the owner this change):
- **Networking stays in Rust** behind the FRB boundary (honors the "Rust owns
  networking" locked decision): `check_for_update` fetches `latest.json`,
  `download_update` streams the APK to the cache dir and verifies a **SHA-256** as
  bytes arrive (`rust/src/update/`, `rust/src/api/updater.rs`). Client =
  **`ureq` + rustls/`ring` + `webpki-roots` + `sha2`**, deliberately **not** reqwest
  (its aws-lc-rs / native-tls don't reliably cross-compile for 32-bit armv7 Android).
- The **install** is native Kotlin (`PackageInstaller`), via a new
  `anamanti_display/updater` MethodChannel + `InstallReceiver` — the one capability
  with no Rust/Dart equivalent. Flutter owns the orchestration + UI
  (`UpdateController`, the `UpdateBanner`, and a Settings → **Updates** page with the
  base URL + auto-update toggle).
- **Keep the existing GitHub Releases + Obtainium path** too for now
  (`.github/workflows/release.yml`, updated to `--flavor selfUpdate`); retire it once
  the in-app path is hardware-proven.
- New **`distribution` build flavors**: `selfUpdate` (ships the updater) and
  `fdroid` (ships without it — no `REQUEST_INSTALL_PACKAGES`, UI hidden), same key +
  `applicationId`. **Every APK build/run now names a flavor** (`agents.md` updated).
- Suites green: Rust `cargo test` + `clippy -D warnings`; `dart analyze` +
  `flutter test` (incl. `test/update_controller_test.dart`); FRB codegen (pinned
  2.11.1). **Not yet verified on hardware** — see `UpdaterPlan.md` / `TODO.md`.

---

## 4. Resolved Details & Implementation Notes

All prior open questions are now decided (see the decision table). Notes for
implementers:

- **AEC / full-duplex:** ship full-duplex without dedicated AEC. Interim
  mitigation: **raise the wake-word confidence threshold while in SPEAKING** to
  suppress self-triggers from the device's own speaker. Only build real AEC
  (Rust-side WebRTC/speexdsp with the playback signal as reference, or Android
  hardware `AcousticEchoCanceler`) if self-triggering remains a problem.
- **Photo auth (two backends, selectable in settings):**
  - **Google Photos Ambient API** (the ideal): OAuth 2.0 for TVs and Limited Input
    devices (device-code + QR), fully on-device — sign-in QR → `createDevice` →
    album-picker QR → poll `mediaSourcesSet` → `listMediaItems` (`baseUrl` +
    `=w…-h…` + Bearer). Scope `photosambient.mediaitems` (the flow rejects
    `photosambient.tv`). **Gated: the Ambient API requires Google Photos Partner
    Program acceptance** — `createDevice` returns 403 until the project is accepted
    (a valid token/scope is not enough). Built + on-device; works once accepted.
  - **Google Drive** (interim): `drive.readonly` folder listing. The device-code
    flow rejects Drive scopes, so consent runs **once on the Mac — inside the
    Anamanti Core** (`anamanti-core/src/drive_consent.rs`, loopback+PKCE, a **"Desktop
    app"** client), driven from the config page **Photos tab** (`/drive`). The
    Anamanti Core holds the client id/secret + refresh token + folder ids
    (`DriveConfig` in `anamanti_settings.json`) and the device **pulls the bundle over
    Wyoming** (`anamanti-get-drive-token`), minting access tokens on-device. Reads a
    folder (owned or "Shared with me"); `drive.file` is unusable here (can't list a
    folder without an interactive Picker). *(Migrated 2026-09-22 from the standalone
    `tools/google_photo_consent.py` + adb-push + Settings "Import" flow.)*
  - Only the **TV (Ambient)** client creds are injected at build via
    `--dart-define-from-file=google_oauth.json` (gitignored): `GOOGLE_OAUTH_*`. The
    APK is **credential-free for Drive** (`AppSettings.driveConfigured` is a runtime
    check); the Mac's Drive client comes from `ANAMANTI_GOOGLE_DRIVE_CLIENT_ID/SECRET`
    (optional `_FOLDER_IDS`). Ruled out: the Photos Library API (no library read
    since March 2025). Implemented in `slideshow/ambient_photos.dart`,
    `drive_photos.dart`, `photo_source.dart`, settings, `main.dart`, and Anamanti Core
    `drive_consent.rs`/`webconfig.rs`/`control.rs`. Consent screens stay in
    **Testing** mode with household test users.
- **Persistent memory:** **SQLite** on the Mac. Schema holds structured facts +
  preferences with full-text search (no embedding model for v1). Policy is
  **explicit + inferred** — store on request and auto-extract facts/prefs from
  turns. UX: a memory list in **settings** (view/delete) plus **voice** commands
  ("remember…", "forget that"). Kept until cleared.
- **Resilience:** **auto-reconnect** with exponential backoff via mDNS. The idle
  photo slideshow keeps running while disconnected; a subtle **disconnected**
  indicator shows status; wake words queue until the socket is restored.

### Remaining risk to watch

- Whether threshold-tuning alone is enough to keep self-triggering tolerable
  during playback — measure on real hardware; AEC is the fallback.

---

## 5. AI Prompting Targets

- **Cargo setup:** "Generate a `Cargo.toml` for an Android target (aarch64) using
  `flutter_rust_bridge` v2, `cpal` with the oboe backend, `tokio` async, and
  `tract-onnx` for minimal-dependency neural-net execution."
- **Protocol interface:** "Write an async Rust Wyoming-protocol client using
  `tokio::io` that parses newline-delimited JSON frames and streams raw audio
  chunks immediately after the setup metadata, handling both `transcript` and
  synthesized-audio return frames."
- **mDNS discovery:** "Write a Rust routine to browse `_wyoming._tcp` via mDNS and
  resolve the Mac Mini's host/port, with a cached fallback."
- **LLM abstraction:** "Define a Rust/host-side trait for a pluggable LLM backend
  with a streaming `respond(transcript) -> token stream` method, implemented for
  both a local Ollama endpoint and a cloud API."
