//! What a player needs apart from pictures: the tables of an MP4 file (those of Matroska are made in matroska.rs) and
//! the sound. The player itself is java/tinydroid/Player.java.
use crate::{h264, h265};
use crate::video::{start_codes, Decoder};
use super::matroska::Matroska;
use super::tunes::Packets;
use crate::vm::*;

// ---- MP4 ----
pub(super) struct Sample { pub at: u64, pub size: u32, pub late: i32, pub time: i64, pub key: bool }
/// `config2`: the second thing a decoder wants first, for Vorbis
pub(super) struct Track { pub video: bool, pub codec: [u8; 4], pub w: u32, pub h: u32, pub turn: u32, pub rate: u32, pub ch: u32, pub config: Vec<u8>, pub config2: Vec<u8>, pub s: Vec<Sample> }
pub(super) struct Movie { pub tracks: Vec<Track>, pub us: i64 }

fn be32(d: &[u8], o: usize) -> u32 { d.get(o..o + 4).map_or(0, |b| u32::from_be_bytes(b.try_into().unwrap())) }
fn be64(d: &[u8], o: usize) -> u64 { (be32(d, o) as u64) << 32 | be32(d, o + 4) as u64 }
fn be16(d: &[u8], o: usize) -> u32 { be32(d, o) >> 16 }
/// The boxes inside of d
fn boxes(d: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    let mut o = 0;
    std::iter::from_fn(move || {
        if o + 8 > d.len() { return None; }
        let (mut n, mut h) = (be32(d, o) as u64, 8);
        if n == 1 { n = be64(d, o + 8); h = 16; } else if n == 0 { n = (d.len() - o) as u64; }
        if n < h as u64 || o as u64 + n > d.len() as u64 { return None; }
        let r = (&d[o + 4..o + 8], &d[o + h..o + n as usize]);
        o += n as usize;
        Some(r)
    })
}
fn find<'a>(d: &'a [u8], path: &[&[u8; 4]]) -> Option<&'a [u8]> { let mut d = d; for p in path { d = boxes(d).find(|b| b.0 == &p[..])?.1; } Some(d) }
/// Ticks to microseconds
fn us(t: i64, scale: u32) -> i64 { (t as i128 * 1_000_000 / scale.max(1) as i128) as i64 }
/// Length of an MPEG-4 descriptor: seven bits a byte
fn desc(d: &[u8], o: &mut usize) -> Option<(u8, usize)> { let t = *d.get(*o)?; *o += 1; let mut n = 0usize; for _ in 0..4 { let b = *d.get(*o)?; *o += 1; n = n << 7 | (b & 127) as usize; if b & 128 == 0 { break; } } Some((t, n)) }
fn esds(d: &[u8]) -> Option<Vec<u8>> {
    let mut o = 4;
    if desc(d, &mut o)?.0 != 3 { return None; }
    let f = *d.get(o + 2)?;
    o += 3 + if f & 128 != 0 { 2 } else { 0 } + if f & 64 != 0 { 1 + *d.get(o + 3)? as usize } else { 0 } + if f & 32 != 0 { 2 } else { 0 };
    if desc(d, &mut o)?.0 != 4 { return None; }
    if *d.get(o)? != 0x40 { return None; } // MPEG-4 audio
    o += 13;
    let (t, n) = desc(d, &mut o)?;
    if t != 5 { return None; }
    d.get(o..o + n).map(|x| x.to_vec())
}
fn track(d: &[u8], scale: u32) -> Option<Track> {
    let md = find(d, &[b"mdia"])?;
    let kind = find(md, &[b"hdlr"])?.get(8..12)?;
    let video = match kind { b"vide" => true, b"soun" => false, _ => return None };
    let mh = find(md, &[b"mdhd"])?;
    let ts = if *mh.first()? == 1 { be32(mh, 20) } else { be32(mh, 12) };
    let st = find(md, &[b"minf", b"stbl"])?;
    let (codec, e) = boxes(find(st, &[b"stsd"])?.get(8..)?).next()?;
    let mut t = Track { video, codec: codec.try_into().unwrap(), w: 0, h: 0, turn: 0, rate: 0, ch: 0, config: vec![], config2: vec![], s: vec![] };
    if video {
        t.w = be16(e, 24); t.h = be16(e, 26);
        for c in [b"avcC", b"hvcC", b"bvcC", b"av1C"] { if let Some(c) = e.get(78..).and_then(|x| find(x, &[c])) { t.config = c.to_vec(); } }
        let th = find(d, &[b"tkhd"])?;
        let m = if *th.first()? == 1 { 52 } else { 40 };
        t.turn = match (be32(th, m) as i32 >> 16, be32(th, m + 4) as i32 >> 16) { (0, 1) => 90, (-1, 0) => 180, (0, -1) => 270, _ => 0 };
    } else {
        t.ch = be16(e, 16); t.rate = be32(e, 24) >> 16;
        // QuickTime's version 1 has 16 bytes more, and may wrap the descriptor
        let skip = 28 + if be16(e, 8) == 1 { 16 } else { 0 };
        let x = e.get(skip..)?;
        t.config = find(x, &[b"esds"]).or_else(|| find(x, &[b"wave", b"esds"])).and_then(esds).unwrap_or_default();
    }
    // where time starts
    let mut shift = 0;
    if let Some(l) = find(d, &[b"edts", b"elst"]) {
        let v1 = l.first() == Some(&1);
        for i in 0..(be32(l, 4) as usize).min(l.len() / 12) {
            let o = 8 + i * if v1 { 20 } else { 12 };
            let (n, at) = if v1 { (be64(l, o) as i64, be64(l, o + 8) as i64) } else { (be32(l, o) as i64, be32(l, o + 4) as i32 as i64) };
            if at < 0 { shift += us(n, scale); } else { shift -= us(at, ts); break; }
        }
    }
    let sz = find(st, &[b"stsz"])?;
    let n = be32(sz, 8) as usize;
    if n > 4_000_000 || (be32(sz, 4) == 0 && sz.len() < 12 + n * 4) { return None; }
    t.s.reserve_exact(n);
    let (co, wide) = match find(st, &[b"stco"]) { Some(c) => (c, false), None => (find(st, &[b"co64"])?, true) };
    let sc = find(st, &[b"stsc"])?;
    let runs = (be32(sc, 4) as usize).min(sc.len() / 12);
    let mut i = 0;
    for r in 0..runs {
        let (first, per) = (be32(sc, 8 + r * 12), be32(sc, 12 + r * 12));
        let end = if r + 1 < runs { be32(sc, 20 + r * 12) } else { be32(co, 4) + 1 };
        for c in first.max(1)..end {
            let k = c as usize - 1;
            if i >= n || k > co.len() / 4 { break; }
            let mut at = if wide { be64(co, 8 + k * 8) } else { be32(co, 8 + k * 4) as u64 };
            for _ in 0..per { if i >= n { break; } let size = match be32(sz, 4) { 0 => be32(sz, 12 + i * 4), s => s }; t.s.push(Sample { at, size, late: 0, time: 0, key: true }); at += size as u64; i += 1; }
        }
    }
    let tt = find(st, &[b"stts"])?;
    let (mut i, mut time) = (0, 0i64);
    for r in 0..(be32(tt, 4) as usize).min(tt.len() / 8) { let (k, d) = (be32(tt, 8 + r * 8), be32(tt, 12 + r * 8)); for _ in 0..k { if i >= t.s.len() { break; } t.s[i].time = us(time, ts) + shift; time += d as i64; i += 1; } }
    if let Some(c) = find(st, &[b"ctts"]) { let mut i = 0; for r in 0..(be32(c, 4) as usize).min(c.len() / 8) { let (k, d) = (be32(c, 8 + r * 8), be32(c, 12 + r * 8) as i32); for _ in 0..k { if i >= t.s.len() { break; } t.s[i].late = us(d as i64, ts) as i32; i += 1; } } }
    if let Some(k) = find(st, &[b"stss"]) { for s in &mut t.s { s.key = false; } for r in 0..(be32(k, 4) as usize).min(k.len() / 4) { let i = be32(k, 8 + r * 4) as usize; if i > 0 && i <= t.s.len() { t.s[i - 1].key = true; } } }
    Some(t)
}
fn movie(d: &[u8]) -> Option<Movie> {
    let h = find(d, &[b"mvhd"])?;
    let (scale, n) = if *h.first()? == 1 { (be32(h, 20), be64(h, 24) as i64) } else { (be32(h, 12), be32(h, 16) as i64) };
    let tracks: Vec<Track> = boxes(d).filter(|b| b.0 == b"trak").filter_map(|b| track(b.1, scale)).filter(|t| !t.s.is_empty()).collect();
    if tracks.is_empty() { return None; }
    Some(Movie { tracks, us: us(n, scale) })
}

// ---- AAC ----
pub struct Aac { d: rusty_aac::AacDecoder, config: rusty_aac::config::StreamConfig, pub rate: u32, pub ch: u32 }
impl Aac {
    /// `c`: AudioSpecificConfig. That a stream of the high efficiency kinds has its high tones (SBR) or its second ear (PS) is often only
    /// seen in the packets: `rate` and `ch` are those of the config until one of them is decoded.
    pub fn new(c: &[u8]) -> Option<Aac> {
        let config = rusty_aac::config::parse(c).ok()?;
        let d = rusty_aac::AacDecoder::with_stream_config(config.clone());
        let (rate, ch) = (d.output_sample_rate()?, config.channels() as u32);
        (rate > 0 && ch > 0).then(|| Aac { d, config, rate, ch: ch.min(2) })
    }
    pub fn reset(&mut self) { self.d = rusty_aac::AacDecoder::with_stream_config(self.config.clone()); }
    pub fn decode(&mut self, p: &[u8], out: &mut [i16]) -> usize {
        let Ok(b) = self.d.decode(p, None) else { return 0 };
        let k = (b.channels as usize).max(1);
        // the sound card gets one channel or two
        (self.rate, self.ch) = (b.sample_rate, k.min(2) as u32);
        let n = b.frames().min(out.len() / self.ch as usize);
        for i in 0..n { for c in 0..self.ch as usize { out[i * self.ch as usize + c] = (b.samples[i * k + c] * 32768.).round().clamp(-32768., 32767.) as i16; } }
        n * self.ch as usize
    }
}

fn mv(h: i64) -> &'static Movie { unsafe { &*(h as usize as *const Movie) } }
/// The names that start with `mk` are only given to tracks of Matroska files: MediaExtractor takes what it gets from an MP4 file for AAC.
/// The sound of one track, and room for a packet with what its decoder wants behind it
struct Sound { d: Packets, pad: usize, b: Vec<u8> }
fn sound(h: i64) -> &'static mut Sound { unsafe { &mut *(h as usize as *mut Sound) } }
impl Sound {
    fn new(t: &Track) -> Option<Sound> {
        let (mime, rate, ch, pad) = match &t.codec {
            b"mp4a" => { let a = Aac::new(&t.config)?; ("audio/mp4a-latm", a.rate, a.ch, 0) }
            b"mkop" => ("audio/opus", 48000, t.config.get(9).map_or(2, |c| *c as u32), 0),
            // (Android has a number of four bytes behind each packet of Vorbis)
            b"mkvo" => ("audio/vorbis", t.rate, t.ch, 4),
            b"mkfl" => ("audio/flac", t.rate, t.ch, 0),
            b"mkmp" => ("audio/mpeg", t.rate, t.ch.min(2), 0),
            _ => return None,
        };
        // the sound card gets one channel or two
        if !(1..=2).contains(&ch) { return None; }
        Some(Sound { d: Packets::new(mime, rate, ch, &t.config, &t.config2)?, pad, b: vec![] })
    }
    /// Samples of one packet, as many as fit into `out`
    fn decode(&mut self, p: &[u8], out: &mut [i16]) -> usize {
        self.b.clear();
        self.b.extend_from_slice(p);
        self.b.resize(p.len() + self.pad, 0);
        self.d.packet(&self.b);
        let n = self.d.out.len().min(out.len());
        out[..n].copy_from_slice(&self.d.out[..n]);
        n
    }
}
fn mkv(h: i64) -> &'static mut Matroska { unsafe { &mut *(h as usize as *mut Matroska) } }
fn vid(h: i64) -> &'static mut Decoder { unsafe { &mut *(h as usize as *mut Decoder) } }
impl Track {
    /// H.265; some files call it `bvc1`
    fn hevc(&self) -> bool { matches!(&self.codec, b"hvc1" | b"hev1" | b"bvc1") && self.config.len() > 22 }
    /// Which decoder for pictures: the numbers of `Codec.open`
    fn sort(&self) -> u64 { if self.hevc() { 1 } else if &self.codec == b"vp09" { 2 } else if &self.codec == b"av01" { 3 } else { 0 } }
    /// Is there a decoder for these pictures? For H.265 only up to 10 bits, and colours for every second sample.
    pub(super) fn known(&self) -> bool {
        if self.video { matches!(&self.codec, b"avc1" | b"avc3") && self.config.len() > 6 || self.hevc() && self.config[16] & 3 == 1 && self.config[17] & 7 <= 2 && self.config[18] & 7 <= 2 || &self.codec == b"vp09" || &self.codec == b"av01" && cfg!(not(target_arch = "wasm32")) } else if &self.codec == b"mp4a" { !self.config.is_empty() } else { Sound::new(self).is_some() }
    }
    /// Bytes that hold the length of a unit, and the parameter sets with start codes
    fn sets(&self) -> (usize, Vec<u8>) { match self.sort() { 1 => h265::config(&self.config), 3 => (0, self.config.clone()), 2 => (0, vec![]), _ => h264::config(&self.config) } }
    /// A sample as the decoder takes it
    fn unit(&self, d: &[u8]) -> Vec<u8> { if self.sort() > 1 { d.to_vec() } else { start_codes(d, (self.config[if self.hevc() { 21 } else { 4 }] & 3) as usize + 1) } }
}
fn bytes(vm: &Vm, r: u32, n: usize) -> &'static [u8] { let b = vm.heap.bytes(r); &b[..n.min(b.len())] }
pub fn register(n: &mut Nats) {
    n.class("Ltinydroid/Player;");
    n.n("movie", |vm, a| Ok(movie(bytes(vm, a.r(0), a.u(1) as usize)).map_or(0, crate::handle)));
    n.n("closeMovie", |_, a| { unsafe { drop(Box::from_raw(a.j(0) as usize as *mut Movie)) } Ok(0) });
    n.n("duration", |_, a| Ok(mv(a.j(0)).us as u64));
    n.n("track", |vm, a| {
        let m = mv(a.j(0));
        let i = match m.tracks.iter().position(|t| t.video == a.z(2)) { Some(i) => i, None => return Ok(0) };
        let t = &m.tracks[i];
        let ok = t.known();
        Ok(vm.arr_ints(&[i as i32, t.s.len() as i32, t.w as i32, t.h as i32, t.turn as i32, ok as i32, t.rate as i32, t.ch as i32]) as u64)
    });
    // place in the file, size, time, whether decoding can start here
    n.n("sample", |vm, a| {
        let s = &mv(a.j(0)).tracks[a.u(2) as usize].s[a.u(3) as usize];
        for (i, v) in [s.at as i64, s.size as i64, s.time + s.late as i64, s.key as i64].iter().enumerate() { vm.heap.w64(a.r(4), 8 + i as u32 * 8, *v as u64); }
        Ok(0)
    });
    // the sample from which decoding has to start to show the time asked for
    n.n("find", |_, a| {
        let t = &mv(a.j(0)).tracks[a.u(2) as usize];
        let us = a.j(3);
        let i = t.s.partition_point(|s| s.time <= us).saturating_sub(1);
        // what comes later in the file than it is seen would show something after that time
        Ok((0..=i).rev().find(|k| t.s[*k].key && t.s[*k].time + t.s[*k].late as i64 <= us).unwrap_or(0) as u64)
    });
    n.n("codec", |vm, a| { let s = String::from_utf8_lossy(&mv(a.j(0)).tracks[a.u(2) as usize].codec).into_owned(); Ok(vm.str_new(&s) as u64) });
    n.n("configure", |_, a| { let (_, c) = mv(a.j(2)).tracks[a.u(4) as usize].sets(); let d = vid(a.j(0)); d.push(&c, 0); d.work(1); Ok(0) });
    n.n("picture", |vm, a| {
        let t = &mv(a.j(2)).tracks[a.u(4) as usize];
        let b = bytes(vm, a.r(5), a.u(6) as usize);
        vid(a.j(0)).push(&t.unit(b), a.j(7));
        Ok(0)
    });
    n.n("config", |vm, a| { let c = &mv(a.j(0)).tracks[a.u(2) as usize].config; Ok(vm.arr_bytes(c) as u64) });
    n.n("sort", |_, a| Ok(mv(a.j(0)).tracks[a.u(2) as usize].sort()));
    n.n("sets", |vm, a| { let c = mv(a.j(0)).tracks[a.u(2) as usize].sets().1; Ok(vm.arr_bytes(&c) as u64) });
    n.n("sound", |_, a| Ok(Sound::new(&mv(a.j(0)).tracks[a.u(2) as usize]).map_or(0, crate::handle)));
    // a Matroska file, a part at a time
    n.n("mkv", |_, a| Ok(crate::handle(Matroska::new(a.j(0).max(0) as u64))));
    n.n("mkvAt", |_, a| Ok(mkv(a.j(0)).wants().map_or(-1i64 as u64, |w| w.0)));
    n.n("mkvLength", |_, a| Ok(mkv(a.j(0)).wants().map_or(0, |w| w.1 as u64)));
    n.n("mkvFeed", |vm, a| { mkv(a.j(0)).feed(bytes(vm, a.r(2), a.u(3) as usize)); Ok(0) });
    n.n("mkvEnd", |_, a| { let m = *unsafe { Box::from_raw(a.j(0) as usize as *mut Matroska) }; Ok(m.end().map_or(0, crate::handle)) });
    n.n("rate", |_, a| Ok(sound(a.j(0)).d.rate as u64));
    n.n("channels", |_, a| Ok(sound(a.j(0)).d.ch as u64));
    n.n("closeSound", |_, a| { unsafe { drop(Box::from_raw(a.j(0) as usize as *mut Sound)) } Ok(0) });
    n.n("resetSound", |_, a| { sound(a.j(0)).d.reset(); Ok(0) });
    n.n("decode", |vm, a| {
        let p = bytes(vm, a.r(2), a.u(3) as usize);
        let o = vm.heap.bytes(a.r(4));
        let o = unsafe { std::slice::from_raw_parts_mut(o.as_mut_ptr() as *mut i16, o.len() / 2) };
        Ok(sound(a.j(0)).decode(p, o) as u64)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    /// MKV=file cargo test sound_of_a_matroska_file: reads the tables, decodes all of the sound and writes it next to the file
    #[test]
    fn sound_of_a_matroska_file() {
        let p = match std::env::var("MKV") { Ok(p) => p, Err(_) => return };
        let d = std::fs::read(&p).unwrap();
        let mut x = Matroska::new(d.len() as u64);
        while let Some((at, n)) = x.wants() { x.feed(&d[at as usize..][..n]); }
        let m = x.end().unwrap();
        for t in &m.tracks { println!("{} {}x{} {} Hz {} ch, known {}, {} samples, {} key, {} us", String::from_utf8_lossy(&t.codec), t.w, t.h, t.rate, t.ch, t.known(), t.s.len(), t.s.iter().filter(|s| s.key).count(), m.us); }
        if let Some(t) = m.tracks.iter().find(|t| t.video && t.known()) {
            let mut dec = match t.sort() { 1 => Decoder::hevc(), 2 => Decoder::vp9(), 3 => Decoder::av1().unwrap(), _ => Decoder::new() };
            dec.push(&t.sets().1, 0);
            dec.work(1);
            let (mut shown, mut n) = (vec![], 0);
            for s in &t.s { dec.push(&t.unit(&d[s.at as usize..][..s.size as usize]), s.time + s.late as i64); while !dec.work(1 << 20) {} while let Some(f) = dec.frame() { shown.push(f); n += 1; } }
            dec.drain();
            while !dec.work(1 << 20) {}
            while dec.frame().is_some() { n += 1; }
            println!("{n} pictures, {} of them could not be decoded", dec.bad());
        }
        let Some(t) = m.tracks.iter().find(|t| !t.video && t.known()) else { return };
        let mut a = Sound::new(t).unwrap();
        let (mut o, mut all) = (vec![0i16; 16384], vec![]);
        for s in &t.s { let n = a.decode(&d[s.at as usize..][..s.size as usize], &mut o); all.extend(o[..n].iter().flat_map(|v| v.to_le_bytes())); }
        println!("{} Hz {} ch, {} bytes", a.d.rate, a.d.ch, all.len());
        std::fs::write(p + ".pcm", all).unwrap();
    }
    /// The brightness of every picture of a clip of tests/suite in the order in which they come, as the number of the picture:
    /// what is left in the file is black, the other half is 7 lighter with each one
    fn pictures(d: &[u8], mut dec: Decoder, t: &Track) -> Vec<i32> {
        let mut out = vec![];
        let look = |f: &crate::video::Shot| {
            assert_eq!((f.crop[2], f.crop[3]), (80, 48));
            f.ready();
            let (at, stride) = f.plane(0);
            let light = f.px[at + 20 * stride + 10].max(f.px[at + 20 * stride + 70]);
            ((light as f32 - 16.) / 7.).round() as i32
        };
        dec.push(&t.sets().1, 0);
        dec.work(1);
        for s in &t.s { dec.push(&t.unit(&d[s.at as usize..][..s.size as usize]), s.time + s.late as i64); while !dec.work(1 << 20) {} while let Some(f) = dec.frame() { out.push(look(&f)); } }
        dec.drain();
        while !dec.work(1 << 20) {}
        while let Some(f) = dec.frame() { out.push(look(&f)); }
        assert_eq!(dec.bad(), 0);
        out
    }
    fn clip(d: &[u8], sort: u64) {
        let m = movie(find(d, &[b"moov"]).unwrap()).unwrap();
        let t = &m.tracks[0];
        assert!(t.known());
        assert_eq!(t.sort(), sort);
        let open = || match sort { 1 => Decoder::hevc(), 2 => Decoder::vp9(), 3 => Decoder::av1().unwrap(), _ => Decoder::new() };
        assert_eq!(pictures(d, open(), t), (0..30).collect::<Vec<_>>());
    }
    #[test]
    fn ten_bits_of_h265() { clip(include_bytes!("../../../tests/suite/res/raw/hevc10_video.mp4"), 1); }
    #[test]
    fn vp9() { clip(include_bytes!("../../../tests/suite/res/raw/vp9_video.mp4"), 2); }
    #[test]
    fn av1() { clip(include_bytes!("../../../tests/suite/res/raw/av1_video.mp4"), 3); }
    /// A player jumps: the decoder is emptied and goes on from a key frame
    #[test]
    fn a_jump_in_the_other_decoders() {
        for d in [&include_bytes!("../../../tests/suite/res/raw/hevc10_video.mp4")[..], include_bytes!("../../../tests/suite/res/raw/vp9_video.mp4"), include_bytes!("../../../tests/suite/res/raw/av1_video.mp4")] {
            let m = movie(find(d, &[b"moov"]).unwrap()).unwrap();
            let t = &m.tracks[0];
            let mut dec = match t.sort() { 1 => Decoder::hevc(), 2 => Decoder::vp9(), _ => Decoder::av1().unwrap() };
            dec.push(&t.sets().1, 0);
            let unit = |s: &Sample| t.unit(&d[s.at as usize..][..s.size as usize]);
            for s in &t.s[..7] { dec.push(&unit(s), s.time); }
            dec.flush();
            assert!(dec.frame().is_none());
            for s in &t.s[20..] { dec.push(&unit(s), s.time + s.late as i64); }
            dec.drain();
            let mut n = 0;
            while dec.frame().is_some() { n += 1; }
            assert_eq!((n, dec.bad()), (10, 0));
        }
    }
    /// Damaged packets cost pictures, not the program
    #[test]
    fn damaged_pictures_of_the_other_decoders() {
        let mut r = 7u64;
        let mut next = |n: usize| { r = r.wrapping_mul(6364136223846793005).wrapping_add(1); (r >> 33) as usize % n.max(1) };
        for d in [&include_bytes!("../../../tests/suite/res/raw/hevc10_video.mp4")[..], include_bytes!("../../../tests/suite/res/raw/vp9_video.mp4"), include_bytes!("../../../tests/suite/res/raw/av1_video.mp4")] {
            let m = movie(find(d, &[b"moov"]).unwrap()).unwrap();
            let t = &m.tracks[0];
            for _ in 0..100 {
                let mut dec = match t.sort() { 1 => Decoder::hevc(), 2 => Decoder::vp9(), _ => Decoder::av1().unwrap() };
                dec.push(&t.sets().1, 0);
                for s in &t.s {
                    let mut u = t.unit(&d[s.at as usize..][..s.size as usize]);
                    if next(4) == 0 { for _ in 0..1 + next(4) { let at = next(u.len()); u[at] ^= 1 << next(8); } }
                    if next(16) == 0 { u.truncate(next(u.len())); }
                    dec.push(&u, s.time);
                    while !dec.work(1 << 20) {}
                    while dec.frame().is_some() {}
                }
                dec.drain();
                while !dec.work(1 << 20) {}
            }
        }
    }
    #[test]
    fn aac_of_the_high_efficiency_kind() {
        let d = include_bytes!("../../../tests/suite/res/raw/heaac_stereo.m4a");
        let m = movie(find(d, &[b"moov"]).unwrap()).unwrap();
        let t = &m.tracks[0];
        let mut a = Aac::new(&t.config).unwrap();
        let (mut o, mut all) = (vec![0i16; 16384], 0);
        for s in &t.s { all += a.decode(&d[s.at as usize..][..s.size as usize], &mut o); }
        // the configuration says 22050 Hz and one channel
        assert_eq!((a.rate, a.ch, all), (44100, 2, t.s.len() * 2048 * 2));
    }
    /// MP4=file cargo test sound_of_a_file: writes the sound next to it, for a comparison
    #[test]
    fn sound_of_a_file() {
        let p = match std::env::var("MP4") { Ok(p) => p, Err(_) => return };
        let d = std::fs::read(&p).unwrap();
        let m = movie(find(&d, &[b"moov"]).unwrap()).unwrap();
        for t in &m.tracks { println!("{} {}x{} turn {} {} Hz {} ch, {} samples, {} key, {} us", String::from_utf8_lossy(&t.codec), t.w, t.h, t.turn, t.rate, t.ch, t.s.len(), t.s.iter().filter(|s| s.key).count(), m.us); }
        let t = m.tracks.iter().find(|t| !t.video).unwrap();
        let mut a = Aac::new(&t.config).unwrap();
        let (mut o, mut all) = ([0i16; 16384], vec![]);
        for s in &t.s { let n = a.decode(&d[s.at as usize..][..s.size as usize], &mut o); all.extend(o[..n].iter().flat_map(|v| v.to_le_bytes())); }
        println!("{} Hz {} ch, {} bytes, first time {} us", a.rate, a.ch, all.len(), t.s[0].time);
        std::fs::write(p + ".pcm", all).unwrap();
    }
}
