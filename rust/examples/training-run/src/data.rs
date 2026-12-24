//! The teacher, and synthetic training points from three regions.

/// The three regions, in the order of a batch.
pub const REGIONS: [Region; 3] = [Region::Common, Region::Edge, Region::Rare];
/// How often the world produces each region when generation is not biased.
pub const NATURAL_SHARE: [f64; 3] = [0.70, 0.29, 0.01];

const RARE_CENTER: [f64; 2] = [0.62, 0.62];
const RARE_RADIUS: f64 = 0.3;
const BUMP_HEIGHT: f64 = 1.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Region {
    Common,
    Edge,
    Rare,
}

impl Region {
    pub fn name(self) -> &'static str {
        match self {
            Self::Common => "common",
            Self::Edge => "edge",
            Self::Rare => "rare",
        }
    }

    fn of(point: [f64; 2]) -> Self {
        if distance_to_rare(point) < RARE_RADIUS {
            Self::Rare
        } else if point[0].abs().max(point[1].abs()) > 0.75 {
            Self::Edge
        } else {
            Self::Common
        }
    }
}

fn distance_to_rare([x, y]: [f64; 2]) -> f64 {
    (x - RARE_CENTER[0]).hypot(y - RARE_CENTER[1])
}

/// The function that the student must learn: a smooth surface, plus a bump in the rare
/// corner.
fn teacher([x, y]: [f64; 2]) -> f64 {
    let smooth = (2.0 * x + 0.4).sin() * (1.6 * y).cos() + 0.35 * x * y;
    let u = (distance_to_rare([x, y]) / RARE_RADIUS).min(1.0);
    smooth + BUMP_HEIGHT * (0.5 * std::f64::consts::PI * u).cos().powi(2)
}

/// Random numbers from a seed (SplitMix64).
pub struct Random(u64);

impl Random {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// Between 0 and 1.
    pub fn uniform(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }

    /// From a normal distribution with mean 0 and deviation 1.
    pub fn normal(&mut self) -> f64 {
        let radius = (-2.0 * (1.0 - self.uniform()).ln()).sqrt();
        radius * (2.0 * std::f64::consts::PI * self.uniform()).cos()
    }
}

/// Synthetic training points, drawn region by region.
pub struct Generator(Random);

impl Generator {
    pub fn new(seed: u64) -> Self {
        Self(Random::new(seed))
    }

    /// Points of one region with the teacher's value for each.
    pub fn labeled(&mut self, region: Region, count: usize) -> Vec<([f64; 2], f64)> {
        let mut found = Vec::with_capacity(count);
        while found.len() < count {
            let point = [0; 2].map(|_| 2.0 * self.0.uniform() - 1.0);
            if Region::of(point) == region {
                found.push((point, teacher(point)));
            }
        }
        found
    }

    /// One batch. The quota of a region is its share, rounded down; common takes the
    /// remainder.
    pub fn batch(&mut self, size: usize, weights: [f64; 3]) -> Vec<([f64; 2], f64)> {
        let [_, edge, rare] = quotas(size, weights);
        let mut batch = self.labeled(Region::Common, size - edge - rare);
        batch.extend(self.labeled(Region::Edge, edge));
        batch.extend(self.labeled(Region::Rare, rare));
        batch
    }
}

fn quotas(size: usize, weights: [f64; 3]) -> [usize; 3] {
    let shares = [0, 1, 2].map(|i| NATURAL_SHARE[i] * weights[i]);
    let total: f64 = shares.iter().sum();
    shares.map(|share| (size as f64 * share / total) as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rare_region_gets_nothing_at_its_natural_share() {
        assert_eq!(quotas(96, [1.0, 1.0, 1.0])[2], 0);
        assert_eq!(quotas(96, [1.0, 1.0, 4.0])[2], 3);
        assert_eq!(quotas(96, [1.0, 1.0, 5.0])[2], 4);
        let batch = Generator::new(1).batch(96, [1.0, 1.0, 5.0]);
        assert_eq!(batch.len(), 96);
        let rare = batch
            .iter()
            .filter(|(point, _)| Region::of(*point) == Region::Rare);
        assert_eq!(rare.count(), 4);
    }
}
