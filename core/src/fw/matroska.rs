//! The tables of a Matroska file (MKV, WebM), made into the same ones that an MP4 file has, so that
//! the player does not care. Matroska has no table of its samples: the whole file is gone through once,
//! a window at a time, and only what stands before each block is looked at.
use super::media::{Movie, Sample, Track};

const SEGMENT: u32 = 0x18538067;
const CLUSTER: u32 = 0x1F43B675;
const INFO: u32 = 0x1549A966;
const TRACKS: u32 = 0x1654AE6B;
const GROUP: u32 = 0xA0;

/// The most that is asked for at once
const MOST: usize = 16 << 20;
/// A window, unless something needs a larger one
const WINDOW: usize = 1 << 16;
const SAMPLES: usize = 4_000_000;

struct Found { num: u64, each_ns: u64, t: Track }
pub struct Matroska {
    size: u64, pos: u64, want: usize, done: bool,
    /// nanoseconds of one tick
    scale: u64, ticks: f64, cluster: i64,
    tracks: Vec<Found>,
    /// the group of blocks that is being read: where it ends, what it added, and whether it needs others
    group_end: u64, group: Vec<(usize, usize)>, leans: bool,
    samples: usize,
}

/// A number whose length stands in its first bits: with the mark (names) or without (sizes), and its length
fn vint(d: &[u8], mark: bool) -> Option<(u64, usize)> {
    let first = *d.first()?;
    let n = first.leading_zeros() as usize + 1;
    if n > 8 || d.len() < n { return None; }
    let mut v = if mark { first as u64 } else { first as u64 & (0xff >> n) };
    for b in &d[1..n] { v = v << 8 | *b as u64; }
    Some((v, n))
}
/// Name, length (None: nobody knows) and how long this head is
fn head(d: &[u8]) -> Option<(u32, Option<u64>, usize)> {
    let (id, a) = vint(d, true)?;
    if a > 4 { return None; }
    let (n, b) = vint(&d[a..], false)?;
    Some((id as u32, (n != (1u64 << (7 * b)) - 1).then_some(n), a + b))
}
/// What lies in d
fn inside(d: &[u8]) -> impl Iterator<Item = (u32, &[u8])> {
    let mut o = 0;
    std::iter::from_fn(move || {
        let (id, n, h) = head(d.get(o..)?)?;
        let body = d.get(o + h..)?.get(..usize::try_from(n?).ok()?)?;
        o += h + body.len();
        Some((id, body))
    })
}
fn uint(d: &[u8]) -> u64 { d.iter().take(8).fold(0, |a, b| a << 8 | *b as u64) }
fn float(d: &[u8]) -> f64 { match d.len() { 4 => f32::from_bits(uint(d) as u32) as f64, 8 => f64::from_bits(uint(d)), _ => 0. } }

/// The three headers of Vorbis lie in one piece: how many follow the first, the lengths of all but the last, then they.
fn xiph(d: &[u8]) -> Option<Vec<&[u8]>> {
    let n = *d.first()? as usize + 1;
    let mut o = 1;
    let mut lens = vec![];
    for _ in 1..n { let mut l = 0usize; loop { let b = *d.get(o)?; o += 1; l += b as usize; if b != 255 { break; } } lens.push(l); }
    let mut v = vec![];
    for l in lens { v.push(d.get(o..o.checked_add(l)?)?); o += l; }
    v.push(d.get(o..)?);
    Some(v)
}

fn entry(d: &[u8]) -> Option<Found> {
    let (mut num, mut kind, mut each_ns, mut id, mut private) = (0, 0, 0, &[][..], &[][..]);
    let (mut w, mut h, mut rate, mut ch, mut coded) = (0, 0, 8000., 1, false);
    for (k, v) in inside(d) {
        match k {
            0xD7 => num = uint(v),
            0x83 => kind = uint(v),
            0x86 => id = v,
            0x63A2 => private = v,
            0x23E383 => each_ns = uint(v),
            // packed or locked blocks: the player reads them as they lie, so it cannot have these
            0x6D80 => coded = true,
            0xE0 => for (k, v) in inside(v) { match k { 0xB0 => w = uint(v) as u32, 0xBA => h = uint(v) as u32, _ => {} } },
            0xE1 => for (k, v) in inside(v) { match k { 0xB5 => rate = float(v), 0x9F => ch = uint(v) as u32, _ => {} } },
            _ => {}
        }
    }
    let video = match kind { 1 => true, 2 => false, _ => return None };
    let id = std::str::from_utf8(id).unwrap_or("").trim_end_matches('\0');
    let codec: &[u8; 4] = match id {
        "V_MPEG4/ISO/AVC" => b"avc1", "V_MPEGH/ISO/HEVC" => b"hvc1", "V_VP8" => b"vp08", "V_VP9" => b"vp09", "V_AV1" => b"av01",
        _ if id.starts_with("A_AAC") => b"mp4a", "A_OPUS" => b"mkop", "A_VORBIS" => b"mkvo", "A_FLAC" => b"mkfl", "A_MPEG/L3" => b"mkmp",
        _ => b"????",
    };
    let codec = if coded { *b"????" } else { *codec };
    let mut t = Track { video, codec, w: 0, h: 0, turn: 0, rate: 0, ch: 0, config: private.to_vec(), config2: vec![], s: vec![] };
    if video { (t.w, t.h) = (w, h); } else {
        (t.rate, t.ch) = (rate as u32, ch);
        if &codec == b"mkvo" {
            match xiph(private).as_deref() { Some([a, _, c]) => (t.config, t.config2) = (a.to_vec(), c.to_vec()), _ => t.config.clear() }
        }
    }
    Some(Found { num, each_ns, t })
}

impl Matroska {
    pub fn new(size: u64) -> Matroska { Matroska { size, pos: 0, want: WINDOW, done: size == 0, scale: 1_000_000, ticks: 0., cluster: 0, tracks: vec![], group_end: 0, group: vec![], leans: false, samples: 0 } }
    /// Which part of the file comes next: from where, and how much. None: that was all.
    pub fn wants(&self) -> Option<(u64, usize)> { (!self.done).then(|| (self.pos, (self.size - self.pos).min(self.want as u64) as usize)) }
    /// The bytes that `wants` asked for
    pub fn feed(&mut self, win: &[u8]) {
        let start = self.pos;
        let last = start.saturating_add(win.len() as u64) >= self.size;
        self.want = WINDOW;
        if win.is_empty() { self.done = true; }
        while !self.done {
            if self.pos >= self.size { self.done = true; break; }
            let at = self.pos - start;
            if at >= win.len() as u64 { break; }
            let d = &win[at as usize..];
            let Some((id, n, h)) = head(d) else {
                // cut in half by the end of the window, or not a head at all
                if d.len() >= 12 || last { self.done = true; }
                break;
            };
            if matches!(id, SEGMENT | CLUSTER | GROUP) {
                if id == GROUP { self.group_end = n.map_or(0, |n| self.pos.saturating_add(h as u64).saturating_add(n)); self.group.clear(); self.leans = false; }
                self.pos += h as u64;
                continue;
            }
            let Some(n) = n else { self.done = true; break };
            let next = self.pos.saturating_add(h as u64).saturating_add(n);
            // how much of it has to be there
            let need = match id { TRACKS | INFO => n, 0xA3 | 0xA1 => n.min(8192), 0xE7 => n.min(8), _ => 0 };
            let need = (h as u64).saturating_add(need);
            if need > d.len() as u64 {
                if last || need > MOST as u64 { self.done = true; } else { self.want = (need as usize).max(WINDOW); }
                break;
            }
            let body = &d[h..(need as usize).max(h)];
            match id {
                INFO => for (k, v) in inside(body) { match k { 0x2AD7B1 => self.scale = uint(v).max(1), 0x4489 => self.ticks = float(v), _ => {} } },
                TRACKS => for (_, e) in inside(body).filter(|e| e.0 == 0xAE) { if let Some(f) = entry(e) { self.tracks.push(f); } },
                0xE7 => self.cluster = uint(body) as i64,
                0xA3 => { self.block(body, self.pos + h as u64, n, true); }
                0xA1 => { self.block(body, self.pos + h as u64, n, false); }
                // this group of blocks needs another picture: nothing to begin with
                0xFB if self.pos < self.group_end => { self.leans = true; for &(t, i) in &self.group { self.tracks[t].t.s[i].key = false; } }
                _ => {}
            }
            self.pos = next;
        }
    }
    fn us(&self, ticks: i64) -> i64 { (ticks as i128 * self.scale as i128 / 1000).clamp(i64::MIN as i128 / 2, i64::MAX as i128 / 2) as i64 }
    /// `d`: the front of a block that is `n` bytes long and lies at `at`
    fn block(&mut self, d: &[u8], at: u64, n: u64, simple: bool) -> Option<()> {
        let (num, w) = vint(d, false)?;
        let t = self.tracks.iter().position(|t| t.num == num)?;
        let rel = i16::from_be_bytes([*d.get(w)?, *d.get(w + 1)?]) as i64;
        let flags = *d.get(w + 2)?;
        let mut o = w + 3;
        let time = self.us(self.cluster.saturating_add(rel));
        let lacing = flags >> 1 & 3;
        let mut sizes = vec![];
        if lacing == 0 {
            sizes.push(n.checked_sub(o as u64)?);
        } else {
            let count = *d.get(o)? as usize + 1;
            o += 1;
            match lacing {
                1 => for _ in 1..count { let mut l = 0u64; loop { let b = *d.get(o)?; o += 1; l += b as u64; if b != 255 { break; } } sizes.push(l); },
                3 => for k in 1..count {
                    let (v, len) = vint(d.get(o..)?, false)?;
                    o += len;
                    // the first as it is, the others as what they differ from the one before
                    let v = if k == 1 { v as i64 } else { (*sizes.last()? as i64).checked_add(v as i64 - ((1i64 << (7 * len - 1)) - 1))? };
                    sizes.push(u64::try_from(v).ok()?);
                },
                _ => sizes = vec![n.checked_sub(o as u64)? / count as u64; count - 1],
            }
            let used = sizes.iter().try_fold(o as u64, |a, s| a.checked_add(*s))?;
            sizes.push(n.checked_sub(used)?);
        }
        let in_group = !simple && at < self.group_end;
        let key = if simple { flags & 0x80 != 0 } else { !(in_group && self.leans) };
        let f = &mut self.tracks[t];
        // how long one of several in a block lasts
        let each = if f.each_ns != 0 { (f.each_ns / 1000) as i64 } else {
            let frame = match &f.t.codec { b"mp4a" => 1024, b"mkmp" => 1152, b"mkop" => 960, _ => 0 };
            let rate = if &f.t.codec == b"mkop" { 48000 } else { f.t.rate.max(1) as i64 };
            frame * 1_000_000 / rate
        };
        let mut place = at + o as u64;
        for (i, len) in sizes.into_iter().enumerate() {
            if self.samples >= SAMPLES || len > MOST as u64 || place.saturating_add(len) > self.size { break; }
            if in_group { self.group.push((t, f.t.s.len())); }
            f.t.s.push(Sample { at: place, size: len as u32, late: 0, time: time.saturating_add(i as i64 * each), key: key || !f.t.video });
            place += len;
            self.samples += 1;
        }
        Some(())
    }
    pub fn end(self) -> Option<Movie> {
        let mut us = self.us(self.ticks as i64);
        let mut tracks: Vec<Track> = self.tracks.into_iter().map(|f| f.t).filter(|t| !t.s.is_empty()).collect();
        if tracks.is_empty() { return None; }
        for t in &mut tracks {
            // The file says when a picture is seen, and keeps them in the order in which they are decoded. The player
            // wants a time of decoding that only goes up: the same times, sorted, and how late each picture is.
            if t.video {
                let mut order: Vec<i64> = t.s.iter().map(|s| s.time).collect();
                order.sort_unstable();
                for (s, d) in t.s.iter_mut().zip(order) { s.late = (s.time - d).clamp(i32::MIN as i64, i32::MAX as i64) as i32; s.time = d; }
            }
            // a file that was written as it came has no length in it
            if self.ticks <= 0. { let last = t.s.iter().map(|s| s.time + s.late as i64).max().unwrap_or(0); us = us.max(last); }
        }
        // the player takes the first of its kind: what can be played comes first
        tracks.sort_by_key(|t| !t.known());
        Some(Movie { tracks, us })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn el(id: u32, body: &[u8]) -> Vec<u8> {
        let mut v: Vec<u8> = id.to_be_bytes().into_iter().skip_while(|b| *b == 0).collect();
        v.push(0x01); v.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
        v.extend_from_slice(body);
        v
    }
    fn simple(track: u8, rel: i16, flags: u8, data: &[u8]) -> Vec<u8> { let mut b = vec![0x80 | track]; b.extend(rel.to_be_bytes()); b.push(flags); b.extend_from_slice(data); el(0xA3, &b) }
    fn read(d: &[u8]) -> Option<Movie> {
        let mut m = Matroska::new(d.len() as u64);
        while let Some((at, n)) = m.wants() { m.feed(&d[at as usize..][..n]); }
        m.end()
    }
    fn file() -> Vec<u8> {
        let video = el(0xAE, &[el(0xD7, &[1]), el(0x83, &[1]), el(0x86, b"V_MPEG4/ISO/AVC"), el(0x63A2, &[1, 100, 0, 30, 0xff, 0xe0, 0]), el(0xE0, &[el(0xB0, &[64]), el(0xBA, &[48])].concat())].concat());
        let sound = el(0xAE, &[el(0xD7, &[2]), el(0x83, &[2]), el(0x86, b"A_OPUS"), el(0x63A2, b"OpusHead\x01\x02\0\0\x80\xbb\0\0\0\0\0"), el(0xE1, &[el(0xB5, &48000f32.to_be_bytes()), el(0x9F, &[2])].concat())].concat());
        // a block larger than a window, three pictures out of order, and three sounds laced together in each of two ways
        let big = vec![7u8; WINDOW * 2];
        let xiph_lace = [vec![2u8, 3, 4], vec![1; 3], vec![2; 4], vec![3; 5]].concat();
        let ebml_lace = [vec![2u8, 0x83, 0xC0], vec![1; 3], vec![2; 4], vec![3; 5]].concat();
        let cluster = [
            el(0xE7, &[100]),
            simple(1, 0, 0x80, &big),
            simple(1, 80, 0, &[1, 2]),
            el(GROUP, &[el(0xA1, &[0x81, 0, 40, 0, 9]), el(0xFB, &[1])].concat()),
            simple(2, 0, 0x82, &xiph_lace),
            simple(2, 60, 0x86, &ebml_lace),
        ].concat();
        [el(0x1A45DFA3, &[]), el(SEGMENT, &[el(INFO, &el(0x2AD7B1, &[0x0f, 0x42, 0x40])), el(TRACKS, &[video, sound].concat()), el(CLUSTER, &cluster)].concat())].concat()
    }
    #[test]
    fn tables_of_a_matroska_file() {
        let d = file();
        let m = read(&d).unwrap();
        let v = m.tracks.iter().find(|t| t.video).unwrap();
        assert_eq!((v.w, v.h, v.s.len()), (64, 48, 3));
        assert_eq!(v.s.iter().map(|s| s.time).collect::<Vec<_>>(), [100_000, 140_000, 180_000]);
        assert_eq!(v.s.iter().map(|s| s.time + s.late as i64).collect::<Vec<_>>(), [100_000, 180_000, 140_000]);
        assert_eq!(v.s.iter().map(|s| s.key).collect::<Vec<_>>(), [true, false, false]);
        assert_eq!(v.s[0].size as usize, WINDOW * 2);
        assert_eq!(&d[v.s[1].at as usize..][..2], [1, 2]);
        let a = m.tracks.iter().find(|t| !t.video).unwrap();
        assert_eq!(a.s.iter().map(|s| s.size).collect::<Vec<_>>(), [3, 4, 5, 3, 4, 5]);
        for (s, b) in a.s.iter().zip([1, 2, 3, 1, 2, 3]) { assert!(d[s.at as usize..][..s.size as usize].iter().all(|x| *x == b)); }
        assert_eq!(a.s[1].time, 120_000);
        assert_eq!(m.us, 200_000);
    }
    /// A file that ends anywhere, or has a byte that is wrong, is not a reason to fall over or to go on for ever.
    #[test]
    fn damaged_matroska_files() {
        let d = file();
        let start = d.len() - 200;
        for n in (0..400).chain(start..d.len()) { let _ = read(&d[..n.min(d.len())]); }
        for i in (0..400).chain(start..d.len()) { for b in [0, 1, 0x80, 0xff] { let mut x = d.clone(); if i < x.len() { x[i] = b; } let _ = read(&x); } }
    }
}
