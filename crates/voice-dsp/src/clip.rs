//! Whether a microphone is set so high that it distorts.
//!
//! Past its top a recording is flat: sample after sample at the limit. No
//! later stage can bring back what was cut off, only make it quieter, so all
//! there is to do is to tell the person, whose system has the setting.

/// At or over this a sample is at the top.
const TOP: f32 = 0.985;
/// This many in a row are a flat top; a peak that only just fits has one or two.
const FLAT: u32 = 4;
/// How many milliseconds of flattened sound it takes to say so, and how few to
/// stop, of the last while.
const SAY_MS: f32 = 40.0;
const REST_MS: f32 = 5.0;
/// How long that while is.
const WHILE_SECS: f32 = 4.0;

#[derive(Default)]
pub struct Clipping {
    row: u32,
    /// Milliseconds of sound with a flat top in them, fading over time.
    recent: f32,
    says: bool,
}

impl Clipping {
    /// Hear a block of mono sound as it was captured. Returns whether the
    /// microphone distorts too often.
    pub fn hear(&mut self, samples: &[f32], rate: u32) -> bool {
        let mut flat = false;
        for s in samples {
            self.row = if s.abs() >= TOP { self.row + 1 } else { 0 };
            flat |= self.row >= FLAT;
        }
        let secs = samples.len() as f32 / rate.max(1) as f32;
        self.recent *= (-secs / WHILE_SECS).exp();
        if flat {
            self.recent += secs * 1000.0;
        }
        self.says = self.recent > if self.says { REST_MS } else { SAY_MS };
        self.says
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(c: &mut Clipping, secs: f32, peak: f32) -> bool {
        let mut says = false;
        for b in 0..(secs * 200.0) as usize {
            let x: Vec<f32> = (0..240).map(|i| (peak * ((b * 240 + i) as f32 * 0.03).sin()).clamp(-1.0, 1.0)).collect();
            says = c.hear(&x, 48_000);
        }
        says
    }

    #[test]
    fn a_flattened_voice_is_told_and_a_loud_one_is_not() {
        assert!(!run(&mut Clipping::default(), 3.0, 0.97), "loud, and whole");
        let mut c = Clipping::default();
        assert!(run(&mut c, 0.5, 3.0), "cut off at the top");
        assert!(run(&mut c, 5.0, 0.3), "it stays said for a while");
        assert!(!run(&mut c, 30.0, 0.3), "and is over once it was turned down");
    }

    #[test]
    fn one_bang_says_nothing() {
        let mut c = Clipping::default();
        assert!(!run(&mut c, 0.02, 3.0));
    }
}
