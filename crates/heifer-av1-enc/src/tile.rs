//! Tile encoding: partitions, intra modes and coefficients of every block of a tile (AV1 §5.11).
//!
//! Each step mirrors the decoder's reading of the same syntax element (`heifer-av1-dec`'s
//! `decode.rs`): the same contexts, from the same neighbour state, and the same CDFs. Blocks are
//! predicted and reconstructed with the decoder's own functions, so the encoder's picture is the
//! decoder's.

use heifer_av1_dec::cdf_tables::Cdfs;
use heifer_av1_dec::predict::{self, DC_PRED, IntraBlock, Plane, Scratch};
use heifer_av1_dec::spec_tables::{
    AC_QLOOKUP, ADJUSTED_TX_SIZE, COEFF_BASE_CTX_OFFSET, COEFF_BASE_POS_CTX_OFFSET, DC_QLOOKUP,
    DEFAULT_SCAN_4X4, DEFAULT_SCAN_4X8, DEFAULT_SCAN_4X16, DEFAULT_SCAN_8X4, DEFAULT_SCAN_8X8,
    DEFAULT_SCAN_8X16, DEFAULT_SCAN_8X32, DEFAULT_SCAN_16X4, DEFAULT_SCAN_16X8, DEFAULT_SCAN_16X16,
    DEFAULT_SCAN_16X32, DEFAULT_SCAN_32X8, DEFAULT_SCAN_32X16, DEFAULT_SCAN_32X32,
    INTRA_MODE_CONTEXT, MAX_TX_SIZE_RECT, MI_HEIGHT_LOG2, MI_WIDTH_LOG2, MODE_TO_TXFM,
    NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE, PARTITION_SUBSIZE, SUBSAMPLED_SIZE,
    TRANSFORM_ROW_SHIFT, TX_HEIGHT, TX_HEIGHT_LOG2, TX_SIZE_SQR, TX_SIZE_SQR_UP,
    TX_TYPE_IN_SET_INTRA, TX_TYPE_INTRA_INV_SET1, TX_TYPE_INTRA_INV_SET2, TX_WIDTH, TX_WIDTH_LOG2,
};
use heifer_av1_dec::transform::{DCT_DCT, inverse_2d_into};

use crate::symbol::SymbolEncoder;
use crate::transform::Forward;

pub(crate) const BLOCK_8X8: usize = 3;
pub(crate) const BLOCK_64X64: usize = 12;

const PARTITION_NONE: usize = 0;
const PARTITION_HORZ: usize = 1;
const PARTITION_VERT: usize = 2;
const PARTITION_SPLIT: usize = 3;
const PARTITION_HORZ_A: usize = 4;
const PARTITION_HORZ_B: usize = 5;
const PARTITION_VERT_A: usize = 6;
const PARTITION_VERT_B: usize = 7;
const PARTITION_HORZ_4: usize = 8;
const PARTITION_VERT_4: usize = 9;

const TX_16X32: usize = 9;
const TX_32X16: usize = 10;
const TX_16X64: usize = 17;
const TX_64X16: usize = 18;

const TX_CLASS_2D: usize = 0;
const TX_CLASS_HORIZ: usize = 1;
const TX_CLASS_VERT: usize = 2;

/// State shared by the tiles of a frame: the source, the reconstruction and the mode info.
pub(crate) struct FrameState {
    pub(crate) mi_rows: usize,
    pub(crate) mi_cols: usize,
    pub(crate) mi_stride: usize,
    pub(crate) sub_x: usize,
    pub(crate) sub_y: usize,
    pub(crate) num_planes: usize,
    pub(crate) bit_depth: u32,
    pub(crate) base_q_idx: u8,
    pub(crate) reduced_tx_set: bool,
    pub(crate) edge_filter: bool,
    /// The source picture, padded like `planes` by repeating its last column and row.
    pub(crate) source: Vec<Plane>,
    /// The reconstruction.
    pub(crate) planes: Vec<Plane>,
    pub(crate) mi_sizes: Vec<u8>,
    pub(crate) y_modes: Vec<u8>,
    pub(crate) uv_modes: Vec<u8>,
    pub(crate) skips: Vec<bool>,
    /// Block size targeted by the partitioning.
    pub(crate) block_size: usize,
}

impl FrameState {
    pub(crate) fn mi(&self, row: usize, col: usize) -> usize {
        row * self.mi_stride + col
    }

    fn sub(&self, plane: usize) -> (usize, usize) {
        if plane > 0 {
            (self.sub_x, self.sub_y)
        } else {
            (0, 0)
        }
    }
}

/// The block being coded.
#[derive(Default, Clone)]
struct Block {
    row: usize,
    col: usize,
    size: usize,
    bw4: usize,
    bh4: usize,
    has_chroma: bool,
    avail_u: bool,
    avail_l: bool,
    avail_u_chroma: bool,
    avail_l_chroma: bool,
    y_mode: u8,
    uv_mode: u8,
    tx_size: usize,
}

/// A transform block whose levels are chosen, ready to be written.
struct TxBlock {
    plane: usize,
    start_x: usize,
    start_y: usize,
    tx: usize,
    tx_type: u8,
    eob: usize,
    /// Signed levels, `min(w, 32)` by `min(h, 32)`, row by row.
    levels: Vec<i32>,
}

pub(crate) struct TileEncoder<'f> {
    f: &'f mut FrameState,
    enc: SymbolEncoder,
    cdf: Box<Cdfs>,
    row_start: usize,
    row_end: usize,
    col_start: usize,
    col_end: usize,
    above_level: [Vec<u8>; 3],
    above_dc: [Vec<u8>; 3],
    left_level: [Vec<u8>; 3],
    left_dc: [Vec<u8>; 3],
    /// `BlockDecoded`, offset by one so that index 0 is the spec's -1.
    block_decoded: [[[bool; 34]; 34]; 3],
    b: Block,
    scratch: Box<Scratch>,
    fwd: &'f mut Forward,
}

fn q_ctx(base_q_idx: u8) -> usize {
    match base_q_idx {
        0..=20 => 0,
        21..=60 => 1,
        61..=120 => 2,
        _ => 3,
    }
}

fn tx_class(tx_type: u8) -> usize {
    match tx_type {
        10 | 12 | 14 => TX_CLASS_VERT,
        11 | 13 | 15 => TX_CLASS_HORIZ,
        _ => TX_CLASS_2D,
    }
}

/// The scan of a transform block (DCT_DCT and the other 2D classes).
fn scan(tx: usize) -> &'static [u16] {
    if tx == TX_16X64 {
        return &DEFAULT_SCAN_16X32;
    }
    if tx == TX_64X16 {
        return &DEFAULT_SCAN_32X16;
    }
    if TX_SIZE_SQR_UP[tx] == 4 {
        return &DEFAULT_SCAN_32X32;
    }
    match tx {
        0 => &DEFAULT_SCAN_4X4,
        5 => &DEFAULT_SCAN_4X8,
        6 => &DEFAULT_SCAN_8X4,
        1 => &DEFAULT_SCAN_8X8,
        7 => &DEFAULT_SCAN_8X16,
        8 => &DEFAULT_SCAN_16X8,
        2 => &DEFAULT_SCAN_16X16,
        9 => &DEFAULT_SCAN_16X32,
        10 => &DEFAULT_SCAN_32X16,
        13 => &DEFAULT_SCAN_4X16,
        14 => &DEFAULT_SCAN_16X4,
        15 => &DEFAULT_SCAN_8X32,
        16 => &DEFAULT_SCAN_32X8,
        _ => &DEFAULT_SCAN_32X32,
    }
}

impl<'f> TileEncoder<'f> {
    pub(crate) fn new(
        f: &'f mut FrameState,
        fwd: &'f mut Forward,
        rows: (usize, usize),
        cols: (usize, usize),
    ) -> Self {
        let above = f.mi_cols.next_multiple_of(32) + 32;
        let left = f.mi_rows.next_multiple_of(32) + 32;
        Self {
            enc: SymbolEncoder::new(false),
            cdf: Cdfs::new(q_ctx(f.base_q_idx)),
            row_start: rows.0,
            row_end: rows.1,
            col_start: cols.0,
            col_end: cols.1,
            above_level: std::array::from_fn(|_| vec![0; above]),
            above_dc: std::array::from_fn(|_| vec![0; above]),
            left_level: std::array::from_fn(|_| vec![0; left]),
            left_dc: std::array::from_fn(|_| vec![0; left]),
            block_decoded: [[[false; 34]; 34]; 3],
            b: Block::default(),
            scratch: Scratch::new(),
            fwd,
            f,
        }
    }

    fn is_inside(&self, row: isize, col: isize) -> bool {
        col >= self.col_start as isize
            && col < self.col_end as isize
            && row >= self.row_start as isize
            && row < self.row_end as isize
    }

    /// `decode_tile()`'s inverse; returns the tile data.
    pub(crate) fn encode(mut self) -> Vec<u8> {
        for r in (self.row_start..self.row_end).step_by(16) {
            for p in 0..3 {
                self.left_level[p].fill(0);
                self.left_dc[p].fill(0);
            }
            for c in (self.col_start..self.col_end).step_by(16) {
                self.clear_block_decoded_flags(r, c);
                self.encode_partition(r, c, BLOCK_64X64);
            }
        }
        self.enc.finish()
    }

    fn clear_block_decoded_flags(&mut self, r: usize, c: usize) {
        let sb4 = 16;
        for plane in 0..self.f.num_planes {
            let (sx, sy) = self.f.sub(plane);
            let sb_w4 = ((self.col_end - c) >> sx) as isize;
            let sb_h4 = ((self.row_end - r) >> sy) as isize;
            let flags = &mut self.block_decoded[plane];
            for y in -1..=(sb4 >> sy) as isize {
                for x in -1..=(sb4 >> sx) as isize {
                    flags[(y + 1) as usize][(x + 1) as usize] =
                        (y < 0 && x < sb_w4) || (x < 0 && y < sb_h4);
                }
            }
            flags[(sb4 >> sy) + 1][0] = false;
        }
    }

    fn encode_partition(&mut self, r: usize, c: usize, bsize: usize) {
        let f = &*self.f;
        if r >= f.mi_rows || c >= f.mi_cols {
            return;
        }
        let avail_u = self.is_inside(r as isize - 1, c as isize);
        let avail_l = self.is_inside(r as isize, c as isize - 1);
        let num4x4 = usize::from(NUM_4X4_BLOCKS_WIDE[bsize]);
        let half = num4x4 >> 1;
        let has_rows = r + half < f.mi_rows;
        let has_cols = c + half < f.mi_cols;
        let partition = if bsize > f.block_size || !has_rows || !has_cols {
            PARTITION_SPLIT
        } else {
            PARTITION_NONE
        };
        if bsize >= BLOCK_8X8 {
            let bsl = MI_WIDTH_LOG2[bsize];
            let above = avail_u && MI_WIDTH_LOG2[usize::from(f.mi_sizes[f.mi(r - 1, c)])] < bsl;
            let left = avail_l && MI_HEIGHT_LOG2[usize::from(f.mi_sizes[f.mi(r, c - 1)])] < bsl;
            let ctx = usize::from(left) * 2 + usize::from(above);
            if has_rows && has_cols {
                let p = partition;
                match bsl {
                    1 => self.enc.symbol(&mut self.cdf.partition_w8[ctx], p),
                    2 => self.enc.symbol(&mut self.cdf.partition_w16[ctx], p),
                    3 => self.enc.symbol(&mut self.cdf.partition_w32[ctx], p),
                    4 => self.enc.symbol(&mut self.cdf.partition_w64[ctx], p),
                    _ => self.enc.symbol(&mut self.cdf.partition_w128[ctx], p),
                }
            } else if has_cols || has_rows {
                let p: &[u16] = match bsl {
                    1 => &self.cdf.partition_w8[ctx],
                    2 => &self.cdf.partition_w16[ctx],
                    3 => &self.cdf.partition_w32[ctx],
                    4 => &self.cdf.partition_w64[ctx],
                    _ => &self.cdf.partition_w128[ctx],
                };
                let prob = |i: usize| i32::from(p[i]) - i32::from(p[i - 1]);
                let mut psum = if has_cols {
                    prob(PARTITION_VERT)
                        + prob(PARTITION_SPLIT)
                        + prob(PARTITION_HORZ_A)
                        + prob(PARTITION_VERT_A)
                        + prob(PARTITION_VERT_B)
                } else {
                    prob(PARTITION_HORZ)
                        + prob(PARTITION_SPLIT)
                        + prob(PARTITION_HORZ_A)
                        + prob(PARTITION_HORZ_B)
                        + prob(PARTITION_VERT_A)
                };
                // Only 128×128 blocks lack the 4-way partitions; superblocks are 64×64 here.
                psum += prob(if has_cols {
                    PARTITION_VERT_4
                } else {
                    PARTITION_HORZ_4
                });
                let cdf = [((1 << 15) - psum) as u16, 1 << 15, 0];
                self.enc
                    .symbol_fixed(&cdf, usize::from(partition == PARTITION_SPLIT));
            }
        }
        let sub = usize::from(PARTITION_SUBSIZE[partition][bsize]);
        match partition {
            PARTITION_NONE => self.encode_block(r, c, sub),
            _ => {
                self.encode_partition(r, c, sub);
                self.encode_partition(r, c + half, sub);
                self.encode_partition(r + half, c, sub);
                self.encode_partition(r + half, c + half, sub);
            }
        }
    }

    fn encode_block(&mut self, r: usize, c: usize, size: usize) {
        let (sx, sy) = (self.f.sub_x, self.f.sub_y);
        let bw4 = usize::from(NUM_4X4_BLOCKS_WIDE[size]);
        let bh4 = usize::from(NUM_4X4_BLOCKS_HIGH[size]);
        let has_chroma = !((bh4 == 1 && sy == 1 && r & 1 == 0)
            || (bw4 == 1 && sx == 1 && c & 1 == 0))
            && self.f.num_planes > 1;
        let avail_u = self.is_inside(r as isize - 1, c as isize);
        let avail_l = self.is_inside(r as isize, c as isize - 1);
        let (mut avail_u_chroma, mut avail_l_chroma) = (avail_u, avail_l);
        if has_chroma {
            if sy == 1 && bh4 == 1 {
                avail_u_chroma = self.is_inside(r as isize - 2, c as isize);
            }
            if sx == 1 && bw4 == 1 {
                avail_l_chroma = self.is_inside(r as isize, c as isize - 2);
            }
        } else {
            (avail_u_chroma, avail_l_chroma) = (false, false);
        }
        self.b = Block {
            row: r,
            col: c,
            size,
            bw4,
            bh4,
            has_chroma,
            avail_u,
            avail_l,
            avail_u_chroma,
            avail_l_chroma,
            y_mode: DC_PRED,
            uv_mode: DC_PRED,
            tx_size: usize::from(MAX_TX_SIZE_RECT[size]),
        };

        // Choose the levels, reconstructing as the decoder will.
        let txbs = self.analyse();
        let skip = txbs.iter().all(|t| t.eob == 0);

        // intra_frame_mode_info()
        let f = &*self.f;
        let mut ctx = 0;
        if avail_u {
            ctx += usize::from(f.skips[f.mi(r - 1, c)]);
        }
        if avail_l {
            ctx += usize::from(f.skips[f.mi(r, c - 1)]);
        }
        self.enc.symbol(&mut self.cdf.skip[ctx], usize::from(skip));
        let above = if avail_u {
            f.y_modes[f.mi(r - 1, c)]
        } else {
            DC_PRED
        };
        let left = if avail_l {
            f.y_modes[f.mi(r, c - 1)]
        } else {
            DC_PRED
        };
        let above = usize::from(INTRA_MODE_CONTEXT[usize::from(above)]);
        let left = usize::from(INTRA_MODE_CONTEXT[usize::from(left)]);
        let y_mode = self.b.y_mode;
        self.enc.symbol(
            &mut self.cdf.intra_frame_y_mode[above][left],
            usize::from(y_mode),
        );
        if has_chroma {
            let bw = 4 * bw4;
            let bh = 4 * bh4;
            let uv = usize::from(self.b.uv_mode);
            if bw.max(bh) <= 32 {
                self.enc
                    .symbol(&mut self.cdf.uv_mode_cfl_allowed[usize::from(y_mode)], uv);
            } else {
                self.enc.symbol(
                    &mut self.cdf.uv_mode_cfl_not_allowed[usize::from(y_mode)],
                    uv,
                );
            }
        }

        for row in r..r + bh4 {
            let i = self.f.mi(row, c);
            self.f.y_modes[i..i + bw4].fill(y_mode);
            if has_chroma {
                self.f.uv_modes[i..i + bw4].fill(self.b.uv_mode);
            }
        }
        if skip {
            self.reset_block_context();
        } else {
            for t in &txbs {
                self.write_coeffs(t);
            }
        }
        for row in r..r + bh4 {
            let i = self.f.mi(row, c);
            self.f.skips[i..i + bw4].fill(skip);
            self.f.mi_sizes[i..i + bw4].fill(size as u8);
        }
    }

    fn reset_block_context(&mut self) {
        let b = &self.b;
        for plane in 0..1 + 2 * usize::from(b.has_chroma) {
            let (sx, sy) = self.f.sub(plane);
            for i in b.col >> sx..(b.col + b.bw4) >> sx {
                self.above_level[plane][i] = 0;
                self.above_dc[plane][i] = 0;
            }
            for i in b.row >> sy..(b.row + b.bh4) >> sy {
                self.left_level[plane][i] = 0;
                self.left_dc[plane][i] = 0;
            }
        }
    }

    /// `get_plane_residual_size()`.
    fn residual_size(&self, size: usize, plane: usize) -> usize {
        let (sx, sy) = self.f.sub(plane);
        usize::from(SUBSAMPLED_SIZE[size][sx][sy])
    }

    /// `get_tx_size()`.
    fn plane_tx_size(&self, plane: usize) -> usize {
        if plane == 0 {
            return self.b.tx_size;
        }
        let uv = usize::from(MAX_TX_SIZE_RECT[self.residual_size(self.b.size, plane)]);
        if TX_WIDTH[uv] == 64 || TX_HEIGHT[uv] == 64 {
            if TX_WIDTH[uv] == 16 {
                return TX_16X32;
            }
            if TX_HEIGHT[uv] == 16 {
                return TX_32X16;
            }
            return 3; // TX_32X32
        }
        uv
    }

    /// The transform blocks of the block in `residual()` order: each predicted, its levels
    /// chosen, then reconstructed.
    fn analyse(&mut self) -> Vec<TxBlock> {
        let mut out = Vec::new();
        let size = self.b.size;
        let bw = 4 * self.b.bw4;
        let bh = 4 * self.b.bh4;
        let width_chunks = (bw >> 6).max(1);
        let height_chunks = (bh >> 6).max(1);
        let size_chunk = if width_chunks > 1 || height_chunks > 1 {
            BLOCK_64X64
        } else {
            size
        };
        for chunk_y in 0..height_chunks {
            for chunk_x in 0..width_chunks {
                for plane in 0..1 + 2 * usize::from(self.b.has_chroma) {
                    let tx = self.plane_tx_size(plane);
                    let step_x = usize::from(TX_WIDTH[tx]) >> 2;
                    let step_y = usize::from(TX_HEIGHT[tx]) >> 2;
                    let plane_size = self.residual_size(size_chunk, plane);
                    let num4x4_w = usize::from(NUM_4X4_BLOCKS_WIDE[plane_size]);
                    let num4x4_h = usize::from(NUM_4X4_BLOCKS_HIGH[plane_size]);
                    let (sx, sy) = self.f.sub(plane);
                    let base_x = (self.b.col >> sx) * 4;
                    let base_y = (self.b.row >> sy) * 4;
                    for y in (0..num4x4_h).step_by(step_y) {
                        for x in (0..num4x4_w).step_by(step_x) {
                            if let Some(t) = self.transform_block(
                                plane,
                                base_x,
                                base_y,
                                tx,
                                x + ((chunk_x << 4) >> sx),
                                y + ((chunk_y << 4) >> sy),
                            ) {
                                out.push(t);
                            }
                        }
                    }
                }
            }
        }
        out
    }

    fn transform_block(
        &mut self,
        plane: usize,
        base_x: usize,
        base_y: usize,
        tx: usize,
        x: usize,
        y: usize,
    ) -> Option<TxBlock> {
        let start_x = base_x + 4 * x;
        let start_y = base_y + 4 * y;
        let (sx, sy) = self.f.sub(plane);
        let row = (start_y << sy) >> 2;
        let col = (start_x << sx) >> 2;
        let (sub_row, sub_col) = ((row & 15) >> sy, (col & 15) >> sx);
        let step_x = usize::from(TX_WIDTH[tx]) >> 2;
        let step_y = usize::from(TX_HEIGHT[tx]) >> 2;
        let max_x = (self.f.mi_cols * 4) >> sx;
        let max_y = (self.f.mi_rows * 4) >> sy;
        if start_x >= max_x || start_y >= max_y {
            return None;
        }
        self.predict(plane, start_x, start_y, tx, x, y, max_x, max_y);
        let tx_type = if plane == 0 {
            DCT_DCT
        } else {
            self.chroma_tx_type(tx)
        };
        let t = self.quantize(plane, start_x, start_y, tx, tx_type);
        if t.eob > 0 {
            self.reconstruct(&t);
        }
        for row in &mut self.block_decoded[plane][sub_row + 1..sub_row + 1 + step_y] {
            row[sub_col + 1..sub_col + 1 + step_x].fill(true);
        }
        Some(t)
    }

    #[allow(clippy::too_many_arguments)] // the decoder's `predict()` arguments
    fn predict(
        &mut self,
        plane: usize,
        start_x: usize,
        start_y: usize,
        tx: usize,
        x: usize,
        y: usize,
        max_x: usize,
        max_y: usize,
    ) {
        let b = &self.b;
        let mode = if plane == 0 { b.y_mode } else { b.uv_mode };
        let (sx, sy) = self.f.sub(plane);
        let (sub_row, sub_col) = (
            (((start_y << sy) >> 2) & 15) >> sy,
            (((start_x << sx) >> 2) & 15) >> sx,
        );
        let step_x = usize::from(TX_WIDTH[tx]) >> 2;
        let step_y = usize::from(TX_HEIGHT[tx]) >> 2;
        let flags = &self.block_decoded[plane];
        let intra = IntraBlock {
            x: start_x,
            y: start_y,
            log2w: u32::from(TX_WIDTH_LOG2[tx]),
            log2h: u32::from(TX_HEIGHT_LOG2[tx]),
            have_left: (if plane == 0 {
                b.avail_l
            } else {
                b.avail_l_chroma
            }) || x > 0,
            have_above: (if plane == 0 {
                b.avail_u
            } else {
                b.avail_u_chroma
            }) || y > 0,
            have_above_right: flags[sub_row][sub_col + step_x + 1],
            have_below_left: flags[sub_row + step_y + 1][sub_col],
            mode,
            angle_delta: 0,
            filter_intra_mode: None,
            edge_filter: self.f.edge_filter,
            smooth_neighbour: false,
            max_x: max_x - 1,
            max_y: max_y - 1,
            bit_depth: self.f.bit_depth,
        };
        predict::predict_intra(&mut self.f.planes[plane], &intra, &mut self.scratch);
    }

    /// `get_tx_set()` of an intra block.
    fn tx_set(&self, tx: usize) -> usize {
        let (sqr, sqr_up) = (TX_SIZE_SQR[tx], TX_SIZE_SQR_UP[tx]);
        if sqr_up >= 3 {
            0
        } else if self.f.reduced_tx_set || sqr == 2 {
            2
        } else {
            1
        }
    }

    /// `compute_tx_type()` of a chroma block.
    fn chroma_tx_type(&self, tx: usize) -> u8 {
        if TX_SIZE_SQR_UP[tx] > 3 {
            return DCT_DCT;
        }
        let tx_type = MODE_TO_TXFM[usize::from(self.b.uv_mode)];
        if TX_TYPE_IN_SET_INTRA[self.tx_set(tx)][usize::from(tx_type)] == 1 {
            tx_type
        } else {
            DCT_DCT
        }
    }

    /// The `dc_q`, `ac_q` and shift of the dequantization of a transform block.
    fn quantizer(&self, tx: usize) -> (u32, u32, u32) {
        let table = ((self.f.bit_depth - 8) >> 1) as usize;
        let q = usize::from(self.f.base_q_idx);
        (
            u32::from(DC_QLOOKUP[table][q]),
            u32::from(AC_QLOOKUP[table][q]),
            match tx {
                3 | 9 | 10 | 17 | 18 => 1,
                4 | 11 | 12 => 2,
                _ => 0,
            },
        )
    }

    /// Transforms and quantizes the residual of a predicted transform block.
    fn quantize(
        &mut self,
        plane: usize,
        start_x: usize,
        start_y: usize,
        tx: usize,
        tx_type: u8,
    ) -> TxBlock {
        let (w, h) = (usize::from(TX_WIDTH[tx]), usize::from(TX_HEIGHT[tx]));
        let (tw, th) = (w.min(32), h.min(32));
        let src = &self.f.source[plane];
        let rec = &self.f.planes[plane];
        let mut residual = vec![0i32; w * h];
        for i in 0..h {
            for j in 0..w {
                residual[i * w + j] =
                    src.at(start_x + j, start_y + i) - rec.at(start_x + j, start_y + i);
            }
        }
        let mut coeffs = vec![0f64; tw * th];
        self.fwd.transform(tx, tx_type, &residual, &mut coeffs);
        let (dc_q, ac_q, shift) = self.quantizer(tx);
        let mut levels = vec![0i32; tw * th];
        for (pos, (&c, l)) in coeffs.iter().zip(&mut levels).enumerate() {
            let step = f64::from(if pos == 0 { dc_q } else { ac_q }) / f64::from(1 << shift);
            // A dead zone: rounding down more often saves bits for little distortion.
            let level = (c.abs() / step + 0.4).floor().min(f64::from(1 << 19));
            *l = if c < 0.0 { -level } else { level } as i32;
        }
        let scan = scan(tx);
        let eob = scan
            .iter()
            .rposition(|&pos| levels[usize::from(pos)] != 0)
            .map_or(0, |i| i + 1);
        TxBlock {
            plane,
            start_x,
            start_y,
            tx,
            tx_type,
            eob,
            levels,
        }
    }

    /// The decoder's reconstruct process for the levels of `t`.
    fn reconstruct(&mut self, t: &TxBlock) {
        let tx = t.tx;
        let bd = self.f.bit_depth;
        let (log2w, log2h) = (u32::from(TX_WIDTH_LOG2[tx]), u32::from(TX_HEIGHT_LOG2[tx]));
        let (w, h) = (1usize << log2w, 1usize << log2h);
        let th = h.min(32);
        let max = (1 << bd) - 1;
        let (dc_q, ac_q, shift) = self.quantizer(tx);
        let limit = 1i32 << (7 + bd);
        let dequant: Vec<i32> = t
            .levels
            .iter()
            .enumerate()
            .map(|(pos, &l)| {
                let step = if pos == 0 { dc_q } else { ac_q };
                let value = ((l.unsigned_abs().wrapping_mul(step) & 0xFF_FFFF) >> shift) as i32;
                if l < 0 {
                    (-value).max(-limit)
                } else {
                    value.min(limit - 1)
                }
            })
            .collect();
        let out = &mut self.f.planes[t.plane];
        if t.eob == 1 && t.tx_type == DCT_DCT {
            // The decoder's DC-only path.
            let mut dc = i64::from(dequant[0]);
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
            for i in 0..h {
                for j in 0..w {
                    let v = out.at(t.start_x + j, t.start_y + i);
                    out.set(t.start_x + j, t.start_y + i, (v + dc).clamp(0, max));
                }
            }
            return;
        }
        let mut residual = vec![0; w * h];
        inverse_2d_into(
            &dequant,
            th,
            log2w,
            log2h,
            t.tx_type,
            false,
            u32::from(TRANSFORM_ROW_SHIFT[tx]),
            bd,
            &mut residual,
        );
        for i in 0..h {
            for j in 0..w {
                let v = out.at(t.start_x + j, t.start_y + i);
                out.set(
                    t.start_x + j,
                    t.start_y + i,
                    (v + residual[i * w + j]).clamp(0, max),
                );
            }
        }
    }

    fn all_zero_ctx(&self, plane: usize, tx: usize, x4: usize, y4: usize) -> usize {
        let (w4, h4) = (
            usize::from(TX_WIDTH[tx]) >> 2,
            usize::from(TX_HEIGHT[tx]) >> 2,
        );
        let (sx, sy) = self.f.sub(plane);
        let (max_x4, max_y4) = (self.f.mi_cols >> sx, self.f.mi_rows >> sy);
        let (w, h) = (usize::from(TX_WIDTH[tx]), usize::from(TX_HEIGHT[tx]));
        let bsize = self.residual_size(self.b.size, plane);
        let bw = 4 * usize::from(NUM_4X4_BLOCKS_WIDE[bsize]);
        let bh = 4 * usize::from(NUM_4X4_BLOCKS_HIGH[bsize]);
        let above = (x4..x4 + w4).filter(|&x| x < max_x4);
        let left = (y4..y4 + h4).filter(|&y| y < max_y4);
        if plane == 0 {
            let top = above.map(|x| self.above_level[0][x]).max().unwrap_or(0);
            let left = left.map(|y| self.left_level[0][y]).max().unwrap_or(0);
            if bw == w && bh == h {
                0
            } else if top == 0 && left == 0 {
                1
            } else if top == 0 || left == 0 {
                2 + usize::from(top.max(left) > 3)
            } else if top.max(left) <= 3 {
                4
            } else if top.min(left) <= 3 {
                5
            } else {
                6
            }
        } else {
            let a = above.fold(0, |acc, x| {
                acc | self.above_level[plane][x] | self.above_dc[plane][x]
            });
            let l = left.fold(0, |acc, y| {
                acc | self.left_level[plane][y] | self.left_dc[plane][y]
            });
            7 + usize::from(a != 0) + usize::from(l != 0) + if bw * bh > w * h { 3 } else { 0 }
        }
    }

    fn dc_sign_ctx(&self, plane: usize, tx: usize, x4: usize, y4: usize) -> usize {
        let (w4, h4) = (
            usize::from(TX_WIDTH[tx]) >> 2,
            usize::from(TX_HEIGHT[tx]) >> 2,
        );
        let (sx, sy) = self.f.sub(plane);
        let (max_x4, max_y4) = (self.f.mi_cols >> sx, self.f.mi_rows >> sy);
        let weight = |s: u8| match s {
            1 => -1,
            2 => 1,
            _ => 0,
        };
        let dc_sign: i32 = (x4..x4 + w4)
            .filter(|&x| x < max_x4)
            .map(|x| weight(self.above_dc[plane][x]))
            .chain(
                (y4..y4 + h4)
                    .filter(|&y| y < max_y4)
                    .map(|y| weight(self.left_dc[plane][y])),
            )
            .sum();
        match dc_sign {
            ..0 => 1,
            0 => 0,
            _ => 2,
        }
    }

    /// `coeffs()`'s inverse.
    fn write_coeffs(&mut self, t: &TxBlock) {
        let (plane, tx) = (t.plane, t.tx);
        let (x4, y4) = (t.start_x >> 2, t.start_y >> 2);
        let (w4, h4) = (
            usize::from(TX_WIDTH[tx]) >> 2,
            usize::from(TX_HEIGHT[tx]) >> 2,
        );
        let tx_ctx = usize::from(TX_SIZE_SQR[tx] + TX_SIZE_SQR_UP[tx]).div_ceil(2);
        let ptype = usize::from(plane > 0);
        let ctx = self.all_zero_ctx(plane, tx, x4, y4);
        self.enc
            .symbol(&mut self.cdf.txb_skip[tx_ctx][ctx], usize::from(t.eob == 0));
        let mut cul_level = 0u32;
        let mut dc_category = 0u8;
        if t.eob > 0 {
            if plane == 0 {
                self.write_tx_type(tx, t.tx_type);
            }
            let class = tx_class(t.tx_type);
            let scan = &scan(tx)[..t.eob];
            let multisize = u32::from(TX_WIDTH_LOG2[tx].min(5) + TX_HEIGHT_LOG2[tx].min(5)) - 4;
            let ctx = usize::from(class != TX_CLASS_2D);
            let eob = t.eob;
            let eob_pt = if eob <= 2 {
                eob
            } else {
                (eob - 1).ilog2() as usize + 2
            };
            let s = eob_pt - 1;
            let c = &mut self.cdf;
            match multisize {
                0 => self.enc.symbol(&mut c.eob_pt_16[ptype][ctx], s),
                1 => self.enc.symbol(&mut c.eob_pt_32[ptype][ctx], s),
                2 => self.enc.symbol(&mut c.eob_pt_64[ptype][ctx], s),
                3 => self.enc.symbol(&mut c.eob_pt_128[ptype][ctx], s),
                4 => self.enc.symbol(&mut c.eob_pt_256[ptype][ctx], s),
                5 => self.enc.symbol(&mut c.eob_pt_512[ptype], s),
                _ => self.enc.symbol(&mut c.eob_pt_1024[ptype], s),
            }
            if eob_pt >= 3 {
                let extra = eob - ((1 << (eob_pt - 2)) + 1);
                self.enc.symbol(
                    &mut c.eob_extra[tx_ctx][ptype][eob_pt - 3],
                    extra >> (eob_pt - 3) & 1,
                );
                for i in 1..eob_pt - 2 {
                    self.enc.bool(extra >> (eob_pt - 3 - i) & 1 == 1);
                }
            }
            let bwl = u32::from(TX_WIDTH_LOG2[usize::from(ADJUSTED_TX_SIZE[tx])]);
            let txh = 1usize << TX_HEIGHT_LOG2[usize::from(ADJUSTED_TX_SIZE[tx])];
            let txw = 1usize << bwl;
            // Levels coded so far, capped at 15, with room for the neighbours past the edges.
            let stride = txw + 4;
            let mut coded = vec![0u8; stride * (txh + 4)];
            let abs = |pos: usize| t.levels[pos].unsigned_abs();
            let eob_ctx = {
                let area = txh * txw;
                let c = eob - 1;
                if c == 0 {
                    0
                } else if c <= area / 8 {
                    1
                } else if c <= area / 4 {
                    2
                } else {
                    3
                }
            };
            for (i, &pos) in scan.iter().enumerate().rev() {
                let p = usize::from(pos);
                let (row, col) = (p >> bwl, p & (txw - 1));
                let level = abs(p).min(15);
                let at = |r: usize, c: usize| u32::from(coded[(row + r) * stride + col + c]);
                let (close, far, first) = match class {
                    TX_CLASS_2D => (
                        [(0, 1), (1, 0), (1, 1)],
                        [(0, 2), (2, 0)],
                        row < 2 && col < 2,
                    ),
                    TX_CLASS_HORIZ => ([(0, 1), (1, 0), (0, 2)], [(0, 3), (0, 4)], col == 0),
                    _ => ([(0, 1), (1, 0), (2, 0)], [(3, 0), (4, 0)], row == 0),
                };
                if i == eob - 1 {
                    self.enc.symbol(
                        &mut c.coeff_base_eob[tx_ctx][ptype][eob_ctx],
                        level.min(3) as usize - 1,
                    );
                } else {
                    let mag: u32 = close
                        .iter()
                        .chain(&far)
                        .map(|&(r, c)| at(r, c).min(3))
                        .sum();
                    let ctx = ((mag + 1) >> 1).min(4) as usize;
                    let ctx = match class {
                        TX_CLASS_2D if p == 0 => 0,
                        TX_CLASS_2D => {
                            ctx + usize::from(COEFF_BASE_CTX_OFFSET[tx][row.min(4)][col.min(4)])
                        }
                        TX_CLASS_HORIZ => ctx + usize::from(COEFF_BASE_POS_CTX_OFFSET[col.min(2)]),
                        _ => ctx + usize::from(COEFF_BASE_POS_CTX_OFFSET[row.min(2)]),
                    };
                    self.enc
                        .symbol(&mut c.coeff_base[tx_ctx][ptype][ctx], level.min(3) as usize);
                }
                if level > 2 {
                    let mag: u32 = close.iter().map(|&(r, c)| at(r, c)).sum();
                    let mag = ((mag + 1) >> 1).min(6) as usize;
                    let ctx = match (p, first) {
                        (0, _) => mag,
                        (_, true) => mag + 7,
                        _ => mag + 14,
                    };
                    let cdf = &mut c.coeff_br[tx_ctx.min(3)][ptype][ctx];
                    let mut rest = level - 3;
                    for _ in 0..4 {
                        let br = rest.min(3);
                        self.enc.symbol(cdf, br as usize);
                        rest -= br;
                        if br < 3 {
                            break;
                        }
                    }
                }
                coded[row * stride + col] = level as u8;
            }
            let dc_ctx = self.dc_sign_ctx(plane, tx, x4, y4);
            for &pos in scan {
                let p = usize::from(pos);
                let v = t.levels[p];
                if v == 0 {
                    continue;
                }
                let q = v.unsigned_abs();
                if p == 0 {
                    self.enc
                        .symbol(&mut self.cdf.dc_sign[ptype][dc_ctx], usize::from(v < 0));
                    dc_category = if v < 0 { 1 } else { 2 };
                } else {
                    self.enc.bool(v < 0);
                }
                if q > 14 {
                    // Exp-Golomb of q - 14.
                    let x = q - 14;
                    let length = 32 - x.leading_zeros();
                    for _ in 1..length {
                        self.enc.bool(false);
                    }
                    self.enc.bool(true);
                    self.enc.literal(length - 1, x);
                }
                cul_level += q;
            }
            cul_level = cul_level.min(63);
        }
        self.above_level[plane][x4..x4 + w4].fill(cul_level as u8);
        self.above_dc[plane][x4..x4 + w4].fill(dc_category);
        self.left_level[plane][y4..y4 + h4].fill(cul_level as u8);
        self.left_dc[plane][y4..y4 + h4].fill(dc_category);
    }

    /// The luma transform type of `transform_type()`.
    fn write_tx_type(&mut self, tx: usize, tx_type: u8) {
        let set = self.tx_set(tx);
        if set == 0 || self.f.base_q_idx == 0 {
            return;
        }
        let (sqr, dir) = (usize::from(TX_SIZE_SQR[tx]), usize::from(self.b.y_mode));
        if set == 1 {
            let s = TX_TYPE_INTRA_INV_SET1.iter().position(|&t| t == tx_type);
            let s = s.expect("transform type in set 1");
            self.enc
                .symbol(&mut self.cdf.intra_tx_type_set1[sqr][dir], s);
        } else {
            let s = TX_TYPE_INTRA_INV_SET2.iter().position(|&t| t == tx_type);
            let s = s.expect("transform type in set 2");
            self.enc
                .symbol(&mut self.cdf.intra_tx_type_set2[sqr][dir], s);
        }
    }
}
