//! Reaching the account's devices on other networks.
//!
//! Routers let nothing in that was not asked for. So both computers ask a public service how they look
//! from outside (STUN), tell each other through the account's server, sealed so that it cannot read
//! it, and then send to each other at the same moment. Each router takes the other's packets for
//! answers. Over the way that opens they speak QUIC. Where no way opens, the server joins two
//! connections instead. Inside either runs the same connection as on the local network, encrypted
//! between the two computers, so neither the way nor the server has to be trusted.
//!
//! All of this is in the background app. The viewer gets a port on this computer that leads there.
use crate::net::{self, Id, log};
use crate::account;
use anyhow::{Context, Result, anyhow, bail, ensure};
use quinn::rustls;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream, UdpSocket};
use tokio::sync::{Semaphore, oneshot};
use tokio::time::{sleep, timeout};

/// Two independent ones, so that one may be down.
fn stun() -> [String; 2] {
    if cfg!(feature = "dev") {
        if let Some((a, b)) = std::env::var("REMOTE_DESKTOP_STUN").ok().as_deref().and_then(|v| v.split_once(',')) {
            return [a.into(), b.into()];
        }
    }
    ["stun.cloudflare.com:3478".into(), "stun.l.google.com:19302".into()]
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("far").enable_all().build().expect("threads"))
}

fn setting(name: &str) -> bool {
    cfg!(feature = "dev") && std::env::var_os(name).is_some()
}

/// For tests on one computer: never uses the local network.
pub fn only_far() -> bool {
    setting("REMOTE_DESKTOP_FAR_ONLY")
}

/// For tests: only over the internet.
fn no_shortcuts() -> bool {
    cfg!(feature = "dev") && std::env::var("REMOTE_DESKTOP_FAR_ONLY").is_ok_and(|v| v == "internet")
}

/// Ports from which this program connects to its own door for somebody far away.
static MINE: Mutex<Option<HashSet<u16>>> = Mutex::new(None);

/// Whether a connection to the door comes from another network.
pub fn is_far(from: SocketAddr) -> bool {
    from.ip().is_loopback() && MINE.lock().unwrap().as_ref().is_some_and(|m| m.contains(&from.port()))
}

type Expected = Mutex<Option<HashMap<String, oneshot::Sender<String>>>>;
/// Answers to calls made here, and word that a call answered here has to go through the server.
static ANSWERS: Expected = Mutex::new(None);
static FALLBACKS: Expected = Mutex::new(None);

fn expect(where_: &Expected, number: &str) -> oneshot::Receiver<String> {
    let (tx, rx) = oneshot::channel();
    let mut m = where_.lock().unwrap();
    let m = m.get_or_insert_default();
    m.retain(|_, t| !t.is_closed());
    m.insert(number.into(), tx);
    rx
}

fn get<'a>(text: &'a str, key: &str) -> &'a str {
    text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix(' ')).unwrap_or("")
}

fn places(text: &str) -> Vec<SocketAddr> {
    get(text, "at").split(',').filter_map(|a| a.parse().ok()).take(12).collect()
}

// ---------------------------------------------------------------- calling and being called

/// Opens a way to a device of the account: a port on this computer that takes one connection, and
/// whether it goes through the server.
pub fn open(to: &Id) -> Result<(u16, bool)> {
    let to = *to;
    runtime().block_on(call(to))
}

async fn tell(to: Id, text: String) -> Result<()> {
    tokio::task::spawn_blocking(move || account::tell(&to, &text)).await?
}

async fn call(to: Id) -> Result<(u16, bool)> {
    let (number, secret): ([u8; 16], [u8; 32]) = (rand::random(), rand::random());
    let name = net::hex(&number);
    let began = Instant::now();
    let sock = Sock::new().await?;
    let answer = expect(&ANSWERS, &name);
    tell(to, format!("ask\nnumber {name}\nsecret {}\nat {}\n", net::hex(&secret), sock.places)).await?;
    let answer = timeout(Duration::from_secs(8), answer).await.map_err(|_| anyhow!("it does not answer"))??;
    let hash: [u8; 32] = net::unhex(get(&answer, "hash")).context("odd answer")?;
    let direct = async {
        ensure!(!setting("REMOTE_DESKTOP_NO_DIRECT"), "switched off");
        let to = sock.punch(places(&answer), &number, &secret, true).await?;
        let e = sock.endpoint(None)?;
        let c = e.connect_with(trusting(hash)?, to, "remote-desktop")?.await?;
        let (w, r) = c.open_bi().await?;
        log(&format!("direct way to {}: {} ms, {:.0} ms there and back", public(to), began.elapsed().as_millis(), c.rtt().as_secs_f64() * 1000.0));
        anyhow::Ok(Way { r: Box::new(r), w: Box::new(w), quic: Some((e, c)) })
    };
    let mut way = match timeout(Duration::from_secs(4), direct).await.unwrap_or_else(|_| Err(anyhow!("no answer"))) {
        Ok(w) => w,
        Err(e) => {
            log(&format!("no direct way ({e:#}), going through the server"));
            tell(to, format!("fallback\nnumber {name}\n")).await?;
            relay(&name).await?
        }
    };
    let relayed = way.quic.is_none();
    way.w.write_all(&secret).await?;
    let l = TcpListener::bind("127.0.0.1:0").await?;
    let port = l.local_addr()?.port();
    tokio::spawn(async move {
        if let Ok(Ok((s, _))) = timeout(Duration::from_secs(10), l.accept()).await {
            drop(l);
            way.join(s).await;
        }
    });
    Ok((port, relayed))
}

/// Whether an address is on the internet, for the log, which should not name it.
fn public(a: SocketAddr) -> &'static str {
    match a.ip() {
        ip if net::is_local(ip) => "a local address",
        IpAddr::V4(_) => "another network",
        IpAddr::V6(_) => "another network, IPv6",
    }
}

/// A message from another device of the account.
pub fn heard(from: Id, text: String) {
    let number = get(&text, "number").to_owned();
    let give = |to: &Expected| {
        if let Some(t) = to.lock().unwrap().as_mut().and_then(|m| m.remove(&number)) {
            let _ = t.send(text.clone());
        }
    };
    match text.lines().next() {
        Some("answer") => give(&ANSWERS),
        Some("fallback") => give(&FALLBACKS),
        Some("wake") => crate::wake::asked(&text),
        Some("ask") => {
            runtime().spawn(async move {
                static BUSY: Semaphore = Semaphore::const_new(8);
                let Ok(_one) = BUSY.try_acquire() else { return };
                if let Err(e) = answer(from, &text).await {
                    log(&format!("called from another network: {e:#}"));
                }
            });
        }
        _ => {}
    }
}

async fn answer(from: Id, ask: &str) -> Result<()> {
    let name = get(ask, "number").to_owned();
    let number: [u8; 16] = net::unhex(&name).context("odd call")?;
    let secret: [u8; 32] = net::unhex(get(ask, "secret")).context("odd call")?;
    let sock = Sock::new().await?;
    let own = rcgen::generate_simple_self_signed(vec!["remote-desktop".to_owned()])?;
    let cert = own.cert.der().clone();
    let hash = net::hex(&Sha256::digest(&cert));
    let fallback = expect(&FALLBACKS, &name);
    tell(from, format!("answer\nnumber {name}\nhash {hash}\nat {}\n", sock.places)).await?;
    let direct = async {
        ensure!(!setting("REMOTE_DESKTOP_NO_DIRECT"), "switched off");
        sock.punch(places(ask), &number, &secret, false).await?;
        let mut tls = rustls::ServerConfig::builder_with_provider(provider()).with_protocol_versions(&[&rustls::version::TLS13])?.with_no_client_auth().with_single_cert(vec![cert], rustls::pki_types::PrivatePkcs8KeyDer::from(own.signing_key.serialize_der()).into())?;
        tls.alpn_protocols = vec![b"remote-desktop".to_vec()];
        let mut config = quinn::ServerConfig::with_crypto(Arc::new(quinn::crypto::rustls::QuicServerConfig::try_from(tls)?));
        config.transport_config(transport());
        let e = sock.endpoint(Some(config))?;
        let c = e.accept().await.context("closed")?.await?;
        let (w, r) = c.accept_bi().await?;
        anyhow::Ok(Way { r: Box::new(r), w: Box::new(w), quic: Some((e, c)) })
    };
    let mut way = tokio::select! {
        w = async { match timeout(Duration::from_secs(8), direct).await { Ok(Ok(w)) => w, _ => std::future::pending().await } } => w,
        w = async { match timeout(Duration::from_secs(12), fallback).await { Ok(Ok(_)) => relay(&name).await, _ => Err(anyhow!("no way opened")) } } => w?,
    };
    let mut theirs = [0; 32];
    timeout(Duration::from_secs(20), way.r.read_exact(&mut theirs)).await??;
    ensure!(theirs == secret, "somebody else connected");
    // From here on it is a connection like those from the local network, and has to prove itself again.
    let s = TcpSocket::new_v4()?;
    s.bind("127.0.0.1:0".parse()?)?;
    let port = s.local_addr()?.port();
    MINE.lock().unwrap().get_or_insert_default().insert(port);
    if let Ok(s) = s.connect(SocketAddr::from(([127, 0, 0, 1], net::host_port()))).await {
        way.join(s).await;
    }
    MINE.lock().unwrap().get_or_insert_default().remove(&port);
    Ok(())
}

struct Way {
    r: Box<dyn AsyncRead + Send + Unpin>,
    w: Box<dyn AsyncWrite + Send + Unpin>,
    /// Ends the connection when dropped.
    quic: Option<(quinn::Endpoint, quinn::Connection)>,
}

impl Way {
    /// Carries everything both ways until either side ends.
    async fn join(self, mut s: TcpStream) {
        let _ = s.set_nodelay(true);
        // What waits in here is delay.
        let _ = socket2::SockRef::from(&s).set_recv_buffer_size(128 << 10);
        let mut far = tokio::io::join(self.r, self.w);
        let _ = tokio::io::copy_bidirectional_with_sizes(&mut s, &mut far, 64 << 10, 64 << 10).await;
        if let Some((e, c)) = self.quic {
            c.close(0u32.into(), b"");
            let _ = timeout(Duration::from_secs(1), e.wait_idle()).await;
        }
    }
}

// ---------------------------------------------------------------- the direct way

struct Sock {
    s: UdpSocket,
    /// Speaks IPv6 too, and then sees IPv4 addresses as part of it.
    dual: bool,
    /// Where it may be reached, for the other side.
    places: String,
}

const PING: u8 = 1;
const PONG: u8 = 2;
const GO: u8 = 3;

impl Sock {
    async fn new() -> Result<Self> {
        use socket2::{Domain, Protocol, Socket, Type};
        let both = || -> std::io::Result<Socket> {
            let s = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
            s.set_only_v6(false)?;
            s.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)).into())?;
            Ok(s)
        };
        let (s, dual) = match both() {
            Ok(s) => (s, true),
            Err(_) => {
                let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
                s.bind(&SocketAddr::from(([0, 0, 0, 0], 0)).into())?;
                (s, false)
            }
        };
        s.set_nonblocking(true)?;
        let mut me = Sock { s: UdpSocket::from_std(s.into())?, dual, places: String::new() };
        let port = me.s.local_addr()?.port();
        let mut at: Vec<SocketAddr> = Vec::new();
        // Connecting a UDP socket only picks the route; nothing is sent.
        for (from, to) in [("0.0.0.0:0", "192.0.2.1:9"), ("0.0.0.0:0", "100.100.100.100:9"), ("[::]:0", "[2001:4860:4860::8888]:53")] {
            let ip = std::net::UdpSocket::bind(from).and_then(|u| u.connect(to).and_then(|()| u.local_addr())).map(|a| a.ip());
            if let Ok(ip) = ip.as_ref().map(|ip| *ip).map_err(drop).and_then(|ip| if no_shortcuts() { Err(()) } else { Ok(ip) }) {
                let good = match ip {
                    IpAddr::V4(_) => net::is_local(ip) || !ip.is_loopback(),
                    IpAddr::V6(a) => dual && a.segments()[0] & 0xe000 == 0x2000,
                };
                if good && !at.iter().any(|a| a.ip() == ip) {
                    at.push(SocketAddr::new(ip, port));
                }
            }
        }
        for a in me.outside().await {
            if !at.contains(&a) {
                at.push(a);
            }
        }
        me.places = at.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(",");
        Ok(me)
    }

    async fn send(&self, b: &[u8], to: SocketAddr) {
        let to = match to {
            SocketAddr::V4(a) if self.dual => SocketAddr::new(a.ip().to_ipv6_mapped().into(), a.port()),
            SocketAddr::V6(_) if !self.dual => return,
            a => a,
        };
        let _ = self.s.send_to(b, to).await;
    }

    async fn receive(&self, b: &mut [u8]) -> (usize, SocketAddr) {
        loop {
            match self.s.recv_from(b).await {
                Ok((n, from)) => return (n, SocketAddr::new(from.ip().to_canonical(), from.port())),
                // Windows reports an earlier packet that nobody took as an error here.
                Err(_) => sleep(Duration::from_millis(1)).await,
            }
        }
    }

    /// How this socket looks from the internet. The two answers differ behind some routers.
    async fn outside(&self) -> Vec<SocketAddr> {
        let [a, b] = stun();
        let look = |s: String| async move { tokio::net::lookup_host(s).await.ok().and_then(|mut a| a.find(SocketAddr::is_ipv4)) };
        let (a, b) = timeout(Duration::from_millis(800), async { tokio::join!(look(a), look(b)) }).await.unwrap_or_default();
        let servers: Vec<SocketAddr> = [a, b].into_iter().flatten().collect();
        let id: [u8; 12] = rand::random();
        let ask = [&[0, 1, 0, 0, 0x21, 0x12, 0xA4, 0x42][..], &id].concat();
        let (mut found, mut answered) = (Vec::new(), HashSet::new());
        let mut b = [0; 1500];
        for wait in [120, 200, 400] {
            for s in servers.iter().filter(|s| !answered.contains(*s)) {
                self.send(&ask, *s).await;
            }
            let end = tokio::time::Instant::now() + Duration::from_millis(wait);
            while answered.len() < servers.len() {
                let Ok((n, from)) = tokio::time::timeout_at(end, self.receive(&mut b)).await else { break };
                if let Some(a) = read_stun(&b[..n], &id).filter(|_| servers.contains(&from)) {
                    answered.insert(from);
                    if !found.contains(&a) {
                        found.push(a);
                    }
                }
            }
            // One is enough; the other is only a second chance.
            if !answered.is_empty() {
                break;
            }
        }
        found
    }

    /// Sends to everywhere the other side may be until something gets through both ways. The caller
    /// (`first`) picks the way; the other one takes what it picked.
    async fn punch(&self, mut to: Vec<SocketAddr>, number: &[u8; 16], secret: &[u8; 32], first: bool) -> Result<SocketAddr> {
        let packet = |kind: u8, first: bool| -> Vec<u8> {
            let mut h = Sha256::new();
            h.update(b"remote-desktop punch");
            h.update(secret);
            h.update(number);
            h.update([kind, first as u8]);
            [&[kind][..], number, &h.finalize()[..16]].concat()
        };
        let (ping, pong, go) = (packet(PING, first), packet(PONG, first), packet(GO, true));
        let (their_ping, their_pong) = (packet(PING, !first), packet(PONG, !first));
        let (began, mut b, mut heard) = (Instant::now(), [0; 1500], HashSet::new());
        let mut tick = tokio::time::interval(Duration::from_millis(40));
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    // Often at first, as both start at about the same time.
                    let late = began.elapsed() > Duration::from_secs(1);
                    if late {
                        sleep(Duration::from_millis(60)).await;
                    }
                    ensure!(began.elapsed() < Duration::from_secs(if first { 3 } else { 7 }), "nothing gets through");
                    for a in &to {
                        self.send(&ping, *a).await;
                    }
                }
                (n, from) = self.receive(&mut b) => {
                    let m = &b[..n];
                    if m == their_ping {
                        // Some routers use another port for each destination, so this may be a new place.
                        heard.insert(from);
                        if !to.contains(&from) && to.len() < 24 {
                            to.push(from);
                        }
                        self.send(&pong, from).await;
                    } else if m == their_pong && first {
                        for _ in 0..3 {
                            self.send(&go, from).await;
                        }
                        return Ok(from);
                    } else if !first && (m == go || heard.contains(&from) && m.first().is_some_and(|b| b & 0xc0 == 0xc0)) {
                        return Ok(from);
                    }
                }
            }
        }
    }

    fn endpoint(self, server: Option<quinn::ServerConfig>) -> Result<quinn::Endpoint> {
        Ok(quinn::Endpoint::new(quinn::EndpointConfig::default(), server, self.s.into_std()?, Arc::new(quinn::TokioRuntime))?)
    }
}

/// The address in a STUN answer to the question with this id.
fn read_stun(m: &[u8], id: &[u8; 12]) -> Option<SocketAddr> {
    if m.len() < 20 || m[..2] != [1, 1] || m[8..20] != *id {
        return None;
    }
    let mut rest = &m[20..];
    while rest.len() >= 4 {
        let (kind, n) = (u16::from_be_bytes([rest[0], rest[1]]), u16::from_be_bytes([rest[2], rest[3]]) as usize);
        let v = rest.get(4..4 + n)?;
        // XOR-MAPPED-ADDRESS, IPv4
        if kind == 0x20 && n >= 8 && v[1] == 1 {
            let port = u16::from_be_bytes([v[2] ^ 0x21, v[3] ^ 0x12]);
            return Some(SocketAddr::from(([v[4] ^ 0x21, v[5] ^ 0x12, v[6] ^ 0xA4, v[7] ^ 0x42], port)));
        }
        rest = rest.get(4 + n.next_multiple_of(4)..)?;
    }
    None
}

#[allow(deprecated)] // see `account`
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    static P: OnceLock<Arc<rustls::crypto::CryptoProvider>> = OnceLock::new();
    P.get_or_init(|| Arc::new(rustls::crypto::ring::default_provider())).clone()
}

fn transport() -> Arc<quinn::TransportConfig> {
    let mut t = quinn::TransportConfig::default();
    t.max_idle_timeout(Some(Duration::from_secs(10).try_into().expect("short")));
    t.keep_alive_interval(Some(Duration::from_secs(2)));
    t.stream_receive_window((8u32 << 20).into());
    t.receive_window((16u32 << 20).into());
    // Room for a fast connection to the other side of the world, but no more: what waits is delay.
    t.send_window(3 << 20);
    Arc::new(t)
}

fn trusting(hash: [u8; 32]) -> Result<quinn::ClientConfig> {
    let mut tls = rustls::ClientConfig::builder_with_provider(provider()).with_protocol_versions(&[&rustls::version::TLS13])?.dangerous().with_custom_certificate_verifier(Arc::new(Only(hash))).with_no_client_auth();
    tls.alpn_protocols = vec![b"remote-desktop".to_vec()];
    let mut c = quinn::ClientConfig::new(Arc::new(quinn::crypto::rustls::QuicClientConfig::try_from(tls)?));
    c.transport_config(transport());
    Ok(c)
}

/// Accepts the one certificate whose hash came with the answer.
#[derive(Debug)]
struct Only([u8; 32]);

impl rustls::client::danger::ServerCertVerifier for Only {
    fn verify_server_cert(&self, cert: &rustls::pki_types::CertificateDer<'_>, _: &[rustls::pki_types::CertificateDer<'_>], _: &rustls::pki_types::ServerName<'_>, _: &[u8], _: rustls::pki_types::UnixTime) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if Sha256::digest(cert)[..] == self.0 { Ok(rustls::client::danger::ServerCertVerified::assertion()) } else { Err(rustls::Error::General("another computer answered".into())) }
    }
    fn verify_tls12_signature(&self, _: &[u8], _: &rustls::pki_types::CertificateDer<'_>, _: &rustls::DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("only TLS 1.3".into()))
    }
    fn verify_tls13_signature(&self, message: &[u8], cert: &rustls::pki_types::CertificateDer<'_>, dss: &rustls::DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &provider().signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        provider().signature_verification_algorithms.supported_schemes()
    }
}

// ---------------------------------------------------------------- through the server

trait Both: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Both for T {}

/// Meets the other side at the server, which joins the two connections with this number.
async fn relay(number: &str) -> Result<Way> {
    let (site, user, me, token) = account::pass()?;
    let (secure, host) = if let Some(h) = site.strip_prefix("https://") { (true, h) } else { (false, site.trim_start_matches("http://")) };
    let to = if host.contains(':') { host.to_owned() } else { format!("{host}:443") };
    let s = timeout(Duration::from_secs(8), TcpStream::connect(to)).await.context("the server cannot be reached")??;
    s.set_nodelay(true)?;
    let mut s: Box<dyn Both> = if secure {
        let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        let tls = rustls::ClientConfig::builder_with_provider(provider()).with_safe_default_protocol_versions()?.with_root_certificates(roots).with_no_client_auth();
        Box::new(tokio_rustls::TlsConnector::from(Arc::new(tls)).connect(host.to_owned().try_into()?, s).await?)
    } else {
        Box::new(s)
    };
    s.write_all(format!("GET /api/relay HTTP/1.1\r\nHost: {host}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nX-User: {user}\r\nX-Device: {me}\r\nX-Token: {token}\r\nX-Number: {number}\r\n\r\n").as_bytes()).await?;
    s.flush().await?;
    let mut head = Vec::new();
    timeout(Duration::from_secs(20), async {
        while !head.ends_with(b"\r\n\r\n") {
            ensure!(head.len() < 4096, "odd answer");
            head.push(s.read_u8().await?);
        }
        Ok(())
    })
    .await
    .map_err(|_| anyhow!("the other computer did not come"))??;
    if !head.starts_with(b"HTTP/1.1 101") {
        bail!("the server is busy");
    }
    let (r, w) = tokio::io::split(s);
    Ok(Way { r: Box::new(r), w: Box::new(w), quic: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stun_answers() {
        let id = [7; 12];
        let mut m = [&[1, 1, 0, 12, 0x21, 0x12, 0xA4, 0x42][..], &id, &[0, 0x20, 0, 8, 0, 1]].concat();
        m.extend([(4660u16 ^ 0x2112).to_be_bytes().to_vec(), vec![203 ^ 0x21, 0x12, 113 ^ 0xA4, 9 ^ 0x42]].concat());
        assert_eq!(read_stun(&m, &id), Some("203.0.113.9:4660".parse().unwrap()));
        assert_eq!(read_stun(&m, &[8; 12]), None);
        for n in 0..m.len() {
            read_stun(&m[..n], &id);
        }
    }

    #[test]
    fn two_sockets_find_each_other() {
        runtime().block_on(async {
            let (a, b) = (Sock::new().await.unwrap(), Sock::new().await.unwrap());
            let at = |s: &Sock| vec![SocketAddr::from(([127, 0, 0, 1], s.s.local_addr().unwrap().port()))];
            let (to_a, to_b) = (at(&a), at(&b));
            let (x, y) = tokio::join!(a.punch(to_b.clone(), &[1; 16], &[2; 32], true), b.punch(to_a, &[1; 16], &[2; 32], false));
            assert_eq!((x.unwrap(), y.is_ok()), (to_b[0], true));
            // Nobody without the secret gets an answer.
            let (x, y) = tokio::join!(a.punch(to_b, &[1; 16], &[2; 32], true), timeout(Duration::from_secs(1), b.punch(vec![], &[1; 16], &[3; 32], false)));
            assert!(x.is_err() && y.is_err());
        });
    }
}
