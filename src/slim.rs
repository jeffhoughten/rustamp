// SlimProto, so Music Assistant can drive this player.
//
// Music Assistant has no Plex player provider — Plex there is a music source
// only — so being a Plex player buys nothing with it. What it does run is a
// Lyrion (Logitech Media Server) of its own, and it auto-detects players that
// connect to it. That is this.
//
// The protocol is a control channel, not a transport: the server sends a
// `strm` command carrying a literal HTTP request, and the player fetches that
// URL itself and plays the body, reporting buffer fullness and elapsed time
// back in `STAT`. So the audio path is internet radio with someone else
// steering, and it reuses the same pieces.
//
// The wire details here were taken from Music Assistant's own aioslimproto —
// read for facts, never copied, the same rule this repo applies to
// reference/*.js. Lyrion's published reference was the starting point and
// warns of itself: "this documentation is not in sync with actual byte length
// in multiple places". Where the two disagree, what Music Assistant actually
// does wins, because Music Assistant is who we are talking to.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

pub const SLIM_PORT: u16 = 3483;

// What we tell the server we are.
//
// 12 is "squeezeplay", which is what squeezelite reports and the only id
// Music Assistant's own notes suggest for a software player. The id is not
// cosmetic: Music Assistant picks a volume curve and a sync deadband from it,
// and an id it does not know falls back to "unknown device".
const DEVICE_ID: u8 = 12;
const REVISION: u8 = 0;

// Comma-separated, and the server parses it as a query string with commas for
// ampersands, so bare words are flags and `k=v` pairs are settings. Codecs are
// matched as substrings against the server's own list and are in order of
// preference.
//
// `CanHTTPS` is deliberately absent. Advertising it makes Music Assistant hand
// over https URLs as-is; leaving it off makes it rewrite them to http, which
// is what we want on a LAN — its stream server's certificate is not one we
// have any way to trust.
const CAPABILITIES: &str = "Model=rustamp,ModelName=RustAmp,MaxSampleRate=48000,flc,mp3,aac,alc,ogg";

// ---------- Framing ----------
//
// The two directions do NOT agree, and this is the easiest thing in the whole
// protocol to get wrong, because both halves look like "length and opcode":
//
//   player -> server:  opcode(4) length(4, big-endian, PAYLOAD only)  payload
//   server -> player:  length(2, big-endian, OPCODE + PAYLOAD)  opcode(4)  payload
//
// Get the server-to-player length wrong by four and every frame after the
// first is read at the wrong offset, which presents as the server sending
// garbage rather than as a framing bug.

pub fn frame_to_server(opcode: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(opcode);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Splits one server frame off the front of `buf`, returning its opcode and
/// payload and how many bytes to consume. `None` means "not a whole frame
/// yet"; read more and ask again.
pub fn frame_from_server(buf: &[u8]) -> Option<([u8; 4], Vec<u8>, usize)> {
    if buf.len() < 2 {
        return None;
    }
    let len = u16::from_be_bytes([buf[0], buf[1]]) as usize;
    // The length counts the opcode, so anything under 4 is not a frame.
    if len < 4 {
        return None;
    }
    if buf.len() < 2 + len {
        return None;
    }
    let opcode = [buf[2], buf[3], buf[4], buf[5]];
    let payload = buf[6..2 + len].to_vec();
    Some((opcode, payload, 2 + len))
}

// ---------- HELO ----------

/// The 36-byte header, then the capability string. The server reads the
/// capabilities from offset 36 and never looks at bytes 8..36, but they still
/// have to be there or the text starts in the wrong place.
pub fn encode_helo(mac: [u8; 6]) -> Vec<u8> {
    let mut p = Vec::with_capacity(36 + CAPABILITIES.len());
    p.push(DEVICE_ID);
    p.push(REVISION);
    p.extend_from_slice(&mac); //  2..8
    p.extend_from_slice(&[0u8; 16]); //  8..24  uuid
    p.extend_from_slice(&[0u8; 2]); // 24..26  wlan channel list
    p.extend_from_slice(&[0u8; 8]); // 26..34  bytes received
    p.extend_from_slice(b"en"); // 34..36  language
    debug_assert_eq!(p.len(), 36);
    p.extend_from_slice(CAPABILITIES.as_bytes());
    p
}

/// A stable MAC for this install, derived from the Plex client identifier.
///
/// Music Assistant uses the MAC as the player's identity, so it has to
/// survive restarts or every start would add another player to its list.
/// The locally-administered bit is set and the multicast bit cleared, which
/// is what that address range is for.
pub fn mac_from_identifier(id: &str) -> [u8; 6] {
    // FNV-1a, twice over with different offsets. Not a hash anyone relies on
    // for anything; it only has to be deterministic and spread out.
    let mut mac = [0u8; 6];
    for (round, slot) in [(0u64, 0usize), (1, 3)] {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ round;
        for b in id.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x1000_0000_01b3);
        }
        let bytes = h.to_be_bytes();
        mac[slot..slot + 3].copy_from_slice(&bytes[0..3]);
    }
    mac[0] = (mac[0] | 0b0000_0010) & 0b1111_1110;
    mac
}

pub fn mac_string(mac: [u8; 6]) -> String {
    mac.iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

// ---------- STAT ----------

/// Everything the player has to tell the server about itself, updated from
/// the player thread and read whenever a STAT goes out.
#[derive(Default)]
pub struct SlimStat {
    pub buffer_size: AtomicU32,
    pub buffer_fullness: AtomicU32,
    pub bytes_received: AtomicU64,
    pub output_size: AtomicU32,
    pub output_fullness: AtomicU32,
    pub elapsed_ms: AtomicU64,
    pub playing: AtomicBool,
    /// What the server says this stream carries, from the `icy-name` header
    /// of its HTTP response.
    ///
    /// This is the only channel Music Assistant has for a track name that is
    /// text. SlimProto itself sends the name as *pixels* for a Squeezebox's
    /// display, and MA's in-band ICY titles are off by default, confined to
    /// continuous playback and, per item, to radio. The header is none of
    /// those things: it is set on every response, and MA overrides it to the
    /// queue item's name, so a track-by-track player gets a fresh one per
    /// track. Measured against MA 2.10.16: `CHVRCHES - Violent Delights`.
    ///
    /// Written by the downloader, read by the player thread, which is the
    /// only writer of `PlayerStatus::slim`. The head is parsed before any
    /// audio is pushed, so by the time playback has prebuffered this is
    /// already set -- no coordination needed beyond the lock.
    pub title: std::sync::Mutex<Option<String>>,
}

/// 4-byte event code then 47 bytes, which is exactly what the server unpacks.
/// Lyrion's reference describes a 53-byte body with a trailing error code;
/// Music Assistant slices the first 47 and never reads the rest, so the rest
/// is not sent.
pub fn encode_stat(
    event: &[u8; 4],
    st: &SlimStat,
    jiffies_ms: u32,
    server_timestamp: u32,
) -> Vec<u8> {
    let mut p = Vec::with_capacity(51);
    p.extend_from_slice(event);
    p.push(0); // CRLF count while parsing headers
    p.push(b'm'); // MAS initialized
    p.push(0); // MAS mode
    p.extend_from_slice(&st.buffer_size.load(Ordering::Relaxed).to_be_bytes());
    p.extend_from_slice(&st.buffer_fullness.load(Ordering::Relaxed).to_be_bytes());
    let rx = st.bytes_received.load(Ordering::Relaxed);
    p.extend_from_slice(&((rx >> 32) as u32).to_be_bytes());
    p.extend_from_slice(&(rx as u32).to_be_bytes());
    // Wired. The server does not read this; 0xffff is what a wired player
    // sends and costs nothing to match.
    p.extend_from_slice(&0xffffu16.to_be_bytes());
    p.extend_from_slice(&jiffies_ms.to_be_bytes());
    p.extend_from_slice(&st.output_size.load(Ordering::Relaxed).to_be_bytes());
    p.extend_from_slice(&st.output_fullness.load(Ordering::Relaxed).to_be_bytes());
    let elapsed = st.elapsed_ms.load(Ordering::Relaxed);
    p.extend_from_slice(&((elapsed / 1000) as u32).to_be_bytes());
    p.extend_from_slice(&0u16.to_be_bytes()); // voltage
    p.extend_from_slice(&(elapsed as u32).to_be_bytes());
    p.extend_from_slice(&server_timestamp.to_be_bytes());
    debug_assert_eq!(p.len(), 51);
    p
}

/// The player's name, in answer to the server asking for it.
///
/// There is nowhere to put a name in `HELO`, so a server that wants one
/// asks: `setd` with a single zero byte means "what are you called?". Answer
/// it and the player is listed by its own name; ignore it and the server
/// falls back to the `ModelName` capability, which is the same string for
/// every copy of this program — so a household with two of them gets two
/// identically named players and no way to tell which is which.
///
/// NUL-terminated, as a real player sends it: the server splits on the first
/// NUL and would otherwise keep whatever followed in the frame.
pub fn encode_setd_name(name: &str) -> Vec<u8> {
    let mut p = Vec::with_capacity(name.len() + 2);
    p.push(0);
    p.extend_from_slice(name.as_bytes());
    p.push(0);
    p
}

/// Which setting the server is asking about, if this `setd` is a question.
pub fn setd_id(payload: &[u8]) -> Option<u8> {
    payload.first().copied()
}

// ---------- strm ----------

#[derive(Debug, Clone, PartialEq)]
pub struct Strm {
    pub command: u8,
    pub autostart: u8,
    pub format: u8,
    /// Milliseconds for `p` and `a`, an echoed timestamp for `u` and `t`.
    pub replay_gain: u32,
    pub server_port: u16,
    pub server_ip: u32,
    /// Sent to the stream server exactly as received.
    pub http: Vec<u8>,
}

impl Strm {
    /// Where to fetch from. A zero `server_ip` means the machine we are
    /// already connected to, which is the case Music Assistant does not use —
    /// it resolves the media host itself and sends the address — but Lyrion
    /// does.
    pub fn stream_addr(&self, control: std::net::Ipv4Addr) -> (std::net::Ipv4Addr, u16) {
        let ip = if self.server_ip == 0 {
            control
        } else {
            std::net::Ipv4Addr::from(self.server_ip)
        };
        (ip, self.server_port)
    }
}

pub fn parse_strm(payload: &[u8]) -> Option<Strm> {
    // 24 bytes of header, then the HTTP request. A short one is not a strm.
    if payload.len() < 24 {
        return None;
    }
    Some(Strm {
        command: payload[0],
        autostart: payload[1],
        // Offsets 2..7 are the codec block: format, then sample size, rate,
        // channels and endianness, which only matter for raw PCM. `pcm` is
        // deliberately not advertised, so only the format byte is read.
        format: payload[2],
        replay_gain: u32::from_be_bytes([payload[14], payload[15], payload[16], payload[17]]),
        server_port: u16::from_be_bytes([payload[18], payload[19]]),
        server_ip: u32::from_be_bytes([payload[20], payload[21], payload[22], payload[23]]),
        http: payload[24..].to_vec(),
    })
}

/// Gain, as 16.16 fixed point in the two "new style" fields. Mapped onto the
/// player's own 0-100 volume so the web UI slider and Music Assistant's agree
/// rather than multiplying together.
pub fn parse_audg(payload: &[u8]) -> Option<u8> {
    // old_left(4) old_right(4) dvc(1) preamp(1) new_left(4) new_right(4)
    if payload.len() < 18 {
        return None;
    }
    let left = u32::from_be_bytes([payload[10], payload[11], payload[12], payload[13]]);
    let right = u32::from_be_bytes([payload[14], payload[15], payload[16], payload[17]]);
    // 65536 is unity. The two channels are set together by every server we
    // care about, so the louder one stands for both.
    let gain = left.max(right) as f64 / 65536.0;
    Some((gain * 100.0).round().clamp(0.0, 100.0) as u8)
}

// ---------- Discovery ----------
//
// The published reference does not document this at all. Both shapes below
// are what Music Assistant answers; the TLV one is what gets used, because
// the legacy reply carries only an address truncated to 16 characters.

/// `e` then a run of 4-byte tags, each with a one-byte length. Asking with
/// zero-length values is how a client says "tell me these".
pub fn discovery_request() -> Vec<u8> {
    let mut p = vec![b'e'];
    for tag in [b"NAME", b"IPAD", b"JSON", b"VERS", b"UUID"] {
        p.extend_from_slice(tag);
        p.push(0);
    }
    p
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SlimServer {
    pub name: String,
    pub address: String,
    pub version: String,
    pub uuid: String,
}

/// `E` then the same tag/length/value run, with only the tags it could answer.
pub fn parse_discovery(reply: &[u8]) -> Option<SlimServer> {
    if reply.first() != Some(&b'E') {
        return None;
    }
    let mut out = SlimServer::default();
    let mut i = 1;
    while i + 5 <= reply.len() {
        let tag = &reply[i..i + 4];
        let len = reply[i + 4] as usize;
        i += 5;
        if i + len > reply.len() {
            return None;
        }
        let value = String::from_utf8_lossy(&reply[i..i + len]).to_string();
        i += len;
        match tag {
            b"NAME" => out.name = value,
            b"IPAD" => out.address = value,
            b"VERS" => out.version = value,
            b"UUID" => out.uuid = value,
            _ => {}
        }
    }
    Some(out)
}

/// Shared with the player thread: the stats it writes, and a line back for
/// the events only it can know about.
pub struct Link {
    pub stat: Arc<SlimStat>,
    pub events: tokio::sync::mpsc::UnboundedSender<[u8; 4]>,
}

impl Link {
    /// Called from the player thread. Unbounded, so it never blocks the audio
    /// loop — the rule that the player thread does no I/O covers waiting on a
    /// socket just as much as reading one.
    pub fn event(&self, code: &[u8; 4]) {
        let _ = self.events.send(*code);
    }
}

// ---------- Runtime ----------

use crate::{PlayerCmd, RadioStream, SlimCmd};
use std::net::Ipv4Addr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// How often a heartbeat STAT goes out when nothing else is happening. The
/// server uses it as a liveness check and to track the player's clock.
const HEARTBEAT: Duration = Duration::from_secs(1);
/// How long to wait before looking for the server again after a failure. Long
/// enough not to hammer a server that is down, short enough that enabling the
/// provider in Music Assistant is noticed without restarting this.
const RECONNECT: Duration = Duration::from_secs(10);
/// How far the wait grows while nothing answers. Enabling the provider in
/// Music Assistant should be noticed without a restart, but a LAN where
/// nobody runs one should not carry a broadcast every ten seconds forever.
const RECONNECT_MAX: Duration = Duration::from_secs(60);
/// Stop reading the stream while this much is already waiting to be decoded.
/// `RadioStream::track` does not drop anything, so this is what bounds it.
const HIGH_WATER: usize = 1024 * 1024;

/// Where the SlimProto link stands, reported in `/api/status`.
///
/// Distinct from `PlayerStatus::slim`, which is set only while a track from
/// the server is actually playing. This answers the prior question — is
/// there a server, and are we talking to it — which otherwise can only be
/// read off stderr. A Buildroot box with no journal and no shell keeps no
/// stderr to read, so on the hardware this project targets that is no
/// answer at all.
#[derive(Clone, Default, serde::Serialize)]
pub struct LinkState {
    pub enabled: bool,
    pub connected: bool,
    /// What the server calls itself, once discovery has heard from one.
    pub server: Option<String>,
    pub address: Option<String>,
    /// Why not, when that is known. Kept after a drop rather than cleared,
    /// so the reason for a reconnect loop survives long enough to be read.
    pub error: Option<String>,
}

/// Rare by nature — a connect or a drop — so bumping `generation` here does
/// not fall foul of decision 22. It is seconds to minutes apart, not the
/// twenty times a second that kept the meter out of the status.
fn set_link(status: &crate::SharedStatus, f: impl FnOnce(&mut LinkState)) {
    let mut s = status.lock().unwrap();
    f(&mut s.slim_link);
    s.generation += 1;
}

pub struct Settings {
    pub enabled: bool,
    /// What to call this player on the server. Sent in answer to `setd`,
    /// not in `HELO` — see `encode_setd_name`.
    pub name: String,
    /// `host` or `host:port`. Set to skip discovery, which is what to do when
    /// the server is on another subnet and broadcast will not reach it.
    pub server: Option<String>,
    pub mac: [u8; 6],
}

pub fn spawn(
    settings: Settings,
    player_tx: std::sync::mpsc::Sender<PlayerCmd>,
    status: crate::SharedStatus,
) {
    set_link(&status, |l| l.enabled = settings.enabled);
    if !settings.enabled {
        return;
    }
    tokio::spawn(async move {
        let mut wait = RECONNECT;
        loop {
            match locate(&settings, &status).await {
                Some(addr) => {
                    wait = RECONNECT;
                    let outcome = serve(addr, &settings, &player_tx, &status).await;
                    let reason = match outcome {
                        Err(e) => {
                            eprintln!("slimproto: disconnected from {addr}: {e:#}");
                            Some(format!("{e:#}"))
                        }
                        Ok(()) => Some("the connection ended".to_string()),
                    };
                    set_link(&status, |l| {
                        l.connected = false;
                        l.error = reason;
                    });
                    // Only now, so a reconnect does not stop audio that is
                    // still playing fine.
                    let _ = player_tx.send(PlayerCmd::Slim(SlimCmd::Stop));
                }
                None => {
                    // Said once and then not again: the usual reason is that
                    // nobody on this network runs one, and the usual other
                    // reason is that Music Assistant has the Squeezelite
                    // provider switched off, which looks identical from here.
                    if wait == RECONNECT {
                        println!(
                            "slimproto: no Music Assistant or Lyrion server answered; \
                             looking again, less and less often"
                        );
                    }
                    set_link(&status, |l| {
                        l.connected = false;
                        l.error = Some("no server answered discovery".to_string());
                    });
                    wait = (wait * 2).min(RECONNECT_MAX);
                }
            }
            tokio::time::sleep(wait).await;
        }
    });
}

async fn locate(
    settings: &Settings,
    status: &crate::SharedStatus,
) -> Option<std::net::SocketAddr> {
    if let Some(manual) = &settings.server {
        let with_port = if manual.contains(':') {
            manual.clone()
        } else {
            format!("{manual}:{SLIM_PORT}")
        };
        let found = tokio::net::lookup_host(&with_port).await.ok()?.next();
        set_link(status, |l| {
            l.server = Some("(configured)".to_string());
            if found.is_none() {
                l.error = Some(format!("{with_port} does not resolve"));
            }
        });
        return found;
    }
    let found = discover(Duration::from_secs(2)).await?;
    let addr = format!("{}:{}", found.address, SLIM_PORT);
    let parsed = tokio::net::lookup_host(&addr).await.ok()?.next()?;
    println!("slimproto: found \"{}\" at {}", found.name, found.address);
    set_link(status, |l| l.server = Some(found.name.clone()));
    Some(parsed)
}

async fn discover(wait: Duration) -> Option<SlimServer> {
    let sock = tokio::net::UdpSocket::bind(("0.0.0.0", 0u16)).await.ok()?;
    sock.set_broadcast(true).ok()?;
    let req = discovery_request();
    // Same two targets, and the same reason, as the GDM prober: see gdm.rs.
    let mut targets = vec![Ipv4Addr::BROADCAST];
    if let Some(std::net::IpAddr::V4(ip)) = crate::local_ip() {
        let o = ip.octets();
        targets.push(Ipv4Addr::new(o[0], o[1], o[2], 255));
    }
    for t in targets {
        let _ = sock.send_to(&req, (t, SLIM_PORT)).await;
    }

    let mut buf = [0u8; 2048];
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return None;
        }
        let Ok(Ok((n, from))) = tokio::time::timeout(left, sock.recv_from(&mut buf)).await else {
            return None;
        };
        if let Some(mut srv) = parse_discovery(&buf[..n]) {
            // Trust where it came from over what it says, in case it reports
            // a container-internal address.
            if srv.address.is_empty() {
                srv.address = from.ip().to_string();
            }
            return Some(srv);
        }
    }
}

async fn serve(
    addr: std::net::SocketAddr,
    settings: &Settings,
    player_tx: &std::sync::mpsc::Sender<PlayerCmd>,
    status: &crate::SharedStatus,
) -> anyhow::Result<()> {
    let sock = tokio::net::TcpStream::connect(addr).await?;
    sock.set_nodelay(true).ok();
    let control_ip = match addr.ip() {
        std::net::IpAddr::V4(v4) => v4,
        std::net::IpAddr::V6(_) => Ipv4Addr::UNSPECIFIED,
    };
    let (mut rd, mut wr) = sock.into_split();

    // Everything that writes to the server goes through here: the read loop,
    // the heartbeat, the player thread's events and the stream fetcher all
    // produce frames, and a socket has one writer.
    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            if wr.write_all(&frame).await.is_err() {
                return;
            }
        }
    });

    let stat = std::sync::Arc::new(SlimStat::default());
    stat.buffer_size.store(HIGH_WATER as u32, Ordering::Relaxed);
    let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<[u8; 4]>();
    let link = std::sync::Arc::new(Link {
        stat: stat.clone(),
        events: ev_tx,
    });
    let began = std::time::Instant::now();
    let jiffies = move || began.elapsed().as_millis() as u32;

    out_tx.send(frame_to_server(b"HELO", &encode_helo(settings.mac)))?;
    println!(
        "slimproto: connected to {addr} as {}",
        mac_string(settings.mac)
    );
    set_link(status, |l| {
        l.connected = true;
        l.address = Some(addr.to_string());
        l.error = None;
    });

    // The player thread's own events: the ones only it can know.
    {
        let (out, st) = (out_tx.clone(), stat.clone());
        tokio::spawn(async move {
            while let Some(code) = ev_rx.recv().await {
                if out
                    .send(frame_to_server(b"STAT", &encode_stat(&code, &st, jiffies(), 0)))
                    .is_err()
                {
                    return;
                }
            }
        });
    }
    {
        let (out, st) = (out_tx.clone(), stat.clone());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(HEARTBEAT).await;
                if out
                    .send(frame_to_server(b"STAT", &encode_stat(b"STMt", &st, jiffies(), 0)))
                    .is_err()
                {
                    return;
                }
            }
        });
    }

    // The writer task ends on its own when `out_tx` and its clones drop,
    // which is when this function returns.
    let conn = Conn {
        settings,
        control_ip,
        stat: &stat,
        link: &link,
        out_tx: &out_tx,
        player_tx,
    };
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut playing: Option<std::sync::Arc<RadioStream>> = None;
    // Named once each, not once per frame. The convention for an
    // unimplemented companion command applies here too: a feature we do not
    // have should not look like one that works. Per-frame would be
    // per-request logging, which this project removed on purpose.
    let mut unknown: std::collections::HashSet<[u8; 4]> = Default::default();
    loop {
        let n = rd.read(&mut chunk).await?;
        if n == 0 {
            anyhow::bail!("server closed the connection");
        }
        buf.extend_from_slice(&chunk[..n]);
        while let Some((opcode, payload, used)) = frame_from_server(&buf) {
            buf.drain(..used);
            handle(
                &conn,
                &opcode,
                &payload,
                &mut playing,
                jiffies(),
                &mut unknown,
            );
        }
    }
}

/// What every frame on one connection needs: the things that do not change
/// for its lifetime. Grouped rather than passed one by one, because the
/// argument list had already outgrown what anyone can read at a call site.
struct Conn<'a> {
    settings: &'a Settings,
    control_ip: Ipv4Addr,
    stat: &'a std::sync::Arc<SlimStat>,
    link: &'a std::sync::Arc<Link>,
    out_tx: &'a tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    player_tx: &'a std::sync::mpsc::Sender<PlayerCmd>,
}

fn handle(
    c: &Conn,
    opcode: &[u8; 4],
    payload: &[u8],
    playing: &mut Option<std::sync::Arc<RadioStream>>,
    jiffies: u32,
    unknown: &mut std::collections::HashSet<[u8; 4]>,
) {
    let (control_ip, stat, link) = (c.control_ip, c.stat, c.link);
    let (out_tx, player_tx) = (c.out_tx, c.player_tx);
    let stop_fetch = |playing: &mut Option<std::sync::Arc<RadioStream>>| {
        if let Some(s) = playing.take() {
            s.cancel.store(true, Ordering::SeqCst);
        }
    };
    match opcode {
        b"strm" => {
            let Some(s) = parse_strm(payload) else {
                eprintln!("slimproto: a strm arrived too short to read ({} bytes)", payload.len());
                return;
            };
            match s.command {
                b's' => {
                    stop_fetch(playing);
                    let stream = std::sync::Arc::new(RadioStream::track());
                    *playing = Some(stream.clone());
                    stat.bytes_received.store(0, Ordering::Relaxed);
                    stat.elapsed_ms.store(0, Ordering::Relaxed);
                    // Documented as guaranteed to be the first answer to a
                    // start, and the server gates the stream's own response
                    // on having seen it.
                    let _ = out_tx.send(frame_to_server(
                        b"STAT",
                        &encode_stat(b"STMc", stat, jiffies, 0),
                    ));
                    let (ip, port) = s.stream_addr(control_ip);
                    tokio::spawn(fetch_stream(
                        (ip, port),
                        s.http.clone(),
                        stream.clone(),
                        out_tx.clone(),
                        stat.clone(),
                    ));
                    let _ = player_tx.send(PlayerCmd::Slim(SlimCmd::Play {
                        stream,
                        link: link.clone(),
                    }));
                }
                b'q' | b'f' => {
                    stop_fetch(playing);
                    let _ = player_tx.send(PlayerCmd::Slim(SlimCmd::Stop));
                    let _ = out_tx.send(frame_to_server(
                        b"STAT",
                        &encode_stat(b"STMf", stat, jiffies, 0),
                    ));
                }
                // The acknowledgement goes out here rather than from the
                // player thread. It means "received", not "the last sample
                // has left the device" -- the difference is the device
                // buffer, a quarter of a second, and the server uses these
                // only to follow its own state.
                b'p' => {
                    let _ = player_tx.send(PlayerCmd::Slim(SlimCmd::Pause));
                    let _ = out_tx.send(frame_to_server(
                        b"STAT",
                        &encode_stat(b"STMp", stat, jiffies, 0),
                    ));
                }
                b'u' => {
                    let _ = player_tx.send(PlayerCmd::Slim(SlimCmd::Resume));
                    let _ = out_tx.send(frame_to_server(
                        b"STAT",
                        &encode_stat(b"STMr", stat, jiffies, 0),
                    ));
                }
                b't' => {
                    let _ = out_tx.send(frame_to_server(
                        b"STAT",
                        &encode_stat(b"STMt", stat, jiffies, s.replay_gain),
                    ));
                }
                other => {
                    // Acknowledged by saying nothing, but said out loud:
                    // a command silently dropped looks like one that worked.
                    eprintln!(
                        "slimproto: ignoring strm '{}', which this client does not implement",
                        other as char
                    );
                }
            }
        }
        b"audg" => {
            if let Some(v) = parse_audg(payload) {
                // Not `SetVolume`. The server sends this on connect, before
                // it has played anything, and it is its level for its own
                // playback -- not an instruction to turn the whole player
                // down while something else is using it.
                let _ = player_tx.send(PlayerCmd::Slim(SlimCmd::Volume(v)));
            }
        }
        b"setd" => match setd_id(payload) {
            // "What are you called?" -- the only way a name reaches the
            // server, since HELO has nowhere to put one.
            Some(0) if payload.len() == 1 => {
                let _ = out_tx.send(frame_to_server(
                    b"SETD",
                    &encode_setd_name(&c.settings.name),
                ));
            }
            // A name being *set* on us, or the display geometry of a screen
            // this player does not have.
            _ => {}
        },
        // Known and deliberately ignored: output enable, the server version
        // string, and the display and visualiser feeds.
        b"aude" | b"vers" | b"grfe" | b"grfb" | b"visu" | b"ledc" => {}
        b"serv" => {
            eprintln!("slimproto: the server asked us to move to another one; not implemented");
        }
        _ => {
            if unknown.insert(*opcode) {
                eprintln!(
                    "slimproto: ignoring '{}' ({} bytes), which this client does not implement",
                    String::from_utf8_lossy(opcode),
                    payload.len()
                );
            }
        }
    }
}

/// Connects to wherever the server said the audio is, sends the request it
/// handed us verbatim, and feeds the body into the buffer the player reads.
async fn fetch_stream(
    (ip, port): (Ipv4Addr, u16),
    request: Vec<u8>,
    stream: std::sync::Arc<RadioStream>,
    out_tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    stat: std::sync::Arc<SlimStat>,
) {
    let finish = |stream: &RadioStream| stream.finish();
    let sock = match tokio::net::TcpStream::connect((ip, port)).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("slimproto: cannot reach the stream at {ip}:{port}: {e:#}");
            finish(&stream);
            return;
        }
    };
    let mut sock = sock;
    if let Err(e) = sock.write_all(&request).await {
        eprintln!("slimproto: the stream request to {ip}:{port} failed: {e:#}");
        finish(&stream);
        return;
    }

    // The response head has to come off before the body, and the server wants
    // to see it: it reads the content type from here to decide what it just
    // sent us.
    let mut head = Vec::new();
    let mut chunk = [0u8; 8192];
    let body_at = loop {
        match sock.read(&mut chunk).await {
            Ok(0) => break None,
            Ok(n) => {
                head.extend_from_slice(&chunk[..n]);
                if let Some(at) = find_blank_line(&head) {
                    break Some(at);
                }
                if head.len() > 64 * 1024 {
                    break None;
                }
            }
            Err(e) => {
                eprintln!("slimproto: reading from {ip}:{port} failed: {e:#}");
                finish(&stream);
                return;
            }
        }
    };
    let Some(body_at) = body_at else {
        eprintln!("slimproto: {ip}:{port} sent no usable HTTP response");
        finish(&stream);
        return;
    };
    // Before anything else is done with the head, since this is the one place
    // a Music Assistant track name exists as text. See SlimStat::title.
    *stat.title.lock().unwrap() = header_value(&head[..body_at], "icy-name");
    let _ = out_tx.send(frame_to_server(b"RESP", &head[..body_at]));
    let first = &head[body_at..];
    if !first.is_empty() {
        stream.push(first);
        stat.bytes_received.fetch_add(first.len() as u64, Ordering::Relaxed);
    }

    loop {
        if stream.cancel.load(Ordering::SeqCst) {
            break;
        }
        // Backpressure. `RadioStream::track` throws nothing away, so this is
        // the only thing keeping a whole album out of memory, and the server
        // is happy to be made to wait.
        while stream.buffered() >= HIGH_WATER {
            if stream.cancel.load(Ordering::SeqCst) {
                return;
            }
            stat.buffer_fullness
                .store(stream.buffered() as u32, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        match sock.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                stream.push(&chunk[..n]);
                stat.bytes_received.fetch_add(n as u64, Ordering::Relaxed);
                stat.buffer_fullness
                    .store(stream.buffered() as u32, Ordering::Relaxed);
            }
            Err(e) => {
                eprintln!("slimproto: the stream from {ip}:{port} broke: {e:#}");
                break;
            }
        }
    }
    finish(&stream);
}

/// The value of one header in an HTTP response head, by case-insensitive
/// name. Returns None for a header that is absent or has an empty value --
/// a blank name is worth no more to the page than no name at all.
pub fn header_value(head: &[u8], name: &str) -> Option<String> {
    let text = String::from_utf8_lossy(head);
    // Skip the status line: it is not a header, and "HTTP/1.0 200 OK" would
    // otherwise be read as a header called "HTTP/1.0 200 OK" with no colon.
    for line in text.lines().skip(1) {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case(name) {
            let v = v.trim();
            return if v.is_empty() { None } else { Some(v.to_string()) };
        }
    }
    None
}

fn find_blank_line(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

#[cfg(test)]
mod slim_tests {
    use super::*;

    #[test]
    fn the_two_directions_frame_differently() {
        // To the server: the length covers the payload only.
        let f = frame_to_server(b"HELO", &[1, 2, 3]);
        assert_eq!(&f[0..4], b"HELO");
        assert_eq!(u32::from_be_bytes([f[4], f[5], f[6], f[7]]), 3);
        assert_eq!(f.len(), 11);

        // From the server: it covers the opcode as well, so a 3-byte payload
        // is announced as 7.
        let wire = [0x00, 0x07, b's', b't', b'r', b'm', 1, 2, 3];
        let (op, payload, used) = frame_from_server(&wire).expect("whole frame");
        assert_eq!(&op, b"strm");
        assert_eq!(payload, vec![1, 2, 3]);
        assert_eq!(used, 9);
    }

    #[test]
    fn a_partial_frame_is_not_consumed() {
        let wire = [0x00, 0x07, b's', b't', b'r'];
        assert!(frame_from_server(&wire).is_none());
        assert!(frame_from_server(&[0x00]).is_none());
        assert!(frame_from_server(&[]).is_none());
    }

    // An opcode this client does not implement must cost exactly its own
    // length. Getting that wrong desyncs everything after it, and it presents
    // as the server talking nonsense rather than as a framing bug.
    #[test]
    fn an_unknown_opcode_is_skipped_by_its_length() {
        let mut wire = vec![0x00, 0x06, b'v', b'e', b'r', b's', b'7', b'.', b'9'];
        wire.truncate(8);
        let (op, payload, used) = frame_from_server(&wire).unwrap();
        assert_eq!(&op, b"vers");
        assert_eq!(payload, vec![b'7', b'.']);
        assert_eq!(used, 8);

        let mut stream = frame_to_server(b"XXXX", b"");
        stream.clear();
        stream.extend_from_slice(&[0x00, 0x05, b'a', b'u', b'd', b'e', 1]);
        stream.extend_from_slice(&[0x00, 0x06, b's', b'e', b't', b'd', 0, 0]);
        let (op1, _, used1) = frame_from_server(&stream).unwrap();
        assert_eq!(&op1, b"aude");
        let (op2, _, _) = frame_from_server(&stream[used1..]).unwrap();
        assert_eq!(&op2, b"setd");
    }

    // The server reads the capability text from offset 36 and nothing before
    // it, so the padding is load-bearing even though none of it is read.
    #[test]
    fn helo_puts_the_capabilities_at_offset_36() {
        let p = encode_helo([0xde, 0xad, 0xbe, 0xef, 0x00, 0x01]);
        assert_eq!(p[0], 12, "squeezeplay");
        assert_eq!(&p[2..8], &[0xde, 0xad, 0xbe, 0xef, 0x00, 0x01]);
        assert_eq!(&p[36..], CAPABILITIES.as_bytes());
        assert!(std::str::from_utf8(&p[36..]).unwrap().contains("ModelName=RustAmp"));
    }

    // Advertising it would stop the server downgrading its stream URLs, and
    // its certificate is not one we can check.
    #[test]
    fn helo_does_not_claim_https() {
        let p = encode_helo([0; 6]);
        assert!(!String::from_utf8_lossy(&p).contains("CanHTTPS"));
    }

    #[test]
    fn the_mac_is_stable_locally_administered_and_unicast() {
        let a = mac_from_identifier("3f2c1b0a-dead-4beef-8888-000000000001");
        let b = mac_from_identifier("3f2c1b0a-dead-4beef-8888-000000000001");
        let c = mac_from_identifier("3f2c1b0a-dead-4beef-8888-000000000002");
        assert_eq!(a, b, "the server identifies the player by this");
        assert_ne!(a, c);
        assert_eq!(a[0] & 0b10, 0b10, "locally administered");
        assert_eq!(a[0] & 0b1, 0, "not multicast");
        assert_eq!(mac_string([0x02, 0xab, 0x00, 0xff, 0x10, 0x09]), "02:ab:00:ff:10:09");
    }

    // 47 bytes after the event code is exactly what the server unpacks. One
    // byte either way and it either throws or reads every field shifted.
    #[test]
    fn stat_is_the_length_the_server_unpacks() {
        let st = SlimStat::default();
        let p = encode_stat(b"STMt", &st, 0, 0);
        assert_eq!(p.len(), 51);
        assert_eq!(&p[0..4], b"STMt");
    }

    #[test]
    fn stat_reports_elapsed_as_both_seconds_and_millis() {
        let st = SlimStat::default();
        st.elapsed_ms.store(95_432, Ordering::Relaxed);
        st.bytes_received.store((3u64 << 32) | 7, Ordering::Relaxed);
        let p = encode_stat(b"STMt", &st, 0x11223344, 0xaabbccdd);
        let at = |o: usize| u32::from_be_bytes([p[o], p[o + 1], p[o + 2], p[o + 3]]);
        assert_eq!(at(4 + 3 + 8), 3, "bytes received, high word");
        assert_eq!(at(4 + 3 + 12), 7, "bytes received, low word");
        assert_eq!(at(4 + 3 + 18), 0x11223344, "jiffies");
        assert_eq!(at(4 + 3 + 30), 95, "elapsed seconds");
        assert_eq!(at(4 + 3 + 36), 95_432, "elapsed milliseconds");
        assert_eq!(at(4 + 3 + 40), 0xaabbccdd, "echoed server timestamp");
    }

    // Built the way the server packs it: !cc5sBcBcBBBLHL, then the request.
    fn strm_bytes(command: u8, port: u16, ip: u32, http: &[u8]) -> Vec<u8> {
        let mut p = vec![command, b'0', b'f', b'?', b'?', b'?', b'?', 0, b'0', 0, 0, 0, 0, 0];
        p.extend_from_slice(&1234u32.to_be_bytes());
        p.extend_from_slice(&port.to_be_bytes());
        p.extend_from_slice(&ip.to_be_bytes());
        assert_eq!(p.len(), 24);
        p.extend_from_slice(http);
        p
    }

    #[test]
    fn strm_parses_its_header_and_keeps_the_request_whole() {
        let http = b"GET /flow.flac HTTP/1.0\r\nHost: 192.168.0.9:8097\r\n\r\n";
        let ip = u32::from(std::net::Ipv4Addr::new(192, 168, 0, 9));
        let s = parse_strm(&strm_bytes(b's', 8097, ip, http)).expect("a strm");
        assert_eq!(s.command, b's');
        assert_eq!(s.format, b'f');
        assert_eq!(s.replay_gain, 1234);
        assert_eq!(s.http, http.to_vec());
        assert_eq!(
            s.stream_addr(std::net::Ipv4Addr::new(10, 0, 0, 1)),
            (std::net::Ipv4Addr::new(192, 168, 0, 9), 8097)
        );
    }

    // Lyrion sends zero and means "the machine you are talking to".
    #[test]
    fn a_zero_address_means_the_control_connection() {
        let s = parse_strm(&strm_bytes(b's', 9000, 0, b"GET / HTTP/1.0\r\n\r\n")).unwrap();
        assert_eq!(
            s.stream_addr(std::net::Ipv4Addr::new(10, 0, 0, 1)),
            (std::net::Ipv4Addr::new(10, 0, 0, 1), 9000)
        );
    }

    #[test]
    fn a_short_strm_is_rejected_rather_than_read_past() {
        assert!(parse_strm(&[b's'; 23]).is_none());
        // A bare header with no request is still a valid command: `q` and `p`
        // carry none.
        assert!(parse_strm(&strm_bytes(b'q', 0, 0, b"")).is_some());
    }

    #[test]
    fn audg_maps_unity_gain_to_full_volume() {
        let mut p = vec![0u8; 10];
        p.extend_from_slice(&65536u32.to_be_bytes()); // new_left, unity
        p.extend_from_slice(&65536u32.to_be_bytes()); // new_right
        assert_eq!(parse_audg(&p), Some(100));

        let mut half = vec![0u8; 10];
        half.extend_from_slice(&32768u32.to_be_bytes());
        half.extend_from_slice(&32768u32.to_be_bytes());
        assert_eq!(parse_audg(&half), Some(50));

        assert_eq!(parse_audg(&[0u8; 17]), None);
    }

    // Over unity is legal on the wire and would wrap the volume byte.
    #[test]
    fn audg_over_unity_clamps() {
        let mut p = vec![0u8; 10];
        p.extend_from_slice(&(65536u32 * 3).to_be_bytes());
        p.extend_from_slice(&(65536u32 * 3).to_be_bytes());
        assert_eq!(parse_audg(&p), Some(100));
    }

    // Without this the server falls back to ModelName, which is the same
    // string in every copy of this program.
    #[test]
    fn the_name_answer_is_nul_terminated_under_id_zero() {
        let p = encode_setd_name("Kitchen Pi");
        assert_eq!(p[0], 0, "setting id 0 is the player name");
        assert_eq!(&p[1..p.len() - 1], b"Kitchen Pi");
        assert_eq!(*p.last().unwrap(), 0, "the server splits on the first NUL");
    }

    #[test]
    fn only_a_bare_setd_zero_is_a_question() {
        assert_eq!(setd_id(&[0]), Some(0));
        assert_eq!(setd_id(&[0xFE, 0, 0]), Some(0xFE), "display geometry, not a name");
        assert_eq!(setd_id(&[]), None);
    }

    #[test]
    fn discovery_asks_with_empty_values() {
        let r = discovery_request();
        assert_eq!(r[0], b'e');
        assert_eq!(&r[1..5], b"NAME");
        assert_eq!(r[5], 0, "zero length is how a tag is requested");
    }

    #[test]
    fn a_discovery_reply_parses() {
        let mut r = vec![b'E'];
        for (tag, value) in [
            (&b"NAME"[..], "Music Assistant"),
            (&b"IPAD"[..], "192.168.0.9"),
            (&b"VERS"[..], "7.999.999"),
            (&b"UUID"[..], "abc"),
        ] {
            r.extend_from_slice(tag);
            r.push(value.len() as u8);
            r.extend_from_slice(value.as_bytes());
        }
        let s = parse_discovery(&r).expect("a reply");
        assert_eq!(s.name, "Music Assistant");
        assert_eq!(s.address, "192.168.0.9");
        assert_eq!(s.version, "7.999.999");
    }

    #[test]
    fn a_truncated_discovery_reply_is_rejected() {
        // Says 40 bytes of name and supplies three.
        let r = [b'E', b'N', b'A', b'M', b'E', 40, b'a', b'b', b'c'];
        assert!(parse_discovery(&r).is_none());
        // The legacy 'D' reply is not this one.
        assert!(parse_discovery(b"D192.168.0.9").is_none());
    }
}

#[cfg(test)]
mod slim_runtime_tests {
    use super::*;

    #[test]
    fn the_body_starts_after_the_blank_line() {
        let r = b"HTTP/1.0 200 OK\r\nContent-Type: audio/flac\r\n\r\nfLaC...";
        let at = find_blank_line(r).expect("a head");
        assert_eq!(&r[at..], b"fLaC...");
        assert!(std::str::from_utf8(&r[..at]).unwrap().contains("audio/flac"));
    }

    #[test]
    fn a_head_that_has_not_finished_arriving_is_not_split() {
        assert!(find_blank_line(b"HTTP/1.0 200 OK\r\nContent-Type: audio/flac\r\n").is_none());
    }

    /// Captured from Music Assistant 2.10.16, which is where the only textual
    /// track name a SlimProto player ever sees comes from.
    const MA_HEAD: &[u8] = b"HTTP/1.0 200 OK\r\n\
        Server: Music Assistant\r\n\
        transferMode.dlna.org: Streaming\r\n\
        Cache-Control: no-cache\r\n\
        Accept-Ranges: none\r\n\
        Connection: close\r\n\
        icy-name: CHVRCHES - Violent Delights\r\n\
        Content-Type: audio/flac\r\n\r\n";

    #[test]
    fn the_track_name_is_read_from_the_real_response_head() {
        assert_eq!(
            header_value(MA_HEAD, "icy-name").as_deref(),
            Some("CHVRCHES - Violent Delights")
        );
    }

    #[test]
    fn a_header_name_matches_whatever_its_case() {
        // Nothing promises the case: MA sends it lowercase, a station or a
        // proxy in front of one may not.
        for name in ["icy-name", "Icy-Name", "ICY-NAME"] {
            assert!(header_value(MA_HEAD, name).is_some(), "{name}");
        }
        assert_eq!(
            header_value(b"HTTP/1.0 200 OK\r\nIcy-Name: Hello\r\n\r\n", "icy-name")
                .as_deref(),
            Some("Hello")
        );
    }

    #[test]
    fn an_absent_or_empty_header_is_none() {
        assert_eq!(header_value(MA_HEAD, "icy-url"), None);
        // Empty is not a name. Taken as one it would blank the title in the
        // page, which reads as the player having lost track of itself.
        assert_eq!(
            header_value(b"HTTP/1.0 200 OK\r\nicy-name:   \r\n\r\n", "icy-name"),
            None
        );
    }

    #[test]
    fn the_status_line_is_not_read_as_a_header() {
        // "HTTP/1.0 200 OK" has no colon, but a status line with a reason
        // phrase that does must not match either.
        assert_eq!(
            header_value(b"HTTP/1.0 200 Not: Found\r\nicy-name: Real\r\n\r\n", "http/1.0 200 not"),
            None
        );
    }

    #[test]
    fn a_value_containing_a_colon_survives_whole() {
        // Splitting on every colon rather than the first would cut this.
        assert_eq!(
            header_value(b"HTTP/1.0 200 OK\r\nicy-name: 10:15 Saturday Night\r\n\r\n", "icy-name")
                .as_deref(),
            Some("10:15 Saturday Night")
        );
    }
}
