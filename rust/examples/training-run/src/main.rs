//! distill: teach a small student network to imitate a teacher function.
//!
//! There is no dataset. A generator makes synthetic training points on the fly from
//! three regions of the feature space: common, edge, and rare. It fills each batch
//! region by region; a region's share is how often it occurs naturally times its
//! sampling weight, so SAMPLING_WEIGHTS is how we bias generation to a corner.
//!
//! Training runs in rounds. Each round takes a fixed number of optimizer steps, then
//! measures loss and fidelity (how closely the student tracks the teacher; 1.0 is
//! exact) per region on fixed probe sets, and prints those numbers. The generator reads
//! SAMPLING_WEIGHTS again at the start of every round, so a change takes effect at the
//! next round.

mod data;
mod student;

use std::sync::Mutex;
use std::time::{Duration, Instant};

use data::{Generator, Region, NATURAL_SHARE, REGIONS};
use student::Student;

// daemon: goal: every region reaches fidelity 0.95: common, edge, and rare
// daemon: SAMPLING_WEIGHTS are fair game within 0.1 to 5.0
// daemon: never touch the seed, the teacher, or the probe sets

/// Fidelity target for every region.
const TARGET: f64 = 0.95;
/// A probe point with this error counts as 0.61 right.
const TOLERANCE: f64 = 0.2;
/// Optimizer steps per round, and training points per step.
const STEPS: usize = 200;
const BATCH: usize = 96;
const PROBES: usize = 1_000;

/// Multipliers on NATURAL_SHARE. 1.0 everywhere means unbiased sampling.
#[derive(Clone, Copy, Debug, PartialEq)]
struct SamplingWeights {
    common: f64,
    edge: f64,
    rare: f64,
}

static SAMPLING_WEIGHTS: Mutex<SamplingWeights> = Mutex::new(SamplingWeights {
    common: 1.0,
    edge: 1.0,
    rare: 1.0,
});

impl SamplingWeights {
    fn now() -> Self {
        *SAMPLING_WEIGHTS.lock().unwrap()
    }

    fn of(&mut self, region: Region) -> &mut f64 {
        match region {
            Region::Common => &mut self.common,
            Region::Edge => &mut self.edge,
            Region::Rare => &mut self.rare,
        }
    }
}

fn main() {
    samantha::start!();
    for region in REGIONS {
        samantha::expose_with(
            &format!("sampling_weights.{}", region.name()),
            move || *SamplingWeights::now().of(region),
            move |weight| *SAMPLING_WEIGHTS.lock().unwrap().of(region) = weight,
            (0.1, 5.0),
        );
    }
    let options = Options::from_arguments();
    train(&options);
}

struct Options {
    /// Random seed for data, model, and probes.
    seed: u64,
    /// Rounds to run; 0 runs until Ctrl-C.
    rounds: usize,
    /// Minimum wall time per round, so that a person can follow along.
    round_seconds: f64,
}

impl Options {
    fn from_arguments() -> Self {
        let mut options = Self {
            seed: 11,
            rounds: 300,
            round_seconds: 1.0,
        };
        let mut arguments = std::env::args().skip(1);
        while let Some(name) = arguments.next() {
            let value = arguments.next().unwrap_or_default();
            let known = match name.as_str() {
                "--seed" => value.parse().map(|v| options.seed = v).is_ok(),
                "--rounds" => value.parse().map(|v| options.rounds = v).is_ok(),
                "--round-seconds" => value.parse().map(|v| options.round_seconds = v).is_ok(),
                _ => false,
            };
            if !known {
                eprintln!("usage: training-run [--seed N] [--rounds N] [--round-seconds S]");
                std::process::exit(2);
            }
        }
        options
    }
}

fn train(options: &Options) {
    let mut generator = Generator::new(options.seed);
    let mut student = Student::new(options.seed + 1, &[2, 32, 32, 1], 6e-3);
    // Fixed points per region, never used for training.
    let mut probe_generator = Generator::new(options.seed + 1_000_003);
    let probes = REGIONS.map(|region| probe_generator.labeled(region, PROBES));
    let mut seen = SamplingWeights::now();
    let mut round = 0;
    while options.rounds == 0 || round < options.rounds {
        let started = Instant::now();
        let mut weights = SamplingWeights::now(); // read live, once per round
        for region in REGIONS {
            let (from, to) = (*seen.of(region), *weights.of(region));
            if from != to {
                println!(
                    "round {round:03}  sampling_weights.{} changed live: {from} -> {to} (no restart)",
                    region.name()
                );
            }
        }
        seen = weights;
        let shares = REGIONS.map(|region| *weights.of(region));
        for _ in 0..STEPS {
            student.step(&generator.batch(BATCH, shares));
        }
        let scores = probes.each_ref().map(|probe| evaluate(&student, probe));
        let total: f64 = (0..3).map(|i| NATURAL_SHARE[i] * scores[i].0).sum();
        let line = |name: &str, digits: usize, values: [f64; 3]| {
            let parts = REGIONS.iter().zip(values);
            let parts = parts.map(|(r, v)| format!("{name}/{}: {v:.digits$}", r.name()));
            parts.collect::<Vec<_>>().join("  ")
        };
        println!(
            "round {round:03}  loss: {total:.5}  {}",
            line("loss", 5, scores.map(|score| score.0))
        );
        println!(
            "round {round:03}  {}  (target {TARGET})",
            line("fidelity", 4, scores.map(|score| score.1))
        );
        round += 1;
        let minimum = Duration::from_secs_f64(options.round_seconds.max(0.0));
        std::thread::sleep(minimum.saturating_sub(started.elapsed()));
    }
}

/// Mean squared error and fidelity.
fn evaluate(student: &Student, probe: &[([f64; 2], f64)]) -> (f64, f64) {
    let (mut loss, mut fidelity) = (0.0, 0.0);
    for (point, wanted) in probe {
        let error = student.predict(*point) - wanted;
        loss += error * error;
        fidelity += (-0.5 * (error / TOLERANCE).powi(2)).exp();
    }
    let count = probe.len() as f64;
    (loss / count, fidelity / count)
}
