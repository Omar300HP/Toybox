//! Sound: a soft pentatonic marimba note plus the toy's animal sound per
//! press, mixed through a small fixed pool of voices so mashing stays
//! pleasant.
//!
//! * All WAV clips are decoded once at startup into shared sample buffers.
//! * [`MAX_VOICES`] rodio sinks are created once and reused; if every voice
//!   is busy, the new sound is simply skipped.
//! * Animal sounds are rate-limited to one per [`ANIMAL_GAP_S`].
//! * No audio device -> everything is silently a no-op.
//!
//! The scheduling logic lives in the pure [`VoicePool`] / [`plan_press`] so it
//! can be tested and re-used by the self-test's offline mix ([`mix_offline`]).
//!
//! Test instrumentation (`--test-log`; no file I/O here):
//! * every source is wrapped in [`Counted`], which counts the samples the
//!   output device really pulls and the peak level into shared
//!   [`AudioStats`] atomics (flushed every [`FLUSH_EVERY`] samples);
//! * with [`Audio::enable_event_log`], every sound that actually starts is
//!   queued as a [`SoundEvent`] for the app to drain and log.

use crate::assets::sound_wav;
use crate::theme::Sound;
use crate::world::PressFx;
use rodio::{OutputStream, OutputStreamHandle, Sink, Source};
use std::f32::consts::TAU;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Maximum simultaneous sounds.
pub const MAX_VOICES: usize = 8;
/// Minimum time between two animal sounds (seconds).
pub const ANIMAL_GAP_S: f64 = 0.15;
/// A sink with more than this many queued sources is treated as busy (keeps
/// queues bounded if the output device stalls).
const MAX_QUEUED_SOURCES: usize = 2;

const NOTE_GAIN: f32 = 0.26;
const ANIMAL_GAIN: f32 = 0.6;
/// Sample rate of the synthesized notes and of the offline mix.
pub const SAMPLE_RATE: u32 = 44_100;
/// Length of one marimba note (seconds).
const NOTE_S: f32 = 0.35;
/// Mega arpeggio: scale steps, step length and length of the last note.
const FANFARE_NOTES: [usize; 6] = [0, 2, 4, 5, 7, 9];
const FANFARE_STEP_S: f32 = 0.11;
const FANFARE_LAST_S: f32 = 0.6;
/// [`Counted`] flushes to the shared atomics after this many samples.
pub const FLUSH_EVERY: u32 = 256;

/// C-major pentatonic, two octaves.
const PENTATONIC_HZ: [f32; 10] = [
    523.25, 587.33, 659.25, 783.99, 880.0, 1046.5, 1174.66, 1318.51, 1567.98, 1760.0,
];

/// Pure voice bookkeeping: which voice is free, and animal rate limiting.
#[derive(Debug, Clone)]
pub struct VoicePool {
    busy_until: [f64; MAX_VOICES],
    last_animal: f64,
}

impl Default for VoicePool {
    fn default() -> Self {
        Self {
            busy_until: [f64::NEG_INFINITY; MAX_VOICES],
            last_animal: f64::NEG_INFINITY,
        }
    }
}

impl VoicePool {
    /// Claims a free voice for `duration` seconds starting at `now`.
    /// Returns `None` when all voices are busy (the sound is skipped).
    #[cfg(test)]
    pub fn claim(&mut self, now: f64, duration: f64) -> Option<usize> {
        self.claim_unless(now, duration, |_| false)
    }

    /// Like [`VoicePool::claim`], but voices for which `blocked(index)` is
    /// true (e.g. a sink with a long queue) are treated as busy.
    pub fn claim_unless(
        &mut self,
        now: f64,
        duration: f64,
        blocked: impl Fn(usize) -> bool,
    ) -> Option<usize> {
        let idx = (0..MAX_VOICES).find(|&i| self.busy_until[i] <= now && !blocked(i))?;
        self.busy_until[idx] = now + duration;
        Some(idx)
    }

    /// True if the animal-sound rate limit allows a sound at `now`.
    /// Does not record anything: see [`VoicePool::claim_animal`].
    pub fn animal_allowed(&self, now: f64) -> bool {
        now - self.last_animal >= ANIMAL_GAP_S
    }

    /// Claims a voice for an animal sound. The rate-limit timestamp is only
    /// recorded when a voice was actually claimed (so a skipped sound does
    /// not eat the window).
    pub fn claim_animal(
        &mut self,
        now: f64,
        duration: f64,
        blocked: impl Fn(usize) -> bool,
    ) -> Option<usize> {
        if !self.animal_allowed(now) {
            return None;
        }
        let idx = self.claim_unless(now, duration, blocked)?;
        self.last_animal = now;
        Some(idx)
    }

    /// Voices busy at `now`.
    #[cfg(test)]
    pub fn busy(&self, now: f64) -> usize {
        self.busy_until.iter().filter(|&&end| end > now).count()
    }
}

/// What one planned sound is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Planned {
    /// One marimba note.
    Note { freq: f32, fifth: bool },
    /// The mega rising arpeggio (one voice, six notes).
    Fanfare,
    /// A WAV clip (`animal`: rate-limited toy sound).
    Clip {
        sound: Sound,
        gain: f32,
        animal: bool,
    },
}

/// A sound that was assigned to a voice.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Plan {
    /// Voice (sink) index.
    pub voice: usize,
    /// What plays on it.
    pub what: Planned,
}

/// A sound that actually started (for the `SOUND` test-log line).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SoundEvent {
    /// `note`, `animal`, `fanfare` or `sample`.
    pub kind: &'static str,
    /// WAV stem for clips, else `note` / `fanfare`.
    pub name: &'static str,
    /// Voice index.
    pub voice: usize,
}

impl SoundEvent {
    /// The test-log line (without the time suffix).
    pub fn log_line(&self) -> String {
        format!(
            "SOUND kind={} name={} voice={}",
            self.kind, self.name, self.voice
        )
    }
}

impl Plan {
    fn event(&self) -> SoundEvent {
        let (kind, name) = match self.what {
            Planned::Note { .. } => ("note", "note"),
            Planned::Fanfare => ("fanfare", "fanfare"),
            Planned::Clip {
                sound,
                animal: true,
                ..
            } => ("animal", sound_stem(sound)),
            Planned::Clip {
                sound,
                animal: false,
                ..
            } => ("sample", sound_stem(sound)),
        };
        SoundEvent {
            kind,
            name,
            voice: self.voice,
        }
    }
}

/// File stem of a clip (`bunny_boing`, ...).
pub fn sound_stem(sound: Sound) -> &'static str {
    match sound {
        Sound::BunnyBoing => "bunny_boing",
        Sound::DinoChirp => "dino_chirp",
        Sound::DuckQuack => "duck_quack",
        Sound::ElephantTrumpet => "elephant_trumpet",
        Sound::FairyChime => "fairy_chime",
        Sound::KittyMeow => "kitty_meow",
        Sound::LionRoar => "lion_roar",
        Sound::PuppyWoof => "puppy_woof",
        Sound::RobotBoop => "robot_boop",
        Sound::RocketWhoosh => "rocket_whoosh",
        Sound::TrainChooChoo => "train_choochoo",
        Sound::UnicornSparkle => "unicorn_sparkle",
    }
}

/// Decides which sounds one press starts at time `now`: the marimba note (or
/// the arpeggio on mega) and the toy's rate-limited animal sound. Voices for
/// which `blocked(index)` is true count as busy. Shared by the live audio and
/// the self-test's offline mix, so both use the same voice-pool logic.
pub fn plan_press(
    pool: &mut VoicePool,
    now: f64,
    fx: &PressFx,
    clip_secs: &dyn Fn(Sound) -> f64,
    blocked: &dyn Fn(usize) -> bool,
) -> Vec<Plan> {
    let mut plans = Vec::with_capacity(2);
    if fx.combo.mega {
        let total =
            FANFARE_STEP_S as f64 * (FANFARE_NOTES.len() - 1) as f64 + FANFARE_LAST_S as f64;
        if let Some(voice) = pool.claim_unless(now, total, blocked) {
            plans.push(Plan {
                voice,
                what: Planned::Fanfare,
            });
        }
    } else {
        let step = (fx.combo.streak.saturating_sub(1) % PENTATONIC_HZ.len() as u32) as usize;
        let fifth = fx.combo.heat > 0.6;
        if let Some(voice) = pool.claim_unless(now, NOTE_S as f64 + 0.02, blocked) {
            plans.push(Plan {
                voice,
                what: Planned::Note {
                    freq: PENTATONIC_HZ[step],
                    fifth,
                },
            });
        }
    }
    let sound = fx.toy.sound();
    if let Some(voice) = pool.claim_animal(now, clip_secs(sound) + 0.02, blocked) {
        plans.push(Plan {
            voice,
            what: Planned::Clip {
                sound,
                gain: ANIMAL_GAIN,
                animal: true,
            },
        });
    }
    plans
}

/// A decoded clip shared between plays (never copied per play).
#[derive(Clone)]
struct Clip {
    samples: Arc<[f32]>,
    channels: u16,
    rate: u32,
}

impl Clip {
    fn duration(&self) -> f64 {
        self.samples.len() as f64 / (self.channels as f64 * self.rate as f64)
    }
}

/// Plays a [`Clip`] with a gain.
struct ClipSource {
    clip: Clip,
    pos: usize,
    gain: f32,
}

impl Iterator for ClipSource {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        let s = *self.clip.samples.get(self.pos)?;
        self.pos += 1;
        Some(s * self.gain)
    }
}

impl Source for ClipSource {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> u16 {
        self.clip.channels
    }
    fn sample_rate(&self) -> u32 {
        self.clip.rate
    }
    fn total_duration(&self) -> Option<Duration> {
        Some(Duration::from_secs_f64(self.clip.duration()))
    }
}

/// Synthesized marimba-like note (optionally with a fifth on top).
struct MarimbaNote {
    freq: f32,
    fifth: bool,
    idx: u32,
    total: u32,
    gain: f32,
}

impl MarimbaNote {
    fn new(freq: f32, seconds: f32, gain: f32, fifth: bool) -> Self {
        Self {
            freq,
            fifth,
            idx: 0,
            total: (SAMPLE_RATE as f32 * seconds) as u32,
            gain,
        }
    }
}

impl Iterator for MarimbaNote {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        if self.idx >= self.total {
            return None;
        }
        let t = self.idx as f32 / SAMPLE_RATE as f32;
        self.idx += 1;
        let env = (t / 0.006).min(1.0) * (-t * 9.0).exp();
        let mallet = (-t * 55.0).exp() * 0.22 * (TAU * self.freq * 4.0 * t).sin();
        let mut body = (TAU * self.freq * t).sin();
        if self.fifth {
            body = body * 0.7 + 0.4 * (TAU * self.freq * 1.5 * t).sin();
        }
        Some((body + mallet) * env * self.gain)
    }
}

impl Source for MarimbaNote {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> u16 {
        1
    }
    fn sample_rate(&self) -> u32 {
        SAMPLE_RATE
    }
    fn total_duration(&self) -> Option<Duration> {
        Some(Duration::from_secs_f32(
            self.total as f32 / SAMPLE_RATE as f32,
        ))
    }
}

/// Shared output counters, written by [`Counted`] on the audio thread.
#[derive(Debug, Default)]
pub struct AudioStats {
    pulled: AtomicU64,
    /// Bits of the largest |sample| since the last [`AudioStats::take_peak`]
    /// (non-negative floats order like their bits).
    peak_bits: AtomicU32,
}

impl AudioStats {
    /// Samples pulled from our sources so far.
    pub fn pulled(&self) -> u64 {
        self.pulled.load(Ordering::Relaxed)
    }

    /// Largest |sample| since the previous call (then resets it).
    pub fn take_peak(&self) -> f32 {
        f32::from_bits(self.peak_bits.swap(0, Ordering::Relaxed))
    }

    fn add(&self, samples: u32, peak: f32) {
        self.pulled.fetch_add(samples as u64, Ordering::Relaxed);
        if peak > 0.0 {
            self.peak_bits.fetch_max(peak.to_bits(), Ordering::Relaxed);
        }
    }
}

/// Wraps a source and counts what the output device pulls from it: samples
/// and peak are accumulated locally and flushed to [`AudioStats`] every
/// [`FLUSH_EVERY`] samples (and when the source ends or is dropped).
pub struct Counted<S> {
    inner: S,
    stats: Arc<AudioStats>,
    count: u32,
    peak: f32,
}

impl<S> Counted<S> {
    /// Wraps `inner`.
    pub fn new(inner: S, stats: Arc<AudioStats>) -> Self {
        Self {
            inner,
            stats,
            count: 0,
            peak: 0.0,
        }
    }

    fn flush(&mut self) {
        if self.count > 0 {
            self.stats.add(self.count, self.peak);
            self.count = 0;
            self.peak = 0.0;
        }
    }
}

impl<S: Iterator<Item = f32>> Iterator for Counted<S> {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        match self.inner.next() {
            Some(v) => {
                self.count += 1;
                self.peak = self.peak.max(v.abs());
                if self.count >= FLUSH_EVERY {
                    self.flush();
                }
                Some(v)
            }
            None => {
                self.flush();
                None
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<S: Source<Item = f32>> Source for Counted<S> {
    fn current_frame_len(&self) -> Option<usize> {
        self.inner.current_frame_len()
    }
    fn channels(&self) -> u16 {
        self.inner.channels()
    }
    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }
    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }
}

impl<S> Drop for Counted<S> {
    fn drop(&mut self) {
        self.flush();
    }
}

struct Device {
    _stream: OutputStream,
    _handle: OutputStreamHandle,
    sinks: Vec<Sink>,
    clips: Vec<Clip>,
}

/// The game's audio output. Silent (no-op) when no device is available.
pub struct Audio {
    device: Option<Device>,
    pool: VoicePool,
    start: Instant,
    volume: f32,
    muted: bool,
    stats: Arc<AudioStats>,
    /// Queue of started sounds (only filled after [`Audio::enable_event_log`]).
    events: Vec<SoundEvent>,
    log_events: bool,
}

impl Audio {
    /// Opens the default output device and decodes all clips. Never panics;
    /// without a device the game is silent.
    pub fn new(volume: f32, muted: bool) -> Self {
        let device = open_device();
        let mut a = Self {
            device,
            pool: VoicePool::default(),
            start: Instant::now(),
            volume,
            muted,
            stats: Arc::new(AudioStats::default()),
            events: Vec::new(),
            log_events: false,
        };
        a.set_volume(volume, muted);
        a
    }

    /// Applies master volume / mute to every voice immediately.
    pub fn set_volume(&mut self, volume: f32, muted: bool) {
        self.volume = volume.clamp(0.0, 1.0);
        self.muted = muted;
        let v = if muted { 0.0 } else { self.volume };
        if let Some(d) = &self.device {
            for s in &d.sinks {
                s.set_volume(v);
            }
        }
    }

    fn audible(&self) -> bool {
        self.device.is_some() && !self.muted && self.volume > 0.001
    }

    fn now(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    /// Starts recording [`SoundEvent`]s (test log only).
    pub fn enable_event_log(&mut self) {
        self.log_events = true;
    }

    /// Takes the sounds that started since the last call.
    pub fn drain_events(&mut self) -> Vec<SoundEvent> {
        std::mem::take(&mut self.events)
    }

    /// The `AUDIO pulled=<n> peak=<f>` test-log line; resets the peak window.
    pub fn stats_line(&self) -> String {
        format!(
            "AUDIO pulled={} peak={:.3}",
            self.stats.pulled(),
            self.stats.take_peak()
        )
    }

    /// Appends the planned sound to its voice.
    fn start_plan(&mut self, plan: Plan) {
        let Some(dev) = &self.device else { return };
        let sink = &dev.sinks[plan.voice];
        let stats = &self.stats;
        match plan.what {
            Planned::Note { freq, fifth } => {
                sink.append(Counted::new(
                    MarimbaNote::new(freq, NOTE_S, NOTE_GAIN, fifth),
                    stats.clone(),
                ));
            }
            Planned::Fanfare => {
                // Rising arpeggio on one voice.
                for (n, &k) in FANFARE_NOTES.iter().enumerate() {
                    let last = n + 1 == FANFARE_NOTES.len();
                    let secs = if last { FANFARE_LAST_S } else { FANFARE_STEP_S };
                    sink.append(Counted::new(
                        MarimbaNote::new(PENTATONIC_HZ[k], secs, NOTE_GAIN, last),
                        stats.clone(),
                    ));
                }
            }
            Planned::Clip { sound, gain, .. } => {
                let Some(clip) = dev.clips.get(sound.index()).cloned() else {
                    return;
                };
                sink.append(Counted::new(
                    ClipSource { clip, pos: 0, gain },
                    stats.clone(),
                ));
            }
        }
        if self.log_events {
            self.events.push(plan.event());
        }
    }

    /// Plays the cues for one press: marimba note (+ arpeggio on mega) and
    /// the toy's animal sound (rate-limited).
    pub fn play_press(&mut self, fx: &PressFx) {
        if !self.audible() {
            return;
        }
        let now = self.now();
        let plans = {
            let Some(dev) = &self.device else { return };
            plan_press(
                &mut self.pool,
                now,
                fx,
                &|s| dev.clips.get(s.index()).map_or(0.0, Clip::duration),
                &|i| dev.sinks[i].len() > MAX_QUEUED_SOURCES,
            )
        };
        for plan in plans {
            self.start_plan(plan);
        }
    }

    /// Sample sound for the volume slider.
    pub fn play_sample(&mut self) {
        if !self.audible() {
            return;
        }
        let sound = Sound::FairyChime;
        let now = self.now();
        let voice = {
            let Some(dev) = &self.device else { return };
            let secs = dev.clips.get(sound.index()).map_or(0.0, Clip::duration);
            self.pool.claim_unless(now, secs + 0.02, |i| {
                dev.sinks[i].len() > MAX_QUEUED_SOURCES
            })
        };
        if let Some(voice) = voice {
            self.start_plan(Plan {
                voice,
                what: Planned::Clip {
                    sound,
                    gain: ANIMAL_GAIN,
                    animal: false,
                },
            });
        }
    }
}

fn open_device() -> Option<Device> {
    let (stream, handle) = OutputStream::try_default().ok()?;
    let mut sinks = Vec::with_capacity(MAX_VOICES);
    for _ in 0..MAX_VOICES {
        sinks.push(Sink::try_new(&handle).ok()?);
    }
    let clips = decode_all();
    Some(Device {
        _stream: stream,
        _handle: handle,
        sinks,
        clips,
    })
}

fn decode(bytes: &'static [u8]) -> Clip {
    match rodio::Decoder::new(std::io::Cursor::new(bytes)) {
        Ok(dec) => {
            let channels = dec.channels().max(1);
            let rate = dec.sample_rate().max(1);
            let samples: Vec<f32> = dec.convert_samples::<f32>().collect();
            Clip {
                samples: samples.into(),
                channels,
                rate,
            }
        }
        Err(_) => Clip {
            samples: Arc::from(Vec::new()),
            channels: 1,
            rate: SAMPLE_RATE,
        },
    }
}

fn decode_all() -> Vec<Clip> {
    Sound::ALL.iter().map(|&s| decode(sound_wav(s))).collect()
}

/// Result of [`mix_offline`].
pub struct OfflineMix {
    /// Mono samples at [`SAMPLE_RATE`], not clamped.
    pub samples: Vec<f32>,
    /// Every sound that started, with its start time (seconds).
    pub events: Vec<(f64, SoundEvent)>,
}

/// Mixes the sounds a scripted session would start into one mono buffer, with
/// the same clips, notes, gains, rate limit and voice-pool logic as the live
/// audio. `presses` are `(time in seconds, press)` in time order; every
/// sound is scaled by `master_volume`.
pub fn mix_offline(presses: &[(f64, PressFx)], master_volume: f32) -> OfflineMix {
    let clips = decode_all();
    let mut pool = VoicePool::default();
    let mut samples: Vec<f32> = Vec::new();
    let mut events = Vec::new();
    for &(time, ref fx) in presses {
        let plans = plan_press(
            &mut pool,
            time,
            fx,
            &|s| clips[s.index()].duration(),
            &|_| false,
        );
        let start = (time * SAMPLE_RATE as f64).round() as usize;
        for plan in plans {
            events.push((time, plan.event()));
            match plan.what {
                Planned::Note { freq, fifth } => {
                    mix_source(
                        &mut samples,
                        start,
                        MarimbaNote::new(freq, NOTE_S, NOTE_GAIN, fifth),
                        master_volume,
                    );
                }
                Planned::Fanfare => {
                    let mut at = start;
                    for (n, &k) in FANFARE_NOTES.iter().enumerate() {
                        let last = n + 1 == FANFARE_NOTES.len();
                        let secs = if last { FANFARE_LAST_S } else { FANFARE_STEP_S };
                        let note = MarimbaNote::new(PENTATONIC_HZ[k], secs, NOTE_GAIN, last);
                        at = mix_source(&mut samples, at, note, master_volume);
                    }
                }
                Planned::Clip { sound, gain, .. } => {
                    let clip = clips[sound.index()].clone();
                    mix_source(
                        &mut samples,
                        start,
                        ClipSource { clip, pos: 0, gain },
                        master_volume,
                    );
                }
            }
        }
    }
    OfflineMix { samples, events }
}

/// Adds `src` (downmixed to mono, linearly resampled to [`SAMPLE_RATE`]) into
/// `buf` starting at sample `start`. Returns the index just after its end.
fn mix_source(
    buf: &mut Vec<f32>,
    start: usize,
    src: impl Source<Item = f32>,
    volume: f32,
) -> usize {
    let channels = src.channels().max(1) as usize;
    let rate = src.sample_rate().max(1);
    let raw: Vec<f32> = src.collect();
    let mono: Vec<f32> = raw
        .chunks(channels)
        .map(|c| c.iter().sum::<f32>() / c.len() as f32)
        .collect();
    let len = (mono.len() as u64 * SAMPLE_RATE as u64 / rate as u64) as usize;
    if buf.len() < start + len {
        buf.resize(start + len, 0.0);
    }
    for j in 0..len {
        let v = if rate == SAMPLE_RATE {
            mono[j]
        } else {
            let pos = j as f64 * rate as f64 / SAMPLE_RATE as f64;
            let i0 = (pos as usize).min(mono.len() - 1);
            let frac = (pos - i0 as f64) as f32;
            let a = mono[i0];
            let b = mono.get(i0 + 1).copied().unwrap_or(a);
            a + (b - a) * frac
        };
        buf[start + j] += v * volume;
    }
    start + len
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_caps_concurrent_voices() {
        let mut p = VoicePool::default();
        for i in 0..MAX_VOICES {
            assert_eq!(p.claim(0.0, 1.0), Some(i));
        }
        assert_eq!(p.claim(0.5, 1.0), None);
        assert_eq!(p.busy(0.5), MAX_VOICES);
        // After they finish, voices are reusable.
        assert!(p.claim(1.0, 1.0).is_some());
        assert_eq!(p.busy(1.5), 1);
    }

    #[test]
    fn mashing_never_exceeds_pool() {
        let mut p = VoicePool::default();
        let mut played = 0;
        for i in 0..1000 {
            let now = i as f64 * 0.01;
            if p.claim(now, 0.5).is_some() {
                played += 1;
            }
            assert!(p.busy(now) <= MAX_VOICES);
        }
        assert!(played > 0 && played < 1000);
    }

    #[test]
    fn animal_rate_limit() {
        let mut p = VoicePool::default();
        assert!(p.claim_animal(0.0, 0.01, |_| false).is_some());
        assert!(p.claim_animal(0.05, 0.01, |_| false).is_none());
        assert!(p.claim_animal(0.149, 0.01, |_| false).is_none());
        assert!(p.claim_animal(0.15, 0.01, |_| false).is_some());
        assert!(p.claim_animal(0.2, 0.01, |_| false).is_none());
        assert!(p.claim_animal(0.4, 0.01, |_| false).is_some());
    }

    #[test]
    fn skipped_animal_does_not_consume_the_window() {
        let mut p = VoicePool::default();
        // All voices busy: the animal sound is skipped...
        for _ in 0..MAX_VOICES {
            assert!(p.claim(0.0, 10.0).is_some());
        }
        assert!(p.claim_animal(1.0, 0.5, |_| false).is_none());
        assert!(p.animal_allowed(1.0));
        // ...so it may play as soon as a voice frees up, even 10 ms later.
        let mut q = VoicePool::default();
        for _ in 0..MAX_VOICES {
            q.claim(0.0, 1.005);
        }
        assert!(q.claim_animal(1.0, 0.5, |_| false).is_none());
        assert!(q.claim_animal(1.01, 0.5, |_| false).is_some());
        // Now the window is consumed.
        assert!(q.claim_animal(1.05, 0.5, |_| false).is_none());
    }

    #[test]
    fn long_sink_queue_counts_as_busy() {
        let mut p = VoicePool::default();
        // Voices 0 and 1 have stalled queues: the next free voice is 2.
        assert_eq!(p.claim_unless(0.0, 1.0, |i| i < 2), Some(2));
        // Everything stalled: nothing is claimed and nothing is recorded.
        assert_eq!(p.claim_unless(0.0, 1.0, |_| true), None);
        assert_eq!(p.claim_animal(0.0, 1.0, |_| true), None);
        assert!(p.animal_allowed(0.0));
    }

    #[test]
    fn all_clips_decode() {
        for s in Sound::ALL {
            let c = decode(sound_wav(s));
            assert!(c.duration() > 0.05, "{s:?}");
        }
    }

    fn buffer(n: usize) -> rodio::buffer::SamplesBuffer<f32> {
        let data: Vec<f32> = (0..n).map(|i| if i == 10 { -0.8 } else { 0.5 }).collect();
        rodio::buffer::SamplesBuffer::new(1, 44_100, data)
    }

    #[test]
    fn counted_counts_samples_and_tracks_peak() {
        let stats = Arc::new(AudioStats::default());
        let samples: Vec<f32> = Counted::new(buffer(1000), stats.clone()).collect();
        assert_eq!(samples.len(), 1000);
        assert_eq!(stats.pulled(), 1000);
        assert!((stats.take_peak() - 0.8).abs() < 1e-6);
        // The window was reset.
        assert_eq!(stats.take_peak(), 0.0);
        assert_eq!(stats.pulled(), 1000);
    }

    #[test]
    fn counted_flushes_in_blocks_and_on_drop() {
        let stats = Arc::new(AudioStats::default());
        let mut c = Counted::new(buffer(1000), stats.clone());
        for _ in 0..300 {
            c.next();
        }
        // One full block was flushed; the rest is still local.
        assert_eq!(stats.pulled(), FLUSH_EVERY as u64);
        drop(c);
        assert_eq!(stats.pulled(), 300);
        assert!((stats.take_peak() - 0.8).abs() < 1e-6);
    }

    #[test]
    fn counted_keeps_the_source_format() {
        let stats = Arc::new(AudioStats::default());
        let c = Counted::new(
            rodio::buffer::SamplesBuffer::new(2, 22_050, vec![0.0f32; 8]),
            stats,
        );
        assert_eq!(c.channels(), 2);
        assert_eq!(c.sample_rate(), 22_050);
    }

    fn fx(toy: crate::theme::Toy, streak: u32, mega: bool) -> PressFx {
        PressFx {
            toy,
            combo: crate::combo::ComboHit {
                streak,
                heat: 0.2,
                mega,
            },
        }
    }

    #[test]
    fn plan_press_note_then_animal_and_fanfare_on_mega() {
        let clip_secs = |_: Sound| 0.4;
        let mut pool = VoicePool::default();
        let plans = plan_press(
            &mut pool,
            0.0,
            &fx(crate::theme::Toy::Bunny, 1, false),
            &clip_secs,
            &|_| false,
        );
        let kinds: Vec<_> = plans.iter().map(|p| p.event().kind).collect();
        assert_eq!(kinds, ["note", "animal"]);
        assert_eq!(plans[1].event().name, "bunny_boing");
        // Animal sounds are rate limited, the note is not.
        let plans = plan_press(
            &mut pool,
            0.05,
            &fx(crate::theme::Toy::Kitty, 2, false),
            &clip_secs,
            &|_| false,
        );
        assert_eq!(
            plans.iter().map(|p| p.event().kind).collect::<Vec<_>>(),
            ["note"]
        );
        let plans = plan_press(
            &mut pool,
            0.5,
            &fx(crate::theme::Toy::Kitty, 12, true),
            &clip_secs,
            &|_| false,
        );
        assert_eq!(plans[0].event().kind, "fanfare");
        assert_eq!(plans[1].event().name, "kitty_meow");
    }

    #[test]
    fn offline_mix_is_audible_and_logs_events() {
        let presses: Vec<(f64, PressFx)> = (0..5)
            .map(|i| (i as f64 * 0.3, fx(crate::theme::Toy::Lion, i + 1, false)))
            .collect();
        let mix = mix_offline(&presses, 0.75);
        assert!(mix.events.len() >= 5);
        assert!(mix.events.iter().any(|(_, e)| e.name == "lion_roar"));
        let peak = mix.samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(peak > 0.05 && peak < 2.0, "{peak}");
        assert!(mix.samples.len() > (SAMPLE_RATE as f64 * 1.2) as usize);
    }

    #[test]
    fn every_sound_has_a_stem() {
        for s in Sound::ALL {
            assert!(!sound_stem(s).is_empty());
        }
    }
}
