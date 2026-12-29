//! The samples of a tile's blocks: prediction and residual. Reading the symbols of an intra frame
//! never needs its samples, so a thread without a tile can paint what another one reads.

use super::*;

/// A change to the samples of a plane, with all it needs but the coefficients and the colors,
/// which come from the same `Paint`. Threads hold many: they are kept small.
pub(super) enum Op {
    Intra(u8, Intra),
    Cfl(Cfl),
    Palette {
        plane: u8,
        x: u16,
        y: u16,
        w: u8,
        h: u8,
        colors: [u16; 8],
    },
    Residual(Residual),
    /// The inter half of an inter-intra block, over the intra one.
    InterIntra(Box<(mc::Inter, mc::Reference)>),
}

/// An [`IntraBlock`] in small fields, but for its bit depth.
pub(super) struct Intra {
    x: u16,
    y: u16,
    max_x: u16,
    max_y: u16,
    log2w: u8,
    log2h: u8,
    have_left: bool,
    have_above: bool,
    have_above_right: bool,
    have_below_left: bool,
    mode: u8,
    angle_delta: i8,
    filter_intra_mode: Option<u8>,
    edge_filter: bool,
    smooth_neighbour: bool,
}

impl Intra {
    pub fn of(b: &IntraBlock) -> Self {
        Self {
            x: b.x as u16,
            y: b.y as u16,
            max_x: b.max_x as u16,
            max_y: b.max_y as u16,
            log2w: b.log2w as u8,
            log2h: b.log2h as u8,
            have_left: b.have_left,
            have_above: b.have_above,
            have_above_right: b.have_above_right,
            have_below_left: b.have_below_left,
            mode: b.mode,
            angle_delta: b.angle_delta as i8,
            filter_intra_mode: b.filter_intra_mode,
            edge_filter: b.edge_filter,
            smooth_neighbour: b.smooth_neighbour,
        }
    }

    fn block(&self, bit_depth: u32) -> IntraBlock {
        IntraBlock {
            x: self.x.into(),
            y: self.y.into(),
            max_x: self.max_x.into(),
            max_y: self.max_y.into(),
            log2w: self.log2w.into(),
            log2h: self.log2h.into(),
            have_left: self.have_left,
            have_above: self.have_above,
            have_above_right: self.have_above_right,
            have_below_left: self.have_below_left,
            mode: self.mode,
            angle_delta: self.angle_delta.into(),
            filter_intra_mode: self.filter_intra_mode,
            edge_filter: self.edge_filter,
            smooth_neighbour: self.smooth_neighbour,
            bit_depth,
        }
    }
}

const _: () = assert!(size_of::<Op>() <= 24);

/// The chroma from luma prediction of a transform block.
#[derive(Clone, Copy)]
pub(super) struct Cfl {
    pub plane: u8,
    pub x: u16,
    pub y: u16,
    pub tx: u8,
    pub alpha: i8,
    /// `MaxLumaW` and `MaxLumaH`.
    pub luma_end: (u32, u32),
}

/// The residual of a transform block.
#[derive(Clone, Copy)]
pub(super) struct Residual {
    pub plane: u8,
    pub x: u16,
    pub y: u16,
    pub tx: u8,
    pub tx_type: u8,
    pub lossless: bool,
    /// Whether the coefficients are in `coefs_narrow`.
    pub narrow: bool,
    pub eob: u16,
    /// Rows that hold coefficients.
    pub rows: u8,
    /// Columns that hold coefficients, rounded up to a power of 2.
    pub cols: u8,
    /// How many coefficients are not 0.
    pub count: u16,
}

/// Positions and values of coefficients.
#[derive(Default)]
pub(super) struct Coefs {
    /// Those of the residuals that are `narrow`.
    pub narrow: Vec<(u16, i16)>,
    pub wide: Vec<(u16, i32)>,
}

/// The [`Coefs`] that are not used yet.
type CoefsLeft<'a> = (&'a [(u16, i16)], &'a [(u16, i32)]);

impl Coefs {
    fn left(&self) -> CoefsLeft<'_> {
        (&self.narrow, &self.wide)
    }

    pub fn clear(&mut self) {
        self.narrow.clear();
        self.wide.clear();
    }
}

/// Changes in decoding order.
#[derive(Default)]
pub(super) struct Batch {
    pub ops: Vec<Op>,
    /// The coefficients of the `Op::Residual`.
    pub coefs: Coefs,
    /// Color indices of the `Op::Palette`, row by row.
    pub indices: Vec<u8>,
}

impl Batch {
    pub fn clear(&mut self) {
        self.ops.clear();
        self.coefs.clear();
        self.indices.clear();
    }

    /// An empty batch, with room for as much as this one has.
    pub fn like(&self) -> Self {
        Self {
            ops: Vec::with_capacity(self.ops.len()),
            coefs: Coefs {
                narrow: Vec::with_capacity(self.coefs.narrow.len()),
                wide: Vec::with_capacity(self.coefs.wide.len()),
            },
            indices: Vec::with_capacity(self.indices.len()),
        }
    }
}

/// Changes that need the samples of their block alone, in decoding order.
#[derive(Default)]
pub(super) struct Moves {
    pub ops: Vec<mc::Move>,
    /// Those of the `Move::Block`, one or two each, and of the `Move::Overlap`.
    pub references: Vec<mc::Reference>,
    /// The coefficients of the `Move::Residual`.
    pub coefs: Coefs,
}

impl Moves {
    pub fn clear(&mut self) {
        self.ops.clear();
        self.references.clear();
        self.coefs.clear();
    }
}

/// The changes of a row of superblocks.
#[derive(Default)]
pub(super) struct Row {
    /// Those of an inter frame that do not depend on others.
    pub moves: Moves,
    /// The others, to make after them and after those of the rows above.
    pub batch: Batch,
    /// How many rows of luma of each reference frame they need, from the top.
    pub needs: [u32; 8],
}

/// Where the changes go while they are not made as they are read.
#[derive(Default)]
pub(super) struct Queue {
    pub row: Row,
}

/// Working memory to change the samples of the planes.
pub(super) struct Painter<S: Sample> {
    pub(super) bit_depth: u32,
    pub(super) sub: (usize, usize),
    /// The dequantized coefficients of the transform block being reconstructed, all 0 between
    /// them.
    pub dequant: Vec<i32>,
    /// The coefficients that 16-bit transforms take, column by column, where `dequant` is not used.
    pub coefs_narrow: Box<[i16; 32 * 32]>,
    residual: Vec<i32>,
    transform_scratch: Box<transform::Scratch>,
    pub intra: Box<predict::Scratch>,
    pub(super) inter: mc::Mover<S>,
}

/// [`mc::corner`] in the `bands` of the planes, whose first columns are `x0`.
fn band_corner<'b, S: Sample>(
    bands: &'b mut [filter::Band<'_, S>],
    x0: &[usize],
    plane: usize,
    x: u16,
    y: u16,
) -> (&'b mut [S], usize) {
    let band = &mut bands[plane];
    let start = (usize::from(y) - band.first) * band.stride + usize::from(x) - x0[plane];
    (&mut band.data[start..], band.stride)
}

impl<S: Sample> Painter<S> {
    pub fn new(bit_depth: u32, sub: (usize, usize)) -> Self {
        Self {
            bit_depth,
            sub,
            dequant: vec![0; 32 * 32],
            coefs_narrow: Box::new([0; 32 * 32]),
            residual: vec![0; 64 * 64],
            transform_scratch: Box::new([0; transform::SCRATCH]),
            intra: predict::Scratch::new(),
            inter: mc::Mover::new(bit_depth, sub),
        }
    }

    pub fn reset(&mut self, bit_depth: u32, sub: (usize, usize)) {
        self.bit_depth = bit_depth;
        self.sub = sub;
        self.inter.reset(bit_depth, sub);
    }

    /// Moves the coefficients at `positions` from `coefs_narrow` to `dequant`, for a transform
    /// block of `1 << bwl` by `1 << bhl` coefficients.
    #[cold]
    #[inline(never)]
    pub fn widen(&mut self, positions: impl Iterator<Item = u16>, bwl: u32, bhl: u32) {
        for pos in positions.map(usize::from) {
            let (row, col) = (pos >> bwl, pos & ((1 << bwl) - 1));
            let coef = std::mem::take(&mut self.coefs_narrow[col << bhl | row]);
            self.dequant[pos] = i32::from(coef);
        }
    }

    /// Paints the changes of `batch`.
    pub fn batch(&mut self, planes: &mut [Plane<S>], refs: &mc::Refs, batch: &Batch) {
        let (mut coefs, mut indices) = (batch.coefs.left(), &batch.indices[..]);
        for op in &batch.ops {
            match op {
                Op::Intra(plane, intra) => {
                    let plane = &mut planes[usize::from(*plane)];
                    predict::predict_intra(plane, &intra.block(self.bit_depth), &mut self.intra);
                }
                Op::Cfl(cfl) => self.cfl(planes, cfl),
                &Op::Palette {
                    plane,
                    x,
                    y,
                    w,
                    h,
                    colors,
                } => {
                    let (w, h) = (usize::from(w), usize::from(h));
                    let (map, rest) = indices.split_at(w * h);
                    indices = rest;
                    palette(
                        &mut planes[usize::from(plane)],
                        (x.into(), y.into()),
                        w,
                        map.chunks_exact(w),
                        &colors,
                    );
                }
                Op::Residual(r) => {
                    self.take_coefs(r, &mut coefs);
                    let out = mc::corner(&mut planes[usize::from(r.plane)], r.x.into(), r.y.into());
                    self.residual(out, r);
                }
                Op::InterIntra(op) => {
                    let (op, reference) = &**op;
                    let plane = &mut planes[usize::from(op.plane)];
                    let out = mc::corner(plane, op.x.into(), op.y.into());
                    self.inter
                        .block(out, refs, op, std::slice::from_ref(reference));
                }
            }
        }
    }

    /// Makes `moves` in the `bands` of the planes, whose first columns are `x0`.
    pub fn moves(
        &mut self,
        bands: &mut [filter::Band<'_, S>],
        x0: &[usize],
        refs: &mc::Refs,
        moves: &Moves,
    ) {
        let (mut coefs, mut references) = (moves.coefs.left(), &moves.references[..]);
        for op in &moves.ops {
            match *op {
                mc::Move::Block(mut op) => {
                    let (first, rest) = references.split_at(op.blend.references());
                    references = rest;
                    for plane in mc::alike(op.plane.into()) {
                        op.plane = plane as u8;
                        let out = band_corner(bands, x0, plane, op.x, op.y);
                        self.inter.block(out, refs, &op, first);
                    }
                }
                mc::Move::Overlap(mut op) => {
                    let (first, rest) = references.split_at(1);
                    references = rest;
                    for plane in mc::alike(op.plane.into()) {
                        op.plane = plane as u8;
                        let out = band_corner(bands, x0, plane, op.x, op.y);
                        self.inter.overlap(out, refs, &op, &first[0]);
                    }
                }
                mc::Move::Residual(ref r) => {
                    self.take_coefs(r, &mut coefs);
                    self.residual(band_corner(bands, x0, r.plane.into(), r.x, r.y), r);
                }
            }
        }
    }

    /// Puts the first of `coefs`, those of `r`, where `residual()` takes them.
    fn take_coefs(&mut self, r: &Residual, (narrow, wide): &mut CoefsLeft<'_>) {
        let count = usize::from(r.count);
        if r.narrow {
            for &(at, coef) in narrow.split_off(..count).unwrap_or_default() {
                self.coefs_narrow[usize::from(at)] = coef;
            }
        } else {
            for &(at, coef) in wide.split_off(..count).unwrap_or_default() {
                self.dequant[usize::from(at)] = coef;
            }
        }
    }

    /// The predict chroma from luma process.
    pub fn cfl(&mut self, planes: &mut [Plane<S>], cfl: &Cfl) {
        match TX_WIDTH_LOG2[usize::from(cfl.tx)] {
            2 => self.cfl_w::<4>(planes, cfl),
            3 => self.cfl_w::<8>(planes, cfl),
            4 => self.cfl_w::<16>(planes, cfl),
            _ => self.cfl_w::<32>(planes, cfl),
        }
    }

    /// [`Painter::cfl`] of a block `W` samples wide: its rows stay in fixed-size arrays.
    #[inline(never)]
    fn cfl_w<const W: usize>(&mut self, planes: &mut [Plane<S>], cfl: &Cfl) {
        let &Cfl {
            plane,
            x: start_x,
            y: start_y,
            tx,
            alpha,
            luma_end,
        } = cfl;
        let (start_x, start_y) = (usize::from(start_x), usize::from(start_y));
        let (alpha, luma_end) = (i32::from(alpha), (luma_end.0 as usize, luma_end.1 as usize));
        let plane = usize::from(plane);
        let log2h = u32::from(TX_HEIGHT_LOG2[usize::from(tx)]);
        let h = 1usize << log2h;
        let (sx, sy) = self.sub;
        let max = (1 << self.bit_depth) - 1;
        if self.bit_depth == 8 && start_x + W <= luma_end.0 >> sx && start_y + h <= luma_end.1 >> sy
        {
            let (luma, chroma) = planes.split_at_mut(1);
            let (luma, out) = (&luma[0], &mut chroma[plane - 1]);
            let strides = (luma.stride, out.stride);
            let luma = &luma.data[luma.idx(start_x << sx, start_y << sy)..];
            let start = out.idx(start_x, start_y);
            let out = &mut out.data[start..];
            cfl_8bit::<W, S>(luma, out, strides, h, (sx, sy), alpha as i16);
            return;
        }
        // 4:4:4 inside the decoded luma: the samples straight from it, with no copy.
        if (sx, sy) == (0, 0) && start_x + W <= luma_end.0 && start_y + h <= luma_end.1 {
            let (luma, chroma) = planes.split_at_mut(1);
            let (luma, out) = (&luma[0], &mut chroma[plane - 1]);
            let luma_rows = || {
                let rows = luma.data[luma.idx(start_x, start_y)..].chunks(luma.stride);
                rows.take(h)
                    .map(|row| row.first_chunk::<W>().expect("W samples"))
            };
            let sum: i32 = luma_rows()
                .map(|row| row.iter().map(|v| v.to_i32()).sum::<i32>())
                .sum();
            let avg = round2(sum << 3, W.ilog2() + log2h);
            let start = out.idx(start_x, start_y);
            for (out, row) in out.data[start..].chunks_mut(out.stride).zip(luma_rows()) {
                let out: &mut [S; W] = out.first_chunk_mut().expect("W samples");
                let sum: [i32; W] = std::array::from_fn(|k| {
                    let scaled = alpha * ((row[k].to_i32() << 3) - avg);
                    let scaled = (scaled + 32 - i32::from(scaled < 0)) >> 6;
                    (out[k].to_i32() + scaled).clamp(0, max)
                });
                for (out, sum) in out.iter_mut().zip(sum) {
                    *out = S::from_i32(sum);
                }
            }
            return;
        }
        let luma = &planes[0];
        let l = &mut self.residual[..W * h];
        // Past the luma decoded so far, its last column and row are repeated.
        let (x, y) = (start_x << sx, start_y << sy);
        let cols = W.min((luma_end.0 - x) >> sx);
        for (i, row) in l.as_chunks_mut::<W>().0.iter_mut().enumerate() {
            let y = (y + (i << sy)).min(luma_end.1 - (1 << sy));
            let top = &luma.data[luma.idx(x, y)..];
            if sx == 0 && cols == W {
                let top: &[S; W] = top.first_chunk().expect("W samples");
                *row = top.map(|v| v.to_i32() << 3);
                continue;
            }
            let top = &top[..cols << sx];
            let bottom = &luma.data[luma.idx(x, y + sy)..][..cols << sx];
            let (row, rest) = row.split_at_mut(cols);
            if sx == 1 {
                // 4:2:2 counts its only row twice.
                for ((l, top), bottom) in row
                    .iter_mut()
                    .zip(top.chunks_exact(2))
                    .zip(bottom.chunks_exact(2))
                {
                    *l = [top[0], top[1], bottom[0], bottom[1]]
                        .map(Sample::to_i32)
                        .iter()
                        .sum::<i32>()
                        * 2;
                }
            } else {
                for (l, &v) in row.iter_mut().zip(top) {
                    *l = v.to_i32() << 3;
                }
            }
            rest.fill(row[cols - 1]);
        }
        let avg = round2(l.iter().sum(), W.ilog2() + log2h);
        let out = &mut planes[plane];
        let start = out.idx(start_x, start_y);
        let rows = out.data[start..].chunks_mut(out.stride);
        for (out, row) in rows.zip(l.as_chunks::<W>().0) {
            let out: &mut [S; W] = out.first_chunk_mut().expect("W samples");
            let sum: [i32; W] = std::array::from_fn(|k| {
                let scaled = alpha * (row[k] - avg);
                let scaled = (scaled + 32 - i32::from(scaled < 0)) >> 6;
                (out[k].to_i32() + scaled).clamp(0, max)
            });
            for (out, sum) in out.iter_mut().zip(sum) {
                *out = S::from_i32(sum);
            }
        }
    }

    /// The reconstruct process: inverse transform, then adding the residual to `out`: samples from
    /// the corner of the block, and their stride. The coefficients are in `coefs_narrow` or `dequant`.
    pub fn residual(&mut self, (out, stride): (&mut [S], usize), r: &Residual) {
        let &Residual {
            tx,
            tx_type,
            lossless,
            narrow,
            eob,
            rows,
            cols,
            ..
        } = r;
        let (rows, cols) = (usize::from(rows), usize::from(cols));
        let tx = usize::from(tx);
        let bd = self.bit_depth;
        let (log2w, log2h) = (u32::from(TX_WIDTH_LOG2[tx]), u32::from(TX_HEIGHT_LOG2[tx]));
        let (w, h) = (1usize << log2w, 1usize << log2h);
        let max = (1 << bd) - 1;
        if eob == 1 && !lossless && tx_type == 0 {
            let mut dc = if narrow {
                i64::from(std::mem::take(&mut self.coefs_narrow[0]))
            } else {
                i64::from(std::mem::take(&mut self.dequant[0]))
            };
            let round2 = |v: i64, n: u32| if n == 0 { v } else { (v + (1 << (n - 1))) >> n };
            if log2w.abs_diff(log2h) == 1 {
                dc = round2(dc * 2896, 12);
            }
            dc = round2(dc * 2896, 12);
            let col_range = (bd + 6).max(16);
            let (lo, hi) = (-(1i64 << (col_range - 1)), (1i64 << (col_range - 1)) - 1);
            dc = round2(dc, u32::from(TRANSFORM_ROW_SHIFT[tx])).clamp(lo, hi);
            dc = round2(dc * 2896, 12);
            let dc = round2(dc, 4) as i32;
            if narrow {
                // `dc` has at most 12 bits: 16-bit lanes are enough.
                let row = [dc as i16; 64];
                transform::add_row_narrow(out, stride, log2w, h, &row, max as i16);
                return;
            }
            for row in out.chunks_mut(stride).take(h) {
                for px in row[..w].chunks_exact_mut(4) {
                    for p in px {
                        *p = S::from_i32(((*p).to_i32() + dc).clamp(0, max));
                    }
                }
            }
            return;
        }
        let row_shift = u32::from(TRANSFORM_ROW_SHIFT[tx]);
        let flip_ud = matches!(tx_type, 4 | 8 | 14 | 6);
        let flip_lr = matches!(tx_type, 5 | 7 | 15 | 6);
        if narrow {
            let out = transform::Output {
                data: out,
                stride,
                flip_ud,
                flip_lr,
                max: max as i16,
            };
            let coefs = &mut self.coefs_narrow[..w.min(32) * h.min(32)];
            let scratch = &mut *self.transform_scratch;
            transform::add_inverse_2d_narrow(
                coefs,
                (rows, cols),
                log2w,
                log2h,
                tx_type,
                row_shift,
                out,
                scratch,
            );
            return;
        }
        let count = w.min(32) * h.min(32);
        if bd == 10 && !lossless {
            let out = transform::Output {
                data: out,
                stride,
                flip_ud,
                flip_lr,
                max: max as i16,
            };
            transform::add_inverse_2d_10bit(
                &self.dequant[..count],
                rows,
                log2w,
                log2h,
                tx_type,
                row_shift,
                out,
                &mut self.transform_scratch,
            );
            self.dequant[..rows * w.min(32)].fill(0);
            return;
        }
        transform::inverse_2d_into(
            &self.dequant[..count],
            rows,
            log2w,
            log2h,
            tx_type,
            lossless,
            row_shift,
            bd,
            &mut self.residual,
        );
        self.dequant[..rows * w.min(32)].fill(0);
        for (i, res) in self.residual[..w * h].chunks_exact(w).enumerate() {
            let row = if flip_ud { h - i - 1 } else { i };
            let row = &mut out[row * stride..][..w];
            if flip_lr {
                for (px, &r) in row.iter_mut().rev().zip(res) {
                    *px = S::from_i32((px.to_i32() + r).clamp(0, max));
                }
            } else {
                // By 4, the smallest width, so that small blocks are vectorized too.
                for (px, r) in row.chunks_exact_mut(4).zip(res.chunks_exact(4)) {
                    for k in 0..4 {
                        px[k] = S::from_i32((px[k].to_i32() + r[k]).clamp(0, max));
                    }
                }
            }
        }
    }
}

/// [`Painter::cfl`] of 8-bit samples whose luma is all decoded: 16-bit lanes hold the sums, 2040 at
/// most, and their products by `alpha`, 16 at most. Luma has 1 << `sx` columns and 1 << `sy` rows
/// for each of the `W` columns and `h` rows of `out`.
#[inline(always)]
fn cfl_8bit<const W: usize, S: Sample>(
    luma: &[S],
    out: &mut [S],
    (luma_stride, stride): (usize, usize),
    h: usize,
    (sx, sy): (usize, usize),
    alpha: i16,
) {
    let mut sums = [[0i16; W]; 32];
    let sums = &mut sums[..h];
    let mut total = 0;
    for (sums, rows) in sums.iter_mut().zip(luma.chunks(luma_stride << sy)) {
        if sx == 0 {
            let row: &[S; W] = rows.first_chunk().expect("W samples");
            for (sum, v) in sums.iter_mut().zip(row) {
                *sum = v.to_i16() << 3;
            }
        } else {
            // 4:2:2 counts its only row twice.
            let top = rows.as_chunks().0.first_chunk().expect("W pairs");
            let bottom = rows[luma_stride * sy..].as_chunks().0;
            cfl_sums(sums, top, bottom.first_chunk().expect("W pairs"));
        }
        total += sums.iter().map(|&v| i32::from(v)).sum::<i32>();
    }
    let average = round2(total, W.ilog2() + h.ilog2()) as i16;
    for (out, sums) in out.chunks_mut(stride).zip(sums) {
        cfl_add(
            out.first_chunk_mut().expect("W samples"),
            sums,
            average,
            alpha,
        );
    }
}

/// The sums of a row of [`cfl_8bit`], from two rows of luma. Out of line on x86-64, where LLVM
/// does not vectorize it inside of [`Painter::cfl_w`].
#[cfg_attr(target_arch = "x86_64", inline(never))]
#[cfg_attr(not(target_arch = "x86_64"), inline(always))]
fn cfl_sums<const W: usize, S: Sample>(
    sums: &mut [i16; W],
    top: &[[S; 2]; W],
    bottom: &[[S; 2]; W],
) {
    for k in 0..W {
        // Both samples in one 16-bit lane, for the narrow blocks too.
        let sum = |pair: [S; 2]| {
            let pair = u16::from_le_bytes(pair.map(|v| v.to_i16() as u8));
            ((pair & 255) + (pair >> 8)) as i16
        };
        sums[k] = 2 * (sum(top[k]) + sum(bottom[k]));
    }
}

/// Adds a row of [`cfl_8bit`] to `out`. Out of line on x86-64, as [`cfl_sums`].
#[cfg_attr(target_arch = "x86_64", inline(never))]
#[cfg_attr(not(target_arch = "x86_64"), inline(always))]
fn cfl_add<const W: usize, S: Sample>(out: &mut [S; W], sums: &[i16; W], average: i16, alpha: i16) {
    for k in 0..W {
        let scaled = alpha * (sums[k] - average);
        let scaled = (scaled + 32 - i16::from(scaled < 0)) >> 6;
        out[k] = S::from_i16((out[k].to_i16() + scaled).clamp(0, 255));
    }
}

/// The palette prediction process, from rows of color indices.
pub(super) fn palette<'a, S: Sample>(
    out: &mut Plane<S>,
    (x, y): (usize, usize),
    w: usize,
    rows: impl Iterator<Item = &'a [u8]>,
    colors: &[u16; 8],
) {
    let colors = colors.map(S::from_u16);
    for (i, row) in rows.enumerate() {
        let start = out.idx(x, y + i);
        for (px, &index) in out.data[start..][..w].iter_mut().zip(row) {
            *px = colors[usize::from(index & 7)];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CfL against the spec (§7.11.5), with all of the luma decoded or only part of it.
    #[test]
    fn cfl_matches_the_spec() {
        let mut seed = 5u32;
        let mut random = |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 8) % n
        };
        let (stride, rows) = (96, 96);
        let subs = [(0, 0), (1, 0), (1, 1)];
        for (tx, (sx, sy)) in (0..TX_WIDTH_LOG2.len()).flat_map(|tx| subs.map(|sub| (tx, sub))) {
            let (log2w, log2h) = (TX_WIDTH_LOG2[tx], TX_HEIGHT_LOG2[tx]);
            if log2w > 5 || log2h > 5 {
                continue;
            }
            let (w, h) = (1usize << log2w, 1usize << log2h);
            for round in 0..8 {
                let (x, y) = (8 + random(8) as usize, 4 + random(8) as usize);
                // The whole luma, or one ending inside the block.
                let luma_end = match round % 2 {
                    0 => (x + w + random(4) as usize, y + h + random(4) as usize),
                    _ => (
                        x + 1 + random(w as u32) as usize,
                        y + 1 + random(h as u32) as usize,
                    ),
                };
                let luma_end = (luma_end.0 << sx, luma_end.1 << sy);
                let alpha = if round < 2 {
                    16
                } else {
                    random(33) as i32 - 16
                };
                let mut planes: Vec<Plane<u8>> = (0..3)
                    .map(|_| Plane {
                        data: (0..stride * rows).map(|_| random(256) as u8).collect(),
                        stride,
                        x0: 0,
                        y0: 0,
                    })
                    .collect();
                let luma = |i: usize, j: usize| {
                    let ly = ((y + i) << sy).min(luma_end.1 - (1 << sy));
                    let lx = ((x + j) << sx).min(luma_end.0 - (1 << sx));
                    let sum: i32 = (0..=sy)
                        .flat_map(|dy| (0..=sx).map(move |dx| (ly + dy) * stride + lx + dx))
                        .map(|at| i32::from(planes[0].data[at]))
                        .sum();
                    sum << (3 - sx - sy)
                };
                let sum: i32 = (0..h)
                    .flat_map(|i| (0..w).map(move |j| (i, j)))
                    .map(|(i, j)| luma(i, j))
                    .sum();
                let avg = (sum + (1 << (log2w + log2h - 1))) >> (log2w + log2h);
                let mut want = planes[1].data.clone();
                for i in 0..h {
                    for j in 0..w {
                        let v = alpha * (luma(i, j) - avg);
                        let scaled = if v < 0 {
                            -((-v + 32) >> 6)
                        } else {
                            (v + 32) >> 6
                        };
                        let px = &mut want[(y + i) * stride + x + j];
                        *px = (i32::from(*px) + scaled).clamp(0, 255) as u8;
                    }
                }
                let cfl = Cfl {
                    plane: 1,
                    x: x as u16,
                    y: y as u16,
                    tx: tx as u8,
                    alpha: alpha as i8,
                    luma_end: (luma_end.0 as u32, luma_end.1 as u32),
                };
                Painter::new(8, (sx, sy)).cfl(&mut planes, &cfl);
                assert!(planes[1].data == want, "tx {tx} {sx}{sy} round {round}");
            }
        }
    }

    /// The 8-bit DC-only residual against the 10-bit one, whose `dc` is the same and whose sums
    /// are clamped to 1023 instead of 255.
    #[test]
    fn dc_only_8bit_matches_the_wide_sums() {
        let mut seed = 3u32;
        let mut random = |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 8) % n
        };
        let mut cases = 0;
        for tx in 0..TX_WIDTH_LOG2.len() {
            let (w, h) = (1usize << TX_WIDTH_LOG2[tx], 1usize << TX_HEIGHT_LOG2[tx]);
            for round in 0..16 {
                let coef = match round {
                    0 => i16::MIN,
                    1 => i16::MAX,
                    2 => 0,
                    _ => random(65536) as i16,
                };
                let stride = 64 + 8;
                let samples: Vec<u8> = (0..stride * (h + 1)).map(|_| random(256) as u8).collect();
                let r = Residual {
                    plane: 0,
                    x: 3,
                    y: 1,
                    tx: tx as u8,
                    tx_type: 0,
                    lossless: false,
                    narrow: true,
                    eob: 1,
                    rows: 1,
                    cols: 1,
                    count: 1,
                };
                let mut narrow = Painter::new(8, (0, 0));
                narrow.coefs_narrow[0] = coef;
                let mut planes = [Plane {
                    data: samples.clone(),
                    stride,
                    x0: 0,
                    y0: 0,
                }];
                narrow.residual(mc::corner(&mut planes[0], r.x.into(), r.y.into()), &r);
                let mut wide = Painter::new(10, (0, 0));
                wide.dequant[0] = i32::from(coef);
                let mut wide_planes = [Plane {
                    data: samples.iter().map(|&v| u16::from(v)).collect(),
                    stride,
                    x0: 0,
                    y0: 0,
                }];
                let r = Residual { narrow: false, ..r };
                wide.residual(mc::corner(&mut wide_planes[0], r.x.into(), r.y.into()), &r);
                let want: Vec<u8> = wide_planes[0]
                    .data
                    .iter()
                    .map(|&v| v.min(255) as u8)
                    .collect();
                assert_eq!(planes[0].data, want, "{w}x{h} {coef}");
                assert_eq!(narrow.coefs_narrow[0], 0);
                cases += 1;
            }
        }
        assert_eq!(cases, 16 * TX_WIDTH_LOG2.len());
    }
}
