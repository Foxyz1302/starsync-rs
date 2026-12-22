//! App sounds (Dart `sfx/`): the kind/preset tables (sound_bank.dart
//! `soundInfo`/`presetInfo`) and a faithful port of the Dart synth
//! (synth.dart: voices, filters, room/tail; synth_sfx.dart:
//! per-kind specs per preset, volume applied as v^6) into
//! `synth_pcm` below. Same pitches, decays, envelopes, low-pass,
//! space tail and peak normalization (per-spec `peakDb`, -17..-22
//! dBFS — quiet by design) as Dart. One deliberate deviation: the
//! seeded noise stream (Dart `math.Random(7)` Mersenne Twister) is
//! an xorshift stream here — noise excitation, dust jitter and pad
//! phases differ sample-for-sample, inaudibly; every pitched /
//! enveloped quantity matches.
//!
//! Playback goes through Rune's pin audio path
//! (cached PCM pushed to a shared `AudioOutput`). Tests
//! never open a device (`cfg(test)` gate in `play_sfx`/
//! `preview_sfx` — intent is recorded in `sfx_test_intents`), and
//! production requires `audio_flag`, which only the windowed
//! `setup()` sets.

use crate::state::State;

/// Every sound, in Dart's list order: (kind, name, when it plays)
/// (sound_bank.dart `soundInfo`).
pub(crate) const SFX_KINDS: [(&str, &str, &str); 12] = [
    ("ready", "I'm back", "Someone is back from BRB"),
    ("unready", "BRB", "Someone is BRB: everyone waits"),
    ("forceReady", "Continue without", "Someone goes on without the ones everyone waited for"),
    ("join", "Joined", "Someone joins the server"),
    ("leave", "Left", "Someone leaves"),
    ("kick", "About you", "Someone sets you out or BRB, or goes on without you"),
    ("swap", "New video", "A different video or episode is put up"),
    ("chat", "Message", "A chat message from someone else"),
    ("warn", "AFK", "You were idle or minimised and are now AFK or out"),
    ("lost", "Connection lost", "The server stopped answering; reconnecting"),
    ("back", "Reconnected", "Back in the server after a drop"),
    ("nudge", "Nudge", "Someone nudges you; always plays (volume still applies)"),
];

/// The sound sets (sound_bank.dart `presetInfo`): (wire, name, feel).
pub(crate) const SOUND_PRESETS: [(&str, &str, &str); 3] = [
    ("cosmic", "Cosmic", "Star bells, stardust and a soft space tail"),
    ("abyss", "Abyss", "Deep space: far beacons, nebula, a vast dark tail"),
    ("woodAndGlass", "Wood & glass", "Plucked strings, glass bells and wood, close and dry"),
];

pub(crate) fn preset_help(wire: &str) -> Option<&'static str> {
    SOUND_PRESETS.iter().find(|(w, _, _)| *w == wire).map(|(_, _, help)| *help)
}

pub(crate) fn preset_label(wire: &str) -> String {
    SOUND_PRESETS
        .iter()
        .find(|(w, _, _)| *w == wire)
        .map(|(_, label, _)| label.to_string())
        .unwrap_or_else(|| wire.to_owned())
}

/// Synthesis sample rate (Hz) — Dart `sampleRate` (synth.dart).
pub const SFX_SAMPLE_RATE: u32 = 44_100;
const SR: f64 = SFX_SAMPLE_RATE as f64;

// -- Dart note tables (sound_bank.dart) ------------------------------------
//
// Semitones from A4 (440 Hz): `semi(s) = 440 * 2^(s/12)`.
fn semi(s: i32) -> f64 {
    440.0 * (2.0_f64).powf(f64::from(s) / 12.0)
}

const D3: i32 = -19;
const AB3: i32 = -13;
const D4: i32 = -7;
const EB4: i32 = -6;
const AB4: i32 = -1;
const A4: i32 = 0;
const B4: i32 = 2;
const D5: i32 = 5;
const EB5: i32 = 6;
const E5: i32 = 7;
const F5: i32 = 8;
const FS5: i32 = 9;
const G5: i32 = 10;
const A5: i32 = 12;
const BB5: i32 = 13;
const B5: i32 = 14;
const C6: i32 = 15;
const CS6: i32 = 16;
const D6: i32 = 17;
const E6: i32 = 19;
const F6: i32 = 20;
const FS6: i32 = 21;
const G6: i32 = 22;
const A6: i32 = 24;
const B6: i32 = 26;

/// The ready sound's answer climbs with each person ready.
const COSMIC_LADDER: [i32; 6] = [A5, B5, D6, E6, FS6, A6];
const ABYSS_LADDER: [i32; 6] = [F5, G5, A5, C6, D6, F6];
const WOOD_LADDER: [i32; 6] = [G5, A5, B5, D6, E6, G6];

#[derive(Debug, Clone, Copy, PartialEq)]
enum Voice {
    Koto,
    Chime,
    Rin,
    Bamboo,
    Clack,
    Slide,
    Star,
    Drop,
    Pad,
    Sub,
    Dust,
}

#[derive(Debug, Clone, Copy)]
struct NoteSpec {
    at: f64,
    hz: f64,
    to: Option<f64>,
    len: f64,
    gain: f64,
    voice: Voice,
    bright: f64,
}

/// Dart `Note` defaults: gain 1, voice koto, bright 0.6.
fn note(at: f64, hz: f64, len: f64) -> NoteSpec {
    NoteSpec { at, hz, to: None, len, gain: 1.0, voice: Voice::Koto, bright: 0.6 }
}

impl NoteSpec {
    fn to(mut self, hz: f64) -> Self {
        self.to = Some(hz);
        self
    }
    fn gain(mut self, g: f64) -> Self {
        self.gain = g;
        self
    }
    fn voice(mut self, v: Voice) -> Self {
        self.voice = v;
        self
    }
    fn bright(mut self, b: f64) -> Self {
        self.bright = b;
        self
    }
}

#[derive(Debug, Clone)]
struct SoundSpec {
    notes: Vec<NoteSpec>,
    cutoff: f64,
    peak_db: f64,
    room: f64,
    tail: f64,
}

/// Dart `SoundSpec` defaults: cutoff 6000, peakDb -17, room 0.14,
/// tail 1.4.
fn spec(notes: Vec<NoteSpec>) -> SoundSpec {
    SoundSpec { notes, cutoff: 6000.0, peak_db: -17.0, room: 0.14, tail: 1.4 }
}

impl SoundSpec {
    fn cutoff(mut self, c: f64) -> Self {
        self.cutoff = c;
        self
    }
    fn peak_db(mut self, p: f64) -> Self {
        self.peak_db = p;
        self
    }
    fn room(mut self, r: f64) -> Self {
        self.room = r;
        self
    }
    fn tail(mut self, t: f64) -> Self {
        self.tail = t;
        self
    }
    /// Dart `SoundSpec.length`.
    fn length(&self) -> f64 {
        let body = self.notes.iter().map(|n| n.at + n.len).fold(0.0, f64::max);
        body + if self.room > 0.0 { self.tail * 0.55 } else { 0.02 }
    }
}

/// Dart `soundFor(kind, readyIndex:, preset:)`: `i` is the
/// 0-based ladder step `(readyIndex - 1).clamp(0, 5)`.
fn sound_for(kind: &str, ready_index: usize, preset: &str) -> SoundSpec {
    let i = ready_index.saturating_sub(1).min(5);
    match preset {
        "abyss" => abyss(kind, i),
        "woodAndGlass" => wood(kind, i),
        _ => cosmic(kind, i),
    }
}

fn cosmic(kind: &str, i: usize) -> SoundSpec {
    let p = semi;
    match kind {
        "ready" => spec(vec![
            note(0.0, p(D4), 1.0).voice(Voice::Pad).gain(0.3),
            note(0.0, p(D5), 1.2).voice(Voice::Star).gain(0.8).bright(0.4),
            note(0.09, p(COSMIC_LADDER[i]), 1.5).voice(Voice::Star).bright(0.5),
        ])
        .peak_db(-17.0)
        .room(0.3),
        "unready" => spec(vec![
            note(0.0, p(FS5), 0.6).voice(Voice::Star).gain(0.8).bright(0.15),
            note(0.1, p(D5), 0.8).voice(Voice::Star).bright(0.1),
        ])
        .cutoff(3500.0)
        .peak_db(-20.0)
        .room(0.25),
        "forceReady" => spec(vec![
            note(0.0, p(D6), 1.8).voice(Voice::Star).bright(0.7),
        ])
        .cutoff(7000.0)
        .peak_db(-18.0)
        .room(0.35)
        .tail(1.6),
        "join" => spec(vec![
            note(0.0, p(D6), 1.0).voice(Voice::Dust).to(p(A6)).gain(0.5),
            note(0.15, p(A5), 1.4).voice(Voice::Star).bright(0.35).gain(0.6),
        ])
        .cutoff(7000.0)
        .peak_db(-19.0)
        .room(0.3),
        "leave" => spec(vec![
            note(0.0, p(A6), 0.9).voice(Voice::Dust).to(p(D6)).gain(0.5),
            note(0.1, p(D5), 1.3).voice(Voice::Star).bright(0.2).gain(0.5),
        ])
        .cutoff(5000.0)
        .peak_db(-22.0)
        .room(0.3),
        "kick" => spec(vec![
            note(0.0, p(D4), 1.0).voice(Voice::Sub).to(p(D3)),
            note(0.0, p(A4), 0.9).voice(Voice::Pad).to(p(D4)).gain(0.4),
        ])
        .cutoff(3000.0)
        .peak_db(-19.0)
        .room(0.25),
        "swap" => spec(vec![
            note(0.0, 300.0, 0.6).voice(Voice::Slide).to(2400.0).gain(0.35),
            note(0.35, p(D4), 1.4).voice(Voice::Pad).gain(0.5).bright(0.3),
            note(0.35, p(A4), 1.4).voice(Voice::Pad).gain(0.5).bright(0.3),
            note(0.35, p(E5), 1.4).voice(Voice::Pad).gain(0.4).bright(0.3),
            note(0.38, p(FS6), 1.2).voice(Voice::Star).bright(0.3).gain(0.3),
        ])
        .peak_db(-18.0)
        .room(0.3),
        "chat" => spec(vec![
            note(0.0, p(A5), 0.18).voice(Voice::Drop).gain(0.8),
            note(0.08, p(E6), 0.22).voice(Voice::Drop),
        ])
        .peak_db(-19.0)
        .room(0.15)
        .tail(1.0),
        "warn" => spec(vec![
            note(0.0, p(D4), 2.0).voice(Voice::Pad),
            note(0.0, p(A4), 2.0).voice(Voice::Pad).gain(0.5),
            note(0.3, p(D3), 1.7).voice(Voice::Sub).gain(0.4),
        ])
        .cutoff(3000.0)
        .peak_db(-20.0)
        .room(0.2)
        .tail(1.0),
        "lost" => spec(vec![
            note(0.0, p(A4), 1.2).voice(Voice::Pad).to(p(D4)).gain(0.7),
            note(0.0, p(E5), 1.2).voice(Voice::Pad).to(p(A4)).gain(0.4),
        ])
        .cutoff(2500.0)
        .peak_db(-19.0)
        .room(0.3)
        .tail(1.2),
        "back" => spec(vec![
            note(0.0, p(A4), 0.6).voice(Voice::Star).to(p(D5)).bright(0.3).gain(0.5),
            note(0.22, p(A5), 1.2).voice(Voice::Star).bright(0.5),
            note(0.25, p(D6), 0.6).voice(Voice::Dust).to(p(A6)).gain(0.3),
        ])
        .peak_db(-18.0)
        .room(0.25),
        "nudge" => spec(vec![
            note(0.0, p(D6), 0.12).voice(Voice::Drop).to(p(FS6)).gain(0.8),
            note(0.09, p(A6), 0.16).voice(Voice::Drop),
            note(0.09, p(CS6) * 2.0, 0.3).voice(Voice::Star).bright(0.6).gain(0.2),
        ])
        .cutoff(7000.0)
        .peak_db(-18.0)
        .room(0.05)
        .tail(0.6),
        // Unknown kind: a single short pluck (the Dart enum is
        // total; the stringly caller needs *some* sound).
        _ => spec(vec![note(0.0, p(A5), 0.3)]),
    }
}

fn abyss(kind: &str, i: usize) -> SoundSpec {
    let p = semi;
    match kind {
        "ready" => spec(vec![
            note(0.0, p(D3), 1.2).voice(Voice::Pad).gain(0.35),
            note(0.0, p(D5), 1.4).voice(Voice::Star).gain(0.8).bright(0.25),
            note(0.12, p(ABYSS_LADDER[i]), 1.6).voice(Voice::Star).bright(0.3),
        ])
        .cutoff(5000.0)
        .peak_db(-18.0)
        .room(0.4)
        .tail(1.8),
        "unready" => spec(vec![
            note(0.0, p(A4), 0.7).voice(Voice::Star).gain(0.8).bright(0.1),
            note(0.12, p(EB4), 0.9).voice(Voice::Star).bright(0.1),
        ])
        .cutoff(2500.0)
        .peak_db(-21.0)
        .room(0.35)
        .tail(1.6),
        "forceReady" => spec(vec![
            note(0.0, p(D5), 1.7).voice(Voice::Star).bright(0.5),
        ])
        .cutoff(5000.0)
        .peak_db(-18.0)
        .room(0.45)
        .tail(1.8),
        "join" => spec(vec![
            note(0.0, 150.0, 1.2).voice(Voice::Slide).to(900.0).gain(0.4),
            note(0.05, p(D4), 1.2).voice(Voice::Pad).gain(0.3),
            note(0.3, p(A5), 1.3).voice(Voice::Star).bright(0.3).gain(0.5),
        ])
        .cutoff(4500.0)
        .peak_db(-19.0)
        .room(0.4)
        .tail(1.6),
        "leave" => spec(vec![
            note(0.0, 900.0, 1.1).voice(Voice::Slide).to(150.0).gain(0.4),
            note(0.1, p(D5), 1.2).voice(Voice::Star).bright(0.15).gain(0.4),
        ])
        .cutoff(3500.0)
        .peak_db(-22.0)
        .room(0.4)
        .tail(1.6),
        "kick" => spec(vec![
            note(0.0, p(D4), 1.3).voice(Voice::Sub).to(p(D3)),
            note(0.0, p(AB4), 1.2).voice(Voice::Pad).to(p(D4)).gain(0.35),
        ])
        .cutoff(2000.0)
        .peak_db(-19.0)
        .room(0.35)
        .tail(1.6),
        "swap" => spec(vec![
            note(0.0, 120.0, 0.8).voice(Voice::Slide).to(1200.0).gain(0.35),
            note(0.45, p(D4), 1.3).voice(Voice::Pad).gain(0.5).bright(0.2),
            note(0.45, p(A4), 1.3).voice(Voice::Pad).gain(0.45).bright(0.2),
            note(0.45, p(EB5), 1.3).voice(Voice::Pad).gain(0.3).bright(0.2),
            note(0.5, p(BB5), 1.1).voice(Voice::Star).bright(0.2).gain(0.25),
        ])
        .cutoff(4000.0)
        .peak_db(-19.0)
        .room(0.35)
        .tail(1.4),
        "chat" => spec(vec![
            note(0.0, p(D5), 0.25).voice(Voice::Drop).gain(0.8),
            note(0.1, p(A5), 0.3).voice(Voice::Drop),
        ])
        .cutoff(4500.0)
        .peak_db(-19.0)
        .room(0.3)
        .tail(1.4),
        "warn" => spec(vec![
            note(0.0, p(D4), 2.0).voice(Voice::Pad),
            note(0.0, p(EB4), 2.0).voice(Voice::Pad).gain(0.35),
            note(0.3, p(D3), 1.7).voice(Voice::Sub).gain(0.45),
        ])
        .cutoff(2200.0)
        .peak_db(-20.0)
        .room(0.25)
        .tail(1.0),
        "lost" => spec(vec![
            note(0.0, p(A4), 1.3).voice(Voice::Pad).to(p(EB4)).gain(0.7),
            note(0.0, p(D4), 1.3).voice(Voice::Pad).to(p(AB3)).gain(0.5),
            note(0.2, 600.0, 1.0).voice(Voice::Slide).to(200.0).gain(0.2),
        ])
        .cutoff(2000.0)
        .peak_db(-19.0)
        .room(0.35)
        .tail(1.4),
        "back" => spec(vec![
            note(0.0, p(AB4), 0.6).voice(Voice::Star).to(p(D5)).bright(0.25).gain(0.5),
            note(0.25, p(A5), 1.3).voice(Voice::Star).bright(0.4),
            note(0.28, p(D5), 0.6).voice(Voice::Dust).to(p(A5)).gain(0.25),
        ])
        .cutoff(5000.0)
        .peak_db(-18.0)
        .room(0.35)
        .tail(1.6),
        "nudge" => spec(vec![
            note(0.0, p(A5), 0.13).voice(Voice::Drop).to(p(C6)).gain(0.8),
            note(0.1, p(D6), 0.18).voice(Voice::Drop),
            note(0.1, p(A6), 0.35).voice(Voice::Star).bright(0.5).gain(0.2),
        ])
        .cutoff(6000.0)
        .peak_db(-18.0)
        .room(0.1)
        .tail(1.0),
        _ => spec(vec![note(0.0, p(A5), 0.3)]),
    }
}

fn wood(kind: &str, i: usize) -> SoundSpec {
    let p = semi;
    match kind {
        "ready" => spec(vec![
            note(0.0, p(D5), 0.9).gain(0.75).bright(0.55),
            note(0.085, p(WOOD_LADDER[i]), 1.1).bright(0.65),
        ])
        .peak_db(-17.0)
        .room(0.14)
        .tail(0.5),
        "unready" => spec(vec![
            note(0.0, p(A5), 0.35).gain(0.8).bright(0.2),
            note(0.09, p(G5), 0.45).bright(0.15),
        ])
        .cutoff(3800.0)
        .peak_db(-20.0)
        .room(0.1)
        .tail(0.5),
        "forceReady" => spec(vec![
            note(0.0, p(D6) * 2.0, 1.6).voice(Voice::Chime),
        ])
        .cutoff(7000.0)
        .peak_db(-18.0)
        .room(0.18)
        .tail(0.5),
        "join" => spec(vec![
            note(0.0, p(A6), 1.3).voice(Voice::Chime).gain(0.8),
            note(0.11, p(D6) * 2.0, 1.2).voice(Voice::Chime).gain(0.55),
            note(0.26, p(E6) * 2.0, 1.4).voice(Voice::Chime).gain(0.45),
        ])
        .cutoff(7000.0)
        .peak_db(-19.0)
        .room(0.18)
        .tail(0.5),
        "leave" => spec(vec![
            note(0.0, p(B6), 1.0).voice(Voice::Chime).gain(0.6),
            note(0.17, p(E6), 1.3).voice(Voice::Chime).gain(0.5),
        ])
        .cutoff(5000.0)
        .peak_db(-22.0)
        .room(0.18)
        .tail(0.5),
        "kick" => spec(vec![
            note(0.0, 1900.0, 0.09).voice(Voice::Clack),
            note(0.16, 1750.0, 0.11).voice(Voice::Clack).gain(0.9),
            note(0.3, p(D4), 0.7).bright(0.15).gain(0.7),
        ])
        .cutoff(5000.0)
        .peak_db(-19.0)
        .room(0.12)
        .tail(0.5),
        "swap" => spec(vec![
            note(0.0, 500.0, 0.42).voice(Voice::Slide).to(1700.0).gain(0.5),
            note(0.33, p(D5), 1.1).bright(0.6).gain(0.8),
            note(0.36, p(A5), 1.1).bright(0.6).gain(0.7),
        ])
        .peak_db(-18.0)
        .tail(0.5),
        "chat" => spec(vec![
            note(0.0, p(G5), 0.13).voice(Voice::Bamboo).gain(0.85),
            note(0.075, p(D6), 0.16).voice(Voice::Bamboo),
        ])
        .cutoff(5500.0)
        .peak_db(-19.0)
        .room(0.1)
        .tail(0.5),
        "warn" => spec(vec![
            note(0.0, p(D5), 2.6).voice(Voice::Rin),
        ])
        .cutoff(4500.0)
        .peak_db(-20.0)
        .room(0.1)
        .tail(0.5),
        "lost" => spec(vec![
            note(0.0, p(A5), 1.1).to(p(D5)).bright(0.4),
            note(0.05, p(D5), 1.0).to(p(A4)).bright(0.3).gain(0.6),
        ])
        .cutoff(3500.0)
        .peak_db(-19.0)
        .tail(0.5),
        "back" => spec(vec![
            note(0.0, p(B4), 0.9).to(p(D5)).bright(0.5),
            note(0.2, p(A5), 1.0).bright(0.6).gain(0.7),
            note(0.3, p(D6) * 2.0, 1.0).voice(Voice::Chime).gain(0.2),
        ])
        .peak_db(-18.0)
        .tail(0.5),
        "nudge" => spec(vec![
            note(0.0, p(A5), 0.12).voice(Voice::Bamboo).gain(0.8),
            note(0.09, p(E6), 0.16).voice(Voice::Bamboo),
            note(0.09, p(B6), 0.35).voice(Voice::Chime).gain(0.3),
        ])
        .cutoff(6500.0)
        .peak_db(-18.0)
        .room(0.04)
        .tail(0.5),
        _ => spec(vec![note(0.0, p(A5), 0.3)]),
    }
}

// -- the synth (synth.dart, ported) -----------------------------------------

/// Dart `math.Random(7)` stand-in (see module docs): xorshift64*.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn next_double(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn next_int(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
}

fn n_secs(secs: f64) -> usize {
    (secs * SR).round() as usize
}

fn smooth(t: f64) -> f64 {
    t * t * (3.0 - 2.0 * t)
}

/// Dart `_glide`: pitch glides to `to` over the first ~60% (`t*1.6`).
fn glide_hz(n: &NoteSpec, t: f64) -> f64 {
    match n.to {
        None => n.hz,
        Some(to) => n.hz * (to / n.hz).powf(smooth(t.min(1.0) * 1.6).min(1.0).max(0.0)),
    }
}

/// Dart `_bandCoeffs` (RBJ band-pass): (b0, b1, b2, a1, a2), b1 = 0.
fn band_coeffs(f: f64, q: f64) -> (f64, f64, f64, f64, f64) {
    let w = 2.0 * std::f64::consts::PI * f.min(SR * 0.45) / SR;
    let alpha = w.sin() / (2.0 * q);
    let a0 = 1.0 + alpha;
    (alpha / a0, 0.0, -alpha / a0, -2.0 * w.cos() / a0, (1.0 - alpha) / a0)
}

fn biquad_band(x: &[f64], f: f64, q: f64) -> Vec<f64> {
    let c = band_coeffs(f, q);
    let mut y = vec![0.0; x.len()];
    let (mut z1, mut z2) = (0.0, 0.0);
    for (i, &sample) in x.iter().enumerate() {
        let v = c.0 * sample + z1;
        z1 = c.1 * sample - c.3 * v + z2;
        z2 = c.2 * sample - c.4 * v;
        y[i] = v;
    }
    y
}

fn band_noise(len: usize, f: f64, q: f64, rnd: &mut Rng) -> Vec<f64> {
    let x: Vec<f64> = (0..len).map(|_| rnd.next_double() * 2.0 - 1.0).collect();
    biquad_band(&x, f, q)
}

/// Karplus-Strong (Dart `_koto`).
fn voice_koto(n: &NoteSpec, rnd: &mut Rng) -> Vec<f64> {
    let len = n_secs(n.len);
    let mut out = vec![0.0; len];
    let min_hz = n.hz.min(n.to.unwrap_or(n.hz));
    let max_period = SR / min_hz + 4.0;
    let size = (max_period.ceil() as usize) + 4;
    let mut buf = vec![0.0; size];
    let period0 = SR / n.hz;
    let smooth_amt = 1.0 - (0.25 + 0.7 * n.bright);
    let mut prev = 0.0;
    for i in 0..period0.ceil() as usize {
        let x = rnd.next_double() * 2.0 - 1.0;
        prev = smooth_amt * prev + (1.0 - smooth_amt) * x;
        buf[i % size] = prev;
    }
    let loss = 0.01_f64.powf(1.0 / (n.len * n.hz));
    let mut w = period0.ceil() as i64;
    let size_i = size as i64;
    let mut last = 0.0;
    for i in 0..len {
        let t = i as f64 / len as f64;
        let hz = match n.to {
            None => n.hz,
            Some(to) => n.hz * (to / n.hz).powf(smooth((t * 1.6).min(1.0))),
        };
        let period = SR / hz - 0.5;
        let r = w as f64 - period;
        let ri = r.floor() as i64;
        let f = r - ri as f64;
        let a = buf[ri.rem_euclid(size_i) as usize];
        let b = buf[(ri + 1).rem_euclid(size_i) as usize];
        let y = a + (b - a) * f;
        let v = loss * (0.5 * y + 0.5 * last);
        last = y;
        buf[w.rem_euclid(size_i) as usize] = v;
        w += 1;
        out[i] = v * if i < 132 { i as f64 / 132.0 } else { 1.0 };
    }
    out
}

/// Dart `_bell` (chime / rin partial sets).
fn voice_bell(n: &NoteSpec, partials: &[(f64, f64, f64)], beat_hz: f64, attack_secs: f64) -> Vec<f64> {
    let len = n_secs(n.len);
    let mut out = vec![0.0; len];
    let k = (100.0_f64).ln() / len as f64;
    let attack = n_secs(attack_secs);
    for &(ratio, amp, decay) in partials {
        let f1 = n.hz * ratio;
        let f2 = f1 + beat_hz * ratio;
        for i in 0..len {
            let env = (-k * decay * i as f64).exp() * if i < attack { smooth(i as f64 / attack as f64) } else { 1.0 };
            let ph = 2.0 * std::f64::consts::PI * i as f64 / SR;
            out[i] += amp * env * 0.5 * ((ph * f1).sin() + (ph * f2).sin());
        }
    }
    out
}

fn voice_bamboo(n: &NoteSpec, rnd: &mut Rng) -> Vec<f64> {
    let len = n_secs(n.len);
    let mut out = vec![0.0; len];
    let k = (100.0_f64).ln() / len as f64;
    let (mut ph, mut ph2) = (0.0, 0.0);
    let drop_tau = n_secs(0.012) as f64;
    for i in 0..len {
        let drop = (-(i as f64) / drop_tau).exp();
        let hz = n.hz * (1.0 + 0.5 * drop);
        ph += 2.0 * std::f64::consts::PI * hz / SR;
        ph2 += 2.0 * std::f64::consts::PI * hz * 2.31 / SR;
        out[i] = (-k * i as f64).exp()
            * (ph.sin() + 0.35 * ph2.sin() * (-k * 3.0 * i as f64).exp());
    }
    let click = band_noise(n_secs(0.006), n.hz * 3.0, 2.0, rnd);
    for i in 0..click.len().min(len) {
        out[i] += 0.5 * click[i] * (1.0 - i as f64 / click.len() as f64);
    }
    out
}

fn voice_clack(n: &NoteSpec, rnd: &mut Rng) -> Vec<f64> {
    let len = n_secs(n.len);
    let mut burst = vec![0.0; len];
    for slot in burst.iter_mut().take(n_secs(0.002).min(len)) {
        *slot = rnd.next_double() * 2.0 - 1.0;
    }
    let mut out = vec![0.0; len];
    for (f, q, g) in [(n.hz, 18.0, 1.0), (n.hz * 1.47, 14.0, 0.6), (n.hz * 2.6, 10.0, 0.25)] {
        let r = biquad_band(&burst, f, q);
        for i in 0..len {
            out[i] += g * r[i];
        }
    }
    let k = (100.0_f64).ln() / len as f64;
    for i in 0..len {
        out[i] *= (-k * i as f64).exp();
    }
    out
}

fn voice_slide(n: &NoteSpec, rnd: &mut Rng) -> Vec<f64> {
    let len = n_secs(n.len);
    let noise: Vec<f64> = (0..len).map(|_| rnd.next_double() * 2.0 - 1.0).collect();
    let mut out = vec![0.0; len];
    const BLOCK: usize = 256;
    let (mut z1, mut z2) = (0.0, 0.0);
    let mut b0 = 0;
    while b0 < len {
        let t = b0 as f64 / len as f64;
        let f = n.hz * (n.to.unwrap_or(n.hz) / n.hz).powf(t);
        let c = band_coeffs(f, 2.5);
        let end = (b0 + BLOCK).min(len);
        for i in b0..end {
            let y = c.0 * noise[i] + z1;
            z1 = c.1 * noise[i] - c.3 * y + z2;
            z2 = c.2 * noise[i] - c.4 * y;
            let tt = i as f64 / len as f64;
            let env = (std::f64::consts::PI * (tt * 1.25).min(1.0)).sin().powi(2);
            let grain = 1.0 + 0.25 * (2.0 * std::f64::consts::PI * 23.0 * i as f64 / SR).sin();
            out[i] = y * env * grain;
        }
        b0 += BLOCK;
    }
    out
}

/// FM bell (Dart `_star`).
fn voice_star(n: &NoteSpec) -> Vec<f64> {
    let len = n_secs(n.len);
    let mut out = vec![0.0; len];
    let k = (100.0_f64).ln() / len as f64;
    let attack = n_secs(0.004);
    let index0 = 0.3 + 3.0 * n.bright;
    let idx_tau = n_secs(0.09 + 0.12 * n.bright) as f64;
    const RATIO: f64 = 3.5;
    let (mut c1, mut c2, mut m1, mut m2) = (0.0, 0.0, 0.0, 0.0);
    for i in 0..len {
        let hz = glide_hz(n, i as f64 / len as f64);
        let w = 2.0 * std::f64::consts::PI * hz / SR;
        c1 += w;
        c2 += w * 1.0017;
        m1 += w * RATIO;
        m2 += w * RATIO * 1.0017;
        let idx = index0 * (-(i as f64) / idx_tau).exp();
        let env = (-k * i as f64).exp() * if i < attack { smooth(i as f64 / attack as f64) } else { 1.0 };
        out[i] = env * 0.5 * ((c1 + idx * m1.sin()).sin() + (c2 + idx * m2.sin()).sin());
    }
    out
}

fn voice_drop(n: &NoteSpec) -> Vec<f64> {
    let len = n_secs(n.len);
    let mut out = vec![0.0; len];
    let k = (100.0_f64).ln() / len as f64;
    let attack = n_secs(0.002);
    let rise_tau = n_secs(0.016) as f64;
    let mut ph = 0.0;
    for i in 0..len {
        let t = i as f64 / len as f64;
        let base = match n.to {
            None => n.hz,
            Some(to) => n.hz * (to / n.hz).powf(smooth((t * 2.5).min(1.0))),
        };
        let hz = base * (0.62 + 0.38 * (1.0 - (-(i as f64) / rise_tau).exp()));
        ph += 2.0 * std::f64::consts::PI * hz / SR;
        let env = (-k * i as f64).exp() * if i < attack { smooth(i as f64 / attack as f64) } else { 1.0 };
        out[i] = env * (ph.sin() + 0.15 * (2.0 * ph).sin());
    }
    out
}

fn voice_pad(n: &NoteSpec, rnd: &mut Rng) -> Vec<f64> {
    let len = n_secs(n.len);
    let mut out = vec![0.0; len];
    const DETUNE: [f64; 4] = [-9.0, -3.0, 4.0, 10.0];
    let mut ph: Vec<f64> = (0..DETUNE.len() + 1).map(|_| rnd.next_double() * 2.0 * std::f64::consts::PI).collect();
    let mut ratios: Vec<f64> = DETUNE.iter().map(|c| (2.0_f64).powf(c / 1200.0)).collect();
    ratios.push(0.5);
    let mut amps: Vec<f64> = DETUNE.iter().map(|_| 1.0).collect();
    amps.push(0.45);
    const A: f64 = 0.33;
    for i in 0..len {
        let t = i as f64 / len as f64;
        let env = if t < A {
            smooth(t / A)
        } else {
            (1.0 - smooth((t - A) / (1.0 - A))).powi(2)
        };
        let vib = 1.0 + 0.002 * (2.0 * std::f64::consts::PI * 0.3 * i as f64 / SR).sin();
        let hz = glide_hz(n, t) * vib;
        let mut v = 0.0;
        for j in 0..ratios.len() {
            ph[j] += 2.0 * std::f64::consts::PI * hz * ratios[j] / SR;
            v += amps[j] * (ph[j].sin() + n.bright * (0.25 * (2.0 * ph[j]).sin() + 0.1 * (3.0 * ph[j]).sin()));
        }
        out[i] = env * v / ratios.len() as f64;
    }
    out
}

fn voice_sub(n: &NoteSpec) -> Vec<f64> {
    let len = n_secs(n.len);
    let mut out = vec![0.0; len];
    let k = (100.0_f64).ln() / len as f64;
    let attack = n_secs(0.025);
    let mut ph = 0.0;
    for i in 0..len {
        let t = i as f64 / len as f64;
        let hz = match n.to {
            None => n.hz,
            Some(to) => n.hz * (to / n.hz).powf(smooth(t)),
        };
        ph += 2.0 * std::f64::consts::PI * hz / SR;
        let env = (-k * i as f64).exp() * if i < attack { smooth(i as f64 / attack as f64) } else { 1.0 };
        out[i] = env * (ph.sin() + 0.35 * (2.0 * ph).sin() + 0.12 * (3.0 * ph).sin());
    }
    out
}

fn voice_dust(n: &NoteSpec, rnd: &mut Rng) -> Vec<f64> {
    let len = n_secs(n.len);
    let mut out = vec![0.0; len];
    const STEPS: [i32; 7] = [0, 2, 4, 7, 9, 12, 14];
    let count = ((n.len * 14.0).round() as usize).max(4);
    for g in 0..count {
        let tg = (g as f64 + rnd.next_double() * 0.6) / count as f64 * 0.75;
        let start = n_secs(tg * n.len);
        let centre = match n.to {
            None => n.hz,
            Some(to) => n.hz * (to / n.hz).powf(tg),
        };
        let f = centre * (2.0_f64).powf(STEPS[rnd.next_int(STEPS.len())] as f64 / 12.0);
        let glen = n_secs(0.1 + 0.15 * rnd.next_double()).min(len.saturating_sub(start));
        if glen == 0 {
            continue;
        }
        let amp = (1.0 - tg) * (0.5 + 0.5 * rnd.next_double());
        let k = (100.0_f64).ln() / glen as f64;
        let w = 2.0 * std::f64::consts::PI * f / SR;
        for i in 0..glen {
            let attack = if i < 88 { i as f64 / 88.0 } else { 1.0 };
            out[start + i] += amp * (-k * i as f64).exp() * attack * (w * i as f64).sin();
        }
    }
    out
}

/// Dart `_lowpass`: one pole, twice (12 dB/oct).
fn lowpass(out: &mut [f64], cutoff: f64) {
    let a = (-2.0 * std::f64::consts::PI * cutoff / SR).exp();
    for _ in 0..2 {
        let mut y = 0.0;
        for sample in out.iter_mut() {
            y = (1.0 - a) * *sample + a * y;
            *sample = y;
        }
    }
}

/// Dart `_space`: four damped feedback combs + two allpasses.
fn space(out: &mut [f64], mix: f64, tail: f64) {
    const COMBS: [f64; 4] = [0.0297, 0.0371, 0.0411, 0.0437];
    const DAMP: f64 = 0.35;
    let len = out.len();
    let pre = n_secs(0.018);
    let mut dry = vec![0.0; len];
    for i in pre..len {
        dry[i] = out[i - pre];
    }
    let mut wet = vec![0.0; len];
    for &d in &COMBS {
        let delay = n_secs(d);
        let g = 0.001_f64.powf(d / tail);
        let y = {
            let mut yv = vec![0.0; len];
            let mut lp = 0.0;
            for i in 0..len {
                let back = if i >= delay { yv[i - delay] } else { 0.0 };
                lp = back * (1.0 - DAMP) + lp * DAMP;
                yv[i] = dry[i] + g * lp;
            }
            yv
        };
        for i in 0..len {
            wet[i] += y[i] / COMBS.len() as f64;
        }
    }
    for d in [0.005, 0.0017] {
        let delay = n_secs(d);
        let x = wet.clone();
        for i in 0..len {
            let xd = if i >= delay { x[i - delay] } else { 0.0 };
            let yd = if i >= delay { wet[i - delay] } else { 0.0 };
            wet[i] = -0.5 * x[i] + xd + 0.5 * yd;
        }
    }
    for i in 0..len {
        out[i] += mix * wet[i];
    }
}

/// Dart `render(spec)`: mix voices, low-pass, space, click fades,
/// peak-normalize to `peakDb`. Pure — unit-tested without a device.
fn render(spec: &SoundSpec) -> Vec<f64> {
    let total = (spec.length() * SR).ceil() as usize;
    let mut out = vec![0.0; total];
    let mut rnd = Rng::new(7);
    for n in &spec.notes {
        let start = n_secs(n.at);
        if start >= total {
            continue;
        }
        let s = match n.voice {
            Voice::Koto => voice_koto(n, &mut rnd),
            Voice::Chime => voice_bell(
                n,
                &[(1.0, 1.0, 1.0), (2.76, 0.45, 1.9), (5.40, 0.2, 3.2), (8.93, 0.08, 4.5)],
                1.6,
                0.003,
            ),
            Voice::Rin => voice_bell(n, &[(1.0, 1.0, 1.0), (2.71, 0.35, 1.5), (5.15, 0.12, 2.4)], 2.4, 0.012),
            Voice::Bamboo => voice_bamboo(n, &mut rnd),
            Voice::Clack => voice_clack(n, &mut rnd),
            Voice::Slide => voice_slide(n, &mut rnd),
            Voice::Star => voice_star(n),
            Voice::Drop => voice_drop(n),
            Voice::Pad => voice_pad(n, &mut rnd),
            Voice::Sub => voice_sub(n),
            Voice::Dust => voice_dust(n, &mut rnd),
        };
        for i in 0..s.len().min(total - start) {
            out[start + i] += n.gain * s[i];
        }
    }
    lowpass(&mut out, spec.cutoff);
    if spec.room > 0.0 {
        space(&mut out, spec.room, spec.tail);
    }
    // 1 ms in, 10 ms out: no clicks at either end.
    let fade_in = n_secs(0.001);
    for i in 0..fade_in.min(total) {
        out[i] *= i as f64 / fade_in as f64;
    }
    let fade = n_secs(0.01);
    for i in 0..fade.min(total) {
        out[total - 1 - i] *= i as f64 / fade as f64;
    }
    let peak = out.iter().fold(0.0_f64, |m, v| m.max(v.abs()));
    if peak > 0.0 {
        let g = (10.0_f64).powf(spec.peak_db / 20.0) / peak;
        for v in &mut out {
            *v *= g;
        }
    }
    out
}

/// Synthesize one cue as mono f32 PCM at [SFX_SAMPLE_RATE]
/// (Dart `render` + `wav` without the 16-bit quantization).
pub fn synth_pcm(kind: &str, preset: &str, ready_index: usize) -> Vec<f32> {
    let spec = sound_for(kind, ready_index, preset);
    render(&spec).into_iter().map(|v| v.clamp(-1.0, 1.0) as f32).collect()
}

struct Cue {
    kind: String,
    preset: String,
    gain: f32,
}

pub(crate) struct SoundWorker(std::sync::mpsc::SyncSender<Cue>);

impl SoundWorker {
    fn start(mut play: impl FnMut(rune::AudioClip, f32) + Send + 'static) -> Option<Self> {
        // A short burst of room events must never block input or queue
        // seconds of obsolete sounds behind a stalled audio device.
        let (tx, rx) = std::sync::mpsc::sync_channel::<Cue>(8);
        std::thread::Builder::new()
            .name("starsync-sounds".into())
            .spawn(move || {
                let mut clips = std::collections::HashMap::new();
                while let Ok(cue) = rx.recv() {
                    let key = (cue.kind, cue.preset);
                    let clip = match clips.get(&key) {
                        Some(clip) => rune::AudioClip::clone(clip),
                        None => {
                            let pcm = synth_pcm(&key.0, &key.1, 1);
                            let Ok(clip) = rune::AudioClip::from_pcm_f32(SFX_SAMPLE_RATE, 1, pcm) else {
                                continue;
                            };
                            // Only retain known combinations (12 kinds x 3 presets).
                            if SFX_KINDS.iter().any(|k| k.0 == key.0)
                                && SOUND_PRESETS.iter().any(|p| p.0 == key.1)
                            {
                                clips.insert(key, clip.clone());
                            }
                            clip
                        }
                    };
                    play(clip, cue.gain);
                }
            })
            .ok()?;
        Some(Self(tx))
    }

    fn open() -> Option<Self> {
        let mut output = None;
        Self::start(move |clip, gain| {
            play_cue(&mut output, &clip, gain, rune::AudioOutput::open);
        })
    }
}

// Keep the same mono PCM format as the synth. Buffer one entire cue so
// the worker can wait for another notification while the device drains.
fn output_spec() -> rune::AudioOutputSpec {
    rune::AudioOutputSpec::new(rune::SampleFormat::F32, SFX_SAMPLE_RATE, 1)
        .buffer_duration(std::time::Duration::from_secs(4))
        .target_latency(std::time::Duration::from_millis(10))
}

fn play_cue(
    output: &mut Option<rune::AudioOutput>,
    clip: &rune::AudioClip,
    gain: f32,
    open: impl FnOnce(rune::AudioOutputSpec) -> Result<rune::AudioOutput, rune::AudioOutputError>,
) {
    if output.as_ref().is_none_or(|o| matches!(o.state(), rune::AudioOutputState::DeviceLost(_))) {
        *output = open(output_spec()).ok();
    }
    let Some(stream) = output.as_ref() else { return };
    // New notifications replace the previous sound, including its
    // device-buffered tail. Reset gain before making new audio audible.
    stream.pause();
    stream.flush();
    let _ = stream.take_events();
    stream.set_volume(gain);
    if !matches!(stream.push_f32(clip.samples()), Ok(n) if n == clip.samples().len()) {
        *output = None;
        return;
    }
    stream.finish();
    stream.play();
}

impl State {
    pub(crate) fn play_sfx(&mut self, kind: &str) {
        if kind == "nudge" || self.settings.sound_on(kind) {
            self.preview_sfx(kind);
        }
    }

    /// Previews bypass the per-cue switch. All sounds respect master volume.
    pub(crate) fn preview_sfx(&mut self, kind: &str) {
        if self.settings.sound_volume <= 0.0 {
            return;
        }
        #[cfg(test)]
        self.sfx_test_intents.push(kind.to_owned());
        #[cfg(not(test))]
        if self.audio_flag {
            if self.sfx_player.is_none() {
                self.sfx_player = SoundWorker::open();
            }
            if let Some(worker) = &self.sfx_player {
                let preset = self.settings.sound_preset_for_kind(kind)
                    .unwrap_or(&self.settings.sound_preset);
                let cue = Cue {
                    kind: kind.to_owned(),
                    preset: preset.to_owned(),
                    gain: self.settings.sound_volume.powi(6) as f32,
                };
                if let Err(std::sync::mpsc::TrySendError::Disconnected(_)) = worker.0.try_send(cue) {
                    self.sfx_player = None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cues_reuse_one_silent_stream_and_replace_an_unfinished_tail() {
        let mut output = None;
        let mut opens = 0;
        for (frames, gain) in [(132_300, 0.25), (441, 0.75)] {
            let clip = rune::AudioClip::from_pcm_f32(SFX_SAMPLE_RATE, 1, vec![0.01; frames]).unwrap();
            play_cue(&mut output, &clip, gain, |spec| {
                opens += 1;
                rune::AudioOutput::open_silent(spec)
            });
            assert_eq!(output.as_ref().unwrap().volume(), gain);
        }
        assert_eq!(opens, 1);
        let stream = output.unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !matches!(stream.state(), rune::AudioOutputState::Ended) {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(stream.heard_frames(), 441);
    }

    #[test]
    fn worker_prepares_cues_off_thread_and_applies_gain_per_play() {
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = SoundWorker::start(move |clip, gain| {
            tx.send((std::thread::current().id(), clip.total_frames(), gain)).unwrap();
        }).unwrap();
        for gain in [0.25, 0.75] {
            let cue = Cue { kind: "chat".into(), preset: "cosmic".into(), gain };
            assert!(worker.0.try_send(cue).is_ok());
            let (thread, frames, received) = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            assert_ne!(thread, std::thread::current().id());
            assert!(frames > 0);
            assert_eq!(received, gain);
        }
        drop(worker);
        assert!(matches!(rx.recv_timeout(std::time::Duration::from_secs(2)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)));
    }

    fn peak(pcm: &[f32]) -> f32 {
        pcm.iter().fold(0.0f32, |m, s| m.max(s.abs()))
    }

    fn secs(pcm: &[f32]) -> f64 {
        pcm.len() as f64 / SR
    }

    #[test]
    fn every_kind_and_preset_matches_dart_peak_and_length() {
        // Dart normalizes each spec to its peakDb (-17..-22 dBFS);
        // the rendered peak must land on it (within fp tolerance)
        // and the length must be the spec length. This pins the
        // note tables, tails and normalization without goldens.
        for preset in ["cosmic", "abyss", "woodAndGlass"] {
            for (kind, _, _) in SFX_KINDS {
                let spec = sound_for(kind, 1, preset);
                let pcm = synth_pcm(kind, preset, 1);
                let expect_peak = (10.0_f64).powf(spec.peak_db / 20.0) as f32;
                let got = peak(&pcm);
                assert!(
                    (got - expect_peak).abs() < 0.01,
                    "{preset}/{kind} peak {got} != dart {expect_peak} ({}dB)",
                    spec.peak_db
                );
                assert!(got <= 0.145, "{preset}/{kind} never loud: {got}");
                assert!(pcm.len() <= 4 * SFX_SAMPLE_RATE as usize, "cue fits the output ring");
                let expect_len = (spec.length() * SR).ceil() as usize;
                assert_eq!(pcm.len(), expect_len, "{preset}/{kind} length");
                assert!(pcm.iter().all(|s| s.is_finite()), "{preset}/{kind} finite");
            }
        }
    }

    #[test]
    fn durations_follow_the_dart_tables() {
        // spot-lengths derived from sound_bank.dart by hand:
        // cosmic chat: (0.08+0.22) + tail 1.0*0.55 = 0.85s
        assert!((secs(&synth_pcm("chat", "cosmic", 1)) - 0.85).abs() < 0.02);
        // abyss chat: (0.1+0.3) + 1.4*0.55 = 1.17s
        assert!((secs(&synth_pcm("chat", "abyss", 1)) - 1.17).abs() < 0.02);
        // wood warn (rin): 2.6 + 0.5*0.55 = 2.875s
        assert!((secs(&synth_pcm("warn", "woodAndGlass", 1)) - 2.875).abs() < 0.02);
        // cosmic forceReady: 1.8 + 1.6*0.55 = 2.68s
        assert!((secs(&synth_pcm("forceReady", "cosmic", 1)) - 2.68).abs() < 0.02);
        // Presets are genuinely different performances now (not a
        // transpose): same kind, three different renders.
        let c = synth_pcm("ready", "cosmic", 1);
        let a = synth_pcm("ready", "abyss", 1);
        let w = synth_pcm("ready", "woodAndGlass", 1);
        assert_ne!(c, a);
        assert_ne!(c, w);
        assert_ne!(a, w);
    }

    #[test]
    fn star_bell_sits_on_its_dart_pitch() {
        // forceReady cosmic is one FM star bell on D6 (1174.66 Hz)
        // that settles to a pure tone: zero crossings in a settled
        // window (0.5s..0.7s, FM index decayed) count ~1175 Hz.
        let pcm = synth_pcm("forceReady", "cosmic", 1);
        let (a, b) = ((0.5 * SR) as usize, (0.7 * SR) as usize);
        let crossings = pcm[a..b].windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0)).count();
        let hz = crossings as f64 / 2.0 / 0.2;
        assert!((hz - semi(D6)).abs() < 60.0, "settled pitch {hz} vs D6 {}", semi(D6));
    }

    #[test]
    fn ready_ladder_climbs_with_the_index() {
        // Dart: i = (readyIndex-1).clamp(0,5) over each preset's
        // ladder; different steps must render differently, and
        // steps past the end clamp to the last rung.
        assert_ne!(synth_pcm("ready", "cosmic", 1), synth_pcm("ready", "cosmic", 4));
        assert_eq!(synth_pcm("ready", "cosmic", 6), synth_pcm("ready", "cosmic", 99));
        assert_ne!(synth_pcm("ready", "abyss", 1), synth_pcm("ready", "abyss", 3));
        assert_ne!(synth_pcm("ready", "woodAndGlass", 2), synth_pcm("ready", "woodAndGlass", 5));
    }

    #[test]
    fn tests_never_open_an_audio_device() {
        // The hard gate: even with the flag forced on and volume up,
        // play/preview record intent only — no player is created.
        let mut s = State::default();
        assert!(!s.audio_flag, "default state is silent until windowed setup");
        s.audio_flag = true;
        s.play_sfx("join");
        s.preview_sfx("nudge");
        assert_eq!(s.sfx_test_intents, ["join", "nudge"]);
        assert!(s.sfx_player.is_none(), "no device open under cfg(test)");
        // Gates still apply before intent is recorded.
        s.settings.set_sound_volume(0.0);
        s.play_sfx("join");
        assert_eq!(s.sfx_test_intents.len(), 2, "volume 0 records nothing");
    }

    #[test]
    fn kind_and_preset_tables_match_dart() {
        assert_eq!(SFX_KINDS.len(), 12);
        assert_eq!(SFX_KINDS[0].0, "ready");
        assert_eq!(SFX_KINDS[11].0, "nudge");
        assert_eq!(preset_help("cosmic"), Some("Star bells, stardust and a soft space tail"));
        assert_eq!(preset_label("woodAndGlass"), "Wood & glass");
        assert_eq!(preset_label("unknown"), "unknown");
        // Unknown kind still renders a bounded, quiet blip.
        let pcm = synth_pcm("bogus", "cosmic", 0);
        assert!(!pcm.is_empty() && peak(&pcm) <= 0.145);
    }
}
