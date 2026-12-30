//! Brings the words of a sentence closer together in loudness.
//!
//! The leveller gets a voice to its level and is slow about it, so that it
//! never follows a word. Within a sentence some words are still twice as loud
//! as others. This is a light compressor for that: over the line it keeps part
//! of what is over, and makes up for what that takes from the whole.

const HEAR_MS: f32 = 25.0;
const DOWN_MS: f32 = 12.0;
const UP_MS: f32 = 160.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Steadiness {
    /// Under the leveller's target of -20, so that it works on most of a
    /// sentence.
    pub line_db: f32,
    pub kept: f32,
    pub make_up_db: f32,
}

impl Default for Steadiness {
    fn default() -> Self {
        Steadiness { line_db: -24.0, kept: 0.5, make_up_db: 2.0 }
    }
}

pub struct Steadier {
    cfg: Steadiness,
    mean_square: f32,
    gain: f32,
    line: f32,
    make_up: f32,
    hear: f32,
    down: f32,
    up: f32,
}

fn keep(ms: f32, rate: u32) -> f32 {
    (-1000.0 / (ms * rate.max(1) as f32)).exp()
}

impl Steadier {
    pub fn new(cfg: Steadiness, rate: u32) -> Steadier {
        Steadier {
            cfg,
            mean_square: 0.0,
            gain: 1.0,
            line: 10f32.powf(cfg.line_db / 10.0),
            make_up: 10f32.powf(cfg.make_up_db / 20.0),
            hear: keep(HEAR_MS, rate),
            down: keep(DOWN_MS, rate),
            up: keep(UP_MS, rate),
        }
    }

    pub fn process(&mut self, samples: &mut [f32]) {
        for s in samples {
            self.mean_square = self.mean_square * self.hear + *s * *s * (1.0 - self.hear);
            let to = if self.mean_square > self.line { (self.line / self.mean_square).powf((1.0 - self.cfg.kept) / 2.0) } else { 1.0 };
            let c = if to < self.gain { self.down } else { self.up };
            self.gain = to + (self.gain - to) * c;
            *s *= self.gain * self.make_up;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    #[test]
    fn a_loud_word_and_a_quiet_one_come_closer() {
        let word = |db: f32| {
            let peak = 10f32.powf(db / 20.0) * 2f32.sqrt();
            let mut x: Vec<f32> = (0..RATE as usize / 2).map(|i| peak * (i as f32 * 0.0262).sin()).collect();
            Steadier::new(Steadiness::default(), RATE).process(&mut x);
            20.0 * crate::rms(&x[RATE as usize / 4..]).log10()
        };
        let apart = word(-16.0) - word(-24.0);
        assert!((3.5..5.0).contains(&apart), "8 dB apart before, {apart:.1} now");
        assert!((word(-20.0) + 20.0).abs() < 0.7, "and the voice is where it was: {:.1}", word(-20.0));
    }
}
