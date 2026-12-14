// Plex's GDM discovery, over UDP broadcast.
//
// Two halves that share one probe. Anything looking for players broadcasts
// `M-SEARCH * HTTP/1.0` to port 32412 and each player answers with a block of
// headers describing itself; the same probe to 32410 or 32414 is answered by
// Plex servers instead.
//
// Answering on 32412 is how a Plex Media Server learns a player exists.
// Registering with plex.tv is not enough and never was: verified against PMS
// 1.43.6 by asking `/clients` with this daemon running and freshly
// registered, which listed only the one player on the LAN that answers GDM.
// Home Assistant's Plex integration builds its media_player entities from
// that same list, so answering here is also what puts this player into Home
// Assistant.

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

// Players answer here. Checked rather than assumed: a live Plexamp replied on
// 32412 and said nothing on 32413, while 32410 and 32414 were answered by the
// server. The roadmap's "32410-32414" is really three different jobs.
const PLAYER_PORT: u16 = 32412;
const SERVER_PORTS: [u16; 2] = [32410, 32414];

const PROBE: &[u8] = b"M-SEARCH * HTTP/1.0\r\n\r\n";

pub struct Player {
    pub name: String,
    pub resource_identifier: String,
}

// What a discovered Plex server told us about itself.
#[derive(Debug, Clone)]
pub struct Server {
    pub name: String,
    pub address: IpAddr,
    pub port: u16,
    pub machine_identifier: String,
    pub version: String,
}

impl Server {
    pub fn url(&self) -> String {
        format!("http://{}:{}", self.address, self.port)
    }
}

// The product, version and capability strings come from the crate root rather
// than being repeated here. A controller that finds us by GDM and then talks
// to us over Companion must be told the same things both ways, and two copies
// of a capability list drift.
fn player_reply(p: &Player) -> String {
    // Field set and order are copied from a live Plexamp 4.50.20 answering
    // this same probe, including what it leaves out: no `Host` and no
    // `Updated-At`, both of which the *server* reply carries. Sending fields
    // a real player does not send is how you discover which ones PMS parses
    // strictly, and there is nothing to gain by finding out.
    //
    // It ends on a single CRLF with no blank line after it, which is the one
    // place the player reply and the server reply differ in shape — the
    // server sends the blank line. PMS 1.43.6 accepted both when this was
    // tested, so the reason to send what Plexamp sends is the controllers
    // that were not tested, not PMS.
    format!(
        "HTTP/1.0 200 OK\r\n\
         Content-Type: plex/media-player\r\n\
         Port: {port}\r\n\
         Protocol: plex\r\n\
         Resource-Identifier: {id}\r\n\
         Name: {name}\r\n\
         Version: {version}\r\n\
         Product: {product}\r\n\
         Protocol-Version: {proto_version}\r\n\
         Protocol-Capabilities: {caps}\r\n\
         Device-Class: {class}\r\n",
        port = crate::LISTEN_PORT,
        // The player name is the user's and reaches here from config.json and
        // the claim flow. A newline in it would let it write its own headers.
        id = header_safe(&p.resource_identifier),
        name = header_safe(&p.name),
        version = crate::VERSION,
        product = crate::PRODUCT_NAME,
        proto_version = crate::PROTOCOL_VERSION,
        caps = crate::PROTOCOL_CAPABILITIES,
        class = crate::DEVICE_CLASS,
    )
}

fn header_safe(v: &str) -> String {
    v.replace(['\r', '\n'], " ")
}

// Plex sends `M-SEARCH * HTTP/1.0`. This port sees other broadcast traffic on
// a busy LAN, and replying to all of it would announce this player to things
// that never asked.
fn is_probe(datagram: &[u8]) -> bool {
    datagram.starts_with(b"M-SEARCH")
}

// Answers probes for as long as the process runs.
pub fn spawn_responder(player: Player) {
    tokio::spawn(async move {
        let sock = match tokio::net::UdpSocket::bind(("0.0.0.0", PLAYER_PORT)).await {
            Ok(s) => s,
            Err(e) => {
                eprintln!(
                    "GDM: cannot listen on udp/{PLAYER_PORT} ({e:#}).
  Plex servers will not list this player, so it will not reach Home Assistant's Plex integration and will only be findable through plex.tv. Another Plex player running on this machine is the usual cause."
                );
                return;
            }
        };
        let reply = player_reply(&player);
        let mut buf = [0u8; 1024];
        // Windows reports a previous datagram's ICMP port-unreachable as an
        // error on the *next* recv, so one failure means nothing. A run of
        // them means the socket is gone, and retrying forever would be a spin
        // loop on a Pi rather than a log line.
        let mut failures = 0;
        loop {
            match sock.recv_from(&mut buf).await {
                Ok((n, from)) => {
                    failures = 0;
                    if is_probe(&buf[..n]) {
                        let _ = sock.send_to(reply.as_bytes(), from).await;
                    }
                }
                Err(e) => {
                    failures += 1;
                    if failures >= 16 {
                        eprintln!("GDM: giving up on udp/{PLAYER_PORT} after repeated errors: {e:#}");
                        return;
                    }
                }
            }
        }
    });
}

// Asks the LAN which Plex servers are on it. Used when the configured server
// cannot be reached, which is usually a DHCP lease that moved.
pub async fn discover_servers(wait: Duration) -> Vec<Server> {
    let sock = match tokio::net::UdpSocket::bind(("0.0.0.0", 0u16)).await {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    if sock.set_broadcast(true).is_err() {
        return Vec::new();
    }
    for target in broadcast_targets() {
        for port in SERVER_PORTS {
            let _ = sock.send_to(PROBE, (target, port)).await;
        }
    }

    let mut found: Vec<Server> = Vec::new();
    let mut buf = [0u8; 2048];
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break;
        }
        let Ok(Ok((n, from))) = tokio::time::timeout(left, sock.recv_from(&mut buf)).await else {
            break;
        };
        let body = String::from_utf8_lossy(&buf[..n]);
        if let Some(srv) = parse_server(&body, from.ip()) {
            // Both ports answer, so the same server arrives twice.
            if !found.iter().any(|s| s.machine_identifier == srv.machine_identifier) {
                found.push(srv);
            }
        }
    }
    found
}

// 255.255.255.255 is the correct address and is what a Pi will use. It is not
// the only one sent, because it was measured not to work here: on a Windows
// machine with virtual adapters it goes out somewhere that never reaches the
// LAN, while the subnet broadcast was answered immediately. Working out the
// subnet address properly needs a netmask, which std cannot read, so this
// assumes /24 — which is the assumption, and is why the correct address is
// still sent alongside it.
fn broadcast_targets() -> Vec<Ipv4Addr> {
    let mut out = vec![Ipv4Addr::BROADCAST];
    if let Some(IpAddr::V4(ip)) = crate::local_ip() {
        let o = ip.octets();
        out.push(Ipv4Addr::new(o[0], o[1], o[2], 255));
    }
    out
}

fn header(body: &str, key: &str) -> Option<String> {
    body.lines()
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case(key))
        .map(|(_, v)| v.trim().to_string())
}

fn parse_server(body: &str, from: IpAddr) -> Option<Server> {
    // The player reply uses the same shape, and this is called on a socket
    // that only asked servers. Check anyway: on a LAN with several Plex
    // things on it, a stray player reply read as a server would point the
    // library at a phone.
    if header(body, "Content-Type")? != "plex/media-server" {
        return None;
    }
    Some(Server {
        name: header(body, "Name").unwrap_or_default(),
        address: from,
        port: header(body, "Port")?.parse().ok()?,
        machine_identifier: header(body, "Resource-Identifier").unwrap_or_default(),
        version: header(body, "Version").unwrap_or_default(),
    })
}

#[cfg(test)]
mod gdm_tests {
    use super::*;

    fn player() -> Player {
        Player {
            name: "Kitchen".into(),
            resource_identifier: "abc-123".into(),
        }
    }

    // The field set is the contract with PMS, and it came from a capture that
    // cannot be taken again on demand. Pin it here so a later edit has to be
    // deliberate.
    #[test]
    fn the_reply_carries_the_fields_a_real_player_sends() {
        let r = player_reply(&player());
        assert!(r.starts_with("HTTP/1.0 200 OK\r\n"));
        for want in [
            "Content-Type: plex/media-player",
            "Port: 32500",
            "Protocol: plex",
            "Resource-Identifier: abc-123",
            "Name: Kitchen",
            "Product: RustAmp",
            "Protocol-Version: 1",
            "Protocol-Capabilities: timeline,playback,playqueues,playqueues-creation",
            "Device-Class: pc",
        ] {
            assert!(r.contains(want), "missing {want:?} in:\n{r}");
        }
        // A single CRLF, no blank line: see player_reply.
        assert!(r.ends_with("Device-Class: pc\r\n"));
        assert!(!r.ends_with("\r\n\r\n"));
    }

    // Plexamp sends neither, though the server reply has both.
    #[test]
    fn the_reply_omits_what_a_real_player_omits() {
        let r = player_reply(&player());
        assert!(!r.contains("Updated-At"));
        assert!(!r.contains("Host:"));
    }

    #[test]
    fn a_name_cannot_write_its_own_headers() {
        let p = Player {
            name: "Den\r\nUpdated-At: 1".into(),
            resource_identifier: "x".into(),
        };
        let r = player_reply(&p);
        // The text survives, and should. What must not survive is it sitting
        // on a line of its own, where a parser reads it as a header we never
        // sent.
        assert!(!r.lines().any(|l| l.starts_with("Updated-At")));
        assert_eq!(r.lines().filter(|l| l.starts_with("Name:")).count(), 1);
        assert!(r.contains("Name: Den  Updated-At: 1"));
    }

    #[test]
    fn only_a_search_is_answered() {
        assert!(is_probe(b"M-SEARCH * HTTP/1.0\r\n\r\n"));
        assert!(!is_probe(b"NOTIFY * HTTP/1.1\r\n\r\n"));
        assert!(!is_probe(b""));
    }

    // Byte-for-byte what PMS 1.43.6 answered on udp/32410.
    #[test]
    fn a_real_server_reply_parses() {
        let body = "HTTP/1.0 200 OK\r\n\
                    Content-Type: plex/media-server\r\n\
                    Host: 16a522c5bb3a4b57aa6a296c1e4be7da.plex.direct\r\n\
                    Name: Unraid\r\n\
                    Port: 32400\r\n\
                    Resource-Identifier: b5d40b19113af1f5efe41688194a26a62c89304e\r\n\
                    Updated-At: 1797280638\r\n\
                    Version: 1.43.6.11212-fa660d0cd\r\n\r\n";
        let from: IpAddr = "192.168.0.2".parse().unwrap();
        let s = parse_server(body, from).expect("should parse");
        assert_eq!(s.name, "Unraid");
        assert_eq!(s.port, 32400);
        assert_eq!(s.url(), "http://192.168.0.2:32400");
        assert_eq!(s.machine_identifier, "b5d40b19113af1f5efe41688194a26a62c89304e");
        assert_eq!(s.version, "1.43.6.11212-fa660d0cd");
    }

    // A player answering on a server port would otherwise point the library
    // at a phone.
    #[test]
    fn a_player_reply_is_not_mistaken_for_a_server() {
        let from: IpAddr = "192.168.0.187".parse().unwrap();
        assert!(parse_server(&player_reply(&player()), from).is_none());
    }

    #[test]
    fn a_reply_without_a_port_is_not_a_server() {
        let body = "HTTP/1.0 200 OK\r\nContent-Type: plex/media-server\r\nName: Nope\r\n\r\n";
        assert!(parse_server(body, "10.0.0.1".parse().unwrap()).is_none());
    }
}
