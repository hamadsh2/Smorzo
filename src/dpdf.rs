// SPDX-License-Identifier: GPL-3.0-only
//! DPDFNet-2 (48 kHz) — "Max": the strongest noise removal.
//!
//! The model (by Ceva, Apache-2.0, `assets/models/`) is a successor of DeepFilterNet 2.
//! It looks at one 10 ms frame of the sound's spectrum at a time, plus its own memory
//! of the past:
//!
//! ```text
//! 480 samples → spectrum (FFT) → model → cleaned spectrum → 480 samples
//! ```
//!
//! Inside the model, in order: two *encoders* summarize the frame (one looks at how loud
//! each of 480 bands is, the other at the detail of the lowest 96), a *mask decoder*
//! says how much of each band is voice, and a *filter decoder* gives small filters
//! that rebuild the voice in the lowest 96 bands from the last 5 frames.
//!
//! It used to run on the inference library (tract). The steps are now written out here
//! with the fast building blocks of `nn.rs`: the same weights and the same sums, about
//! three times as fast. The library is only used to read the weights from the model
//! file, and by the test that checks our answer against its own.
//!
//! The FFT is DeepFilterNet's (same window and sizes). The model lives on its own
//! thread like DeepFilterNet; see `dfn.rs`.

use std::collections::HashMap;

use tract_onnx::prelude::{Framework, TractResult};
use tract_onnx::tract_hir::internal::{TractErrorContext, ensure};

use crate::denoise::FRAME;
use crate::dfn::FrameModel;
use crate::nn::{Dense, Depthwise, Gru, has_avx2, layer_norm, madd, relu, sigmoid, tanh};

static MODEL: &[u8] = include_bytes!("../assets/models/dpdfnet2_48khz_hr.onnx");

const WINDOW: usize = FRAME * 2;
const BINS: usize = WINDOW / 2 + 1;
/// Channels: how many numbers describe one band inside the network.
const CH: usize = 64;
/// The lowest bands, which get the finer treatment.
const LOW: usize = 96;
/// Numbers per low band that make its filter: 5 frames × (real, imaginary).
const TAPS: usize = 5;
/// 50 ms: one frame for the spectrum, four for the model. Measured on real speech
/// (2400 samples exactly, where the output matches the input to 36 dB) and checked by
/// the test `latency_matches_measurement`.
const LATENCY: usize = FRAME * 5;

type Bin = df::Complex32;

// ------------------------------------------------------------------ the weights

/// The model file's tables, found by the step ("node") that uses them.
struct Weights {
    tables: HashMap<String, (Vec<usize>, Vec<f32>)>,
    /// Step name → the names of what goes into it.
    inputs: HashMap<String, Vec<String>>,
    meta: HashMap<String, String>,
}

impl Weights {
    fn read(model: &[u8]) -> TractResult<Self> {
        let proto = tract_onnx::onnx().proto_model_for_read(&mut &*model)?;
        let graph = proto.graph.context("the model file is empty")?;
        let float = tract_onnx::pb::tensor_proto::DataType::Float as i32;
        let tables = graph
            .initializer
            .into_iter()
            .filter(|t| t.data_type == float)
            .map(|t| {
                let dims = t.dims.iter().map(|d| *d as usize).collect();
                let raw = t.raw_data.as_chunks::<4>().0;
                let data = raw.iter().map(|b| f32::from_le_bytes(*b)).collect();
                (t.name, (dims, data))
            })
            .collect();
        let step = |out: &String| -> String {
            let s = out.trim_start_matches("/model/");
            s.trim_end_matches("_output_0").to_string()
        };
        let nodes = graph.node.into_iter();
        Ok(Self {
            tables,
            inputs: nodes
                .filter_map(|n| Some((step(n.output.first()?), n.input)))
                .collect(),
            meta: proto
                .metadata_props
                .into_iter()
                .map(|p| (p.key, p.value))
                .collect(),
        })
    }

    /// The table that is input `i` of `step`; its size must be `dims`.
    fn get(&self, step: &str, i: usize, dims: &[usize]) -> TractResult<&[f32]> {
        let name = self.inputs.get(step).and_then(|n| n.get(i));
        let table = name.and_then(|n| self.tables.get(n));
        let (d, v) = table.with_context(|| format!("no weights for {step} ({i})"))?;
        ensure!(
            d == dims && v.len() == dims.iter().product::<usize>(),
            "{step} has weights of size {d:?}, not {dims:?}"
        );
        Ok(v)
    }

    /// A list of numbers that the model file carries as text.
    fn list(&self, key: &str, n: usize) -> TractResult<Vec<f32>> {
        let text = self.meta.get(key);
        let text = text.with_context(|| format!("the model file has no {key}"))?;
        let v: Vec<f32> = text
            .split(',')
            .map(|v| v.trim().parse())
            .collect::<Result<_, _>>()?;
        ensure!(v.len() == n, "{key} has {} numbers, not {n}", v.len());
        Ok(v)
    }

    /// A 1-wide convolution: the same dense layer on every band.
    fn pointwise(&self, step: &str) -> TractResult<Dense> {
        let w = self.get(step, 1, &[CH, CH, 1, 1])?;
        let b = self.get(step, 2, &[CH])?;
        Ok(Dense::new(CH, CH, |o, i| w[o * CH + i], |o| b[o]))
    }

    fn depthwise(&self, step: &str) -> TractResult<Depthwise> {
        let w = self.get(step, 1, &[CH, 1, 1, 3])?;
        Ok(Depthwise {
            w: std::array::from_fn(|k| (0..CH).map(|c| w[c * 3 + k]).collect()),
        })
    }

    /// A filter layer: neighbors first, then channels.
    fn separable(&self, name: &str) -> TractResult<Separable> {
        Ok(Separable {
            across: self.depthwise(&format!("{name}.0/Conv"))?,
            mix: self.pointwise(&format!("{name}.1/Conv"))?,
        })
    }

    /// The upsampling form: `N` filters, whose outputs become `N` neighboring bands.
    fn upsample<const N: usize>(&self, k: usize) -> TractResult<Upsample<N>> {
        let skip = format!("erb_dec/conv{k}p/conv{k}p.0/Conv");
        let mut parts = Vec::new();
        for n in 0..N {
            let step = format!("erb_dec/convt{k}/convt{k}.0/convs.{n}/Conv");
            parts.push(self.depthwise(&step)?);
        }
        Ok(Upsample {
            skip: self.skip(&skip)?,
            parts: parts.try_into().ok().context("impossible")?,
            mix: self.pointwise(&format!("erb_dec/convt{k}/convt{k}.1/Conv"))?,
        })
    }

    fn skip(&self, step: &str) -> TractResult<[Vec<f32>; 2]> {
        let w = self.get(step, 1, &[CH, 1, 1, 1])?;
        Ok([w.to_vec(), self.get(step, 2, &[CH])?.to_vec()])
    }

    /// `groups` separate dense layers side by side, each on its own part of the input.
    fn grouped(&self, step: &str, [groups, i, o]: [usize; 3]) -> TractResult<Grouped> {
        // The bias is added in a step of its own, "…/Add", next to "…/MatMul".
        let bias_step = format!("{step}/Add");
        let w = self.get(&format!("{step}/MatMul"), 1, &[groups, i, o])?;
        let b = self.get(&bias_step, 1, &[groups * o])?;
        let part = |g: usize| {
            let w = &w[g * i * o..][..i * o];
            Dense::new(i, o, |to, from| w[from * o + to], |to| b[g * o + to])
        };
        Ok(Grouped {
            parts: (0..groups).map(part).collect(),
            inputs: i,
            outputs: o,
        })
    }

    /// The recurrent cells that run once per frame ("inter" and the big ones).
    fn cell(&self, step: &str, n: usize) -> TractResult<Gru> {
        let dense = |gemm: &str| -> TractResult<Dense> {
            let step = format!("{step}/grucell/{gemm}");
            let w = self.get(&step, 1, &[3 * n, n])?;
            let b = self.get(&step, 2, &[3 * n])?;
            // These cells list the reset gate first; ours wants the update gate first.
            let turn = |o: usize| [o + n, o.wrapping_sub(n), o][o / n];
            Ok(Dense::new(
                n,
                3 * n,
                |o, i| w[turn(o) * n + i],
                |o| b[turn(o)],
            ))
        };
        Ok(Gru::new(dense("Gemm")?, dense("Gemm_1")?))
    }

    /// The recurrent layer that walks along the bands ("intra"), one per direction.
    fn sweep(&self, step: &str) -> TractResult<[Gru; 2]> {
        let (n, m) = (CH, 3 * CH);
        let w = self.get(step, 1, &[2, m, n])?;
        let r = self.get(step, 2, &[2, m, n])?;
        let b = self.get(step, 3, &[2, 2 * m])?;
        Ok(std::array::from_fn(|d| {
            let (w, r, b) = (&w[d * m * n..], &r[d * m * n..], &b[d * 2 * m..]);
            Gru::new(
                Dense::new(n, m, |o, i| w[o * n + i], |o| b[o]),
                Dense::new(n, m, |o, i| r[o * n + i], |o| b[m + o]),
            )
        }))
    }

    fn dual_path(&self, name: &str) -> TractResult<DualPath> {
        let n = CH;
        let (fc, gemm) = (format!("{name}/fc_intra"), format!("{name}/fc_inter/Gemm"));
        let w = self.get(&format!("{fc}/MatMul"), 1, &[2 * n, n])?;
        // This one bias comes before the sum it is added to.
        let b = self.get(&format!("{fc}/Add"), 0, &[n])?;
        let (w2, b2) = (self.get(&gemm, 1, &[n, n])?, self.get(&gemm, 2, &[n])?);
        let norm = |ln: &str| -> TractResult<[Vec<f32>; 2]> {
            let step = format!("{name}/{ln}/LayerNormalization");
            let get = |i| self.get(&step, i, &[n]).map(<[f32]>::to_vec);
            Ok([get(1)?, get(2)?])
        };
        Ok(DualPath {
            sweep: self.sweep(&format!("{name}/intra_gru/GRU"))?,
            sweep_out: Dense::new(2 * n, n, |o, i| w[i * n + o], |o| b[o]),
            sweep_norm: norm("ln_intra")?,
            cell: self.cell(&format!("{name}/inter_gru"), n)?,
            cell_out: Dense::new(n, n, |o, i| w2[o * n + i], |o| b2[o]),
            cell_norm: norm("ln_inter")?,
        })
    }
}

// ------------------------------------------------------------------- the layers

struct Separable {
    across: Depthwise,
    mix: Dense,
}

impl Separable {
    #[inline(always)]
    fn run<const FMA: bool>(&self, x: &[f32], y: &mut [f32], stride: usize, tmp: &mut [f32]) {
        let tmp = &mut tmp[..y.len()];
        self.across.run::<FMA>(x, tmp, stride, (1, 0));
        self.mix.run::<FMA>(tmp, y);
        relu(y);
    }
}

struct Upsample<const N: usize> {
    skip: [Vec<f32>; 2],
    parts: [Depthwise; N],
    mix: Dense,
}

/// `x += relu(enc · scale + shift)`: what the encoder saw at this size, added back in.
#[inline(always)]
fn add_skip<const FMA: bool>(x: &mut [f32], enc: &[f32], [scale, shift]: &[Vec<f32>; 2]) {
    let bands = x.as_chunks_mut::<CH>().0.iter_mut();
    for (x, e) in bands.zip(enc.as_chunks::<CH>().0) {
        for (((x, e), s), b) in x.iter_mut().zip(e).zip(scale).zip(shift) {
            *x += madd::<FMA>(*e, *s, *b).max(0.0);
        }
    }
}

impl<const N: usize> Upsample<N> {
    #[inline(always)]
    fn run<const FMA: bool>(&self, x: &mut [f32], enc: &[f32], y: &mut [f32], tmp: &mut [f32]) {
        let tmp = &mut tmp[..y.len()];
        add_skip::<FMA>(x, enc, &self.skip);
        for (n, part) in self.parts.iter().enumerate() {
            part.run::<FMA>(x, tmp, 1, (N, n));
        }
        self.mix.run::<FMA>(tmp, y);
        relu(y);
    }
}

struct Grouped {
    parts: Vec<Dense>,
    inputs: usize,
    outputs: usize,
}

impl Grouped {
    #[inline(always)]
    fn run<const FMA: bool>(&self, x: &[f32], y: &mut [f32]) {
        let x = x.chunks_exact(self.inputs);
        let y = y.chunks_exact_mut(self.outputs);
        for ((d, x), y) in self.parts.iter().zip(x).zip(y) {
            d.run::<FMA>(x, y);
        }
    }
}

/// The "dual path" block that gives the model its name. One recurrent layer sweeps
/// along the bands of this frame, both ways; another follows each band through time.
struct DualPath {
    sweep: [Gru; 2],
    sweep_out: Dense,
    sweep_norm: [Vec<f32>; 2],
    cell: Gru,
    cell_out: Dense,
    cell_norm: [Vec<f32>; 2],
}

impl DualPath {
    /// `x` is `[bands][CH]`, changed in place; `memory` is each band's past.
    #[inline(always)]
    fn run<const FMA: bool>(&self, x: &mut [f32], memory: &mut [f32], w: &mut Work) {
        let (both, one) = (&mut w.a[..2 * x.len()], &mut w.b[..x.len()]);
        for (d, gru) in self.sweep.iter().enumerate() {
            gru.sequence::<FMA>(x, d == 1, both, (2 * CH, d * CH), &mut w.gru);
        }
        self.sweep_out.run::<FMA>(both, one);
        layer_norm::<FMA>(one, &self.sweep_norm[0], &self.sweep_norm[1]);
        for (x, v) in x.iter_mut().zip(&*one) {
            *x += v;
        }
        self.cell.step::<FMA>(x, memory, &mut w.gru);
        self.cell_out.run::<FMA>(memory, one);
        layer_norm::<FMA>(one, &self.cell_norm[0], &self.cell_norm[1]);
        for (x, v) in x.iter_mut().zip(&*one) {
            *x += v;
        }
    }
}

/// Reusable work space, so a frame never allocates.
struct Work {
    a: Vec<f32>,
    b: Vec<f32>,
    gru: Vec<f32>,
}

/// The last `N` frames of something, oldest first.
#[derive(Clone)]
struct Past<T, const N: usize> {
    frames: [Vec<T>; N],
    newest: usize,
}

impl<T: Clone + Default, const N: usize> Past<T, N> {
    fn new(len: usize) -> Self {
        Self {
            frames: std::array::from_fn(|_| vec![T::default(); len]),
            newest: 0,
        }
    }

    /// The oldest frame's place, to be filled with the new one.
    fn next(&mut self) -> &mut Vec<T> {
        self.newest = (self.newest + 1) % N;
        &mut self.frames[self.newest]
    }

    /// Frame `i`, 0 being the oldest.
    fn at(&self, i: usize) -> &[T] {
        &self.frames[(self.newest + 1 + i) % N]
    }
}

// ------------------------------------------------------------------ the network

/// Everything the model remembers from one frame to the next.
#[derive(Clone)]
struct Memory {
    /// Slow averages of the levels, to look at loudness relative to them.
    level: Vec<f32>,
    low_level: Vec<f32>,
    /// The two encoders' last inputs.
    bands: Past<f32, 3>,
    low: Past<f32, 3>,
    bands_dp: [Vec<f32>; 2],
    low_dp: [Vec<f32>; 2],
    summary: Vec<f32>,
    mask: [Vec<f32>; 2],
    filter: [Vec<f32>; 2],
    detail: Past<f32, TAPS>,
    spectrum: Past<Bin, 3>,
    taps: Past<f32, 3>,
    masked: Past<Bin, TAPS>,
}

impl Memory {
    /// No broken number in anything that lasts longer than a few frames. (The output
    /// alone can't tell: `relu` turns a broken number into 0, so it would only sound
    /// wrong, or silent.)
    #[inline(always)]
    fn is_sound(&self) -> bool {
        let cells = self.bands_dp.iter().chain(&self.low_dp);
        let cells = cells.chain(&self.mask).chain(&self.filter);
        cells
            .chain([&self.level, &self.low_level, &self.summary])
            // `&` instead of `&&`: no early exit, so the CPU can check 8 at a time.
            .all(|v| v.iter().fold(true, |ok, v| ok & v.is_finite()))
    }
}

struct Network {
    /// How much each of the 481 levels usually varies.
    spread: Vec<f32>,
    // Encoder for all bands: 480 → 160 → 80 → 40 bands.
    enc0: Dense,
    enc: [Separable; 3],
    enc_dp: [DualPath; 2],
    enc_out: Grouped,
    // Encoder for the low bands: 96 → 48.
    low0: Dense,
    low1: Separable,
    low_dp: [DualPath; 2],
    low_out: Grouped,
    // The summary both decoders start from.
    sum_in: Grouped,
    sum_cell: Gru,
    sum_out: Grouped,
    // Mask decoder: 40 → 80 → 160 → 480 bands.
    mask_in: Grouped,
    mask_cells: [Gru; 2],
    mask_out: Grouped,
    mask_wide: Grouped,
    up3: Upsample<2>,
    up2: Upsample<2>,
    up1: Upsample<3>,
    up0_skip: [Vec<f32>; 2],
    /// Three partial results per band, one for each neighbor.
    mask_last: Dense,
    // Filter decoder.
    filter_in: Grouped,
    filter_cells: [Gru; 2],
    filter_skip: Grouped,
    filter_out: Grouped,
    /// One layer per past frame; their results add up.
    detail: [Dense; TAPS],
}

/// The layers' results that later layers need.
struct Values {
    near: Vec<f32>,
    e0: Vec<f32>,
    e1: Vec<f32>,
    e2: Vec<f32>,
    e3: Vec<f32>,
    dp: Vec<f32>,
    ldp: Vec<f32>,
    emb: Vec<f32>,
    s: Vec<f32>,
    s2: Vec<f32>,
    d3: Vec<f32>,
    d2: Vec<f32>,
    d1: Vec<f32>,
    d0: Vec<f32>,
    parts: Vec<f32>,
    add: Vec<f32>,
}

impl Network {
    fn read(w: &Weights) -> TractResult<(Self, Memory)> {
        // Two layers in a row with nothing in between are one layer: multiply them out
        // now instead of on every frame.
        let both =
            |mid: std::ops::Range<usize>, a: &dyn Fn(usize) -> f32, b: &dyn Fn(usize) -> f32| {
                mid.map(|m| a(m) * b(m)).sum::<f32>()
            };
        let e0 = "enc/erb_conv0/erb_conv0.1/Conv";
        let (e0w, e0b) = (w.get(e0, 1, &[CH, 1, 3, 3])?, w.get(e0, 2, &[CH])?);

        const HALF: usize = CH / 2;
        let l0 = |k: usize| {
            let step = format!("enc/df_conv0/df_conv0.1/convs.{k}/Conv");
            w.get(&step, 1, &[HALF, 1, 3, 3])
        };
        let l0 = [l0(0)?, l0(1)?];
        let l0mix = "enc/df_conv0/df_conv0.2/Conv";
        let l0b = w.get(l0mix, 2, &[CH])?;
        let l0mix = w.get(l0mix, 1, &[CH, CH, 1, 1])?;

        let last = "erb_dec/conv0_out/conv0_out.0/Conv";
        let (lastw, lastb) = (w.get(last, 1, &[1, CH, 1, 3])?, w.get(last, 2, &[1])?[0]);

        const OUT: usize = TAPS * 2;
        let p = |k: usize| {
            let step = format!("df_dec/df_convp/df_convp.1/convs.{k}/Conv");
            w.get(&step, 1, &[OUT / 2, HALF, TAPS, 1])
        };
        let p = [p(0)?, p(1)?];
        let pmix = "df_dec/df_convp/df_convp.2/Conv";
        let pb = w.get(pmix, 2, &[OUT])?;
        let pmix = w.get(pmix, 1, &[OUT, OUT, 1, 1])?;

        let sep = |n: &str| w.separable(&format!("enc/{n}/{n}"));
        let dp = |n: &str| w.dual_path(&format!("enc/{n}"));
        let net = Self {
            spread: w.get("erb_norm/Div", 1, &[1, 1, BINS])?.to_vec(),
            // Inputs: 3 frames × 3 neighboring bands.
            enc0: Dense::new(9, CH, |o, i| e0w[o * 9 + i], |o| e0b[o]),
            enc: [sep("erb_conv1")?, sep("erb_conv2")?, sep("erb_conv3")?],
            enc_dp: [dp("dprnn_erb/blocks.0")?, dp("dprnn_erb/blocks.1")?],
            enc_out: w.grouped("enc/erb_fc_emb/erb_fc_emb.0", [32, 80, 16])?,
            // The same for the real, then the imaginary parts.
            low0: Dense::new(
                18,
                CH,
                |o, i| {
                    let (part, i) = (i / 9, i % 9);
                    let from = part * HALF;
                    both(from..from + HALF, &|m| l0mix[o * CH + m], &|m| {
                        l0[part][(m - from) * 9 + i]
                    })
                },
                |o| l0b[o],
            ),
            low1: sep("df_conv1")?,
            low_dp: [dp("dprnn_df/blocks.0")?, dp("dprnn_df/blocks.1")?],
            low_out: w.grouped("enc/df_fc_emb/df_fc_emb.0", [32, 96, 16])?,
            sum_in: w.grouped("enc/emb_gru/linear_in/linear_in.0", [16, 64, 16])?,
            sum_cell: w.cell("enc/emb_gru/gru.0", 256)?,
            sum_out: w.grouped("enc/emb_gru/linear_out/linear_out.0", [16, 16, 32])?,
            mask_in: w.grouped("erb_dec/emb_gru/linear_in/linear_in.0", [16, 32, 16])?,
            mask_cells: [
                w.cell("erb_dec/emb_gru/gru.0", 256)?,
                w.cell("erb_dec/emb_gru/gru.1", 256)?,
            ],
            mask_out: w.grouped("erb_dec/emb_gru/linear_out/linear_out.0", [16, 16, 32])?,
            mask_wide: w.grouped("erb_dec/erb_fc_emb/erb_fc_emb.0", [32, 16, 80])?,
            up3: w.upsample(3)?,
            up2: w.upsample(2)?,
            up1: w.upsample(1)?,
            up0_skip: w.skip("erb_dec/conv0p/conv0p.0/Conv")?,
            mask_last: Dense::new(
                CH,
                3,
                |o, i| lastw[i * 3 + o],
                |o| if o == 1 { lastb } else { 0.0 },
            ),
            filter_in: w.grouped("df_dec/df_gru/linear_in/linear_in.0", [8, 64, 32])?,
            filter_cells: [
                w.cell("df_dec/df_gru/gru.0", 256)?,
                w.cell("df_dec/df_gru/gru.1", 256)?,
            ],
            filter_skip: w.grouped("df_dec/df_skip", [16, 32, 16])?,
            filter_out: w.grouped("df_dec/df_out/df_out.0", [16, 16, 60])?,
            detail: std::array::from_fn(|t| {
                Dense::new(
                    CH,
                    OUT,
                    |o, i| {
                        let (part, i) = (i / HALF, i % HALF);
                        let from = part * (OUT / 2);
                        both(from..from + OUT / 2, &|m| pmix[o * OUT + m], &|m| {
                            p[part][((m - from) * HALF + i) * TAPS + t]
                        })
                    },
                    |o| if t == 0 { pb[o] } else { 0.0 },
                )
            }),
        };
        let zeros = |n: usize| vec![0.0; n];
        let memory = Memory {
            level: w.list("erb_norm_init", BINS)?,
            low_level: w.list("spec_norm_init", LOW)?,
            bands: Past::new(BINS - 1),
            low: Past::new(2 * LOW),
            bands_dp: [zeros(40 * CH), zeros(40 * CH)],
            low_dp: [zeros(48 * CH), zeros(48 * CH)],
            summary: zeros(256),
            mask: [zeros(256), zeros(256)],
            filter: [zeros(256), zeros(256)],
            detail: Past::new(LOW * CH),
            spectrum: Past::new(BINS),
            taps: Past::new(LOW * OUT),
            masked: Past::new(BINS),
        };
        Ok((net, memory))
    }

    /// One frame: `spec` is the noisy spectrum in, the cleaned one (4 frames older) out.
    #[inline(always)]
    fn run<const FMA: bool>(&self, m: &mut Memory, v: &mut Values, w: &mut Work, spec: &mut [Bin]) {
        // What the encoders look at: each band's loudness (dB-like) against its own
        // slow average, and the low bands scaled by theirs.
        m.spectrum.next().copy_from_slice(spec);
        let bands = m.bands.next();
        for (f, z) in spec.iter().enumerate() {
            let db = ((z.re * z.re + z.im * z.im).sqrt() + 1e-10).log10() * 10.0;
            let avg = &mut m.level[f];
            *avg = *avg * 0.98 + db * 0.02;
            if let Some(b) = bands.get_mut(f) {
                *b = (db - *avg) / self.spread[f];
            }
        }
        let low = m.low.next();
        for (f, z) in spec[..LOW].iter().enumerate() {
            let avg = &mut m.low_level[f];
            *avg = *avg * 0.98 + (z.re * z.re + z.im * z.im).sqrt() * 0.02;
            let k = 1.0 / (*avg + 1e-12).sqrt();
            (low[f], low[LOW + f]) = (z.re * k, z.im * k);
        }

        // Encoder, all bands.
        around::<9>(&mut v.near, BINS - 1, |t| m.bands.at(t));
        self.enc0.run::<FMA>(&v.near[..(BINS - 1) * 9], &mut v.e0);
        relu(&mut v.e0);
        self.enc[0].run::<FMA>(&v.e0, &mut v.e1, 3, &mut w.a);
        self.enc[1].run::<FMA>(&v.e1, &mut v.e2, 2, &mut w.a);
        self.enc[2].run::<FMA>(&v.e2, &mut v.e3, 2, &mut w.a);
        v.dp.copy_from_slice(&v.e3);
        for (block, mem) in self.enc_dp.iter().zip(&mut m.bands_dp) {
            block.run::<FMA>(&mut v.dp, mem, w);
        }

        // Encoder, low bands.
        around::<18>(&mut v.near, LOW, |t| &m.low.at(t % 3)[t / 3 * LOW..][..LOW]);
        let detail = m.detail.next();
        self.low0.run::<FMA>(&v.near[..LOW * 18], detail);
        relu(detail);
        self.low1.run::<FMA>(detail, &mut v.ldp, 2, &mut w.a);
        for (block, mem) in self.low_dp.iter().zip(&mut m.low_dp) {
            block.run::<FMA>(&mut v.ldp, mem, w);
        }

        // Both together, summarized in 512 numbers.
        let (a, b) = v.s.split_at_mut(512);
        self.enc_out.run::<FMA>(&v.dp, a);
        self.low_out.run::<FMA>(&v.ldp, &mut b[..512]);
        relu(&mut v.s[..1024]);
        self.sum_in.run::<FMA>(&v.s[..1024], &mut v.s2[..256]);
        relu(&mut v.s2[..256]);
        self.sum_cell
            .step::<FMA>(&v.s2[..256], &mut m.summary, &mut w.gru);
        self.sum_out.run::<FMA>(&m.summary, &mut v.emb);
        relu(&mut v.emb);

        // Mask decoder.
        self.mask_in.run::<FMA>(&v.emb, &mut v.s[..256]);
        relu(&mut v.s[..256]);
        let [h0, h1] = &mut m.mask;
        self.mask_cells[0].step::<FMA>(&v.s[..256], h0, &mut w.gru);
        self.mask_cells[1].step::<FMA>(h0, h1, &mut w.gru);
        self.mask_out.run::<FMA>(h1, &mut v.s[..512]);
        relu(&mut v.s[..512]);
        self.mask_wide.run::<FMA>(&v.s[..512], &mut v.d3);
        relu(&mut v.d3);
        self.up3.run::<FMA>(&mut v.d3, &v.e3, &mut v.d2, &mut w.a);
        self.up2.run::<FMA>(&mut v.d2, &v.e2, &mut v.d1, &mut w.a);
        self.up1.run::<FMA>(&mut v.d1, &v.e1, &mut v.d0, &mut w.a);
        add_skip::<FMA>(&mut v.d0, &v.e0, &self.up0_skip);
        self.mask_last.run::<FMA>(&v.d0, &mut v.parts);
        let parts = v.parts.as_chunks::<3>().0;
        let masked = m.masked.next();
        masked.copy_from_slice(m.spectrum.at(0));
        mask::<FMA>(masked, parts);

        // Filter decoder.
        self.filter_in.run::<FMA>(&v.emb, &mut v.s[..256]);
        relu(&mut v.s[..256]);
        let [h0, h1] = &mut m.filter;
        self.filter_cells[0].step::<FMA>(&v.s[..256], h0, &mut w.gru);
        self.filter_cells[1].step::<FMA>(h0, h1, &mut w.gru);
        self.filter_skip.run::<FMA>(&v.emb, &mut v.s[..256]);
        for (s, h) in v.s.iter_mut().zip(&*h1) {
            *s += h;
        }
        let taps = m.taps.next();
        taps.fill(0.0);
        for (t, layer) in self.detail.iter().enumerate() {
            layer.run::<FMA>(m.detail.at(t), &mut v.add);
            for (s, a) in taps.iter_mut().zip(&v.add) {
                *s += a;
            }
        }
        relu(taps);
        self.filter_out.run::<FMA>(&v.s[..256], &mut v.add);
        for (s, a) in taps.iter_mut().zip(&v.add) {
            *s += tanh::<FMA>(*a);
        }

        // The result: high bands as masked, low bands rebuilt from 5 masked frames.
        spec.copy_from_slice(m.masked.at(2));
        let taps = m.taps.at(0).as_chunks::<{ TAPS * 2 }>().0;
        for (f, (z, taps)) in spec.iter_mut().zip(taps).enumerate() {
            *z = Bin::default();
            for (t, c) in taps.as_chunks::<2>().0.iter().enumerate() {
                *z += m.masked.at(t)[f] * Bin::new(c[0], c[1]);
            }
        }
    }

    /// The same, compiled for CPUs with AVX2 and FMA.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,fma")]
    fn run_avx2(&self, m: &mut Memory, v: &mut Values, w: &mut Work, spec: &mut [Bin]) {
        self.run::<true>(m, v, w, spec);
    }

    fn run_best(&self, m: &mut Memory, v: &mut Values, w: &mut Work, spec: &mut [Bin]) {
        #[cfg(target_arch = "x86_64")]
        if has_avx2() {
            // SAFETY: the CPU has both features, checked on the line above.
            return unsafe { self.run_avx2(m, v, w, spec) };
        }
        self.run::<false>(m, v, w, spec);
    }
}

/// For every band, collect it and its two neighbors from `N / 3` rows into `N` numbers
/// (zero past the edges).
#[inline(always)]
fn around<'a, const N: usize>(out: &mut [f32], bands: usize, row: impl Fn(usize) -> &'a [f32]) {
    let out = out.as_chunks_mut::<N>().0;
    for t in 0..N / 3 {
        let r = &row(t)[..bands];
        for (f, o) in out[..bands].iter_mut().enumerate() {
            o[t * 3] = if f > 0 { r[f - 1] } else { 0.0 };
            o[t * 3 + 1] = r[f];
            o[t * 3 + 2] = if f + 1 < bands { r[f + 1] } else { 0.0 };
        }
    }
}

/// Finish the mask (add the three neighbors' parts) and turn each band down by it. The
/// topmost bin has no mask and is dropped.
#[inline(always)]
fn mask<const FMA: bool>(spec: &mut [Bin], parts: &[[f32; 3]]) {
    let n = parts.len();
    for (f, z) in spec[..n].iter_mut().enumerate() {
        let lo = if f > 0 { parts[f - 1][0] } else { 0.0 };
        let hi = if f + 1 < n { parts[f + 1][2] } else { 0.0 };
        *z *= sigmoid::<FMA>(lo + parts[f][1] + hi);
    }
    spec[n..].fill(Bin::default());
}

// ------------------------------------------------------------------- the engine

pub struct DpdfNet {
    net: Network,
    memory: Memory,
    /// What the memory starts as.
    start: Memory,
    values: Values,
    work: Work,
    stft: df::DFState,
    spectrum: Vec<Bin>,
}

impl DpdfNet {
    /// Read and prepare the model.
    pub fn load() -> TractResult<Self> {
        let (net, start) = Network::read(&Weights::read(MODEL)?)?;
        let zeros = |n: usize| vec![0.0; n];
        let grid = |bands: usize| zeros(bands * CH);
        Ok(Self {
            net,
            memory: start.clone(),
            start,
            values: Values {
                near: zeros((BINS - 1) * 9),
                e0: grid(480),
                e1: grid(160),
                e2: grid(80),
                e3: grid(40),
                dp: grid(40),
                ldp: grid(48),
                emb: zeros(512),
                s: zeros(1024),
                s2: zeros(256),
                d3: grid(40),
                d2: grid(80),
                d1: grid(160),
                d0: grid(480),
                parts: zeros(480 * 3),
                add: zeros(LOW * TAPS * 2),
            },
            work: Work {
                a: grid(480),
                b: grid(48),
                gru: zeros(2 * 48 * 3 * CH),
            },
            stft: df::DFState::new(48_000, WINDOW, FRAME, 32, 2),
            spectrum: vec![Bin::default(); BINS],
        })
    }
}

impl FrameModel for DpdfNet {
    fn latency(&self) -> usize {
        LATENCY
    }

    fn process(&mut self, input: &[f32; FRAME], output: &mut [f32; FRAME]) -> bool {
        self.stft.analysis(input, &mut self.spectrum);
        let (memory, spec) = (&mut self.memory, &mut self.spectrum);
        self.net
            .run_best(memory, &mut self.values, &mut self.work, spec);
        // A broken number would stay in the memory for good and silence every frame
        // after it. Start over instead: one silent frame, then it recovers by itself.
        let broken = |z: &Bin| !z.re.is_finite() || !z.im.is_finite();
        if spec.iter().any(broken) || !memory.is_sound() {
            spec.fill(Bin::default());
            self.memory.clone_from(&self.start);
        }
        self.stft.synthesis(&mut self.spectrum, output);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tract_onnx::prelude::*;

    /// The delay from input to output, found by sliding a voice over the output until it
    /// fits best. (Straight on the model, not through its thread: a debug build is too
    /// slow to answer in time, and late answers would be replaced by the input.)
    #[test]
    fn latency_matches_measurement() {
        let mut m = DpdfNet::load().unwrap();
        let x = crate::denoise::tests::voice_like_pub(FRAME * 200);
        let mut y = vec![0.0f32; x.len()];
        let out = y.as_chunks_mut::<FRAME>().0;
        for (i, o) in x.as_chunks::<FRAME>().0.iter().zip(out) {
            assert!(m.process(i, o));
        }
        let from = FRAME * 50;
        let fit = |lag: usize| -> f64 {
            // On the sample-to-sample changes: they favor the high harmonics, which
            // give one sharp peak (the plain waveform nearly repeats every pitch period).
            let (x, y) = (&x[from..x.len() - FRAME * 10], &y[from + lag..]);
            let pairs = x.windows(2).zip(y.windows(2));
            pairs
                .map(|(a, b)| ((a[1] - a[0]) * (b[1] - b[0])) as f64)
                .sum()
        };
        let best = (0..FRAME * 8).max_by(|a, b| fit(*a).total_cmp(&fit(*b)));
        let kept = 10.0
            * (y.iter().map(|v| v * v).sum::<f32>() / x.iter().map(|v| v * v).sum::<f32>()).log10();
        eprintln!("measured DPDFNet latency: {best:?} samples, kept {kept:.1} dB");
        assert_eq!(best, Some(LATENCY));
    }

    /// A broken memory (never seen, but it would be permanent) is thrown away.
    #[test]
    fn recovers_from_a_broken_state() {
        let mut m = DpdfNet::load().unwrap();
        let x = crate::denoise::tests::voice_like_pub(FRAME * 12);
        // Break each part on its own: the next frame must notice.
        let parts: [fn(&mut Memory) -> &mut Vec<f32>; 14] = [
            |m| &mut m.level,
            |m| &mut m.low_level,
            |m| &mut m.summary,
            |m| &mut m.bands_dp[0],
            |m| &mut m.bands_dp[1],
            |m| &mut m.low_dp[0],
            |m| &mut m.low_dp[1],
            |m| &mut m.mask[0],
            |m| &mut m.mask[1],
            |m| &mut m.filter[0],
            |m| &mut m.filter[1],
            |m| m.bands.next(),
            |m| m.low.next(),
            |m| m.detail.next(),
        ];
        for (i, part) in parts.into_iter().enumerate() {
            part(&mut m.memory).fill(f32::NAN);
            // The short-lived ones leave by themselves; the lasting ones are reset.
            for f in x.as_chunks::<FRAME>().0 {
                let mut y = [0.0; FRAME];
                assert!(m.process(f, &mut y));
                assert!(y.iter().all(|v| v.is_finite()), "part {i}");
            }
            assert!(m.memory.is_sound(), "part {i}");
            let past = &m.memory;
            let rings = past.bands.frames.iter().chain(&past.low.frames);
            let mut rings = rings.chain(&past.detail.frames).chain(&past.taps.frames);
            assert!(rings.all(|v| v.iter().all(|v| v.is_finite())), "part {i}");
        }
    }

    /// The whole network, against the inference library running the original file:
    /// same spectrum in, same spectrum out, frame after frame. Both of our versions
    /// (with and without AVX2).
    #[test]
    fn matches_the_original_model() {
        let onnx = tract_onnx::onnx();
        let proto = onnx.proto_model_for_read(&mut &*MODEL).unwrap();
        let weights = Weights::read(MODEL).unwrap();
        let size: usize = weights.meta["state_size"].parse().unwrap();
        let mut state = weights.list("erb_norm_init", BINS).unwrap();
        state.extend(weights.list("spec_norm_init", LOW).unwrap());
        state.resize(size, 0.0);
        let mut state = tensor1(&state).into_tvalue();
        let original = onnx
            .model_for_proto_model(&proto)
            .unwrap()
            .with_input_fact(0, f32::fact([1, 1, BINS, 2]).into())
            .unwrap()
            .with_input_fact(1, f32::fact([size]).into())
            .unwrap()
            .into_optimized()
            .unwrap()
            .into_runnable()
            .unwrap();

        let mut ours = DpdfNet::load().unwrap();
        let mut plain = ours.start.clone();
        // Voice with hiss and clicks, so every part of the network has work to do.
        let mut x = crate::denoise::tests::voice_like_pub(FRAME * 120);
        let mut seed = 1u32;
        for (i, v) in x.iter_mut().enumerate() {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let click = if i % 9_000 < 200 { 0.5 } else { 0.02 };
            *v += click * ((seed >> 8) as f32 / (1 << 24) as f32 - 0.5);
        }
        let (mut err, mut sum) = ([0.0f64; 2], 0.0f64);
        for f in x.as_chunks::<FRAME>().0 {
            let mut spec = vec![Bin::default(); BINS];
            ours.stft.analysis(f, &mut spec);
            // The original wants the plain FFT; `analysis` divides by the window length.
            let scale = WINDOW as f32;
            let pairs: Vec<f32> = spec
                .iter()
                .flat_map(|z| [z.re * scale, z.im * scale])
                .collect();
            let input = Tensor::from_shape(&[1, 1, BINS, 2], &pairs).unwrap();
            let mut out = original.run(tvec!(input.into_tvalue(), state)).unwrap();
            state = out.pop().unwrap();
            let want = out.pop().unwrap();
            let want = want.as_slice::<f32>().unwrap().as_chunks::<2>().0;

            let mut second = spec.clone();
            let (v, w) = (&mut ours.values, &mut ours.work);
            ours.net.run_best(&mut ours.memory, v, w, &mut spec);
            ours.net.run::<false>(&mut plain, v, w, &mut second);
            for (e, got) in err.iter_mut().zip([&spec, &second]) {
                for (z, p) in got.iter().zip(want) {
                    *e += ((z.re - p[0] / scale) as f64).powi(2);
                    *e += ((z.im - p[1] / scale) as f64).powi(2);
                }
            }
            sum += want
                .iter()
                .flatten()
                .map(|v| ((v / scale) as f64).powi(2))
                .sum::<f64>();
        }
        let db = err.map(|e| 10.0 * (e / sum).max(1e-20).log10());
        eprintln!("difference from the original model: {db:.0?} dB");
        assert!(sum > 0.0 && db.iter().all(|db| *db < -60.0), "{db:.0?} dB");
    }
}
