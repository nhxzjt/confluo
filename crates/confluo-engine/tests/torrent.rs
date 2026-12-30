mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use confluo_engine::{Command, Config, Error, Outcome, Phase, Route, Snapshot, Spec, download};
use librqbit::spawn_utils::BlockingSpawner;
use librqbit::{
    AddTorrent, AddTorrentOptions, CreateTorrentOptions, ListenerOptions, Session, SessionOptions,
    create_torrent,
};
use support::cfg;
use tokio::sync::watch;
use url::Url;

fn noise(length: usize, mut seed: u32) -> Vec<u8> {
    std::iter::repeat_with(|| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed.to_le_bytes()[0]
    })
    .take(length)
    .collect()
}

struct Sharer {
    session: Arc<Session>,
    config: Config,
    torrent: Vec<u8>,
    magnet: Url,
}

impl Sharer {
    async fn of(path: &Path, limit: Option<u32>) -> Self {
        let options = CreateTorrentOptions { piece_length: Some(64 << 10), ..Default::default() };
        let made = create_torrent(path, options, &BlockingSpawner::new(1)).await.unwrap();
        let session = Session::new_with_opts(
            path.parent().unwrap().to_path_buf(),
            SessionOptions {
                dht: None,
                disable_trackers: true,
                disable_local_service_discovery: true,
                listen: Some(ListenerOptions {
                    listen_addr: "127.0.0.1:0".parse().unwrap(),
                    ipv4_only: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        session.ratelimits.set_upload_bps(limit.and_then(std::num::NonZeroU32::new));
        let torrent = made.as_bytes().unwrap();
        let folder = if path.is_dir() { path } else { path.parent().unwrap() };
        let options = AddTorrentOptions {
            overwrite: true,
            output_folder: Some(folder.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let added =
            session.add_torrent(AddTorrent::from_bytes(torrent.clone()), Some(options)).await.unwrap();
        added.into_handle().unwrap().wait_until_completed().await.unwrap();
        let magnet = format!("magnet:?xt=urn:btih:{}&dn=some+files", made.info_hash().as_string());
        let config = Config { torrent_peers: vec![session.listen_addr().unwrap()], ..cfg() };
        Self { session, config, torrent: torrent.to_vec(), magnet: Url::parse(&magnet).unwrap() }
    }
}

fn spec(link: &Url, dir: &Path) -> Spec {
    Spec {
        urls: vec![link.clone()],
        dir: dir.to_path_buf(),
        file_name: None,
        headers: Vec::new(),
        checksum: None,
        minisign_key: None,
    }
}

async fn get_until(
    spec: Spec,
    config: Config,
    mut then: impl FnMut(&Snapshot) -> Option<Command> + Send,
) -> Result<Outcome, Error> {
    let (command, told) = watch::channel(Command::Run);
    let (_routes, routes) = watch::channel(vec![Route::system()]);
    let mut on_snapshot = |s: Snapshot| {
        if let Some(next) = then(&s) {
            command.send_replace(next);
        }
    };
    let whole = download(spec, config, routes, told, &mut on_snapshot);
    tokio::time::timeout(Duration::from_secs(40), whole).await.expect("the torrent did not end")
}

async fn get(spec: Spec, config: Config) -> Result<Outcome, Error> {
    get_until(spec, config, |_| None).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_arrives_whole_from_a_magnet_link() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let root = from.path().join("Album");
    std::fs::create_dir_all(root.join("inner")).unwrap();
    let parts = [("one.bin", 700_001), ("inner/two.bin", 300_000), ("three.txt", 12)];
    for (n, (name, length)) in parts.iter().enumerate() {
        std::fs::write(root.join(name), noise(*length, n as u32 + 7)).unwrap();
    }
    let sharer = Sharer::of(&root, None).await;
    let Outcome::Completed { path, size, proof } =
        get(spec(&sharer.magnet, to.path()), sharer.config.clone()).await.unwrap()
    else {
        panic!("not completed")
    };
    assert_eq!(path, to.path().join("Album"));
    assert_eq!(size, 1_000_013);
    for (name, _) in parts {
        assert_eq!(
            std::fs::read(path.join(name)).unwrap(),
            std::fs::read(root.join(name)).unwrap(),
            "{name}"
        );
    }
    assert!(proof.findings[0].text.starts_with("All 3 files are what the torrent names"));
    assert_eq!(std::fs::read_dir(to.path()).unwrap().count(), 1, "nothing else is left behind");
    #[cfg(windows)]
    {
        let mark =
            std::fs::read_to_string(format!("{}:Zone.Identifier", path.join("one.bin").display())).unwrap();
        assert!(mark.contains("ZoneId=3"));
    }
    sharer.session.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn one_file_from_a_torrent_link_pauses_and_goes_on() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let film = from.path().join("film.bin");
    let bytes = noise(3 << 20, 99);
    std::fs::write(&film, &bytes).unwrap();
    std::fs::write(to.path().join("film.bin"), b"something the person already had").unwrap();
    let sharer = Sharer::of(&film, Some(1 << 20)).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let link = Url::parse(&format!("http://{}/film.torrent", listener.local_addr().unwrap())).unwrap();
    let torrent = sharer.torrent.clone();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        while let Ok((mut stream, _)) = listener.accept().await {
            let _ = stream.read(&mut [0; 4096]).await;
            let head =
                format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", torrent.len());
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(&torrent).await;
        }
    });

    let ended = get_until(spec(&link, to.path()), sharer.config.clone(), |s| {
        (s.done > 600_000).then_some(Command::Pause)
    });
    let ended = ended.await.unwrap();
    assert!(matches!(ended, Outcome::Paused));
    assert!(to.path().join("film (1).bin.confluo").is_dir());

    let mut first = None;
    let ended = get_until(spec(&link, to.path()), sharer.config.clone(), |s| {
        if s.phase == Phase::Downloading && s.done > 0 {
            first.get_or_insert(s.done);
        }
        None
    });
    let ended = ended.await.unwrap();
    let Outcome::Completed { path, .. } = ended else { panic!("not completed") };
    assert_eq!(path, to.path().join("film (1).bin"));
    assert!(std::fs::read(&path).unwrap() == bytes);
    assert!(first.unwrap() >= 500_000, "went on from {first:?}");
    assert_eq!(std::fs::read(to.path().join("film.bin")).unwrap(), b"something the person already had");
    assert_eq!(std::fs::read_dir(to.path()).unwrap().count(), 2);
    sharer.session.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_leaves_nothing_and_bad_torrents_are_refused() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let film = from.path().join("film.bin");
    std::fs::write(&film, noise(2 << 20, 5)).unwrap();
    let sharer = Sharer::of(&film, Some(512 << 10)).await;
    let ended = get_until(spec(&sharer.magnet, to.path()), sharer.config.clone(), |s| {
        (s.done > 100_000).then_some(Command::Cancel)
    });
    let ended = ended.await.unwrap();
    assert!(matches!(ended, Outcome::Cancelled));
    assert_eq!(std::fs::read_dir(to.path()).unwrap().count(), 0);

    let nobody = Config {
        torrent_peers: vec!["127.0.0.1:1".parse().unwrap()],
        give_up_after: Some(Duration::from_secs(2)),
        ..cfg()
    };
    let e = get(spec(&sharer.magnet, to.path()), nobody).await.unwrap_err();
    assert!(matches!(e, Error::Torrent(_)), "{e}");
    let newer = Url::parse(
        "magnet:?xt=urn:btmh:1220caf1e1c30e81cb361b9ee167c4aa64228a7fa4fa9f6105232b28ad099f3a302e",
    )
    .unwrap();
    let e = get(spec(&newer, to.path()), sharer.config.clone()).await.unwrap_err();
    assert!(e.to_string().contains("version 2"), "{e}");
    let quantum = Config { post_quantum_only: true, ..sharer.config.clone() };
    let e = get(spec(&sharer.magnet, to.path()), quantum).await.unwrap_err();
    assert!(matches!(e, Error::NotPostQuantum(_)), "{e}");
    sharer.session.stop().await;
}
