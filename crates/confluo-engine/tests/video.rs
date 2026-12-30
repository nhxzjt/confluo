mod support;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use confluo_engine::video::join::{Stored, join};
use confluo_engine::video::list::{Playlist, best, parse, sound_for};
use confluo_engine::{Command, Error, Outcome, Phase, Route, download};
use sha2::{Digest, Sha256};
use support::{cfg, run, spec};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;
use url::Url;

const KINDS: [(&str, &str, &str); 7] = [
    ("locked", "index.m3u8", "6dc128d7edc01fb70b42f57184cc5059c78db2c8ad16beb645675439c1b84495"),
    ("apart", "master.m3u8", "974c241de6878e490e43d7dd6234cc85870d37ec249d32f961510bf3086b15a8"),
    ("ranges", "index.m3u8", "27b102fb2e0c328de36587997609ae2653bc23b56c60c141cb124ee47168d3db"),
    ("two", "master.m3u8", "07e87d4dcc4bf7ee8bd78d36d47a846f4dc065554ae2a8b7cf7e0f9b766d6b5a"),
    ("joins", "index.m3u8", "8f429fb14b3e40d2ba4c9c75779a5272d85385b8c5272009fab1508ee51a8018"),
    ("packed", "master.m3u8", "9fa15ebff8287a545fa5d2b132249798c5abe448a421220396505bbf15be1a62"),
    ("loose", "index.m3u8", "bc62db139a35cc939807827cae89f8195f3e87b54d6b41a4422b52d4bf573ccf"),
];

fn samples() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/video")
}

#[derive(Default)]
struct Shelf {
    asked: Mutex<Vec<String>>,
    broken: Mutex<HashMap<String, (u32, u16)>>,
    slow: Mutex<HashMap<String, Duration>>,
    other: Mutex<HashMap<String, (String, Vec<u8>)>>,
}

impl Shelf {
    async fn open(self: &Arc<Self>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = format!("http://{}", listener.local_addr().unwrap());
        let me = self.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let me = me.clone();
                tokio::spawn(async move { me.answer(stream).await });
            }
        });
        at
    }

    async fn answer(&self, mut stream: tokio::net::TcpStream) -> Option<()> {
        let mut got = Vec::new();
        loop {
            while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                if stream.read_buf(&mut got).await.ok()? == 0 {
                    return None;
                }
            }
            let text = String::from_utf8_lossy(&got).to_ascii_lowercase();
            got.clear();
            let path = text.split(' ').nth(1)?.trim_start_matches('/').to_string();
            self.asked.lock().unwrap().push(path.clone());
            let wait = self.slow.lock().unwrap().get(&path).copied();
            if let Some(wait) = wait {
                tokio::time::sleep(wait).await;
            }
            let code = self.broken.lock().unwrap().get_mut(&path).filter(|b| b.0 > 0).map(|b| {
                b.0 -= 1;
                b.1
            });
            let own = self.other.lock().unwrap().get(&path).cloned();
            let (kind, whole) = match own {
                Some(own) => own,
                None => (
                    "application/octet-stream".into(),
                    std::fs::read(samples().join(&path)).unwrap_or_default(),
                ),
            };
            let range = text
                .split("range: bytes=")
                .nth(1)
                .and_then(|r| r.split('\r').next())
                .and_then(|r| r.split_once('-'))
                .map(|(a, b)| (a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap_or(usize::MAX)));
            let (head, body) = match (code, range) {
                (Some(code), _) => (format!("HTTP/1.1 {code} No\r\n"), Vec::new()),
                (None, _) if whole.is_empty() => ("HTTP/1.1 404 No\r\n".to_string(), Vec::new()),
                (None, Some((from, to))) => {
                    let to = to.min(whole.len() - 1);
                    let head =
                        format!("HTTP/1.1 206 Part\r\nContent-Range: bytes {from}-{to}/{}\r\n", whole.len());
                    (head, whole[from..=to].to_vec())
                }
                (None, None) => ("HTTP/1.1 200 OK\r\n".to_string(), whole),
            };
            let head = format!("{head}Content-Type: {kind}\r\nContent-Length: {}\r\n\r\n", body.len());
            stream.write_all(head.as_bytes()).await.ok()?;
            stream.write_all(&body).await.ok()?;
        }
    }

    fn put(&self, path: &str, kind: &str, body: impl Into<Vec<u8>>) {
        self.other.lock().unwrap().insert(path.into(), (kind.into(), body.into()));
    }

    fn times(&self, path: &str) -> usize {
        self.asked.lock().unwrap().iter().filter(|p| *p == path).count()
    }
}

fn hash(path: &Path) -> String {
    Sha256::digest(std::fs::read(path).unwrap()).iter().map(|b| format!("{b:02x}")).collect()
}

fn finished(result: Result<Outcome, Error>) -> PathBuf {
    match result.unwrap() {
        Outcome::Completed { path, .. } => path,
        other => panic!("{other:?}"),
    }
}

fn words(result: Result<Outcome, Error>) -> String {
    result.unwrap_err().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn every_kind_of_stream_becomes_the_same_mp4_each_time() {
    let shelf = Arc::new(Shelf::default());
    let at = shelf.open().await;
    for (kind, list, wanted) in KINDS {
        let dir = tempfile::tempdir().unwrap();
        let done = run(spec(dir.path(), &[format!("{at}/{kind}/{list}")])).await;
        let last = done.snaps.iter().rev().find(|s| s.phase == Phase::Downloading);
        assert!(last.is_none_or(|s| s.share.is_some_and(|s| (0.0..=1.0).contains(&s))));
        let path = finished(done.result);
        assert_eq!(path.file_name().unwrap().to_str(), Some(format!("{kind}.mp4").as_str()));
        assert_eq!(hash(&path), wanted, "{kind}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "{kind} left something behind");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_list_is_known_by_what_the_server_calls_it() {
    let shelf = Arc::new(Shelf::default());
    let at = shelf.open().await;
    let list = std::fs::read_to_string(samples().join("two/0.m3u8")).unwrap().replace("0-", "/two/0-");
    shelf.put("watch?id=7", "application/vnd.apple.mpegurl; charset=utf-8", list);
    let dir = tempfile::tempdir().unwrap();
    let path = finished(run(spec(dir.path(), &[format!("{at}/watch?id=7")])).await.result);
    assert_eq!(path.file_name().unwrap(), "watch.mp4");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_video_goes_on_where_it_stopped() {
    let shelf = Arc::new(Shelf::default());
    let at = shelf.open().await;
    shelf.slow.lock().unwrap().insert("locked/p2.ts".into(), Duration::from_secs(30));
    let dir = tempfile::tempdir().unwrap();
    let link = format!("{at}/locked/index.m3u8");
    let (_routes, routes) = watch::channel(vec![Route::system()]);
    let (say, command) = watch::channel(Command::Run);
    let pause = |s: confluo_engine::Snapshot| {
        if s.share.is_some_and(|s| s > 0.6) {
            let _ = say.send(Command::Pause);
        }
    };
    let mut pause = pause;
    let first =
        download(spec(dir.path(), std::slice::from_ref(&link)), cfg(), routes, command, &mut pause).await;
    assert_eq!(first.unwrap(), Outcome::Paused);
    shelf.slow.lock().unwrap().clear();
    let path = finished(run(spec(dir.path(), &[link])).await.result);
    assert_eq!(hash(&path), KINDS[0].2);
    assert_eq!(shelf.times("locked/p0.ts"), 1);
    assert_eq!(shelf.times("locked/p1.ts"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_server_is_asked_again_and_a_missing_piece_is_named() {
    let shelf = Arc::new(Shelf::default());
    let at = shelf.open().await;
    shelf.broken.lock().unwrap().insert("locked/p1.ts".into(), (3, 503));
    let dir = tempfile::tempdir().unwrap();
    let link = format!("{at}/locked/index.m3u8");
    let path = finished(run(spec(dir.path(), std::slice::from_ref(&link))).await.result);
    assert_eq!(hash(&path), KINDS[0].2);

    shelf.broken.lock().unwrap().insert("locked/p1.ts".into(), (99, 404));
    shelf.slow.lock().unwrap().insert("locked/p0.ts".into(), Duration::from_secs(3));
    let dir = tempfile::tempdir().unwrap();
    let said = words(run(spec(dir.path(), &[link])).await.result);
    assert!(said.contains("piece 2 of 3") && said.contains("404"), "{said}");
}

#[tokio::test(flavor = "multi_thread")]
async fn protected_live_and_strange_lists_are_refused_in_words() {
    let shelf = Arc::new(Shelf::default());
    let at = shelf.open().await;
    let kind = "application/x-mpegurl";
    let drm = "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,KEYFORMAT=\"com.widevine\",URI=\"x\"\n#EXTINF:2,\na.ts\n#EXT-X-ENDLIST\n";
    shelf.put("drm.m3u8", kind, drm);
    shelf.put("live.m3u8", kind, "#EXTM3U\n#EXTINF:2,\nlocked/p0.ts\n");
    shelf.put("file.m3u8", kind, "#EXTM3U\n#EXTINF:2,\nfile:///c:/windows/win.ini\n#EXT-X-ENDLIST\n");
    shelf.put("page.m3u8", "text/html", "<html>Sign in</html>");
    shelf.put(
        "key.m3u8",
        kind,
        "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"page.m3u8\"\n#EXTINF:2,\nlocked/p0.ts\n#EXT-X-ENDLIST\n",
    );
    for (name, part) in [
        ("drm", "protected"),
        ("live", "live broadcast"),
        ("file", "other than a web address"),
        ("page", "cannot be read"),
        ("key", "only given to its own page"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let said = words(run(spec(dir.path(), &[format!("{at}/{name}.m3u8")])).await.result);
        assert!(said.contains(part), "{name}: {said}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_cannot_be_joined_is_kept_as_it_came() {
    let shelf = Arc::new(Shelf::default());
    let at = shelf.open().await;
    let odd: Vec<u8> = (0..188 * 40).map(|n| if n % 188 == 0 { 0x47 } else { 0xff }).collect();
    shelf.put("odd.ts", "video/mp2t", odd.clone());
    shelf.put("odd.m3u8", "audio/mpegurl", "#EXTM3U\n#EXTINF:2,\nodd.ts\n#EXT-X-ENDLIST\n");
    let dir = tempfile::tempdir().unwrap();
    let path = finished(run(spec(dir.path(), &[format!("{at}/odd.m3u8")])).await.result);
    assert_eq!(path.file_name().unwrap(), "odd.ts");
    assert_eq!(std::fs::read(path).unwrap(), odd);
}

#[test]
fn a_list_is_read_as_written() {
    let base = Url::parse("https://example.com/a/list.m3u8").unwrap();
    let text = "#EXTM3U\r\n#EXT-X-MEDIA-SEQUENCE:7\r\n#EXT-X-KEY:METHOD=AES-128,URI=\"k?a=1,b=2\"\r\n#EXTINF:4.5,title\r\n#EXT-X-BYTERANGE:100@50\r\nall.ts\r\n#EXT-X-DISCONTINUITY\r\n#EXTINF:3,\r\n#EXT-X-BYTERANGE:20\r\nall.ts\r\n#EXT-X-ENDLIST";
    let Playlist::Media(m) = parse(text, &base).unwrap() else { panic!() };
    assert!(m.ended && !m.protected);
    assert_eq!(m.seconds, 7.5);
    assert_eq!((m.pieces[0].range, m.pieces[1].range), (Some((50, 100)), Some((150, 20))));
    assert_eq!((m.pieces[0].era, m.pieces[1].era), (0, 1));
    let keys: Vec<_> = m.pieces.iter().map(|p| p.key.clone().unwrap()).collect();
    assert_eq!(keys[0].url.as_str(), "https://example.com/a/k?a=1,b=2");
    assert_eq!((keys[0].iv[15], keys[1].iv[15]), (7, 8));

    let text = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",URI=\"en.m3u8\"\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",DEFAULT=YES,URI=\"vi.m3u8\"\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"in\",DEFAULT=YES\n#EXT-X-STREAM-INF:BANDWIDTH=9,RESOLUTION=1920x1080,CODECS=\"hvc1.1,ac-3\",AUDIO=\"a\"\nh.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=5,RESOLUTION=1920x1080,CODECS=\"avc1.64,mp4a.40.2\",AUDIO=\"a\"\nf.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2,RESOLUTION=1280x720,AUDIO=\"in\"\ns.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=99,CODECS=\"mp4a.40.2\"\nsound.m3u8\n";
    let Playlist::Choices { choices, sounds, .. } = parse(text, &base).unwrap() else { panic!() };
    assert!(best(&choices, None).url.path().ends_with("/f.m3u8"));
    let small = best(&choices, Some(720));
    assert!(small.url.path().ends_with("/s.m3u8"));
    assert_eq!(sound_for(small, &sounds), None);
    assert!(sound_for(best(&choices, None), &sounds).unwrap().path().ends_with("/vi.m3u8"));
    for nonsense in [
        "",
        "#EXTM3U",
        "hello",
        "#EXTM3U\n#EXTINF:nan,\na\n#EXT-X-MAP:x\n",
        "#EXTM3U\n#EXTINF:1,\n#EXT-X-BYTERANGE:18446744073709551615@9\na",
    ] {
        assert!(parse(nonsense, &base).is_err(), "{nonsense}");
    }
}

fn pieces_of(kind: &str, list: &str, second_list: bool) -> Vec<(Stored, Vec<u8>)> {
    let folder = samples().join(kind);
    let base = Url::parse("http://h/").unwrap();
    let text = std::fs::read_to_string(folder.join(list)).unwrap();
    let Playlist::Media(m) = parse(&text, &base).unwrap() else { panic!() };
    m.pieces
        .iter()
        .map(|p| {
            let whole = std::fs::read(folder.join(p.url.path().trim_start_matches('/'))).unwrap();
            let (from, length) = p.range.unwrap_or((0, whole.len() as u64));
            let data = whole[from as usize..(from + length) as usize].to_vec();
            let stored = Stored { size: length, start: p.start, from, era: p.era, second_list, head: p.head };
            (stored, data)
        })
        .collect()
}

#[test]
fn broken_pieces_never_bring_it_down() {
    let dir = tempfile::tempdir().unwrap();
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = |below: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % below.max(1) as u64) as usize
    };
    let mut apart = pieces_of("apart", "0.m3u8", false);
    apart.extend(pieces_of("apart", "1.m3u8", true));
    let kinds = [
        apart,
        pieces_of("ranges", "index.m3u8", false),
        pieces_of("joins", "index.m3u8", false),
        pieces_of("packed", "s.m3u8", false),
        pieces_of("loose", "index.m3u8", false),
    ];
    let mut joined = 0;
    for round in 0..400 {
        let mut pieces = kinds[round % kinds.len()].clone();
        for _ in 0..1 + next(6) {
            let n = next(pieces.len());
            let data = &mut pieces[n].1;
            let near = if next(2) == 0 { 700 } else { usize::MAX };
            let at = next(data.len().min(near));
            match next(4) {
                0 => data[at] = next(256) as u8,
                1 => data[at] ^= 1 << next(8),
                2 => data.truncate(at + 1),
                _ => {
                    let end = (at + 4).min(data.len());
                    data[at..end].fill([0, 0xff, 0x7f, 0x80][next(4)]);
                }
            }
        }
        for (stored, data) in &mut pieces {
            stored.size = data.len() as u64;
        }
        let raw: Vec<u8> = pieces.iter().flat_map(|p| p.1.clone()).collect();
        let stored: Vec<Stored> = pieces.iter().map(|p| p.0).collect();
        std::fs::write(dir.path().join("raw"), &raw).unwrap();
        joined += usize::from(join(&dir.path().join("raw"), &stored, &dir.path().join("whole")).is_ok());
    }
    assert!(joined > 50, "{joined}");
}
