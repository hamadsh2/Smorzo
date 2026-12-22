# Smorzo — "Just your voice."

(Renamed from **Sotto** in v0.5.0, 2026-11-16: same app, logo and settings. Migration
code for the old name — `%APPDATA%\Sotto`, the "Sotto" Run value, the `Sotto.Instance`
lock, `sotto.exe` in update zips — stays until the user says it can go.)

Lightweight Windows desktop app that cleans the user's microphone in real time and
writes the result to VB-Cable ("CABLE Input"), which the user selects as their mic in
Discord, games, and calls. It must stay extremely light while gaming: CPU-only
processing, zero GPU usage while the window is hidden.

Repo: github.com/hamadsh2/Smorzo (public). License: GPL-3.0-only.

## Working rules (always follow)
- Work in phases. **Stop after each phase** so the user can test. Never start the next
  phase unprompted.
- Before writing code in a phase, show a short plan and wait for a go-ahead.
- Explain each module as you write it. The user comes from Python, not Rust: relate
  ownership, traits, `Arc`/`Mutex`, threads, and `Result` to Python concepts when useful.
- **Ask before adding any crate not listed under "Tech stack".** Include why, its
  license, and its size/dependency weight.
- Never claim something works without testing it. Report real measured numbers, never
  estimates presented as measurements.
- After **every** change touching audio code (`cpal`, devices, streams, the engine,
  DSP, denoisers), run the `audio-safety-reviewer` subagent before reporting done.
- At the end of **every phase**, run the `perf-auditor` subagent and report its numbers
  against the performance targets.
- Load the `smorzo-design` skill for any UI, icon, logo, or README-visual work. When the
  user pastes window screenshots, review them against that skill and propose concrete
  fixes (token, spacing, or component names — not vague advice).
- Load the `smorzo-release` skill for anything about versions, tags, CI, or releases.
- Every source file starts with `// SPDX-License-Identifier: GPL-3.0-only`.
- If GPUI proves unstable on Windows, **stop and tell the user** before switching to Slint.

## Phases
1. **Core audio engine (CLI, no UI):** capture → RNNoise → VB-Cable, obeying the audio
   isolation rules. Print per-frame processing time and process CPU usage. The user
   tests it while gaming before we continue.
2. **Processing chain:** DeepFilterNet (lazy-loaded), high-pass filter, noise gate,
   auto gain + limiter, glitch-free engine switching.
3. **UI:** GPUI window, tray, settings persistence, mute hotkey, branding.
4. **Distribution:** updater, GitHub Actions, licenses page, README.

## Audio isolation rules (STRICT — never violate)
- The app streams on exactly **two devices**: the selected input mic and the selected
  output (VB-Cable "CABLE Input"). Nothing else — except the clip-playback,
  live-listening, echo-reference and app-audio exceptions below.
- Never open a *live* stream on the user's headphones, speakers, or DAC (it doubles your
  voice in screen shares and recordings), except the live-listening exception below.
- **Clip-playback exception ("Hear yourself", user-approved 2026-11-13):** Smorzo may play
  back a short clip of the *cleaned* voice that was recorded into memory, only when the
  user clicks Play, once, then close the stream at once. Never while recording, never
  automatically or on repeat, never to a VB-Audio / Voicemeeter / CABLE device or to the
  selected Smorzo output. The device is the Windows default playback device, resolved to
  its endpoint ID at the moment of the click; shared mode; no setting is changed. The clip
  is never written to disk.
- **Live-listening exception ("Hear live", user-approved 2026-12-22):** a temporary test
  mode. On a click, Smorzo may play the *cleaned* voice (never the mixed-in app) live, for
  30 seconds at most, on the same device and under the same limits as clip playback. It
  ends by itself after 30 s (counted in the audio callback), and on Stop, mute, hiding the
  window, a lost mic, or a feedback howl. The window says that screen-share viewers hear
  it too. Never on by itself, never remembered, never at the same time as recording or
  clip playback. Echo removal rests meanwhile (it would take the user's own voice in the
  headphones for echo).
- **Echo-reference exception ("Echo removal", user-approved 2026-11-14):** for open-back
  headphones, Smorzo may open a **read-only WASAPI loopback capture** of the headphones
  device the user explicitly picked for echo removal (matched by its endpoint ID), shared
  mode, used only as the echo reference. Nothing is ever rendered to that device, no
  setting of it is changed, the reference is never stored, recorded, or sent anywhere.
  Off by default (until the user picks a device); never a VB-Audio / Voicemeeter / CABLE
  device or the selected Smorzo output; if the device disappears, echo removal stops and
  reports — never falls back to another device.
- **App-audio exception ("App through mic", user-approved 2026-11-14):** Smorzo may open a
  **read-only process-loopback capture** (Windows `ActivateAudioInterfaceAsync` with
  `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK`) of **one** app the user explicitly picked
  (matched by its executable name), including that app's child processes, to mix that
  app's own sound into the output after the voice chain. It opens no stream on any audio
  device, renders nothing anywhere, changes no setting, and never stores, records, or
  sends the captured audio anywhere but Smorzo's output. Off by default (until the user
  picks an app and turns it on); never Smorzo itself or a voice-chat app (Discord); if the
  app closes, mixing stops and resumes when it's back — never falls back to another app.
  Enumerating audio sessions (to list apps that are playing) is read-only and allowed.
- Never change Windows default playback or recording devices; never modify any system
  audio setting (volume, format, enhancements, exclusive-mode flags, etc.).
- **WASAPI shared mode** for every stream, so other apps can still use the mic — with one
  exception (user-approved 2026-11-14): the **output to VB-Cable "CABLE Input"** may use
  **exclusive mode** ("Hide my voice from screen shares", on by default). Shared-mode
  output is captured by process-loopback screen shares (Discord's whole-screen share), so
  viewers heard the voice twice; exclusive-mode output bypasses the audio engine and is
  not captured (proven by test). If exclusive fails (device busy, format, Windows policy),
  fall back to shared at once and say so calmly. Never exclusive on the mic, the
  headphones, or any other device; never change the device's format or its "allow
  exclusive control" setting.
- The app creates no virtual audio devices of its own.
- If CABLE Input is the Windows default playback device, show a calm warning explaining
  how to fix it manually — never change it automatically.
- Implementation consequences:
  - Open streams only on devices the user explicitly selected (matched by name/ID).
    Never call `default_output_device()` to obtain a device to open a stream on —
    except to resolve the clip-playback / live-listening device above (then opened by its exact ID).
    Reading the default device *only to compare* (for the warning above) is allowed.
  - Enumerating devices is fine; opening a stream is not, except on the two chosen ones,
    the clip-playback and live-listening exceptions, the echo-reference loopback capture, and the
    app-audio process-loopback capture.
  - If the selected output is missing, stop output and report — never fall back to
    another device.

## Tech stack
Only these crates without asking:
- Audio: `cpal` (WASAPI backend), `ringbuf` (lock-free SPSC between input/output threads),
  `windows` 0.62 (same version cpal uses; only for the exclusive CABLE Input renderer,
  user-approved 2026-11-14), `windows-core` 0.62 (the core of `windows`, same version, for
  its `#[implement]` macro in `appaudio.rs`; user-approved 2026-11-14)
- Echo removal: `sonora` (pure-Rust WebRTC audio processing, BSD-3-Clause; only its AEC3
  echo canceller is enabled; user-approved 2026-11-14)
- Denoise: `nnnoiseless` (RNNoise port), DeepFilterNet Rust implementation (`deep_filter`
  / libDF — license and model terms must be verified before bundling)
- Max engine: `tract-onnx` =0.21.4 (MIT/Apache-2.0; the same version `deep_filter` already
  builds; user-approved 2026-12-22) reads the weights of the bundled DPDFNet-2 48 kHz
  model (`assets/models/`, Ceva, Apache-2.0) and runs the original in the tests
- UI: `gpui`, `gpui-component`, `global-hotkey`, `tray-icon`
- Settings: `directories`, `serde`, `toml`
- Updates: `self_update`
- Tooling (not linked): `cargo-about` for third-party licenses

Release profile (`Cargo.toml`):
```toml
[profile.release]
opt-level = "z"
lto = true
strip = true
codegen-units = 1
```
Plus `opt-level = 3` for the audio packages only (`[profile.release.package.*]`; user-approved
2026-12-22): denoisers, tract, sonora, FFTs, `smorzo` itself.

## Audio engine
- Dedicated audio thread(s), fully independent of the UI. UI talks to the engine via
  lock-free/atomic parameters or a small command channel — never locks on the audio path.
- 48 kHz mono internally, 480-sample frames (10 ms). Resample only if a device requires it.
- No allocation, no locking, no logging, no I/O inside audio callbacks.
- Ring buffer between capture and render; keep it bounded and reset it to avoid
  accumulated latency (drop oldest rather than grow).
- Device disconnect/reconnect must be handled gracefully — never panic, never crash.
  Use `Result` everywhere on device paths; no `unwrap()` there.

## Processing chain (exact order)
`High-pass (~80 Hz) → Echo removal → Denoise engine → EQ → Noise gate → Auto gain → App audio mix → Limiter → output`
- Every stage is independently toggleable.
- Echo removal (user-approved 2026-11-14): WebRTC AEC3 via `sonora`, reference = loopback
  of the user-picked headphones (see the echo-reference exception), resampled to 48 kHz
  mono. Before denoise, so the denoiser cleans what AEC3 leaves. Off by default.
- EQ (added Phase 2c, user-approved): 3 bands — body (low shelf ~150 Hz), mud (peak
  ~350 Hz), presence (peak ~4 kHz); presets Natural (flat, default) / Warm / Clear /
  Broadcast at ±3 dB max, plus Custom (±6 dB per band, user-adjustable). After denoise
  (the model sees the natural mic) and before AGC (which evens out preset loudness).
- App audio mix (user-approved 2026-11-14): the picked app's sound (see the app-audio
  exception), 48 kHz mono, added with its own volume after the gate and auto gain (so the
  denoiser doesn't remove it, the gate doesn't cut it, and auto gain doesn't pump with it)
  and before the limiter. Mute silences it too, unless the user turns on "Mute keeps the
  app playing". Off by default.
- Noise gate has a threshold parameter and always comes after denoise.
- Limiter is always last.
- DSP stages (HPF, EQ, gate, AGC, limiter) must cost near-zero CPU (simple biquads /
  envelope followers, no FFTs).

## Denoise engines
- Common `Denoiser` trait so engines are swappable and extensible.
- **nnnoiseless (RNNoise)** — default, labeled "Light — for gaming".
- **DeepFilterNet** — labeled "High quality — for recording & calls". Lazy-load only
  when selected; drop it from memory when switching away.
- **DPDFNet-2** — "Max — for loud rooms and keyboards" (user-approved 2026-12-22, `src/dpdf.rs`): same
  thread, proxy and lazy loading as DeepFilterNet (`src/dfn.rs`). The network is written
  out by hand (`src/nn.rs`) for speed; a test checks it against tract running the original
  file. 50 ms model latency.
- **Off** — passthrough for before/after comparison.
- Strength slider = wet/dry mix.
- While muted, the denoiser is fed silence (so nothing said while muted can ever come out
  later), and once flushed it rests: it isn't run until you unmute.
- Runtime switching must not glitch: 20–50 ms crossfade plus buffer reset.
- Use frame-size adapters where engine frame sizes differ from 480.

## UI behavior (not visual design — see `smorzo-design` skill for that)
- GPUI + gpui-component, English only.
- Compact single window with its own title bar (`src/ui/titlebar.rs`). Main page: live wave
  (`src/ui/wave.rs`: mic vs. what others hear), Mute, Hear live, Record, engine tiles, strength,
  App through mic, headphone echo, live CPU/delay/memory. Settings tabs: Devices, Voice
  (chain stages), General (theme, shortcut, updates, About).
- Global mute hotkey (`global-hotkey`), configurable, with a subtle on-screen state.
- Closing the window hides it to the tray (`tray-icon`) without stopping audio; "Open"
  in the tray shows it again. (Phase 3a, user-approved: GPUI quits when its last window
  is destroyed and a hidden keep-alive window cost +40 MB, so the window is hidden,
  not destroyed.)
- No redraws while hidden (zero draws, zero GPU); meters animate only while visible.
- "Start with Windows": optional, off by default.
- Settings persisted as TOML in `%APPDATA%\Smorzo`.

## VB-Cable
- Detect whether VB-Cable is installed (a "CABLE Input" render device exists). If not,
  show a clear message linking to the official VB-Audio download page.
- Never bundle VB-Cable.

## Privacy
- No network calls except the update check.
- No analytics, no telemetry, no crash reporting to remote servers.

## Distribution
- Updates via `self_update` against this repo's GitHub Releases: check only; install
  only after explicit user approval; verify release signatures.
- GitHub Actions builds the Windows installer on version tags and publishes the release.
- Signing keys live only in GitHub Secrets — never committed, never printed in logs.
- README: what Smorzo does, VB-Cable setup, a clear statement that Smorzo never touches
  headphones or system audio settings, official builds only from this repo's Releases,
  SHA-256 hashes per release.

## Licensing
- Project: GPL-3.0-only (`LICENSE`).
- SPDX header on every source file.
- Third-party licenses generated with `cargo-about`, shown in an About screen.
- Verify DeepFilterNet's code license and model distribution terms before bundling models.

## Performance targets
| Metric | Target |
|---|---|
| Audio engine RAM, "Light" mode (measure with `smorzo-cli`) | < ~15 MB private |
| Whole app with the UI loaded (window shown or hidden) | < 150 MB private |
| "Light" mode CPU | < 1% |
| GPU while window hidden | 0% |
| Per-frame processing time | well under 10 ms (report p50/p99/max) |

Measure and report actual numbers at the end of each phase (via `perf-auditor`).

## Commands
- Build: `cargo build --release`
- Lint: `cargo clippy --all-targets -- -D warnings`
- Format: `cargo fmt --all`
- Test: `cargo test`
- Binaries: `smorzo` (window app, `src/main.rs` + `src/ui/`) and `smorzo-cli` (typed
  commands, for testing and measurements, `src/bin/smorzo-cli.rs`); both drive the
  engine through `src/control.rs` in the `smorzo` library (`src/lib.rs`).
