use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::download::Route;
use crate::http::is_local_ip;
use crate::limit::Limiter;

const CONNECT: Duration = Duration::from_secs(8);
const GREETING: Duration = Duration::from_secs(5);
const DONE: u8 = 0;
const NOT_ALLOWED: u8 = 2;
const UNREACHABLE: u8 = 4;
const NOT_KNOWN: u8 = 7;

type Meters = Mutex<Vec<(String, Arc<Meter>)>>;

#[derive(Default)]
pub struct Meter {
    pub brought: AtomicU64,
    pub open: AtomicUsize,
}

pub struct Relay {
    pub address: SocketAddr,
    secret: String,
    meters: Arc<Meters>,
    task: JoinHandle<()>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Ways {
    routes: watch::Receiver<Vec<Route>>,
    limiter: Arc<Limiter>,
    meters: Arc<Meters>,
    secret: String,
    near_allowed: bool,
}

struct Open(Arc<Meter>);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Relay {
    pub async fn open(
        routes: watch::Receiver<Vec<Route>>,
        limiter: Arc<Limiter>,
        near_allowed: bool,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?;
        let mut bytes = [0u8; 16];
        aws_lc_rs::rand::fill(&mut bytes).map_err(|_| io::Error::other("no random numbers"))?;
        let secret: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let meters = Arc::<Meters>::default();
        let ways =
            Arc::new(Ways { routes, limiter, meters: meters.clone(), secret: secret.clone(), near_allowed });
        let task = tokio::spawn(async move {
            let mut calls = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    Ok((stream, from)) = listener.accept() => {
                        if from.ip().is_loopback() {
                            let ways = ways.clone();
                            calls.spawn(async move { drop(ways.serve(stream).await) });
                        }
                    }
                    Some(_) = calls.join_next() => {}
                }
            }
        });
        Ok(Self { address, secret, meters, task })
    }

    pub fn link(&self) -> String {
        format!("socks5://confluo:{}@{}", self.secret, self.address)
    }

    pub fn meter(&self, route: &str) -> Arc<Meter> {
        meter_of(&self.meters, route)
    }
}

fn meter_of(meters: &Meters, route: &str) -> Arc<Meter> {
    let mut all = meters.lock().unwrap();
    if let Some((_, m)) = all.iter().find(|(id, _)| id == route) {
        return m.clone();
    }
    let new = Arc::<Meter>::default();
    all.push((route.to_string(), new.clone()));
    new
}

fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

impl Ways {
    async fn serve(&self, mut near: TcpStream) -> io::Result<()> {
        near.set_nodelay(true)?;
        let asked = tokio::time::timeout(GREETING, self.greet(&mut near));
        let Some(to) = asked.await.map_err(|_| io::ErrorKind::TimedOut)?? else { return Ok(()) };
        if !self.near_allowed && is_local_ip(to.ip()) {
            return answer(&mut near, NOT_ALLOWED).await;
        }
        let Some((far, route, meter)) = self.reach(to).await else {
            return answer(&mut near, UNREACHABLE).await;
        };
        meter.open.fetch_add(1, Ordering::AcqRel);
        let _open = Open(meter.clone());
        answer(&mut near, DONE).await?;
        let (mut near_in, mut near_out) = near.into_split();
        let (mut far_in, mut far_out) = far.into_split();
        let up = async {
            let _ = tokio::io::copy(&mut near_in, &mut far_out).await;
        };
        let down = async {
            let mut chunk = vec![0u8; 64 * 1024];
            while let Ok(n @ 1..) = far_in.read(&mut chunk).await {
                self.limiter.take(n).await;
                route.limiter.take(n).await;
                meter.brought.fetch_add(n as u64, Ordering::Relaxed);
                if near_out.write_all(&chunk[..n]).await.is_err() {
                    break;
                }
            }
        };
        tokio::select! {
            () = up => {}
            () = down => {}
        }
        Ok(())
    }

    async fn greet(&self, near: &mut TcpStream) -> io::Result<Option<SocketAddr>> {
        const PASSWORD: u8 = 2;
        let mut two = [0u8; 2];
        near.read_exact(&mut two).await?;
        let mut methods = vec![0u8; usize::from(two[1])];
        near.read_exact(&mut methods).await?;
        if two[0] != 5 || !methods.contains(&PASSWORD) {
            near.write_all(&[5, 0xff]).await?;
            return Ok(None);
        }
        near.write_all(&[5, PASSWORD]).await?;
        near.read_exact(&mut two).await?;
        let mut name = vec![0u8; usize::from(two[1])];
        near.read_exact(&mut name).await?;
        let mut word = vec![0u8; usize::from(near.read_u8().await?)];
        near.read_exact(&mut word).await?;
        if !same(&word, self.secret.as_bytes()) {
            near.write_all(&[1, 1]).await?;
            return Ok(None);
        }
        near.write_all(&[1, 0]).await?;
        let mut head = [0u8; 4];
        near.read_exact(&mut head).await?;
        let ip = match (head[1], head[3]) {
            (1, 1) => {
                let mut b = [0u8; 4];
                near.read_exact(&mut b).await?;
                IpAddr::V4(Ipv4Addr::from(b))
            }
            (1, 4) => {
                let mut b = [0u8; 16];
                near.read_exact(&mut b).await?;
                IpAddr::V6(Ipv6Addr::from(b)).to_canonical()
            }
            _ => {
                answer(near, NOT_KNOWN).await?;
                return Ok(None);
            }
        };
        Ok(Some(SocketAddr::new(ip, near.read_u16().await?)))
    }

    async fn reach(&self, to: SocketAddr) -> Option<(TcpStream, Route, Arc<Meter>)> {
        let mut ways: Vec<(Route, Arc<Meter>)> = self
            .routes
            .borrow()
            .iter()
            .filter(|r| r.bind.as_ref().is_none_or(|b| b.supports(&to)))
            .map(|r| (r.clone(), meter_of(&self.meters, &r.id)))
            .collect();
        ways.sort_by_key(|(_, m)| m.open.load(Ordering::Acquire));
        for (route, meter) in ways {
            if let Ok(stream) = confluo_net::connect(route.bind.as_ref(), to, CONNECT).await {
                return Some((stream, route, meter));
            }
        }
        None
    }
}

async fn answer(near: &mut TcpStream, code: u8) -> io::Result<()> {
    near.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0]).await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn ask(relay: &Relay, word: &str, to: SocketAddr) -> Vec<u8> {
        let mut near = TcpStream::connect(relay.address).await.unwrap();
        let mut said = vec![5, 1, 2, 1, 7];
        said.extend_from_slice(b"confluo");
        said.push(word.len() as u8);
        said.extend_from_slice(word.as_bytes());
        let IpAddr::V4(ip) = to.ip() else { panic!("IPv4 only") };
        said.extend_from_slice(&[5, 1, 0, 1]);
        said.extend_from_slice(&ip.octets());
        said.extend_from_slice(&to.port().to_be_bytes());
        near.write_all(&said).await.unwrap();
        let mut got = vec![0; 14];
        let mut n = 0;
        while n < got.len() {
            match near.read(&mut got[n..]).await {
                Ok(more @ 1..) => n += more,
                _ => break,
            }
        }
        got.truncate(n);
        got
    }

    #[tokio::test]
    async fn only_the_download_itself_gets_through_and_never_to_a_near_address() {
        let shop = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let to = shop.local_addr().unwrap();
        let (_routes, routes) = watch::channel(vec![Route::system()]);
        let closed = Relay::open(routes.clone(), Arc::default(), false).await.unwrap();
        assert!(closed.address.ip().is_loopback());
        let stranger = ask(&closed, &"0".repeat(32), to).await;
        assert!([5, 2, 1, 1].starts_with(&stranger), "{stranger:?}");
        assert_eq!(ask(&closed, &closed.secret, to).await[..6], [5, 2, 1, 0, 5, NOT_ALLOWED]);
        let open = Relay::open(routes, Arc::default(), true).await.unwrap();
        assert_eq!(ask(&open, &open.secret, to).await[..6], [5, 2, 1, 0, 5, DONE]);
        assert_ne!(open.secret, closed.secret);
    }
}
