use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Notify, watch};
use tokio::task::{AbortHandle, JoinSet};
use url::Url;

use super::join::{Failed, Stored, Unsupported, join};
use super::list::{self, Key, Media, Piece, Playlist};
use crate::disk;
use crate::download::{
    Claim, Command, Config, Earlier, Outcome, Phase, Route, RouteHealth, RouteSnapshot, Snapshot, Spec,
    Verdict, claim_part, earlier, in_use,
};
use crate::error::{Error, Result};
use crate::http::{self, Ask, Conn, RequestOptions};
use crate::journal::{self, Journal};
use crate::limit::RateMeter;
use crate::name;
use crate::proof::{Finding, Kind, Proof};
use crate::ranges::RangeSet;

const LIST_BYTES: usize = 32 << 20;
const PIECE_BYTES: usize = 512 << 20;
const HELD_BYTES: u64 = 192 << 20;
const PER_NETWORK: usize = 6;
const IN_ALL: usize = 24;
const TRIES: u32 = 4;
const SECOND_ASK: Duration = Duration::from_secs(4);

struct Part {
    piece: Piece,
    second_list: bool,
}

struct Plan {
    parts: Vec<Part>,
    seconds: f64,
    local: bool,
}

#[derive(Default)]
struct Board {
    queue: BTreeSet<usize>,
    out: BTreeMap<usize, (Instant, u32)>,
    ready: BTreeMap<usize, Vec<u8>>,
    held: u64,
    front: usize,
    tries: BTreeMap<usize, u32>,
    failed: Option<Error>,
}

struct Job {
    plan: Plan,
    opts: RequestOptions,
    cfg: Config,
    keys: tokio::sync::Mutex<HashMap<Url, [u8; 16]>>,
    board: Mutex<Board>,
    news: Notify,
}

struct Line {
    route: Route,
    bytes: AtomicU64,
    active: AtomicUsize,
    failures: AtomicU32,
    trouble: Mutex<Option<String>>,
}

struct Taken<'a> {
    job: &'a Job,
    line: &'a Line,
    n: usize,
    open: bool,
}

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        self.line.active.fetch_sub(1, Ordering::AcqRel);
        if self.open {
            self.job.give_back(self.n);
        }
    }
}

impl Job {
    fn take(&self) -> Option<usize> {
        let mut b = self.board.lock().unwrap();
        let next = b.queue.first().copied().filter(|n| *n == b.front || b.held < HELD_BYTES);
        if let Some(n) = next {
            b.queue.remove(&n);
            b.out.insert(n, (Instant::now(), 1));
            return Some(n);
        }
        if !b.queue.is_empty() {
            return None;
        }
        let late =
            b.out.iter_mut().find(|(_, (since, times))| *times == 1 && since.elapsed() > SECOND_ASK)?;
        late.1.1 = 2;
        Some(*late.0)
    }

    fn give_back(&self, n: usize) {
        let mut b = self.board.lock().unwrap();
        let Some(o) = b.out.get_mut(&n) else { return };
        o.1 -= 1;
        if o.1 == 0 {
            b.out.remove(&n);
            if n >= b.front && !b.ready.contains_key(&n) {
                b.queue.insert(n);
            }
        }
        drop(b);
        self.news.notify_waiters();
    }

    fn arrived(&self, n: usize, data: Vec<u8>) {
        let mut b = self.board.lock().unwrap();
        b.out.remove(&n);
        b.queue.remove(&n);
        if n >= b.front && !b.ready.contains_key(&n) {
            b.held += data.len() as u64;
            b.ready.insert(n, data);
        }
        drop(b);
        self.news.notify_waiters();
    }

    fn refused(&self, n: usize, e: Error) {
        if e.transient() {
            return;
        }
        let mut b = self.board.lock().unwrap();
        let tries = b.tries.entry(n).or_default();
        *tries += 1;
        if *tries >= TRIES && b.failed.is_none() {
            b.failed = Some(e);
        }
    }

    async fn piece(&self, n: usize, line: &Line, slot: &mut Option<Conn>) -> Result<Vec<u8>> {
        let p = &self.plan.parts[n].piece;
        let key = match &p.key {
            Some(k) => Some((self.key(k, line, slot).await?, k.iv)),
            None => None,
        };
        let mut data =
            fetch(slot, Some(line), &line.route, &p.url, p.range, PIECE_BYTES, &self.opts, &self.cfg)
                .await?
                .0;
        if let Some((key, iv)) = key {
            unlock(&mut data, &key, iv)?;
        }
        if data.is_empty() {
            return Err(Error::Protocol("an empty piece".into()));
        }
        Ok(data)
    }

    async fn key(&self, k: &Key, line: &Line, slot: &mut Option<Conn>) -> Result<[u8; 16]> {
        let mut keys = self.keys.lock().await;
        if let Some(found) = keys.get(&k.url) {
            return Ok(*found);
        }
        let got = fetch(slot, None, &line.route, &k.url, None, 4096, &self.opts, &self.cfg).await?.0;
        let key = <[u8; 16]>::try_from(got.as_slice())
            .map_err(|_| Error::Protocol("the key of this video is only given to its own page".into()))?;
        keys.insert(k.url.clone(), key);
        Ok(key)
    }
}

fn unlock(data: &mut Vec<u8>, key: &[u8; 16], iv: [u8; 16]) -> Result<()> {
    use aws_lc_rs::cipher::{AES_128, DecryptionContext, PaddedBlockDecryptingKey, UnboundCipherKey};
    let wrong = |_| Error::Protocol("a piece that its key does not open".into());
    let key =
        UnboundCipherKey::new(&AES_128, key).and_then(PaddedBlockDecryptingKey::cbc_pkcs7).map_err(wrong)?;
    let length = key.decrypt(data, DecryptionContext::Iv128(iv.into())).map_err(wrong)?.len();
    data.truncate(length);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn fetch(
    slot: &mut Option<Conn>,
    line: Option<&Line>,
    route: &Route,
    url: &Url,
    range: Option<(u64, u64)>,
    most: usize,
    opts: &RequestOptions,
    cfg: &Config,
) -> Result<(Vec<u8>, Url)> {
    let ask = Ask { range: range.map(|(start, length)| (start, Some(start + length - 1))), if_range: None };
    let got = http::get(slot, route.bind.as_ref(), url, opts, &ask).await?;
    http::check_status(&got.response)?;
    let mut skip = 0;
    if let Some((start, _)) = range {
        match http::content_range(&got.response) {
            Some((first, _, _)) if first == start => {}
            Some(_) => return Err(Error::Protocol("another part than the one asked for".into())),
            None => {
                skip = usize::try_from(start).map_err(|_| Error::Protocol("a piece too far in".into()))?
            }
        }
    }
    let wanted = range.map(|(_, length)| length as usize);
    let mut data = Vec::with_capacity(http::content_length(&got.response).unwrap_or(0).min(8 << 20) as usize);
    let mut body = got.response.into_body();
    loop {
        let frame = tokio::time::timeout(cfg.stall_timeout, body.frame())
            .await
            .map_err(|_| Error::Timeout("data"))?;
        let Some(frame) = frame else { break };
        let Ok(chunk) = frame?.into_data() else { continue };
        if let Some(line) = line {
            if let (Some(conn), Some(travel)) = (slot.as_mut(), opts.travel.as_deref()) {
                conn.brought_bytes(travel);
            }
            cfg.limiter.take(chunk.len()).await;
            line.route.limiter.take(chunk.len()).await;
            line.bytes.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        }
        let passed = skip.min(chunk.len());
        skip -= passed;
        data.extend_from_slice(&chunk[passed..]);
        if data.len() > most {
            return Err(Error::Protocol("a piece that is far too large".into()));
        }
        if let Some(wanted) = wanted
            && data.len() >= wanted
        {
            if data.len() > wanted || skip > 0 {
                *slot = None;
            }
            data.truncate(wanted);
            break;
        }
    }
    if wanted.is_some_and(|w| data.len() < w) {
        return Err(Error::Timeout("the rest of a piece"));
    }
    Ok((data, got.url))
}

async fn worker(job: Arc<Job>, line: Arc<Line>) {
    let mut slot = None;
    let mut failures = 0u32;
    loop {
        let news = job.news.notified();
        let Some(n) = job.take() else {
            tokio::select! {
                () = news => {}
                () = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
            continue;
        };
        line.active.fetch_add(1, Ordering::AcqRel);
        let mut taken = Taken { job: &job, line: &line, n, open: true };
        match job.piece(n, &line, &mut slot).await {
            Ok(data) => {
                taken.open = false;
                failures = 0;
                line.failures.store(0, Ordering::Release);
                line.trouble.lock().unwrap().take();
                job.arrived(n, data);
            }
            Err(e) => {
                slot = None;
                failures += 1;
                line.failures.fetch_add(1, Ordering::AcqRel);
                *line.trouble.lock().unwrap() = Some(e.to_string());
                let wait = e.retry_after().unwrap_or(Duration::from_millis(250 << failures.min(6)));
                job.refused(n, e);
                drop(taken);
                tokio::time::sleep(wait.min(Duration::from_secs(30))).await;
            }
        }
    }
}

pub fn is_list_link(url: &Url) -> bool {
    let path = url.path().to_ascii_lowercase();
    path.ends_with(".m3u8") || path.ends_with(".m3u")
}

pub fn is_list_type(kind: &str) -> bool {
    let kind = kind.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    matches!(
        kind.as_str(),
        "application/vnd.apple.mpegurl" | "application/x-mpegurl" | "audio/mpegurl" | "audio/x-mpegurl"
    )
}

pub fn file_name(given: Option<&str>, url: &Url) -> String {
    const EMPTY_WORDS: [&str; 14] = [
        "master",
        "index",
        "playlist",
        "manifest",
        "main",
        "chunklist",
        "video",
        "media",
        "prog_index",
        "hls",
        "stream",
        "live",
        "vod",
        "file",
    ];
    let stem = |s: &str| {
        let lower = s.to_ascii_lowercase();
        let cut = [".m3u8", ".m3u", ".mp4", ".ts", ".smil"]
            .iter()
            .find(|e| lower.ends_with(**e))
            .map_or(0, |e| e.len());
        s[..s.len() - cut].trim().to_string()
    };
    let name = given.map(stem).filter(|s| !s.is_empty()).or_else(|| {
        let parts: Vec<String> = url
            .path_segments()?
            .rev()
            .map(|s| stem(&percent_encoding::percent_decode_str(s).decode_utf8_lossy()))
            .filter(|s| s.len() > 2)
            .collect();
        parts.into_iter().find(|s| {
            !EMPTY_WORDS.contains(&s.to_ascii_lowercase().as_str()) && s.chars().any(char::is_alphabetic)
        })
    });
    let name =
        name.or_else(|| url.host_str().map(|h| format!("video from {h}"))).unwrap_or_else(|| "video".into());
    name::sanitize(&format!("{name}.mp4"))
}

struct Asker<'a> {
    cfg: &'a Config,
    routes: watch::Receiver<Vec<Route>>,
    command: watch::Receiver<Command>,
}

enum Stopped {
    By(Command),
    Failed(Error),
}

fn asking(spec: &Spec, cfg: &Config, link: &Url) -> RequestOptions {
    RequestOptions {
        user_agent: cfg.user_agent.clone(),
        headers: spec.headers.clone(),
        secrets_for: Some(link.clone()),
        tls: cfg.tls.clone(),
        proxy: cfg.proxy.clone(),
        connect_timeout: cfg.connect_timeout,
        header_timeout: cfg.header_timeout,
        confine: false,
        post_quantum_only: cfg.post_quantum_only,
        travel: None,
        resolver: cfg.resolver.clone(),
        ech: cfg.resolver.is_some(),
        outside_only: false,
    }
}

pub async fn small_file(
    spec: &Spec,
    cfg: &Config,
    link: &Url,
    routes: watch::Receiver<Vec<Route>>,
    command: watch::Receiver<Command>,
) -> Result<std::result::Result<Vec<u8>, Command>> {
    let mut asker = Asker { cfg, routes, command };
    match asker.whole(link, &asking(spec, cfg, link)).await {
        Ok((data, _, _)) => Ok(Ok(data)),
        Err(Stopped::By(by)) => Ok(Err(by)),
        Err(Stopped::Failed(e)) => Err(e),
    }
}

impl Asker<'_> {
    async fn text(
        &mut self,
        url: &Url,
        opts: &RequestOptions,
    ) -> std::result::Result<(String, Url, bool), Stopped> {
        let (data, at, local) = self.whole(url, opts).await?;
        Ok((String::from_utf8_lossy(&data).into_owned(), at, local))
    }

    async fn whole(
        &mut self,
        url: &Url,
        opts: &RequestOptions,
    ) -> std::result::Result<(Vec<u8>, Url, bool), Stopped> {
        let mut attempt = 0u32;
        let begun = Instant::now();
        loop {
            let now = *self.command.borrow_and_update();
            if now.halts() {
                return Err(Stopped::By(now));
            }
            let routes = self.routes.borrow_and_update().clone();
            let mut last = Error::NoRoute;
            for route in &routes {
                let mut slot = None;
                match fetch(&mut slot, None, route, url, None, LIST_BYTES, opts, self.cfg).await {
                    Ok((data, at)) => {
                        let local = http::is_local(url) || slot.as_ref().is_some_and(Conn::went_local);
                        return Ok((data, at, local));
                    }
                    Err(e) => last = e,
                }
            }
            attempt += 1;
            let hopeless = !last.transient() && !matches!(last, Error::NoRoute);
            let gave_up = self.cfg.give_up_after.is_some_and(|t| begun.elapsed() > t);
            if hopeless || (attempt >= 5 && !routes.is_empty()) || gave_up {
                return Err(Stopped::Failed(last));
            }
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(400 << attempt.min(5))) => {}
                _ = self.command.changed() => {}
            }
        }
    }

    async fn media(
        &mut self,
        url: &Url,
        opts: &RequestOptions,
    ) -> std::result::Result<(Media, bool), Stopped> {
        let (text, at, local) = self.text(url, opts).await?;
        match list::parse(&text, &at).map_err(Stopped::Failed)? {
            Playlist::Media(m) => Ok((m, local)),
            Playlist::Choices { .. } => {
                Err(Stopped::Failed(Error::Protocol("a video list inside a video list".into())))
            }
        }
    }

    async fn plan(&mut self, url: &Url, opts: &RequestOptions) -> std::result::Result<Plan, Stopped> {
        let fail = |e: &str| Stopped::Failed(Error::Protocol(e.into()));
        let (text, at, mut local) = self.text(url, opts).await?;
        let outside = |local: bool| RequestOptions { outside_only: !local, ..opts.clone() };
        let (pictures, sound) = match list::parse(&text, &at).map_err(Stopped::Failed)? {
            Playlist::Media(m) => (m, None),
            Playlist::Choices { protected: true, .. } => return Err(fail(PROTECTED)),
            Playlist::Choices { choices, sounds, .. } => {
                let best = list::best(&choices, self.cfg.most_height);
                may_reach(&best.url, local).map_err(Stopped::Failed)?;
                let (pictures, near) = self.media(&best.url, &outside(local)).await?;
                let sound = match list::sound_for(best, &sounds).filter(|s| *s != best.url) {
                    Some(s) => {
                        may_reach(&s, local).map_err(Stopped::Failed)?;
                        Some(self.media(&s, &outside(local)).await?.0)
                    }
                    None => None,
                };
                local &= near;
                (pictures, sound)
            }
        };
        let seconds = pictures.seconds;
        let mut parts = Vec::new();
        for (media, second_list) in [(Some(pictures), false), (sound, true)] {
            let Some(media) = media else { continue };
            if media.protected {
                return Err(fail(PROTECTED));
            }
            if !media.ended {
                return Err(fail(
                    "this is a live broadcast that has not ended; Confluo saves videos that are complete",
                ));
            }
            for piece in media.pieces {
                may_reach(&piece.url, local).map_err(Stopped::Failed)?;
                if let Some(k) = &piece.key {
                    may_reach(&k.url, local).map_err(Stopped::Failed)?;
                }
                parts.push(Part { piece, second_list });
            }
        }
        parts.sort_by(|a, b| a.piece.start.total_cmp(&b.piece.start));
        Ok(Plan { parts, seconds, local })
    }
}

const NO_ROOM: Unsupported = Unsupported("the drive has no room to put it together");
const PROTECTED: &str =
    "this video is protected (DRM); only its own player may open it, so Confluo leaves it alone";

fn may_reach(to: &Url, local: bool) -> Result<()> {
    if !matches!(to.scheme(), "http" | "https") {
        return Err(Error::Protocol("a video list that names something other than a web address".into()));
    }
    if !local && http::is_local(to) {
        return Err(Error::Protocol("refused a video list that points to a local address".into()));
    }
    Ok(())
}

fn fingerprint(plan: &Plan) -> String {
    let mut h = Sha256::new();
    for p in &plan.parts {
        let range = p.piece.range.unwrap_or_default();
        h.update(format!(
            "{}\n{:?} {:.3} {} {}\n",
            p.piece.url.path(),
            range,
            p.piece.seconds,
            p.second_list,
            p.piece.head
        ));
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

struct Place {
    name: String,
    part: PathBuf,
    journal: PathBuf,
    _claim: Claim,
}

fn place(spec: &Spec, link: &Url, plan: &str) -> (Place, Vec<u32>) {
    let base = file_name(spec.file_name.as_deref(), link);
    let same_plan = |j: &Journal, _: &Path| j.pieces.as_ref().is_some_and(|p| p.plan == plan);
    if let Some(Earlier { name, part, journal, claim }) = earlier(&spec.dir, &base, link.as_str(), same_plan)
    {
        let mut sizes = journal.pieces.map(|p| p.sizes).unwrap_or_default();
        let there = std::fs::metadata(&part).map_or(0, |m| m.len());
        let mut end: u64 = sizes.iter().map(|s| u64::from(*s)).sum();
        while end > there {
            end -= u64::from(sizes.pop().unwrap_or(0));
        }
        return (Place { name, journal: journal::journal_path(&part), part, _claim: claim }, sizes);
    }
    let taken = |f: &Path| {
        f.exists()
            || f.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                let part = name::part_path(&spec.dir, n);
                part.exists() || in_use(&part)
            })
    };
    loop {
        let name = name::unique(&spec.dir, &base, taken);
        let part = name::part_path(&spec.dir, &name);
        if let Some(claim) = claim_part(&part) {
            return (Place { name, journal: journal::journal_path(&part), part, _claim: claim }, Vec::new());
        }
    }
}

fn remember(place: &Place, link: &Url, plan: &str, sizes: &[u32], travel: &crate::proof::travel::Travel) {
    let mut done = RangeSet::default();
    done.insert(0, sizes.iter().map(|s| u64::from(*s)).sum());
    let _ = journal::save(
        &place.journal,
        &Journal {
            version: journal::VERSION,
            urls: vec![journal::link_key(link.as_str())],
            size: None,
            etag: None,
            last_modified: None,
            file_name: place.name.clone(),
            done,
            travel: Some(travel.tally()),
            wrote: None,
            pieces: Some(journal::Pieces { plan: plan.to_string(), sizes: sizes.to_vec() }),
        },
    );
}

pub async fn run(
    spec: Spec,
    cfg: Config,
    routes: watch::Receiver<Vec<Route>>,
    command: watch::Receiver<Command>,
    on_snapshot: &mut (dyn FnMut(Snapshot) + Send),
) -> Result<Outcome> {
    let link = spec.urls.first().cloned().ok_or_else(|| Error::InvalidUrl("no url".into()))?;
    let mut brought = usize::MAX;
    loop {
        let mut far = 0;
        let got = once(&spec, &cfg, &link, routes.clone(), command.clone(), on_snapshot, &mut far).await;
        let expired = matches!(&got, Err(e) if e.maybe_expired());
        if !expired || far == 0 || far == brought {
            return got;
        }
        brought = far;
    }
}

async fn once(
    spec: &Spec,
    cfg: &Config,
    link: &Url,
    mut routes: watch::Receiver<Vec<Route>>,
    mut command: watch::Receiver<Command>,
    on_snapshot: &mut (dyn FnMut(Snapshot) + Send),
    far: &mut usize,
) -> Result<Outcome> {
    let travel = Arc::new(crate::proof::travel::Travel::default());
    let opts = RequestOptions { travel: Some(travel.clone()), ..asking(spec, cfg, link) };
    let mut blank = Snapshot::blank(Phase::Probing, file_name(spec.file_name.as_deref(), link));
    on_snapshot(blank.clone());
    let mut asker = Asker { cfg, routes: routes.clone(), command: command.clone() };
    let plan = match asker.plan(link, &opts).await {
        Ok(p) => p,
        Err(Stopped::By(Command::Cancel)) => return Ok(Outcome::Cancelled),
        Err(Stopped::By(_)) => return Ok(Outcome::Paused),
        Err(Stopped::Failed(e)) => return Err(e),
    };
    let mark = fingerprint(&plan);
    let (place, mut sizes) = place(spec, link, &mark);
    travel.seed(journal::load(&place.journal).and_then(|j| j.travel), !sizes.is_empty());
    let mut at: u64 = sizes.iter().map(|s| u64::from(*s)).sum();
    let total = plan.parts.len();
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&place.part)
        .await
        .map_err(Error::Disk)?;
    file.set_len(at).await.map_err(Error::Disk)?;
    tokio::io::AsyncSeekExt::seek(&mut file, std::io::SeekFrom::Start(at)).await.map_err(Error::Disk)?;
    remember(&place, link, &mark, &sizes, &travel);

    let opts = RequestOptions { outside_only: !plan.local, ..opts };
    let job = Arc::new(Job {
        board: Mutex::new(Board {
            queue: (sizes.len()..total).collect(),
            front: sizes.len(),
            ..Board::default()
        }),
        plan,
        opts,
        cfg: cfg.clone(),
        keys: tokio::sync::Mutex::default(),
        news: Notify::new(),
    });
    let mut lines: Vec<(Arc<Line>, Vec<AbortHandle>, RateMeter, u64)> = Vec::new();
    let mut workers: JoinSet<()> = JoinSet::new();
    let mut whole_rate = RateMeter::new(Duration::from_secs(3), Instant::now());
    let mut awake = Some(crate::awake::keep());
    let mut moved = Instant::now();
    let mut kept = Instant::now();
    let mut dirty = false;
    let mut tick = tokio::time::interval(cfg.tick);
    let stop = loop {
        let now = *command.borrow_and_update();
        if now.halts() {
            break Ok(now);
        }
        let wanted = routes.borrow_and_update().clone();
        lines.retain(|(line, tasks, _, _)| {
            let stays = wanted.iter().any(|r| r.id == line.route.id);
            if !stays {
                tasks.iter().for_each(AbortHandle::abort);
            }
            stays
        });
        for route in wanted {
            if lines.iter().any(|(l, ..)| l.route.id == route.id) {
                continue;
            }
            let line = Arc::new(Line {
                route,
                bytes: AtomicU64::new(0),
                active: AtomicUsize::new(0),
                failures: AtomicU32::new(0),
                trouble: Mutex::new(None),
            });
            let room = IN_ALL.saturating_sub(lines.iter().map(|l| l.1.len()).sum());
            let count = PER_NETWORK.min(cfg.conns_max).min(room).max(1);
            let tasks = (0..count).map(|_| workers.spawn(worker(job.clone(), line.clone()))).collect();
            lines.push((line, tasks, RateMeter::new(Duration::from_secs(3), Instant::now()), 0));
        }

        loop {
            let next = {
                let mut b = job.board.lock().unwrap();
                let front = b.front;
                b.ready.remove(&front).inspect(|_| b.front += 1)
            };
            let Some(data) = next else { break };
            file.write_all(&data).await.map_err(Error::Disk)?;
            at += data.len() as u64;
            sizes.push(data.len() as u32);
            job.board.lock().unwrap().held -= data.len() as u64;
            job.news.notify_waiters();
            dirty = true;
        }
        *far = sizes.len();
        if dirty
            && (kept.elapsed() >= cfg.journal_interval.max(Duration::from_secs(1)) || sizes.len() == total)
        {
            file.flush().await.map_err(Error::Disk)?;
            file.sync_data().await.map_err(Error::Disk)?;
            remember(&place, link, &mark, &sizes, &travel);
            kept = Instant::now();
            dirty = false;
        }
        if sizes.len() == total {
            break Ok(Command::Run);
        }
        if let Some(e) = job.board.lock().unwrap().failed.take() {
            break Err(match e {
                Error::Status { code: 401 | 403 | 410, .. } => e,
                e => Error::GaveUp(format!(
                    "piece {} of {total} of this video does not come: {e}",
                    sizes.len() + 1
                )),
            });
        }

        let now = Instant::now();
        let mut snaps = Vec::with_capacity(lines.len());
        for (line, _, meter, seen) in &mut lines {
            let bytes = line.bytes.load(Ordering::Relaxed);
            let new = bytes - *seen;
            *seen = bytes;
            meter.add(new, now);
            whole_rate.add(new, now);
            if new > 0 {
                moved = now;
            }
            let active = line.active.load(Ordering::Acquire);
            let failing = line.failures.load(Ordering::Acquire) > 0;
            snaps.push(RouteSnapshot {
                id: line.route.id.clone(),
                label: line.route.label.clone(),
                bytes,
                rate: meter.rate(now),
                connections: active,
                target: PER_NETWORK,
                health: match (failing, active) {
                    (true, _) => RouteHealth::Retrying,
                    (false, 0) => RouteHealth::Idle,
                    _ => RouteHealth::Active,
                },
                error: line.trouble.lock().unwrap().clone(),
            });
        }
        if cfg.give_up_after.is_some_and(|t| moved.elapsed() > t) {
            break Err(Error::GaveUp("nothing arrived for a long time".into()));
        }
        if moved.elapsed() > cfg.awake_for {
            awake = None;
        } else {
            awake.get_or_insert_with(crate::awake::keep);
        }
        let (held, share, map) = {
            let b = job.board.lock().unwrap();
            let here = |n: usize| n < b.front || b.ready.contains_key(&n);
            let weight = |n: usize| job.plan.parts[n].piece.seconds.max(0.001);
            let sum: f64 = (0..total).map(weight).sum();
            let got: f64 = (0..total).filter(|n| here(*n)).map(weight).sum();
            let cells = cfg.map_cells.max(1);
            let map = (0..cells)
                .map(|c| {
                    let (from, to) =
                        (c * total / cells, ((c + 1) * total / cells).max(c * total / cells + 1).min(total));
                    ((from..to).filter(|n| here(*n)).count() * 255 / (to - from).max(1)) as u8
                })
                .collect();
            (b.held, got / sum, map)
        };
        let rate = whole_rate.rate(now);
        let done = at + held;
        let limit = cfg.limiter.rate();
        let all_failing = !snaps.is_empty() && snaps.iter().all(|s| s.health == RouteHealth::Retrying);
        blank = Snapshot {
            phase: match (snaps.is_empty(), all_failing) {
                (true, _) => Phase::WaitingForNetwork,
                (_, true) => Phase::Retrying,
                _ => Phase::Downloading,
            },
            file_name: place.name.clone(),
            done,
            rate,
            share: Some(share),
            eta_secs: (rate > 1.0 && share > 0.0).then_some(done as f64 * (1.0 - share) / share / rate),
            connections: snaps.iter().map(|s| s.connections).sum(),
            routes: snaps,
            map,
            verdict: if limit > 0 && rate >= limit as f64 * 0.85 {
                Verdict::UserLimit
            } else {
                Verdict::Network
            },
            ..Snapshot::blank(Phase::Downloading, String::new())
        };
        on_snapshot(blank.clone());

        let news = job.news.notified();
        if job.board.lock().unwrap().ready.contains_key(&sizes.len()) {
            continue;
        }
        tokio::select! {
            () = news => {}
            _ = tick.tick() => {}
            _ = command.changed() => {}
        }
    };
    workers.shutdown().await;
    if dirty {
        let _ = file.sync_data().await;
        remember(&place, link, &mark, &sizes, &travel);
    }
    drop(file);
    match stop {
        Ok(Command::Run) => {}
        Ok(Command::Cancel) => {
            journal::remove(&place.journal);
            let _ = std::fs::remove_file(&place.part);
            return Ok(Outcome::Cancelled);
        }
        Ok(_) => return Ok(Outcome::Paused),
        Err(e) => return Err(e),
    }
    awake.get_or_insert_with(crate::awake::keep);
    blank.phase = Phase::Verifying;
    blank.rate = 0.0;
    blank.eta_secs = None;
    blank.notes = vec!["Putting the pieces together into one video".into()];
    on_snapshot(blank.clone());
    let stored = stored(&job.plan, &sizes);
    let seconds = job.plan.seconds;
    let (dir, name, part, origin) = (spec.dir.clone(), place.name.clone(), place.part.clone(), link.clone());
    let Finished { path, size, sound, not_joined } =
        tokio::task::spawn_blocking(move || finish(&dir, &name, &part, &stored, &origin))
            .await
            .map_err(|e| Error::Disk(std::io::Error::other(e)))?
            .map_err(Error::Disk)?;
    journal::remove(&place.journal);
    blank.file_name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    blank.size = Some(size);
    blank.done = size;
    blank.placed = Some(path.clone());
    on_snapshot(blank);
    let mut findings = vec![Finding::new(
        Kind::Nothing,
        format!(
            "A video of {} put together from {total} pieces; every piece came whole, and nothing states what the video as a whole should be",
            length_words(seconds)
        ),
    )];
    if let Some(why) = not_joined {
        let sound = sound.map(|s| format!("; its sound is in a file of its own, {s}")).unwrap_or_default();
        findings.push(Finding::new(
            Kind::NotChecked,
            format!("Kept as it came instead of as an MP4: {why}{sound}"),
        ));
    }
    if let Some(s) = travel.tally().sentence() {
        findings.push(Finding::new(Kind::Travelled, s));
    }
    Ok(Outcome::Completed { path, size, proof: Proof { findings } })
}

fn length_words(seconds: f64) -> String {
    let s = seconds.round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn stored(plan: &Plan, sizes: &[u32]) -> Vec<Stored> {
    plan.parts
        .iter()
        .zip(sizes)
        .map(|(p, size)| Stored {
            size: u64::from(*size),
            start: p.piece.start,
            from: p.piece.range.map_or(0, |r| r.0),
            era: p.piece.era,
            second_list: p.second_list,
            head: p.piece.head,
        })
        .collect()
}

struct Finished {
    path: PathBuf,
    size: u64,
    sound: Option<String>,
    not_joined: Option<String>,
}

fn finish(dir: &Path, name: &str, part: &Path, pieces: &[Stored], origin: &Url) -> std::io::Result<Finished> {
    let mut whole = part.as_os_str().to_owned();
    whole.push("-whole");
    let whole = PathBuf::from(whole);
    let settle = |from: &Path, name: &str| {
        disk::mark_from_internet(from, origin);
        let to = disk::place_new(from, dir, name)?;
        if !disk::has_mark(&to) {
            disk::mark_from_internet(&to, origin);
        }
        Ok::<_, std::io::Error>(to)
    };
    let room = disk::free_space(dir)
        .is_none_or(|free| free > pieces.iter().map(|p| p.size).sum::<u64>() + (64 << 20));
    let joined = if room { join(part, pieces, &whole) } else { Err(Failed::Unsupported(NO_ROOM)) };
    let why = match joined {
        Ok(size) => {
            let path = settle(&whole, name)?;
            let _ = std::fs::remove_file(part);
            return Ok(Finished { path, size, sound: None, not_joined: None });
        }
        Err(Failed::Unsupported(Unsupported(why))) => why.to_string(),
        Err(Failed::Disk(e)) => e.to_string(),
    };
    let not_joined = Some(why);
    let _ = std::fs::remove_file(&whole);
    let stem = name.strip_suffix(".mp4").unwrap_or(name);
    let kind = |second: bool| {
        let first = pieces.iter().take_while(|p| p.second_list != second).map(|p| p.size).sum();
        match disk::read_at(part, first, 8).ok().as_deref() {
            Some([_, _, _, _, b'f', b't', b'y', b'p']) => "mp4",
            Some([0x47, ..]) => "ts",
            _ if second => "aac",
            _ => "ts",
        }
    };
    let pictures = format!("{stem}.{}", kind(false));
    if !pieces.iter().any(|p| p.second_list) {
        let size = std::fs::metadata(part)?.len();
        return Ok(Finished { path: settle(part, &pictures)?, size, sound: None, not_joined });
    }
    let sound = format!("{stem} (sound).{}", kind(true));
    let mut from = std::fs::File::open(part)?;
    let mut sound_part = part.as_os_str().to_owned();
    sound_part.push("-sound");
    let sound_part = PathBuf::from(sound_part);
    let mut outs = [std::fs::File::create(&whole)?, std::fs::File::create(&sound_part)?];
    for p in pieces {
        std::io::copy(&mut std::io::Read::take(&mut from, p.size), &mut outs[usize::from(p.second_list)])?;
    }
    drop(outs);
    let size = std::fs::metadata(&whole)?.len();
    let sound = settle(&sound_part, &sound)?;
    let pictures = settle(&whole, &pictures)?;
    let _ = std::fs::remove_file(part);
    let sound = sound.file_name().map(|n| n.to_string_lossy().into_owned());
    Ok(Finished { path: pictures, size, sound, not_joined })
}
