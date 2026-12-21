//! Reaching a Tiller host over iroh: QUIC to the host's key, direct when the
//! networks allow and through a relay over HTTPS when they don't, so no port
//! has to be open on either side. One stream carries the same frames as
//! `tillerd stdio` does over SSH.
//!
//! pitwall has one iroh identity, kept in ~/.pitwall/tiller-key. A host
//! trusts it once a pairing code has been redeemed with it.

use std::collections::{BTreeSet, HashMap};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use iroh::endpoint::{presets, Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, RelayConfig, RelayMode, RelayUrl, SecretKey, TransportAddr};
use serde_json::Value;
use tokio::sync::broadcast;

pub const ALPN: &[u8] = b"tiller/1";
const SCHEME: &str = "tiller://pair?d=";

fn key_path() -> std::path::PathBuf {
    crate::paths::home().join("tiller-key")
}

/// This install's key, made on first use. Paired hosts know pitwall by it.
fn identity() -> Result<SecretKey> {
    let path = key_path();
    if let Ok(b) = std::fs::read(&path) {
        if let Ok(k) = <[u8; 32]>::try_from(b.as_slice()) {
            return Ok(SecretKey::from_bytes(&k));
        }
    }
    let k = SecretKey::generate();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&path)?;
    f.write_all(&k.to_bytes())?;
    Ok(k)
}

fn tokens_path() -> std::path::PathBuf {
    crate::paths::home().join("tiller-relays.json")
}

/// The token a relay asked for in a pairing code, by relay URL. Kept out of
/// config.toml, next to the key and as private as it.
pub fn relay_token(url: &str) -> String {
    token_in(&tokens_path(), url)
}

pub fn set_relay_token(url: &str, token: &str) -> Result<()> {
    store_token(&tokens_path(), url, token)
}

fn token_in(path: &std::path::Path, url: &str) -> String {
    let Ok(b) = std::fs::read(path) else { return String::new() };
    let v: HashMap<String, String> = serde_json::from_slice(&b).unwrap_or_default();
    v.get(url.trim()).cloned().unwrap_or_default()
}

fn store_token(path: &std::path::Path, url: &str, token: &str) -> Result<()> {
    let mut v: HashMap<String, String> =
        std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    if token.is_empty() {
        if v.remove(url.trim()).is_none() {
            return Ok(());
        }
    } else {
        v.insert(url.trim().to_string(), token.to_string());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    f.write_all(&serde_json::to_vec(&v)?)?;
    Ok(())
}

fn endpoints() -> &'static tokio::sync::Mutex<HashMap<String, Endpoint>> {
    static EPS: OnceLock<tokio::sync::Mutex<HashMap<String, Endpoint>>> = OnceLock::new();
    EPS.get_or_init(Default::default)
}

/// The process's endpoint for hosts on `relay` ("" for the public relays).
/// Binding takes a moment (it finds a relay), so connections share one per
/// relay; a host on a relay of its own gets one homed there.
pub async fn endpoint(relay: &str) -> Result<Endpoint> {
    let relay = relay.trim();
    // Held across bind so two connects at once don't bind twice.
    let mut eps = endpoints().lock().await;
    if let Some(ep) = eps.get(relay).filter(|ep| !ep.is_closed()) {
        return Ok(ep.clone());
    }
    let b = if relay.is_empty() {
        Endpoint::builder(presets::N0)
    } else {
        let url: RelayUrl = relay.parse().map_err(|_| anyhow!("this host's relay address isn't valid: {relay}"))?;
        let mut rc = RelayConfig::new(url, None);
        let token = relay_token(relay);
        if !token.is_empty() {
            rc = rc.with_auth_token(&token);
        }
        // The public relays stay in the map: a host that can't reach its own
        // relay moves to a public one, and this end has to follow it there.
        let map: iroh::RelayMap = rc.into();
        map.extend(&iroh::defaults::prod::default_relay_map());
        Endpoint::builder(presets::N0).relay_mode(RelayMode::Custom(map))
    };
    let ep = b.secret_key(identity()?).bind().await.context("starting iroh")?;
    eps.insert(relay.to_string(), ep.clone());
    Ok(ep)
}

/// Dials the host at `addr` (an `EndpointAddr` as JSON, from its pairing
/// code), through `relay` when the host runs one of its own. Each stream
/// opened on the connection is a session of its own.
pub async fn connect(addr: &str, relay: &str) -> Result<Connection> {
    let addr: EndpointAddr = serde_json::from_str(addr).context("this host's address is damaged; pair it again")?;
    let ep = endpoint(relay).await?;
    tokio::time::timeout(Duration::from_secs(20), ep.connect(addr, ALPN))
        .await
        .map_err(|_| anyhow!("the host didn't answer over iroh in 20 s; is tillerd running there?"))?
        .map_err(|e| anyhow!("iroh: {e}"))
}

/// Opens a stream to the host at `addr`, and hands back the connection
/// it's on so the caller can see which way it goes.
pub async fn open(addr: &str, relay: &str) -> Result<(Connection, RecvStream, SendStream)> {
    let conn = connect(addr, relay).await?;
    let (send, recv) = conn.open_bi().await.map_err(|e| anyhow!("iroh: {e}"))?;
    Ok((conn, recv, send))
}

/// Tells every endpoint the network may have changed.
pub async fn network_change() {
    let eps: Vec<Endpoint> = endpoints().lock().await.values().cloned().collect();
    for ep in eps {
        ep.network_change().await;
    }
}

/// A signal each time this machine's network may have changed: its
/// addresses moved, or it woke from sleep. Connections can't tell on their
/// own until a write fails or pings go unanswered, so holders check theirs.
pub fn network_events() -> broadcast::Receiver<()> {
    static TX: OnceLock<broadcast::Sender<()>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, _) = broadcast::channel(4);
        let t = tx.clone();
        tokio::spawn(async move {
            let tick = Duration::from_secs(2);
            let mut wall = SystemTime::now();
            let mut addrs: Option<BTreeSet<std::net::SocketAddr>> = None;
            loop {
                tokio::time::sleep(tick).await;
                // The monotonic clock stops while the machine sleeps; the wall
                // clock doesn't, so a long gap between ticks means it slept.
                let now = SystemTime::now();
                let slept = now.duration_since(wall).unwrap_or_default() > tick + Duration::from_secs(4);
                wall = now;
                let eps: Vec<Endpoint> = endpoints().lock().await.values().cloned().collect();
                let seen: BTreeSet<_> = eps.iter().flat_map(|ep| ep.addr().ip_addrs().copied().collect::<Vec<_>>()).collect();
                let moved = addrs.as_ref().is_some_and(|a| *a != seen);
                addrs = Some(seen);
                if slept || moved {
                    if slept {
                        network_change().await;
                    }
                    let _ = t.send(());
                }
            }
        });
        tx
    })
    .subscribe()
}

/// Which way a connection to a host goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Direct,
    /// Through the host's own relay, by hostname.
    Relay(String),
    /// Through one of iroh's public relays.
    PublicRelay,
    Ssh,
}

/// iroh's public relays. New regions keep the same domain, so the domain
/// counts too.
fn is_public_relay(url: &RelayUrl) -> bool {
    let host = |u: &RelayUrl| u.host_str().unwrap_or_default().trim_end_matches('.').to_ascii_lowercase();
    let h = host(url);
    h.ends_with(".relay.n0.iroh.link")
        || iroh::defaults::prod::default_relay_map().urls::<Vec<_>>().iter().any(|u| host(u) == h)
}

impl Route {
    pub fn of_addr(addr: &TransportAddr) -> Route {
        match addr {
            TransportAddr::Relay(url) if is_public_relay(url) => Route::PublicRelay,
            TransportAddr::Relay(url) => Route::Relay(url.host_str().unwrap_or_default().trim_end_matches('.').into()),
            _ => Route::Direct,
        }
    }

    /// The path iroh is sending on right now; None until it has picked one.
    /// It changes while connected: relay to direct once hole punching works,
    /// and back if that path stops.
    pub fn of(conn: &Connection) -> Option<Route> {
        let paths = conn.paths();
        let selected = paths.iter().find(|p| p.is_selected());
        selected.map(|p| Route::of_addr(p.remote_addr()))
    }

    /// "Direct", "Relay: myhost.wormhop.dev", "Public relay (backup)" or
    /// "SSH". The GUI translates the same words.
    pub fn label(&self) -> String {
        match self {
            Route::Direct => "Direct".into(),
            Route::Relay(host) => format!("Relay: {host}"),
            Route::PublicRelay => "Public relay (backup)".into(),
            Route::Ssh => "SSH".into(),
        }
    }
}

/// What a pairing code holds.
#[derive(Debug, Clone, PartialEq)]
pub struct Ticket {
    pub name: String,
    pub host_id: String,
    /// The host's `EndpointAddr` as JSON.
    pub addr: String,
    /// Lets this install in once.
    pub code: String,
    pub ssh: Option<(String, u16, String)>,
    /// A relay the host uses instead of the public ones, and its token.
    pub relay: Option<(String, String)>,
}

/// Reads `tiller://pair?d=…` (from `tillerd pair` or the desktop app), alone
/// or inside pasted text such as the whole output of `tillerd pair`, or the
/// JSON inside it.
pub fn parse_ticket(text: &str) -> Result<Ticket> {
    let text = text.trim();
    let v: Value = if let Some(i) = text.find(SCHEME) {
        let d: String = text[i + SCHEME.len()..].chars().take_while(|c| !c.is_whitespace()).collect();
        let json = URL_SAFE_NO_PAD.decode(d.trim_end_matches('=')).context("the pairing code is damaged")?;
        serde_json::from_slice(&json).context("the pairing code is damaged")?
    } else {
        serde_json::from_str(text).map_err(|_| anyhow!("that isn't a Tiller pairing code; run `tillerd pair` on the host"))?
    };
    if v["v"] == 1 {
        bail!("that's an old pairing code; update tillerd on the host and run `tillerd pair`");
    }
    if v["v"] != 2 || !v["host_id"].is_string() {
        bail!("that isn't a Tiller pairing code");
    }
    if !v["addr"].is_object() {
        bail!("the pairing code has no address for the host");
    }
    let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let ssh = v["ssh"]["host"].as_str().filter(|h| !h.is_empty()).map(|h| {
        (h.to_string(), v["ssh"]["port"].as_u64().unwrap_or(22) as u16, s(&v["ssh"]["user"]))
    });
    let relay = match s(&v["relay"]["url"]).trim() {
        "" => None,
        url => {
            url.parse::<RelayUrl>().map_err(|_| anyhow!("the pairing code's relay address isn't valid: {url}"))?;
            Some((url.to_string(), s(&v["relay"]["token"]).trim().to_string()))
        }
    };
    Ok(Ticket { name: s(&v["name"]), host_id: s(&v["host_id"]), addr: v["addr"].to_string(), code: s(&v["code"]), ssh, relay })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_tickets() {
        let json = r#"{"v":2,"name":"box","host_id":"h1","code":"ABCD2345","addr":{"id":"x","addrs":[]},"ssh":{"host":"10.0.0.2","port":2222,"user":"jason"}}"#;
        let t = parse_ticket(&format!("{SCHEME}{}", URL_SAFE_NO_PAD.encode(json))).unwrap();
        assert_eq!(t.name, "box");
        assert_eq!(t.code, "ABCD2345");
        assert_eq!(t.ssh, Some(("10.0.0.2".into(), 2222, "jason".into())));
        assert_eq!(parse_ticket(json).unwrap(), t);
        assert!(parse_ticket(r#"{"v":1,"host_id":"h"}"#).unwrap_err().to_string().contains("old pairing code"));
        assert!(parse_ticket("hello").is_err());
        assert_eq!(t.relay, None);
        // The whole of what `tillerd pair` printed, pasted.
        let pasted = format!("Pairing code for box:\n\n  {SCHEME}{}\n\nGood for ten minutes.", URL_SAFE_NO_PAD.encode(json));
        assert_eq!(parse_ticket(&pasted).unwrap(), t);
    }

    #[test]
    fn tickets_carry_a_relay() {
        let json = r#"{"v":2,"name":"box","host_id":"h1","code":"C","addr":{"id":"x","addrs":[]},"relay":{"url":"https://relay.example.com","token":"sekrit"}}"#;
        let t = parse_ticket(json).unwrap();
        assert_eq!(t.relay, Some(("https://relay.example.com".into(), "sekrit".into())));
        let h = crate::tiller::TillerHost::from_ticket(&t);
        assert_eq!(h.relay, "https://relay.example.com");
        let bad = json.replace("https://relay.example.com", "not a url");
        assert!(parse_ticket(&bad).unwrap_err().to_string().contains("relay address"));
        let none = json.replace("https://relay.example.com", "");
        assert_eq!(parse_ticket(&none).unwrap().relay, None);
    }

    #[test]
    fn relay_tokens_stay_private() {
        let dir = std::env::temp_dir().join(format!("pitwall-relay-{}", std::process::id()));
        let path = dir.join("tiller-relays.json");
        store_token(&path, "https://r.example.com", "t1").unwrap();
        store_token(&path, "https://s.example.com", "t2").unwrap();
        assert_eq!(token_in(&path, "https://r.example.com"), "t1");
        store_token(&path, "https://r.example.com", "").unwrap();
        assert_eq!(token_in(&path, "https://r.example.com"), "");
        assert_eq!(token_in(&path, "https://s.example.com"), "t2");
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn routes_and_labels() {
        let relay = |u: &str| Route::of_addr(&TransportAddr::Relay(u.parse().unwrap()));
        assert_eq!(Route::of_addr(&TransportAddr::Ip("192.168.1.20:41234".parse().unwrap())).label(), "Direct");
        for (url, host) in [
            ("https://myhost.wormhop.dev", "myhost.wormhop.dev"),
            ("https://x.trycloudflare.com/", "x.trycloudflare.com"),
            ("https://y.ngrok-free.app:8443", "y.ngrok-free.app"),
            ("http://127.0.0.1:3340", "127.0.0.1"),
        ] {
            assert_eq!(relay(url), Route::Relay(host.into()));
            assert_eq!(relay(url).label(), format!("Relay: {host}"));
        }
        for url in iroh::defaults::prod::default_relay_map().urls::<Vec<RelayUrl>>() {
            assert_eq!(relay(url.as_str()), Route::PublicRelay, "{url}");
        }
        assert_eq!(relay("https://sae1-1.relay.n0.iroh.link").label(), "Public relay (backup)");
        assert_eq!(relay("https://relay.n0.iroh.link.example.com"), Route::Relay("relay.n0.iroh.link.example.com".into()));
        assert_eq!(Route::Ssh.label(), "SSH");
    }

    fn accept_one(server: &Endpoint) -> tokio::task::JoinHandle<Connection> {
        let server = server.clone();
        tokio::spawn(async move { server.accept().await.unwrap().await.unwrap() })
    }

    /// The route once iroh has settled on one `want` accepts.
    async fn settled(conn: &Connection, want: impl Fn(&Route) -> bool) -> Option<Route> {
        for _ in 0..100 {
            if let Some(r) = Route::of(conn).filter(&want) {
                return Some(r);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Route::of(conn)
    }

    #[tokio::test]
    async fn direct_between_local_endpoints() {
        let ep = || {
            Endpoint::builder(presets::Minimal)
                .relay_mode(iroh::RelayMode::Disabled)
                .alpns(vec![ALPN.to_vec()])
                .bind()
        };
        let (server, client) = (ep().await.unwrap(), ep().await.unwrap());
        let accepted = accept_one(&server);
        let conn = client.connect(server.addr(), ALPN).await.unwrap();
        assert_eq!(settled(&conn, |r| *r == Route::Direct).await, Some(Route::Direct));
        drop(accepted);
        client.close().await;
        server.close().await;
    }

    /// Both ends reach each other only through a relay on 127.0.0.1 (plain
    /// HTTP, no IP transports), so the path can't become direct.
    #[tokio::test]
    async fn relayed_through_a_local_relay() {
        use iroh_relay::server::{RelayConfig as RelayServer, RelayUrls, Server, ServerConfig};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url: RelayUrl = format!("http://{}", listener.local_addr().unwrap()).parse().unwrap();
        let mut relay = RelayServer::from_http_listener(listener).unwrap();
        relay.relay_urls = Some(RelayUrls::new([url.clone()]).unwrap());
        let mut config = ServerConfig::default();
        config.relay = Some(relay);
        let relay_server = Server::spawn(config).await.unwrap();

        let ep = || {
            Endpoint::builder(presets::Minimal)
                .relay_mode(iroh::RelayMode::Custom(iroh::RelayConfig::new(url.clone(), None).into()))
                .clear_ip_transports()
                .alpns(vec![ALPN.to_vec()])
                .bind()
        };
        let (server, client) = (ep().await.unwrap(), ep().await.unwrap());
        tokio::time::timeout(Duration::from_secs(10), server.online()).await.expect("server reaches the relay");
        let accepted = accept_one(&server);
        let addr = EndpointAddr::new(server.id()).with_relay_url(url);
        let conn = tokio::time::timeout(Duration::from_secs(10), client.connect(addr, ALPN)).await.unwrap().unwrap();
        let r = settled(&conn, |r| matches!(r, Route::Relay(_))).await.unwrap();
        assert_eq!(r.label(), "Relay: 127.0.0.1");
        drop(accepted);
        client.close().await;
        server.close().await;
        relay_server.shutdown().await.unwrap();
    }
}

/// Pairs with a real tillerd, then reconnects by key alone. Run with
/// `TILLER_TICKET=$(tillerd pair | grep tiller://) cargo test -p pitwall-core live_pair -- --ignored`,
/// and PITWALL_HOME pointing somewhere disposable.
#[cfg(test)]
mod live {
    use super::*;
    use crate::tiller::{Link, TillerHost};

    #[tokio::test]
    #[ignore = "needs a running tillerd"]
    async fn live_pair() {
        let t = parse_ticket(&std::env::var("TILLER_TICKET").expect("TILLER_TICKET")).unwrap();
        let h = TillerHost::from_ticket(&t);
        let started = std::time::Instant::now();
        let (link, _rx) = Link::pair(&h, &t.code).await.unwrap();
        println!("paired in {:?}", started.elapsed());
        let me = endpoint("").await.unwrap().id().to_string();
        let trusted = link.call("trusted.list", serde_json::json!({})).await.unwrap();
        assert!(trusted.to_string().contains(&me), "{trusted}");
        drop(link);
        let started = std::time::Instant::now();
        let (link, _rx) = Link::connect(&h, true).await.unwrap();
        println!("reconnected in {:?}", started.elapsed());
        link.call("trusted.list", serde_json::json!({})).await.unwrap();
    }
}
