//! Levelling — the "rebalanced for quality" half of conditioning.
//!
//! Suppression decides what is *noise*. This decides how *loud* what is left
//! should be, and it matters more than it sounds: a call is a mix, and a mix
//! where one person is at -35 dBFS and another at -8 dBFS is not fixed by
//! removing either one's background hiss. Everyone reaches for the volume
//! slider, and the slider is the wrong control — it moves the whole room.
//!
//! Two stages, in this order:
//!
//! 1. **Automatic gain** — a slow-moving gain that pushes the speaker's
//!    level toward a target. Slow both ways, so that it follows the person and
//!    not their loudest moment, and frozen entirely below the gate.
//! 2. **Peak limiting** — an instantaneous ceiling, because stage 1 works on
//!    an average and averages say nothing about the loudest sample. Without
//!    it, a gain that is right for a sentence clips its plosives.
//!
//! # Why the gate is load-bearing
//!
//! An RMS-targeting gain applied to silence asks the impossible: no gain makes
//! zero reach -20 dBFS, so the gain climbs to its limit and waits there for
//! the next syllable to hit like a slammed door. Worse *after* neural
//! suppression than before it, because the suppressor's output between words
//! is far closer to true digital silence than any microphone's.
//!
//! So below [`Leveling::gate_dbfs`] the whole detector freezes — level *and*
//! gain. It is not a noise gate: nothing is muted, and the residual room tone
//! the suppressor deliberately left in passes through at whatever gain the
//! speech before it earned.
//!
//! Freezing the gain alone is not enough, which is the subtle part. The level
//! detector is deliberately slow (it has to be, or the gain follows the
//! syllables), so at the moment speech stops it spends hundreds of
//! milliseconds *decaying* toward the gate — and every sample of that decay
//! reports a quieter and quieter speaker, which is exactly the input that
//! makes a gain climb. The gain would be most of the way to its limit before
//! the gate ever noticed the silence.
//!
//! Hence two detectors from the same energy: a fast one whose only job is to
//! answer "is anyone speaking *right now*", and the slow one that answers "how
//! loud have they been". The fast one crosses the gate in a few milliseconds
//! and freezes the slow one before it can decay into a lie.

/// Levelling parameters. Every field is in the units a person would argue
/// about, not in coefficients — the coefficients are derived per sample rate
/// when a [`Leveler`] is built.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Leveling {
    /// Short-term RMS the gain aims for, in dBFS.
    pub target_dbfs: f32,
    /// The most the gain may boost, in dB. Caps how much of a quiet room's
    /// floor a quiet speaker drags up with them.
    pub max_gain_db: f32,
    /// The most the gain may cut, in dB.
    pub min_gain_db: f32,
    /// How long a stretch the level is taken over. Long enough that one loud
    /// sound is a small part of it.
    pub average_ms: f32,
    /// The most one moment may count for over the level so far, in dB. A laugh
    /// or a bump on the desk is far over it and says nothing of how loud the
    /// next word will be; somebody who really is louder gets there anyway, a
    /// little later. `INFINITY` for no such limit.
    pub surge_db: f32,
    /// Time constant for gain *reduction*. Not short: what is too loud for a
    /// moment is the limiter's to catch, and a gain that chases it takes the
    /// next words down as well.
    pub attack_ms: f32,
    /// Time constant for gain *increase*. Long, so the gain does not audibly
    /// breathe between words.
    pub release_ms: f32,
    /// Time constant for both once the microphone is known: after a few
    /// seconds of speech, or from the first word if it started at a gain from
    /// before. The person at it does not change, so what does is a moment, and
    /// a second of shouting is not to take the next sentence down.
    pub settled_ms: f32,
    /// Below this short-term RMS the gain freezes. See the module docs.
    pub gate_dbfs: f32,
    /// Absolute peak ceiling, in dBFS. Headroom below 0 rather than at it,
    /// because the receiver resamples and a resampler's interpolation can
    /// overshoot a sample that was exactly at full scale.
    pub ceiling_dbfs: f32,
    /// How far above the tracked noise floor the signal must be to count as
    /// speech, in dB. `0.0` disables the floor and leaves only
    /// [`gate_dbfs`](Self::gate_dbfs). See [`Leveler`] on why the absolute
    /// gate alone is not enough.
    pub floor_margin_db: f32,
}

impl Default for Leveling {
    fn default() -> Self {
        Leveling {
            // Broadcast speech sits around -20 dBFS RMS; it leaves room for
            // peaks without asking every participant to lean into the mic.
            target_dbfs: -20.0,
            // +18 dB rescues a laptop mic across a desk. Beyond that a
            // suppressor's residue starts arriving with the voice.
            // +12 dB, down from 18: a boost is applied to whatever the
            // suppressor left in as well as to the voice, and 18 dB of it made
            // a room's residue clearly louder than it went in.
            //
            // Up to 24 again: many a microphone is at -45 dBFS as its system has
            // it, and with less it stays too quiet to follow. What suppression
            // leaves in is taken out of the pauses by the expander since.
            max_gain_db: 24.0,
            min_gain_db: -12.0,
            // Were 50, 15 and 400, and nothing kept a surge out: one bump on the
            // desk or a laugh took 10 dB off the words after it for up to two
            // seconds. Measured on speech, these lose 1 dB to the bump and 4 to
            // the laugh, and a voice is still on target within about four.
            average_ms: 400.0,
            surge_db: 6.0,
            attack_ms: 600.0,
            release_ms: 500.0,
            // A shout of a second, 10 to 18 dB up, took 3 to 6 dB off the next
            // words at the speeds above.
            settled_ms: 5000.0,
            // Under the quietest real speech: at -55 a microphone at -50 was
            // taken for the room and never turned up. The room is told by
            // `floor_margin_db`.
            gate_dbfs: -66.0,
            ceiling_dbfs: -1.0,
            floor_margin_db: 12.0,
        }
    }
}

/// One speaker's levelling state. Not `Copy`: the whole point is that it
/// remembers, so a per-stream instance is the unit.
///
/// # The gate follows the room
///
/// An absolute gate assumes the pauses are near digital silence, which is true
/// after a perfect suppressor and of nothing else. A real room left at, say,
/// -45 dBFS by the suppressor is above a -55 dBFS gate, so the leveller reads
/// the pauses as a quiet speaker and turns them *up* — toward the target, by
/// as much as the maximum gain allows. Heard as a call that gets noisier
/// between words, then a word that arrives with the gain already high and
/// clips on the limiter. Measured in the browser on real speech in real noise:
/// with the leveller on, the noise in the pauses came out 3–9 dB louder than
/// without it.
///
/// So the gate also tracks the noise floor — the fast energy's running minimum,
/// quick to fall and slow to rise — and nothing counts as speech unless it is
/// [`Leveling::floor_margin_db`] above it. Noise alone, however loud, cannot
/// move the gain.
pub struct Leveler {
    cfg: Leveling,
    /// Smoothing coefficients, derived once for this sample rate.
    env_coef: f32,
    fast_coef: f32,
    attack_coef: f32,
    release_coef: f32,
    settled_coef: f32,
    limiter_release_coef: f32,
    /// Running mean square of the input, pre-gain. Slow: this is the level
    /// the gain aims at, and it must not follow individual syllables.
    mean_square: f32,
    /// The same energy on a few-millisecond time constant. Used for one thing
    /// only — deciding whether anyone is speaking — because the slow envelope
    /// above cannot answer that question quickly enough to be useful.
    fast_mean_square: f32,
    /// The noise floor, as a mean square: the fast energy's running minimum.
    floor_mean_square: f32,
    floor_fall_coef: f32,
    /// Per-sample multiplier on the floor while the signal is above it: a
    /// fixed rate in dB per second, the usual way a noise floor is tracked.
    floor_rise: f32,
    floor_margin: f32,
    /// `surge_db` as a ratio of mean squares.
    surge: f32,
    /// Current gain, linear.
    gain: f32,
    /// Current limiter attenuation, linear, `0.0..=1.0`.
    limiter: f32,
    /// Samples of speech heard, to know when the gain has settled.
    heard: u64,
    /// Samples the first average starts with.
    first: f32,
    settled: u64,
    /// Whether it started at a gain from before.
    known: bool,
    /// Whether the gain got to where it should be, which ends the learning.
    there: bool,
    /// Cached from `cfg` so the hot loop does no `powf`.
    target_lin: f32,
    gate_mean_square: f32,
    min_gain: f32,
    max_gain: f32,
    ceiling: f32,
}

/// How far a microphone can be turned up before its peaks are near the top,
/// whatever it is that it hears.
///
/// The suppression goes by how loud a voice is as well as by what it sounds
/// like: one at -50 dBFS it takes for the room. So it is given everything
/// loud, and what that took is taken back after it. The leveller cannot do
/// this: it waits for a voice, and none would come through.
pub struct Headroom {
    peak: f32,
}

/// Where the peaks may come to, how much it is turned up at most, and how fast
/// it comes back up after something loud, dB a second.
const PEAKS_DB: f32 = -6.0;
const HEADROOM_MOST_DB: f32 = 24.0;
const HEADROOM_BACK_DB: f32 = 4.0;

impl Default for Headroom {
    fn default() -> Headroom {
        Headroom { peak: db_to_lin(PEAKS_DB - HEADROOM_MOST_DB) }
    }
}

impl Headroom {
    /// The gain for `samples`, in dB, 0 or more.
    pub fn hear(&mut self, samples: &[f32], rate: u32) -> f32 {
        let secs = samples.len() as f32 / rate.max(1) as f32;
        let now = samples.iter().fold(0f32, |m, s| m.max(s.abs()));
        self.peak = (self.peak * db_to_lin(-HEADROOM_BACK_DB * secs)).max(now).max(1.0e-6);
        (PEAKS_DB - 20.0 * self.peak.log10()).clamp(0.0, HEADROOM_MOST_DB)
    }
}

/// Puts a gain on that a [`Leveler`] elsewhere decides, without a step, and
/// nothing over the top.
pub struct Riser {
    gain: Option<f32>,
    limit: f32,
    ease: f32,
    let_go: f32,
}

impl Riser {
    pub fn new(rate: u32) -> Riser {
        Riser { gain: None, limit: 1.0, ease: coefficient(10.0, rate), let_go: coefficient(120.0, rate) }
    }

    pub fn process(&mut self, samples: &mut [f32], gain_db: f32) {
        let (to, top) = (db_to_lin(gain_db), db_to_lin(-1.0));
        let mut gain = self.gain.unwrap_or(to);
        for s in samples {
            gain = to + (gain - to) * self.ease;
            let up = *s * gain;
            self.limit = (1.0 + (self.limit - 1.0) * self.let_go).min(top / up.abs().max(top));
            *s = up * self.limit;
        }
        self.gain = Some(gain);
    }
}

/// One-pole smoothing coefficient for a time constant, at a sample rate.
///
/// `tau_ms <= 0` means "no smoothing" — the value tracks its input exactly,
/// which is what an attack of 0 should mean rather than a division by zero.
fn coefficient(tau_ms: f32, rate: u32) -> f32 {
    if tau_ms <= 0.0 || rate == 0 {
        return 0.0;
    }
    (-1000.0 / (tau_ms * rate as f32)).exp()
}

/// Seconds of speech after which the gain is taken for settled.
const SETTLED_SECS: u64 = 3;
/// This near what it should be, 2 dB.
const NEAR: f32 = 1.26;
/// The room, before it was heard.
const FLOOR_FIRST_DBFS: f32 = -55.0;

fn db_to_lin(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

impl Leveler {
    /// Build a leveller for `rate` Hz.
    ///
    /// The rate is fixed for the leveller's life. Everything upstream of this
    /// in both pipelines is DeepFilterNet output, which is always 48 kHz, so a
    /// mid-stream rate change would mean something further up had gone wrong;
    /// [`Leveler::process`] takes no rate for the same reason.
    pub fn new(cfg: Leveling, rate: u32) -> Leveler {
        let target_lin = db_to_lin(cfg.target_dbfs);
        let gate_lin = db_to_lin(cfg.gate_dbfs);
        Leveler {
            cfg,
            env_coef: coefficient(cfg.average_ms, rate),
            // 5 ms: about one cycle of the lowest voiced pitch, so it settles
            // within a syllable and collapses within a few of them.
            fast_coef: coefficient(5.0, rate),
            attack_coef: coefficient(cfg.attack_ms, rate),
            release_coef: coefficient(cfg.release_ms, rate),
            settled_coef: coefficient(cfg.settled_ms, rate),
            // The limiter attacks instantly and recovers over ~120 ms; faster
            // and it audibly pumps, slower and one plosive ducks a whole word.
            limiter_release_coef: coefficient(120.0, rate),
            // As if on target so far, which asks for no gain.
            mean_square: target_lin * target_lin,
            fast_mean_square: 0.0,
            // Starts at a room that is not quite quiet, and falls to a quieter
            // one in its first pause. Lower, and a steady noise counts as a
            // voice until the floor has climbed to it; higher, and it would be
            // the voice of whoever was already talking when the call opened.
            floor_mean_square: (gate_lin * gate_lin).max(db_to_lin(FLOOR_FIRST_DBFS).powi(2)),
            // Falls to a pause in ~50 ms. Rises at +6 dB/s: a real room is
            // reached within a couple of seconds, while a voice — which dips
            // between syllables — keeps pulling it back down to the room.
            floor_fall_coef: coefficient(50.0, rate),
            floor_rise: 10f32.powf(6.0 / 10.0 / rate.max(1) as f32),
            floor_margin: if cfg.floor_margin_db > 0.0 { 10f32.powf(cfg.floor_margin_db / 10.0) } else { 0.0 },
            surge: 10f32.powf(cfg.surge_db / 10.0),
            // Start at unity: the first frames of a call should sound like the
            // microphone, not like a gain sweep.
            gain: 1.0,
            limiter: 1.0,
            heard: 0,
            first: rate as f32 * 0.02,
            settled: SETTLED_SECS * rate as u64,
            known: false,
            there: false,
            target_lin,
            gate_mean_square: gate_lin * gate_lin,
            min_gain: db_to_lin(cfg.min_gain_db),
            max_gain: db_to_lin(cfg.max_gain_db),
            ceiling: db_to_lin(cfg.ceiling_dbfs),
        }
    }

    /// Start from `gain_db`, where this person's microphone ended up before,
    /// instead of from none.
    pub fn starting_at(mut self, gain_db: f32) -> Leveler {
        self.gain = db_to_lin(gain_db).clamp(self.min_gain, self.max_gain);
        self.known = gain_db != 0.0;
        self.mean_square = (self.target_lin / self.gain).powi(2);
        self
    }

    /// The gain, in dB, once enough speech was heard for it to say something
    /// of the microphone.
    pub fn settled_db(&self) -> Option<f32> {
        (self.there && self.heard >= self.settled).then(|| self.gain_db())
    }

    /// The gain, if it says something of the microphone: settled now, or
    /// started from where it settled before.
    pub fn known_db(&self) -> Option<f32> {
        (self.known || self.there).then(|| self.gain_db())
    }

    /// The gain currently applied, in dB. For meters and diagnostics — a
    /// levelled call that sounds wrong is much easier to explain when you can
    /// see the gain sitting at its limit.
    pub fn gain_db(&self) -> f32 {
        20.0 * self.gain.log10()
    }

    /// Hear `samples` and move the gain, without putting it on them: they are
    /// as the microphone has them, and who applies the gain is elsewhere.
    pub fn learn(&mut self, samples: &[f32]) {
        for x in samples {
            self.learn_one(*x);
        }
    }

    fn learn_one(&mut self, x: f32) {

        // 1. Is anyone speaking right now? The fast detector answers in
        //    milliseconds, which is the whole reason it exists.
        let energy = x * x;
        self.fast_mean_square =
            self.fast_mean_square * self.fast_coef + energy * (1.0 - self.fast_coef);

        // 2. If so, track how loud they have been and move the gain toward
        //    what would put that on target. If not, everything freezes —
        //    see the module docs on why the slow detector must not be left
        //    running through a silence. `sqrt` of a smoothed mean square is
        //    the RMS; comparing squares keeps the gate out of the square
        //    root's way.
        if self.fast_mean_square < self.floor_mean_square {
            self.floor_mean_square = self.fast_mean_square
                + (self.floor_mean_square - self.fast_mean_square) * self.floor_fall_coef;
        } else {
            self.floor_mean_square = (self.floor_mean_square * self.floor_rise)
                .min(self.fast_mean_square)
                .max(self.gate_mean_square);
        }
        let gate = self.gate_mean_square.max(self.floor_mean_square * self.floor_margin);
        if self.fast_mean_square > gate {
            self.heard += 1;
            // From the target up at first, when there is no level so far.
            let most = self.mean_square.max(self.target_lin * self.target_lin * 0.1) * self.surge;
            // The first of an unknown voice is averaged over what there is of
            // it, rather than away from a level nobody had.
            let keep = if self.known { self.env_coef } else { self.env_coef.min(1.0 - 1.0 / (self.heard as f32 + self.first)) };
            self.mean_square = self.mean_square * keep + energy.min(most) * (1.0 - keep);
            let rms = self.mean_square.sqrt();
            let desired = (self.target_lin / rms).clamp(self.min_gain, self.max_gain);
            // Toward a SMALLER gain is the attack, a little the quicker of
            // the two.
            self.there |= self.heard >= self.settled && (desired / self.gain).max(self.gain / desired) < NEAR;
            let coef = if self.known || self.there {
                self.settled_coef
            } else if desired < self.gain {
                self.attack_coef
            } else {
                self.release_coef
            };
            self.gain = desired + (self.gain - desired) * coef;
        }
    }

    /// Level `samples` in place. Mono is assumed, which is what both
    /// suppression paths emit.
    pub fn process(&mut self, samples: &mut [f32]) {
        for sample in samples.iter_mut() {
            let x = *sample;
            self.learn_one(x);
            let amplified = x * self.gain;

            // 3. Ceiling. The average said nothing about this sample, so the
            //    limiter answers instantly and lets go slowly.
            let magnitude = amplified.abs();
            if magnitude > self.ceiling {
                // Exactly enough attenuation to land on the ceiling, taken
                // immediately — a limiter that eases into it is a limiter that
                // clips on the way.
                self.limiter = self.limiter.min(self.ceiling / magnitude);
            } else {
                self.limiter = 1.0 + (self.limiter - 1.0) * self.limiter_release_coef;
            }

            *sample = amplified * self.limiter;
        }
    }

    /// The configuration this leveller was built with.
    pub fn config(&self) -> Leveling {
        self.cfg
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Speech as this stage sees it: syllables of 180 ms with 70 ms between.
    fn syllables(seconds: f32, level_db: f32) -> Vec<f32> {
        let peak = db_to_lin(level_db) * 2f32.sqrt();
        (0..(RATE as f32 * seconds) as usize)
            .map(|i| {
                let on = i % 12_000 < 8_640;
                if on { peak * (i as f32 * 180.0 * std::f32::consts::TAU / RATE as f32).sin() } else { 0.0 }
            })
            .collect()
    }

    /// How far a loud `burst` of `ms` takes the second after it down, in dB.
    fn drop_after(ms: usize, burst_db: f32) -> f32 {
        let run = |loud: bool| {
            let mut x = syllables(8.0, -26.0);
            let at = RATE as usize * 6;
            if loud {
                for (i, s) in x[at..at + RATE as usize * ms / 1000].iter_mut().enumerate() {
                    *s += db_to_lin(burst_db) * 2f32.sqrt() * (i as f32 * 0.0137).sin();
                }
            }
            let mut level = Leveler::new(Leveling::default(), RATE);
            for block in x.chunks_mut(480) {
                level.process(block);
            }
            let from = at + RATE as usize * ms / 1000;
            dbfs(rms(&x[from..from + RATE as usize]))
        };
        run(true) - run(false)
    }

    #[test]
    fn one_loud_sound_does_not_take_the_next_words_down() {
        let (bump, laugh) = (drop_after(120, -8.0), drop_after(600, -10.0));
        assert!(bump > -2.5, "a bump on the desk: {bump:.1} dB");
        assert!(laugh > -7.0, "a laugh: {laugh:.1} dB");
    }

    #[test]
    fn a_shout_on_a_settled_microphone_leaves_the_next_words_alone() {
        let after = |settled_ms: f32| {
            let mut x = syllables(12.0, -20.0);
            let at = RATE as usize * 9;
            x[at..at + RATE as usize].iter_mut().for_each(|s| *s *= db_to_lin(14.0));
            let mut level = Leveler::new(Leveling { settled_ms, ..Leveling::default() }, RATE);
            level.process(&mut x[..at]);
            let before = level.gain_db();
            level.process(&mut x[at..at + RATE as usize]);
            level.gain_db() - before
        };
        let (now, quick) = (after(Leveling::default().settled_ms), after(900.0));
        assert!(now > -2.0, "a second of shouting: {now:.1} dB");
        assert!(quick < -3.0, "which is a lot at the speed it learns at: {quick:.1} dB");
    }

    #[test]
    fn a_microphone_is_turned_up_as_far_as_its_peaks_allow() {
        let gain = |db: f32| {
            let mut room = Headroom::default();
            syllables(3.0, db).chunks(480).fold(0.0, |_, b| room.hear(b, RATE))
        };
        assert_eq!(gain(-60.0), HEADROOM_MOST_DB);
        assert_eq!(gain(-5.0), 0.0);
        assert!((gain(-26.0) - 17.0).abs() < 2.0, "{:.1}", gain(-26.0));
    }

    /// Heard after the suppression and applied before it, some blocks late.
    #[test]
    fn what_it_learns_can_be_applied_elsewhere() {
        for mic in [-50.0, -10.0] {
            let mut x = syllables(15.0, mic);
            let mut level = Leveler::new(Leveling::default(), RATE);
            let mut riser = Riser::new(RATE);
            let mut late = std::collections::VecDeque::from([0.0; 4]);
            for b in x.chunks_mut(480) {
                level.learn(b);
                late.push_back(level.gain_db());
                riser.process(b, late.pop_front().unwrap());
            }
            let on: Vec<f32> = x[RATE as usize * 10..].chunks(480).filter(|b| rms(b) > 0.01).flatten().copied().collect();
            let want = if mic == -50.0 { -26.0 } else { -20.0 };
            assert!((dbfs(rms(&on)) - want).abs() < 2.0, "a microphone at {mic}: {:.1}", dbfs(rms(&on)));
        }
    }

    #[test]
    fn a_very_quiet_microphone_is_brought_up_too() {
        for mic in [-45.0, -50.0] {
            let mut x = syllables(20.0, mic);
            let mut level = Leveler::new(Leveling::default(), RATE);
            x.chunks_mut(480).for_each(|b| level.process(b));
            let to = level.gain_db();
            assert!(to > 22.0, "a microphone at {mic}: {to:.1} dB");
        }
    }

    #[test]
    fn a_known_microphone_is_right_from_the_first_word() {
        let first = |mic: f32, start: Option<f32>| {
            let mut x = syllables(1.0, mic);
            let mut level = Leveler::new(Leveling::default(), RATE);
            if let Some(db) = start {
                level = level.starting_at(db);
            }
            x.chunks_mut(480).for_each(|b| level.process(b));
            let on: Vec<f32> = x.chunks(480).filter(|b| rms(b) > 0.01).flatten().copied().collect();
            dbfs(rms(&on))
        };
        for mic in [-30.0, -10.0] {
            let mut x = syllables(12.0, mic);
            let mut level = Leveler::new(Leveling::default(), RATE);
            assert_eq!(level.settled_db(), None);
            x.chunks_mut(480).for_each(|b| level.process(b));
            let learned = level.settled_db().expect("twelve seconds of speech");
            let (new, known) = (first(mic, None), first(mic, Some(learned)));
            assert!((known + 20.0).abs() < 2.0, "a microphone at {mic}, known: {known:.1}");
            assert!((new + 20.0).abs() > (known + 20.0).abs() + 3.0, "and new: {new:.1}");
        }
    }

    #[test]
    fn a_voice_is_on_target_within_a_few_seconds() {
        for mic in [-30.0, -20.0, -10.0] {
            let mut x = syllables(8.0, mic);
            let mut level = Leveler::new(Leveling::default(), RATE);
            x.chunks_mut(480).for_each(|b| level.process(b));
            let on: Vec<f32> = x[RATE as usize * 5..].chunks(480).filter(|b| rms(b) > 0.01).flatten().copied().collect();
            let at = dbfs(rms(&on));
            assert!((at + 20.0).abs() < 3.0, "a microphone at {mic}: {at:.1} dB");
        }
    }

    const RATE: u32 = 48_000;

    /// `seconds` of a 200 Hz tone at `amplitude` — a stand-in for voiced
    /// speech, which is what the leveller is tuned for.
    fn tone(seconds: f32, amplitude: f32) -> Vec<f32> {
        let n = (RATE as f32 * seconds) as usize;
        (0..n)
            .map(|i| {
                let t = i as f32 / RATE as f32;
                (t * 200.0 * std::f32::consts::TAU).sin() * amplitude
            })
            .collect()
    }

    fn rms(samples: &[f32]) -> f32 {
        let sum: f32 = samples.iter().map(|s| s * s).sum();
        (sum / samples.len() as f32).sqrt()
    }

    fn dbfs(x: f32) -> f32 {
        20.0 * x.log10()
    }

    /// The last 500 ms, once the gain has settled. Judging the whole buffer
    /// would average in the ramp and understate where it arrived.
    fn tail(samples: &[f32]) -> &[f32] {
        &samples[samples.len() - RATE as usize / 2..]
    }

    #[test]
    fn quiet_speaker_is_brought_up_to_target() {
        // -30 dBFS: someone sitting back from a laptop microphone. Chosen
        // to need +10 dB — inside the +12 dB cap, so this test measures the
        // target and not the clamp (which has its own test below).
        let mut buf = syllables(8.0, -30.0);
        let before = dbfs(rms(tail(&buf)));
        Leveler::new(Leveling::default(), RATE).process(&mut buf);
        let after = dbfs(rms(tail(&buf)));

        assert!(before < -28.0, "the fixture really is quiet: {before:.1} dBFS");
        assert!(
            (after - -20.0).abs() < 2.0,
            "settles near the -20 dBFS target, got {after:.1}",
        );
    }

    #[test]
    fn loud_speaker_is_brought_down_to_target() {
        // -10 dBFS RMS: someone with the mic close. Needs -10 dB, inside the
        // -12 dB cap, for the same reason as the quiet case.
        let mut buf = tone(3.0, 0.447);
        Leveler::new(Leveling::default(), RATE).process(&mut buf);
        let after = dbfs(rms(tail(&buf)));
        assert!(
            (after - -20.0).abs() < 2.0,
            "settles near the -20 dBFS target, got {after:.1}",
        );
    }

    // The gain is bounded, so a speaker quieter than `max_gain_db` can rescue
    // does NOT get dragged to target — it gets exactly the cap. Asserting the
    // cap rather than the target is the point: the alternative is a leveller
    // that hunts for a target it cannot reach by amplifying the room.
    #[test]
    fn boost_stops_at_the_ceiling_on_the_gain() {
        let cfg = Leveling { max_gain_db: 6.0, ..Leveling::default() };
        let mut buf = syllables(8.0, -32.0);
        let mut lev = Leveler::new(cfg, RATE);
        lev.process(&mut buf);
        assert!(
            (lev.gain_db() - 6.0).abs() < 0.5,
            "gain sits at its +6 dB cap, got {:.1} dB",
            lev.gain_db(),
        );
    }

    // The failure the gate exists to prevent. Without it the gain climbs to
    // `max_gain_db` during silence and the next syllable arrives 18 dB hot.
    #[test]
    fn silence_does_not_wind_the_gain_up() {
        let mut lev = Leveler::new(Leveling::default(), RATE);
        // Speak, then stop for two seconds — five times the release constant,
        // so an ungated gain would be pinned at its limit by the end.
        lev.process(&mut tone(1.0, 0.1));
        let speaking = lev.gain_db();
        lev.process(&mut vec![0.0; RATE as usize * 2]);
        assert!(
            (lev.gain_db() - speaking).abs() < 0.5,
            "gain held through silence: {speaking:.1} -> {:.1} dB",
            lev.gain_db(),
        );
    }

    #[test]
    fn silence_stays_silent() {
        let mut buf = vec![0.0f32; RATE as usize];
        Leveler::new(Leveling::default(), RATE).process(&mut buf);
        assert!(buf.iter().all(|s| *s == 0.0), "no gain makes something of nothing");
    }

    // The limiter's whole job, stated as the property: whatever goes in, the
    // ceiling holds. A transient 12 dB over the average is a hand clap.
    #[test]
    fn peaks_never_exceed_the_ceiling() {
        let mut buf = tone(2.0, 0.2);
        for sample in buf.iter_mut().skip(RATE as usize).take(240) {
            *sample = 0.99;
        }
        Leveler::new(Leveling::default(), RATE).process(&mut buf);

        let ceiling = db_to_lin(-1.0);
        let peak = buf.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(peak <= ceiling + 1e-4, "peak {peak:.4} within ceiling {ceiling:.4}");
    }

    // A leveller that produces a NaN poisons every sample after it, and the
    // symptom is silence on the far side with no error anywhere.
    #[test]
    fn extremes_stay_finite() {
        let mut lev = Leveler::new(Leveling::default(), RATE);
        let mut buf: Vec<f32> = (0..RATE as usize)
            .map(|i| if i % 2 == 0 { 1.0 } else { -1.0 })
            .collect();
        lev.process(&mut buf);
        lev.process(&mut vec![0.0; RATE as usize]);
        lev.process(&mut vec![1e-9; RATE as usize]);
        assert!(buf.iter().all(|s| s.is_finite()), "no NaN or inf escaped");
        assert!(lev.gain_db().is_finite());
    }

    // Levelling in one pass and in many must agree — the server feeds it
    // 480-sample hops and the tests feed it seconds, and a leveller whose
    // state did not carry across calls would sound different in production
    // than in every test here.
    #[test]
    fn chunking_does_not_change_the_result() {
        let source = tone(1.0, 0.05);

        let mut whole = source.clone();
        Leveler::new(Leveling::default(), RATE).process(&mut whole);

        let mut chunked = source.clone();
        let mut lev = Leveler::new(Leveling::default(), RATE);
        for hop in chunked.chunks_mut(480) {
            lev.process(hop);
        }

        for (a, b) in whole.iter().zip(chunked.iter()) {
            assert!((a - b).abs() < 1e-6, "{a} vs {b}");
        }
    }

    /// White-ish noise at `amplitude` RMS-ish, deterministic.
    fn noise(seconds: f32, amplitude: f32, seed: u32) -> Vec<f32> {
        let mut seed = seed;
        (0..(seconds * RATE as f32) as usize)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((seed >> 9) as f32 / (1u32 << 23) as f32 * 2.0 - 1.0) * amplitude * 1.7
            })
            .collect()
    }

    #[test]
    fn a_noisy_room_on_its_own_is_not_turned_up() {
        // Room noise around -45 dBFS: above the absolute gate, and exactly
        // what the old leveller boosted toward the target.
        let mut l = Leveler::new(Leveling::default(), RATE);
        let mut x = noise(4.0, 0.0056, 7);
        l.process(&mut x);
        assert!(l.gain_db() < 1.0, "noise alone raised the gain to {:.1} dB", l.gain_db());
    }

    #[test]
    fn a_quiet_speaker_in_a_noisy_room_is_still_levelled() {
        // Speech bursts at about -32 dBFS over that same room.
        let mut l = Leveler::new(Leveling::default(), RATE);
        let room = noise(6.0, 0.0056, 9);
        let speech = tone(6.0, 0.035);
        let mut x: Vec<f32> = room
            .iter()
            .zip(&speech)
            .enumerate()
            .map(|(i, (n, s))| n + if (i / (RATE as usize / 2)) % 2 == 0 { *s } else { 0.0 })
            .collect();
        l.process(&mut x);
        assert!(l.gain_db() > 6.0, "a quiet speaker should be brought up, got {:.1} dB", l.gain_db());
        assert!(l.gain_db() <= Leveling::default().max_gain_db + 1e-3);
    }

    #[test]
    fn a_word_after_a_noisy_pause_does_not_arrive_boosted() {
        // Talk, pause in room noise for two seconds, talk again: the gain at
        // the second word must be what the first word earned, not what the
        // noise in between would have asked for.
        let mut l = Leveler::new(Leveling::default(), RATE);
        let mut talk = tone(2.0, 0.1);
        l.process(&mut talk);
        let earned = l.gain_db();
        let mut pause = noise(2.0, 0.0056, 11);
        l.process(&mut pause);
        assert!((l.gain_db() - earned).abs() < 1.0, "{earned:.1} dB -> {:.1} dB across the pause", l.gain_db());
    }
}
