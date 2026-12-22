// SPDX-License-Identifier: GPL-3.0-only
//! "Hear yourself": play the cleaned voice to the user, only when they click for it.
//!
//! There are two forms, and they are the only exceptions to "Smorzo never plays to your
//! headphones" (see CLAUDE.md, user-approved 2026-11-13 and 2026-12-22):
//! - **A clip** (`play`): recorded earlier into memory, played once.
//! - **Live** (`listen`): you hear yourself while you talk, for `LIVE_SECONDS` at most.
//!   People watching your screen share hear it too, and the window says so.
//!
//! Both are fenced in:
//! - They start only on a click, and the stream is closed as soon as they end. The time
//!   limit of the live form is counted in the audio callback itself, so it holds even if
//!   the rest of the program is stuck.
//! - The device is Windows' default playback device, read **once** at the click and then
//!   opened by its exact endpoint ID, so it can't follow a later change of default.
//! - It refuses VB-Audio / Voicemeeter / CABLE devices and Smorzo's own output, so it
//!   can never reach a virtual microphone (Discord would hear it).
//! - Shared mode (cpal's WASAPI default); no setting is changed. Nothing touches disk.
//!
//! The clip is converted to the device's rate and channel count **before** playing, on
//! the calling thread, so the audio callback only copies samples. The live form does the
//! same little sum per sample in the callback, from a ring buffer the denoise thread
//! fills; nothing there allocates or locks.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{DeviceId, Host, SampleFormat, Stream, StreamConfig};
use ringbuf::{HeapCons, traits::*};

use crate::devices::{self, Dir, Named};
use crate::engine::{SAMPLE_RATE, is_recoverable};

/// Length of a recorded clip.
pub const CLIP_SECONDS: usize = 5;
pub const CLIP_SAMPLES: usize = SAMPLE_RATE as usize * CLIP_SECONDS;
/// Fade in/out at the clip's ends, so starting and stopping never clicks.
const FADE_SAMPLES: usize = SAMPLE_RATE as usize / 100; // 10 ms

/// Live listening stops by itself after this long.
pub const LIVE_SECONDS: usize = 30;
/// Room for the voice on its way to the headphones: 200 ms.
pub const LIVE_RING: usize = SAMPLE_RATE as usize / 5;
/// Queued on top of what one callback needs before playing starts: 10 ms.
const LIVE_CUSHION: usize = SAMPLE_RATE as usize / 100;
/// More than this on top is late sound: skip it, so the delay never grows.
const LIVE_SLACK: usize = SAMPLE_RATE as usize / 25; // 40 ms
/// Speakers can feed back into the mic and howl. A howl is far louder and steadier than
/// speech: this average level, held this long without a break, stops the listening.
const HOWL_RMS: f32 = 0.35; // -9 dBFS
const HOWL_SECONDS: f32 = 0.5;

/// Devices the clip must never go to: anything that could be a virtual microphone.
pub use crate::devices::is_virtual;

/// Windows' default playback device right now, found again in the enumerated list by
/// its exact endpoint ID (so the handle is fixed to that device). Refuses virtual
/// devices and Smorzo's own output (`avoid`).
pub fn resolve(host: &Host, avoid: Option<&DeviceId>) -> Result<Named, String> {
    let id = devices::no_panic("reading the default device", || {
        host.default_output_device()
            .and_then(|d| d.id().ok())
            .ok_or_else(|| "Windows has no playback device set".to_string())
    })?;
    let dev = devices::list(host, Dir::Output)?
        .into_iter()
        .find(|d| d.id == id)
        .ok_or_else(|| "The playback device isn't available".to_string())?;
    if is_virtual(&dev.name) || avoid.is_some_and(|a| *a == dev.id) {
        return Err(format!(
            "Your Windows playback device is \"{}\", a virtual cable, so playing there \
             could send your voice into your calls twice. Pick your headphones or speakers in \
             Settings → System → Sound → Output.",
            dev.name
        ));
    }
    Ok(dev)
}

/// The clip at `rate` Hz with `channels` interleaved copies, faded in and out.
/// Linear interpolation is plenty for a voice check.
pub fn convert(clip: &[f32], rate: u32, channels: usize) -> Vec<f32> {
    if clip.is_empty() || rate == 0 || channels == 0 {
        return Vec::new();
    }
    let step = SAMPLE_RATE as f64 / rate as f64;
    // Integer math: a float divide can land a hair under a whole number.
    let n = (clip.len() as u64 * rate as u64 / SAMPLE_RATE as u64) as usize;
    let fade = ((FADE_SAMPLES as f64) / step) as usize;
    let mut out = Vec::with_capacity(n * channels);
    for i in 0..n {
        let t = i as f64 * step;
        let k = t as usize;
        let frac = (t - k as f64) as f32;
        let a = clip[k.min(clip.len() - 1)];
        let b = clip[(k + 1).min(clip.len() - 1)];
        let mut v = a + (b - a) * frac;
        if fade > 0 {
            let edge = i.min(n - 1 - i);
            if edge < fade {
                v *= edge as f32 / fade as f32;
            }
        }
        let v = if v.is_finite() {
            v.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        out.extend(std::iter::repeat_n(v, channels));
    }
    out
}

/// The live form's sound source, run by the headphones' audio callback: takes the voice
/// (48 kHz mono) out of the ring, converts it to the device's rate and channels.
struct LiveFeed {
    cons: HeapCons<f32>,
    channels: usize,
    /// 48 kHz samples per device sample, and the position between `a` and `b`.
    step: f64,
    pos: f64,
    a: f32,
    b: f32,
    /// Enough is queued; false at first and after running dry.
    flowing: bool,
    /// 0..=1, always moved in small steps: starting, stopping and gaps never click.
    gain: f32,
    gain_step: f32,
    /// Device samples left to play, and how long it has been too loud.
    left: usize,
    loud: usize,
    howl_after: usize,
    /// Silent callbacks after the end (see `play`).
    tail: u8,
    done: Arc<AtomicBool>,
    howled: Arc<AtomicBool>,
}

impl LiveFeed {
    fn new(cons: HeapCons<f32>, rate: u32, channels: usize) -> Self {
        Self {
            cons,
            channels,
            step: SAMPLE_RATE as f64 / rate as f64,
            pos: 0.0,
            a: 0.0,
            b: 0.0,
            flowing: false,
            gain: 0.0,
            gain_step: 100.0 / rate as f32, // 10 ms from silent to full
            left: rate as usize * LIVE_SECONDS,
            loud: 0,
            howl_after: (rate as f32 * HOWL_SECONDS) as usize,
            tail: 0,
            done: Arc::default(),
            howled: Arc::default(),
        }
    }

    /// Real-time safe: only arithmetic and reads from the ring.
    fn fill(&mut self, data: &mut [f32]) {
        let frames = data.len() / self.channels;
        let need = (frames as f64 * self.step) as usize + 2;
        let queued = self.cons.occupied_len();
        if !self.flowing && queued >= need + LIVE_CUSHION {
            self.flowing = true;
        }
        if queued > need + LIVE_CUSHION + LIVE_SLACK {
            self.cons.skip(queued - need - LIVE_CUSHION);
        }
        // The denoise thread let go of its end (muted) or is gone: fade out and end.
        if !self.cons.write_is_held() {
            self.left = 0;
        }
        let ended = self.left == 0;
        let mut power = 0.0;
        for out in data.chunks_mut(self.channels) {
            if self.flowing {
                self.pos += self.step;
                while self.pos >= 1.0 {
                    self.pos -= 1.0;
                    self.a = self.b;
                    match self.cons.try_pop() {
                        Some(v) if v.is_finite() => self.b = v.clamp(-1.0, 1.0),
                        Some(_) => self.b = 0.0,
                        None => self.flowing = false, // hold the last value, fade it out
                    }
                }
            }
            let target = if self.flowing && self.left > 0 {
                1.0
            } else {
                0.0
            };
            self.gain += (target - self.gain).clamp(-self.gain_step, self.gain_step);
            let v = (self.a + (self.b - self.a) * self.pos as f32) * self.gain;
            power += v * v;
            out.fill(v);
            self.left = self.left.saturating_sub(1);
        }
        if power > HOWL_RMS * HOWL_RMS * frames as f32 {
            self.loud += frames;
            if self.loud >= self.howl_after && self.left > 0 {
                self.howled.store(true, Relaxed);
                self.left = 0;
            }
        } else {
            self.loud = 0;
        }
        // Closed only after two whole callbacks of silence, as in `play`.
        if ended && self.gain == 0.0 {
            self.tail = self.tail.saturating_add(1);
            if self.tail > 2 {
                self.done.store(true, Relaxed);
            }
        }
    }
}

/// Something being played. Dropping it closes the stream at once.
pub struct Player {
    _stream: Stream,
    done: Arc<AtomicBool>,
    howled: Arc<AtomicBool>,
}

impl Player {
    /// All of it has been handed to the device (or the device failed).
    pub fn is_done(&self) -> bool {
        self.done.load(Relaxed)
    }

    /// Live listening ended itself because the sound was feeding back.
    pub fn howled(&self) -> bool {
        self.howled.load(Relaxed)
    }
}

/// The device's own format, which shared mode has to use: rate and channels.
fn format(dev: &Named) -> Result<StreamConfig, String> {
    let cfg = dev
        .device
        .default_output_config()
        .map_err(|e| format!("Couldn't read the playback device's format: {e}"))?;
    if cfg.sample_format() != SampleFormat::F32 {
        return Err(format!(
            "The playback device uses {:?} audio, which Smorzo can't play yet.",
            cfg.sample_format()
        ));
    }
    if cfg.channels() == 0 || cfg.sample_rate() == 0 {
        return Err("The playback device reports an impossible format.".to_string());
    }
    Ok(StreamConfig {
        channels: cfg.channels(),
        sample_rate: cfg.sample_rate(),
        buffer_size: cpal::BufferSize::Default,
    })
}

/// Open `dev` and start `fill`, which is called with each piece to be played.
fn start(
    dev: &Named,
    config: StreamConfig,
    done: Arc<AtomicBool>,
    howled: Arc<AtomicBool>,
    mut fill: impl FnMut(&mut [f32]) + Send + 'static,
) -> Result<Player, String> {
    let on_output = move |data: &mut [f32], _: &cpal::OutputCallbackInfo| fill(data);
    let failed = Arc::clone(&done);
    let on_err = move |e: cpal::Error| {
        if !is_recoverable(e.kind()) {
            failed.store(true, Relaxed);
        }
    };
    let stream = dev
        .device
        .build_output_stream::<f32, _, _>(config, on_output, on_err, Some(Duration::from_secs(3)))
        .map_err(|e| format!("Couldn't open the playback device: {e}"))?;
    stream
        .play()
        .map_err(|e| format!("Couldn't start playback: {e}"))?;
    Ok(Player {
        _stream: stream,
        done,
        howled,
    })
}

/// Play what arrives in `cons` (48 kHz mono, live) on `dev` (from `resolve`), for
/// `LIVE_SECONDS` at most.
pub fn listen(dev: &Named, cons: HeapCons<f32>) -> Result<Player, String> {
    let config = format(dev)?;
    let mut feed = LiveFeed::new(cons, config.sample_rate, config.channels as usize);
    let (done, howled) = (Arc::clone(&feed.done), Arc::clone(&feed.howled));
    start(dev, config, done, howled, move |data| feed.fill(data))
}

/// Play `clip` (48 kHz mono) once on `dev` (from `resolve`).
pub fn play(dev: &Named, clip: &[f32]) -> Result<Player, String> {
    let config = format(dev)?;
    let samples = convert(clip, config.sample_rate, config.channels as usize);
    let done = Arc::new(AtomicBool::new(samples.is_empty()));
    let finished = Arc::clone(&done);
    let mut pos = 0usize;
    // Silent callbacks after the end, so the last samples (and the fade-out) have left
    // the device buffer before the stream is closed: closing early could click.
    let mut tail = 0u8;
    // Real-time safe: copies from the prepared buffer, fills silence after the end.
    let fill = move |data: &mut [f32]| {
        let n = data.len().min(samples.len() - pos);
        data[..n].copy_from_slice(&samples[pos..pos + n]);
        data[n..].fill(0.0);
        pos += n;
        if pos >= samples.len() && n == 0 {
            tail = tail.saturating_add(1);
            if tail >= 2 {
                finished.store(true, Relaxed);
            }
        }
    };
    start(dev, config, done, Arc::default(), fill)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ringbuf::HeapRb;

    /// Feed 10 ms of `voice(sample)` per 10 ms callback for `secs`; what was played (one
    /// channel).
    fn run_live(rate: u32, secs: usize, voice: impl Fn(usize) -> f32) -> (LiveFeed, Vec<f32>) {
        let (mut prod, cons) = HeapRb::<f32>::new(LIVE_RING).split();
        let mut feed = LiveFeed::new(cons, rate, 2);
        let mut out = Vec::new();
        let mut buf = vec![0.0; rate as usize / 100 * 2];
        for i in 0..secs * 100 {
            for k in 0..480 {
                let _ = prod.try_push(voice(i * 480 + k));
            }
            feed.fill(&mut buf);
            assert!(buf.as_chunks::<2>().0.iter().all(|f| f[0] == f[1]));
            out.extend(buf.iter().step_by(2));
        }
        (feed, out)
    }

    fn tone(i: usize) -> f32 {
        (i as f32 * 0.05).sin() * 0.3
    }

    fn biggest_jump(v: &[f32]) -> f32 {
        let jumps = v.windows(2).map(|w| (w[1] - w[0]).abs());
        jumps.fold(0.0, f32::max)
    }

    #[test]
    fn live_plays_smoothly_and_stops_at_the_limit() {
        for rate in [48_000, 44_100, 96_000] {
            let (feed, out) = run_live(rate, LIVE_SECONDS + 1, tone);
            let limit = rate as usize * LIVE_SECONDS;
            assert!(feed.done.load(Relaxed) && !feed.howled.load(Relaxed));
            // Heard until the limit, silent right after its fade.
            let end = &out[limit - rate as usize / 10..limit];
            assert!(end.iter().fold(0.0f32, |m, v| m.max(v.abs())) > 0.25);
            assert!(out[limit + rate as usize / 50..].iter().all(|v| *v == 0.0));
            // A 0.3 tone moves 0.015 per sample at 48 kHz: anything more is a click.
            let step = 0.015 * 48_000.0 / rate as f32 + 0.002;
            assert!(biggest_jump(&out) < step, "{rate}: {}", biggest_jump(&out));
        }
    }

    /// Muting makes the denoise thread hand its end of the ring back.
    #[test]
    fn live_ends_when_the_source_is_gone() {
        let (mut prod, cons) = HeapRb::<f32>::new(LIVE_RING).split();
        let mut feed = LiveFeed::new(cons, 48_000, 1);
        let mut buf = vec![0.0; 480];
        prod.push_slice(&[0.2; 1500]);
        feed.fill(&mut buf);
        assert!(buf.iter().any(|v| *v != 0.0));
        drop(prod);
        for _ in 0..5 {
            feed.fill(&mut buf);
        }
        assert!(feed.done.load(Relaxed) && buf.iter().all(|v| *v == 0.0));
    }

    #[test]
    fn live_never_falls_behind() {
        let (mut prod, cons) = HeapRb::<f32>::new(LIVE_RING).split();
        let mut feed = LiveFeed::new(cons, 48_000, 1);
        let mut buf = vec![0.0; 480];
        prod.push_slice(&vec![0.1; LIVE_RING]); // 200 ms arrive at once
        feed.fill(&mut buf);
        assert!(feed.cons.occupied_len() <= LIVE_CUSHION + 2);
        // Runs dry: fades out, then waits for a cushion before going on.
        for _ in 0..4 {
            feed.fill(&mut buf);
        }
        assert!(!feed.flowing && buf.iter().all(|v| *v == 0.0));
        prod.push_slice(&[0.1; 480]);
        feed.fill(&mut buf);
        assert!(!feed.flowing);
    }

    #[test]
    fn a_howl_stops_it_but_speech_does_not() {
        let square = |i: usize| {
            if (i / 24).is_multiple_of(2) {
                0.9
            } else {
                -0.9
            }
        };
        let (feed, out) = run_live(48_000, 2, square);
        assert!(feed.howled.load(Relaxed) && feed.done.load(Relaxed));
        assert!(out[48_000..].iter().all(|v| *v == 0.0));
        // Just as loud, but in syllables with short gaps.
        let speech = |i: usize| if i % 14_400 < 9_600 { square(i) } else { 0.0 };
        let (feed, _) = run_live(48_000, 5, speech);
        assert!(!feed.howled.load(Relaxed) && !feed.done.load(Relaxed));
    }

    #[test]
    fn live_survives_broken_numbers() {
        let (_, out) = run_live(48_000, 1, |i| if i % 7 == 0 { f32::NAN } else { 5.0 });
        assert!(out.iter().all(|v| v.is_finite() && v.abs() <= 1.0));
    }

    #[test]
    fn virtual_devices_are_refused() {
        assert!(is_virtual("CABLE Input (VB-Audio Virtual Cable)"));
        assert!(is_virtual("VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)"));
        assert!(is_virtual("Voicemeeter AUX Input"));
        assert!(is_virtual("CABLE-A Input (VB-Audio Cable A)"));
        assert!(!is_virtual("Headphones (Arctis Nova 7)"));
        assert!(!is_virtual("Speakers (Realtek(R) Audio)"));
    }

    #[test]
    fn same_rate_mono_to_stereo_copies_and_fades() {
        let clip = vec![0.5f32; 4800];
        let out = convert(&clip, 48_000, 2);
        assert_eq!(out.len(), 4800 * 2);
        assert_eq!(out[0], 0.0); // faded in
        assert_eq!(out[2400 * 2], 0.5);
        assert_eq!(out[2400 * 2 + 1], 0.5); // both channels
        assert_eq!(*out.last().unwrap(), 0.0); // faded out
    }

    #[test]
    fn resampling_keeps_the_duration() {
        let clip = vec![0.25f32; 48_000]; // 1 s
        assert_eq!(convert(&clip, 44_100, 1).len(), 44_100);
        assert_eq!(convert(&clip, 96_000, 2).len(), 96_000 * 2);
        // A ramp stays a ramp (interpolated, not stepped).
        let ramp: Vec<f32> = (0..4800).map(|i| i as f32 / 10_000.0).collect();
        let up = convert(&ramp, 96_000, 1);
        assert!((up[4801] - 0.240_05).abs() < 1e-5, "{}", up[4801]);
    }

    #[test]
    fn bad_input_gives_silence_not_a_panic() {
        assert!(convert(&[], 48_000, 2).is_empty());
        assert!(convert(&[0.1], 0, 2).is_empty());
        assert!(convert(&[0.1], 48_000, 0).is_empty());
        let out = convert(&[f32::NAN, 9.0, -9.0], 48_000, 1);
        assert!(out.iter().all(|v| v.is_finite() && v.abs() <= 1.0));
    }
}
