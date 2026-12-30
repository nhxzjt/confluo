use std::collections::HashMap;

use super::join::Unsupported;

const PACKET: usize = 188;
const H264: u8 = 0x1b;
const AAC: u8 = 0x0f;
const USUAL_STEP: i64 = 3_003;
const MOST_UNTIMED: usize = 1_000;

type Time = Option<(i64, i64)>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub sound: bool,
    pub shown: i64,
    pub decoded: i64,
    pub data: Vec<u8>,
}

#[derive(Default)]
struct Gathering {
    data: Vec<u8>,
    started: bool,
    held: Option<Frame>,
    cutter: Cutter,
}

#[derive(Default)]
struct Cutter {
    data: Vec<u8>,
    looked: usize,
    times: Vec<(usize, i64, i64)>,
    begins: Option<usize>,
    drawn: bool,
    fields: bool,
    held: Option<Frame>,
    untimed: Vec<Vec<u8>>,
    step: i64,
}

impl Cutter {
    fn feed(&mut self, body: &[u8], times: Time) -> Vec<(Vec<u8>, Time)> {
        if let Some((shown, decoded)) = times {
            self.times.push((self.data.len(), shown, decoded));
        }
        self.data.extend_from_slice(body);
        let mut cut = Vec::new();
        let mut i = self.looked;
        while i + 5 <= self.data.len() {
            let d = &self.data[i..i + 5];
            if d[2] > 1 {
                i += 3;
                continue;
            }
            if d[..3] != [0, 0, 1] {
                i += 1;
                continue;
            }
            let slice = matches!(d[3] & 31, 1 | 5);
            let next =
                self.drawn && if slice { d[4] & 0x80 != 0 } else { matches!(d[3] & 31, 6..=9 | 14..=18) };
            if next {
                cut.extend(self.cut(i));
            }
            self.begins.get_or_insert(i);
            self.drawn |= slice;
            i += 3;
        }
        self.looked = i;
        if let Some(from) = self.begins.filter(|f| *f > 0) {
            self.data.drain(..from);
            self.looked -= from;
            self.begins = Some(0);
            for t in &mut self.times {
                t.0 = t.0.saturating_sub(from);
            }
        }
        cut
    }

    fn cut(&mut self, end: usize) -> Option<(Vec<u8>, Time)> {
        let from = self.begins.replace(end)?;
        self.drawn = false;
        let time = self.times.iter().take_while(|t| t.0 <= from).last().map(|t| (t.1, t.2));
        self.times.retain(|t| t.0 > from);
        Some((self.data[from..end].to_vec(), time))
    }

    fn picture(&mut self, data: Vec<u8>, time: Time, out: &mut Vec<Frame>) {
        if let Some(sps) = nals(&data).into_iter().find(|n| n[0] & 31 == 7) {
            self.fields = Picture::of(sps).is_some_and(|p| p.fields);
        }
        match (time, &mut self.held) {
            (Some((shown, decoded)), _) => {
                self.release(Some(decoded), out);
                self.held = Some(Frame { sound: false, shown, decoded, data });
            }
            (None, Some(held)) if self.fields => {
                self.untimed.last_mut().unwrap_or(&mut held.data).extend_from_slice(&data);
            }
            (None, Some(_)) => {
                self.untimed.push(data);
                if self.untimed.len() > MOST_UNTIMED {
                    self.release(None, out);
                }
            }
            (None, None) => {}
        }
    }

    fn release(&mut self, next: Option<i64>, out: &mut Vec<Frame>) {
        let Some(held) = self.held.take() else { return };
        let count = self.untimed.len() as i64 + 1;
        if let Some(step) = next.map(|n| (n - held.decoded) / count).filter(|s| (1..90_000).contains(s)) {
            self.step = step;
        }
        let step = if self.step > 0 { self.step } else { USUAL_STEP };
        let (shown, decoded) = (held.shown, held.decoded);
        out.push(held);
        for (n, data) in (1..).zip(self.untimed.drain(..)) {
            out.push(Frame { sound: false, shown: shown + n * step, decoded: decoded + n * step, data });
        }
        if next.is_none() && count > 1 {
            self.held = out.pop();
        }
    }
}

#[derive(Default)]
pub struct Demux {
    table: Option<u16>,
    streams: HashMap<u16, bool>,
    gathering: HashMap<u16, Gathering>,
    last: Option<i64>,
}

fn stamp(b: &[u8]) -> Option<i64> {
    let b: &[u8; 5] = b.get(..5)?.try_into().ok()?;
    Some(
        (i64::from(b[0] >> 1) & 7) << 30
            | i64::from(b[1]) << 22
            | i64::from(b[2] >> 1) << 15
            | i64::from(b[3]) << 7
            | i64::from(b[4] >> 1),
    )
}

pub fn unwrap_stamp(raw: i64, last: Option<i64>) -> i64 {
    const TURN: i64 = 1 << 33;
    let Some(last) = last else { return raw };
    let turns = (last - raw + TURN / 2).div_euclid(TURN);
    raw + turns * TURN
}

fn first_packet(data: &[u8]) -> Option<usize> {
    (0..data.len().min(PACKET * 64))
        .find(|&i| data[i] == 0x47 && (1..4).all(|n| data.get(i + n * PACKET).is_none_or(|b| *b == 0x47)))
}

fn tag_length(data: &[u8]) -> usize {
    if data.len() < 10 || !data.starts_with(b"ID3") {
        return 0;
    }
    10 + data[6..10].iter().fold(0usize, |n, b| n << 7 | usize::from(b & 0x7f))
}

fn tag_stamp(tag: &[u8]) -> Option<i64> {
    const OWNER: &[u8] = b"com.apple.streaming.transportStreamTimestamp\0";
    let at = tag.windows(OWNER.len()).position(|w| w == OWNER)? + OWNER.len();
    let raw: [u8; 8] = tag.get(at..at + 8)?.try_into().ok()?;
    Some((u64::from_be_bytes(raw) & ((1 << 33) - 1)) as i64)
}

impl Demux {
    pub fn feed(&mut self, data: &[u8], out: &mut Vec<Frame>) -> Result<(), Unsupported> {
        let tag = tag_length(data).min(data.len());
        let bare = &data[tag..];
        if bare.len() > 1 && bare[0] == 0xff && bare[1] & 0xf6 == 0xf0 {
            let raw = tag_stamp(&data[..tag]).ok_or(Unsupported("sound without a time"))?;
            let at = unwrap_stamp(raw, self.last);
            self.last = Some(at);
            out.push(Frame { sound: true, shown: at, decoded: at, data: bare.to_vec() });
            return Ok(());
        }
        let start = first_packet(data).ok_or(Unsupported("not a transport stream"))?;
        for packet in data[start..].as_chunks::<PACKET>().0 {
            if packet[0] != 0x47 {
                return Err(Unsupported("a broken transport stream"));
            }
            let begins = packet[1] & 0x40 != 0;
            let pid = u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]);
            let mut at = 4;
            if packet[3] & 0x20 != 0 {
                at += 1 + usize::from(packet[4]);
            }
            if packet[3] & 0x10 == 0 || at >= PACKET {
                continue;
            }
            let body = &packet[at..];
            if pid == 0 {
                self.table = self.table.or_else(|| table_of(body));
            } else if Some(pid) == self.table {
                self.streams_of(body)?;
            } else if let Some(&sound) = self.streams.get(&pid) {
                if begins {
                    self.finish(pid, sound, out);
                    self.gathering.entry(pid).or_default().started = true;
                }
                let g = self.gathering.entry(pid).or_default();
                if g.started {
                    g.data.extend_from_slice(body);
                }
            }
        }
        Ok(())
    }

    pub fn flush(&mut self, out: &mut Vec<Frame>) {
        let mut all: Vec<(u16, bool)> = self.streams.iter().map(|(p, s)| (*p, *s)).collect();
        all.sort_unstable();
        for (pid, sound) in all {
            self.finish(pid, sound, out);
            let Some(g) = self.gathering.get_mut(&pid) else { continue };
            let end = g.cutter.data.len();
            if let Some((data, time)) = g.cutter.cut(end) {
                g.cutter.picture(data, time, out);
            }
            g.cutter.release(None, out);
            out.extend(g.cutter.held.take());
            out.extend(g.held.take());
        }
    }

    pub fn new_era(&mut self) {
        *self = Self::default();
    }

    fn streams_of(&mut self, body: &[u8]) -> Result<(), Unsupported> {
        if !self.streams.is_empty() {
            return Ok(());
        }
        let Some(section) = body.get(1 + usize::from(body[0])..) else { return Ok(()) };
        if section.len() < 12 || section[0] != 2 {
            return Ok(());
        }
        let length = usize::from(section[1] & 0x0f) << 8 | usize::from(section[2]);
        let end = (3 + length).saturating_sub(4);
        let mut at = 12 + (usize::from(section[10] & 0x0f) << 8 | usize::from(section[11]));
        let (mut pictures, mut sound) = (false, false);
        while at + 5 <= end && at + 5 <= section.len() {
            let pid = u16::from(section[at + 1] & 0x1f) << 8 | u16::from(section[at + 2]);
            match section[at] {
                H264 if !pictures => {
                    pictures = true;
                    self.streams.insert(pid, false);
                }
                AAC if !sound => {
                    sound = true;
                    self.streams.insert(pid, true);
                }
                H264 | AAC | 0x05 | 0x0d | 0x15 | 0x86 => {}
                _ => return Err(Unsupported("a kind of picture or sound that MP4 joining does not know")),
            }
            at += 5 + (usize::from(section[at + 3] & 0x0f) << 8 | usize::from(section[at + 4]));
        }
        if self.streams.is_empty() { Err(Unsupported("no pictures and no sound")) } else { Ok(()) }
    }

    fn finish(&mut self, pid: u16, sound: bool, out: &mut Vec<Frame>) {
        let Some(g) = self.gathering.get_mut(&pid) else { return };
        let data = std::mem::take(&mut g.data);
        g.started = false;
        if data.len() < 9 || data[..3] != [0, 0, 1] {
            return;
        }
        let declared = usize::from(data[4]) << 8 | usize::from(data[5]);
        let end = if declared == 0 { data.len() } else { (6 + declared).min(data.len()) };
        let Some(body) = data.get(9 + usize::from(data[8])..end).filter(|b| !b.is_empty()) else { return };
        let times = if data[7] & 0x80 == 0 { None } else { data.get(9..).and_then(stamp) };
        let raw_decoded = if data[7] & 0x40 != 0 { data.get(14..).and_then(stamp) } else { None };
        let times = times.map(|raw| {
            let shown = unwrap_stamp(raw, self.last);
            self.last = Some(shown);
            (shown, raw_decoded.map_or(shown, |d| unwrap_stamp(d, Some(shown))))
        });
        if !sound {
            for (data, time) in g.cutter.feed(body, times) {
                g.cutter.picture(data, time, out);
            }
            return;
        }
        match (times, &mut g.held) {
            (Some((shown, decoded)), held) => {
                out.extend(held.replace(Frame { sound, shown, decoded, data: body.to_vec() }));
            }
            (None, Some(held)) => held.data.extend_from_slice(body),
            (None, None) => {}
        }
    }
}

fn table_of(body: &[u8]) -> Option<u16> {
    let section = body.get(1 + usize::from(*body.first()?)..)?;
    let length = usize::from(section.get(1)? & 0x0f) << 8 | usize::from(*section.get(2)?);
    let programs = section.get(8..(3 + length).saturating_sub(4).min(section.len()))?;
    programs
        .as_chunks::<4>()
        .0
        .iter()
        .find(|p| p[0] != 0 || p[1] != 0)
        .map(|p| u16::from(p[2] & 0x1f) << 8 | u16::from(p[3]))
}

pub fn nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i + 2] > 1 {
            i += 3;
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut found = Vec::with_capacity(starts.len());
    for (n, s) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(data.len());
        let nal = &data[s + 3..end];
        let kept = nal.iter().rposition(|b| *b != 0).map_or(0, |p| p + 1);
        if kept > 0 {
            found.push(&nal[..kept]);
        }
    }
    found
}

struct Bits {
    data: Vec<u8>,
    at: usize,
}

impl Bits {
    fn of(nal: &[u8]) -> Self {
        let mut data = Vec::with_capacity(nal.len());
        let mut zeros = 0;
        for &b in nal.iter().skip(1) {
            if zeros >= 2 && b == 3 {
                zeros = 0;
                continue;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            data.push(b);
        }
        Self { data, at: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let b = self.data.get(self.at / 8)? >> (7 - self.at % 8) & 1;
        self.at += 1;
        Some(u32::from(b))
    }

    fn bits(&mut self, n: u32) -> Option<u32> {
        (0..n).try_fold(0u32, |v, _| Some(v << 1 | self.bit()?))
    }

    fn number(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.bits(zeros)?)
    }

    fn signed(&mut self) -> Option<i32> {
        let n = i64::from(self.number()?);
        Some((if n % 2 == 1 { (n + 1) / 2 } else { -(n / 2) }) as i32)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Picture {
    pub size: (u32, u32),
    pub chroma: u8,
    pub deep: (u8, u8),
    pub fields: bool,
}

impl Picture {
    pub fn of(sps: &[u8]) -> Option<Self> {
        let mut b = Bits::of(sps);
        let profile = b.bits(8)?;
        b.bits(16)?;
        b.number()?;
        let (mut chroma, mut separate, mut deep) = (1, 0, (0, 0));
        if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
            chroma = b.number()?;
            if chroma == 3 {
                separate = b.bit()?;
            }
            deep = (b.number()?.min(7) as u8, b.number()?.min(7) as u8);
            b.bit()?;
            if b.bit()? == 1 {
                for list in 0..if chroma == 3 { 12 } else { 8 } {
                    if b.bit()? == 1 {
                        let (mut last, mut next) = (8i32, 8i32);
                        for _ in 0..if list < 6 { 16 } else { 64 } {
                            if next != 0 {
                                next = (last + b.signed()?).rem_euclid(256);
                            }
                            last = if next == 0 { last } else { next };
                        }
                    }
                }
            }
        }
        b.number()?;
        match b.number()? {
            0 => {
                b.number()?;
            }
            1 => {
                b.bit()?;
                b.signed()?;
                b.signed()?;
                for _ in 0..b.number()?.min(255) {
                    b.signed()?;
                }
            }
            _ => {}
        }
        b.number()?;
        b.bit()?;
        let wide = b.number()?.checked_add(1)?.checked_mul(16)?;
        let tall = b.number()?.checked_add(1)?;
        let whole_frames = b.bit()?;
        if whole_frames == 0 {
            b.bit()?;
        }
        let tall = tall.checked_mul(16 * (2 - whole_frames))?;
        b.bit()?;
        let mut cut = (0, 0);
        if b.bit()? == 1 {
            let (left, right, top, bottom) = (b.number()?, b.number()?, b.number()?, b.number()?);
            let kind = if separate == 1 { 0 } else { chroma };
            let across = if kind == 1 || kind == 2 { 2 } else { 1 };
            let down = if kind == 1 { 2 } else { 1 } * (2 - whole_frames);
            cut =
                (left.checked_add(right)?.checked_mul(across)?, top.checked_add(bottom)?.checked_mul(down)?);
        }
        let size = (wide.checked_sub(cut.0)?, tall.checked_sub(cut.1)?);
        (size.0 > 0 && size.1 > 0 && size.0 <= 16384 && size.1 <= 16384).then_some(())?;
        Some(Self { size, chroma: chroma.min(3) as u8, deep, fields: whole_frames == 0 })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Adts {
    pub object: u8,
    pub rate_index: u8,
    pub channels: u8,
    pub head: usize,
    pub length: usize,
}

pub const RATES: [u32; 13] =
    [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];

pub fn adts(data: &[u8]) -> Option<Adts> {
    let h = data.get(..7)?;
    if h[0] != 0xff || h[1] & 0xf6 != 0xf0 {
        return None;
    }
    let found = Adts {
        object: (h[2] >> 6) + 1,
        rate_index: h[2] >> 2 & 15,
        channels: (h[2] & 1) << 2 | h[3] >> 6,
        head: if h[1] & 1 == 1 { 7 } else { 9 },
        length: usize::from(h[3] & 3) << 11 | usize::from(h[4]) << 3 | usize::from(h[5] >> 5),
    };
    (found.length > found.head && usize::from(found.rate_index) < RATES.len() && h[6] & 3 == 0)
        .then_some(found)
}
