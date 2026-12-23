# OTA Release Mechanism — Anamanti Display

How a new build of the **Anamanti Display** app reaches the Echo Show fleet.
This is the operational source of truth; [`RELEASING.md`](../RELEASING.md) is the
short version (rewritten 2026-12-23 to match: its old "create a release keystore /
migrate off the debug key" steps are withdrawn).

> **TL;DR.** The fleet self-updates through an **in-app updater that polls Cloudflare
> R2**. You publish a release by running **`anamanti-display/scripts/release-r2.sh`
> from this Mac** (it builds the APK, writes `latest.json`, uploads both to R2).
> The whole fleet is **debug-key signed** — keep it that way (every build must match
> the installed signature or the self-update is rejected). The GitHub Actions /
> Obtainium path is **not** how the fleet updates.

## Two paths (only the first is real)

1. **In-app R2 updater — THIS is the live mechanism.** The `selfUpdate` build flavor
   ships a Rust updater (`anamanti-display/rust/src/update/mod.rs`, FRB
   `check_for_update` / `download_update`) that fetches `<updateBaseUrl>/latest.json`,
   compares `versionCode` to the running build, downloads the APK, verifies its
   SHA-256, and installs via `PackageInstaller`. Base URL is a device setting
   (`AppSettings.updateBaseUrl`, Settings → Device → Updates), default
   **`https://releases.immediacy.app/anamanti`**. Design: [`UpdaterPlan.md`](./UpdaterPlan.md).

2. **GitHub Actions + Obtainium — legacy, effectively dead.** `.github/workflows/release.yml`
   builds on a `v*` tag, signs with a **release** keystore (from the `ANDROID_KEYSTORE_*`
   secrets in the `production` environment) and publishes a GitHub Release that Obtainium
   polls. Two reasons it does not update the current fleet: (a) recent runs fail at the
   signing step, and (b) even when it worked it produced a **release-signed** APK, which a
   **debug-signed** fleet refuses to install (signature mismatch). The last GitHub Release
   is `v1.0.22`. Don't rely on tagging to ship; use path 1.

## Signing reality (read before you touch keys)

- The installed app across the fleet (and the R2-published APK) is signed with the
  **Android debug key** (`CN=Android Debug`, this Mac's `~/.android/debug.keystore`,
  SHA-256 `6B:56:AA:28:…:97:EC`). `release-r2.sh` has **no** `key.properties` / release
  keystore, so `flutter build apk --release` falls back to the debug key — *consistently*,
  which is why self-updates succeed.
- **Do not** introduce a release keystore (or let CI's release-signed APK onto a device)
  without a planned migration: Android's `PackageInstaller` self-update requires the new
  APK's signature to match the installed one. A key change makes every display reject the
  update until the app is uninstalled + reinstalled on each device.
- There is no Anamanti release keystore on this machine today anyway.
- **Back up `~/.android/debug.keystore`.** It is the fleet's only signing identity: a
  different machine's debug key is a different key, so losing this file means no display
  can be updated again without a reinstall.
- **Check the signer** of the APK you publish (needs a JDK: the Android Studio JBR):
  ```bash
  export JAVA_HOME="/Applications/Android Studio.app/Contents/jbr/Contents/Home"
  APKSIGNER="$(ls -1 "$HOME"/Library/Android/sdk/build-tools/*/apksigner | sort -V | tail -1)"
  "$APKSIGNER" verify --print-certs build/app/outputs/flutter-apk/app-selfUpdate-release.apk \
    | grep -i 'SHA-256'   # must be 6b56aa286ccca32e311799fa8d5d063b359c10fa327ee1abe09e68afe11d97ec
  ```

## Cutting a release

1. **Bump the version** in `anamanti-display/pubspec.yaml`
   (`version: 1.0.x+N`). The `+N` build number **is** the Android `versionCode` and
   **must strictly increase** every release — the updater compares `versionCode`.
   Land it on `main` (historically via a small `release-1.0.x` PR).
2. **Publish to R2** from `anamanti-display/`:
   ```bash
   R2_BUCKET=immediacy-releases \
   UPDATE_BASE_URL=https://releases.immediacy.app/anamanti \
   NOTES="One-line, user-facing release note." \
   scripts/release-r2.sh
   ```
   The script: builds the signed `selfUpdate` armv7 APK (`--target-platform android-arm`),
   computes its SHA-256, refuses to republish an identical compiled Dart UI (stale-UI
   guard; override with `ALLOW_SAME_DART=1`), writes `latest.json`, then uploads the APK
   **and** `latest.json` to R2 with `wrangler ... --remote` (APK first, so the manifest
   never points at a missing file). Requires `wrangler` logged in with bucket access.
3. **Verify:**
   ```bash
   curl -fsS https://releases.immediacy.app/anamanti/latest.json
   ```
   Confirm `versionCode` / `versionName` advanced, `apkUrl` resolves, and the APK's
   signer is the debug key (above). Devices pick it
   up on their next check (give `latest.json` a ~60 s edge-cache TTL, or purge it).

## R2 layout

- Bucket **`immediacy-releases`** (shared across products), custom domain
  **`releases.immediacy.app`**, Anamanti under the **`anamanti/`** key prefix
  (derived from the URL path by the script).
- Objects: `anamanti/latest.json` (manifest: `versionCode`, `versionName`, `apkUrl`,
  `sha256`, `notes`) and `anamanti/app-<versionName>.apk`.

## Build-environment gotchas (this Mac)

- **JDK:** no `java` on `PATH`; use the Android Studio JBR at
  `/Applications/Android Studio.app/Contents/jbr/Contents/Home` (`JAVA_HOME`).
- **Gradle configuration cache must be OFF** — it fails to serialize the Kotlin 2.1
  plugin state under JDK 21. Set `org.gradle.configuration-cache=false` in
  `~/.gradle/gradle.properties` (the build cache, `org.gradle.caching=true`, is fine).
- **Keep build output on the external drive:** `export TMPDIR=/Volumes/External/DeveloperSupport/ambient-build/tmp`
  and symlink `anamanti-display/build` → `/Volumes/External/DeveloperSupport/ambient-display-build/build`
  (the main volume runs near-full). See `agents.md` → "Build output and build reuse".
- **ABI:** the Echo Show 8 (crown) is 32-bit `armeabi-v7a` → `--target-platform android-arm`.

## adb vs OTA

`adb` is for the **test device only** (the USB-tethered Echo Show, currently the Office
unit at `192.168.1.36`) and ad-hoc test pushes — it is debug-signed too, so it coexists
with OTA. The networked family displays (e.g. Kitchen `192.168.1.32`) are **not**
adb-reachable (adb-over-wifi is off) and update only via the R2 path above.

## After a display updates

The Core-side photo content filter (issue #237) only acts on a display once that
display's per-display **Settings → Display → Photos → "Filter photos"** toggle is on
(opt-in, default off) and the Core is reachable.
