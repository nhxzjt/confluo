use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::download::Route;
use crate::http::is_local_ip;

const DOORS: [&str; 4] = [
    "dht.transmissionbt.com:6881",
    "dht.libtorrent.org:25401",
    "router.bittorrent.com:6881",
    "router.utorrent.com:6881",
];
const AT_ONCE: usize = 24;
const ANSWER: Duration = Duration::from_secs(2);
const CLOSEST: usize = 16;
const MOST_NODES: usize = 1200;
const MOST_DEPTH: u8 = 12;

type Id = [u8; 20];

#[derive(Debug, PartialEq)]
pub enum Ben<'a> {
    Number,
    Bytes(&'a [u8]),
    List(Vec<Ben<'a>>),
    Map(Vec<(&'a [u8], Ben<'a>)>),
}

impl<'a> Ben<'a> {
    pub fn read(all: &'a [u8]) -> Option<Self> {
        let mut rest = all;
        one(&mut rest, 0)
    }

    fn get(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Map(m) => m.iter().find(|(k, _)| *k == key.as_bytes()).map(|(_, v)| v),
            _ => None,
        }
    }

    fn bytes(&self) -> Option<&'a [u8]> {
        match self {
            Self::Bytes(b) => Some(b),
            _ => None,
        }
    }
}

fn number(rest: &mut &[u8], end: u8) -> Option<i64> {
    let at = rest.iter().take(21).position(|b| *b == end)?;
    let got = std::str::from_utf8(&rest[..at]).ok()?.parse().ok()?;
    *rest = &rest[at + 1..];
    Some(got)
}

fn text<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
    let length = usize::try_from(number(rest, b':')?).ok()?;
    let (this, after) = rest.split_at_checked(length)?;
    *rest = after;
    Some(this)
}

fn one<'a>(rest: &mut &'a [u8], depth: u8) -> Option<Ben<'a>> {
    if depth > MOST_DEPTH {
        return None;
    }
    let first = *rest.first()?;
    if first.is_ascii_digit() {
        return text(rest).map(Ben::Bytes);
    }
    *rest = &rest[1..];
    match first {
        b'i' => number(rest, b'e').map(|_| Ben::Number),
        b'l' => {
            let mut list = Vec::new();
            while *rest.first()? != b'e' {
                list.push(one(rest, depth + 1)?);
            }
            *rest = &rest[1..];
            Some(Ben::List(list))
        }
        b'd' => {
            let mut map = Vec::new();
            while *rest.first()? != b'e' {
                map.push((text(rest)?, one(rest, depth + 1)?));
            }
            *rest = &rest[1..];
            Some(Ben::Map(map))
        }
        _ => None,
    }
}

fn address(b: &[u8]) -> Option<SocketAddr> {
    let (ip, port) = b.split_first_chunk::<4>()?;
    let port = u16::from_be_bytes(port.try_into().ok()?);
    (port != 0).then(|| SocketAddr::new(IpAddr::V4(Ipv4Addr::from(*ip)), port))
}

#[derive(Debug, Default, PartialEq)]
pub struct Told {
    pub nodes: Vec<(Id, SocketAddr)>,
    pub peers: Vec<SocketAddr>,
}

pub fn answer(packet: &[u8]) -> Option<([u8; 4], Told)> {
    let all = Ben::read(packet)?;
    let ticket: [u8; 4] = all.get("t")?.bytes()?.try_into().ok()?;
    if all.get("y")?.bytes()? != b"r" {
        return None;
    }
    let r = all.get("r")?;
    let nodes = r.get("nodes").and_then(Ben::bytes).unwrap_or_default();
    let nodes = nodes
        .as_chunks::<26>()
        .0
        .iter()
        .filter_map(|c| Some((*c.first_chunk::<20>()?, address(&c[20..])?)))
        .collect();
    let peers = match r.get("values") {
        Some(Ben::List(list)) => list.iter().filter_map(|v| address(v.bytes()?)).collect(),
        _ => Vec::new(),
    };
    Some((ticket, Told { nodes, peers }))
}

fn question(ticket: [u8; 4], me: &Id, about: &Id) -> Vec<u8> {
    let mut q = b"d1:ad2:id20:".to_vec();
    q.extend_from_slice(me);
    q.extend_from_slice(b"9:info_hash20:");
    q.extend_from_slice(about);
    q.extend_from_slice(b"e1:q9:get_peers2:roi1e1:t4:");
    q.extend_from_slice(&ticket);
    q.extend_from_slice(b"1:y1:qe");
    q
}

fn far(a: &Id, b: &Id) -> Id {
    std::array::from_fn(|i| a[i] ^ b[i])
}

fn chance<const N: usize>() -> [u8; N] {
    let mut b = [0; N];
    let _ = aws_lc_rs::rand::fill(&mut b);
    b
}

async fn doors(given: Option<Vec<SocketAddr>>) -> Vec<SocketAddr> {
    if let Some(given) = given {
        return given;
    }
    let mut asks = JoinSet::new();
    for door in DOORS {
        asks.spawn(async move {
            let found = tokio::time::timeout(Duration::from_secs(4), tokio::net::lookup_host(door)).await;
            found.ok().and_then(Result::ok).map(|a| a.filter(SocketAddr::is_ipv4).collect::<Vec<_>>())
        });
    }
    asks.join_all().await.into_iter().flatten().flatten().collect()
}

struct Out {
    to: SocketAddr,
    id: Option<Id>,
    at: Instant,
}

pub async fn who_has(
    about: Id,
    routes: &[Route],
    given: Option<Vec<SocketAddr>>,
    most: usize,
    patience: Duration,
) -> Vec<SocketAddr> {
    let near = given.is_some();
    let fits = |a: &SocketAddr| a.is_ipv4() && (near || !is_local_ip(a.ip()));
    let (heard, mut news) = mpsc::channel::<([u8; 4], SocketAddr, Told)>(256);
    let mut ears = JoinSet::new();
    let mut mouths: Vec<Arc<UdpSocket>> = Vec::new();
    for route in routes {
        let Ok(socket) = confluo_net::udp_out(route.bind.as_ref()) else { continue };
        let socket = Arc::new(socket);
        mouths.push(socket.clone());
        let heard = heard.clone();
        ears.spawn(async move {
            let mut packet = [0u8; 2048];
            loop {
                match socket.recv_from(&mut packet).await {
                    Ok((n, from)) => {
                        if let Some((ticket, told)) = answer(&packet[..n]) {
                            let _ = heard.try_send((ticket, from, told));
                        }
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        });
    }
    if mouths.is_empty() {
        return Vec::new();
    }
    let me: Id = chance();
    let end = Instant::now() + patience;
    let mut waiting: BTreeMap<(Id, SocketAddr), ()> = BTreeMap::new();
    let mut entry = doors(given).await;
    let mut asked: HashSet<SocketAddr> = HashSet::new();
    let mut out: HashMap<[u8; 4], Out> = HashMap::new();
    let mut answered: Vec<Id> = Vec::new();
    let mut peers: Vec<SocketAddr> = Vec::new();
    let mut seen: HashSet<SocketAddr> = HashSet::new();
    let mut turn = 0;
    while Instant::now() < end && peers.len() < most && asked.len() < MOST_NODES {
        out.retain(|_, o| o.at.elapsed() < ANSWER);
        while out.len() < AT_ONCE {
            let next = match entry.pop() {
                Some(door) => Some((None, door)),
                None => waiting.pop_first().map(|((d, a), ())| (Some(far(&d, &about)), a)),
            };
            let Some((id, to)) = next else { break };
            if let Some(id) = id
                && answered.len() >= CLOSEST
                && far(&id, &about) > answered[CLOSEST - 1]
            {
                waiting.clear();
                break;
            }
            if !asked.insert(to) {
                continue;
            }
            let ticket = chance();
            let mouth = &mouths[turn % mouths.len()];
            turn += 1;
            if mouth.send_to(&question(ticket, &me, &about), to).await.is_ok() {
                out.insert(ticket, Out { to, id, at: Instant::now() });
            }
        }
        if out.is_empty() {
            break;
        }
        let Ok(Some((ticket, from, told))) =
            tokio::time::timeout(Duration::from_millis(200), news.recv()).await
        else {
            continue;
        };
        if out.get(&ticket).is_none_or(|o| o.to != from) {
            continue;
        }
        if let Some(id) = out.remove(&ticket).and_then(|o| o.id) {
            let d = far(&id, &about);
            answered.insert(answered.partition_point(|a| *a < d), d);
        }
        for (id, at) in told.nodes.into_iter().filter(|(_, a)| fits(a) && !asked.contains(a)) {
            waiting.insert((far(&id, &about), at), ());
        }
        peers.extend(told.peers.into_iter().filter(|p| fits(p) && seen.insert(*p)));
    }
    peers.truncate(most);
    peers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_read_and_broken_ones_refused() {
        let mut good = b"d1:rd2:id20:aaaaaaaaaaaaaaaaaaaa5:nodes26:".to_vec();
        good.extend_from_slice(b"bbbbbbbbbbbbbbbbbbbb\x08\x08\x08\x08\x1a\xe1");
        good.extend_from_slice(b"6:valuesl6:\x01\x02\x03\x04\x00\x50ee1:t4:abcd1:y1:re");
        let (ticket, told) = answer(&good).unwrap();
        assert_eq!(&ticket, b"abcd");
        assert_eq!(told.nodes, vec![(*b"bbbbbbbbbbbbbbbbbbbb", "8.8.8.8:6881".parse().unwrap())]);
        assert_eq!(told.peers, vec!["1.2.3.4:80".parse().unwrap()]);
        for cut in 0..good.len() {
            assert!(answer(&good[..cut]).is_none());
        }
        let deep = [vec![b'l'; 4000], vec![b'e'; 4000]].concat();
        assert!(Ben::read(&deep).is_none());
        assert!(Ben::read(b"99999999999999999999:").is_none());
        assert!(Ben::read(b"-1:").is_none());
    }

    #[test]
    fn spoiled_answers_never_panic() {
        let whole = b"d1:rd2:id20:aaaaaaaaaaaaaaaaaaaa5:nodes26:bbbbbbbbbbbbbbbbbbbbabcdef6:valuesl6:abcdefee1:t4:abcd1:y1:re";
        let mut seed = 0x2545_f491_u32;
        for _ in 0..40_000 {
            let mut packet = whole.to_vec();
            for _ in 0..3 {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let at = seed as usize % packet.len();
                packet[at] = (seed >> 24) as u8;
            }
            let _ = answer(&packet);
        }
    }

    #[test]
    fn a_question_says_it_answers_nobody() {
        let q = question(*b"abcd", &[1; 20], &[2; 20]);
        let read = Ben::read(&q).unwrap();
        assert_eq!(read.get("ro"), Some(&Ben::Number));
        assert_eq!(read.get("a").and_then(|a| a.get("info_hash")).and_then(Ben::bytes), Some(&[2u8; 20][..]));
    }
}
