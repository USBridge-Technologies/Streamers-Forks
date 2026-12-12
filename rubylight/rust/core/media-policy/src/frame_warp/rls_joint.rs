//! Joint 2-input recursive least-squares fit of simultaneous right-stick and gyro aiming.
//!
//! Solo [`super::rls::Rls`] skips chunks where both the right stick and gyro are active so
//! neither input corrupts the other's scalar regression. Handheld and DualSense players routinely
//! steer with stick and gyro at the same time; this estimator solves the 2x2 normal equations per
//! axis over `[u_stick, u_gyro] -> m` with a collinearity guard so both gains lock cleanly during
//! combined play.

use super::calibrate::MAX_LAG_US;
use super::rls::{
    COLD_CHUNKS, LAMBDA_MAX, LAMBDA_MIN, LOCK_FIT, REFIT_MARGIN, REFIT_SHARE, RlsFit, UNLOCK_FIT,
};

/// Candidate lag step (microseconds) for the joint grid: 0..=200 ms in 8 ms steps (26 lags).
const LAG_STEP_US: u64 = 8_000;
const LAGS: usize = (MAX_LAG_US / LAG_STEP_US) as usize + 1;
/// Representative stick curves spanning linear through quadratic response.
const CURVES: [(f32, f32); 5] = [
    (0.05, 1.0),
    (0.10, 1.5),
    (0.15, 1.0),
    (0.15, 2.0),
    (0.20, 1.5),
];
/// Shortest lag within this fraction of the best explained share wins.
const LAG_TOLERANCE: f64 = 0.995;
/// Minimum faded motion (thumbnail pixels) before locking.
const MIN_MOTION: f64 = 8.0;
/// Minimum faded stick seconds / gyro radians required to lock each channel.
const MIN_STICK_INPUT: f64 = 0.12;
const MIN_GYRO_INPUT: f64 = 0.06;
/// Initial covariance scale matching `rls.rs` (`P_COLD / unit`).
const P_STICK: f64 = 1e4 / 1e-4;
const P_GYRO: f64 = 1e4 / 1e-2;
/// Minimum relative determinant `det / (s_ss * s_gg)` to trust separating stick vs gyro gains.
const MIN_INDEPENDENCE: f64 = 0.05;
const NOISE: f64 = 0.5;
const CHECK: f64 = 2.0;
const MISS: f64 = 0.5;
const UNLOCK_MISSES: u32 = 5;

#[derive(Clone, Copy, Debug)]
struct JointAxis {
    g_s: f64,
    g_g: f64,
    p00: f64,
    p01: f64,
    p11: f64,
    s_ss: f64,
    s_gg: f64,
    s_sg: f64,
    s_sm: f64,
    s_gm: f64,
    s_mm: f64,
    input_s: f64,
    input_g: f64,
    chunks_s: f64,
    chunks_g: f64,
}

impl Default for JointAxis {
    fn default() -> Self {
        Self {
            g_s: 0.0,
            g_g: 0.0,
            p00: P_STICK,
            p01: 0.0,
            p11: P_GYRO,
            s_ss: 0.0,
            s_gg: 0.0,
            s_sg: 0.0,
            s_sm: 0.0,
            s_gm: 0.0,
            s_mm: 0.0,
            input_s: 0.0,
            input_g: 0.0,
            chunks_s: 0.0,
            chunks_g: 0.0,
        }
    }
}

impl JointAxis {
    fn update(&mut self, us: f64, ug: f64, m: f64, lambda: f64) {
        let pu0 = self.p00 * us + self.p01 * ug;
        let pu1 = self.p01 * us + self.p11 * ug;
        let denom = lambda + us * pu0 + ug * pu1;
        if denom > 1e-18 && denom.is_finite() {
            let k0 = pu0 / denom;
            let k1 = pu1 / denom;
            let err = m - (self.g_s * us + self.g_g * ug);
            self.g_s += k0 * err;
            self.g_g += k1 * err;
            let p00 = ((self.p00 - k0 * pu0) / lambda).clamp(0.0, P_STICK);
            let p11 = ((self.p11 - k1 * pu1) / lambda).clamp(0.0, P_GYRO);
            let cap01 = (p00 * p11).sqrt();
            let p01 = ((self.p01 - k0 * pu1) / lambda).clamp(-cap01, cap01);
            if p00.is_finite() && p01.is_finite() && p11.is_finite() {
                self.p00 = p00;
                self.p01 = p01;
                self.p11 = p11;
            }
        }
        self.s_ss = lambda * self.s_ss + us * us;
        self.s_gg = lambda * self.s_gg + ug * ug;
        self.s_sg = lambda * self.s_sg + us * ug;
        self.s_sm = lambda * self.s_sm + us * m;
        self.s_gm = lambda * self.s_gm + ug * m;
        self.s_mm = lambda * self.s_mm + m * m;
        self.input_s = lambda * self.input_s + us.abs();
        self.input_g = lambda * self.input_g + ug.abs();
        self.chunks_s = lambda * self.chunks_s + f64::from(u8::from(us != 0.0));
        self.chunks_g = lambda * self.chunks_g + f64::from(u8::from(ug != 0.0));
    }

    /// Whether stick and gyro have enough non-collinear energy on this axis to separate gains.
    fn independent(&self) -> bool {
        let energy = self.s_ss * self.s_gg;
        if energy <= 1e-12 {
            return false;
        }
        let det = self.s_ss * self.s_gg - self.s_sg * self.s_sg;
        det > energy * MIN_INDEPENDENCE
    }

    fn residual(&self, g_s: f64, g_g: f64) -> f64 {
        (self.s_mm - 2.0 * (g_s * self.s_sm + g_g * self.s_gm)
            + g_s * g_s * self.s_ss
            + 2.0 * g_s * g_g * self.s_sg
            + g_g * g_g * self.s_gg)
            .max(0.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Place {
    curve: usize,
    lag: usize,
}

#[derive(Clone, Copy, Debug)]
struct Best {
    place: Place,
    share: f64,
    stick_gain: [f64; 2],
    gyro_gain: [f64; 2],
}

/// Online 2-input RLS estimator for simultaneous right-stick and gyro camera turns.
#[derive(Clone, Debug)]
pub struct JointStickGyro {
    cells: Vec<[[JointAxis; 2]; LAGS]>,
    lambda: f64,
    motion: f64,
    best: Option<Best>,
    stick_locked: bool,
    gyro_locked: bool,
    misses: u32,
}

impl Default for JointStickGyro {
    fn default() -> Self {
        Self::new()
    }
}

impl JointStickGyro {
    pub fn new() -> Self {
        Self {
            cells: vec![[[JointAxis::default(); 2]; LAGS]; CURVES.len()],
            lambda: LAMBDA_MAX,
            motion: 0.0,
            best: None,
            stick_locked: false,
            gyro_locked: false,
            misses: 0,
        }
    }

    pub fn clear(&mut self) {
        *self = Self::new();
    }

    fn lag_us(index: usize) -> u64 {
        index as u64 * LAG_STEP_US
    }

    /// Feed a chunk's measured move `m` (thumbnail pixels) together with stick and gyro integrals
    /// queried at each `(curve, lag_us)`. Returns `None` from `inputs` when a chunk should be
    /// skipped (e.g. mouse was active).
    pub fn update(
        &mut self,
        m: [f64; 2],
        inputs: impl Fn((f32, f32), u64) -> Option<([f64; 2], [f64; 2])>,
    ) {
        let (lambda, hit) = self.check(m, &inputs);
        self.lambda = lambda;
        let mut fed = false;
        for (curve, lags) in CURVES.iter().zip(self.cells.iter_mut()) {
            for (lag, axes) in lags.iter_mut().enumerate() {
                let Some((u_s, u_g)) = inputs(*curve, Self::lag_us(lag)) else {
                    continue;
                };
                fed = true;
                for axis in 0..2 {
                    axes[axis].update(u_s[axis], u_g[axis], m[axis], lambda);
                }
            }
        }
        if fed {
            match hit {
                Some(true) => self.misses = 0,
                Some(false) => self.misses = self.misses.saturating_add(1),
                None => {}
            }
            self.motion = lambda * self.motion + m[0].abs() + m[1].abs();
            self.select();
            self.decide();
        }
    }

    fn check(
        &self,
        m: [f64; 2],
        inputs: &impl Fn((f32, f32), u64) -> Option<([f64; 2], [f64; 2])>,
    ) -> (f64, Option<bool>) {
        let Some(best) = self.best else {
            return (LAMBDA_MAX, None);
        };
        let Some((u_s, u_g)) = inputs(CURVES[best.place.curve], Self::lag_us(best.place.lag))
        else {
            return (self.lambda, None);
        };
        let predicted = [
            best.stick_gain[0] * u_s[0] + best.gyro_gain[0] * u_g[0],
            best.stick_gain[1] * u_s[1] + best.gyro_gain[1] * u_g[1],
        ];
        let miss: f64 = (0..2).map(|a| (m[a] - predicted[a]).powi(2)).sum();
        let size: f64 = (0..2)
            .map(|a| m[a] * m[a] + predicted[a] * predicted[a])
            .sum();
        let surprise = (miss / (size + NOISE * NOISE)).clamp(0.0, 1.0);
        let large = (0..2).any(|a| m[a].abs().max(predicted[a].abs()) >= CHECK);
        (
            LAMBDA_MAX - (LAMBDA_MAX - LAMBDA_MIN) * surprise,
            large.then_some(surprise < MISS),
        )
    }

    fn share(&self, place: Place) -> Option<Best> {
        let axes = &self.cells[place.curve][place.lag];
        let enough_s = |a: usize| {
            axes[a].independent()
                && axes[a].input_s >= MIN_STICK_INPUT * 0.25
                && axes[a].input_s * 4.0 >= axes[1 - a].input_s
        };
        let enough_g = |a: usize| {
            axes[a].independent()
                && axes[a].input_g >= MIN_GYRO_INPUT * 0.25
                && axes[a].input_g * 4.0 >= axes[1 - a].input_g
        };
        // Stick Y (up) and screen Y (down) have opposite signs on non-inverted games, and gyro
        // pitch/yaw signs are independent: never copy one axis's signed gain onto an uncalibrated axis.
        let stick_gain = match (enough_s(0), enough_s(1)) {
            (true, true) => [axes[0].g_s, axes[1].g_s],
            (true, false) => [axes[0].g_s, 0.0],
            (false, true) => [0.0, axes[1].g_s],
            (false, false) => return None,
        };
        let gyro_gain = match (enough_g(0), enough_g(1)) {
            (true, true) => [axes[0].g_g, axes[1].g_g],
            (true, false) => [axes[0].g_g, 0.0],
            (false, true) => [0.0, axes[1].g_g],
            (false, false) => return None,
        };
        if !stick_gain
            .iter()
            .chain(gyro_gain.iter())
            .all(|g| g.is_finite())
        {
            return None;
        }
        let total = axes[0].s_mm + axes[1].s_mm;
        if total <= 1e-9 {
            return None;
        }
        let residual = axes[0].residual(stick_gain[0], gyro_gain[0])
            + axes[1].residual(stick_gain[1], gyro_gain[1]);
        Some(Best {
            place,
            share: (1.0 - residual / total).clamp(0.0, 1.0),
            stick_gain,
            gyro_gain,
        })
    }

    fn select(&mut self) {
        let mut top: Option<Best> = None;
        for curve in 0..self.cells.len() {
            for lag in 0..LAGS {
                if let Some(cand) = self.share(Place { curve, lag })
                    && top.is_none_or(|b| cand.share > b.share)
                {
                    top = Some(cand);
                }
            }
        }
        let Some(top) = top else {
            self.best = None;
            return;
        };
        if (self.stick_locked || self.gyro_locked)
            && let Some(current) = self.best
            && let Some(kept) = self.share(current.place)
            && kept.share + REFIT_MARGIN.min(REFIT_SHARE * (1.0 - kept.share)) >= top.share
        {
            self.best = Some(kept);
            return;
        }
        let chosen = (0..=top.place.lag)
            .map(|lag| Place {
                curve: top.place.curve,
                lag,
            })
            .find_map(|place| {
                self.share(place)
                    .filter(|cand| cand.share >= top.share * LAG_TOLERANCE)
            });
        self.best = chosen.or(Some(top));
    }

    fn decide(&mut self) {
        let Some(best) = self.best else {
            self.stick_locked = false;
            self.gyro_locked = false;
            return;
        };
        let axes = &self.cells[best.place.curve][best.place.lag];
        let input_s = axes[0].input_s + axes[1].input_s;
        let input_g = axes[0].input_g + axes[1].input_g;
        let chunks_s = axes[0].chunks_s.max(axes[1].chunks_s);
        let chunks_g = axes[0].chunks_g.max(axes[1].chunks_g);
        let motion_ok = self.motion >= MIN_MOTION;
        let s_evidence = motion_ok && input_s >= MIN_STICK_INPUT;
        let g_evidence = motion_ok && input_g >= MIN_GYRO_INPUT;

        if !self.stick_locked
            && s_evidence
            && chunks_s >= COLD_CHUNKS
            && best.share >= LOCK_FIT
            && self.misses == 0
        {
            self.stick_locked = true;
        } else if self.stick_locked
            && (s_evidence && best.share < UNLOCK_FIT || self.misses >= UNLOCK_MISSES)
        {
            self.stick_locked = false;
        }

        if !self.gyro_locked
            && g_evidence
            && chunks_g >= COLD_CHUNKS
            && best.share >= LOCK_FIT
            && self.misses == 0
        {
            self.gyro_locked = true;
        } else if self.gyro_locked
            && (g_evidence && best.share < UNLOCK_FIT || self.misses >= UNLOCK_MISSES)
        {
            self.gyro_locked = false;
        }
    }

    pub fn best_fit(&self) -> f64 {
        self.best.map_or(0.0, |b| b.share)
    }

    pub fn stick_locked_fit(&self) -> Option<RlsFit> {
        let best = self.best.filter(|_| self.stick_locked)?;
        let (deadzone, exponent) = CURVES[best.place.curve];
        Some(RlsFit {
            gain: best.stick_gain,
            lag_us: Self::lag_us(best.place.lag),
            fit: best.share,
            deadzone,
            exponent,
        })
    }

    pub fn gyro_locked_fit(&self) -> Option<RlsFit> {
        let best = self.best.filter(|_| self.gyro_locked)?;
        Some(RlsFit {
            gain: best.gyro_gain,
            lag_us: Self::lag_us(best.place.lag),
            fit: best.share,
            deadzone: 0.0,
            exponent: 1.0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simultaneous_stick_and_gyro_turns_lock_both_gains() {
        let mut joint = JointStickGyro::new();
        let true_lag = 32_000u64;
        let true_stick = [-180.0, -140.0];
        let true_gyro = [-60.0, -50.0];
        // Feed 14 chunks (~0.7s) where BOTH stick and gyro are non-zero on every chunk,
        // varying their relative amplitudes so the 2x2 system is well-conditioned.
        for i in 0..14u32 {
            let phase = f64::from(i);
            let us_true = [
                0.03 * (phase * 0.7).sin() + 0.02,
                0.02 * (phase * 0.5).cos(),
            ];
            let ug_true = [0.08 * (phase * 1.1).cos(), 0.06 * (phase * 0.9 + 0.4).sin()];
            let m = [
                true_stick[0] * us_true[0] + true_gyro[0] * ug_true[0],
                true_stick[1] * us_true[1] + true_gyro[1] * ug_true[1],
            ];
            joint.update(m, |curve, lag| {
                let shift = (lag as f64 - true_lag as f64) / 50_000.0;
                let warp_curve = |v: f64| {
                    if curve == (0.15, 1.0) {
                        v
                    } else {
                        // A mismatched curve changes the response nonlinearly rather than by
                        // a constant scalar factor (which RLS absorbs into `g_s`).
                        v.signum() * v.abs().powf(1.5)
                    }
                };
                let us = [
                    warp_curve(0.03 * ((phase - shift) * 0.7).sin() + 0.02),
                    warp_curve(0.02 * ((phase - shift) * 0.5).cos()),
                ];
                let ug = [
                    0.08 * ((phase - shift) * 1.1).cos(),
                    0.06 * ((phase - shift) * 0.9 + 0.4).sin(),
                ];
                Some((us, ug))
            });
        }
        let stick = joint.stick_locked_fit().expect("stick locked jointly");
        let gyro = joint.gyro_locked_fit().expect("gyro locked jointly");
        assert_eq!(stick.lag_us, true_lag);
        assert_eq!(gyro.lag_us, true_lag);
        assert!((stick.gain[0] - true_stick[0]).abs() < 3.0, "{stick:?}");
        assert!((stick.gain[1] - true_stick[1]).abs() < 3.0, "{stick:?}");
        assert!((gyro.gain[0] - true_gyro[0]).abs() < 2.0, "{gyro:?}");
        assert!((gyro.gain[1] - true_gyro[1]).abs() < 2.0, "{gyro:?}");
    }

    #[test]
    fn collinear_inputs_do_not_falsely_lock() {
        let mut joint = JointStickGyro::new();
        for i in 1..=15 {
            let s = 0.03 * f64::from(i % 5 + 1);
            let g = s * 2.0; // Strictly proportional on every chunk.
            let m = [-100.0 * s - 50.0 * g, 0.0];
            joint.update(m, |_, _| Some(([s, 0.0], [g, 0.0])));
        }
        assert!(joint.stick_locked_fit().is_none());
        assert!(joint.gyro_locked_fit().is_none());
    }

    #[test]
    fn locked_joint_fit_keeps_place_within_refit_hysteresis() {
        let axis_with_share = |share: f64| JointAxis {
            g_s: 1.0,
            g_g: 1.0,
            s_ss: 1.0,
            s_gg: 1.0,
            s_sg: 0.0,
            s_sm: 1.0,
            s_gm: 1.0,
            s_mm: 2.0 / share,
            input_s: 1.0,
            input_g: 1.0,
            chunks_s: 12.0,
            chunks_g: 12.0,
            ..JointAxis::default()
        };
        let current = Place { curve: 0, lag: 4 };
        let rival = Place { curve: 1, lag: 6 };

        let mut joint = JointStickGyro::new();
        joint.cells[current.curve][current.lag][0] = axis_with_share(0.90);
        joint.select();
        assert_eq!(joint.best.unwrap().place, current);

        // Lock one channel; a rival +0.02 higher is within REFIT_MARGIN.min(REFIT_SHARE * 0.10) = 0.025.
        joint.stick_locked = true;
        joint.cells[rival.curve][rival.lag][0] = axis_with_share(0.92);
        joint.select();
        assert_eq!(joint.best.unwrap().place, current);

        // A rival exceeding the hysteresis margin (+0.04 > 0.025) replaces the locked place.
        joint.cells[rival.curve][rival.lag][0] = axis_with_share(0.94);
        joint.select();
        assert_eq!(joint.best.unwrap().place, rival);

        // When unlocked, even the +0.02 rival wins immediately.
        let mut unlocked = JointStickGyro::new();
        unlocked.cells[current.curve][current.lag][0] = axis_with_share(0.90);
        unlocked.select();
        assert_eq!(unlocked.best.unwrap().place, current);
        unlocked.cells[rival.curve][rival.lag][0] = axis_with_share(0.92);
        unlocked.select();
        assert_eq!(unlocked.best.unwrap().place, rival);
    }
}
