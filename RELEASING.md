# Releasing Anamanti Display to the Echo Show fleet

How a new build of **Anamanti Display** (`com.anamanti.anamanti_display`), the app that
runs on the Echo Show 8 (gen1 "crown", LineageOS 18.1 / Android 11), reaches the devices.
The operational detail lives in [`plans/OtaMechanism.md`](plans/OtaMechanism.md) and
`agents.md` → "Deploying / updating Anamanti Display"; this page is the short version.

> **TL;DR.** The fleet updates itself over the air through the app's **in-app R2
> updater**. You publish from **this Mac** with `anamanti-display/scripts/release-r2.sh`.
> The whole fleet is signed with **this Mac's Android debug key**
> (`~/.android/debug.keystore`), and every release must be too. **Never create a
> release keystore** or sign with any other key. Devices silently reject an update
> signed with a different key, and recovering means uninstalling and reinstalling the
> app on every display.

## How it works

1. Bump the version in a small release PR on `main`.
2. Run `release-r2.sh` from that commit on this Mac. It builds the `selfUpdate` APK
   (signed with the debug key, because there is no `key.properties`), computes its
   SHA-256, writes `latest.json`, and uploads both to the `immediacy-releases` R2 bucket.
3. Each display checks `https://releases.immediacy.app/anamanti/latest.json` on boot
   and every 6 h. It downloads a higher `versionCode`, verifies the SHA-256 and
   installs it with `PackageInstaller`. No cables or taps are needed.

```
  release PR (pubspec +N)  ──►  release-r2.sh on this Mac  ──►  R2: APK + latest.json
                                  (debug-key signed)                     │
                                                                         ▼
                                        each display's in-app updater ──► installs
```

## Signing: the debug key is the fleet's identity

- **Key:** `~/.android/debug.keystore` on this Mac (store/key password `android`,
  alias `androiddebugkey`). Certificate SHA-256
  `6b56aa286ccca32e311799fa8d5d063b359c10fa327ee1abe09e68afe11d97ec`.
- `anamanti-display/android/app/build.gradle.kts` signs release builds with this debug
  key whenever no `ANDROID_*` env vars and no `android/key.properties` are present.
  **Keep it that way:** don't add a `key.properties` and don't set `ANDROID_KEY*`
  variables.
- **Back up `~/.android/debug.keystore`.** It is the one file that lets you update the
  fleet. Another Mac's debug key is a *different* key, so a build from a machine without
  this file will be rejected by every display.
- **Check the signer before or right after publishing** (needs a JDK: use the Android
  Studio JBR):
  ```bash
  export JAVA_HOME="/Applications/Android Studio.app/Contents/jbr/Contents/Home"
  APKSIGNER="$(ls -1 "$HOME"/Library/Android/sdk/build-tools/*/apksigner | sort -V | tail -1)"
  "$APKSIGNER" verify --print-certs \
    anamanti-display/build/app/outputs/flutter-apk/app-selfUpdate-release.apk | grep -i 'SHA-256'
  # must print 6b56aa286ccca32e311799fa8d5d063b359c10fa327ee1abe09e68afe11d97ec
  ```

## Shipping a release (every time)

1. **Bump the version** in `anamanti-display/pubspec.yaml`. The `+N` build number is the
   Android `versionCode` and **must increase every release**, or no display will see an
   update (e.g. `1.0.40+41` → `1.0.41+42`). Land it on `main` with a PR titled
   `release: Display X.Y.Z+N`.
2. **Publish from the merged commit** (from `anamanti-display/`):
   ```bash
   export TMPDIR=/Volumes/External/DeveloperSupport/ambient-build/tmp
   export JAVA_HOME="/Applications/Android Studio.app/Contents/jbr/Contents/Home"
   GRADLE_OPTS="-Dorg.gradle.configuration-cache=false" \
   R2_BUCKET=immediacy-releases \
   UPDATE_BASE_URL=https://releases.immediacy.app/anamanti \
   NOTES="<one-line, user-facing note shown in the device update banner>" \
   WRANGLER="npx -y wrangler" \
   ./scripts/release-r2.sh
   ```
   Build with Flutter 3.44.1, for `armeabi-v7a` (the script passes
   `--target-platform android-arm`). The script refuses to publish an APK whose compiled
   Dart UI matches the live one (stale-UI guard; `ALLOW_SAME_DART=1` overrides it for a
   native-only release).
3. **Verify:**
   ```bash
   curl -fsS  https://releases.immediacy.app/anamanti/latest.json           # new versionCode
   curl -fsSI https://releases.immediacy.app/anamanti/app-<X.Y.Z>.apk       # HTTP 200
   ```
   Then check the signer (above). Displays pick the update up on their next check.
4. **If the release pairs with a Core change**, deploy the Core too (`agents.md` →
   "Deploying / updating the local production Anamanti Core").

## adb (test pushes only)

`adb install -r` of a locally built APK works for the USB-tethered Office display
(`crown`, 192.168.1.36). It is debug-signed by the same key, so it coexists with OTA.
The other displays have adb-over-wifi off and update only through R2.

## Legacy: GitHub Releases + Obtainium (not used)

`.github/workflows/release.yml` still builds on a pushed `v*` tag and publishes a GitHub
Release for Obtainium, but **it does not update the fleet**:
- the repo has no `ANDROID_KEYSTORE_*` secrets, so the signing step fails; and
- a CI build signed with a *release* key would be rejected by the debug-signed fleet anyway.

The last GitHub Release is `v1.0.22`. The old instructions on this page (create
`anamanti-release.jks`, load it into GitHub secrets, "migrate off the debug key") are
**withdrawn**. Following them would split the fleet's signing identity. If CI should
ever sign, it must use the **existing debug keystore** as its secrets, which needs owner
sign-off (`agents.md` → "Path 2").

## Troubleshooting

- **A display doesn't update.** Check that the `versionCode` (`+N`) increased, that
  `latest.json` isn't stale in the edge cache (purge it), and that the APK's signer is
  `6b56aa…97ec`.
- **The build fails at "Configuration cache state could not be cached".** Set
  `GRADLE_OPTS="-Dorg.gradle.configuration-cache=false"` (JDK 21 vs the Kotlin 2.1 plugin).
- **`INSTALL_FAILED_NO_MATCHING_ABIS`.** You built for arm64. The Echo Show is 32-bit,
  so build with `--target-platform android-arm`.

## Key facts

- **App ID:** `com.anamanti.anamanti_display` (renamed from
  `com.ambientdisplay.ambient_display`; the rename needed a one-time uninstall and
  reinstall per device, which is done).
- **Target device:** Echo Show 8 gen1 ("crown"), LineageOS 18.1 (Android 11), **32-bit
  `armeabi-v7a`**.
- **Signing key:** this Mac's `~/.android/debug.keystore` (SHA-256 `6b56aa…97ec`).
- **Update feed:** `https://releases.immediacy.app/anamanti/latest.json` (R2 bucket
  `immediacy-releases`, prefix `anamanti/`).
