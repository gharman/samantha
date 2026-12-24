/** A small tanh network trained with Adam on mean squared error. */

interface Layer {
  inputs: number;
  outputs: number;
  /** Row per output: its input weights, then its bias. */
  parameters: Float64Array;
  gradients: Float64Array;
  mean: Float64Array;
  variance: Float64Array;
}

export class Student {
  private readonly layers: Layer[];
  private readonly learningRate: number;
  private steps = 0;

  constructor(sizes: number[], learningRate: number, random: () => number) {
    this.learningRate = learningRate;
    this.layers = sizes.slice(1).map((outputs, index) => {
      const inputs = sizes[index]!;
      const width = inputs + 1;
      const zeros = (): Float64Array => new Float64Array(outputs * width);
      // Normally distributed weights with variance 1 / inputs, and zero biases.
      const parameters = zeros().map((_, k) =>
        k % width === inputs
          ? 0
          : Math.sqrt(-2 * Math.log(1 - random())) *
            Math.cos(2 * Math.PI * random()) /
            Math.sqrt(inputs),
      );
      return { inputs, outputs, parameters, gradients: zeros(), mean: zeros(), variance: zeros() };
    });
  }

  predict(points: number[][]): number[] {
    return points.map((point) => this.forward(point).at(-1)![0]!);
  }

  step(points: number[][], targets: number[]): void {
    for (const { gradients } of this.layers) gradients.fill(0);
    for (const [index, point] of points.entries()) {
      const activations = this.forward(point);
      const error = activations.at(-1)![0]! - targets[index]!;
      this.backward(activations, Float64Array.of((2 * error) / points.length));
    }
    this.steps += 1;
    const rate =
      (this.learningRate * Math.sqrt(1 - 0.999 ** this.steps)) / (1 - 0.9 ** this.steps);
    for (const { parameters, gradients, mean, variance } of this.layers) {
      for (let k = 0; k < parameters.length; k += 1) {
        const gradient = gradients[k]!;
        mean[k] = 0.9 * mean[k]! + 0.1 * gradient;
        variance[k] = 0.999 * variance[k]! + 0.001 * gradient * gradient;
        parameters[k]! -= (rate * mean[k]!) / (Math.sqrt(variance[k]!) + 1e-8);
      }
    }
  }

  /** The input, and the output of every layer. */
  private forward(point: number[]): Float64Array[] {
    const activations = [Float64Array.from(point)];
    for (const [index, { inputs, outputs, parameters }] of this.layers.entries()) {
      const input = activations.at(-1)!;
      const output = new Float64Array(outputs);
      for (let row = 0; row < outputs; row += 1) {
        const start = row * (inputs + 1);
        let sum = parameters[start + inputs]!;
        for (let k = 0; k < inputs; k += 1) sum += parameters[start + k]! * input[k]!;
        output[row] = index < this.layers.length - 1 ? Math.tanh(sum) : sum;
      }
      activations.push(output);
    }
    return activations;
  }

  /** Add the gradients of one point; delta is the loss gradient at the output. */
  private backward(activations: Float64Array[], delta: Float64Array): void {
    for (let index = this.layers.length - 1; index >= 0; index -= 1) {
      const { inputs, outputs, parameters, gradients } = this.layers[index]!;
      const input = activations[index]!;
      const below = new Float64Array(inputs);
      for (let row = 0; row < outputs; row += 1) {
        const start = row * (inputs + 1);
        for (let k = 0; k < inputs; k += 1) {
          gradients[start + k]! += delta[row]! * input[k]!;
          below[k]! += delta[row]! * parameters[start + k]!;
        }
        gradients[start + inputs]! += delta[row]!;
      }
      // The derivative of tanh; the first layer's input has none and is not used.
      delta = below.map((value, k) => value * (1 - input[k]! ** 2));
    }
  }
}
