//! Local web servers a terminal has printed the address of, so its card can
//! offer to open them. Only an address with `http://` in front counts:
//! `localhost:5432` alone is more likely a database than something to look
//! at. An address shows only while something listens there, which also
//! drops ports an agent CLI opens for itself and never prints.

use std::net::{SocketAddr, TcpStream};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use regex::Regex;

/// How many addresses a terminal keeps, most recent last.
const KEPT: usize = 4;
/// An address split across two reads is found by keeping this much of the last.
const CARRY: usize = 96;
const RECHECK: Duration = Duration::from_secs(3);

#[derive(Default)]
pub struct Seen {
    carry: Vec<u8>,
    /// Port, when it was last checked, and whether it was listening then.
    ports: Vec<(u16, Option<Instant>, bool)>,
}

impl Seen {
    pub fn feed(&mut self, data: &[u8]) {
        let mut buf = std::mem::take(&mut self.carry);
        buf.extend_from_slice(data);
        let keep = buf.len().saturating_sub(CARRY);
        // Cheap test first: the agents' TUIs redraw all the time.
        if buf.windows(3).any(|w| w == b"://") {
            for port in ports_in(&String::from_utf8_lossy(&buf)) {
                self.ports.retain(|(p, ..)| *p != port);
                self.ports.push((port, None, false));
            }
            let extra = self.ports.len().saturating_sub(KEPT);
            self.ports.drain(..extra);
        }
        self.carry = buf.split_off(keep);
    }

    /// The printed ports something is listening on now. Each is checked at
    /// most every few seconds.
    pub fn live(&mut self) -> Vec<u16> {
        self.live_by(listening)
    }

    fn live_by(&mut self, listening: impl Fn(u16) -> bool) -> Vec<u16> {
        for (port, checked, up) in &mut self.ports {
            if checked.is_none_or(|c| c.elapsed() >= RECHECK) {
                *up = listening(*port);
                *checked = Some(Instant::now());
            }
        }
        self.ports.iter().filter(|p| p.2).map(|p| p.0).collect()
    }
}

fn ports_in(text: &str) -> Vec<u16> {
    static ESC: OnceLock<Regex> = OnceLock::new();
    static URL: OnceLock<Regex> = OnceLock::new();
    // Colour and cursor codes can sit inside an address a TUI drew.
    let esc = ESC.get_or_init(|| {
        Regex::new(r"\x1b\[[0-9;?<>=]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").unwrap()
    });
    let url = URL.get_or_init(|| {
        Regex::new(r"https?://(?:localhost|127\.0\.0\.1|0\.0\.0\.0|\[::1?\]):(\d{2,5})\b").unwrap()
    });
    let plain = esc.replace_all(text, "");
    url.captures_iter(&plain)
        .filter_map(|c| c[1].parse::<u16>().ok())
        .filter(|p| *p >= 80)
        .collect()
}

/// Something accepts connections on `port` here. "localhost" may be either
/// address family, and Vite on macOS listens on ::1 only.
pub fn listening(port: u16) -> bool {
    let t = Duration::from_millis(150);
    ["127.0.0.1", "[::1]"].iter().any(|h| {
        format!("{h}:{port}")
            .parse::<SocketAddr>()
            .is_ok_and(|a| TcpStream::connect_timeout(&a, t).is_ok())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_dev_server_addresses_and_nothing_else() {
        assert_eq!(ports_in("  ➜  Local:   http://localhost:5173/"), vec![5173]);
        assert_eq!(
            ports_in("Listening on http://127.0.0.1:8080 and http://[::1]:3000"),
            vec![8080, 3000]
        );
        // Coloured, as Vite prints it.
        assert_eq!(
            ports_in("http://localhost:\x1b[1m5173\x1b[22m/"),
            vec![5173]
        );
        assert!(ports_in("postgres on localhost:5432").is_empty());
        assert!(ports_in("see https://example.com:8443/docs").is_empty());
    }

    #[test]
    fn an_address_split_across_reads_is_found() {
        let mut s = Seen::default();
        s.feed(b"ready at http://local");
        s.feed(b"host:4321/\r\n");
        assert_eq!(s.ports.iter().map(|p| p.0).collect::<Vec<_>>(), vec![4321]);
        // Printed again, it's still one entry.
        s.feed(b"http://localhost:4321\r\n");
        assert_eq!(s.ports.len(), 1);
    }

    // Whether a closed port is free can't be tested for real: once the
    // listener is dropped, anything else on the machine may be listening on
    // that port number over IPv6, and `listening` counts that.
    #[test]
    fn only_listening_ports_are_live() {
        let mut s = Seen::default();
        s.feed(b"http://localhost:5173/ and http://localhost:8080/");
        let up = std::cell::Cell::new(true);
        assert_eq!(s.live_by(|_| up.get()), vec![5173, 8080]);
        up.set(false);
        // Not checked again until RECHECK has passed.
        assert_eq!(s.live_by(|_| up.get()), vec![5173, 8080]);
        for p in &mut s.ports {
            p.1 = None;
        }
        assert!(s.live_by(|_| up.get()).is_empty());
        assert!(s.live_by(|p| p == 8080).is_empty(), "checked again too soon");
        s.ports[1].1 = None;
        assert_eq!(s.live_by(|p| p == 8080), vec![8080]);
    }

    #[test]
    fn a_port_with_a_listener_is_listening() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        assert!(listening(l.local_addr().unwrap().port()));
    }
}
