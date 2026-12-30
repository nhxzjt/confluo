use std::collections::HashMap;

use url::Url;

use crate::error::{Error, Result};

pub const MOST_PIECES: usize = 200_000;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Key {
    pub url: Url,
    pub iv: [u8; 16],
}

#[derive(Debug, Clone, PartialEq)]
pub struct Piece {
    pub url: Url,
    pub range: Option<(u64, u64)>,
    pub key: Option<Key>,
    pub start: f64,
    pub seconds: f64,
    pub era: u32,
    pub head: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Media {
    pub pieces: Vec<Piece>,
    pub seconds: f64,
    pub ended: bool,
    pub protected: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub url: Url,
    pub bandwidth: u64,
    pub height: u32,
    pub pictures: bool,
    pub usual: bool,
    pub sound: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Sound {
    pub group: String,
    pub url: Option<Url>,
    pub default: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Playlist {
    Choices { choices: Vec<Choice>, sounds: Vec<Sound>, protected: bool },
    Media(Media),
}

fn bad(what: &str) -> Error {
    Error::Protocol(format!("the video list cannot be read: {what}"))
}

fn attributes(text: &str) -> HashMap<String, String> {
    let mut found = HashMap::new();
    let mut rest = text;
    while let Some((name, after)) = rest.split_once('=') {
        let (value, next) = match after.strip_prefix('"') {
            Some(quoted) => match quoted.split_once('"') {
                Some((value, next)) => (value, next.strip_prefix(',').unwrap_or(next)),
                None => (quoted, ""),
            },
            None => after.split_once(',').unwrap_or((after, "")),
        };
        found.insert(name.trim().to_ascii_uppercase(), value.trim().to_string());
        rest = next;
    }
    found
}

fn iv_of(text: &str) -> Option<[u8; 16]> {
    let digits = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X"))?;
    (digits.len() <= 32 && !digits.is_empty()).then_some(())?;
    Some(u128::from_str_radix(digits, 16).ok()?.to_be_bytes())
}

fn range_of(text: &str, after: u64) -> Option<(u64, u64)> {
    let (length, start) = match text.split_once('@') {
        Some((length, start)) => (length.trim().parse().ok()?, start.trim().parse().ok()?),
        None => (text.trim().parse().ok()?, after),
    };
    (length > 0u64).then_some(())?;
    start.checked_add(length)?;
    Some((start, length))
}

enum Lock {
    Open,
    Key(Url, Option<[u8; 16]>),
    Protected,
}

fn lock_of(a: &HashMap<String, String>, base: &Url) -> Result<Lock> {
    let usual = a.get("KEYFORMAT").is_none_or(|f| f.eq_ignore_ascii_case("identity"));
    match a.get("METHOD").map(String::as_str) {
        Some("NONE") | None => Ok(Lock::Open),
        Some("AES-128") if usual => {
            let uri = a.get("URI").ok_or_else(|| bad("a key without an address"))?;
            let url = base.join(uri).map_err(|_| bad("the address of a key"))?;
            Ok(Lock::Key(url, a.get("IV").and_then(|v| iv_of(v))))
        }
        Some(_) => Ok(Lock::Protected),
    }
}

pub fn parse(text: &str, base: &Url) -> Result<Playlist> {
    let mut lines = text.trim_start_matches('\u{feff}').lines().map(str::trim).filter(|l| !l.is_empty());
    if !lines.next().is_some_and(|l| l.starts_with("#EXTM3U")) {
        return Err(bad("it does not start like one"));
    }
    if text.contains("#EXT-X-STREAM-INF") { choices(lines, base) } else { media(lines, base) }
}

fn choices<'a>(lines: impl Iterator<Item = &'a str>, base: &Url) -> Result<Playlist> {
    let (mut choices, mut sounds, mut protected, mut pending) = (Vec::new(), Vec::new(), false, None);
    for line in lines {
        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending = Some(attributes(rest));
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA:") {
            let a = attributes(rest);
            if a.get("TYPE").is_some_and(|t| t == "AUDIO") {
                let url = match a.get("URI") {
                    Some(u) => Some(base.join(u).map_err(|_| bad("the address of a sound track"))?),
                    None => None,
                };
                let default = a.get("DEFAULT").is_some_and(|d| d == "YES");
                sounds.push(Sound { group: a.get("GROUP-ID").cloned().unwrap_or_default(), url, default });
            }
        } else if let Some(rest) = line.strip_prefix("#EXT-X-SESSION-KEY:") {
            protected |= matches!(lock_of(&attributes(rest), base)?, Lock::Protected);
        } else if !line.starts_with('#')
            && let Some(a) = pending.take()
        {
            let codecs = a.get("CODECS").cloned().unwrap_or_default();
            let height = a
                .get("RESOLUTION")
                .and_then(|r| r.split_once(['x', 'X']))
                .and_then(|(_, h)| h.parse().ok())
                .unwrap_or(0);
            let only_sound = |c: &str| {
                c.trim().starts_with("mp4a") || c.trim().starts_with("ac-3") || c.trim().starts_with("ec-3")
            };
            choices.push(Choice {
                url: base.join(line).map_err(|_| bad("the address of a quality"))?,
                bandwidth: a.get("BANDWIDTH").and_then(|b| b.parse().ok()).unwrap_or(0),
                height,
                usual: codecs
                    .split(',')
                    .map(str::trim)
                    .all(|c| c.is_empty() || c.starts_with("avc") || c.starts_with("mp4a")),
                pictures: height > 0 || codecs.is_empty() || !codecs.split(',').all(only_sound),
                sound: a.get("AUDIO").cloned(),
            });
        }
    }
    if choices.is_empty() {
        return Err(bad("it names no video"));
    }
    Ok(Playlist::Choices { choices, sounds, protected })
}

fn media<'a>(lines: impl Iterator<Item = &'a str>, base: &Url) -> Result<Playlist> {
    let mut out = Media::default();
    let (mut number, mut era) = (0u64, 0u32);
    let (mut seconds, mut range, mut lock) = (0f64, None, Lock::Open);
    let mut ends: HashMap<Url, u64> = HashMap::new();
    let mut head: Option<Piece> = None;
    for line in lines {
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            seconds = rest.split(',').next().and_then(|s| s.trim().parse::<f64>().ok()).unwrap_or(0.0);
            if !seconds.is_finite() || !(0.0..=86_400.0).contains(&seconds) {
                return Err(bad("the length of a piece"));
            }
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            number = rest.trim().parse().unwrap_or(0);
        } else if line == "#EXT-X-DISCONTINUITY" {
            era = era.saturating_add(1);
        } else if line == "#EXT-X-ENDLIST" {
            out.ended = true;
        } else if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            range = Some(rest.to_string());
        } else if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            lock = lock_of(&attributes(rest), base)?;
            out.protected |= matches!(lock, Lock::Protected);
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            let a = attributes(rest);
            let uri = a.get("URI").ok_or_else(|| bad("a beginning without an address"))?;
            head = Some(Piece {
                url: base.join(uri).map_err(|_| bad("the address of a beginning"))?,
                range: match a.get("BYTERANGE") {
                    Some(r) => Some(range_of(r, 0).ok_or_else(|| bad("the place of a beginning"))?),
                    None => None,
                },
                key: match &lock {
                    Lock::Key(url, Some(iv)) => Some(Key { url: url.clone(), iv: *iv }),
                    _ => None,
                },
                start: 0.0,
                seconds: 0.0,
                era,
                head: true,
            });
        } else if !line.starts_with('#') {
            let url = base.join(line).map_err(|_| bad("the address of a piece"))?;
            let range = match range.take() {
                Some(r) => {
                    let before = ends.get(&url).copied().unwrap_or(0);
                    let got = range_of(&r, before).ok_or_else(|| bad("the place of a piece"))?;
                    ends.insert(url.clone(), got.0 + got.1);
                    Some(got)
                }
                None => None,
            };
            if let Some(h) = head.take() {
                out.pieces.push(Piece { start: out.seconds, era, ..h });
            }
            let key = match &lock {
                Lock::Key(url, iv) => {
                    Some(Key { url: url.clone(), iv: iv.unwrap_or_else(|| u128::from(number).to_be_bytes()) })
                }
                _ => None,
            };
            out.pieces.push(Piece { url, range, key, start: out.seconds, seconds, era, head: false });
            if out.pieces.len() > MOST_PIECES {
                return Err(bad("too many pieces"));
            }
            out.seconds += seconds;
            number = number.saturating_add(1);
            seconds = 0.0;
        }
    }
    if out.pieces.is_empty() {
        return Err(bad("it names no pieces"));
    }
    Ok(Playlist::Media(out))
}

pub fn best<'a>(choices: &'a [Choice], most_height: Option<u32>) -> &'a Choice {
    let rank = |c: &&'a Choice| (c.pictures, c.height, c.usual, c.bandwidth);
    let fits = |c: &&'a Choice| most_height.is_none_or(|most| c.height <= most);
    choices
        .iter()
        .filter(fits)
        .max_by_key(rank)
        .or_else(|| choices.iter().min_by_key(|c| (c.height, c.bandwidth)))
        .expect("a list of choices is never empty")
}

pub fn sound_for(choice: &Choice, sounds: &[Sound]) -> Option<Url> {
    let group = choice.sound.as_deref()?;
    let of_group: Vec<&Sound> = sounds.iter().filter(|s| s.group == group).collect();
    if of_group.iter().any(|s| s.default && s.url.is_none()) {
        return None;
    }
    of_group.iter().find(|s| s.default).or_else(|| of_group.first()).and_then(|s| s.url.clone())
}
