# Changelog

All notable changes to Smorzo (called Sotto until v0.5.0). Versions follow [Semantic Versioning](https://semver.org).

## [0.6.0] - 2026-12-22

### Added
- **Max**, a third noise-removal engine for loud rooms (DPDFNet-2 by Ceva, Apache-2.0).
  It removes clearly more than High quality in our tests, typing included, for about the
  same CPU and about 20 ms more delay. Loaded only while selected.
- **Hear live:** hear your cleaned voice in your headphones while you talk, for up to 30
  seconds. It stops by itself, and when you mute or close the window. People watching your
  screen share hear it too, and the window says so. The 5-second recording is still there.

### Changed
- **New window.** A live wave shows your mic with what others hear on top, with Mute,
  Hear live and Record right under it; the engines are tiles that say what each is for; Settings
  has three tabs (Devices, Voice, General); themes are picked from small previews.
- **Smorzo's own title bar**, in the theme's colors.
- **Echo removal keeps your whole voice.** It turned you down while someone talked in your
  headphones, most of all with headphones that hardly leak, and it cut the highest tones.
- **Lighter:** the audio code is built for speed, and the denoiser rests while you're
  muted.

## [0.5.0] - 2026-11-16

### Changed
- **Sotto is now Smorzo.** Same app, logo and settings under a new name, and the
  repository moved to github.com/hamadsh2/Smorzo (old links lead there).
  - Updating from inside Sotto 0.4.0 installs Smorzo.
  - Your settings are copied from `%APPDATA%\Sotto` on the first start (the old file
    stays as a backup), and *Start with Windows* stays on if it was on.
  - Installing Smorzo over Sotto replaces it (same uninstall entry) and removes the old
    program file and shortcuts.
  - An old Sotto and Smorzo never run at the same time.

### Added
- **Four themes** in *Settings → Appearance*: Warm stone (the default), Midnight, Ink and
  Paper (light). The window's title bar follows the theme.

## [0.4.0] - 2026-11-15

### Added
- **App through mic** (off by default): mix one app's sound (music, a soundboard, a video)
  into your voice, so your friends hear it with you. The apps playing sound show up on the
  main screen with their icons: one click picks an app and turns it on, and its level sits
  right below. The level changes only what your friends hear. Sotto copies just that app's sound, read-only; it opens no stream on any device and
  plays nothing. Discord, Teams, Zoom and Sotto itself can't be picked. Mute silences the
  app too, unless you turn on **Mute keeps the app playing**.

### Changed
- **Hear yourself** records only your voice, never the app's sound.

## [0.3.0] - 2026-11-14

### Added
- **Remove headphone echo** (off by default): for open-back headphones, which leak what you
  hear (game, friends, music) into your mic. Pick your headphones and Sotto subtracts that
  leak with WebRTC's AEC3 echo canceller, before noise removal. Sotto only *listens* to what
  Windows plays to those headphones (a read-only loopback); it never plays anything to them,
  never changes their settings, and keeps nothing. Your headphones stay on your own DAC or
  sound card, untouched. Tuned for headphone leak rather than a speakerphone, so it doesn't
  cut your own voice while you talk over the game or your friends (measured: 0.2–0.6 dB of
  your voice touched, where WebRTC's default setting ate up to ~5 dB and whole syllables).
- `sotto-cli` shows, while you talk, how much each stage (echo removal, noise removal,
  EQ/gate/auto gain/limiter) changes your voice, and whether the mic clipped.

### Changed
- **Simpler window.** The main screen now fits without scrolling: noise removal, levels,
  Hear yourself, headphone echo and mute (with its shortcut shown). Devices, the voice
  chain, the mute shortcut and app options moved to a new **Settings** page (bottom right).
  Until a microphone is chosen, the main screen shows a **Choose** button that opens it.

## [0.2.0] - 2026-11-14

### Added
- **Tune for my room:** a 10-second check (5 s quiet, 5 s talking) that suggests a noise-gate
  threshold and auto-gain limit for your mic and room. Nothing changes until you click Apply.
- Calm hints when your microphone is set too loud (it clips) or your voice stays very quiet.
- **Hear yourself:** record 5 seconds of your cleaned voice, then play it back once in your
  headphones. It's never live, so your voice is never doubled in a screen share or recording
  while you talk. The clip stays in memory only and is never played to a virtual cable.
- **Hide my voice from screen shares** (on by default): viewers of a Discord whole-screen
  share no longer hear your voice twice. Sotto now writes to CABLE Input in WASAPI
  exclusive mode, which the screen share's audio capture can't see (measured: none of it
  reaches that capture, all of it reaches CABLE Output; confirmed in a real Discord share).
  Turn it off to go back to shared mode, for example if you play a soundboard into CABLE Input.
- `sotto-cli`: `tune`, `tune apply`, `record`, `play` and `hide on|off` commands.

### Changed
- Auto gain aims for a slightly quieter level (−23 dB instead of −20 dB).
- The "VB-Cable isn't installed" message, the CLI and the README now give step-by-step
  install help (download the "New Package" zip, run the setup as administrator, restart).

## [0.1.0] - 2026-11-11

The first release.

### Added
- Real-time noise removal from your microphone to VB-Cable's **CABLE Input**, for
  Discord, games and calls.
- Two engines: **Light** (RNNoise, for gaming) and **High quality** (DeepFilterNet, for
  recording and calls, with an optional post-filter), plus **Off** to compare. Switching
  is glitch-free. A strength slider mixes in your original voice.
- Voice chain, each part optional: low-cut filter, 3-band voice EQ (Natural, Warm,
  Clear, Broadcast or your own), noise gate, auto gain and a limiter. Values can be
  typed or set with sliders.
- **Mute** from anywhere: a global shortcut (default Ctrl+Shift+F9, changeable), the
  window or the tray. The tray icon shows when you're muted.
- Compact window with level meters and a live CPU, latency and memory readout; closing
  it keeps Sotto running in the tray. Optional **Start with Windows**.
- Calm warnings when VB-Cable is missing, a chosen device is unplugged, or CABLE Input
  is the Windows default playback device.
- Signed updates from this repository's GitHub Releases: checked at start and daily
  (can be turned off), installed only when you click Install.
- About page with the version, license and all third-party licenses.
- Per-user installer (no admin rights).

### Privacy and safety
- Sotto opens only the microphone you choose and CABLE Input, in WASAPI shared mode. It
  never touches your headphones, speakers, default devices or Windows sound settings.
- No telemetry. The only network use is the update check.
