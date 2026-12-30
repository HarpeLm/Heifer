// Takes the place of the arithmetic decoder of `cabac.rs`, with the same methods: each bin is drawn
// at random instead of read, and coded (§9.3.5 of H.265). The parser then writes a valid slice
// while it believes to read one.

/// What the parser of this thread draws and writes. The parser makes its engines itself, from bytes
/// only: this is the way to reach them.
#[derive(Debug, Default)]
pub struct Writer {
    /// State of the random numbers.
    pub random: u64,
    /// The addresses, in tile scan, where slice segments end.
    ends: Vec<u32>,
    /// The slice segments written.
    pub segments: Vec<Segment>,
    /// `ivlLow`, `ivlCurrRange`, `bitsOutstanding` and `firstBitFlag` of the coder.
    low: u32,
    range: u32,
    outstanding: u32,
    first: bool,
    /// Chances, out of 256, of the most probable symbol and of a bypass bin of 1.
    probable: u32,
    ones: u32,
    /// Keeps the suffix of `cu_qp_delta_abs` small: large ones are not valid.
    calm: bool,
    /// The next terminating bin, when the place decides it.
    forced: Option<bool>,
}

/// The data of a slice segment.
#[derive(Debug, Default)]
pub struct Segment {
    pub bytes: Vec<u8>,
    /// Where each substream but the first starts.
    pub substreams: Vec<usize>,
    /// Bits of the last byte, when it is not complete.
    bits: u32,
}

impl Segment {
    fn put(&mut self, bit: u32) {
        if self.bits == 0 {
            self.bytes.push(0);
        }
        if let Some(last) = self.bytes.last_mut() {
            *last |= (bit as u8) << (7 - self.bits);
        }
        self.bits = (self.bits + 1) % 8;
    }
}

std::thread_local! {
    pub static WRITER: std::cell::RefCell<Writer> = std::cell::RefCell::default();
}

fn with<T>(f: impl FnOnce(&mut Writer) -> T) -> T {
    WRITER.with_borrow_mut(f)
}

/// The parser starts a slice segment.
pub(crate) fn start_segment() {
    with(|w| {
        w.segments.push(Segment::default());
        w.change_chances();
    });
}

/// Where the coder is, to come back to it.
#[derive(Clone, Copy)]
pub(crate) struct Place {
    coder: (u32, u32, u32, bool),
    forced: Option<bool>,
    len: usize,
    last: u8,
    bits: u32,
}

pub(crate) fn place() -> Place {
    with(|w| Place {
        coder: (w.low, w.range, w.outstanding, w.first),
        forced: w.forced,
        len: w.segment().bytes.len(),
        last: w.segment().bytes.last().copied().unwrap_or(0),
        bits: w.segment().bits,
    })
}

/// Forgets what was coded since `place`, for another draw.
pub(crate) fn back_to(place: Place) {
    with(|w| {
        (w.low, w.range, w.outstanding, w.first) = place.coder;
        w.forced = place.forced;
        let segment = w.segment();
        segment.bytes.truncate(place.len);
        if let Some(last) = segment.bytes.last_mut() {
            *last = place.last;
        }
        segment.bits = place.bits;
        w.change_chances();
    });
}

/// The parser goes on with the next substream.
pub(crate) fn start_substream() {
    with(|w| {
        let segment = w.segment();
        segment.substreams.push(segment.bytes.len());
    });
}

/// `next` is the address, in tile scan, of the block after the one that ends.
pub(crate) fn end_of_block(next: u32) {
    with(|w| {
        w.forced = Some(w.ends.contains(&next));
        if w.next() % 4 == 0 {
            w.change_chances();
        }
    });
}

/// The next terminating bin is 1.
pub(crate) fn force_end() {
    with(|w| w.forced = Some(true));
}

pub(crate) fn set_calm(calm: bool) {
    with(|w| w.calm = calm);
}

/// `n` bits outside the arithmetic coder: a PCM sample.
pub(crate) fn raw(n: u32) -> u16 {
    with(|w| {
        (0..n).fold(0, |v, _| {
            let bit = w.next() & 1;
            w.segment().put(bit);
            v << 1 | bit as u16
        })
    })
}

impl Writer {
    pub fn new(random: u64, ends: Vec<u32>) -> Self {
        Self {
            random,
            ends,
            ..Self::default()
        }
    }

    fn next(&mut self) -> u32 {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        (self.random >> 24) as u32
    }

    fn segment(&mut self) -> &mut Segment {
        self.segments.last_mut().expect("a segment is started")
    }

    /// Chances that vary make large and small blocks, and long and short residuals.
    fn change_chances(&mut self) {
        self.probable = [128, 160, 200, 230, 245, 80][self.next() as usize % 6];
        self.ones = [128, 128, 60, 150, 20][self.next() as usize % 5];
    }

    /// `PutBit` (§9.3.5.4).
    fn put(&mut self, bit: u32) {
        if self.first {
            self.first = false;
        } else {
            self.segment().put(bit);
        }
        for _ in 0..std::mem::take(&mut self.outstanding) {
            self.segment().put(1 - bit);
        }
    }

    /// `RenormE` (§9.3.5.3).
    fn renormalize(&mut self) {
        while self.range < 256 {
            if self.low < 256 {
                self.put(0);
            } else if self.low >= 512 {
                self.low -= 512;
                self.put(1);
            } else {
                self.low -= 256;
                self.outstanding += 1;
            }
            self.range <<= 1;
            self.low <<= 1;
        }
    }

    /// `EncodeDecision` (§9.3.5.2). Returns whether the symbol is the most probable one.
    fn decision(&mut self, state: u8) -> bool {
        let is_mps = self.next() & 255 < self.probable;
        let column = (self.range >> 6 & 3) as usize;
        let lps = u32::from(RANGE_TAB_LPS[usize::from(state)][column]);
        self.range -= lps;
        if !is_mps {
            self.low += self.range;
            self.range = lps;
        }
        self.renormalize();
        is_mps
    }

    /// `EncodeBypass` (§9.3.5.5).
    fn bypass(&mut self) -> u32 {
        let ones = if self.calm { 60 } else { self.ones };
        let bin = u32::from(self.next() & 255 < ones);
        self.low = (self.low << 1) + bin * self.range;
        if self.low >= 1024 {
            self.put(1);
            self.low -= 1024;
        } else if self.low < 512 {
            self.put(0);
        } else {
            self.low -= 512;
            self.outstanding += 1;
        }
        bin
    }

    /// `EncodeFlush` when the bin is 1 (§9.3.5.6), then the bits up to the next byte.
    fn terminate(&mut self) -> bool {
        let bin = match self.forced.take() {
            Some(bin) => bin,
            None => self.next() % 12 == 0,
        };
        self.range -= 2;
        if !bin {
            self.renormalize();
            return false;
        }
        self.low += self.range;
        self.range = 2;
        self.renormalize();
        self.put(self.low >> 9 & 1);
        let last = self.low >> 8 & 1;
        self.segment().put(last);
        self.segment().put(1);
        while self.segment().bits != 0 {
            self.segment().put(0);
        }
        true
    }
}

/// The interface of the decoder, for the parser.
#[derive(Debug, Clone)]
pub struct ArithmeticDecoder<'a>(std::marker::PhantomData<&'a [u8]>);

impl<'a> ArithmeticDecoder<'a> {
    pub fn new(_: &'a [u8]) -> Result<Self, Error> {
        with(|w| (w.low, w.range, w.outstanding, w.first) = (0, 510, 0, true));
        Ok(Self(std::marker::PhantomData))
    }

    pub(crate) fn context_entry(state_mps: u8) -> u64 {
        CONTEXT[usize::from(state_mps & 127)]
    }

    pub(crate) fn entry_state_mps(entry: u64) -> u8 {
        (entry >> 48) as u8
    }

    pub(crate) fn decode_entry(&mut self, entry: &mut u64) -> u8 {
        let mut state_mps = Self::entry_state_mps(*entry);
        let bin = self.decode_packed(&mut state_mps);
        *entry = Self::context_entry(state_mps);
        bin
    }

    pub(crate) fn decode_packed(&mut self, state_mps: &mut u8) -> u8 {
        let mut context = ContextModel::unpack(*state_mps);
        let is_mps = with(|w| w.decision(context.state));
        let bin = if is_mps { context.mps } else { 1 - context.mps };
        context.update(bin);
        *state_mps = context.pack();
        bin
    }

    pub fn decode_bypass(&mut self) -> u8 {
        with(Writer::bypass) as u8
    }

    pub fn decode_bypass_bits(&mut self, n: u32) -> u32 {
        with(|w| (0..n).fold(0, |v, _| v << 1 | w.bypass()))
    }

    pub(crate) fn decode_bypass_run(&mut self, n: u32) -> u32 {
        self.decode_bypass_bits(n)
    }

    pub(crate) const fn max_short_remaining(_: u32) -> u32 {
        0
    }

    /// `None`: the parser then takes the long way, one bin at a time.
    pub(crate) fn decode_short_remaining(&mut self, _: u32, _: u32) -> Option<u32> {
        None
    }

    pub(crate) fn decode_bypass_unary_capped(&mut self, max: u32) -> u32 {
        let mut count = 0;
        while count <= max && self.decode_bypass() == 1 {
            count += 1;
        }
        count
    }

    pub fn align_bypass(&mut self) {
        with(|w| w.range = 256);
    }

    pub fn decode_terminate(&mut self) -> u8 {
        with(Writer::terminate).into()
    }

    pub fn aligned_position_after_terminate(&self) -> usize {
        0
    }

    pub fn check_overrun(&self) -> Result<(), Error> {
        Ok(())
    }
}
