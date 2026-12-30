//! The last step up: from the level the stages work at to the one a call
//! should have, and nothing over the top.
//!
//! The stages before it need room above the voice, so they work at -20 dBFS,
//! which is quiet next to everything else a computer plays.

const CEILING_DB: f32 = -1.0;
const LET_GO_MS: f32 = 60.0;

pub struct Lift {
    gain: f32,
    ceiling: f32,
    limit: f32,
    let_go: f32,
}

/// What a voice is raised by, dB: to about -15 dBFS while speaking.
pub const LIFT_DB: f32 = 5.0;

impl Lift {
    pub fn new(gain_db: f32, rate: u32) -> Lift {
        Lift {
            gain: 10f32.powf(gain_db / 20.0),
            ceiling: 10f32.powf(CEILING_DB / 20.0),
            limit: 1.0,
            let_go: (-1000.0 / (LET_GO_MS * rate.max(1) as f32)).exp(),
        }
    }

    pub fn process(&mut self, samples: &mut [f32]) {
        for s in samples {
            let up = *s * self.gain;
            self.limit = (1.0 + (self.limit - 1.0) * self.let_go).min(self.ceiling / up.abs().max(self.ceiling));
            *s = up * self.limit;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_lifts_and_never_goes_over() {
        let run = |peak: f32| {
            let mut x: Vec<f32> = (0..48_000).map(|i| peak * (i as f32 * 0.0262).sin()).collect();
            Lift::new(LIFT_DB, 48_000).process(&mut x);
            x.iter().fold(0f32, |m, s| m.max(s.abs()))
        };
        assert!((run(0.1) - 0.1 * 10f32.powf(LIFT_DB / 20.0)).abs() < 1.0e-3);
        assert!(run(1.0) <= 10f32.powf(CEILING_DB / 20.0) + 1.0e-6);
    }
}
