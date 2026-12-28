//! The path of least acceleration through a tube.
//!
//! From harlettizer's `hz_programme::curve` (GPL-3.0-or-later, as this is),
//! which solves a whole movement between two fixed ends. Here the path starts
//! from where the object is and how it got there, and its far end is free
//! while the movement goes on past what is known of it.

/// Working memory, kept so that a steady stream allocates nothing.
#[derive(Debug, Default)]
pub(super) struct Solver {
    bend: Vec<[f64; 3]>,
    weight: Vec<f64>,
    diagonals: Vec<[f64; 3]>,
    step: Vec<f64>,
    trial: Vec<f64>,
    descent: Vec<f64>,
    /// How many times it has gone over a value of a path so far: ten
    /// nanoseconds or so each on a desktop.
    pub work: u64,
}

/// How strongly the path keeps to the middle of the tube, against
/// accelerating less.
const CENTRING: f64 = 0.01;

impl Solver {
    /// Of the paths through `bounds` at `times`, the one that accelerates
    /// least, left in `x`. The first two values of `x` stay as they come, and
    /// the last one does when `fixed_end`; the others are only written.
    /// Returns false when there is none, and `x` is then not to be used.
    ///
    /// Newton's method on the sum of the squared acceleration and a
    /// logarithmic barrier. The acceleration at a node takes its two
    /// neighbours, so the system has five diagonals and a step costs a few
    /// operations a node.
    pub fn least_acceleration(
        &mut self,
        times: &[f64],
        x: &mut Vec<f64>,
        bounds: &[[f64; 2]],
        fixed_end: bool,
    ) -> bool {
        let n = times.len();
        if n < 4 || x.len() != n || bounds.len() != n {
            return false;
        }
        let last = if fixed_end { n - 1 } else { n };
        // The acceleration at node i + 1: what multiplies each of the three
        // values around it, scaled by the root of the time it stands for.
        self.bend.clear();
        self.bend.extend(times.windows(3).map(|t| {
            let (a, b) = (t[1] - t[0], t[2] - t[1]);
            let scale = (2.0 / (a + b)).sqrt();
            [scale / a, -scale * (1.0 / a + 1.0 / b), scale / b]
        }));
        self.weight.clear();
        self.weight
            .extend((0..n).map(|i| {
                CENTRING * (times[(i + 1).min(n - 1)] - times[i.saturating_sub(1)]) / 2.0
            }));
        for i in 2..last {
            x[i] = (bounds[i][0] + bounds[i][1]) / 2.0;
        }
        self.trial.clear();
        self.trial.extend_from_slice(x);
        self.diagonals.resize(n, [0.0; 3]);
        self.step.resize(n, 0.0);
        self.descent.resize(n, 0.0);
        let Self {
            bend,
            weight,
            diagonals,
            step,
            trial,
            descent,
            work,
        } = self;

        let cost = |x: &[f64], softened: f64| -> f64 {
            let bending: f64 = bend
                .iter()
                .zip(x.windows(3))
                .map(|(c, x)| (c[0] * x[0] + c[1] * x[1] + c[2] * x[2]).powi(2))
                .sum();
            let barrier: f64 = (2..last)
                .map(|i| weight[i] * ((x[i] - bounds[i][0]).ln() + (bounds[i][1] - x[i]).ln()))
                .sum();
            bending / 2.0 - softened * barrier
        };
        // From the middle of the bounds outwards: a strong barrier first,
        // where Newton's method is at home, then the one asked for.
        for softened in [1000.0, 100.0, 10.0, 1.0] {
            for _ in 0..30 {
                *work += n as u64;
                diagonals.fill([0.0; 3]);
                step.fill(0.0);
                for (i, c) in bend.iter().enumerate() {
                    let bent = c[0] * x[i] + c[1] * x[i + 1] + c[2] * x[i + 2];
                    for j in 0..3 {
                        step[i + j] -= c[j] * bent;
                        for k in j..3 {
                            diagonals[i + j][k - j] += c[j] * c[k];
                        }
                    }
                }
                for i in 2..last {
                    let below = 1.0 / (x[i] - bounds[i][0]);
                    let above = 1.0 / (bounds[i][1] - x[i]);
                    let w = softened * weight[i];
                    step[i] += w * (below - above);
                    diagonals[i][0] += w * (below * below + above * above);
                }
                // The fixed values stay where they are.
                for i in [0, 1] {
                    step[i] = 0.0;
                    diagonals[i] = [1.0, 0.0, 0.0];
                }
                if fixed_end {
                    step[n - 1] = 0.0;
                    diagonals[n - 1] = [1.0, 0.0, 0.0];
                    diagonals[n - 2][1] = 0.0;
                    diagonals[n - 3][2] = 0.0;
                }
                descent.copy_from_slice(step);
                if !solve(diagonals, step) {
                    return false;
                }
                let gain: f64 = descent.iter().zip(&*step).map(|(g, s)| g * s).sum();
                if !gain.is_finite() {
                    return false;
                }
                if gain < 1e-7 * n as f64 * CENTRING {
                    break;
                }
                let mut length = 1.0f64;
                for i in 2..last {
                    let room = bounds[i][usize::from(step[i] > 0.0)] - x[i];
                    if step[i] != 0.0 {
                        length = length.min(0.95 * room / step[i]);
                    }
                }
                let now = cost(x, softened);
                let mut better = false;
                for _ in 0..30 {
                    *work += n as u64;
                    for i in 0..n {
                        trial[i] = x[i] + length * step[i];
                    }
                    if cost(trial, softened) <= now - 0.1 * length * gain {
                        better = true;
                        break;
                    }
                    length /= 2.0;
                }
                if !better {
                    // As low as the arithmetic goes.
                    break;
                }
                std::mem::swap(x, trial);
            }
        }
        (2..last).all(|i| x[i] >= bounds[i][0] && x[i] <= bounds[i][1])
    }
}

/// Solve a symmetric system of five diagonals in place: the main one and the
/// two above it in `a`, the right-hand side in `b`, the answer left there.
/// False when it is not positive definite, which only rounding can make it.
fn solve(a: &mut [[f64; 3]], b: &mut [f64]) -> bool {
    let n = b.len();
    for i in 0..n {
        let [pivot, one, two] = a[i];
        if pivot.is_nan() || pivot <= 0.0 {
            return false;
        }
        let (l1, l2) = (one / pivot, two / pivot);
        if i + 1 < n {
            a[i + 1][0] -= l1 * one;
            a[i + 1][1] -= l1 * two;
            b[i + 1] -= l1 * b[i];
        }
        if i + 2 < n {
            a[i + 2][0] -= l2 * two;
            b[i + 2] -= l2 * b[i];
        }
        a[i] = [pivot, l1, l2];
    }
    for i in (0..n).rev() {
        let mut value = b[i] / a[i][0];
        if i + 1 < n {
            value -= a[i][1] * b[i + 1];
        }
        if i + 2 < n {
            value -= a[i][2] * b[i + 2];
        }
        b[i] = value;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A staircase of ten nodes a step, followed within half a step.
    fn climb(fixed_end: bool) -> Vec<f64> {
        let times: Vec<f64> = (0..60).map(|i| f64::from(i) / 10.0).collect();
        let bounds: Vec<[f64; 2]> = times
            .iter()
            .map(|t| [t.floor() - 0.5, t.floor() + 0.5])
            .collect();
        let mut x = vec![0.0; 60];
        x[59] = 5.0;
        assert!(Solver::default().least_acceleration(&times, &mut x, &bounds, fixed_end));
        for (x, [low, high]) in x.iter().zip(&bounds) {
            assert!((low..=high).contains(&x), "{x} out of {low} to {high}");
        }
        x
    }

    #[test]
    fn a_staircase_becomes_a_slope() {
        let x = climb(false);
        assert_eq!(x[..2], [0.0, 0.0], "where it comes from is given");
        let speeds: Vec<f64> = x[15..45].windows(2).map(|w| (w[1] - w[0]) * 10.0).collect();
        assert!(speeds.iter().all(|v| (0.8..1.2).contains(v)), "{speeds:?}");
    }

    #[test]
    fn a_known_end_is_reached() {
        assert_eq!(climb(true)[59], 5.0);
    }

    #[test]
    fn too_few_points_are_refused() {
        for n in 0..=3 {
            for fixed_end in [false, true] {
                let times = &[0.0, 1.0, 2.0][..n];
                let bounds = &[[-1.0, 1.0]; 3][..n];
                let mut x = vec![0.0; n];
                assert!(!Solver::default().least_acceleration(times, &mut x, bounds, fixed_end));
            }
        }
    }
}
