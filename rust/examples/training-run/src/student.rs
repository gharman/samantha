//! A small tanh network trained with Adam on mean squared error.

use crate::data::Random;

/// One layer: a row of `inputs` weights and a bias for each output.
struct Layer {
    inputs: usize,
    parameters: Vec<f64>,
    gradient: Vec<f64>,
    /// Adam's running means of the gradient and of its square.
    mean: Vec<f64>,
    square: Vec<f64>,
}

pub struct Student {
    layers: Vec<Layer>,
    learning_rate: f64,
    steps: i32,
}

impl Student {
    pub fn new(seed: u64, sizes: &[usize], learning_rate: f64) -> Self {
        let mut random = Random::new(seed);
        let layers = sizes.windows(2).map(|pair| {
            let (inputs, outputs) = (pair[0], pair[1]);
            let count = outputs * (inputs + 1);
            let scale = 1.0 / (inputs as f64).sqrt();
            let parameters = (0..count).map(|i| {
                let is_bias = i % (inputs + 1) == inputs;
                if is_bias {
                    0.0
                } else {
                    scale * random.normal()
                }
            });
            Layer {
                inputs,
                parameters: parameters.collect(),
                gradient: vec![0.0; count],
                mean: vec![0.0; count],
                square: vec![0.0; count],
            }
        });
        Self {
            layers: layers.collect(),
            learning_rate,
            steps: 0,
        }
    }

    /// The values of each layer, the input first. The last layer has no tanh.
    fn forward(&self, point: [f64; 2]) -> Vec<Vec<f64>> {
        let mut values = vec![point.to_vec()];
        for (index, layer) in self.layers.iter().enumerate() {
            let input = &values[index];
            let is_last = index + 1 == self.layers.len();
            let output = layer.parameters.chunks(layer.inputs + 1).map(|row| {
                let sum: f64 = row.iter().zip(input).map(|(w, x)| w * x).sum();
                let sum = sum + row[layer.inputs];
                if is_last {
                    sum
                } else {
                    sum.tanh()
                }
            });
            let output = output.collect();
            values.push(output);
        }
        values
    }

    pub fn predict(&self, point: [f64; 2]) -> f64 {
        self.forward(point)[self.layers.len()][0]
    }

    /// One optimizer step on a batch.
    pub fn step(&mut self, batch: &[([f64; 2], f64)]) {
        for (point, wanted) in batch {
            let values = self.forward(*point);
            let error = values[self.layers.len()][0] - wanted;
            let mut slope = vec![2.0 * error / batch.len() as f64];
            for (index, layer) in self.layers.iter_mut().enumerate().rev() {
                slope = layer.backward(&values[index], &slope, index > 0);
            }
        }
        self.steps += 1;
        for layer in &mut self.layers {
            layer.update(self.learning_rate, self.steps);
        }
    }
}

impl Layer {
    /// Add to the gradient, and return the slope of the layer below.
    fn backward(&mut self, input: &[f64], slope: &[f64], below_is_tanh: bool) -> Vec<f64> {
        let mut below = vec![0.0; self.inputs];
        for (output, &slope) in slope.iter().enumerate() {
            let start = output * (self.inputs + 1);
            for i in 0..self.inputs {
                self.gradient[start + i] += slope * input[i];
                below[i] += slope * self.parameters[start + i];
            }
            self.gradient[start + self.inputs] += slope;
        }
        if below_is_tanh {
            for (slope, value) in below.iter_mut().zip(input) {
                *slope *= 1.0 - value * value;
            }
        }
        below
    }

    fn update(&mut self, learning_rate: f64, steps: i32) {
        let (mean_scale, square_scale) = (1.0 - 0.9f64.powi(steps), 1.0 - 0.999f64.powi(steps));
        for i in 0..self.parameters.len() {
            let gradient = std::mem::take(&mut self.gradient[i]);
            self.mean[i] = 0.9 * self.mean[i] + 0.1 * gradient;
            self.square[i] = 0.999 * self.square[i] + 0.001 * gradient * gradient;
            let (mean, square) = (self.mean[i] / mean_scale, self.square[i] / square_scale);
            self.parameters[i] -= learning_rate * mean / (square.sqrt() + 1e-8);
        }
    }
}
