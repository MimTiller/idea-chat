//! Takes the sting out of S, T and SH, and the glare off a bright microphone.
//!
//! A sibilant is all high frequencies, and short: the leveller, which goes by
//! seconds, and the softener, which goes by how loud the whole is, let it
//! through. So the highs are weighed on their own here, against the voice they
//! belong to, and turned down for the few milliseconds they stand out of it.
//! What is below [`SPLIT_HZ`] is never touched: the word stays where it is.
//!
//! The two halves are a Linkwitz-Riley pair of the fourth order: they add up to
//! an even response again, and an S does not leak around through the lower one.

/// Where the highs start.
const SPLIT_HZ: f32 = 3_800.0;
/// How fast the highs are weighed, turned down and let go again. A T is over
/// in 10 ms.
const HEAR_MS: f32 = 1.5;
const DOWN_MS: f32 = 0.7;
const UP_MS: f32 = 35.0;
/// How long the voice is weighed over, and what is too quiet to be one.
const VOICE_MS: f32 = 500.0;
const VOICE_LEAST_DB: f32 = -50.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sibilance {
    /// How far under the voice the highs may come before they are too much, dB.
    pub under_db: f32,
    /// How much of what is over that stays.
    pub kept: f32,
    /// The most they are turned down, dB.
    pub most_db: f32,
    /// Taken off them always, dB.
    pub tilt_db: f32,
}

impl Sibilance {
    pub const NORMAL: Sibilance = Sibilance { under_db: 14.0, kept: 0.25, most_db: 12.0, tilt_db: 2.0 };
    pub const STRONG: Sibilance = Sibilance { under_db: 19.0, kept: 0.15, most_db: 18.0, tilt_db: 4.0 };
}

/// A second-order section, transposed direct form II.
#[derive(Clone, Copy)]
struct Biquad {
    b: [f32; 3],
    a: [f32; 2],
    z: [f32; 2],
}

impl Biquad {
    fn new(hz: f32, rate: u32, high: bool) -> Biquad {
        let (sin, cos) = (std::f32::consts::TAU * hz.min(rate as f32 * 0.45) / rate.max(1) as f32).sin_cos();
        let alpha = sin / std::f32::consts::SQRT_2;
        let a0 = 1.0 + alpha;
        let edge = if high { (1.0 + cos) / 2.0 } else { (1.0 - cos) / 2.0 } / a0;
        let middle = if high { -2.0 * edge } else { 2.0 * edge };
        Biquad { b: [edge, middle, edge], a: [-2.0 * cos / a0, (1.0 - alpha) / a0], z: [0.0; 2] }
    }

    fn next(&mut self, x: f32) -> f32 {
        let y = self.b[0] * x + self.z[0];
        self.z[0] = self.b[1] * x - self.a[0] * y + self.z[1];
        self.z[1] = self.b[2] * x - self.a[1] * y;
        y
    }
}

pub struct Deesser {
    cfg: Sibilance,
    low: [Biquad; 2],
    high: [Biquad; 2],
    highs: f32,
    voice: f32,
    gain: f32,
    tilt: f32,
    least: f32,
    under: f32,
    hear: f32,
    down: f32,
    up: f32,
    slow: f32,
}

fn keep(ms: f32, rate: u32) -> f32 {
    (-1000.0 / (ms * rate.max(1) as f32)).exp()
}

fn lin(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

impl Deesser {
    pub fn new(cfg: Sibilance, rate: u32) -> Deesser {
        Deesser {
            cfg,
            low: [Biquad::new(SPLIT_HZ, rate, false); 2],
            high: [Biquad::new(SPLIT_HZ, rate, true); 2],
            highs: 0.0,
            // A levelled voice, until it is heard.
            voice: lin(-20.0).powi(2),
            gain: 1.0,
            tilt: lin(-cfg.tilt_db),
            least: lin(-cfg.most_db),
            under: lin(-cfg.under_db).powi(2),
            hear: keep(HEAR_MS, rate),
            down: keep(DOWN_MS, rate),
            up: keep(UP_MS, rate),
            slow: keep(VOICE_MS, rate),
        }
    }

    pub fn config(&self) -> Sibilance {
        self.cfg
    }

    pub fn process(&mut self, samples: &mut [f32]) {
        let quiet = lin(VOICE_LEAST_DB).powi(2);
        for s in samples {
            let low = self.low.iter_mut().fold(*s, |x, half| half.next(x));
            let high = self.high.iter_mut().fold(*s, |x, half| half.next(x));
            self.highs = self.highs * self.hear + high * high * (1.0 - self.hear);
            // By its low part: a long S is not a louder voice.
            let energy = low * low;
            if energy > quiet {
                self.voice = self.voice * self.slow + energy * (1.0 - self.slow);
            }
            let line = self.voice * self.under;
            let to = if self.highs > line {
                (line / self.highs).powf((1.0 - self.cfg.kept) / 2.0).max(self.least)
            } else {
                1.0
            };
            let c = if to < self.gain { self.down } else { self.up };
            self.gain = to + (self.gain - to) * c;
            *s = low + high * self.gain * self.tilt;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    fn tone(secs: f32, hz: f32, db: f32) -> Vec<f32> {
        let peak = lin(db) * 2f32.sqrt();
        (0..(RATE as f32 * secs) as usize).map(|i| peak * (i as f32 * hz * std::f32::consts::TAU / RATE as f32).sin()).collect()
    }

    fn db(x: &[f32]) -> f32 {
        20.0 * crate::rms(x).log10()
    }

    /// A vowel, then an S of 100 ms, then the vowel again.
    fn word(s_db: f32, how: Sibilance) -> (f32, f32) {
        let mut x = tone(1.0, 300.0, -20.0);
        let from = x.len();
        x.extend(tone(0.1, 7_000.0, s_db));
        let to = x.len();
        x.extend(tone(0.3, 300.0, -20.0));
        Deesser::new(how, RATE).process(&mut x);
        (db(&x[from + 480..to]), db(&x[to + 480..to + 4_800]))
    }

    #[test]
    fn a_sharp_s_comes_down_and_the_vowel_after_it_stays() {
        for (how, least) in [(Sibilance::NORMAL, 8.0), (Sibilance::STRONG, 14.0)] {
            let (s, vowel) = word(-22.0, how);
            assert!(s < -22.0 - least, "{how:?}: {s:.1}");
            assert!((vowel + 20.0).abs() < 0.5, "{how:?}: {vowel:.1}");
        }
    }

    #[test]
    fn the_two_halves_add_up() {
        let none = Sibilance { under_db: -40.0, kept: 1.0, most_db: 0.0, tilt_db: 0.0 };
        for hz in [200.0, 2_000.0, 4_500.0, 6_000.0, 12_000.0] {
            let mut x = tone(0.5, hz, -20.0);
            Deesser::new(none, RATE).process(&mut x);
            assert!((db(&x[RATE as usize / 4..]) + 20.0).abs() < 0.1, "{hz} Hz");
        }
    }

    #[test]
    fn a_soft_s_only_gets_the_tilt() {
        let (s, _) = word(-40.0, Sibilance::NORMAL);
        assert!((s + 40.0 + Sibilance::NORMAL.tilt_db).abs() < 1.0, "{s:.1}");
    }

    #[test]
    fn it_goes_by_the_voice_and_not_by_a_fixed_level() {
        let cut = |quieter: f32| {
            let mut x = tone(3.0, 300.0, -20.0 - quieter);
            let from = x.len();
            x.extend(tone(0.1, 7_000.0, -22.0 - quieter));
            Deesser::new(Sibilance::NORMAL, RATE).process(&mut x);
            db(&x[from + 480..]) + 22.0 + quieter
        };
        assert!((cut(0.0) - cut(12.0)).abs() < 1.0, "{:.1} {:.1}", cut(0.0), cut(12.0));
    }
}
