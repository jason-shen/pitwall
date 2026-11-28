//! WebRTC to tillerd, for hosts pitwall can't reach over SSH. It does what the
//! Tiller phone app does (app/lib/src/core/webrtc_link.dart and relay.dart in
//! the tiller repo): one ordered DataChannel labelled "tiller" carries the same
//! byte stream `tillerd stdio` would over SSH, after the SDP offer and answer
//! go through the host's ntfy relay topic or its signalling server.
//!
//! The pairing secret authenticates both ends. Signalling SDPs are HMAC-signed
//! with it, and relay messages are AES-GCM sealed with a key derived from it;
//! either way the SDPs carry the DTLS fingerprints, so whoever carries them
//! can't sit in the middle.

use std::sync::Arc;
use std::time::Duration;

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use bytes::BytesMut;
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde_json::{json, Value};
use sha2::Sha256;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::mpsc;
use webrtc::data_channel::{DataChannelEvent, RTCDataChannelInit};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceGatheringState, RTCIceServer, RTCPeerConnectionState, RTCSessionDescription, SettingEngineBuilder,
};

use crate::tiller::Pairing;

/// The DataChannel label tillerd accepts.
const LABEL: &str = "tiller";
/// tillerd's rtc.MaxMessage: the largest DataChannel message either side sends.
const MAX_MESSAGE: usize = 16 << 10;
const RELAY_PREFIX: &str = "t1.";

fn hmac(secret: &[u8], msg: &str) -> Vec<u8> {
    let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(secret).expect("HMAC takes any key length");
    m.update(msg.as_bytes());
    m.finalize().into_bytes().to_vec()
}

fn sign(secret: &[u8], msg: &str) -> String {
    hex::encode(hmac(secret, msg))
}

fn verify(secret: &[u8], msg: &str, sig: &str) -> bool {
    let Ok(sig) = hex::decode(sig) else { return false };
    let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(secret).expect("HMAC takes any key length");
    m.update(msg.as_bytes());
    m.verify_slice(&sig).is_ok()
}

pub fn relay_topic(secret: &[u8], host_id: &str) -> String {
    let h = hex::encode(hmac(secret, &format!("relay-topic\n{host_id}")));
    format!("tiller-{}", &h[..32])
}

pub fn relay_key(secret: &[u8], host_id: &str) -> Vec<u8> {
    hmac(secret, &format!("relay-key\n{host_id}"))
}

/// Deflates and seals a relay message: `t1.` + base64url(nonce | ciphertext | tag),
/// with the host id as associated data. Matches Go's gcm.Seal layout.
pub fn relay_seal(key: &[u8], host_id: &str, plain: &[u8]) -> Result<String> {
    use std::io::Write;
    let mut z = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
    z.write_all(plain)?;
    let z = z.finish()?;
    let gcm = Aes256Gcm::new_from_slice(key).map_err(|_| anyhow!("relay key isn't 32 bytes"))?;
    let mut nonce = [0u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let sealed = gcm
        .encrypt(&Nonce::from(nonce), Payload { msg: &z, aad: host_id.as_bytes() })
        .map_err(|_| anyhow!("sealing the relay message failed"))?;
    let mut out = nonce.to_vec();
    out.extend_from_slice(&sealed);
    Ok(format!("{RELAY_PREFIX}{}", URL_SAFE_NO_PAD.encode(out)))
}

pub fn relay_open(key: &[u8], host_id: &str, msg: &str) -> Result<Vec<u8>> {
    use std::io::Read;
    let b64 = msg.strip_prefix(RELAY_PREFIX).ok_or_else(|| anyhow!("not a relay message"))?;
    let raw = URL_SAFE_NO_PAD.decode(b64.trim().trim_end_matches('='))?;
    if raw.len() < 12 + 16 {
        bail!("relay message too short");
    }
    let (nonce, body) = raw.split_at(12);
    let gcm = Aes256Gcm::new_from_slice(key).map_err(|_| anyhow!("relay key isn't 32 bytes"))?;
    let nonce: [u8; 12] = nonce.try_into().expect("split at 12");
    let z = gcm
        .decrypt(&Nonce::from(nonce), Payload { msg: body, aad: host_id.as_bytes() })
        .map_err(|_| anyhow!("relay message isn't sealed with this pairing"))?;
    let mut plain = Vec::new();
    flate2::read::DeflateDecoder::new(&z[..]).read_to_end(&mut plain)?;
    Ok(plain)
}

fn http() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder().connect_timeout(Duration::from_secs(10)).build()?)
}

/// Posts the sealed offer to the host's relay topic and waits for its answer.
async fn relay_exchange(ntfy: &str, token: &str, secret: &[u8], host_id: &str, offer: &str) -> Result<String> {
    let c = http()?;
    let topic_url = format!("{}/{}", ntfy.trim_end_matches('/'), relay_topic(secret, host_id));
    let key = relay_key(secret, host_id);
    let auth = |r: reqwest::RequestBuilder| if token.is_empty() { r } else { r.bearer_auth(token) };
    let id = hex::encode(rand::random::<[u8; 8]>());
    let msg = json!({"k": "offer", "id": id, "sdp": offer, "ts": crate::now_unix()});
    let sealed = relay_seal(&key, host_id, msg.to_string().as_bytes())?;

    let resp = auth(c.post(&topic_url)).body(sealed).timeout(Duration::from_secs(15)).send().await.context("relay")?;
    if !resp.status().is_success() {
        bail!("relay: {} {}", resp.status(), resp.text().await.unwrap_or_default().trim());
    }
    let pub_id = resp.json::<Value>().await.ok().and_then(|v| v["id"].as_str().map(String::from)).unwrap_or_default();

    // One streaming subscription from just after the offer: ntfy replays an
    // answer that landed before the stream opened, and polling would eat into
    // ntfy.sh's request limits.
    let since = if pub_id.is_empty() { "all".to_string() } else { pub_id };
    let wait = async {
        let mut resp = auth(c.get(format!("{topic_url}/json?since={since}"))).send().await.context("relay subscribe")?;
        if !resp.status().is_success() {
            bail!("relay subscribe: {}", resp.status());
        }
        let mut buf = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            buf.extend_from_slice(&chunk);
            while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = buf.drain(..=nl).collect();
                let Ok(ev) = serde_json::from_slice::<Value>(&line) else { continue };
                if ev["event"] != "message" {
                    continue;
                }
                let mut text = ev["message"].as_str().unwrap_or_default().to_string();
                // ntfy turns messages over 4 KB into attachments.
                if let Some(url) = ev["attachment"]["url"].as_str() {
                    text = auth(c.get(url)).timeout(Duration::from_secs(15)).send().await?.text().await?;
                }
                if !text.starts_with(RELAY_PREFIX) {
                    continue;
                }
                // Anything else on the topic (older offers, other clients) won't open or match.
                let Ok(plain) = relay_open(&key, host_id, &text) else { continue };
                let Ok(m) = serde_json::from_slice::<Value>(&plain) else { continue };
                if m["k"] == "answer" && m["id"] == id.as_str() {
                    return Ok(m["sdp"].as_str().unwrap_or_default().to_string());
                }
            }
        }
        bail!("the relay stream ended without an answer")
    };
    match tokio::time::timeout(Duration::from_secs(30), wait).await {
        Ok(r) => r,
        Err(_) => bail!("no answer through the relay; is tillerd running with the relay on?"),
    }
}

async fn signal_exchange(signal: &str, host_id: &str, secret: &[u8], offer: &str) -> Result<String> {
    let url = format!("{}/v1/hosts/{host_id}/offer", signal.trim_end_matches('/'));
    let resp = http()?
        .post(&url)
        .json(&json!({"sdp": offer, "sig": sign(secret, &format!("offer\n{offer}"))}))
        .timeout(Duration::from_secs(35))
        .send()
        .await
        .with_context(|| format!("signalling at {signal}"))?;
    if !resp.status().is_success() {
        bail!("signalling: {} {}", resp.status(), resp.text().await.unwrap_or_default().trim());
    }
    let v: Value = resp.json().await?;
    let sdp = v["sdp"].as_str().unwrap_or_default();
    if !verify(secret, &format!("answer\n{sdp}"), v["sig"].as_str().unwrap_or_default()) {
        bail!("the answer wasn't signed by the paired host");
    }
    Ok(sdp.to_string())
}

/// The kinds of ICE candidate in an SDP: host, srflx (from STUN), relay (TURN).
fn candidate_kinds(sdp: &str) -> Vec<&str> {
    let mut kinds = Vec::new();
    for l in sdp.lines().filter(|l| l.starts_with("a=candidate:")) {
        let mut words = l.split_whitespace();
        if let Some(k) = words.find(|w| *w == "typ").and_then(|_| words.next()) {
            if !kinds.contains(&k) {
                kinds.push(k);
            }
        }
    }
    kinds
}

/// A host candidate on a public IPv4 address, as tillerd advertises its
/// wormhop UDP port.
fn public_host_candidate(sdp: &str) -> Option<String> {
    sdp.lines().filter(|l| l.starts_with("a=candidate:")).find_map(|l| {
        let w: Vec<&str> = l.split_whitespace().collect();
        let (ip, port, typ) = (w.get(4)?, w.get(5)?, w.get(7)?);
        let ip: std::net::Ipv4Addr = ip.parse().ok()?;
        // 100.64.0.0/10 is carrier-grade NAT (and Tailscale), not reachable from outside.
        let cgnat = ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64;
        let public = !(ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || cgnat);
        (*typ == "host" && public).then(|| format!("{ip}:{port}"))
    })
}

fn list(kinds: &[&str]) -> String {
    if kinds.is_empty() { "no candidates".into() } else { kinds.join(", ") }
}

struct Handler {
    gathered: mpsc::Sender<()>,
    failed: mpsc::Sender<String>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, s: RTCIceGatheringState) {
        if s == RTCIceGatheringState::Complete {
            let _ = self.gathered.try_send(());
        }
    }

    // Disconnected isn't here: it only means nothing arrived for a few seconds,
    // and a lossy relay path does that and comes back. Failed follows if it doesn't.
    async fn on_connection_state_change(&self, s: RTCPeerConnectionState) {
        if matches!(s, RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed) {
            let _ = self.failed.try_send(format!("WebRTC {s}"));
        }
    }
}

/// Opens the DataChannel and returns it as a byte stream. Dropping the stream
/// closes the peer connection.
pub async fn open(p: &Pairing, host_id: &str) -> Result<DuplexStream> {
    let secret = STANDARD.decode(p.secret.trim()).context("the pairing secret isn't base64; pair again")?;
    let relay = p.relay.as_ref().filter(|r| !r.ntfy.is_empty());
    if relay.is_none() && p.signal.is_empty() {
        bail!("this host has no WebRTC route; turn on the relay or signalling in the tillerd console, then pair again");
    }

    let ice = p
        .ice
        .iter()
        .map(|s| RTCIceServer { urls: s.urls.clone(), username: s.username.clone(), credential: s.credential.clone() })
        .collect();
    let (gathered_tx, mut gathered) = mpsc::channel(1);
    let (failed_tx, mut failed) = mpsc::channel(4);
    // The defaults give each candidate pair 1.4s to answer and call a 5s silence a
    // disconnect. Through a TURN relay on a bad link we've measured 3s round trips
    // and 8s gaps, which never got past that, so check slower and for longer.
    let settings = SettingEngineBuilder::new()
        .with_ice_connection_attempts(Some(Duration::from_millis(500)), Some(60))
        .with_ice_timeouts(Some(Duration::from_secs(15)), Some(Duration::from_secs(45)), Some(Duration::from_secs(2)))
        .build();
    let pc = PeerConnectionBuilder::new()
        .with_configuration(RTCConfigurationBuilder::new().with_ice_servers(ice).build())
        .with_setting_engine(settings)
        .with_handler(Arc::new(Handler { gathered: gathered_tx, failed: failed_tx }))
        // A wildcard binds one socket per interface, which is what gives host candidates.
        .with_udp_addrs(vec!["0.0.0.0:0".to_string()])
        .build()
        .await
        .context("starting WebRTC")?;
    let pc: Arc<dyn PeerConnection> = Arc::new(pc);
    let dc = pc
        .create_data_channel(LABEL, Some(RTCDataChannelInit { ordered: true, ..Default::default() }))
        .await?;

    let result = async {
        let offer = pc.create_offer(None).await?;
        pc.set_local_description(offer).await?;
        // Non-trickle ICE, as on the phone: one round trip, so wait (bounded) for candidates.
        let _ = tokio::time::timeout(Duration::from_secs(5), gathered.recv()).await;
        let sdp = pc.local_description().await.ok_or_else(|| anyhow!("no local description"))?.sdp;
        // An https signalling URL is public (tillerd's own, through wormhop), so it
        // goes first. A plain http one is usually only reachable at home, where the
        // relay, which works from any network, is the better first try.
        let signal_first = p.signal.starts_with("https://") || relay.is_none();
        let first = match (signal_first, relay) {
            (false, Some(r)) => relay_exchange(&r.ntfy, &r.token, &secret, host_id, &sdp).await,
            _ => signal_exchange(&p.signal, host_id, &secret, &sdp).await,
        };
        let answer = match (first, relay) {
            (Ok(a), _) => a,
            (Err(e), Some(r)) if signal_first => relay_exchange(&r.ntfy, &r.token, &secret, host_id, &sdp)
                .await
                .with_context(|| format!("signalling failed ({e:#}), and so did the relay"))?,
            (Err(e), _) if !signal_first && !p.signal.is_empty() => signal_exchange(&p.signal, host_id, &secret, &sdp)
                .await
                .with_context(|| format!("the relay failed ({e:#}), and so did signalling"))?,
            (Err(e), _) => return Err(e),
        };
        pc.set_remote_description(RTCSessionDescription::answer(answer.clone())?).await?;
        let opened = async {
            while let Some(ev) = dc.poll().await {
                match ev {
                    DataChannelEvent::OnOpen => return Ok(()),
                    DataChannelEvent::OnClose => bail!("the DataChannel closed before it opened"),
                    _ => {}
                }
            }
            bail!("the DataChannel closed before it opened")
        };
        let why = tokio::select! {
            r = opened => return r,
            Some(why) = failed.recv() => why,
            // tillerd closes a connection that hasn't opened after 45s.
            _ = tokio::time::sleep(Duration::from_secs(45)) => "the DataChannel didn't open".to_string(),
        };
        // The offer and answer got through, so this is ICE finding no path
        // between the two networks. Say what each side offered, so a missing
        // relay is obvious.
        let (ours, theirs) = (candidate_kinds(&sdp), candidate_kinds(&answer));
        let mut msg = format!("{why} (this machine offered {}, the host {})", list(&ours), list(&theirs));
        if let Some(addr) = public_host_candidate(&answer) {
            msg.push_str(&format!(". The host's public WebRTC port {addr} didn't answer: check its wormhop UDP tunnel, and that UDP gets out of this network"));
        } else if !ours.contains(&"relay") && !theirs.contains(&"relay") {
            msg.push_str(". The host has no public address for WebRTC: give it a wormhop UDP port (RTC_PORT in tiller's Makefile), or add Cloudflare TURN in the tillerd console under Connection");
        } else {
            msg.push_str(". A relay was offered, so UDP to it is blocked or too slow on one of the networks; a VPN, or a router that proxies UDP, does this");
        }
        bail!("{msg}")
    }
    .await;
    if let Err(e) = result {
        let _ = pc.close().await;
        return Err(e);
    }

    let (ours, theirs) = tokio::io::duplex(256 << 10);
    let (mut rd, mut wr) = tokio::io::split(ours);
    let (pc2, dc2) = (pc.clone(), dc.clone());
    tokio::spawn(async move {
        let mut buf = vec![0u8; MAX_MESSAGE];
        loop {
            match rd.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if dc2.send(BytesMut::from(&buf[..n])).await.is_err() {
                        break;
                    }
                }
            }
        }
        // The Link is gone (or the channel is): tear the connection down.
        let _ = dc2.close().await;
        let _ = pc2.close().await;
    });
    tokio::spawn(async move {
        loop {
            tokio::select! {
                ev = dc.poll() => match ev {
                    Some(DataChannelEvent::OnMessage(m)) => {
                        if wr.write_all(&m.data).await.is_err() {
                            break;
                        }
                    }
                    Some(DataChannelEvent::OnClose) | None => break,
                    _ => {}
                },
                Some(_) = failed.recv() => break,
            }
        }
        // Dropping the writer ends the Link's read loop.
        let _ = wr.shutdown().await;
        let _ = pc.close().await;
    });
    Ok(theirs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_candidate_kinds() {
        let sdp = "v=0\r\na=candidate:1 1 udp 2130706431 192.168.1.2 5000 typ host\r\n\
                   a=candidate:2 1 udp 1694498815 1.2.3.4 6000 typ srflx raddr 192.168.1.2 rport 5000\r\n\
                   a=candidate:3 2 udp 1694498815 1.2.3.4 6000 typ srflx raddr 192.168.1.2 rport 5000\r\n";
        assert_eq!(candidate_kinds(sdp), vec!["host", "srflx"]);
        assert!(candidate_kinds("v=0\r\n").is_empty());
        assert_eq!(public_host_candidate(sdp), None);
        let wormhop = "a=candidate:1 1 udp 2130706431 192.168.50.226 34782 typ host\r\n\
                       a=candidate:2 1 udp 2130706431 100.101.2.3 34782 typ host\r\n\
                       a=candidate:3 1 udp 2130706431 45.33.72.178 34782 typ host\r\n";
        assert_eq!(public_host_candidate(wormhop).as_deref(), Some("45.33.72.178:34782"));
    }

    // tiller's fixtures/relay.json, which pins the format across Go, Dart and here.
    const SECRET: &str = "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=";
    const HOST: &str = "a1b2c3d4e5f6a7b8c9d0e1f2";
    const KEY: &str = "HeXZESL2/Ng57fTX8QLyiIMFcDyGavMn9ZVYdDSk4YY=";
    const TOPIC: &str = "tiller-753ca6a53db85f8fd3ad89a48ae6f86d";
    const SEALED: &str = "t1.sad3BDP8rGPWoURGi5L2MmKPrirNOKgtTy9eLGFvd7Hrh6ZXl8WxObC0zlz-7tV74k8pHiOeCeR47LXnY7CQdlxAq2_D9165U7bC54hbYewRsYgNbHH5c_n8o66hTLWmZdXHNVlwezMi7XPuQg";
    const PLAIN: &str = "{\"k\":\"offer\",\"id\":\"o1\",\"sdp\":\"v=0\\r\\no=- 1 2 IN IP4 127.0.0.1\\r\\n\",\"ts\":1764000000}";

    #[test]
    fn relay_matches_the_fixture() {
        let secret = STANDARD.decode(SECRET).unwrap();
        assert_eq!(relay_topic(&secret, HOST), TOPIC);
        let key = relay_key(&secret, HOST);
        assert_eq!(STANDARD.encode(&key), KEY);
        assert_eq!(relay_open(&key, HOST, SEALED).unwrap(), PLAIN.as_bytes());
        let again = relay_seal(&key, HOST, PLAIN.as_bytes()).unwrap();
        assert_eq!(relay_open(&key, HOST, &again).unwrap(), PLAIN.as_bytes());
        assert!(relay_open(&key, "another-host", SEALED).is_err());
    }

    /// Against a real tillerd: TILLER_PAIRING='<pairing JSON>' cargo test -p pitwall-core
    /// live_tillerd -- --ignored --nocapture
    /// With TILLER_E2E_TMUX=1 it also starts a session called pitwall-e2e and types into
    /// it, so only set that against a tillerd with a throwaway tmux server.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn live_tillerd() {
        use crate::tiller::{active_pane, parse_pairing, sessions, Incoming, Link};
        let text = std::env::var("TILLER_PAIRING").expect("TILLER_PAIRING");
        let (h, p) = parse_pairing(&text).unwrap();

        let wrong = crate::tiller::Pairing { secret: STANDARD.encode([7u8; 32]), ..p.clone() };
        let e = Link::connect_webrtc(&wrong, &h.host_id).await.err().expect("a wrong secret must fail");
        println!("wrong secret: {e:#}");

        let (link, mut rx) = Link::connect_webrtc(&p, &h.host_id).await.unwrap();
        let s = sessions(&link).await.unwrap();
        println!("{} sessions over WebRTC: {:?}", s.len(), s.iter().map(|s| &s.name).collect::<Vec<_>>());
        if std::env::var("TILLER_E2E_TMUX").as_deref() != Ok("1") {
            return;
        }
        link.call("sessions.new", json!({"name": "pitwall-e2e"})).await.unwrap();
        let layout = link.call("sessions.attach", json!({"name": "pitwall-e2e", "cols": 80, "rows": 24})).await.unwrap();
        let pane = active_pane(&layout).unwrap();
        // 20 KB of input is more than one DataChannel message, so the chunking is
        // exercised both ways (the tty echoes it back). -icanon lifts the tty's
        // line-length limit; +1 keeps the answer out of the echoed command.
        link.input(pane, b"stty -icanon; head -c 20000 | wc -c | awk '{print $1+1}'\r");
        tokio::time::sleep(Duration::from_secs(1)).await;
        link.input(pane, &[b'x'; 20_000]);
        let mut out = String::new();
        let got = tokio::time::timeout(Duration::from_secs(15), async {
            while let Some(m) = rx.recv().await {
                if let Incoming::PaneOut { pane: p2, data } = m {
                    if p2 == pane {
                        out.push_str(&String::from_utf8_lossy(&data));
                        if out.contains("20001") {
                            return true;
                        }
                    }
                }
            }
            false
        })
        .await;
        let _ = link.call("sessions.kill", json!({"name": "pitwall-e2e"})).await;
        assert_eq!(got, Ok(true), "pane output: {}", &out[out.len().saturating_sub(300)..]);
        println!("sent 20000 bytes into a pane and read the count back over WebRTC");
    }

    #[test]
    fn signatures() {
        let s = b"secret";
        let sig = sign(s, "offer\nv=0");
        assert!(verify(s, "offer\nv=0", &sig));
        assert!(!verify(s, "answer\nv=0", &sig));
        assert!(!verify(b"other", "offer\nv=0", &sig));
    }
}
