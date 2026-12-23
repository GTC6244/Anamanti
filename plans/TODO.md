# TODO — remaining work

All six delivery phases in [`Plan.MD`](./Plan.MD) are implemented and merged, and
every locked decision is resolved. What remains is **not new phase work** — it is
real-world integration, one genuine feature stub, and empirical validation on
hardware. Grouped by priority.

## 1. End-to-end hardware run (highest value for a working demo)

Everything below the UI is in place and unit/integration-tested with mocks; the
full loop has not been exercised against real services on the device.

- [ ] Stand up the Mac services on the LAN: **wyoming-piper** (TTS, 10200) and
      **Ollama** (11434) — off-the-shelf. **STT** is either **wyoming-faster-whisper**
      (STT, 10300; default `stt.engine=wyoming`) or the **in-process whisper.cpp**
      engine (`stt.engine=whisper-rs`, `--features stt-whisper-local`, no separate
      process — see `plans/python-to-rust-whisper.md`).
- [ ] **STT cutover (gated on M4 validation):** the in-process `whisper-rs` engine is
      built, wired, and **functionally validated on real device audio** (M1 Max dev
      box: two live Echo Show turns transcribed correctly over Wyoming/Metal, mock
      LLM, no Piper). Remaining before the flip: run on the **M4 Mac Mini** for the
      decode-latency number, a full turn with Piper + Anthropic, then flip the
      committed default from `wyoming` to `whisper-rs` (make the native build default
      in the same change) per the Stage 5 checklist in
      `plans/python-to-rust-whisper.md`; retire the Wyoming path one cycle later.
- [ ] Run the Anamanti Core: `cargo run --manifest-path anamanti-core/Cargo.toml --release`
      (advertises `_wyoming._tcp`; env in `anamanti-core/src/config.rs`).
- [ ] Install the release APK on the Echo Show and run one full turn:
      wake word → STT → LLM → TTS playback, with the transcript/reply rendered live.
- [ ] Confirm **mDNS discovery** works across the real network (no hardcoded IP).
- [ ] Verify **discovery survives interface change + sleep/wake** on hardware (the
      "mDNS bites daily / only a Core restart fixes it" failure). macOS now registers
      via the OS `mDNSResponder` (`DNSServiceRegister`/`astro-dnssd`), which owns
      address refresh, multicast rejoin, and sleep/wake recovery — so no in-process
      re-advertise is needed. Tests: (a) with the device connected, switch the Mac's
      active LAN (unplug Ethernet → Wi-Fi failover, or force a DHCP renew) and confirm
      the device reconnects without a Core restart; (b) let the Mac sleep overnight (or
      `pmset sleepnow`), wake it, and confirm the device rediscovers/reconnects without
      a restart. (`anamanti-core/src/discovery.rs`; device-side reachable-address pick
      in `anamanti-display/rust/src/wyoming/discovery.rs`.) Residual: if `mDNSResponder`
      itself restarts, `astro-dnssd`'s poll thread exits and the record is lost until the
      Core restarts — rare; revisit if observed.
- [x] Exercise **barge-in** (wake word during playback) on-device — works: a wake word
      mid-reply flushes playback and starts a fresh turn (flush-on-wake + the
      `anamanti-interrupt` frame aborts the Anamanti Core's in-flight LLM+TTS). Detection
      over loud playback takes a try or two without AEC.
- [ ] Exercise **memory** on-device (voice "remember…"/"forget that" + the Settings →
      Memory screen).
- [ ] Verify the Phase-6 **settings control protocol** on-device: change LLM
      backend / model / TTS voice from the settings screen and see it take effect on
      the next turn; and exercise **Settings → Memory** all three tabs — Facts
      (SQLite view/delete/forget-all), Conversations (search + person/keyword filter +
      delete a turn), Keywords (delete an entity) — confirming a deleted turn/keyword no
      longer recalls (Helix-index-only: a backend-switch/rebuild can re-import it).

## 2. AEC / self-triggering (investigated on hardware — Plan §4)

- [x] Measured on real hardware: the raised `active_threshold` during playback is the
      shipping mitigation; self-triggering / wake-detection over loud playback is an
      accepted limitation (barge-in still works, takes a try or two).
- [x] Tried Android platform AEC (`VOICE_COMMUNICATION` input preset): reachable, does
      **not** break the wake word on release, but does **not cancel** on this device
      (mic RMS unchanged during playback). Dead end without audio-mode coordination.
- [x] Tried software NLMS AEC (playback as reference): works in isolation (>20 dB host
      tests) but **net-negative** for this flush-on-wake design — barge-in flushes
      playback so there's no echo to cancel, and it corrupts the near-end transcript.
      Reverted.
### ✅ SOLVED on-device (2026-09-18): hardware-referenced AEC shim

The Echo Show 8 has a **hardware sample-aligned echo reference** — the FPGA capture
stream `pcmC0D22c` (6-ch `S24_3LE` 16 kHz) carries the 4 mics on ch0-3 and a **DAC
loopback on ch4-5** (confirmed on our unit; source: jxlarrea/lineageos-echo-show-camera
`docs/echo-cancellation.md`). A HAL shim `LD_PRELOAD`ed into the audio service
interposes tinyalsa `pcm_read` and runs AEC on the mic using `avg(ch4,ch5)` as the
far end — transparent to `AudioRecord`/AudioFlinger.

- [x] Built a **self-contained Speex-only AEC shim** (armv7, static libc++, deps
      liblog/libm/libdl/libc) and installed it reversibly via `LD_PRELOAD` in the audio
      HAL init rc (`.orig` backups kept), PGA lowered 80→40.
- [x] **Verified working, supervised:** during story playback the shim logs `ref ~-45
      dBFS` (loopback is real) and `mic out` 8→16 dB below `mic in` as the adaptive
      filter converges (**~16 dB cancellation, talker-preserving**). Barge-in "Hey
      Jarvis, actually tell me about dogs" *over* a playing story produced a clean
      transcript where the pre-shim attempt gave an empty one. Stable, persists across
      reboot.
- Full install/revert state and knowledge are recorded in the plan file
      (`~/.claude/plans/snazzy-hopping-gadget.md`, "ON-DEVICE AEC SHIM" section).

### Reinstalled on the production Echo Show (2026-09-25) + mic-gain tuning

- [x] **Installed the shim on the production device** from the version-controlled
      [EchoShow8gen1-aec-shim](https://github.com/Brutus-GTC6245/EchoShow8gen1-aec-shim)
      repo via `scripts/install.sh --pga 40 --log 1` (prebuilt armv7 `.so`, no build).
      Verified loaded: `LD_PRELOAD=libamznaec_shim.so` in the live
      `android.hardware.audio.service`, the `.so` mapped in, and the `amznaec 5s:
      ref/mic in/out (speex linear)` telemetry ticking once capture opens. Persists
      across reboot (on-disk `/vendor` `.so` + init-rc `setenv` + `persist.*` props;
      `.orig` backups kept, revert via `scripts/uninstall.sh`).
- [x] **Mic-gain tuning — important.** The doc-recommended **PGA 80→40 (by design)**
      dropped the *streamed* mic level ~15 dB (idle wake-word-diag rms ~0.003 → ~0.0005;
      the shim's default `gain_db=20` makeup didn't fully offset the ~20 dB analog cut).
      The wake word still fired, but the **Core's energy VAD intermittently missed
      speech onset** (`speech_started=false` → empty transcript → the device shows
      "processing" then no reply; a retry works). Seen live on a "show me the steps"
      recipe command. **Fix:** raised the shim's makeup gain
      `setprop persist.vendor.amznaec.gain_db 34` (from 20), which restores idle rms
      ~0.003 **without touching the by-design PGA**; since `gain_db` is applied *after*
      cancellation, the echo-suppression ratio is unchanged. Persists (`persist.` prop).
      If very close/loud near speech ever clips, dial to ~30; alternatively lower the
      Core's `voice_rms_threshold` instead of raising device gain.
- [ ] **Set `persist.vendor.amznaec.log 0`** on this device for daily use — telemetry
      is currently on (`log 1`) from the install. (Same as follow-up #1 below.)

### Re-verified live on hardware (2026-09-28)

- [x] Confirmed on the connected Echo Show (serial `G0918309009403GL`): the shim
      `/system/vendor/lib/libamznaec_shim.so` is present **and loaded** —
      `LD_PRELOAD=libamznaec_shim.so` in the live `android.hardware.audio.service`
      (pid 249) environ and the `.so` mapped in with an executable segment. Props:
      `persist.vendor.amznaec.enable=1`, `persist.vendor.amznaec.log=1`. Engine =
      Speex (no `persist.vendor.amznaec.engine`/`gain_db`/`spx_filter_ms` overrides set
      → shim defaults, i.e. makeup `gain_db=20`, **not** the production unit's tuned 34).
- [x] **Two gain levers for the low-mic-level / missed-onset problem** (2026-09-28):
  - **Shim makeup gain (device-side, correct layer):** `persist.vendor.amznaec.gain_db`
    is a root-only vendor prop the sandboxed app **cannot** set. Provision it with the
    new **`anamanti-display/scripts/set-aec-gain.sh [GAIN_DB] [SERIAL]`** (default 34;
    `adb root` + `setprop` + audio-HAL restart, revert with `… 20`).
  - **In-app "Capture gain (dB)" setting (app-side, root-free analogue):** a new
    device-local `AppSettings.captureGainDb` (0–36 dB, default 0 = no-op) applied in the
    Rust engine to the resampled 16 kHz block **before** both the wake-word detector and
    the streamed PCM (`engine/mod.rs`; `WakeWordConfig.capture_gain_db`). Settings →
    Speech & detection → "Capture gain (dB)". Works on any unit, no root. Prefer tuning
    the shim (device-wide, pre-AEC-independent) where you have adb; use the in-app gain
    as the portable fallback. **Don't stack both aggressively** — double-boosting clips.
  - **Visual tuning aid (in-app):** Settings → **Audio Diagnostics** (`AudioDiagnosticsView`,
    see `plans/DisplayUI.md §8`) turns the mic monitor on and shows a live RMS meter (dBFS),
    a wake-word score meter with the firing threshold line, a detection flash + history, and
    numeric readouts — with **live** capture-gain + sensitivity sliders that apply to the
    running engine without a restart (`update_diagnostics_tuning`). Use it to dial the idle
    RMS to ~0.003 and watch the wake-word score climb past the threshold when you speak.

**Remaining AEC follow-ups (device-side; not in this repo's build):**

1. [ ] **Quiet the shim's debug logging** in daily use: `setprop
       persist.vendor.amznaec.log 0` (drops the 5s `ref/mic in/out` lines).
2. [ ] **Confirm doze behavior in normal daily use** — the app's mic is blocked while
       the device "top-sleeps" (`getInputForAttr permission denied`). As of 2026-10-15
       `MainActivity` sets `FLAG_KEEP_SCREEN_ON` so the screen-off timeout can't sleep
       the device while the app is up (this was a cause of intermittently missed wake
       words); verify over a real idle→wake cycle without the `svc power stayon true`
       test crutch. The on-device wake log records `screen_off`, activity changes and
       `mic_silenced` (`wakeword-tuning-guide.md`), so this can now be read from a day's
       trace. `stay_on_while_plugged_in=7` was still set on a display on 2026-11-01.
3. [ ] 🚀 **Build the WebRTC AEC engine variant (38-50 dB)** via the LineageOS 18.1
       `crown` ROM tree (`m libamznaec_shim` against the ROM's `external/webrtc` +
       `libwebrtc_audio_preprocessing.so`). Needs a Linux host + ~150 GB tree. Much
       stronger cancellation than Speex, but its nonlinear suppressor eats the talker
       ~9.5 dB during double-talk — so keep the talker-preserving Speex engine as the
       wake-word/barge-in default and make the engine selectable
       (`persist.vendor.amznaec.engine`). **The exciting one.**
4. [ ] **Optional Speex tuning:** raise `persist.vendor.amznaec.spx_filter_ms` for a
       longer adaptive filter; try mild `spx_echo_suppress` for more cancellation at a
       small talker cost. A/B against the current ~16 dB.
5. [x] **Shim source is in version control** — extracted to its own repo
       **[EchoShow8gen1-aec-shim](https://github.com/Brutus-GTC6245/EchoShow8gen1-aec-shim)**
       (private): `src/amznaec_speex_shim.cpp`, a standalone NDK build script (no ROM
       tree), reversible adb install/uninstall, the `cap6`/`play6` probes, a
       built-from-source prebuilt `.so`, and vendored SpeexDSP. The WebRTC-engine build
       (#3 above) belongs there too when it happens.
6. [ ] **Turn off Rooted debugging + wifi-adb persistence** on the device when the AEC
       work is finished.

**Superseded by the on-device shim (kept in this repo, gated/dark):** the host-side
WebRTC APM (`anamanti-core/src/aec/`, `aec` feature) and the AudioRecord capture shim landed for
this effort still build and are useful (clean STT path / true-16 kHz capture), but the
on-device shim is now the primary AEC. Decide later whether to invest in the host APM
live-path wiring (Plan Phases 1-2) or retire it.

- Note: **on-device perf/audio testing must use `--release` APKs** (debug Rust makes
      inference ~3.6× slower on the 32-bit device and masks the real behavior).

## 3. Google Photos for the slideshow — two selectable backends

The device offers two Google photo backends (plus local gradients), chosen in
Settings → Idle photos:

**(a) Google Photos Ambient API** — the ideal, purpose-built API
(https://developers.google.com/photos/ambient): on-device device-code/QR, user
picks albums in the Google Photos app. Fully built + on-device. **BLOCKED: the
Ambient API is gated behind the Google Photos Partner Program** — `devices.create`
returns `403 PERMISSION_DENIED` ("refer to the partner program") even with a valid
`photosambient.mediaitems` token. Owner is applying; the moment the project is
accepted, this option works with no code change.

**(b) Google Drive** (interim, works today) — `drive.readonly` folder listing.
Consent can't happen on-device (the device-code flow rejects Drive scopes), so it
uses **one-time consent on the Mac** — now run **inside the Anamanti Core**
(`anamanti-core/src/drive_consent.rs`, loopback+PKCE, a **"Desktop app"** OAuth
client) and driven from the config page **Photos tab** (`/drive`). The Anamanti Core
stores the client id/secret + refresh token + folder ids and the device **pulls the
bundle over Wyoming** (`anamanti-get-drive-token`); it mints access tokens on-device.
Reads a Drive folder (owned or "Shared with me"). *(Migrated 2026-09-22 from the
standalone `tools/google_photo_consent.py` + adb-push + Settings "Import" flow.)*

Dead ends ruled out (keep, so we don't relitigate):
- **Photos Library API** — since March 2025 can't read a user's existing library.
- **Device-code/QR + Drive** — `/device/code` rejects `drive.readonly`/`drive.photos.readonly`
  (`invalid_scope`); only `drive.file` passes but it can't list a folder (Picker-only).
- **Ambient scope gotcha** — the device flow rejects `photosambient.tv`; the real
  accepted scope is `photosambient.mediaitems`.

Done:
- [x] `AmbientApiClient` (`anamanti-display/lib/src/slideshow/ambient_photos.dart`): device-code
      (`requestDeviceCode`/`pollForTokens`), `refresh`, `createDevice` (v4-UUID
      `requestId`), `getDevice` (poll `mediaSourcesSet`), `listMediaItems` (maps each
      `mediaFile.baseUrl` → `PhotoItem` with `=w…-h…` size + Bearer header,
      paginated). Injectable http; covered by `test/ambient_photos_test.dart`.
- [x] Settings two-QR link flow (`qr_flutter`): sign-in QR → create device →
      album-picker QR → poll until `mediaSourcesSet`; stores refresh token +
      `ambientDeviceId` in `AppSettings`.
- [x] Boot refresh + slideshow source (`main.dart` → `AmbientPhotoSource` via
      `photoSourceFromSettings`); falls back to local gradients when unlinked/offline.
      Covered by `test/photo_source_test.dart`.
- [x] Drive backend: `listDrivePhotos` (`drive_photos.dart`), `DrivePhotoSource`.
      Boot refresh mints access tokens on-device from the synced client creds.
- [x] **Drive consent moved into the Anamanti Core (2026-09-22).** New
      `anamanti-core/src/drive_consent.rs` (loopback+PKCE) + config-page Photos tab
      (`/drive`, `/drive/save`, `/drive/link`, `/drive/status.json` in
      `webconfig.rs`); creds+token persisted in `DriveConfig` inside
      `anamanti_settings.json`. New Wyoming control `anamanti-get-drive-token`
      (`control.rs` + both `protocol.rs` copies); device `get_drive_token`
      (`anamanti-display/rust/.../control.rs` + FRB `DriveToken`); Dart pulls it on boot /
      photo-refresh (`main.dart`) and via Settings **"Sync Drive from Mac"**. The
      standalone `tools/google_photo_consent.py`, `google_token_import.dart`, and the
      build-time `GOOGLE_DRIVE_*` dart-defines were **removed** — the APK is now
      credential-free for Drive; `AppSettings.driveConfigured` is a runtime check.
- [x] Only the TV (Ambient) client creds are injected at build via
      `--dart-define-from-file=google_oauth.json` (gitignored; `.example` committed):
      `GOOGLE_OAUTH_CLIENT_ID/SECRET`. The Mac's Drive client is set via
      `ANAMANTI_GOOGLE_DRIVE_CLIENT_ID/SECRET` (optional `_FOLDER_IDS`).
- [x] `AppSettings` carries per-backend state (ambient* + drive* incl. synced
      `driveClientId`/`driveClientSecret`); Anamanti Core + device + Dart tests green.

Frame UX (done, verified on-device):
- [x] **Drive works end-to-end on the Echo Show**: Desktop client + Mac consent →
      token synced → Settings **folder picker** (`listDriveFolders`, checkboxes) →
      slideshow of the chosen folders. *(Re-verify on hardware after the 2026-09-22
      migration of consent into the Anamanti Core + Wyoming token delivery.)*
- [x] Images use Drive's **`thumbnailLink` sized to ~1600px** (not the full-res
      `alt=media` originals, which were too heavy for the 1 GB device — slow + OOM).
- [x] **Periodic refresh** (`main.dart`, every 30 min): re-mint token + re-list so an
      always-on frame never goes stale when tokens/URLs expire (~1 h). Keeps the
      current photos on a transient refresh failure.
- [x] **Immersive full-screen** (`SystemUiMode.immersiveSticky`) — no status/nav bars.
- [x] **Swipe** left/right to navigate photos (wraps; resets auto-advance; disabled
      mid-conversation via the pointer-transparent scrim).

Remaining:
- [ ] **Ambient:** apply to the Google Photos Partner Program; once accepted it works.
- [ ] Follow-up: refresh tokens are **plaintext** on both sides — device-local
      (`shared_preferences`, incl. the synced Drive client secret) and the
      Anamanti Core's `0600 anamanti_settings.json` — and the Drive bundle rides the
      device↔Mac Wyoming hop **unencrypted**. Move device secrets to platform secure
      storage; consider a paired/TLS control channel if the LAN isn't trusted.
- [ ] Polish (optional): lighten the idle scrim further; investigate the device's
      "Offline"/clock-drift (device lost the Mac link + NTP, not a photo bug).
- [ ] Nice-to-have (Ambient): streamlined single-QR flow via the `state` param.

## 3a. Multi-device / multi-Anamanti Core (implemented 2026-09-22 — verify on hardware)

Code + tests landed (Plan.MD decision table 2026-09-22): Anamanti Core advertises
`role`/`name`/`instance_id` TXT; device filters by `role=core`, enumerates
all (`list_orchestrators`), and pins a chosen `instance_id` via the settings
**Anamanti Core** dropdown (strict offline; `"Auto"` = first responder). The key
steers both the voice-turn path and the settings/control path. SQLite opens WAL.

- [ ] **Two displays, one Anamanti Core**: run a real turn from each Echo Show
      concurrently; confirm each reply lands on the display that asked and both
      share the same memory pool.
- [ ] **Pick a test Anamanti Core on-device**: launch prod + a test instance
      (distinct `ANAMANTI_SERVICE_NAME`/`ANAMANTI_INSTANCE_ID`/`ANAMANTI_BIND_ADDR`/
      `ANAMANTI_CONFIG_ADDR`); confirm both appear in the dropdown, selecting the
      test one routes turns there (check its logs), and stopping it makes the
      display go **Offline** (does *not* fall back to prod). Switch to `"Auto"` →
      reconnects.
- [ ] **Validate HelixDB cross-process open** before promising shared Helix data:
      two Anamanti Core processes opening the same `anamanti_helix` graph. If it
      single-locks/errs, keep the test instance on `ANAMANTI_MEMORY_BACKEND=sqlite`
      (shared SQLite/WAL data, FTS recall) as documented; otherwise lift that note.

## 4. Ops & deployment polish

- [x] Run the Anamanti Core as a managed service on the Mac (launchd/login item) so it
      survives restarts. **Done 2026-12-15**, prompted by a 2026-12-14 14:35 unclean
      Mac reboot that left the Core and speech servers down overnight (the kitchen
      display found no Core). The Core and all five speech servers (Piper en/pt-BR/
      fr-CA/studio + whisper) are per-user LaunchAgents (`com.anamanti.*`, `RunAtLoad`
      + `KeepAlive`, `ProcessType=Interactive`), installed by
      `anamanti-core/deploy/launchd/install-mac.sh`. The Mac auto-logs-in and never
      sleeps (`pmset sleep 0`). Jobs run through a tiny launcher holding a one-time
      Full Disk Access grant, because TCC blocks launchd jobs from `/Volumes/External`.
      Verified: KeepAlive respawns a killed server, `kickstart -k` redeploys the Core
      without dropping music, and the kitchen display reconnects. Runbook:
      agents.md "Deploying / updating the local production Anamanti Core".
- [ ] **mDNS residual** (split out of the item above): from the 2026-09-30
      native-Bonjour switch (see Plan.MD decision table), macOS advertises via the OS
      `mDNSResponder` (`DNSServiceRegister`/`astro-dnssd`), which handles sleep/wake +
      interface changes itself. But if `mDNSResponder` *itself* restarts,
      `astro-dnssd`'s poll thread exits and the service record is lost until the Core
      process restarts. KeepAlive does **not** cover this, because the Core process
      stays up. Fix in `discovery.rs`: either re-register on
      `kDNSServiceErr_ServiceNotRunning`, or exit the process on it so launchd
      restarts the Core. Rare; do it only if it's observed.
- [ ] Boot after a power failure: `pmset autorestart` is 0 on the Mac, so after a power
      cut it stays off until someone presses the button. `sudo pmset -a autorestart 1`
      (needs the owner's password) makes it boot by itself, and the launchd agents
      then bring Anamanti back.
- [ ] Document the concrete LAN setup (server versions, ports, Piper voice, model
      choices) in `README.md` from a real deployment.
- [ ] Confirm auto-reconnect/backoff behavior end-to-end when the Mac goes away and
      returns (slideshow keeps running; subtle offline chip; wake words queue).
- [ ] **LAN: fix the duplicate 192.168.1.25 (owner action, found 2026-12-09).** The
      `home-media` box has a static 192.168.1.25 inside the router's DHCP pool, and the
      router leased the same address to the Office Echo Show (`14:0a:c5:94:2a:ca`). The
      Mac's ARP entry for .25 flips between the two, black-holing the display's new
      connections for ~20 s of every ~55 s (wake/touch turns go `connecting` → offline;
      push channels die). Move `home-media` outside the pool or reserve addresses for
      both, then re-check `arp -n 192.168.1.25` on the Mac stays on one MAC. The app side
      now retries the turn dial once, keeps the endpoint cache, and keepalives the push
      channels (architecture.md §5 "Resilience").

## 5. Per-person speaker identification (this branch — finish to production)

Phases A–D **and** the device "People" UI are implemented, tested, and merged
(see [`speaker_id_plan.md`](./speaker_id_plan.md)): passive voiceprint +
auto-clustering, per-person SQLite + GraphRAG memory, the prompt identity line,
voice naming ("my name is …"), and the `anamanti-*speaker*` control frames. It is
**not running yet** — `speaker.enabled` is false (household) and there is no real
embedding model on the Mac. (The ONNX embedder is now always compiled in — there is
no longer a `speaker` build feature — so with no `speaker.model_path` set it just
falls back to the dev-only mock embedder.) To take it from dormant code to a real
feature:

### 5.0 Speaker-scoped memory — hardware follow-up (SpeakerScopedMemoryPlan.md Phase 0)

The code is in (scopes, resolutions, short-clip match, prompt, admin tags/review). Owed on
hardware:
- [ ] Rename the "Christina" voiceprint to **Kristina** (People screen) before/as she enrolls;
      delete the six single-sample anonymous clusters.
- [ ] Brendon + Kristina: Settings → People → **Add a voice** → pick their roster chip.
- [ ] Calibrate `speaker.match_threshold` / `new_threshold` / `min_identify_ms` /
      `short_clip_margin` / `min_margin` / `clear_margin` from real far-field turns (the
      chat log records each turn's `speaker_margin`; the Conversations page shows each turn's
      resolution + confidence).
- [ ] Review the unknown-speaker queue on the Memory page after deploying (the legacy
      "The user's name is Brendan" row migrates there).
- [ ] **Rescue pre-voice-ID household knowledge.** The marker-guarded `household → unknown`
      graph migration moved every turn logged before voice ID to the unknown speaker
      (never recalled), so things told back then (e.g. the cats Magoo and Jeans, ~2026-10-01)
      stopped being recalled. On the Conversations page, type e.g. "Magoo" in the search
      box and press **Enter** (searches the whole chat log), open each such turn and use
      **Share with household** (`POST /conversations/share`, keyed by chat-log record id
      so turns without a `turn_id` work). The shared flag rides on the graph `Turn`
      (`shared`), is persisted in SQLite `shared_turns`, and is replayed onto a store
      whenever it becomes active.

### 5.1 Voice-ID fragmentation (investigated 2026-11-26)

Production had **108 speaker records** for a household of four: Kristina (609 turns),
Brendon (277), 6 larger unnamed clusters (7–130 turns, likely the kids, who have no
voiceprint) and **100 clusters with 1–2 samples** (98 with exactly one), still growing by
~8–40 a week. Since 2026-10-14: identified 56%, tentative 23%, unknown 14%, **new 7%**.
Root cause: any ≥1.2 s utterance scoring < `new_threshold` (0.40) against every voiceprint
mints a permanent one-sample cluster (`speaker/registry.rs` `identify_or_create`), and
nothing merges, trains or expires it. The one-sample clusters look like the low tail of
known voices plus noise (median best match 0.37 to other voiceprints; near-random to
each other), with radio, TTS echo and chatter among the transcripts. Two mid-size clusters
already score 0.59–0.65 against Kristina's centroid. The 2026-11-26 cat conversation:
turn 2 ("don't you know about the cats?", 2.36 s) scored < 0.40 and became a new cluster.

Admin (no code): on the device People screen, link the Kristina-like clusters and the two
large unnamed clusters after listening to their clips; enroll Isabelle Adia and Mathew;
forget the one-sample clusters. Code options, highest impact first:
- [ ] **Pending pool for unmatched voices**: a < `new_threshold` utterance resolves as
      unknown and waits; a cluster is created only when 2–3 utterances from different turns
      agree. Changes the 2026-10-11 decision that unknown voices passively auto-cluster —
      **ask the owner first**.
- [x] Longer floor for creating a cluster than for matching: `speaker.min_create_ms`
      (default 2500; `0` = `min_speech_ms`). Unmatched shorter clips are unknown.
- [x] A follow-up turn (`followup_depth > 0`) never mints a cluster: an unmatched
      follow-up voice is unknown (and, being compared, is not inherited).
- [ ] Merge suggestions (unnamed centroid ≥ `match_threshold` to a person) + a merge
      action on the Mac console (today merges are device-only) — see §6c.
- [x] Log the nearest voiceprint's score on `new` / unmatched (`speaker_nearest` in the
      chat log; `confidence` stays a score for the turn's own speaker); the Conversations
      page shows it as "Nearest voiceprint".
- [ ] Calibrate on the stored clips with those scores (§5.0).
- [ ] Don't identify or train on TTS echo / playback audio.
- [ ] Expire never-matched one-sample clusters after N days (§6c retention).
- [ ] Check `speaker/features.rs` (Hamming window, 7600 Hz top, no DC removal) against
      WeSpeaker's Kaldi fbank (Povey, 8000 Hz, DC removal) — a mismatch would depress
      every score.

### 6a. Real embedding model (Phase E — the blocker for accuracy)

- [ ] Obtain/export an **ECAPA-TDNN** (or WeSpeaker) speaker-embedding model to
      **ONNX** and place it on the Mac.
- [ ] Confirm the model's **input contract** (raw waveform vs. precomputed log-mel;
      tensor layout `[1, frames, mels]` vs `[1, mels, frames]`) and align
      `OnnxSpeakerEmbedder` + `FbankConfig` (`anamanti-core/src/speaker/{embed,features}.rs`)
      to it; set `ANAMANTI_SPEAKER_EMBED_DIMS` (192 for ECAPA).
- [ ] Set **`speaker.model_path`** in `anamanti.json` to the ONNX model (else it
      falls back to the dev-only mock embedder). No build feature is needed — the
      ONNX embedder is always compiled in.

### 6b. Enable + calibrate on hardware

- [ ] Set **`speaker.enabled = true`** (plus the model path) in `anamanti.json` and
      fold it into the launchd/run script from §4.
- [ ] **Calibrate** `ANAMANTI_SPEAKER_MATCH_THRESHOLD` / `_NEW_THRESHOLD` /
      `_MIN_SPEECH_MS` against real Echo Show far-field captures; measure EER and
      record the chosen operating point.
- [ ] Verify per-person **memory scoping** + the prompt identity line with 2+ real
      speakers (Sam vs. Dana get separate facts; the reply greets by name).
- [ ] Verify the **People** settings screen end-to-end on the device (list, name,
      merge, forget) and that anonymous clusters show as "Speaker N".
- [ ] Verify **GraphRAG per-`User`** attribution with `ANAMANTI_MEMORY_BACKEND=helix`
      (+ `OPENAI_API_KEY`): turns/memories attach to the right user node.

### 6c. Robustness & deferred cuts

- [ ] **Diarization**: multiple speakers within one utterance/turn (v1 attributes the
      whole turn to a single utterance-level embedding).
- [ ] **Cross-session merge suggestions**: propose merging clusters whose centroids
      are close ("Speaker 3 sounds like Dana — merge?").
- [ ] **Voiceprint drift / re-enrollment** as voices age or the mic/AEC path changes.
- [ ] **Retention/pruning** of stale, never-named anonymous clusters.
- [ ] Explicit **"who am I?"** handling (today it relies on the prompt identity line).
- [ ] Privacy: confirm the People "forget" path fully removes the voiceprint centroid;
      document that voiceprints never leave the LAN.

## 6. Nice-to-haves / follow-ups

- [ ] Custom wake words (`WakeWordTrainingPlan.md`) are built. Remaining:
      - [ ] Add the studio Piper (:10210) to the production `services/start.sh`.
      - [ ] Record "Okay Brutus" with the household on the kitchen Echo Show through the
            wizard, and field-test it.
      - [ ] Tune the negative weight and threshold floor on real recordings (stand-in
            voices left the near-miss model over-cautious).
      - [ ] Harvest real false wakes (a wake followed by an empty turn) as negatives.
      - [ ] Licensing: the shipped `hey_jarvis` is CC BY-NC-SA, like the opt-in ACAV data.
      - [ ] Ship the upstream feature-framing fix in a release even before any custom
            word: it lifts stock `hey_jarvis` scores sharply.
- [ ] Bundle additional wake-word classifiers (only `hey_jarvis` ships today; others
      in the settings list need their `<name>.onnx` dropped into the model dir).
- [ ] Show wake-word availability in settings (grey out names whose `.onnx` is
      absent) instead of silently degrading to capture-only.
- [ ] Persist a last-known copy of Anamanti Core settings on the device for display
      while the Mac is offline.

## 6b-touch. Touch to talk + wake word off (issue #206, built 2026-12-09)

Long-press / mic button / tap-during-reply start a turn like the wake word
(`wake: "touch"` on `audio-start`, recorded on Conversations); per-display wake-word mode
(always / off / during meetings / during sleep hours) skips wake inference entirely. See
`TouchToTalkPlan.md`.

- [ ] **Press the Mute button on the Echo Show** and record: does
      `/sys/devices/platform/amazon-gating/state` read `1` while the red light is on (the
      app's chip should say "Mic off")? Does `getevent -lt /dev/input/event0` show
      `KEY_POWER`, and does the screen then turn off? If so, a ROM key-layout overlay for
      the `gating` device is the fix (the app can't intercept POWER).
- [x] #213 fills the meeting signal (`AssistantState.inMeeting`: the manual toggle, or a
      calendar event happening now where calendar events count — the Office default),
      which makes *Off during meetings* do something.
- [ ] Try the long-press on hardware: 500 ms hold, over photos, clock face, recipe, sleep.
- [ ] "In the dark: turn screen and mic off": check one real night in a dark bedroom.
      The camera's dark verdict should close the mic (wake trace `mic_paused 1`,
      ` mic=paused`, `n=0` lines), and a touch should reopen it (`mic_paused 0 ms=…`).
      Checked on 2026-12-09 only with darkness forced in a debug build.
- [ ] Truly-off backlight with a live touch panel needs the ROM: the app can reach only
      step 1/255 (`TouchToTalkPlan.md`). One option is a privileged helper or an
      overlay that writes `/sys/class/leds/lcd-backlight/brightness` 0 for the blackout.

## 6b-bedroom. Bedroom mode: clock face + sleep hours (issue #211, built 2026-12-09)

Room mode (Kitchen/Office/Bedroom, sent as `room_mode` on the notify hello), the clock
face idle screen (time, date, temperature, next event within 3 h via the new
`anamanti-agenda` push, next-alarm slot), and per-display sleep hours (blackout / dim red
clock, motion ignored, 10 s touch peek, held banners, muted ring, reply gain 0.35,
3-minute sunrise). See `DisplayUI.md` §5 and the Plan.MD decision row.

- [ ] **Verify darkness on the Echo Show**: the app keeps `FLAG_KEEP_SCREEN_ON` (the mic
      dies if the screen sleeps), so blackout is window brightness `0.0`
      (`BRIGHTNESS_OVERRIDE_OFF`) + an all-black frame. In a pitch-dark room, check with
      a phone camera at night exposure whether the LCD backlight still glows, and read
      `/sys/class/leds/lcd-backlight/brightness` during blackout. If it still glows, the next
      step is a mic foreground service so the screen can really switch off.
      *Checked over adb 2026-12-09 (`TouchToTalkPlan.md`):* the backlight is
      `/sys/class/leds/lcd-backlight` (0–255); a window override keeps `mScreenState=ON`,
      so `0.0` is the lowest *on* step (expected 1), the activity keeps running and the mic
      keeps capturing. Still needs the by-eye check at night.
- [ ] Check the reply gain (0.35) and the 3-minute sunrise feel right in a bedroom.
- [ ] Bedroom is touch only (wake word off at all hours) after 1.0.36: after the update,
      check the "Office" display (Bedroom room) shows *Off (touch only)* under Listening →
      Wake word without anyone touching Settings, and its `wake_trace.log` shows
      `wake_listen 0` and no detections through an afternoon of room talk.
- [x] Alarm clock (#212) fills the clock face's next-alarm slot (`setAlarms` →
      `nextAlarm`) and fades up through the sleep-hours sunrise (`alarmSunrise`, with the
      ramp's length passed to `ScreenBrightnessController.apply`); the Core finds the
      bedroom display from the rooms the notify hello announces (remembered with the
      timers, so it works while that display is offline).
- [x] DND (#213) reads sleep hours (`AssistantState.sleepActive`) as one of its inputs; the
      display-side "hold banners during sleep hours" is replaced by the Core-side hold.

## 6b-alarms. Alarm clock (issue #212, built 2026-12-09)

Time-of-day and repeating alarms on the timer design — `TimersPlan.md` § Alarms.

- [ ] Hear the gentle ramp, the three tones and the briefing on the Echo Show in a
      bedroom; tune `GENTLE_FLOOR` / `GENTLE_RAMP` and the tone levels if they're harsh.
- [ ] Try "Play my music" with Spotify linked and with radio only, and with the Core off
      (the bell must start within ~10 s).
- [x] The briefing speaks en / pt-BR / fr-CA (`lang::phrases`, the household's default
      language and its Piper voice) — #224.
- [ ] Hear a pt-BR and an fr-CA briefing through Piper on the Echo Show; fix any phrasing
      espeak reads badly.
- [ ] Snooze from another display's voice turn is allowed ("snooze" in the kitchen snoozes
      the ringing bedroom alarm); revisit if that surprises anyone.

## 6a. Proactive notifications (Approach A — shipped visual-only 2026-09-23)

The Anamanti Core can push visual notifications to the display over a persistent,
device-dialed Wyoming channel (`anamanti-hello` → `anamanti-notify`). Device: `start_notify_channel`
+ `rust/src/wyoming/notify.rs` (reconnect/backoff) → `NotifyEvent` FRB stream →
`NotificationController` + `NotificationBanner`. Anamanti Core: `NotificationService`
registry + server `anamanti-hello` arm + config-page **Notify** tab (`POST /notifications/test`).
Verified: mac `cargo test` + `clippy -D warnings`; device `cargo test` + `clippy -D warnings`;
`flutter analyze` + `flutter test` (incl. `notification_controller_test.dart`); FRB codegen.

Remaining (next phases, in rough order):
- [ ] **Verify on hardware**: hold the notify channel open, push from the Notify tab,
      confirm the banner appears on the Echo Show and reconnects after a Mac restart.
- [ ] **Spoken notifications + barge-in**: an opt-in `speak` flag that voices a
      notification via the playback path when idle, integrated with the wake-word
      state machine (queue while a turn is active; a wake word cancels it) + do not
      disturb: call `DndService::speech_gate` (issue #213) before speaking on a display
      and refuse with its message ("Office is in do-not-disturb"). Same for
      display-to-display announcements (#214).
- [x] **Do not disturb (issue #213, 2026-12-09)**: per-display DND reported on the notify
      hello (`dnd`) + `anamanti-dnd-update`; `NotificationService::notify` routes display by
      display and holds non-`alert` pushes for a display in DND in a queue saved to
      `dnd_path` (`anamanti_dnd.json`, ≤ 50 per display), delivered as one "While you were
      busy: N notifications" summary with the held `items` when DND ends; `alert` always
      goes through. Household quiet time (admin page / voice, `anamanti-quiet-time`), the
      `do_not_disturb` tool, and `DndService::speech_gate` for spoken pushes. Design:
      architecture.md §4 *Do not disturb*.
- [ ] **Verify DND on hardware**: from Music & Devices, send an `info` test to a display
      in DND (nothing shows, the toast says it is held), end DND on the display (the
      summary appears and expands), and send an `alert` (shows at once). Restart the Core
      in between to check the saved queue.
- [ ] **Reliable delivery** (beyond DND): send `anamanti-notify-ack` (constructor already
      exists in both crates), store-and-forward across *reconnects* for displays that are
      not in DND, TTL/dedup — a notification for a briefly disconnected display is still
      dropped (the DND hold queue only covers displays that reported DND).
- [ ] **Per-device targeting**: DND routing goes display by display, but a notification
      still goes to every connected display; there is no "send to the office only" yet.
- [ ] **Real producers**: wire the first non-test producer (calendar reminders from the
      existing `calendar.subscriptions` feed; later timers/alerts).
- [ ] **Security**: the notify channel widens the same unauthenticated-LAN surface the
      voice/control frames have (a push can render arbitrary text on the display).
      Gate behind the planned paired/TLS control channel (see §3/§7 secret-handling).

## 7. Tools & actions (agent capabilities)

Tool calling runs on the **rig** engine, now the default (`anamanti-core/src/llm/rig/`).
Adding a capability = one `VoiceTool` registered in `Tools::build`
(`llm/rig/tools/mod.rs`). See Plan §3 "Tool calling & actions" and architecture.md §8.

- [x] **Home Assistant fast path + `home_control` tool** (Part A P1,
      `plans/HomeAssistantPlan.md`): pre-System-1 string-matched home commands against a
      cached HA catalog, direct REST calls, `default_room` / `room` on audio-start,
      `exact_only` fireplace guard. Unit-tested offline; live dry run via
      `cargo test --lib live_dry_run -- --ignored --nocapture`.
- [ ] **Home Assistant live QA:** spoken commands on the Echo Show against the real HA
      (fast-path latency in the turn log: `path=home`).
- [x] **Home Assistant config page (P2):** Integrations → Home Assistant (URL, masked
      token, default room, read-only Test connection) + a Keys & Accounts entry;
      runtime-settable, persisted (0600), hub reconfigured live.
- [ ] **Deploy to production** (Mac mini): rebuild + runbook, then set the URL/token/room
      on Integrations → Home Assistant.
- [ ] **Display `room` setting:** device Settings → Display "This display is in…", sent
      as `room` on every `audio-start` (ship with Part B device work).
- [ ] **Home Assistant dashboard widget (Part B):** W0 on-device WebView spike first.

- [x] **Weather context**: inject a configured home location + units
      (`ANAMANTI_HOME_LOCATION` / `ANAMANTI_WEATHER_UNITS`) into the system prompt so
      "what's the weather" resolves "here" (`orchestrator::location_line`).
- [x] **Canonical household record**: the Anamanti Core now holds a persisted
      `Household` (home location + units + a roster of people with emails/phones,
      `settings::Household`). Location/units seed from the env at first boot, then are
      editable — along with the people — from the config page **Household tab**
      (`/household`); the prompt reads location + roster from the per-turn settings
      snapshot (`orchestrator::household_line`), so edits apply with no restart.
- [x] **Directions origin tracks the live household location**: the `directions_lookup`
      default origin now reads a shared `directions::LiveHomeLocation` handle
      (`LlmFactory.home_location`) instead of the startup env, so editing the home
      location on the Household tab changes the route origin with no backend rebuild
      (`SharedSettings::apply_household` calls `set` on the same cell).
- [x] **Speaker↔household reconciliation**: when an identified speaker's name matches a
      household member (case-insensitive, `Household::member_matching`), the prompt's
      identity line uses the roster's **canonical** name and notes their relationship
      ("You are speaking with Alice (parent), who lives here.") —
      `orchestrator::speaker_identity_line`.
- [ ] Still open: expose the roster **to the device** (a Flutter settings screen +
      Wyoming control frames) so it can be edited without the config page — larger,
      cross-crate (FRB codegen + protocol frames in both crates + Flutter UI).
- [x] Make **rig the default engine** + web search on by default (was opt-in).
- [ ] Verify on hardware: ask "what's the weather" with `ANAMANTI_HOME_LOCATION` set
      and a Tavily key — confirm the model calls `internet_search` and speaks a
      location-correct answer.
- [x] **Device-action framework**: the `anamanti-timer` frame + `set_timer`/`cancel_timer`
      tools emit a `DeviceAction` onto a per-turn channel that the Anamanti Core drains
      and relays on the turn socket (`orchestrator::drain_device_actions`). The seam is
      `LlmTurn.actions` (an `ActionSink`).
- [x] **Timers/alarms on-device** (unlimited concurrent): Rust `TimerManager`
      (`anamanti-display/rust/src/engine/timer.rs`) owns each countdown on the long-lived Network runtime
      (outlives the turn socket), fires a synthesized chime via the shared `PlaybackSink`,
      and emits `WakeWordEventKind.timer{Started,Finished,Cancelled}`. Flutter renders them
      (`anamanti-display/lib/src/ui/timers_overlay.dart`) two ways: a big, screen-filling display on
      the idle screen (one timer fills the screen, 2–3 sit side by side, 4+ tile into a grid;
      each shows its name, a large mm:ss readout, and a circular ring that drains full→empty),
      and a compact chip row top-center while a conversation is on screen (the turn wins the
      screen). Unnamed timers read "Timer" (numbered only when several coexist).
- [x] **Timer alarm = bell + Piper voice**: on fire the device rings a two-strike bell
      (`alarm_pcm`), then requests "Time's up for {name}" from the Anamanti Core via the
      project-local `anamanti-speak` frame — the Mac synthesizes it with Piper and streams
      the audio back into the same `PlaybackSink` (plays right after the bell). Bell-only
      when the Mac is unreachable (offline). See `Pipeline::announce` + `server.rs`.
- [x] **Immersive kiosk display**: `SystemUiMode.immersiveSticky` in `main()` hides the
      status + navigation bars (verified on device); the big timer layout also wraps in a
      `SafeArea` as belt-and-suspenders.
- [ ] **Verify timers on hardware (audio)**: "set a 5-minute pasta timer" → ring drains +
      counts down → **bell rings twice then "Time's up for pasta"** at zero; "cancel the
      pasta timer" / "cancel all timers"; two concurrent timers; a timer keeps running (and
      still bells) after the Mac disconnects mid-countdown. (Needs a spoken turn to set the
      timer + the Mac Anamanti Core + Piper running; not drivable headlessly.)
- [x] **Dedicated weather tool + display** (2026-09-25, see `WeatherPlan.md`): the
      `weather_lookup` / `close_weather` rig tools fetch a structured current + 7-day
      forecast from the keyless **Open-Meteo** API (behind a `WeatherProvider` trait) and
      push it over a new **`anamanti-weather`** frame. The device renders a full-screen
      **weather screen** (today's conditions with big imagery + a 7-day row) on a voice
      ask, and shows a **small icon + current temperature beside the idle clock** kept
      fresh by an always-on periodic push (`WeatherService` → the persistent
      `role=weather` channel). Suites green; **pending on-device QA** (§4 of the plan).
- [x] **Places tool + display** (2026-09-28, see `PlacesPlan.md`): the `places_lookup` /
      `close_places` rig tools query the **Google Places API (New)** (behind a
      `PlacesProvider` trait, `GOOGLE_PLACES_API_KEY` secret, runtime-settable on the Tools
      tab; no keyless fallback) and push a place card over a new **`anamanti-place`** frame.
      The device renders a full-screen **place card** (`PlaceView`: photo + name, address,
      hours + open-now, rating, phone, website). Ambiguous queries disambiguate over the
      follow-up loop; a **route-only System-1 `place` intent** classifies then defers to
      System-2. Suites green (Core lib 320+places, device-rust 96, Flutter 107); clippy +
      `dart analyze` clean; FRB codegen clean. **Pending on-device QA** (§4 of the plan):
      release APK, set `GOOGLE_PLACES_API_KEY` + a `home_address`, ask "what are the hours
      for <cafe>" → card with photo + hours; confirm disambiguation and voice/touch close.
- [x] **Live NVR camera view** (2026-10-20, see `CameraPlan.md`): "show the front door" →
      the speaking display plays the Reolink RLN8-410's channel-5 RTSP sub-stream full
      screen (`CameraView`, vendored+patched `video_player_android`, platform view). Core
      fast path + `show_camera`/`close_camera`, `anamanti-camera` frame, stream URL via
      `anamanti-get-camera-stream`. Suites green (Core lib 712, protocol 34, device-rust 122,
      Flutter 282); Core verified end to end with a test copy. **Pending on-device QA:**
      deploy Core (add the `camera` block + `REOLINK_PASSWORD` to prod) and the APK, then
      "show me the front door" → video in ~2–4 s; "close it"; 60 s auto-close.
- [ ] **Camera — follow-ups** (deferred, `CameraPlan.md` §6): touch entry (idle-screen icon +
      `cameraEnabled` setting); config-page drawer (runtime-settable camera config +
      password); Core snapshot fallback when RTSP fails; the automatic "someone's at the
      door" pop-up (trigger TBD — no NVR polling); more cameras by voice (just config).
- [x] **Directions / traffic (voice-only)** — shipped: the `directions_lookup` rig info
      tool returns real distance, travel time, and **live traffic** between two places
      (`driving`/`walking`/`cycling`). Lives in `anamanti-core/src/directions/` behind a
      `DirectionsProvider` trait; v1 backend is **Mapbox** (`MAPBOX_TOKEN`, provider
      selected by `ANAMANTI_DIRECTIONS_PROVIDER=mapbox`), geocoding v6 + Directions v5
      `driving-traffic` (traffic-aware ETA + typical-time delta → a spoken "traffic is
      heavy/normal/light" note). The origin defaults to `ANAMANTI_HOME_LOCATION`;
      distances follow `ANAMANTI_WEATHER_UNITS`. Absent token → tool not advertised.
- [ ] **Directions — follow-ups** (deferred): (a) alternate providers behind the same
      `DirectionsProvider` trait — Google (best traffic, stricter ToS), HERE/TomTom, or
      keyless OSRM (no live traffic); (b) **render the route/map on the display** (v1 is
      voice-only) — a Flutter map surface fed a polyline over FRB; (c) transit/departure
      times and multi-stop; (d) verify on hardware ("how long to drive downtown?" with a
      `MAPBOX_TOKEN` + `ANAMANTI_HOME_LOCATION` set → model calls `directions_lookup` and
      speaks a traffic-correct ETA).
- [x] **Query/list timers** by voice ("how long left?", "which timers are running?") —
      done 2026-12-05: the Core owns the timers (`plans/TimersPlan.md`) and lists them in
      every System-2 prompt; System-1 `timer_query` answers from the same list.
- [x] **Calendar (read-only, web .ics)** — shipped: the `calendar_lookup` rig info tool
      reads one or more web iCalendar subscriptions (`ANAMANTI_CALENDARS`, `webcal://`
      accepted), expands `RRULE` recurrences in the query window, and filters by
      time / person (fuzzy name match) / free text. Lives in `anamanti-core/src/calendar/`
      behind a `CalendarSource` trait.
- [ ] **Calendar — follow-ups** (deferred): (a) authenticated **CalDAV**
      (`REPORT calendar-query`, which unlike a static `.ics` supports server-side
      `time-range` filtering) and/or macOS **EventKit** / Google Calendar OAuth
      sources behind the same `CalendarSource` trait; (b) canonicalize the `person`
      filter against HelixDB `Entity`/`User` nodes (disambiguate "Mike" via the graph)
      instead of matching only the names present in the feed; (c) write actions
      (create/RSVP) — out of scope for the read-only cut; (d) **background refresh +
      stale-while-revalidate** so lookups are always served from a warm cache and a
      slow/failing feed falls back to last-good bodies, plus conditional GET
      (ETag/`Last-Modified`) + gzip to make refreshes cheap. (Today: a synchronous
      TTL cache, `ANAMANTI_CALENDAR_CACHE_TTL`, default 300 s.)
- [x] **Cadora / NextHaul — move to the Cloudflare API (phase 1, Core done 2026-10-20)**.
      Cadora replaced the Fly server with Workers at `https://api.getcadora.com` (all
      routes under `/cadora/*`; Fly scaled to zero 2026-10-17). The Core stays a pure API
      client (`vl_…` voice-link token, `/voice/command` + `/voice/links/redeem`).
      `cadora::DEFAULT_BASE_URL` is now `https://api.getcadora.com/cadora`;
      `normalize_base_url` maps blank / the retired Fly host to it and adds `/cadora` to a
      bare `api.getcadora.com` origin (so a stale seed or persisted value self-heals);
      errors read the Workers `{code, message}` shape (legacy `error` still accepted),
      tolerate a non-JSON error body, and a `429` redeem says to wait. Note
      `/voice/command` answers `ok:true` even on a server-side failure — its apology
      `speech` is relayed verbatim.
- [x] **Cadora / NextHaul saved recipes + signed-in link (Core done 2026-10-27)**: the
      `saved_recipes` tool (search / show on the recipe screen / ingredients / add
      ingredients to the shopping list) over the Core's own identity-api session
      (`cadora/apps.rs`, `HouseholdApps`), linked per app with a 6-digit family invite code
      (Integrations → Cadora / NextHaul). `shopping_list_add` now writes to NextHaul
      (sync push) when linked, else Cadora (voice API); `cadora.shopping_app` picks when
      both are. Cadora linking also mints the Core's voice link (calendar).
- [ ] **Link production to NextHaul / Cadora with family invite codes**: deploy the Core,
      then Integrations → Cadora / NextHaul → enter a code from each app's Settings →
      "Invite with a code". Verify on hardware: "what recipes do we have?", "show
      [a saved recipe]" fills the recipe screen, "add the [recipe] ingredients to the
      shopping list" and "add milk" land in the NextHaul app; "put X on the calendar" lands
      in Cadora. The Core shows up as member "Anamanti" in each household.
- [ ] **Cadora server follow-ups found while integrating (cadora repo, not this one)**:
      (1) `/cadora/voice/command` `add_shopping_item` still writes `public.list_item`, but
      NextHaul reads `nexthaul.list_item` since the Slice 7b cutover — voice adds from a
      NextHaul-minted voice link (Alexa / Google / old Anamanti links) no longer reach the
      NextHaul app. (2) No server-side recipe search: the Core pulls the whole sync stream
      and searches locally; a `GET /nexthaul/recipes/search` would be cheaper. (3) Cadora's
      sync pull returns raw `select *` rows (array/numeric columns as Postgres literals),
      unlike NextHaul's `to_json` — the Core reads Cadora recipe detail from
      `/cadora/recipes/detail` to avoid that.
- [ ] **Re-pair production with Cadora**: the old `vl_` token was minted against the
      retired backend. Deploy the Core, then link on Integrations → Shopping & calendar:
      either a 6-digit code from NextHaul (blocked until NextHaul's Voice & Integrations
      screen targets `api.getcadora.com/cadora` — its `AppServerConfig` still defaults to
      Fly), or a `vl_…` token minted in the **Cadora web app → Settings → Voice assistants
      & integrations** (type *Other*), pasted under *Advanced*. Then verify a voice add
      shows up in the NextHaul app.
- [x] **Cadora calendar add (phase 2, Core done 2026-10-20)**: the `calendar_add` rig
      tool ("put soccer on the calendar Thursday at 4") over Cadora's `add_event` voice
      action (Cadora #231, live in production) — same `vl_…` link token, no user sign-in.
      The seam is now `CadoraController` (`CadoraCommand::AddItem | AddEvent`); both tools
      are advertised from one link. The model passes `date` (YYYY-MM-DD) + optional 24-h
      `start_time`/`end_time`; `cadora::resolve_event_times` turns that into RFC 3339 with
      the Core's local offset for that date (DST-correct, independent of Cadora's household
      timezone), a bare date for all-day, and an end ≤ start crosses midnight. One-off events
      only (no recurrence); household-visible, attributed to the link's member.
- [ ] **Verify calendar add on hardware**: after re-pairing, say "put soccer on the
      calendar Thursday at 4", "Friday is pizza day", "dentist on the 3rd from 9:30 to
      10:15" — confirm the spoken confirmation names the right day/time and the events
      appear in the Cadora app. Optional follow-ups: recurring events (needs an rrule on
      Cadora's side), and reading Cadora's ICS feed (`/cadora/calendar`) via
      `calendar.subscriptions` so `calendar_lookup` sees added events.
- [ ] **Reminders** (deferred): pick a backend — macOS EventKit (local, no OAuth),
      Google Tasks/Calendar (OAuth), or generic CalDAV.
- [x] **Recipe voice navigation + screen context (2026-09-25)** — the guided-recipe
      screen ([`RecipePlan.md`](./RecipePlan.md)) is drivable by voice: switch tabs and
      scroll the panes (and close it) via a new **`recipe_control`** rig tool →
      `navigate`/`scroll` sub-actions on the `anamanti-recipe` frame (both `protocol.rs`
      files, round-trip tested). The device sends **display context** to the Core — a
      **general, extensible** channel (`protocol::display_context` → a `DisplayContext`
      enum, recipe being the first screen): each turn's `audio-start` carries a `screen`
      block discriminated by `kind` (today `recipe`: title, tab, scroll at-top/at-bottom,
      counts), injected into the turn's system prompt via `display_context_line` (one arm
      per screen). First device→Core context channel; piggybacks on `audio-start`. A new
      voice-controllable screen (music/weather/photos) = a `DisplayContext` variant + a
      prompt-line arm + a device `set_<screen>_context` setter. New
      `RecipeNavigate`/`RecipeScroll` FRB events + a `set_recipe_context` FRB call; touch
      stays in sync via `RecipeController`/`AssistantState`.
- [ ] **Verify recipe voice control on hardware**: with a recipe up, say "show the
      ingredients" / "go to the steps" / "scroll down" / "back to the top" / "close the
      recipe" and confirm the screen reacts and the model reliably calls
      `recipe_control` / `close_recipe` (needs the Mac Anamanti Core + a spoken turn;
      not drivable headlessly).
- [x] **Recipe go-to-step highlight + recipe questions (2026-10-19)** — "go to step N" /
      "next step" scrolls the step into view and highlights it (`recipe_control`
      `go_to_step` / System-1 `recipe_step` → `anamanti-recipe` `step`); the recipe screen
      context carries `highlighted_step` + the ingredient/step lines so "how many tomatoes?"
      is answered from the screen (System-1 `recipe_ingredient` conditional lookup, else the
      System-2 prompt). See [`RecipePlan.md`](./RecipePlan.md).
- [ ] **Verify recipe steps + questions on hardware** (release APK + matching Core): with a
      long recipe up, "go to step 7" lands step 7 on screen highlighted; "next step" →
      step 8, and each jump reads the step aloud; "how many tomatoes do I need?" answers from the recipe (check the Core log
      for `system1 … recipe_ingredient` vs a System-2 answer); re-run the System-1
      calibration corpus (`tests/system1_calibration.rs --ignored`) against the live
      backend for the two new intents.
- [x] **Music now-playing UI + on-screen & voice control (MusicPlan P6, PR #91)** — a
      persistent `role="music"` push (`NowPlayingService`, polled every
      `music.nowplaying_refresh_secs`), the compact `MusicControlOverlay` +
      `NowPlayingView` / `NextUpView`, on-screen transport over `anamanti-music-control`,
      and voice via the `music_screen` tool + `DisplayContext::Music`. Brought up to date
      with main 2026-10-14 (shared protocol crate, `VoiceTool` registry, shared push-channel
      driver on both sides).
- [ ] **Verify music on hardware**: with Spotify linked and a track playing, confirm the
      overlay appears within one poll, tap → now-playing → up-next and back, the transport
      buttons + volume act on the speakers, and say "show me what's playing" / "what's up
      next" / "hide the music" / "what's this song?". Also confirm a recipe/weather/place
      push hides the music full screen, and that the Core logs no Spotify reads while no
      display is connected.
- [ ] **Test-fixture cleanup**: migrate the remaining ~11 Dart test files' private
      `WakeWordEvent` factories (`_ev`/`_event`/…) onto
      `test/support/wake_word_events.dart`'s `wakeEvent(kind, …)`, so adding an FRB event
      field is one edit.
- [ ] **Small music model cleanup**: `MusicData` repeats `QueueTrack`'s four track fields
      (title/artist/album/artwork); consider composing a `QueueTrack`. Low value — only if
      the shape changes again.

## 8. In-app APK auto-updater (shipped 2026-10-01 — verify on hardware)

Self-rolled OTA updates from Cloudflare R2, replacing reliance on Obtainium (kept in
parallel for now). Code + tests landed (see [`UpdaterPlan.md`](./UpdaterPlan.md) and
Plan.MD): Rust fetch/stream-download/SHA-256-verify (`ureq`+rustls, `rust/src/update/`
+ `rust/src/api/updater.rs`), a native `anamanti_display/updater` MethodChannel +
`InstallReceiver` (`PackageInstaller`), the Flutter `UpdateController` + `UpdateBanner`
+ Settings → Updates, and the `selfUpdate`/`fdroid` build flavors. Suites green (Rust
`cargo test`/clippy, `dart analyze`, `flutter test` incl. `update_controller_test.dart`,
FRB codegen pinned 2.11.1). **Not yet run on real hardware.**

One-time ops (owner; not in this repo):
- [x] ~~Generate + back up the one release keystore~~ — superseded 2026-12-23: the
      fleet's signing key is **this Mac's `~/.android/debug.keystore`** (SHA-256
      `6b56aa…97ec`); never add a release keystore. Still to do: **back up that file**
      and never commit it. Keep the key + `applicationId` constant forever (a
      self-update needs a matching signature). See `plans/OtaMechanism.md`.
- [ ] Create the R2 bucket, attach the custom domain (e.g. `dl.example.com`), add a
      ~60 s edge-cache rule on `latest.json` (or purge each release). `npx wrangler login`.
- [ ] On the Echo Show, grant this app "install unknown apps" once (adb / Settings).

Remaining:
- [ ] **Build-risk gate first:** `flutter build apk --release --flavor selfUpdate
      --target-platform android-arm` must succeed — proves `ring` cross-compiles for
      32-bit armv7 via cargokit/NDK (the one real build risk). (`cargo ndk -t
      armeabi-v7a -p 30 build --release` is a faster Rust-only pre-check.)
- [ ] **End-to-end on hardware:** set a real `updateBaseUrl` (Settings → Device → Updates),
      publish a higher-`versionCode` signed APK + `latest.json` via
      `anamanti-display/scripts/release-r2.sh`, then confirm: banner appears → download
      with progress → SHA-256 passes → unknown-sources prompt → system install →
      relaunch at the new version. Also confirm a **bad sha256** aborts + cleans up.
- [ ] **Confirm the `fdroid` flavor** (`flutter build apk --release --flavor fdroid`)
      has no Updates UI/banner and no `REQUEST_INSTALL_PACKAGES` in its merged manifest.
- [ ] Later: **retire Obtainium** + the GitHub Releases workflow once the in-app path
      is proven; actually publish the F-Droid build.
- [ ] Follow-up (security, shared with §3/§6a): the `latest.json`/APK ride plain HTTPS
      from an owner-controlled host, integrity-pinned by SHA-256 — fine today; revisit
      if the distribution host isn't trusted.

## 9. Bilingual en + pt-BR (implemented 2026-10-20 on branch — `plans/BilingualPlan.md`)

- [ ] **Owner decision:** cross-language memory recall on the kept nomic embedder is weak
  (en question → pt fact recall@3 6/12, pt → en 2/12; same-language 12/12). Accept, or switch
  the embedder (multilingual local model / `openai`)? `examples/bilingual_recall.rs` re-measures.
- [ ] Production rollout (needs go-ahead): pt_BR Piper voice + a second Piper on its own port,
  `language` / `tts_voices` / `tts_addrs` in prod `anamanti.json`, redeploy (BilingualPlan §9).
- [ ] System-1 for pt `weather` / `weather_dismiss` / `place_dismiss`: re-run
  `calibrate_portuguese` after a model update; enable each once nothing resolves into it wrongly.
- [ ] Very short single words (< 250 ms voiced, e.g. a clipped "para") end the turn as silence
  (VAD `MIN_SPEECH_ONSET`) — language-independent; revisit if it shows up with real voices.


## 10. Website (`website/`, multi-page redesign 2026-10-23)

Six static pages (overview, core, display, hardware, integrations, technology) with a shared
header/footer and screenshots from the live install. Pushed as-is; remaining work:

**Privacy pass (before the site is public)**
- [ ] Review/blank household details in Core screenshots: memory graph (`core-memory-graph.jpg`
  — local shops, "Kitchener"), Voice transcript fixes (`core-voice.jpg` — Zehrs, Kitchener,
  Weber), real transcripts + speaker names (`core-conversations.jpg`, `core-overview.jpg` "Last
  turns"), Mac file paths (`core-memory.jpg` Store card).
- [ ] Decide whether the festival street photo (distant crowd) is OK in `display-idle.jpg`,
  `display-notification.jpg`, `display-listening.jpg`.
- [ ] Confirm the Integrations/Overview shots don't reveal anything else you'd rather not show
  (the default room "Kitchen", recipient counts, the Tavily/OpenRouter choices).

**Missing screenshots (need a spoken turn on a display)**
- [x] Conversation panel (transcript + streaming reply bubbles). (captured 2026-10-23 on Office)
- [x] Timers: full-screen card(s) and the compact chip row. (captured 2026-10-23 on Office)
- [x] Weather full screen and the 7-day view. (captured 2026-10-23 on Office)
- [x] Place card. (captured 2026-10-23 on Office)
- [x] Live camera view (decide if the front-door feed is OK to publish). (captured 2026-10-23 on Office)
  - [x] Confirm the front-door frame (`display-camera.jpg`: porch, driveway, a parked car) is OK public. (owner OK, 2026-10-23)
- [x] Full-screen radio + Spotify now-playing and the compact bar (captured 2026-10-23). Up Next list not yet captured.
- [ ] People / "Add a voice" enrolment flow. (Away-mode dim clock captured 2026-10-23.)
- [x] Then replace the text-only "Full-screen moments" cards on `display.html` with these.

**Content**
- [x] (2026-10-23: waitlist + contact forms on /join, stored in D1 `anamanti-site`.) Real calls to action: there is no repo/docs/contact link yet (license is TBD). Decide
  whether to link GitHub, a waitlist, or nothing.
- [ ] Re-word "in testing" when multilingual mode (en + pt-BR cross-language voiceprint + memory testing) and the Companion app ship; add languages as they pass.
- [ ] Add Companion phone app screenshots once it's been tried against a live Core.
- [x] An Echo Show setup guide (LineageOS flash, AEC shim, installing the APK), or a link to one.
- [x] (2026-10-23: CC BY-SA photo by Fitzyraz with an Anamanti screen composited, credited on /hardware.) Product photo of a real Echo Show on a counter (the site only uses CSS bezels).
- [x] Reconcile doc nits found while writing: slideshow interval 5 s (README) vs 3 s
  (DisplayUI.md); memory_plan.md header still says SQLite is the default recall backend.

**Site plumbing**
- [x] Favicon + social share image (og:image is a relative path; make it absolute once the
  domain is fixed).
- [x] Self-host the Google Fonts (privacy-consistent with the product's pitch).
- [x] Image weight: 4.6 MB of JPEGs. Add WebP/AVIF + `srcset`, or downscale the console shots.
- [x] (2026-10-23: website-src/build.py + partials.) Header/footer are duplicated across six pages (no build step). If pages grow, add a tiny
  include step to `deploy-website.yml`.
- [x] First deploy: confirm the renamed workflow (`deploy-website.yml`) runs on merge and that
  Cloudflare serves clean URLs (`/core` → `core.html`).

**Added 2026-10-23 (domain, waitlist, guide)**
- [ ] Screenshots still to capture: People / "Add a voice" enrollment flow; the music Up Next list.
- [ ] Waitlist/contact notifications: nothing emails you when a form is submitted yet. Read them with
  `npx wrangler d1 execute anamanti-site --remote --command "SELECT * FROM contact WHERE handled = 0"`,
  or add an email/Slack hook in website-worker/index.js.
- [ ] Spam: honeypot + 5/hour/IP rate limit only. Add Cloudflare Turnstile if spam shows up.
- [x] (set 2026-10-23) Set an `IP_SALT` Worker secret (`npx wrangler secret put IP_SALT`) so IP hashes aren't
  derivable from the default salt.
- [ ] Install guide: re-check firmware ranges against the XDA first posts (they blocked automated
  access); decide whether the Display APK link goes public or stays waitlist-only.
- [ ] Confirm the CI token (`CLOUDFLARE_API_TOKEN`) has D1 + Workers Routes permissions, or keep
  deploying routes/D1 changes locally with `npx wrangler deploy`.
