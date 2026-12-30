use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use super::boxes::{inside, make, numbers, split, u16_at, u32_at, u64_at};
use super::ts::{Demux, Frame, Picture, RATES, adts, nals};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unsupported(pub &'static str);

#[derive(Debug)]
pub enum Failed {
    Unsupported(Unsupported),
    Disk(io::Error),
}

impl From<Unsupported> for Failed {
    fn from(u: Unsupported) -> Self {
        Self::Unsupported(u)
    }
}

impl From<io::Error> for Failed {
    fn from(e: io::Error) -> Self {
        Self::Disk(e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stored {
    pub size: u64,
    pub start: f64,
    pub from: u64,
    pub era: u32,
    pub second_list: bool,
    pub head: bool,
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    at: u64,
    size: u32,
    decoded: i64,
    shown: i64,
    key: bool,
    era: u32,
    entry: u32,
}

struct Track {
    sound: bool,
    scale: u32,
    size: (u32, u32),
    entries: Vec<Vec<u8>>,
    samples: Vec<Sample>,
}

#[derive(Clone, Copy, Default)]
struct Usual {
    duration: u32,
    size: u32,
    flags: u32,
}

#[derive(Clone, Copy)]
struct Known {
    track: usize,
    scale: u32,
    entry: u32,
    usual: Usual,
    ahead: i64,
}

#[derive(Default)]
struct Era {
    pictures: Option<f64>,
    sound: Option<f64>,
    start: Option<f64>,
}

struct Joiner<W: Write> {
    out: W,
    at: u64,
    tracks: Vec<Track>,
    known: BTreeMap<(bool, u32), Known>,
    eras: BTreeMap<u32, Era>,
    cut_sound: (u32, Vec<u8>),
}

const BEFORE_MEDIA: u64 = 32 + 16;
const LEAD_IN: f64 = 0.3;

pub fn join(raw: &Path, pieces: &[Stored], to: &Path) -> Result<u64, Failed> {
    let mut from = File::open(raw)?;
    let mut file = BufWriter::with_capacity(1 << 20, File::create(to)?);
    file.write_all(&make(b"ftyp", &[b"isom", &numbers(&[512]), b"isomiso2avc1mp41"]))?;
    file.write_all(&numbers(&[1]))?;
    file.write_all(b"mdat")?;
    file.write_all(&0u64.to_be_bytes())?;
    let mut j = Joiner {
        out: file,
        at: BEFORE_MEDIA,
        tracks: Vec::new(),
        known: BTreeMap::new(),
        eras: BTreeMap::new(),
        cut_sound: (0, Vec::new()),
    };
    let mut streams = [Demux::default(), Demux::default()];
    let mut era_of = [0u32; 2];
    let mut data = Vec::new();
    let mut frames = Vec::new();
    for p in pieces {
        data.resize(usize::try_from(p.size).map_err(|_| Unsupported("a piece that is too large"))?, 0);
        from.read_exact(&mut data)?;
        j.eras.entry(p.era).or_default().start.get_or_insert(p.start);
        let list = usize::from(p.second_list);
        if p.head {
            j.beginning(&data, p.second_list)?;
        } else if looks_like_mp4(&data) {
            j.fragments(&data, p)?;
        } else {
            if era_of[list] != p.era {
                streams[list].flush(&mut frames);
                j.frames(&mut frames, era_of[list])?;
                streams[list].new_era();
                era_of[list] = p.era;
            }
            streams[list].feed(&data, &mut frames)?;
            j.frames(&mut frames, p.era)?;
        }
    }
    for (list, s) in streams.iter_mut().enumerate() {
        s.flush(&mut frames);
        j.frames(&mut frames, era_of[list])?;
    }
    j.close()
}

fn looks_like_mp4(data: &[u8]) -> bool {
    matches!(
        data.get(4..8),
        Some(b"styp" | b"moof" | b"sidx" | b"emsg" | b"prft" | b"free" | b"ftyp" | b"mdat")
    )
}

fn edit_ahead(elst: &[u8], scale: u32, movie_scale: u32) -> Option<i64> {
    let long = elst.first() == Some(&1);
    let mut waited = 0i128;
    for n in 0..(u32_at(elst, 4)? as usize).min(4) {
        let (length, from) = if long {
            (u64_at(elst, 8 + n * 20)?, u64_at(elst, 16 + n * 20)? as i64)
        } else {
            (u64::from(u32_at(elst, 8 + n * 12)?), i64::from(u32_at(elst, 12 + n * 12)? as i32))
        };
        if from >= 0 {
            return from.checked_sub(i64::try_from(waited).ok()?);
        }
        waited += i128::from(length) * i128::from(scale) / i128::from(movie_scale.max(1));
    }
    None
}

fn earliest(slot: &mut Option<f64>, at: f64) {
    if slot.is_none_or(|s| at < s) {
        *slot = Some(at);
    }
}

impl<W: Write + Seek> Joiner<W> {
    fn put(&mut self, data: &[&[u8]]) -> io::Result<(u64, u32)> {
        let start = self.at;
        for d in data {
            self.out.write_all(d)?;
            self.at += d.len() as u64;
        }
        Ok((start, (self.at - start) as u32))
    }

    fn track(&mut self, sound: bool, scale: u32) -> usize {
        self.tracks.iter().position(|t| t.sound == sound).unwrap_or_else(|| {
            self.tracks.push(Track { sound, scale, size: (0, 0), entries: Vec::new(), samples: Vec::new() });
            self.tracks.len() - 1
        })
    }

    fn entry(&mut self, track: usize, entry: Vec<u8>) -> u32 {
        let entries = &mut self.tracks[track].entries;
        let at = entries.iter().position(|e| *e == entry).unwrap_or_else(|| {
            entries.push(entry);
            entries.len() - 1
        });
        at as u32
    }

    fn beginning(&mut self, data: &[u8], second_list: bool) -> Result<(), Failed> {
        const BROKEN: Unsupported = Unsupported("a broken MP4 beginning");
        let movie = inside(data, &[b"moov"]).ok_or(BROKEN)?;
        let mut usual = BTreeMap::new();
        for b in split(inside(movie, &[b"mvex"]).unwrap_or_default())? {
            if &b.kind == b"trex"
                && let (Some(id), Some(duration), Some(size), Some(flags)) =
                    (u32_at(b.body, 4), u32_at(b.body, 12), u32_at(b.body, 16), u32_at(b.body, 20))
            {
                usual.insert(id, Usual { duration, size, flags });
            }
        }
        self.known.retain(|k, _| k.0 != second_list);
        let mvhd = inside(movie, &[b"mvhd"]).ok_or(BROKEN)?;
        let movie_scale = u32_at(mvhd, if mvhd.first() == Some(&1) { 20 } else { 12 }).ok_or(BROKEN)?;
        for b in split(movie)?.into_iter().filter(|b| &b.kind == b"trak") {
            let tkhd = inside(b.body, &[b"tkhd"]).ok_or(BROKEN)?;
            let wide = usize::from(tkhd.first() == Some(&1));
            let id = u32_at(tkhd, 12 + 8 * wide).ok_or(BROKEN)?;
            let mdhd = inside(b.body, &[b"mdia", b"mdhd"]).ok_or(BROKEN)?;
            let long = usize::from(mdhd.first() == Some(&1));
            let scale = u32_at(mdhd, 12 + 8 * long).filter(|s| *s > 0).ok_or(BROKEN)?;
            let sound = match inside(b.body, &[b"mdia", b"hdlr"]).and_then(|h| h.get(8..12)) {
                Some(b"vide") => false,
                Some(b"soun") => true,
                _ => continue,
            };
            let stsd = inside(b.body, &[b"mdia", b"minf", b"stbl", b"stsd"]).ok_or(BROKEN)?;
            let entry = split(stsd.get(8..).ok_or(BROKEN)?)?.into_iter().next().ok_or(BROKEN)?;
            if matches!(&entry.kind, b"encv" | b"enca") {
                return Err(Unsupported("a protected video").into());
            }
            let track = self.track(sound, scale);
            if !sound && self.tracks[track].size == (0, 0) {
                let size = |at: usize| u16_at(entry.body, at).map_or(0, u32::from);
                self.tracks[track].size = (size(24), size(26));
            }
            let entry = self.entry(track, entry.whole.to_vec());
            let usual = usual.get(&id).copied().unwrap_or_default();
            let ahead = inside(b.body, &[b"edts", b"elst"])
                .and_then(|e| edit_ahead(e, scale, movie_scale))
                .unwrap_or(0);
            self.known.insert((second_list, id), Known { track, scale, entry, usual, ahead });
        }
        Ok(())
    }

    fn fragments(&mut self, data: &[u8], p: &Stored) -> Result<(), Failed> {
        const BROKEN: Unsupported = Unsupported("a broken MP4 piece");
        for moof in split(data)?.into_iter().filter(|b| &b.kind == b"moof") {
            for traf in split(moof.body)?.into_iter().filter(|b| &b.kind == b"traf") {
                let parts = split(traf.body)?;
                let head = parts.iter().find(|b| &b.kind == b"tfhd").ok_or(BROKEN)?.body;
                let flags = u32_at(head, 0).ok_or(BROKEN)? & 0x00ff_ffff;
                let id = u32_at(head, 4).ok_or(BROKEN)?;
                let Some(known) = self.known.get(&(p.second_list, id)).copied() else { continue };
                let mut usual = known.usual;
                let mut at = 8;
                let mut base = moof.at as u64;
                if flags & 1 != 0 {
                    base = u64_at(head, at).and_then(|b| b.checked_sub(p.from)).ok_or(BROKEN)?;
                    at += 8;
                }
                if flags & 2 != 0 {
                    at += 4;
                }
                for (flag, slot) in [(8, &mut usual.duration), (16, &mut usual.size), (32, &mut usual.flags)]
                {
                    if flags & flag != 0 {
                        *slot = u32_at(head, at).ok_or(BROKEN)?;
                        at += 4;
                    }
                }
                let clock = parts.iter().find(|b| &b.kind == b"tfdt").map(|b| b.body);
                let rescale = |v: i64, to: u32| {
                    if known.scale == to {
                        v
                    } else {
                        (i128::from(v) * i128::from(to) / i128::from(known.scale)) as i64
                    }
                };
                let to = self.tracks[known.track].scale;
                let mut decoded = match clock {
                    Some(b) if b.first() == Some(&1) => u64_at(b, 4).ok_or(BROKEN)? as i64,
                    Some(b) => i64::from(u32_at(b, 4).ok_or(BROKEN)?),
                    None => (p.start * f64::from(known.scale)) as i64,
                };
                decoded -= known.ahead;
                let mut from = base;
                for run in parts.iter().filter(|b| &b.kind == b"trun").map(|b| b.body) {
                    let word = u32_at(run, 0).ok_or(BROKEN)?;
                    let flags = word & 0x00ff_ffff;
                    let count = u32_at(run, 4).ok_or(BROKEN)?;
                    let mut at = 8;
                    let mut next = |wanted: u32| -> Result<Option<u32>, Unsupported> {
                        if flags & wanted == 0 {
                            return Ok(None);
                        }
                        let v = u32_at(run, at).ok_or(BROKEN)?;
                        at += 4;
                        Ok(Some(v))
                    };
                    if let Some(offset) = next(1)? {
                        from = base.checked_add_signed(i64::from(offset as i32)).ok_or(BROKEN)?;
                    }
                    let mut first = next(4)?;
                    for _ in 0..count {
                        let duration = next(0x100)?.unwrap_or(usual.duration);
                        let size = next(0x200)?.unwrap_or(usual.size);
                        let own = next(0x400)?.or(first.take()).unwrap_or(usual.flags);
                        let later = i64::from(next(0x800)?.unwrap_or(0) as i32);
                        let begin = usize::try_from(from).map_err(|_| BROKEN)?;
                        let body =
                            data.get(begin..begin.checked_add(size as usize).ok_or(BROKEN)?).ok_or(BROKEN)?;
                        let (at, size) = self.put(&[body])?;
                        self.keep(
                            known.track,
                            Sample {
                                at,
                                size,
                                decoded: rescale(decoded, to),
                                shown: rescale(decoded + later, to),
                                key: own & 0x0001_0000 == 0,
                                era: p.era,
                                entry: known.entry,
                            },
                        );
                        decoded = decoded.checked_add(i64::from(duration)).ok_or(BROKEN)?;
                        from += u64::from(size);
                    }
                }
            }
        }
        Ok(())
    }

    fn keep(&mut self, track: usize, s: Sample) {
        let t = &mut self.tracks[track];
        let at = s.shown as f64 / f64::from(t.scale);
        let era = self.eras.entry(s.era).or_default();
        earliest(if t.sound { &mut era.sound } else { &mut era.pictures }, at);
        t.samples.push(s);
    }

    fn frames(&mut self, frames: &mut Vec<Frame>, era: u32) -> Result<(), Failed> {
        for f in frames.drain(..) {
            if f.sound { self.sound(&f, era)? } else { self.picture(&f, era)? }
        }
        Ok(())
    }

    fn picture(&mut self, f: &Frame, era: u32) -> Result<(), Failed> {
        let all = nals(&f.data);
        let kind = |n: &&[u8]| n[0] & 31;
        let sps = all.iter().copied().find(|n| kind(n) == 7 && n.len() > 4);
        let pps: Vec<&[u8]> = all.iter().copied().filter(|n| kind(n) == 8).collect();
        let recovers = all.iter().any(|n| kind(n) == 6 && n.get(1) == Some(&6));
        let track = self.track(false, 90_000);
        let entry = match (sps, pps.is_empty()) {
            (Some(sps), false) => {
                let seen = Picture::of(sps).ok_or(Unsupported("pictures whose size is not readable"))?;
                if self.tracks[track].size == (0, 0) {
                    self.tracks[track].size = seen.size;
                }
                self.entry(track, avc1(sps, &pps, &seen))
            }
            _ => match self.tracks[track].samples.last() {
                Some(s) => s.entry,
                None => return Ok(()),
            },
        };
        let kept: Vec<&[u8]> = all.iter().copied().filter(|n| !matches!(kind(n), 7 | 8 | 9 | 12)).collect();
        if kept.is_empty() {
            return Ok(());
        }
        let lengths: Vec<[u8; 4]> = kept.iter().map(|n| (n.len() as u32).to_be_bytes()).collect();
        let parts: Vec<&[u8]> = kept.iter().zip(&lengths).flat_map(|(n, l)| [&l[..], *n]).collect();
        let key = kept.iter().any(|n| kind(n) == 5) || (recovers && sps.is_some());
        let (at, size) = self.put(&parts)?;
        self.keep(track, Sample { at, size, decoded: f.decoded, shown: f.shown, key, era, entry });
        Ok(())
    }

    fn sound(&mut self, f: &Frame, era: u32) -> Result<(), Failed> {
        let (cut_era, mut data) = std::mem::take(&mut self.cut_sound);
        if cut_era != era {
            data.clear();
        }
        let mut n = if data.is_empty() { 0i64 } else { -1 };
        data.extend_from_slice(&f.data);
        let mut at = 0;
        loop {
            let left = &data[at..];
            let Some(h) = adts(left) else {
                if left.len() < 7 {
                    break;
                }
                at += 1 + left[1..].iter().position(|b| *b == 0xff).unwrap_or(left.len() - 1);
                n = n.max(0);
                continue;
            };
            let Some(body) = left.get(h.head..h.length) else { break };
            let rate = RATES[usize::from(h.rate_index)];
            let track = self.track(true, rate);
            let entry = self.entry(track, mp4a(h.object, h.rate_index, h.channels, rate));
            let scale = i64::from(self.tracks[track].scale);
            let when = f.shown * scale / 90_000 + n * 1024 * scale / i64::from(rate);
            let when = match self.tracks[track].samples.last() {
                Some(last) if last.era == era => {
                    let due = last.decoded + 1024 * scale / i64::from(rate);
                    if when < due - 1024 {
                        at += h.length;
                        n += 1;
                        continue;
                    }
                    if when <= due + 1024 { due } else { when }
                }
                _ => when,
            };
            let (place, size) = self.put(&[body])?;
            self.keep(track, Sample { at: place, size, decoded: when, shown: when, key: true, era, entry });
            at += h.length;
            n += 1;
        }
        self.cut_sound = (era, data[at..].to_vec());
        Ok(())
    }

    fn close(mut self) -> Result<u64, Failed> {
        self.tracks.retain(|t| !t.samples.is_empty());
        if self.tracks.is_empty() {
            return Err(Unsupported("no pictures and no sound").into());
        }
        let first_start = self.eras.values().find_map(|e| e.start).unwrap_or(0.0);
        let moves: BTreeMap<u32, f64> = self
            .eras
            .iter()
            .filter_map(|(n, e)| {
                let first = e.pictures.or(e.sound)?;
                Some((*n, e.start.unwrap_or(0.0) - first_start - first))
            })
            .collect();
        for t in &mut self.tracks {
            settle(t, &moves);
        }
        let shown_first =
            |t: &Track| t.samples.iter().map(|s| s.shown).min().unwrap_or(0) as f64 / f64::from(t.scale);
        let first = self.tracks.iter().map(shown_first).fold(f64::INFINITY, f64::min);
        let pictures = self.tracks.iter().find(|t| !t.sound).map(shown_first);
        let zero = pictures.filter(|p| p - first < LEAD_IN).unwrap_or(first);
        let mut traks = Vec::new();
        let mut longest = 0;
        for (n, t) in self.tracks.iter().enumerate() {
            let (trak, duration) = trak(t, n as u32 + 1, shown_first(t) - zero)?;
            longest = longest.max(duration);
            traks.push(trak);
        }
        let mut mvhd = numbers(&[0, 0, 0, 1000, longest, 0x0001_0000, 0x0100_0000, 0, 0]);
        mvhd.extend(matrix());
        mvhd.extend(numbers(&[0, 0, 0, 0, 0, 0, self.tracks.len() as u32 + 1]));
        let mvhd = make(b"mvhd", &[&mvhd]);
        let mut parts: Vec<&[u8]> = vec![&mvhd];
        parts.extend(traks.iter().map(Vec::as_slice));
        let moov = make(b"moov", &parts);
        self.out.write_all(&moov)?;
        self.out.seek(SeekFrom::Start(BEFORE_MEDIA - 8))?;
        self.out.write_all(&(self.at - BEFORE_MEDIA + 16).to_be_bytes())?;
        self.out.flush()?;
        Ok(self.at + moov.len() as u64)
    }
}

fn settle(t: &mut Track, moves: &BTreeMap<u32, f64>) {
    let mut before: Option<i64> = None;
    for s in &mut t.samples {
        let by = (moves.get(&s.era).copied().unwrap_or(0.0) * f64::from(t.scale)).round() as i64;
        s.decoded += by;
        s.shown += by;
        if let Some(b) = before
            && s.decoded <= b
        {
            s.decoded = b + 1;
        }
        s.shown = s.shown.max(s.decoded);
        before = Some(s.decoded);
    }
}

fn matrix() -> Vec<u8> {
    numbers(&[0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000])
}

fn runs(values: impl Iterator<Item = u32>) -> Vec<u8> {
    let mut list: Vec<(u32, u32)> = Vec::new();
    for v in values {
        match list.last_mut() {
            Some((count, value)) if *value == v => *count += 1,
            _ => list.push((1, v)),
        }
    }
    let mut out = numbers(&[0, list.len() as u32]);
    out.extend(list.iter().flat_map(|(count, value)| numbers(&[*count, *value])));
    out
}

fn whole_frames(lead: u64, sound: bool) -> u64 {
    let near = (lead + 512) / 1024 * 1024;
    if sound && near.abs_diff(lead) <= 4 { near } else { lead }
}

fn trak(t: &Track, id: u32, late: f64) -> Result<(Vec<u8>, u32), Failed> {
    let s = &t.samples;
    let too_long = Unsupported("a video that is too long for one MP4");
    let gaps: Vec<u32> = s
        .windows(2)
        .map(|w| u32::try_from(w[1].decoded - w[0].decoded).map_err(|_| too_long))
        .collect::<Result<_, _>>()?;
    let last = gaps.last().copied().unwrap_or(if t.sound { 1024 } else { t.scale / 30 });
    let total = (s[s.len() - 1].decoded - s[0].decoded) as u64 + u64::from(last);
    let first_shown = s.iter().map(|x| x.shown).min().unwrap_or(0);
    let lead = whole_frames(((-late).max(0.0) * f64::from(t.scale)).round() as u64, t.sound).min(total);
    let skip = ((first_shown - s[0].decoded).max(0) as u64 + lead).min(total);
    let to_movie = |v: u64| u32::try_from(v * 1000 / u64::from(t.scale)).map_err(|_| too_long);
    let played = to_movie(total - lead)?;
    let wait = (late * 1000.0).round().max(0.0) as u32;
    let mut stbl = vec![{
        let mut head = numbers(&[0, t.entries.len() as u32]);
        head.extend(t.entries.concat());
        make(b"stsd", &[&head])
    }];
    stbl.push(make(b"stts", &[&runs(gaps.iter().copied().chain([last]))]));
    if s.iter().any(|x| x.shown != x.decoded) {
        stbl.push(make(b"ctts", &[&runs(s.iter().map(|x| (x.shown - x.decoded) as u32))]));
    }
    if s.iter().any(|x| !x.key) {
        let keys: Vec<u32> = (1..).zip(s).filter(|(_, x)| x.key).map(|(n, _)| n).collect();
        stbl.push(make(b"stss", &[&numbers(&[0, keys.len() as u32]), &numbers(&keys)]));
    }
    let (mut chunks, mut starts): (Vec<[u32; 3]>, Vec<u64>) = (Vec::new(), Vec::new());
    let (mut count, mut entry, mut end) = (0u32, 0, u64::MAX);
    let mut close = |count: u32, entry: u32, number: usize| {
        if count > 0 && chunks.last().is_none_or(|c| c[1] != count || c[2] != entry + 1) {
            chunks.push([number as u32, count, entry + 1]);
        }
    };
    for x in s {
        if x.at != end || x.entry != entry {
            close(count, entry, starts.len());
            starts.push(x.at);
            count = 0;
            entry = x.entry;
        }
        count += 1;
        end = x.at + u64::from(x.size);
    }
    close(count, entry, starts.len());
    stbl.push(make(b"stsc", &[&numbers(&[0, chunks.len() as u32]), &numbers(chunks.as_flattened())]));
    let sizes: Vec<u32> = s.iter().map(|x| x.size).collect();
    stbl.push(make(b"stsz", &[&numbers(&[0, 0, sizes.len() as u32]), &numbers(&sizes)]));
    let starts64: Vec<u8> = starts.iter().flat_map(|a| a.to_be_bytes()).collect();
    stbl.push(make(b"co64", &[&numbers(&[0, starts.len() as u32]), &starts64]));

    let volume = if t.sound { 0x0100_0000 } else { 0 };
    let mut tkhd = numbers(&[3, 0, 0, id, 0, played + wait, 0, 0, 0, volume]);
    tkhd.extend(matrix());
    tkhd.extend(numbers(&[t.size.0 << 16, t.size.1 << 16]));
    let mut edits = Vec::new();
    if wait > 0 {
        edits.push([wait, u32::MAX, 0x0001_0000]);
    }
    let skip = u32::try_from(skip).map_err(|_| too_long)?;
    edits.push([played, skip, 0x0001_0000]);
    let elst = make(b"elst", &[&numbers(&[0, edits.len() as u32]), &numbers(edits.as_flattened())]);
    let long = total.to_be_bytes();
    let mdhd =
        make(b"mdhd", &[&numbers(&[0x0100_0000, 0, 0, 0, 0, t.scale]), &long, &numbers(&[0x55c4_0000])]);
    let (kind, name, media): (&[u8; 4], &[u8], Vec<u8>) = if t.sound {
        (b"soun", b"Sound\0", make(b"smhd", &[&numbers(&[0, 0])]))
    } else {
        (b"vide", b"Pictures\0", make(b"vmhd", &[&numbers(&[1, 0, 0])]))
    };
    let hdlr = make(b"hdlr", &[&numbers(&[0, 0]), kind, &numbers(&[0, 0, 0]), name]);
    let dinf = make(b"dinf", &[&make(b"dref", &[&numbers(&[0, 1]), &make(b"url ", &[&numbers(&[1])])])]);
    let stbl = make(b"stbl", &stbl.iter().map(Vec::as_slice).collect::<Vec<_>>());
    let minf = make(b"minf", &[&media, &dinf, &stbl]);
    let mdia = make(b"mdia", &[&mdhd, &hdlr, &minf]);
    Ok((make(b"trak", &[&make(b"tkhd", &[&tkhd]), &make(b"edts", &[&elst]), &mdia]), played + wait))
}

fn avc1(sps: &[u8], pps: &[&[u8]], seen: &Picture) -> Vec<u8> {
    let size = seen.size;
    let mut c = vec![1, sps[1], sps[2], sps[3], 0xff, 0xe1];
    c.extend((sps.len() as u16).to_be_bytes());
    c.extend(sps);
    let mut own: Vec<&[u8]> = Vec::new();
    for p in pps {
        if !own.contains(p) && own.len() < 255 {
            own.push(p);
        }
    }
    c.push(own.len() as u8);
    for p in own {
        c.extend((p.len() as u16).to_be_bytes());
        c.extend(p);
    }
    if matches!(sps[1], 100 | 110 | 122 | 144) {
        c.extend([0xfc | seen.chroma, 0xf8 | seen.deep.0, 0xf8 | seen.deep.1, 0]);
    }
    let mut e = numbers(&[0, 1, 0, 0, 0, 0]);
    e.extend(numbers(&[size.0 << 16 | size.1, 0x0048_0000, 0x0048_0000, 0, 0x0001_0000]));
    e.extend([0; 30]);
    e.extend([0, 0x18, 0xff, 0xff]);
    make(b"avc1", &[&e, &make(b"avcC", &[&c])])
}

fn mp4a(object: u8, rate_index: u8, channels: u8, rate: u32) -> Vec<u8> {
    let setup = [object << 3 | rate_index >> 1, rate_index << 7 | channels << 3];
    let mut es = numbers(&[0]);
    es.extend([3, 25, 0, 1, 0, 4, 17, 0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5, 2]);
    es.extend(setup);
    es.extend([6, 1, 2]);
    let mut e = numbers(&[0, 1, 0, 0]);
    let channels = if channels == 7 { 8 } else { u32::from(channels) };
    e.extend(numbers(&[channels << 16 | 16, 0, if rate < 65_536 { rate << 16 } else { 0 }]));
    make(b"mp4a", &[&e, &make(b"esds", &[&es])])
}
