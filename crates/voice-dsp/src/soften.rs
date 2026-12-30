//! Takes the edge off a shout or a laugh, and off nothing else.
//!
//! The leveller sets how loud a person is and is slow about it, so that no
//! single moment moves it. What stands far out of a voice at that level is
//! this stage's: it turns down only the part that stands out, by half, and is
//! gone as soon as the sound is. Ordinary speech stays under the line and goes
//! through bit for bit, and so do the words after a shout.

/// The line, as RMS over a few milliseconds: well over the loudest syllables
/// of a voice on the leveller's target of -20.
const LINE_DB: f32 = -11.0;
/// How much of what is over the line stays.
const KEPT: f32 = 0.5;
/// How long the loudness is taken over, and how fast the turning down comes
/// and goes.
const HEAR_MS: f32 = 6.0;
const DOWN_MS: f32 = 4.0;
const UP_MS: f32 = 50.0;

pub struct Softener {
    mean_square: f32,
    gain: f32,
    hear: f32,
    down: f32,
    up: f32,
    line: f32,
}

fn keep(ms: f32, rate: u32) -> f32 {
    (-1000.0 / (ms * rate.max(1) as f32)).exp()
}

impl Softener {
    pub fn new(rate: u32) -> Softener {
        Softener {
            mean_square: 0.0,
            gain: 1.0,
            hear: keep(HEAR_MS, rate),
            down: keep(DOWN_MS, rate),
            up: keep(UP_MS, rate),
            line: 10f32.powf(LINE_DB / 10.0),
        }
    }

    pub fn process(&mut self, samples: &mut [f32]) {
        for s in samples {
            self.mean_square = self.mean_square * self.hear + *s * *s * (1.0 - self.hear);
            let to = if self.mean_square > self.line {
                // Half of the excess in dB is the fourth root of it as power.
                (self.line / self.mean_square).powf((1.0 - KEPT) / 2.0)
            } else {
                1.0
            };
            let c = if to < self.gain { self.down } else { self.up };
            self.gain = to + (self.gain - to) * c;
            if self.gain > 0.9999 {
                self.gain = 1.0;
            }
            *s *= self.gain;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    fn tone(secs: f32, db: f32) -> Vec<f32> {
        let peak = 10f32.powf(db / 20.0) * 2f32.sqrt();
        (0..(RATE as f32 * secs) as usize).map(|i| peak * (i as f32 * 0.0262).sin()).collect()
    }

    fn db(x: &[f32]) -> f32 {
        20.0 * crate::rms(x).log10()
    }

    #[test]
    fn ordinary_speech_is_not_touched() {
        let x = tone(1.0, -14.0);
        let mut y = x.clone();
        Softener::new(RATE).process(&mut y);
        assert_eq!(x, y);
    }

    #[test]
    fn a_shout_keeps_half_of_what_stands_out() {
        let mut y = tone(1.0, -5.0);
        Softener::new(RATE).process(&mut y);
        let at = db(&y[RATE as usize / 2..]);
        assert!((at + 8.0).abs() < 0.7, "6 over the line, 3 left: {at:.1}");
    }

    #[test]
    fn the_word_after_it_is_as_loud_as_ever() {
        let mut y = tone(0.4, -5.0);
        let from = y.len() + RATE as usize / 5;
        y.extend(vec![0.0; RATE as usize / 5]);
        y.extend(tone(0.3, -20.0));
        Softener::new(RATE).process(&mut y);
        let at = db(&y[from..from + 4_800]);
        assert!((at + 20.0).abs() < 0.3, "{at:.1}");
    }
}
