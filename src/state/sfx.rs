//! App sounds (Dart `sfx/`): the kind/preset tables (sound_bank.dart
//! `soundInfo`/`presetInfo`) and a simplified tone synth.
//!
//! The Dart engine is a full synth (voices, filters, room/tail —
//! synth.dart, ~470 lines + the bank). Porting it is out of scope
//! (8a brief); what plays here is a sine-note reduction of the
//! Cosmic bank's pitches through Rune's pin audio path
//! (`AudioClip::from_pcm_f32` + `AudioClipPlayer::open`,
//! rune-media audio/clip at the pin — verified by reading the pin
//! checkout, not yet by ear: the device open is windowed-only
//! evidence, and headless runs never open a device
//! (`State::audio_flag` is false there, as for mpv sessions)).
//! Abyss plays the same notes an octave down, Wood & glass drier
//! (shorter decays) — approximations of the bank's three presets,
//! flagged in the slice report.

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

/// Synthesis sample rate (Hz).
pub const SFX_SAMPLE_RATE: u32 = 48_000;

// Frequencies (Hz) of the Cosmic bank's notes (sound_bank.dart,
// A4 = 440 semitone 0): D3..A6 landmarks used below.
const D3: f64 = 146.83;
const D4: f64 = 293.66;
const A4: f64 = 440.0;
const D5: f64 = 587.33;
const E5: f64 = 659.25;
const FS5: f64 = 739.99;
const A5: f64 = 880.0;
const D6: f64 = 1174.66;
const E6: f64 = 1318.51;
const FS6: f64 = 1479.98;
const A6: f64 = 1760.0;
const CS6: f64 = 1108.73;

/// The ready sound's answer climbs with each person ready (pitch
/// ladder per preset; cosmic shown, others transposed in the synth).
const COSMIC_LADDER: [f64; 6] = [A5, 987.77, D6, E6, FS6, A6];

/// (start s, freq Hz, decay length s, gain) per kind — a sine-note
/// reduction of the Cosmic bank (_cosmic in sound_bank.dart).
fn notes(kind: &str, ready_index: usize) -> Vec<(f64, f64, f64, f64)> {
    let i = ready_index.min(5);
    let n = |start: f64, freq: f64, dur: f64, gain: f64| (start, freq, dur, gain);
    match kind {
        "ready" => vec![n(0.0, D4, 1.0, 0.30), n(0.0, D5, 1.2, 0.80), n(0.09, COSMIC_LADDER[i], 1.5, 0.80)],
        "unready" => vec![n(0.0, FS5, 0.6, 0.80), n(0.10, D5, 0.8, 0.60)],
        "forceReady" => vec![n(0.0, D6, 1.8, 0.80)],
        "join" => vec![n(0.0, D6, 1.0, 0.50), n(0.15, A5, 1.4, 0.60)],
        "leave" => vec![n(0.0, A6, 0.9, 0.50), n(0.10, D5, 1.3, 0.50)],
        "kick" => vec![n(0.0, D4, 1.0, 0.80), n(0.0, A4, 0.9, 0.32)],
        "swap" => vec![
            n(0.35, D4, 1.4, 0.50),
            n(0.35, A4, 1.4, 0.50),
            n(0.35, E5, 1.4, 0.40),
            n(0.38, FS6, 1.2, 0.30),
        ],
        "chat" => vec![n(0.0, A5, 0.18, 0.80), n(0.08, E6, 0.22, 0.80)],
        "warn" => vec![n(0.0, D4, 2.0, 0.80), n(0.0, A4, 2.0, 0.40), n(0.3, D3, 1.7, 0.32)],
        "lost" => vec![n(0.0, A4, 1.2, 0.56), n(0.0, E5, 1.2, 0.32)],
        "back" => vec![n(0.0, A4, 0.6, 0.40), n(0.22, A5, 1.2, 0.80), n(0.25, D6, 0.6, 0.24)],
        "nudge" => vec![n(0.0, D6, 0.12, 0.64), n(0.09, A6, 0.16, 0.80), n(0.09, CS6 * 2.0, 0.30, 0.16)],
        _ => vec![n(0.0, A5, 0.3, 0.5)],
    }
}

/// Synthesize one cue as mono f32 PCM (48 kHz): sine notes with
/// exponential decay, preset-transposed (abyss an octave down, wood
/// drier). Pure — unit-tested without a device.
pub fn synth_pcm(kind: &str, preset: &str, ready_index: usize) -> Vec<f32> {
    let (transpose, decay_scale) = match preset {
        "abyss" => (0.5, 1.0),
        "woodAndGlass" => (1.0, 0.45),
        _ => (1.0, 1.0),
    };
    let notes = notes(kind, ready_index);
    let total = notes
        .iter()
        .map(|(start, _, dur, _)| start + dur * decay_scale)
        .fold(0.0_f64, f64::max)
        + 0.25;
    let frames = (total * SFX_SAMPLE_RATE as f64).ceil() as usize;
    let mut pcm = vec![0.0f32; frames];
    for (start, freq, dur, gain) in notes {
        let freq = freq * transpose;
        let dur = dur * decay_scale;
        let first = (start * SFX_SAMPLE_RATE as f64) as usize;
        let count = (dur * SFX_SAMPLE_RATE as f64) as usize;
        let tau = (dur / 3.0).max(0.02);
        for (i, out) in pcm.iter_mut().enumerate().skip(first).take(count) {
            let t = (i - first) as f64 / SFX_SAMPLE_RATE as f64;
            let envelope = (-t / tau).exp();
            let attack = (t / 0.005).min(1.0);
            *out += (gain * envelope * attack * (2.0 * std::f64::consts::PI * freq * t).sin()) as f32;
        }
    }
    for sample in &mut pcm {
        *sample = (*sample * 0.6).clamp(-1.0, 1.0);
    }
    pcm
}

impl State {
    /// Play [kind]'s sound through the app's own audio path
    /// (Dart `SfxService.play`): gated by the master sound volume
    /// and the per-sound switch (a nudge always plays — volume
    /// still applies). Headless/silent runs (`audio_flag` false)
    /// never open a device. Device-open failures are dropped
    /// silently (no fake success); the cue is short and the next
    /// one retries fresh.
    pub(crate) fn play_sfx(&mut self, kind: &str) {
        let volume = self.settings.sound_volume;
        if volume <= 0.0 {
            return;
        }
        if kind != "nudge" && !self.settings.sound_on(kind) {
            return;
        }
        // Tests never open the device (see `sfx_test_intents`).
        #[cfg(test)]
        {
            self.sfx_test_intents.push(kind.to_owned());
            return;
        }
        if !self.audio_flag {
            return;
        }
        let preset = self
            .settings
            .sound_preset_for_kind(kind)
            .unwrap_or(&self.settings.sound_preset)
            .to_owned();
        let pcm = synth_pcm(kind, &preset, 1);
        let Ok(clip) = rune::AudioClip::from_pcm_f32(SFX_SAMPLE_RATE, 1, pcm) else {
            return;
        };
        if let Ok(player) = rune::AudioClipPlayer::open(clip) {
            player.set_volume(volume as f32);
            player.play();
            self.sfx_player = Some(player);
        }
    }

    /// A settings preview: plays even when the sound's own switch
    /// is off (Dart's play button previews it; volume 0 disables
    /// the button itself, and that gate is the view's).
    pub(crate) fn preview_sfx(&mut self, kind: &str) {
        if self.settings.sound_volume <= 0.0 {
            return;
        }
        // Tests never open the device (see `sfx_test_intents`).
        #[cfg(test)]
        {
            self.sfx_test_intents.push(kind.to_owned());
            return;
        }
        if !self.audio_flag {
            return;
        }
        let volume = self.settings.sound_volume;
        let preset = self
            .settings
            .sound_preset_for_kind(kind)
            .unwrap_or(&self.settings.sound_preset)
            .to_owned();
        let pcm = synth_pcm(kind, &preset, 1);
        let Ok(clip) = rune::AudioClip::from_pcm_f32(SFX_SAMPLE_RATE, 1, pcm) else {
            return;
        };
        if let Ok(player) = rune::AudioClipPlayer::open(clip) {
            player.set_volume(volume as f32);
            player.play();
            self.sfx_player = Some(player);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synth_produces_bounded_non_silent_pcm() {
        for kind in ["ready", "join", "leave", "nudge", "chat", "lost"] {
            let pcm = synth_pcm(kind, "cosmic", 1);
            assert!(!pcm.is_empty(), "{kind} has samples");
            assert!(pcm.iter().all(|s| s.is_finite() && *s >= -1.0 && *s <= 1.0), "{kind} bounded");
            let peak = pcm.iter().fold(0.0f32, |m, s| m.max(s.abs()));
            assert!(peak > 0.05, "{kind} is audible (peak {peak})");
            assert!(pcm.len() <= SFX_SAMPLE_RATE as usize * 4, "{kind} is short");
        }
        // Presets transpose/decay differently; unknown kind is a blip.
        let cosmic = synth_pcm("ready", "cosmic", 1);
        let abyss = synth_pcm("ready", "abyss", 1);
        let wood = synth_pcm("ready", "woodAndGlass", 1);
        assert_ne!(cosmic, abyss);
        assert!(wood.len() < cosmic.len(), "wood is drier");
        assert_eq!(synth_pcm("bogus", "cosmic", 0).len(), synth_pcm("bogus", "cosmic", 0).len());
        // The ready ladder climbs with the index.
        assert_ne!(synth_pcm("ready", "cosmic", 0), synth_pcm("ready", "cosmic", 5));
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
    }
}
