// SPDX-License-Identifier: GPL-3.0-only
//! The few building blocks of the DPDFNet model (`dpdf.rs`), written for speed.
//!
//! Nearly all of a neural network's work is one thing: multiplying a table of numbers
//! by a table of weights. An inference library has to handle every network there is,
//! and pays for it with copies and bookkeeping between its many small steps. We only
//! run one network, so its steps are written out here directly and keep their data in
//! one layout from start to end: `[band][channel]`.
//!
//! Python analogy: a page of NumPy calls (`x @ w + b`, `np.maximum(x, 0)`…) replaced by
//! a few compiled functions that do the same sums. The tests compare every step of the
//! whole network with the library's own answer.
//!
//! Nothing here allocates memory while running.

/// How many outputs are worked out side by side: two AVX2 registers of 8.
const WIDE: usize = 16;

/// Multiply-add: one fused instruction where the CPU has it (`FMA`), else two.
#[inline(always)]
pub fn madd<const FMA: bool>(a: f32, b: f32, c: f32) -> f32 {
    if FMA { a.mul_add(b, c) } else { a * b + c }
}

/// e^x, accurate to about 1e-7 relative, written so the compiler can do 8 at a time:
/// split x into a whole power of two (put straight into the float's exponent bits) and
/// a small remainder (a short polynomial).
#[inline(always)]
fn exp<const FMA: bool>(x: f32) -> f32 {
    const MAGIC: f32 = 12_582_912.0; // 1.5·2^23: adding it rounds to a whole number
    let x = x.clamp(-87.0, 87.0);
    let t = x * std::f32::consts::LOG2_E + MAGIC;
    let k = t - MAGIC;
    let r = madd::<FMA>(k, -0.693_359_4, x);
    let r = madd::<FMA>(k, 2.121_944_4e-4, r);
    let mut p = 1.0 / 720.0;
    for c in [1.0 / 120.0, 1.0 / 24.0, 1.0 / 6.0, 0.5, 1.0, 1.0] {
        p = madd::<FMA>(p, r, c);
    }
    p * f32::from_bits(t.to_bits().wrapping_add(127) << 23)
}

#[inline(always)]
pub fn sigmoid<const FMA: bool>(x: f32) -> f32 {
    1.0 / (1.0 + exp::<FMA>(-x))
}

#[inline(always)]
pub fn tanh<const FMA: bool>(x: f32) -> f32 {
    1.0 - 2.0 / (1.0 + exp::<FMA>(2.0 * x))
}

#[inline(always)]
pub fn relu(x: &mut [f32]) {
    for v in x {
        *v = v.max(0.0);
    }
}

/// A fully connected layer, `y = x · weights + bias`, for any number of rows at once.
///
/// The weights are stored in strips of `WIDE` outputs, input by input, which is the
/// order the inner loop reads them in: `[strip][input][WIDE]`.
pub struct Dense {
    inputs: usize,
    outputs: usize,
    strips: Vec<f32>,
    bias: Vec<f32>,
}

impl Dense {
    /// `w(output, input)` and `b(output)` give the weights.
    pub fn new(
        inputs: usize,
        outputs: usize,
        w: impl Fn(usize, usize) -> f32,
        b: impl Fn(usize) -> f32,
    ) -> Self {
        let strips = outputs.div_ceil(WIDE);
        let padded = |o: usize, v: &dyn Fn(usize) -> f32| if o < outputs { v(o) } else { 0.0 };
        let mut s = Vec::with_capacity(strips * inputs * WIDE);
        for strip in 0..strips {
            for i in 0..inputs {
                s.extend((0..WIDE).map(|k| padded(strip * WIDE + k, &|o| w(o, i))));
            }
        }
        Self {
            inputs,
            outputs,
            strips: s,
            bias: (0..strips * WIDE).map(|o| padded(o, &b)).collect(),
        }
    }

    /// `y = x · weights + bias`; `x` is `[rows][inputs]`, `y` is `[rows][outputs]`.
    #[inline(always)]
    pub fn run<const FMA: bool>(&self, x: &[f32], y: &mut [f32]) {
        let rows = x.len() / self.inputs;
        assert!(x.len() == rows * self.inputs && y.len() == rows * self.outputs);
        let whole = self.inputs * WIDE;
        // One row has too little work side by side to keep the CPU busy; take four
        // strips at once instead.
        if rows == 1 && self.outputs.is_multiple_of(4 * WIDE) {
            let bias = self.bias.as_chunks::<WIDE>().0.as_chunks::<4>().0;
            let out = y.as_chunks_mut::<WIDE>().0.as_chunks_mut::<4>().0;
            for ((w, b), y) in self.strips.chunks_exact(4 * whole).zip(bias).zip(out) {
                let strips: [&[f32]; 4] = std::array::from_fn(|k| &w[k * whole..][..whole]);
                *y = kernel::<FMA, 4>([x; 4], strips, b);
            }
            return;
        }
        let bias = self.bias.as_chunks::<WIDE>().0;
        for (s, (w, b)) in self.strips.chunks_exact(whole).zip(bias).enumerate() {
            let from = s * WIDE;
            let n = WIDE.min(self.outputs - from);
            let mut r = 0;
            while r + 6 <= rows {
                self.block::<FMA, 6>(x, y, r, w, b, from, n);
                r += 6;
            }
            while r < rows {
                self.block::<FMA, 1>(x, y, r, w, b, from, n);
                r += 1;
            }
        }
    }

    /// `R` rows of one strip.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn block<const FMA: bool, const R: usize>(
        &self,
        x: &[f32],
        y: &mut [f32],
        row: usize,
        w: &[f32],
        b: &[f32; WIDE],
        from: usize,
        n: usize,
    ) {
        let rows = std::array::from_fn(|r| &x[(row + r) * self.inputs..][..self.inputs]);
        let out = kernel::<FMA, R>(rows, [w; R], &[*b; R]);
        for (r, o) in out.iter().enumerate() {
            let y = &mut y[(row + r) * self.outputs + from..][..n];
            // A whole strip is copied as one fixed-size move, not a call to memcpy.
            match <&mut [f32; WIDE]>::try_from(&mut *y) {
                Ok(y) => *y = *o,
                Err(_) => y.copy_from_slice(&o[..n]),
            }
        }
    }
}

/// The heart of it: `R` independent results of `WIDE` numbers,
/// `out[r] = bias[r] + Σ x[r][i] · w[r][i]`, kept in registers for the whole sum.
#[inline(always)]
fn kernel<const FMA: bool, const R: usize>(
    x: [&[f32]; R],
    w: [&[f32]; R],
    bias: &[[f32; WIDE]; R],
) -> [[f32; WIDE]; R] {
    #[cfg(target_arch = "x86_64")]
    if FMA {
        // SAFETY: `FMA` is only ever true below `with_best_cpu`, which checked that the
        // CPU has AVX2 and FMA (and in tests that check the same first).
        return unsafe { kernel_avx2(x, w, bias) };
    }
    let mut acc = *bias;
    for i in 0..x[0].len() {
        for ((a, x), w) in acc.iter_mut().zip(&x).zip(&w) {
            let v = x[i];
            for (a, w) in a.iter_mut().zip(&w[i * WIDE..][..WIDE]) {
                *a += v * w;
            }
        }
    }
    acc
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
fn kernel_avx2<const R: usize>(
    x: [&[f32]; R],
    w: [&[f32]; R],
    bias: &[[f32; WIDE]; R],
) -> [[f32; WIDE]; R] {
    use std::arch::x86_64::*;
    let n = x[0].len();
    assert!(x.iter().all(|x| x.len() == n) && w.iter().all(|w| w.len() == n * WIDE));
    let mut out = [[0.0f32; WIDE]; R];
    // SAFETY: every read is inside its slice: `i < n` for `x`, and `i * WIDE + 15` is
    // below `n * WIDE` for `w` (both lengths checked above). `bias` and `out` rows hold
    // exactly `WIDE` = 2 × 8 numbers. The unaligned load/store forms need no alignment.
    unsafe {
        let mut acc: [[__m256; 2]; R] = std::array::from_fn(|r| {
            let b = bias[r].as_ptr();
            [_mm256_loadu_ps(b), _mm256_loadu_ps(b.add(8))]
        });
        for i in 0..n {
            for r in 0..R {
                let v = _mm256_set1_ps(*x[r].get_unchecked(i));
                let w = w[r].as_ptr().add(i * WIDE);
                acc[r][0] = _mm256_fmadd_ps(v, _mm256_loadu_ps(w), acc[r][0]);
                acc[r][1] = _mm256_fmadd_ps(v, _mm256_loadu_ps(w.add(8)), acc[r][1]);
            }
        }
        for (o, a) in out.iter_mut().zip(&acc) {
            _mm256_storeu_ps(o.as_mut_ptr(), a[0]);
            _mm256_storeu_ps(o.as_mut_ptr().add(8), a[1]);
        }
    }
    out
}

/// A GRU: a small recurrent layer with a memory ("hidden state") that each step
/// updates a little, by as much as its two gates allow.
pub struct Gru {
    pub hidden: usize,
    /// Weights for the input, and for the previous state. The outputs of both are three
    /// groups of `hidden`: update gate, reset gate, candidate.
    w: Dense,
    r: Dense,
}

impl Gru {
    pub fn new(w: Dense, r: Dense) -> Self {
        assert!(w.outputs == r.outputs && r.outputs == 3 * r.inputs);
        let hidden = r.inputs;
        Self { hidden, w, r }
    }

    /// One step for many independent rows (each band has its own memory, all share the
    /// weights). `h` is `[rows][hidden]`: old memory in, new memory out.
    #[inline(always)]
    pub fn step<const FMA: bool>(&self, x: &[f32], h: &mut [f32], tmp: &mut Vec<f32>) {
        let n = 3 * h.len();
        let (wx, rh) = scratch(tmp, 2 * n).split_at_mut(n);
        self.w.run::<FMA>(x, wx);
        self.r.run::<FMA>(h, rh);
        let each = 3 * self.hidden;
        for ((h, a), b) in h
            .chunks_exact_mut(self.hidden)
            .zip(wx.chunks_exact(each))
            .zip(rh.chunks_exact(each))
        {
            gates::<FMA>(h, a, b);
        }
    }

    /// Walk along the rows as one sequence (forward or backward), starting with an
    /// empty memory. `y` is `[rows][stride]`; each step writes `hidden` values at `at`.
    #[inline(always)]
    pub fn sequence<const FMA: bool>(
        &self,
        x: &[f32],
        backward: bool,
        y: &mut [f32],
        (stride, at): (usize, usize),
        tmp: &mut Vec<f32>,
    ) {
        let (n, each) = (self.hidden, 3 * self.hidden);
        let rows = x.len() / self.w.inputs;
        let (wx, rest) = scratch(tmp, rows * each + each + n).split_at_mut(rows * each);
        let (rh, h) = rest.split_at_mut(each);
        h.fill(0.0);
        // The input part doesn't depend on the memory, so all rows go together.
        self.w.run::<FMA>(x, wx);
        for i in 0..rows {
            let t = if backward { rows - 1 - i } else { i };
            self.r.run::<FMA>(h, rh);
            gates::<FMA>(h, &wx[t * each..][..each], rh);
            y[t * stride + at..][..n].copy_from_slice(h);
        }
    }
}

/// The GRU's update of one memory `h`, from the two weighted sums.
#[inline(always)]
fn gates<const FMA: bool>(h: &mut [f32], wx: &[f32], rh: &[f32]) {
    let n = h.len();
    let (wz, w2) = wx.split_at(n);
    let (wr, wh) = w2.split_at(n);
    let (rz, r2) = rh.split_at(n);
    let (rr, r_h) = r2.split_at(n);
    let (wh, r_h) = (&wh[..n], &r_h[..n]);
    for (j, h) in h.iter_mut().enumerate() {
        let z = sigmoid::<FMA>(wz[j] + rz[j]);
        let r = sigmoid::<FMA>(wr[j] + rr[j]);
        let c = tanh::<FMA>(madd::<FMA>(r, r_h[j], wh[j]));
        *h = madd::<FMA>(z, *h - c, c);
    }
}

/// The first `n` numbers of a reusable work buffer, which grows on first use only.
#[inline(always)]
fn scratch(tmp: &mut Vec<f32>, n: usize) -> &mut [f32] {
    if tmp.len() < n {
        tmp.resize(n, 0.0);
    }
    &mut tmp[..n]
}

/// Layer normalization: each row shifted and scaled to mean 0 and variance 1, then
/// through the learned `scale` and `shift`.
#[inline(always)]
pub fn layer_norm<const FMA: bool>(x: &mut [f32], scale: &[f32], shift: &[f32]) {
    let n = scale.len();
    for row in x.chunks_exact_mut(n) {
        let mean = sum(row, |v| v) / n as f32;
        let var = sum(row, |v| (v - mean) * (v - mean)) / n as f32;
        let k = 1.0 / (var + 1e-5).sqrt();
        for ((v, s), b) in row.iter_mut().zip(scale).zip(shift) {
            *v = madd::<FMA>((*v - mean) * k, *s, *b);
        }
    }
}

/// Σ f(v), eight running sums side by side (row lengths are multiples of 8).
#[inline(always)]
fn sum(x: &[f32], f: impl Fn(f32) -> f32) -> f32 {
    let mut acc = [0.0f32; 8];
    for c in x.as_chunks::<8>().0 {
        for (a, v) in acc.iter_mut().zip(c) {
            *a += f(*v);
        }
    }
    acc.iter().sum()
}

/// A small filter along the bands, 3 wide, one per channel: each output band is a
/// weighted sum of an input band and its two neighbors (nothing past the edges).
/// Weights are `[3][channels]`.
pub struct Depthwise {
    pub w: [Vec<f32>; 3],
}

impl Depthwise {
    /// Input band `f · stride` makes output band `f`, written at row `f · step + at`.
    #[inline(always)]
    pub fn run<const FMA: bool>(
        &self,
        x: &[f32],
        y: &mut [f32],
        stride: usize,
        (step, at): (usize, usize),
    ) {
        let ch = self.w[0].len();
        let bands = x.len() / ch;
        let [w0, w1, w2] = &self.w;
        for (out, f) in (0..bands).step_by(stride).enumerate() {
            let y = &mut y[(out * step + at) * ch..][..ch];
            let mid = &x[f * ch..][..ch];
            if f > 0 && f + 1 < bands {
                let (lo, hi) = (&x[(f - 1) * ch..][..ch], &x[(f + 1) * ch..][..ch]);
                for c in 0..ch {
                    let s = madd::<FMA>(mid[c], w1[c], lo[c] * w0[c]);
                    y[c] = madd::<FMA>(hi[c], w2[c], s);
                }
            } else {
                for c in 0..ch {
                    let lo = if f > 0 { x[(f - 1) * ch + c] } else { 0.0 };
                    let hi = if f + 1 < bands {
                        x[(f + 1) * ch + c]
                    } else {
                        0.0
                    };
                    y[c] = lo * w0[c] + mid[c] * w1[c] + hi * w2[c];
                }
            }
        }
    }
}

/// True if this CPU has AVX2 and FMA (nearly all since 2013). The standard library
/// remembers the answer, so asking costs one memory read.
pub fn has_avx2() -> bool {
    #[cfg(target_arch = "x86_64")]
    return is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma");
    #[cfg(not(target_arch = "x86_64"))]
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(n: usize, mut seed: u32) -> Vec<f32> {
        (0..n)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 8) as f32 / (1 << 24) as f32 - 0.5
            })
            .collect()
    }

    #[test]
    fn fast_exp_matches_the_real_one() {
        for i in -8000..8000 {
            let x = i as f32 * 0.01;
            for y in [exp::<false>(x), exp::<true>(x)] {
                assert!((y / x.exp() - 1.0).abs() < 1e-5, "e^{x}: {y}");
            }
        }
    }

    /// Every shape goes through the strips, the 6-row blocks and the leftovers right.
    #[test]
    fn dense_matches_the_plain_sum() {
        for (inputs, outputs) in [(9, 64), (64, 10), (16, 60), (64, 3), (32, 192), (5, 17)] {
            let (w, b) = (noise(inputs * outputs, 1), noise(outputs, 2));
            let d = Dense::new(inputs, outputs, |o, i| w[o * inputs + i], |o| b[o]);
            for rows in [1, 5, 6, 13] {
                let x = noise(rows * inputs, 3);
                let mut y = [vec![0.0; rows * outputs], vec![0.0; rows * outputs]];
                d.run::<false>(&x, &mut y[0]);
                if has_avx2() {
                    d.run::<true>(&x, &mut y[1]);
                } else {
                    y[1] = y[0].clone();
                }
                for r in 0..rows {
                    for o in 0..outputs {
                        let want: f32 = (0..inputs)
                            .map(|i| x[r * inputs + i] * w[o * inputs + i])
                            .sum::<f32>()
                            + b[o];
                        for y in &y {
                            let got = y[r * outputs + o];
                            assert!((got - want).abs() < 1e-4, "{got} {want}");
                        }
                    }
                }
            }
        }
    }
}
