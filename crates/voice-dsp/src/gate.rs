//! A gate with a threshold the listener's friend sets by hand: quieter than
//! this, nothing is sent.
//!
//! Suppression decides what is speech. It cannot know that the voice in the
//! next room, or the person's own breathing, is not wanted either; how loud
//! this microphone hears them against its owner is something only the owner
//! can see. So it is a line on a meter, and the meter is the one the decision
//! is made with.
//!
//! The level is taken from what comes out of suppression, before the leveller
//! makes it all alike; the gate then acts on what comes out of the leveller,
//! which the expander's lookahead has held back a little by then, so that it is
//! open when the word that opened it gets there.

use crate::hold_peak;

/// How long it stays open after the last sound over the threshold: the gaps
/// between words, and the quiet end of one.
const HOLD_SECS: f32 = 0.35;
/// How fast it opens and closes, as time constants. Closing is a fade: a cut
/// is heard as a click.
const OPEN_MS: f32 = 2.0;
const CLOSE_MS: f32 = 60.0;
/// Under this it is as good as silence, and is made silence.
const SHUT: f32 = 1.0e-3;

pub struct Gate {
    rate: u32,
    /// The held level, linear RMS.
    level: f32,
    /// Seconds it stays open yet.
    hold: f32,
    gain: f32,
}

impl Gate {
    pub fn new(rate: u32) -> Gate {
        Gate { rate: rate.max(1), level: 0.0, hold: 0.0, gain: 1.0 }
    }

    /// Hear a block of mono sound, as it is before it is levelled. Returns the
    /// level to show, linear.
    pub fn hear(&mut self, samples: &[f32], threshold: Option<f32>) -> f32 {
        let secs = samples.len() as f32 / self.rate as f32;
        let now = crate::rms(samples);
        self.level = hold_peak(self.level, now, secs);
        // By what is heard now: the held level is for the eye, and would keep
        // it open longer the louder the word before was.
        self.hold = match threshold {
            Some(db) if now < from_db(db) => (self.hold - secs).max(0.0),
            _ => HOLD_SECS,
        };
        self.level
    }

    /// Whether sound goes through.
    pub fn is_open(&self) -> bool {
        self.hold > 0.0
    }

    /// Fade `samples` out while it is shut, and back in when it opens.
    pub fn process(&mut self, samples: &mut [f32]) {
        let to = if self.is_open() { 1.0 } else { 0.0 };
        if to == 1.0 && self.gain > 0.999 {
            self.gain = 1.0;
            return;
        }
        let ms = if to > self.gain { OPEN_MS } else { CLOSE_MS };
        let keep = (-1000.0 / (ms * self.rate as f32)).exp();
        for s in samples {
            self.gain = to + (self.gain - to) * keep;
            *s = if to == 0.0 && self.gain < SHUT { 0.0 } else { *s * self.gain };
        }
    }
}

fn from_db(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    /// `secs` of a tone whose RMS is `db`, in 10 ms blocks through the gate;
    /// the RMS of its last tenth of a second.
    fn run(g: &mut Gate, db: f32, secs: f32, threshold: Option<f32>) -> f32 {
        let peak = from_db(db) * 2f32.sqrt();
        let mut out = Vec::new();
        for block in 0..(secs * 100.0) as usize {
            let mut b: Vec<f32> = (0..480)
                .map(|i| peak * (std::f32::consts::TAU * 200.0 * (block * 480 + i) as f32 / RATE as f32).sin())
                .collect();
            g.hear(&b, threshold);
            g.process(&mut b);
            out.extend(b);
        }
        crate::rms(&out[out.len() - 4_800..])
    }

    #[test]
    fn what_is_over_the_line_goes_through_and_what_is_under_it_does_not() {
        let mut g = Gate::new(RATE);
        let loud = run(&mut g, -25.0, 1.0, Some(-45.0));
        assert!((loud - from_db(-25.0)).abs() < 0.002, "{loud}");
        assert!(g.is_open());
        assert_eq!(run(&mut g, -55.0, 1.5, Some(-45.0)), 0.0, "silence, not a whisper");
        assert!(!g.is_open());
        assert!(run(&mut g, -25.0, 0.3, Some(-45.0)) > from_db(-26.0), "open again");
    }

    #[test]
    fn it_stays_open_over_the_gap_between_two_words() {
        let mut g = Gate::new(RATE);
        run(&mut g, -25.0, 0.5, Some(-45.0));
        run(&mut g, -80.0, 0.25, Some(-45.0));
        assert!(g.is_open());
        run(&mut g, -80.0, 0.2, Some(-45.0));
        assert!(!g.is_open());
    }

    #[test]
    fn without_a_line_everything_goes_through_untouched() {
        let mut g = Gate::new(RATE);
        let quiet = run(&mut g, -70.0, 2.0, None);
        assert!((quiet - from_db(-70.0)).abs() < 1.0e-5);
        // Moved by hand while it is shut, it opens at once.
        run(&mut g, -60.0, 1.0, Some(-40.0));
        assert!(!g.is_open());
        run(&mut g, -60.0, 0.1, Some(-65.0));
        assert!(g.is_open());
    }

    #[test]
    fn it_never_steps() {
        let mut g = Gate::new(RATE);
        run(&mut g, -20.0, 0.5, Some(-40.0));
        let mut last = 0.1;
        for _ in 0..100 {
            let mut b = vec![0.1f32; 480];
            g.hear(&[0.0; 480], Some(-40.0));
            g.process(&mut b);
            for s in b {
                assert!((s - last).abs() < 0.002, "a step of {}", s - last);
                last = s;
            }
        }
        assert_eq!(last, 0.0);
    }
}
