# Custom Wake Words ("Create your own wake word")

**Status:** built 2026-11-29 (display wizard, Core training studio, household sync,
admin console, optional download). Not yet field-tested with real recordings.
**Owner decisions (2026-11-29):**
- A household creates its own wake word (ours: **"Okay Brutus"**) on a display, with
  no files, adb or Python. This lifts the v1 "no custom training" rule.
- **Synthetic voices come from Piper only.** ElevenLabs is out: its Prohibited Use
  Policy §12 forbids using its output to train models.
- **Training runs in the Core, in pure Rust.** Only openWakeWord's small classifier
  head is trained (~50k parameters), on top of the frozen melspectrogram + embedding
  models the display already ships. The runtime is unchanged: the result is one more
  classifier `.onnx` the display's `tract` loads.
- **Negatives are local by default.** An opt-in "extra training data" download (a 4 GB
  slice of openWakeWord's ACAV100M features) is offered on the admin console. Its
  licence is CC BY-NC-SA 4.0 (non-commercial), so it needs an explicit yes, and models
  trained with it are tagged.
- **Recording is guided**: the screen prompts each take.

## The feature-framing fix (ships with this, helps every wake word)

Building this showed that the display computed openWakeWord features differently from
upstream. It fed each 80 ms chunk to the melspectrogram model without the previous
480 samples, so it got 5 mel frames per chunk instead of 8 and dropped 30 ms between
chunks. Its embedding windows also ended partway through a chunk. Stock `hey_jarvis`
scored a mean of **0.70** on 60 Piper "Hey Jarvis" clips this way; with upstream
framing it scores **0.999** (100% over 0.45).

Look-alikes such as "Hey Travis" stayed low (0.12 at most). This matches the
kitchen's first-try misses at 0.30–0.45. `detector.rs` now uses upstream framing, and
the Core's `features.rs` matches it. A shared fixture
(`anamanti-core/tests/fixtures/wakeword/display_embeddings.json`) pins the two
together, and the result was checked against a Python version of upstream's
`AudioFeatures` (identical after the 10-chunk warm-up, within 0.6%).

## How it works

```
Display wizard ──FRB──> rust/api/wakeword.rs ──anamanti-wakeword (control)──> Core wakeword::Studio
  takes: sample_recorder tap → on-device check → upload one clip per frame
Core job: synthesize (studio Piper) → featurize (+ augment) → train → evaluate → export ONNX → tract self-test
Core ──role="wakeword" push (WAKEWORD_ACTIVE / WAKEWORD_PROGRESS)──> every display: download, check sha256, switch
```

### Display (`anamanti-display/`)

- **Where it lives:** Settings → Listening → Wake word → **Custom wake words**
  (`lib/src/ui/wakeword/wake_word_studio_screen.dart`). It lists the household's words,
  has "Create your own wake word", and has the "Use the household's wake word" switch
  (`AppSettings.followHouseholdWakeWord`).
- **The wizard** (`wake_word_wizard.dart`) has these steps:
  1. **Name.** The family types the phrase. The Core checks it (syllables; warns about
     one word, common words, digits). "Hear how it's said" plays it in the reply voice.
  2. **Say it.** Each person gives their name, then says the phrase **30 times** when
     the screen says "Say … now". Each take is a 2.8 s window that starts 0.4 s before
     the prompt.
     - It is checked on the device (`sample_recorder::analyze`): no speech, too quiet,
       too early, cut off, clipped or too long. A failed take gets a plain hint and is
       done again.
     - Good takes upload in the background.
     - Then the person says **~10 near-misses** ("Okay Bruce", "Hey Brutus", "Okay,
       but…") when prompted, as one `near` recording.
  3. **Talk.** A minute of normal talk or the read-aloud lines (`speech`).
  4. **Room.** A minute of the room's usual noise (`background`).
  5. **Train.** About ten minutes. The screen can be left, and a notification says when
     it's ready.
  6. **Test.** The candidate is downloaded and this display switches to it, with
     **test mode** on (a hit starts no turn). Hits are counted from the live score in
     the level stream. The family can use it on all displays, record more and retrain,
     or keep the old word.
- **Following the household** (`lib/src/wakeword/wake_word_sync.dart`): on each
  `WAKEWORD_ACTIVE` push, a display that follows downloads the model if needed. It then
  checks its sha256 and that it was trained for this app's feature models, and
  switches with `applyWakeWord`, which brings the model's thresholds. Choosing a word
  by hand stops that display following.
- **Models** are kept in the wake-word model folder as `custom_<slug>_v<n>.onnx` + `.json`
  (two versions kept).

### Core (`anamanti-core/src/wakeword/`)

| Module | Role |
|---|---|
| `mod.rs` | `Studio`: control actions, one-at-a-time job worker (an interrupted job resumes at boot), push channel, optional download |
| `store.rs` | `<db dir>/anamanti_wakeword/`: projects, raw audio, work files, models, caches. Atomic writes, sanitized ids, limits (10 projects, 8 people, 60 takes each, 5 min per recording kind, 150 MB) |
| `phrase.rs` | phrase check, near-misses (sound-alike leads such as ok/okay/oh are never negatives), read-aloud lines, generated everyday sentences |
| `synth.rs` | Piper client with per-request speaker; falls back to the live voice (never switching it) when the studio Piper is down |
| `augment.rs` | windowed-sinc resampler, speed, gain, noise mixing, synthetic reverb, far-field low-pass, step-aligned placement |
| `features.rs` | the frozen models (embedded with `include_bytes!`) with upstream framing |
| `windows.rs` | f16 window files (memory-mapped), `.npy` reader |
| `train.rs` | the MLP with hand-written backprop, Adam, hard-example mining, negative-weight ramp, checkpoints |
| `onnx_export.rs` | opset-13 graph using only `hey_jarvis.onnx`'s ops; `self_test` through tract |
| `eval.rs` | false rejects on held-out real takes, false accepts per hour, threshold choice, quality rating |
| `job.rs` | the stages, each resumable |
| `negatives_download.rs` | the opt-in ACAV slice + validation set (range requests, resumable) |

**Training data:**
- **Positives:** real takes (×10, gently augmented; one take in five per person is held
  out) and Piper takes (1,500 across ~900 speakers, ×2).
- **Negatives:**
  - each take cut at its word gap ("Okay…" / "…Brutus" alone);
  - Piper near-misses;
  - the household's **near-miss recordings** (the biggest single improvement);
  - household speech and background;
  - generated everyday sentences, cached across projects;
  - optionally the ACAV slice.

**Services:** the studio Piper is its own `wyoming-piper` on port 10210, voice
`en_US-libritts_r-medium`. It is separate from the reply voice because wyoming-piper
holds one voice behind one lock. `anamanti.json` `wakeword{…}` sets it.

**Admin console:** Voice → Custom wake words (`/voice#wakeword`) shows progress,
accuracy, threshold and quality, with Retrain / Stop / Use on all displays / built-in /
Delete buttons and the optional download.

**Dev runner:** `cargo run --release --example wakeword_train -- <dir> "Okay Brutus" <takes> [background.wav speech*.wav near*.wav]`
runs the same job without a display (`WW_RETRAIN`, `WW_STEPS`, `WW_NEG_WEIGHT` knobs).

## Measured so far (stand-in voices, 2026-11-29)

No real household recordings exist yet. The tests used macOS `say` voices as the
"household": 4 voices × 30 takes plus speech, background and near-miss recordings.
They were scored by the **display's own detector** on held-out clips, in two sets:
- **household:** new takes and sentences from the 4 voices;
- **unseen:** 7 other voices.

| Model | Household: heard / false wakes | Unseen: heard / false wakes |
|---|---|---|
| Takes only (no speech recording) | 88% / 52 of 70 (unseen) | |
| + speech, partial negatives, aligned placement | 87.5% / 13 of 40 | 80% / 19 of 70 |
| + household near-miss recordings (negative weight 200) | 81% / 0 of 40 at threshold 0.05 | 79% / 3 of 70 |
| same, negative weight 80 (default) | 81% / 2 of 40 at 0.3 | 84% / 1 of 70 at 0.3 |
| same + hardened validation (Core-chosen threshold 0.90) | 72% / 1 of 40 | 64% / 4 of 70 |

Near-miss recordings in the household's own voices removed the minimal-pair false wakes
("Okay Bruce", "Hey Brutus"). Two things are **not settled**:
- **Run-to-run variance is large** on this small stand-in set.
- **The Core's own threshold choice is still too conservative.** Held-out takes from
  the same session make the validation look perfect. Validation now adds three harder
  copies of each held-out take, and relaxes to one false accept per set when the strict
  pick misses more than 20%, but it still chose 0.90 in the last run.

Real voices should behave better than robotic `say` voices; this is unverified. The
wizard's Test step and the Sensitivity slider are the family's safety net until it is
tuned on real recordings.

## Open items

- Field test with real household recordings, then tune the negative weight and
  threshold floor.
- Children's voices are under-represented in Piper; the wizard asks everyone to record.
- A non-English phrase is pronounced by English Piper voices; rely on real takes.
- Harvest real false wakes (a wake followed by an empty turn) as negatives.
- The shipped `hey_jarvis` and the other pretrained openWakeWord classifiers are also
  CC BY-NC-SA (a licensing follow-up).
