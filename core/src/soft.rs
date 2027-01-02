//! Pictures from decoders that we have not written, for what ours do not know: VP9, AV1, and H.265 with more than
//! eight bits. They decode a packet when it comes and make no promises (see video.rs), so a picture is here at once
//! and takes its memory from then on. It gets what every other picture has: eight bits for a sample, and colours for
//! every second one in both directions.
use crate::video::{wide, Frame, Px};
use std::collections::VecDeque;
use std::rc::Rc;

/// So many samples a picture may have: a damaged file can ask for billions
const MOST: usize = 4096 * 2304;

pub struct Soft { d: Kind, pub out: VecDeque<Rc<Frame>>, /* whole, as the last picture was */ size: Option<(usize, usize, [usize; 4])>, pub bad: u32, /* of a VP9 stream: its key frames say it */ bt709: Option<bool>, full: bool }
enum Kind { Vp9(Box<rusty_vp9::Vp9Decoder>), H265(Box<rusty_h265::Decoder>), #[cfg(not(target_arch = "wasm32"))] Av1(av1::Av1) }

/// One line of a plane, out of samples of `bits` bits of which every `step`th counts
fn line(out: &mut [u8], bits: u32, step: usize, have: usize, sample: impl Fn(usize) -> u16) {
    for (x, o) in out.iter_mut().enumerate() { *o = (sample((x * step).min(have - 1)) >> (bits - 8)) as u8; }
}
/// The same for samples as bytes, two for each one above eight bits
fn bytes(out: &mut [u8], bits: u32, step: usize, row: &[u8]) {
    if bits == 8 && step == 1 && row.len() >= out.len() { let n = out.len(); out.copy_from_slice(&row[..n]); } else if bits == 8 { line(out, 8, step, row.len(), |x| row[x] as u16) } else { line(out, bits, step, row.len() / 2, |x| u16::from_le_bytes([row[2 * x], row[2 * x + 1]])) }
}

impl Soft {
    fn with(d: Kind) -> Soft { Soft { d, out: VecDeque::new(), size: None, bad: 0, bt709: None, full: false } }
    pub fn vp9() -> Soft { Soft::with(Kind::Vp9(Box::default())) }
    pub fn h265() -> Soft { let mut d = Box::new(rusty_h265::Decoder::new()); d.max_luma_samples = MOST as u64; Soft::with(Kind::H265(d)) }
    #[cfg(not(target_arch = "wasm32"))]
    pub fn av1() -> Option<Soft> { Some(Soft::with(Kind::Av1(av1::Av1::new(MOST)?))) }
    pub fn size(&self) -> Option<(usize, usize, [usize; 4])> { self.size }
    /// One packet as the file has it, H.265 with start codes
    pub fn push(&mut self, d: &[u8], pts: i64) {
        if d.is_empty() { return; }
        match &mut self.d {
            Kind::Vp9(v) => {
                // every frame begins with the bits 10; what else comes is the configuration of a track, which says nothing that the frames do not
                if d[0] >> 6 != 2 { return; }
                // what the header says about the pictures to come, before the decoder makes room for them
                if let Ok(h) = rusty_vp9::parse_uncompressed_header(&mut rusty_vp9::BitReader::new(d), &[(0, 0); 8]) {
                    if h.width as u64 * h.height as u64 > MOST as u64 { self.bad += 1; return; }
                    if h.key_frame && !h.show_existing_frame { self.bt709 = (h.color_space != 0).then_some(h.color_space == 2); }
                }
                if v.push(d, Some(pts)).is_err() { self.bad += 1; return; }
                loop {
                    match v.next_frame() {
                        Ok(f) => {
                            let (bits, sx, sy) = (f.bit_depth, f.subsampling_x != 0, f.subsampling_y != 0);
                            let f2 = picture(f.width as usize, f.height as usize, f.pts.unwrap_or(pts), self.full, self.bt709, |k, y, out| {
                                let (y, step) = if k == 0 { (y, 1) } else { (if sy { y } else { 2 * y }, if sx { 1 } else { 2 }) };
                                let (s, p) = (f.strides[k], &f.planes[k]);
                                let y = y.min(p.len() / s - 1);
                                bytes(out, bits, step, &p[y * s..][..s]);
                            });
                            self.size = Some((f2.w, f2.h, f2.crop));
                            self.out.push_back(f2);
                        }
                        Err(rusty_vp9::Error::Again | rusty_vp9::Error::Eof) => break,
                        Err(_) => { self.bad += 1; break; }
                    }
                }
            }
            Kind::H265(h) => {
                if h.push_annexb(d, Some(pts)).is_err() { self.bad += 1; }
                self.take265();
            }
            #[cfg(not(target_arch = "wasm32"))]
            Kind::Av1(a) => a.push(d, pts, &mut self.out, &mut self.size, &mut self.bad),
        }
    }
    fn take265(&mut self) {
        let Kind::H265(h) = &mut self.d else { return };
        while let Ok(f) = h.next_frame() {
            let p = &f.picture;
            let (cx, cy, cw, ch) = p.crop;
            let (sx, sy) = match p.chroma_format_idc { 1 => (2, 2), 2 => (2, 1), _ => (1, 1) };
            let mono = p.chroma_format_idc == 0;
            let out = picture(cw, ch, f.pts.unwrap_or(0), false, None, |k, y, out| {
                if k > 0 && mono { return out.fill(128); }
                let (x0, y0, w, y, step) = if k == 0 { (cx, cy, cw, y, 1) } else { (cx / sx, cy / sy, (cw / sx).max(1), (y * 2 / sy).min((ch / sy).max(1) - 1), 2 / sx) };
                let r = &p.planes[k].row(y0 + y)[x0..];
                line(out, if k == 0 { p.bit_depth_luma } else { p.bit_depth_chroma } as u32, step, w.min(r.len()), |x| r[x]);
            });
            self.size = Some((out.w, out.h, out.crop));
            self.out.push_back(out);
        }
    }
    /// No more input: what the decoder still holds back
    pub fn drain(&mut self) {
        if let Kind::H265(h) = &mut self.d { h.flush(); self.take265(); }
    }
    /// A jump in the stream: forget the pictures, not how to read what comes
    pub fn flush(&mut self) {
        match &mut self.d {
            Kind::Vp9(v) => **v = Default::default(),
            Kind::H265(h) => { h.flush(); while h.next_frame().is_ok() {} }
            #[cfg(not(target_arch = "wasm32"))]
            Kind::Av1(a) => a.flush(),
        }
        self.out.clear();
    }
}

/// Our picture of `w` x `h`; `fill` writes line `y` of plane `k` (brightness, U, V)
fn picture(w: usize, h: usize, pts: i64, full: bool, bt709: Option<bool>, fill: impl Fn(usize, usize, &mut [u8])) -> Rc<Frame> {
    let (fw, fh) = (w.max(1) + 1 & !1, h.max(1) + 1 & !1);
    let mut rc = Rc::new(Frame { w: fw, h: fh, crop: [0, 0, w, h], px: Px::new(fw * fh * 3 / 2), pts, full, bt709: bt709.unwrap_or_else(|| wide(w, h)), done: true.into(), ..Default::default() });
    rc.px.open(&*rc);
    let f = Rc::get_mut(&mut rc).expect("nobody else has it yet");
    for k in 0..3 {
        let ((at, stride), half) = (f.plane(k), (k > 0) as usize);
        for y in 0..fh >> half { let (row, n) = (y.min((h + half >> half).max(1) - 1), (w + half >> half).max(1)); fill(k, row, &mut f.px[at + y * stride..][..n]); }
    }
    rc
}

#[cfg(not(target_arch = "wasm32"))]
mod av1 {
    use super::*;
    use rav1d::{pixel, Decoder, PixelLayout, PlanarImageComponent, Rav1dError, Settings};

    pub struct Av1 { d: Decoder, most: u32 }
    fn open(most: u32) -> Option<Decoder> {
        let mut s = Settings::new();
        // on this thread, and nothing is held back
        (s.set_n_threads(1), s.set_max_frame_delay(1), s.set_frame_size_limit(most));
        Decoder::with_settings(&s).ok()
    }
    impl Av1 {
        pub fn new(most: usize) -> Option<Av1> { Some(Av1 { d: open(most as u32)?, most: most as u32 }) }
        pub fn flush(&mut self) { if let Some(d) = open(self.most) { self.d = d; } }
        pub fn push(&mut self, mut d: &[u8], pts: i64, out: &mut VecDeque<Rc<Frame>>, size: &mut Option<(usize, usize, [usize; 4])>, bad: &mut u32) {
            // the configuration of a track (av1C) has the units of the stream behind four bytes; no unit starts like this
            if d[0] == 0x81 { d = d.get(4..).unwrap_or_default(); }
            if d.is_empty() { return; }
            let mut sent = self.d.send_data(d.into(), None, Some(pts), None);
            for _ in 0..64 {
                loop {
                    match self.d.get_picture() {
                        Ok(p) => { let f = take(&p, pts); *size = Some((f.w, f.h, f.crop)); out.push_back(f); }
                        Err(Rav1dError::TryAgain) => break,
                        Err(_) => { *bad += 1; break; }
                    }
                }
                match sent {
                    Err(Rav1dError::TryAgain) => sent = self.d.send_pending_data(),
                    Err(_) => { *bad += 1; return; }
                    Ok(()) => return,
                }
            }
            // it does not take this one and does not give anything: it must not be given the next one either (that panics)
            *bad += 1;
            self.flush();
        }
    }
    fn take(p: &rav1d::Picture, pts: i64) -> Rc<Frame> {
        let (w, h, bits, layout) = (p.width() as usize, p.height() as usize, p.bit_depth() as u32, p.pixel_layout());
        let planes = [PlanarImageComponent::Y, PlanarImageComponent::U, PlanarImageComponent::V];
        let bt709 = match p.matrix_coefficients() { pixel::MatrixCoefficients::BT709 => Some(true), pixel::MatrixCoefficients::BT470BG | pixel::MatrixCoefficients::ST170M => Some(false), _ => None };
        picture(w, h, p.timestamp().unwrap_or(pts), p.color_range() == pixel::YUVRange::Full, bt709, |k, y, out| {
            if k > 0 && matches!(layout, PixelLayout::I400) { return out.fill(128); }
            let (y, step) = match (k, layout) { (0, _) | (_, PixelLayout::I420) => (y, 1), (_, PixelLayout::I422) => (2 * y, 1), _ => (2 * y, 2) };
            let (all, stride) = (p.plane(planes[k]), p.stride(planes[k]) as usize);
            let lines = if k == 0 || !matches!(layout, PixelLayout::I420) { h } else { h.div_ceil(2) };
            let across = if k == 0 || matches!(layout, PixelLayout::I444) { w } else { w.div_ceil(2) };
            bytes(out, bits, step, &all[y.min(lines - 1) * stride..][..across * if bits > 8 { 2 } else { 1 }]);
        })
    }
}
