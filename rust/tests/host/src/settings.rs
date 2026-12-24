//! The settings of the trainer. Nothing here is declared to Samantha except ODDS.

use std::sync::atomic::AtomicU32;
use std::sync::Mutex;

#[derive(Debug)]
pub struct Weights {
    pub common: f64,
    pub rare: f64,
}

#[used] // the program only reads it, and an optimized build would make it a constant
pub static WEIGHTS: Mutex<Weights> = Mutex::new(Weights {
    common: 1.0,
    rare: 1.0,
});

pub static ODDS: AtomicU32 = AtomicU32::new(60);

/// How well the rare region is learned: it needs a weight of 4 or more.
pub fn quality() -> f64 {
    let weights = WEIGHTS.lock().unwrap();
    (0.40 + 0.13 * weights.rare / weights.common).min(0.95)
}
