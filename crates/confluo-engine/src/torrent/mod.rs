mod ask;
mod relay;

use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ConnectionOptions, ListOnlyResponse, ManagedTorrent,
    Session, SessionOptions,
};
use tokio::sync::watch;
use url::Url;

use crate::disk;
use crate::download::{
    Claim, Command, Config, Outcome, Phase, Route, RouteHealth, RouteSnapshot, Snapshot, Spec, Verdict,
    claim_part, earlier, in_use,
};
use crate::error::{Error, Result};
use crate::journal::{self, Journal};
use crate::limit::RateMeter;
use crate::name;
use crate::proof::{Finding, Kind, Proof};
use crate::ranges::RangeSet;
use relay::Relay;

const MOST_PEERS: usize = 120;
const ASKING: Duration = Duration::from_secs(15);
const SILENT: Duration = Duration::from_secs(90);

pub fn is_magnet(link: &Url) -> bool {
    link.scheme() == "magnet"
}

pub fn is_torrent(link: &Url) -> bool {
    is_magnet(link) || link.path().to_ascii_lowercase().ends_with(".torrent")
}

pub fn shown_name(link: &Url) -> String {
    let given = link.query_pairs().find(|(k, _)| k == "dn").map(|(_, v)| v.into_owned());
    let given = given.or_else(|| Some(name::from_url(link)?.trim_end_matches(".torrent").to_string()));
    given.filter(|n| !n.trim().is_empty()).map_or_else(|| "torrent".into(), |n| name::sanitize(&n))
}

pub fn check_magnet(link: &str) -> std::result::Result<(), String> {
    magnet(link).map(drop)
}

fn magnet(link: &str) -> std::result::Result<librqbit::Magnet, String> {
    let read = librqbit::Magnet::parse(link).map_err(|_| "this magnet link names no torrent".to_string())?;
    match read.as_id20() {
        Some(_) => Ok(read),
        None => Err("this torrent is of version 2 only, which Confluo cannot fetch yet".into()),
    }
}

struct Files {
    name: String,
    folder: bool,
    list: Vec<(PathBuf, u64)>,
}

fn unsafe_name(what: &str) -> Error {
    Error::Torrent(format!("this torrent names a file that cannot be made safely: {what}"))
}

fn files_of(found: &ListOnlyResponse, given: Option<&str>) -> Result<Files> {
    let mut list = Vec::new();
    for f in found.info.iter_file_details() {
        let path = f.filename.to_pathbuf();
        let mut parts = path.components().peekable();
        if parts.peek().is_none() {
            return Err(unsafe_name("one without a name"));
        }
        for part in parts {
            let plain = match part {
                Component::Normal(p) => p.to_str(),
                _ => None,
            };
            let plain = plain.ok_or_else(|| unsafe_name(&path.to_string_lossy()))?;
            if name::sanitize(plain) != plain {
                return Err(unsafe_name(plain));
            }
        }
        list.push((path, f.len));
    }
    let Some((first, _)) = list.first() else { return Err(unsafe_name("it lists no files")) };
    let folder = list.len() > 1 || first.components().count() > 1;
    let own = found.info.name().map(|n| n.to_string()).filter(|n| !n.is_empty());
    let raw = given.map(str::to_string).or(own).unwrap_or_else(|| first.to_string_lossy().into_owned());
    Ok(Files { name: name::sanitize(&raw), folder, list })
}

enum Ended<T> {
    With(T),
    By(Command),
}

async fn unless_told<T>(command: &mut watch::Receiver<Command>, work: impl Future<Output = T>) -> Ended<T> {
    tokio::pin!(work);
    loop {
        let now = *command.borrow_and_update();
        if now.halts() {
            return Ended::By(now);
        }
        tokio::select! {
            got = &mut work => return Ended::With(got),
            changed = command.changed() => {
                if changed.is_err() {
                    return Ended::With(work.await);
                }
            }
        }
    }
}

fn halted(by: Command) -> Outcome {
    if by == Command::Cancel { Outcome::Cancelled } else { Outcome::Paused }
}

fn said(e: impl std::fmt::Display) -> Error {
    Error::Torrent(format!("{e:#}"))
}

pub async fn run(
    spec: Spec,
    cfg: Config,
    routes: watch::Receiver<Vec<Route>>,
    command: watch::Receiver<Command>,
    on_snapshot: &mut (dyn FnMut(Snapshot) + Send),
) -> Result<Outcome> {
    let link = spec.urls.first().cloned().ok_or_else(|| Error::InvalidUrl("no url".into()))?;
    if cfg.post_quantum_only {
        return Err(Error::NotPostQuantum("torrents are not encrypted that way".into()));
    }
    if let Some(p) = &cfg.proxy
        && p.for_url(&Url::parse("https://example.com/").expect("a fixed address")).await?.is_some()
    {
        return Err(Error::Proxy(
            "torrents do not go through a proxy, and Confluo does not go around it".into(),
        ));
    }
    let first_name = spec.file_name.clone().unwrap_or_else(|| shown_name(&link));
    let mut blank = Snapshot::blank(Phase::Probing, first_name);
    on_snapshot(blank.clone());
    let source = if is_magnet(&link) {
        Source::Magnet(magnet(link.as_str()).map_err(Error::Torrent)?)
    } else {
        match crate::video::small_file(&spec, &cfg, &link, routes.clone(), command.clone()).await? {
            Ok(bytes) => Source::File(bytes.into()),
            Err(by) => return Ok(halted(by)),
        }
    };
    let relay = Relay::open(routes.clone(), cfg.limiter.clone(), !cfg.torrent_peers.is_empty()).await?;
    let session = Session::new_with_opts(
        spec.dir.clone(),
        SessionOptions {
            dht: None,
            disable_trackers: !cfg.torrent_peers.is_empty(),
            listen: None,
            connect: Some(ConnectionOptions {
                proxy_url: Some(relay.link()),
                enable_tcp: false,
                ..Default::default()
            }),
            disable_local_service_discovery: true,
            peer_limit: Some(MOST_PEERS),
            client_name_and_version: Some(concat!("Confluo ", env!("CARGO_PKG_VERSION")).into()),
            ..Default::default()
        },
    )
    .await
    .map_err(said)?;
    blank.phase = Phase::Probing;
    let mut job = Job { spec, cfg, link, routes, session, relay, command, blank };
    let got = job.fetch(source, on_snapshot).await;
    job.session.stop().await;
    got
}

enum Source {
    Magnet(librqbit::Magnet),
    File(bytes::Bytes),
}

struct Job {
    spec: Spec,
    cfg: Config,
    link: Url,
    routes: watch::Receiver<Vec<Route>>,
    session: Arc<Session>,
    relay: Relay,
    command: watch::Receiver<Command>,
    blank: Snapshot,
}

enum Watched {
    Done,
    Silent,
    Told(Command),
}

type Tell<'a> = &'a mut (dyn FnMut(Snapshot) + Send);

impl Job {
    fn known(&self) -> Option<Vec<SocketAddr>> {
        (!self.cfg.torrent_peers.is_empty()).then(|| self.cfg.torrent_peers.clone())
    }

    async fn peers(&mut self, of: [u8; 20], alone: bool, tell: Tell<'_>) -> Result<Ended<Vec<SocketAddr>>> {
        if let Some(known) = self.known() {
            return Ok(Ended::With(known));
        }
        let begun = Instant::now();
        let mut rest = Duration::from_secs(5);
        loop {
            self.blank.notes = vec!["Asking the network who has this torrent".into()];
            tell(self.blank.clone());
            let routes = self.routes.borrow_and_update().clone();
            let asked = ask::who_has(of, &routes, None, MOST_PEERS * 2, ASKING);
            let found = match unless_told(&mut self.command, asked).await {
                Ended::By(by) => return Ok(Ended::By(by)),
                Ended::With(found) => found,
            };
            if !found.is_empty() || !alone {
                self.blank.notes.clear();
                return Ok(Ended::With(found));
            }
            if self.cfg.give_up_after.is_some_and(|t| begun.elapsed() > t) {
                return Err(Error::Torrent("nobody who has this torrent was found".into()));
            }
            self.blank.notes = vec!["Nobody who has this torrent was found yet. Asking again soon".into()];
            tell(self.blank.clone());
            if let Ended::By(by) = unless_told(&mut self.command, tokio::time::sleep(rest)).await {
                return Ok(Ended::By(by));
            }
            rest = (rest * 2).min(Duration::from_secs(120));
        }
    }

    async fn look(
        &mut self,
        source: Source,
        tell: Tell<'_>,
    ) -> Result<Ended<(ListOnlyResponse, Vec<SocketAddr>)>> {
        let (add, peers) = match source {
            Source::File(bytes) => (AddTorrent::from_bytes(bytes), Vec::new()),
            Source::Magnet(m) => {
                let hash = m.as_id20().ok_or_else(|| Error::Torrent("a torrent of version 2 only".into()))?;
                let peers = match self.peers(hash.0, m.trackers.is_empty(), tell).await? {
                    Ended::By(by) => return Ok(Ended::By(by)),
                    Ended::With(peers) => peers,
                };
                (AddTorrent::from_url(self.link.as_str().to_string()), peers)
            }
        };
        self.blank.notes = vec!["Reading what is in this torrent".into()];
        tell(self.blank.clone());
        let initial_peers = (!peers.is_empty()).then(|| peers.clone());
        let opts = AddTorrentOptions { list_only: true, initial_peers, ..Default::default() };
        let patience = self.cfg.give_up_after.unwrap_or(Duration::MAX);
        let session = self.session.clone();
        let ask = tokio::time::timeout(patience, session.add_torrent(add, Some(opts)));
        match unless_told(&mut self.command, ask).await {
            Ended::By(by) => Ok(Ended::By(by)),
            Ended::With(Err(_)) => Err(Error::Torrent("nobody who has this torrent answers".into())),
            Ended::With(Ok(got)) => match got.map_err(said)? {
                AddTorrentResponse::ListOnly(found) => Ok(Ended::With((found, peers))),
                _ => Err(Error::Torrent("the torrent could not be read".into())),
            },
        }
    }

    async fn fetch(&mut self, source: Source, tell: Tell<'_>) -> Result<Outcome> {
        let (found, mut peers) = match self.look(source, tell).await? {
            Ended::By(by) => return Ok(halted(by)),
            Ended::With(got) => got,
        };
        let files = files_of(&found, self.spec.file_name.as_deref())?;
        let total: u64 = files.list.iter().map(|f| f.1).sum();
        let private = found.info.info().private;
        let hash = found.info_hash;

        let (part, _claim) = place(&self.spec, &files.name, &self.link);
        if !part.exists()
            && let Some(free) = disk::free_space(&self.spec.dir)
            && free < total
        {
            return Err(Error::DiskFull { need: total, free });
        }
        std::fs::create_dir_all(&part).map_err(Error::Disk)?;
        let note = journal::journal_path(&part);
        let shown = part.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".confluo"));
        self.blank.file_name = shown.unwrap_or(&files.name).to_string();
        self.blank.size = Some(total);
        let _ = journal::save(
            &note,
            &Journal {
                version: journal::VERSION,
                urls: vec![journal::link_key(self.link.as_str())],
                size: Some(total),
                etag: None,
                last_modified: None,
                file_name: self.blank.file_name.clone(),
                done: RangeSet::default(),
                travel: None,
                wrote: None,
                pieces: None,
            },
        );
        peers.extend(found.seen_peers.iter().copied());
        loop {
            if peers.is_empty() && !private {
                peers = match self.peers(hash.0, false, tell).await? {
                    Ended::By(by) => return Ok(tidy(by, &part, &note)),
                    Ended::With(peers) => peers,
                };
            }
            self.blank.notes.clear();
            let initial = std::mem::take(&mut peers);
            let opts = AddTorrentOptions {
                overwrite: true,
                output_folder: Some(part.to_string_lossy().into_owned()),
                initial_peers: (!initial.is_empty()).then_some(initial),
                ..Default::default()
            };
            let session = self.session.clone();
            let add = session.add_torrent(AddTorrent::from_bytes(found.torrent_bytes.clone()), Some(opts));
            let handle = match unless_told(&mut self.command, add).await {
                Ended::By(by) => return Ok(tidy(by, &part, &note)),
                Ended::With(got) => got
                    .map_err(said)?
                    .into_handle()
                    .ok_or_else(|| Error::Torrent("the torrent could not be started".into()))?,
            };
            let watched = self.follow(&handle, tell).await;
            let _ = self.session.delete(handle.id().into(), false).await;
            match watched? {
                Watched::Told(by) => return Ok(tidy(by, &part, &note)),
                Watched::Done => break,
                Watched::Silent => {}
            }
        }
        let (dir, name) = (self.spec.dir.clone(), self.blank.file_name.clone());
        let (staged, folder, list) = (part.clone(), files.folder, files.list.clone());
        let path = tokio::task::spawn_blocking(move || settle(&dir, &name, &staged, folder, &list))
            .await
            .map_err(|e| Error::Disk(std::io::Error::other(e)))?
            .map_err(Error::Disk)?;
        journal::remove(&note);
        let mut last = self.blank.clone();
        last.file_name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        last.size = Some(total);
        last.done = total;
        last.placed = Some(path.clone());
        tell(last);
        let count = files.list.len();
        let what = if count == 1 { "The file is".to_string() } else { format!("All {count} files are") };
        let findings = vec![
            Finding::new(
                Kind::MatchesEntered,
                format!(
                    "{what} what the torrent names: every piece was checked against its SHA-1 ({})",
                    hash.as_string()
                ),
            ),
            Finding::new(
                Kind::Travelled,
                "While it was fetched, the others who share this torrent could see your address, and parts were passed on to them. That ended with the download",
            ),
        ];
        Ok(Outcome::Completed { path, size: total, proof: Proof { findings } })
    }

    async fn follow(&mut self, handle: &ManagedTorrent, tell: Tell<'_>) -> Result<Watched> {
        let Self { cfg, routes, relay, command, blank, .. } = self;
        let mut meters: Vec<(String, RateMeter, u64)> = Vec::new();
        let mut tick = tokio::time::interval(cfg.tick);
        let mut moved = Instant::now();
        let mut before = 0;
        let mut awake = Some(crate::awake::keep());
        loop {
            let now = *command.borrow_and_update();
            if now.halts() {
                return Ok(Watched::Told(now));
            }
            let ways = routes.borrow().clone();
            let stats = handle.stats();
            if let Some(e) = &stats.error {
                return Err(Error::Torrent(e.clone()));
            }
            if stats.finished {
                return Ok(Watched::Done);
            }
            if stats.progress_bytes != before {
                before = stats.progress_bytes;
                moved = Instant::now();
            }
            if cfg.give_up_after.is_some_and(|t| moved.elapsed() > t) {
                return Err(Error::Torrent("nobody who has this torrent answers".into()));
            }
            let nobody = ways.iter().all(|w| relay.meter(&w.id).open.load(Ordering::Acquire) == 0);
            if !ways.is_empty() && nobody && moved.elapsed() > SILENT && cfg.torrent_peers.is_empty() {
                return Ok(Watched::Silent);
            }
            if moved.elapsed() > cfg.awake_for {
                awake = None;
            } else {
                awake.get_or_insert_with(crate::awake::keep);
            }
            let now = Instant::now();
            let mut snaps = Vec::with_capacity(ways.len());
            for route in &ways {
                let meter = relay.meter(&route.id);
                let bytes = meter.brought.load(Ordering::Relaxed);
                let at = meters.iter().position(|m| m.0 == route.id).unwrap_or_else(|| {
                    meters.push((route.id.clone(), RateMeter::new(Duration::from_secs(3), now), 0));
                    meters.len() - 1
                });
                let (_, rate, seen) = &mut meters[at];
                rate.add(bytes - *seen, now);
                *seen = bytes;
                let open = meter.open.load(Ordering::Acquire);
                snaps.push(RouteSnapshot {
                    id: route.id.clone(),
                    label: route.label.clone(),
                    bytes,
                    rate: rate.rate(now),
                    connections: open,
                    target: MOST_PEERS,
                    health: if open > 0 { RouteHealth::Active } else { RouteHealth::Idle },
                    error: None,
                });
            }
            let rate: f64 = snaps.iter().map(|s| s.rate).sum();
            let left = stats.total_bytes.saturating_sub(stats.progress_bytes);
            let limit = cfg.limiter.rate();
            blank.phase = match (ways.is_empty(), stats.live.is_some()) {
                (true, _) => Phase::WaitingForNetwork,
                (_, true) => Phase::Downloading,
                _ => Phase::Verifying,
            };
            blank.size = Some(stats.total_bytes);
            blank.done = stats.progress_bytes;
            blank.rate = rate;
            blank.eta_secs = (rate > 1.0).then_some(left as f64 / rate);
            blank.connections = snaps.iter().map(|s| s.connections).sum();
            blank.sources = blank.connections;
            blank.verdict =
                if limit > 0 && rate >= limit as f64 * 0.85 { Verdict::UserLimit } else { Verdict::Network };
            blank.routes = snaps;
            tell(blank.clone());
            tokio::select! {
                _ = tick.tick() => {}
                _ = command.changed() => {}
            }
        }
    }
}

fn tidy(by: Command, part: &Path, note: &Path) -> Outcome {
    if by == Command::Cancel {
        let _ = std::fs::remove_dir_all(part);
        journal::remove(note);
    }
    halted(by)
}

fn place(spec: &Spec, base: &str, link: &Url) -> (PathBuf, Claim) {
    if let Some(found) = earlier(&spec.dir, base, link.as_str(), |_, part| part.is_dir()) {
        return (found.part, found.claim);
    }
    loop {
        let free = name::unique(&spec.dir, base, |f| {
            let part = f.file_name().and_then(|n| n.to_str()).map(|n| name::part_path(&spec.dir, n));
            f.exists() || part.is_some_and(|p| p.exists() || in_use(&p))
        });
        let part = name::part_path(&spec.dir, &free);
        if let Some(claim) = claim_part(&part) {
            return (part, claim);
        }
    }
}

fn settle(
    dir: &Path,
    name: &str,
    staged: &Path,
    folder: bool,
    list: &[(PathBuf, u64)],
) -> std::io::Result<PathBuf> {
    let origin = Url::parse("about:internet").expect("a fixed address");
    for (file, _) in list {
        disk::mark_from_internet(&staged.join(file), &origin);
    }
    if !folder {
        let from = staged.join(&list[0].0);
        let to = disk::place_new(&from, dir, name)?;
        if !disk::has_mark(&to) {
            disk::mark_from_internet(&to, &origin);
        }
        let _ = std::fs::remove_dir(staged);
        return Ok(to);
    }
    let free = name::unique(dir, name, Path::exists);
    let to = dir.join(free);
    std::fs::rename(staged, &to)?;
    Ok(to)
}
