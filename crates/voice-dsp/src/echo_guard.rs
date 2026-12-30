//! What echo removal leaves, kept from being sent.
//!
//! The browser takes what a device plays out of what its microphone hears, but
//! on a speakerphone never all of it. The rest is faint, and it is speech: the
//! suppression lets it through, and the leveller, which brings a quiet voice
//! up, brings it up too. So the people on the other side hear themselves.
//!
//! A voice at the microphone is much louder than that. While the others are
//! heard here, only what comes near the level this microphone's owner speaks
//! at goes through. Talking over them still works.

/// Louder than this the others are heard, as a peak.
const FAR_PEAK: f32 = 0.02;
/// An echo is this much later than its sound at most, with all there is on the
/// way.
const FAR_HOLD_SECS: f32 = 0.5;
/// How far under the owner's level may still be the owner, dB; and that level
/// while it is not known, dBFS.
const UNDER_DB: f32 = 12.0;
const UNKNOWN_DB: f32 = -28.0;
/// How long it stays open after the owner's last sound.
const NEAR_HOLD_SECS: f32 = 0.25;
const SHUT_DB: f32 = -36.0;
const OPEN_MS: f32 = 4.0;
const SHUT_MS: f32 = 40.0;

pub struct EchoGuard {
    rate: u32,
    far: f32,
    near: f32,
    gain: f32,
    shut: bool,
}

impl EchoGuard {
    pub fn new(rate: u32) -> EchoGuard {
        EchoGuard { rate: rate.max(1), far: 0.0, near: 0.0, gain: 1.0, shut: false }
    }

    /// Hear a block as the microphone has it, while the loudest of the others
    /// here peaks at `far_peak`. `voice_db` is the owner's level, if known.
    /// Answers whether it is echo at most.
    pub fn hear(&mut self, samples: &[f32], far_peak: f32, voice_db: Option<f32>) -> bool {
        let secs = samples.len() as f32 / self.rate as f32;
        self.far = if far_peak > FAR_PEAK { FAR_HOLD_SECS } else { (self.far - secs).max(0.0) };
        let line = voice_db.unwrap_or(UNKNOWN_DB) - UNDER_DB;
        let near = 20.0 * crate::rms(samples).max(1.0e-7).log10() > line;
        self.near = if near { NEAR_HOLD_SECS } else { (self.near - secs).max(0.0) };
        self.shut = self.far > 0.0 && self.near == 0.0;
        self.shut
    }

    pub fn process(&mut self, samples: &mut [f32]) {
        let to = if self.shut { 10f32.powf(SHUT_DB / 20.0) } else { 1.0 };
        if to == 1.0 && self.gain > 0.999 {
            self.gain = 1.0;
            return;
        }
        let ms = if self.shut { SHUT_MS } else { OPEN_MS };
        let keep = (-1000.0 / (ms * self.rate as f32)).exp();
        for s in samples {
            self.gain = to + (self.gain - to) * keep;
            *s *= self.gain;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(mic_db: f32, far: f32) -> f32 {
        let peak = 10f32.powf(mic_db / 20.0) * 2f32.sqrt();
        let mut guard = EchoGuard::new(48_000);
        let mut last = 0.0;
        for b in 0..100 {
            let mut x: Vec<f32> = (0..480).map(|i| peak * ((b * 480 + i) as f32 * 0.03).sin()).collect();
            let before = crate::rms(&x);
            guard.hear(&x, far, Some(-30.0));
            guard.process(&mut x);
            last = 20.0 * (crate::rms(&x) / before).log10();
        }
        last
    }

    #[test]
    fn a_faint_echo_is_shut_out_and_a_voice_is_not() {
        assert!(run(-50.0, 0.3) < -30.0, "the others talk, and this is them");
        assert!(run(-32.0, 0.3).abs() < 0.1, "the owner talks over them");
        assert!(run(-50.0, 0.0).abs() < 0.1, "nobody else talks: a quiet word is a quiet word");
    }
}
