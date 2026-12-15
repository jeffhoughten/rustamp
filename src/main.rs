mod audio;
mod gdm;
mod slim;

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use axum::{Json, Router};

use std::sync::OnceLock;

const PRODUCT_NAME: &str = "RustAmp";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const LISTEN_PORT: u16 = 32500;

// What we tell plex.tv this device can do. Same values Plexamp headless
// advertises; the phone app uses these to decide whether to show us as a
// playback target. "pubsub-player" is deliberately left out until the
// websocket command channel is implemented — advertising it now would make
// the phone try to relay commands we can't handle yet.
const PROVIDES: &str = "client,player";
const PROTOCOL_CAPABILITIES: &str = "timeline,playback,playqueues,playqueues-creation";
const PROTOCOL_VERSION: &str = "1";
const DEVICE_CLASS: &str = "pc";

// ---------- Persistent config ----------

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
struct Config {
    // Generated once per install and never changed — Plex identifies this
    // device by it. Regenerating it would make Plex see a "new" device.
    client_identifier: String,
    token: String,
    user_id: String,
    player_name: String,
    server_url: String,
}

fn config_path() -> anyhow::Result<PathBuf> {
    let mut dir = dirs_config_dir()?;
    dir.push("rustamp");
    std::fs::create_dir_all(&dir)?;
    dir.push("config.json");
    Ok(dir)
}

fn dirs_config_dir() -> anyhow::Result<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        return Ok(PathBuf::from(xdg));
    }
    if let Ok(home) = std::env::var("HOME") {
        return Ok(PathBuf::from(home).join(".config"));
    }
    if let Ok(userprofile) = std::env::var("USERPROFILE") {
        return Ok(PathBuf::from(userprofile).join(".config"));
    }
    anyhow::bail!("could not determine a config directory (no HOME/USERPROFILE set)")
}

// Whatever the file holds, usable token or not. A revoked token has to be
// re-claimed, and that must not throw away the rest: Plex identifies this
// device by client_identifier, so a fresh one shows up as a second player
// alongside a dead one.
fn partial_config() -> Option<Config> {
    let text = std::fs::read_to_string(config_path().ok()?).ok()?;
    serde_json::from_str(&text).ok()
}

fn load_config() -> Option<Config> {
    let path = config_path().ok()?;
    let text = std::fs::read_to_string(path).ok()?;
    let cfg: Config = serde_json::from_str(&text).ok()?;
    if cfg.client_identifier.is_empty() || cfg.token.is_empty() {
        return None;
    }
    Some(cfg)
}

fn save_config(cfg: &Config) -> anyhow::Result<()> {
    let path = config_path()?;
    std::fs::write(path, serde_json::to_string_pretty(cfg)?)?;
    Ok(())
}

// ---------- Persistent settings ----------

// A graphic equaliser in ISO octave bands. The centre frequencies are a
// constant rather than part of the settings, so a settings file is ten
// numbers and cannot ask for a filter the player does not implement.
const EQ_BANDS: [f32; 10] = [
    31.0, 62.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];

// Enough to correct a room or a bad master. Wider would mostly let someone
// build a curve that clips everything and sounds broken.
const EQ_MAX_DB: f32 = 12.0;

// Q for bands one octave apart: 2^(N/2)/(2^N - 1) with N = 1. Lower and
// neighbouring bands pull on each other, so moving one slider moves the
// curve either side of it; higher and the dips between bands ring.
const EQ_Q: f32 = std::f32::consts::SQRT_2;

// Keeps a value a settings file or an HTTP request supplied inside the range
// the filters are designed for. NaN is checked for because it propagates:
// one NaN sample entering a biquad stays in its history and every sample
// after it comes out NaN, which is silence that does not come back without
// a restart.
fn clamp_db(v: f32) -> f32 {
    if v.is_nan() {
        0.0
    } else {
        v.clamp(-EQ_MAX_DB, EQ_MAX_DB)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct EqSettings {
    #[serde(default)]
    enabled: bool,
    // Attenuates everything ahead of the bands, to make room for boosts
    // without clipping. Boosting bands and leaving this at 0 is what clips.
    #[serde(default)]
    preamp_db: f32,
    // dB per band, in EQ_BANDS order. All zero is flat.
    #[serde(default)]
    bands: Vec<f32>,
}

impl Default for EqSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            preamp_db: 0.0,
            bands: vec![0.0; EQ_BANDS.len()],
        }
    }
}

impl EqSettings {
    // A file from another build, or a request from anyone who can reach the
    // daemon, can carry any number of any value. Fixing the shape in one
    // place means the filter code can index the bands without checking.
    fn sanitized(mut self) -> Self {
        self.bands.resize(EQ_BANDS.len(), 0.0);
        for g in &mut self.bands {
            *g = clamp_db(*g);
        }
        self.preamp_db = clamp_db(self.preamp_db);
        self
    }

    fn is_flat(&self) -> bool {
        self.preamp_db == 0.0 && self.bands.iter().all(|g| *g == 0.0)
    }
}


// What the user has chosen, as opposed to what the claim flow established.
// Kept out of `Config` on purpose: that file holds credentials, is read
// before anything else runs, and is rewritten by re-claiming. Settings are
// written whenever the user changes something, which is a different risk -
// so a damaged settings file costs the user their choices and nothing more,
// and the player still starts.
//
// Every field defaults, so a file written by an older build loads here and a
// file written by this one still loads after a rollback.
#[derive(Serialize, Deserialize, Clone, Debug)]
struct Settings {
    // Whole station records, not just ids. radio-browser is a third party
    // that goes down, rate-limits and drops entries, and a favorites list
    // that cannot be drawn or played without it would not be worth much.
    // `radio_play_handler` already re-resolves a station by uuid and falls
    // back to the url it was handed, so a stored record keeps working when
    // the station moves and when radio-browser cannot be reached.
    #[serde(default)]
    radio_favorites: Vec<Station>,
    #[serde(default)]
    eq: EqSettings,
    // Whether to look for a Music Assistant (or Lyrion) server and offer
    // ourselves to it as a player. On, because the point of implementing it
    // was to be found without being configured, and the cost of nobody
    // running one is a broadcast that backs off to one a minute.
    #[serde(default = "on_by_default")]
    slim_enabled: bool,
    // `host` or `host:port`, which skips discovery. For a server a broadcast
    // cannot reach, which means one on another subnet.
    #[serde(default)]
    slim_server: Option<String>,
}

fn on_by_default() -> bool {
    true
}

// Hand-written rather than derived, because a derived `Default` would give
// `false` for a field whose serde default is `true` -- and then "no settings
// file" and "an empty settings file" would mean different things. The test
// below is what keeps the two in step as fields are added.
impl Default for Settings {
    fn default() -> Self {
        Self {
            radio_favorites: Vec::new(),
            eq: EqSettings::default(),
            slim_enabled: on_by_default(),
            slim_server: None,
        }
    }
}

// Not a limit anyone should reach by using the app; it is there because
// these handlers answer anyone who can reach the daemon, and an unbounded
// list on a Pi's SD card is a worse failure than a refusal.
const MAX_FAVORITES: usize = 500;

fn settings_path() -> anyhow::Result<PathBuf> {
    let mut dir = dirs_config_dir()?;
    dir.push("rustamp");
    std::fs::create_dir_all(&dir)?;
    dir.push("settings.json");
    Ok(dir)
}

// Missing is normal and silent - nobody has set anything yet. Present but
// unreadable is worth a word: the alternative is a favorites list that
// empties itself at startup with no explanation.
fn load_settings() -> Settings {
    let Ok(path) = settings_path() else {
        return Settings::default();
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(s) => s,
            Err(e) => {
                eprintln!(
                    "could not read {path:?} ({e}); starting with no saved settings. The file is still there, so move it aside rather than losing it."
                );
                Settings::default()
            }
        },
        Err(_) => Settings::default(),
    }
}

// Written to a temporary file and renamed into place. A Pi loses power mid
// write sooner or later, and `fs::write` straight onto the real file would
// leave a truncated one that `load_settings` then discards. The rename
// replaces an existing file on every target we build for, Windows included
// — checked, because POSIX rename semantics are not a given there.
fn save_settings(settings: &Settings) -> anyhow::Result<()> {
    let path = settings_path()?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(settings)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

// The client identifier is needed by plex_headers() everywhere, so it's
// stashed in a global once at startup rather than threaded through every call.
static CLIENT_IDENTIFIER: OnceLock<String> = OnceLock::new();

fn client_identifier() -> &'static str {
    CLIENT_IDENTIFIER
        .get()
        .map(String::as_str)
        .unwrap_or("uninitialized")
}

fn plex_headers(builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    builder
        .header("Accept", "application/json")
        .header("X-Plex-Product", PRODUCT_NAME)
        .header("X-Plex-Version", VERSION)
        .header("X-Plex-Client-Identifier", client_identifier())
        .header("X-Plex-Platform", std::env::consts::OS)
        .header("X-Plex-Device", std::env::consts::OS)
        .header("X-Plex-Provides", PROVIDES)
}

fn prompt(label: &str) -> anyhow::Result<String> {
    use std::io::Write;
    print!("{label}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

// Pulls a single attribute value out of an XML blob without a full parser —
// the claim response is small and we only need two attributes from it.
fn xml_attr(xml: &str, attr: &str) -> Option<String> {
    let needle = format!("{attr}=\"");
    let start = xml.find(&needle)? + needle.len();
    let end = xml[start..].find('"')? + start;
    Some(xml[start..end].to_string())
}

// Exchanges a claim code from https://plex.tv/claim for a long-lived auth
// token. This is the same first-run flow Plexamp headless uses.
async fn claim_exchange(
    client: &reqwest::Client,
    claim_code: &str,
) -> anyhow::Result<(String, String)> {
    let url = format!("https://plex.tv/api/claim/exchange?token={claim_code}");
    // Deliberately not plex_headers(): that adds Accept: application/json,
    // and this endpoint is parsed here as XML.
    let resp = client
        .post(&url)
        .header("Accept", "application/xml")
        .header("X-Plex-Product", PRODUCT_NAME)
        .header("X-Plex-Version", VERSION)
        .header("X-Plex-Client-Identifier", client_identifier())
        .send()
        .await?;

    let status = resp.status();
    let body = resp.text().await?;
    if !status.is_success() {
        anyhow::bail!("claim exchange failed: {status} — {body}");
    }

    let token = xml_attr(&body, "authToken")
        .ok_or_else(|| anyhow::anyhow!("no authToken in claim response:\n{body}"))?;
    let user_id = xml_attr(&body, "id").unwrap_or_default();
    Ok((token, user_id))
}

// Interactive first-run setup: claim code, player name, server address.
async fn first_run_setup(
    client: &reqwest::Client,
    prior: Option<Config>,
) -> anyhow::Result<Config> {
    // Re-claiming after a revoked token is not a first run; only the token
    // and the account behind it are being replaced.
    let prior = prior.unwrap_or_default();
    if prior.token.is_empty() && !prior.server_url.is_empty() {
        println!("The stored token is gone or was revoked. Claiming this player again.\n");
    } else {
        println!("First run — let's link this player to your Plex account.\n");
    }
    println!("1. Open https://plex.tv/claim in a browser and sign in.");
    println!("2. Copy the claim code shown there (starts with \"claim-\").\n");

    let claim_code = prompt("Claim code: ")?;
    let (token, user_id) = claim_exchange(client, &claim_code).await?;
    println!("Linked.\n");

    let name_default = if prior.player_name.is_empty() {
        "RustAmp".to_string()
    } else {
        prior.player_name
    };
    let mut player_name = prompt(&format!(
        "Player name (as it should appear in Plexamp) [{name_default}]: "
    ))?;
    if player_name.is_empty() {
        player_name = name_default;
    }

    let mut server_url = if prior.server_url.is_empty() {
        prompt("Plex server URL (e.g. http://192.168.1.50:32400): ")?
    } else {
        let v = prompt(&format!("Plex server URL [{}]: ", prior.server_url))?;
        if v.is_empty() {
            prior.server_url.clone()
        } else {
            v
        }
    };
    while server_url.is_empty() {
        server_url = prompt("Plex server URL: ")?;
    }
    let server_url = server_url.trim_end_matches('/').to_string();

    Ok(Config {
        client_identifier: client_identifier().to_string(),
        token,
        user_id,
        player_name,
        server_url,
    })
}

// ---------- Companion device registration ----------

// Finds the LAN IP the Pi is reachable on. Connecting a UDP socket doesn't
// send anything; it just makes the OS pick the outbound interface.
fn local_ip() -> Option<std::net::IpAddr> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    sock.local_addr().ok().map(|a| a.ip())
}

// Tells plex.tv where this player lives and what it's called, so other Plex
// clients on the account list it as a playback target. plex.tv forgets
// registrations after a while, so this is re-run periodically.
async fn register_device(client: &reqwest::Client, cfg: &Config) -> anyhow::Result<()> {
    let ip = local_ip().ok_or_else(|| anyhow::anyhow!("could not determine local IP"))?;
    let url = format!(
        "https://plex.tv/devices/{}?Connection[][uri]=http://{}:{}&X-Plex-Device-Name={}",
        cfg.client_identifier,
        ip,
        LISTEN_PORT,
        urlencoding::encode(&cfg.player_name),
    );

    let resp = plex_headers(client.put(&url))
        .header("X-Plex-Token", &cfg.token)
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("device registration failed: {status} — {body}");
    }

    println!("Registered '{}' at http://{}:{}", cfg.player_name, ip, LISTEN_PORT);
    Ok(())
}

// The configured server did not answer. Ask the LAN where it went: a DHCP
// lease that moved is by far the most common reason, and GDM answers with the
// address it moved to.
//
// At most one candidate is adopted, and only for this run. With several Plex
// servers on the LAN there is no way to tell from here which one this player
// is claimed against — the machine identifier to compare against lives on the
// server we cannot reach — and quietly pointing someone's player at the wrong
// library is worse than saying nothing. Nothing is written to config.json
// either: that file is the claim flow's (decision 18).
async fn recover_server(client: &reqwest::Client, cfg: &Config) -> Option<String> {
    let found = gdm::discover_servers(Duration::from_secs(2)).await;
    let candidates: Vec<String> = found
        .iter()
        .map(|s| s.url())
        .filter(|u| *u != cfg.server_url)
        .collect();
    match candidates.len() {
        0 => None,
        1 => {
            let url = candidates.into_iter().next()?;
            // Found is not the same as usable. Without this check a server
            // that answers GDM but rejects our token would be announced as a
            // recovery and then fail exactly as before, one step further from
            // the real reason.
            match fetch_sections(client, &url, &cfg.token).await {
                Ok(_) => Some(url),
                Err(e) => {
                    eprintln!("  GDM found a server at {url}, but it cannot be read either: {e:#}");
                    None
                }
            }
        }
        _ => {
            eprintln!("  GDM found more than one Plex server on the LAN, so none was adopted:");
            for s in &found {
                eprintln!("    {} — {} (Plex {})", s.name, s.url(), s.version);
            }
            None
        }
    }
}

fn spawn_registration_task(client: reqwest::Client, cfg: Config) {
    tokio::spawn(async move {
        loop {
            if let Err(e) = register_device(&client, &cfg).await {
                eprintln!("registration: {e}");
            }
            // Plexamp re-registers every 12 hours.
            tokio::time::sleep(Duration::from_secs(12 * 60 * 60)).await;
        }
    });
}


// ---------- Plex library browsing ----------

#[derive(Deserialize, Serialize, Debug, Clone)]
struct Directory {
    key: String,
    title: String,
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize, Debug)]
struct SectionsMediaContainer {
    #[serde(rename = "Directory", default)]
    directory: Vec<Directory>,
}

#[derive(Deserialize, Debug)]
struct LibrarySectionsResponse {
    #[serde(rename = "MediaContainer")]
    media_container: SectionsMediaContainer,
}

#[derive(Deserialize, Debug, Clone)]
struct Part {
    key: String,
    // Lyrics ride along as a stream on the part; streamType 4 is the lyric
    // one. PMS includes these in a plain metadata fetch.
    #[serde(rename = "Stream", default)]
    stream: Vec<Stream>,
}

#[derive(Deserialize, Debug, Clone)]
struct Stream {
    #[serde(rename = "streamType")]
    stream_type: Option<u32>,
    key: Option<String>,
    // "lrc" means timed; "txt" is a plain block.
    format: Option<String>,
}

const STREAM_TYPE_LYRIC: u32 = 4;

#[derive(Deserialize, Debug, Clone)]
struct Media {
    #[serde(rename = "Part", default)]
    part: Vec<Part>,
    // Used only to decide whether to bother direct-playing; see
    // codec_unsupported.
    #[serde(rename = "audioCodec")]
    audio_codec: Option<String>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
struct Metadata {
    #[serde(rename = "ratingKey")]
    rating_key: String,
    key: Option<String>,
    title: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "parentTitle")]
    parent_title: Option<String>, // album title, when this is a track
    #[serde(rename = "grandparentTitle")]
    grandparent_title: Option<String>, // album artist, when this is a track
    // The track's own artist. On a compilation grandparentTitle is "Various
    // Artists" while this names who actually performed it, so it wins when
    // present — the same precedence Plexamp uses throughout.
    #[serde(rename = "originalTitle")]
    original_title: Option<String>,
    #[serde(rename = "parentRatingKey")]
    parent_rating_key: Option<String>, // the album
    #[serde(rename = "grandparentRatingKey")]
    grandparent_rating_key: Option<String>, // the artist
    // Plex stores a 0-10 rating; the UI shows it as five stars.
    #[serde(rename = "userRating")]
    user_rating: Option<f32>,
    duration: Option<u64>, // ms
    #[serde(rename = "playQueueItemID")]
    play_queue_item_id: Option<u64>,
    thumb: Option<String>,
    #[serde(rename = "parentThumb")]
    parent_thumb: Option<String>,
    #[serde(rename = "grandparentThumb")]
    grandparent_thumb: Option<String>,
    year: Option<u32>,
    index: Option<u32>, // track number
    #[serde(rename = "Media", default, skip_serializing)]
    media: Vec<Media>,
}

#[derive(Deserialize, Debug, Default)]
struct MetadataContainer {
    #[serde(rename = "Metadata", default)]
    metadata: Vec<Metadata>,
    #[serde(rename = "playQueueID")]
    play_queue_id: Option<u64>,
    #[serde(rename = "playQueueVersion")]
    play_queue_version: Option<u64>,
    #[serde(rename = "playQueueSelectedItemID")]
    play_queue_selected_item_id: Option<u64>,
    #[serde(rename = "playQueueTotalCount")]
    play_queue_total_count: Option<u64>,
}

#[derive(Deserialize, Debug)]
struct MetadataResponse {
    #[serde(rename = "MediaContainer")]
    media_container: MetadataContainer,
}

// /hubs/search groups its results into one Hub per result type rather than
// returning a flat Metadata list like the browse endpoints do.
#[derive(Deserialize, Debug, Default)]
struct Hub {
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "Metadata", default)]
    metadata: Vec<Metadata>,
}

#[derive(Deserialize, Debug, Default)]
struct HubsContainer {
    #[serde(rename = "Hub", default)]
    hub: Vec<Hub>,
}

#[derive(Deserialize, Debug)]
struct HubsResponse {
    #[serde(rename = "MediaContainer")]
    media_container: HubsContainer,
}

async fn plex_get_json<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
    token: &str,
) -> anyhow::Result<T> {
    let req = client.get(url).header("X-Plex-Token", token);
    let resp = plex_headers(req).send().await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("GET {url} failed: {status} — {body}");
    }
    Ok(resp.json::<T>().await?)
}

async fn fetch_sections(
    client: &reqwest::Client,
    server_url: &str,
    token: &str,
) -> anyhow::Result<Vec<Directory>> {
    let r: LibrarySectionsResponse =
        plex_get_json(client, &format!("{server_url}/library/sections"), token).await?;
    Ok(r.media_container.directory)
}

#[allow(dead_code)]
async fn fetch_section_items(
    client: &reqwest::Client,
    server_url: &str,
    token: &str,
    section_key: &str,
) -> anyhow::Result<Vec<Metadata>> {
    let r: MetadataResponse = plex_get_json(
        client,
        &format!("{server_url}/library/sections/{section_key}/all"),
        token,
    )
    .await?;
    Ok(r.media_container.metadata)
}

async fn fetch_children(
    client: &reqwest::Client,
    server_url: &str,
    token: &str,
    rating_key: &str,
) -> anyhow::Result<Vec<Metadata>> {
    let r: MetadataResponse = plex_get_json(
        client,
        &format!("{server_url}/library/metadata/{rating_key}/children"),
        token,
    )
    .await?;
    Ok(r.media_container.metadata)
}

async fn fetch_item(
    client: &reqwest::Client,
    server_url: &str,
    token: &str,
    rating_key: &str,
) -> anyhow::Result<Metadata> {
    let r: MetadataResponse = plex_get_json(
        client,
        &format!("{server_url}/library/metadata/{rating_key}"),
        token,
    )
    .await?;
    r.media_container
        .metadata
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("no metadata for rating key {rating_key}"))
}

// Builds the direct file URL for a track from its Media/Part data. If the
// listing didn't include Media (section listings don't), fetch the item.
async fn stream_url_for(
    client: &reqwest::Client,
    server_url: &str,
    token: &str,
    track: &Metadata,
) -> anyhow::Result<String> {
    let part_key = match track.media.first().and_then(|m| m.part.first()) {
        Some(p) => p.key.clone(),
        None => {
            let full = fetch_item(client, server_url, token, &track.rating_key).await?;
            full.media
                .first()
                .and_then(|m| m.part.first())
                .map(|p| p.key.clone())
                .ok_or_else(|| anyhow::anyhow!("track \"{}\" has no playable Part", track.title))?
        }
    };
    Ok(format!("{server_url}{part_key}?X-Plex-Token={token}"))
}

// PMS hands back a 21-item window of a play queue by default, and ignores
// `window` on the POST/PUT/DELETE that change one — only a plain GET honours
// it. Anything longer than the window is silently missing, so a long album
// would just stop partway. Verified against PMS 1.43.4.
//
// 1000 covers any album or artist while capping what a Pi has to parse; at
// ~1.8KB an item that is a couple of MB in the worst case.
const QUEUE_WINDOW: u32 = 1000;

async fn fetch_full_queue(
    client: &reqwest::Client,
    server_url: &str,
    token: &str,
    pq_id: u64,
) -> anyhow::Result<MetadataContainer> {
    // Plain read — no own=1, which would claim the queue for this client and
    // can retire the one we're playing.
    let url =
        format!("{server_url}/playQueues/{pq_id}?includeChapters=1&window={QUEUE_WINDOW}");
    let r: MetadataResponse = plex_get_json(client, &url, token).await?;
    Ok(r.media_container)
}

// A queue response is complete when it holds every item PMS says it has.
fn is_windowed(mc: &MetadataContainer) -> bool {
    mc.play_queue_total_count
        .is_some_and(|total| (mc.metadata.len() as u64) < total)
}

// A rejected token or a server we cannot reach fails every listing and every
// thumbnail at once, so logging each one would bury the message — but saying
// nothing is worse: the web UI just renders empty and stderr stays silent
// while phone-driven playback keeps working on the controller's own token,
// which makes a dead config look like a broken front end. Report each distinct
// failure once a minute.
fn report_pms_failure(what: &str, detail: &str, url: &str) {
    static LAST: OnceLock<Mutex<std::collections::HashMap<String, std::time::Instant>>> =
        OnceLock::new();
    let mut seen = LAST.get_or_init(Default::default).lock().unwrap();
    let key = format!("{what}/{detail}");
    if seen.get(&key).is_some_and(|at| at.elapsed() < Duration::from_secs(60)) {
        return;
    }
    if seen.len() > 32 {
        seen.clear();
    }
    seen.insert(key, std::time::Instant::now());
    eprintln!("{what} failed: {detail} — {}", redact(url));
    if detail.starts_with("401") || detail.starts_with("403") {
        eprintln!(
            "  The stored Plex token was rejected. Clear the \"token\" value in the config file and restart to claim this player again; browsing and artwork stay empty until then."
        );
    }
}

fn redact(url: &str) -> String {
    match url.find("X-Plex-Token=") {
        Some(i) => format!("{}X-Plex-Token=…", &url[..i]),
        None => url.to_string(),
    }
}

// A body that stopped short of its Content-Length. reqwest reports it as a
// decode error, and download_track decodes nothing else, so inside that call
// this only ever means the transfer died partway.
fn is_truncated_body(e: &anyhow::Error) -> bool {
    e.downcast_ref::<reqwest::Error>()
        .map(|e| e.is_decode())
        .unwrap_or(false)
}

// Downloads a track, re-resolving its part key once if the server rejects
// it. Plex embeds a version timestamp in part keys, so a key captured when
// the queue was built goes stale if the server re-analyzes the file.
// Codecs the Symphonia build has no decoder for at all. This is only a hint
// that saves downloading a file we could never play — the probe after a
// download is what actually decides, so a missing entry here costs bandwidth,
// not correctness.
const UNDECODABLE_CODECS: &[&str] = &[
    "wmav1", "wmav2", "wmapro", "wmalossless", "wmavoice", "opus", "ape", "wavpack",
    "musepack", "mpc", "tta", "shorten", "speex", "dsd_lsbf", "dsd_msbf",
    "dsd_lsbf_planar", "dsd_msbf_planar", "ra_144", "ra_288", "atrac3", "atrac3p",
];

fn codec_unsupported(track: &Metadata) -> bool {
    track
        .media
        .first()
        .and_then(|m| m.audio_codec.as_deref())
        .is_some_and(|c| UNDECODABLE_CODECS.contains(&c.to_ascii_lowercase().as_str()))
}

// Does Symphonia actually have a decoder for these bytes? Building the decoder
// reads no further than the container header and codec setup, so this is cheap
// even with a whole track resident.
fn is_decodable(bytes: &Arc<[u8]>) -> bool {
    make_decoder(bytes).is_ok()
}

// Transcode sessions we have opened and not yet confirmed stopped.
//
// PMS keeps a session alive until told otherwise — it does not close one when
// the download finishes — and it refuses to start a new transcode while any is
// open. So a download that never reaches its own stop call (an axum handler
// dropped when the browser navigates away, or a start that failed after PMS had
// already registered the session) would block every later transcode with a 400.
//
// This only ever holds ids we generated ourselves. Sessions carry no client
// attribution, so stopping one we did not create could kill the phone's stream.
static OPEN_TRANSCODES: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();

fn open_transcodes() -> &'static Mutex<std::collections::HashSet<String>> {
    OPEN_TRANSCODES.get_or_init(Default::default)
}

async fn stop_transcode(
    client: &reqwest::Client,
    server_url: &str,
    token: &str,
    session: &str,
) {
    let url = format!("{server_url}/video/:/transcode/universal/stop?session={session}");
    let _ = client
        .get(&url)
        .header("X-Plex-Token", token)
        .header("X-Plex-Client-Identifier", client_identifier())
        .send()
        .await;
    open_transcodes().lock().unwrap().remove(session);
}

// Every transcode request carries the same identifying headers. The
// `X-Plex-Client-Profile-Name` one is load-bearing: `X-Plex-Client-Profile-Extra`
// only *adds* targets to a base profile, and PMS ships none for a product it has
// never heard of, so without a recognised profile name it answers 400 "unable to
// find a matching profile". "Generic" matches; "Chrome" and "Plexamp" do not.
fn transcode_request(
    client: &reqwest::Client,
    url: &str,
    token: &str,
) -> reqwest::RequestBuilder {
    client
        .get(url)
        .header("X-Plex-Token", token)
        .header("X-Plex-Client-Identifier", client_identifier())
        .header("X-Plex-Client-Profile-Name", "Generic")
        .header("X-Plex-Product", PRODUCT_NAME)
        .header("X-Plex-Version", VERSION)
        .header("X-Plex-Device-Name", PRODUCT_NAME)
}

// Two calls, not one. PMS records a transcode *decision* against the session and
// refuses to serve the stream to a session that lacks one — "Denying access due
// to session lacking decision for transcode of key ...". Skipping it is not a
// clean failure: the first transcode after a restart usually works and later
// ones 400, and a session can be terminated mid-stream, which surfaces as a
// track cutting out partway. Verified against PMS 1.43.4: decision-then-start
// succeeded three times running where start alone failed on the second attempt.
async fn transcode_exchange(
    client: &reqwest::Client,
    token: &str,
    decision_url: &str,
    start_url: &str,
) -> anyhow::Result<Vec<u8>> {
    let decision = transcode_request(client, decision_url, token).send().await?;
    if !decision.status().is_success() {
        anyhow::bail!(
            "transcode decision failed: {} for {}",
            decision.status(),
            redact(decision_url)
        );
    }
    let resp = transcode_request(client, start_url, token).send().await?;
    if !resp.status().is_success() {
        anyhow::bail!(
            "transcode failed: {} for {}",
            resp.status(),
            redact(start_url)
        );
    }
    Ok(resp.bytes().await?.to_vec())
}

// Ask PMS to re-encode the track to MP3, which Symphonia always decodes.
async fn transcode_attempt(
    client: &reqwest::Client,
    server_url: &str,
    token: &str,
    track: &Metadata,
) -> anyhow::Result<Vec<u8>> {
    const BITRATE: u32 = 320;
    let session = Uuid::new_v4().to_string();
    open_transcodes().lock().unwrap().insert(session.clone());

    let key = track
        .key
        .clone()
        .unwrap_or_else(|| format!("/library/metadata/{}", track.rating_key));
    let profile_extra = "add-transcode-target(replace=true&type=musicProfile&context=streaming&protocol=http&container=mp3&audioCodec=mp3)";
    // The decision and the stream must agree on every parameter, session
    // included, or the decision does not apply to the request that follows.
    let query = format!(
        "path={}&session={session}&X-Plex-Session-Identifier={session}&musicBitrate={BITRATE}&protocol=http&directPlay=0&directStream=0&X-Plex-Client-Identifier={}&X-Plex-Client-Profile-Extra={}",
        urlencoding::encode(&key),
        client_identifier(),
        urlencoding::encode(profile_extra),
    );
    let decision_url = format!("{server_url}/music/:/transcode/universal/decision?{query}");
    let start_url = format!("{server_url}/music/:/transcode/universal/start.mp3?{query}");

    let out = transcode_exchange(client, token, &decision_url, &start_url).await;
    // Stop either way: a start that failed can still have registered a session.
    stop_transcode(client, server_url, token, &session).await;
    out
}

async fn fetch_transcoded(
    client: &reqwest::Client,
    server_url: &str,
    token: &str,
    track: &Metadata,
) -> anyhow::Result<Vec<u8>> {
    match transcode_attempt(client, server_url, token, track).await {
        Ok(b) => Ok(b),
        Err(first) => {
            // Most likely a session we could not clean up is still holding the
            // transcoder. Clear ours and give it one more go.
            let stale: Vec<String> =
                open_transcodes().lock().unwrap().iter().cloned().collect();
            if stale.is_empty() {
                return Err(first);
            }
            for session in stale {
                stop_transcode(client, server_url, token, &session).await;
            }
            transcode_attempt(client, server_url, token, track).await
        }
    }
}

async fn fetch_track_bytes(
    client: &reqwest::Client,
    server_url: &str,
    token: &str,
    track: &Metadata,
) -> anyhow::Result<Arc<[u8]>> {
    // Nothing to gain from pulling down a file with no decoder behind it.
    if codec_unsupported(track) {
        match fetch_transcoded(client, server_url, token, track).await {
            Ok(b) => return Ok(b.into()),
            // Fall through and fetch the original anyway: the player will fail
            // to decode it and move on, which beats stalling the queue on a
            // track that can be neither played nor converted.
            Err(e) => eprintln!("transcode failed for \"{}\": {e:#}", track.title),
        }
    }

    let url = stream_url_for(client, server_url, token, track).await?;
    let bytes: Arc<[u8]> = match download_track(client, &url).await {
        Ok(b) => b.into(),
        Err(e) if e.to_string().contains("404") => {
            let fresh = fetch_item(client, server_url, token, &track.rating_key).await?;
            let url = stream_url_for(client, server_url, token, &fresh).await?;
            download_track(client, &url).await?.into()
        }
        // The part key is fine here — the connection just dropped mid-body,
        // which whole-track downloads are big enough to hit routinely. Same
        // URL, one more go; a persistent fault falls through to the
        // prefetcher's own retry interval rather than looping here.
        Err(e) if is_truncated_body(&e) => download_track(client, &url).await?.into(),
        Err(e) => return Err(e),
    };

    // The codec hint only knows what PMS reported. This catches damaged files
    // and codecs it named but Symphonia still cannot open.
    if is_decodable(&bytes) {
        return Ok(bytes);
    }
    match fetch_transcoded(client, server_url, token, track).await {
        Ok(b) => Ok(b.into()),
        Err(e) => {
            eprintln!("transcode failed for \"{}\": {e:#}", track.title);
            Ok(bytes)
        }
    }
}

async fn download_track(client: &reqwest::Client, stream_url: &str) -> anyhow::Result<Vec<u8>> {
    let resp = client.get(stream_url).send().await?;
    if !resp.status().is_success() {
        anyhow::bail!(
            "stream download failed: {} for {}",
            resp.status(),
            redact(stream_url)
        );
    }
    Ok(resp.bytes().await?.to_vec())
}

// Server identity — the phone needs the server's machineIdentifier in every
// timeline so it knows which PMS the play queue lives on.
#[derive(Deserialize, Debug)]
struct IdentityContainer {
    #[serde(rename = "machineIdentifier")]
    machine_identifier: String,
}
#[derive(Deserialize, Debug)]
struct IdentityResponse {
    #[serde(rename = "MediaContainer")]
    media_container: IdentityContainer,
}

async fn fetch_server_machine_id(
    client: &reqwest::Client,
    server_url: &str,
    token: &str,
) -> anyhow::Result<String> {
    let r: IdentityResponse = plex_get_json(client, &format!("{server_url}/identity"), token).await?;
    Ok(r.media_container.machine_identifier)
}

// ---------- Internet radio (radio-browser.info) ----------
//
// Nothing here touches Plex. radio-browser asks clients to send a descriptive
// User-Agent and to report a listen when playback starts, so these requests
// get their own builder rather than plex_headers().

const RADIO_BOOTSTRAP: &str = "https://all.api.radio-browser.info";

// The API is served by a pool of mirrors whose names change. The documented
// approach is to take the list, shuffle it, and fall through to the next entry
// on failure, which is what radio_get does.
static RADIO_HOSTS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

#[derive(Deserialize)]
struct RadioServer {
    name: String,
}

fn radio_request(client: &reqwest::Client, url: &str) -> reqwest::RequestBuilder {
    client
        .get(url)
        .header("User-Agent", format!("{PRODUCT_NAME}/{VERSION}"))
        .header("Accept", "application/json")
}

async fn radio_hosts(client: &reqwest::Client) -> Vec<String> {
    let cell = RADIO_HOSTS.get_or_init(Default::default);
    {
        let cached = cell.lock().unwrap();
        if !cached.is_empty() {
            return cached.clone();
        }
    }
    let listed: Vec<RadioServer> =
        match radio_request(client, &format!("{RADIO_BOOTSTRAP}/json/servers"))
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => r.json().await.unwrap_or_default(),
            _ => Vec::new(),
        };
    let mut hosts: Vec<String> = listed
        .into_iter()
        .map(|s| format!("https://{}", s.name))
        .collect();
    hosts.sort();
    hosts.dedup();
    // Shuffle so load spreads across mirrors rather than every client hammering
    // whichever one the list happens to return first.
    for i in (1..hosts.len()).rev() {
        hosts.swap(i, rand_below(i + 1));
    }
    // The bootstrap name is itself a round-robin over the pool, so it is a
    // reasonable last resort if the server list could not be read.
    hosts.push(RADIO_BOOTSTRAP.to_string());
    *cell.lock().unwrap() = hosts.clone();
    hosts
}

async fn radio_get<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    path: &str,
) -> anyhow::Result<T> {
    let mut last = anyhow::anyhow!("no radio-browser server answered");
    for host in radio_hosts(client).await {
        let url = format!("{host}{path}");
        match radio_request(client, &url).send().await {
            Ok(r) if r.status().is_success() => match r.json::<T>().await {
                Ok(v) => return Ok(v),
                Err(e) => last = e.into(),
            },
            Ok(r) => last = anyhow::anyhow!("{} from {host}", r.status()),
            Err(e) => last = e.into(),
        }
    }
    Err(last)
}

// Passed through to the browser as-is, so the field names are the API's.
#[derive(Deserialize, Serialize, Debug, Clone, Default)]
struct Station {
    stationuuid: String,
    name: String,
    #[serde(default)]
    url: String,
    // Playlists and redirects already followed; this is the one to play.
    #[serde(default)]
    url_resolved: String,
    #[serde(default)]
    favicon: String,
    #[serde(default)]
    codec: String,
    #[serde(default)]
    bitrate: u32,
    #[serde(default)]
    countrycode: String,
    #[serde(default)]
    tags: String,
    #[serde(default)]
    homepage: String,
    // 1 when the station streams HLS, which Symphonia cannot read at all.
    #[serde(default)]
    hls: u32,
}

fn playable(s: &Station) -> bool {
    // HLS is a playlist of segments, not a stream we can decode. Everything
    // else is worth offering: the codec field is only as good as the last
    // check, so let playback decide rather than filtering on a guess.
    s.hls == 0 && !s.url_resolved.is_empty()
}

// A live stream has no end, so it cannot go through fetch_track_bytes, which
// waits for the body to finish. Instead the downloader runs as an async task
// and fills a bounded buffer that the player thread drains. Bounded because an
// endless stream would otherwise grow until the process died.
//
// The player thread blocking on this is a deliberate exception to "the player
// thread never touches the network": it is reading memory, and a stall is
// capped by STREAM_STALL so a dead stream ends rather than wedging the
// transport controls forever.
const STREAM_CAP: usize = 512 * 1024;
const STREAM_PREBUFFER: usize = 96 * 1024;
const STREAM_STALL: Duration = Duration::from_secs(8);

#[derive(Default)]
struct RadioStream {
    audio: Mutex<std::collections::VecDeque<u8>>,
    cv: std::sync::Condvar,
    // Set when the downloader stops for any reason; the reader then drains
    // what is left and reports EOF.
    done: std::sync::atomic::AtomicBool,
    // Raised to ask the downloader to stop, when playback moves on.
    cancel: std::sync::atomic::AtomicBool,
    // Whether a full buffer throws away its oldest audio.
    //
    // A station must (decision 16): it never ends, so something has to give
    // and a gap is the least bad thing. A SlimProto track must not — it is
    // finite, and a hole punched in the middle of a FLAC is corruption, not
    // a gap. The two paths share this buffer rather than having one each,
    // for the reason `fill_samples` is shared: a fix made to one copy and
    // not the other is a bug nothing catches.
    //
    // With this off, staying inside the cap is the *downloader's* job --
    // see `slim::fetch_stream`, which waits rather than reads when the
    // buffer is full. Nothing here can apply backpressure, because `push`
    // is called from async code and blocking it would stall the runtime.
    drop_oldest: bool,
}

impl RadioStream {
    fn radio() -> Self {
        Self {
            drop_oldest: true,
            ..Default::default()
        }
    }

    fn track() -> Self {
        Self {
            drop_oldest: false,
            ..Default::default()
        }
    }
}

impl RadioStream {
    fn push(&self, bytes: &[u8]) {
        let mut buf = self.audio.lock().unwrap();
        // Drop the oldest audio rather than block the downloader: falling
        // behind means the listener hears a gap, not that the socket stalls.
        if self.drop_oldest {
            let overflow = (buf.len() + bytes.len()).saturating_sub(STREAM_CAP);
            if overflow > 0 {
                let drop = overflow.min(buf.len());
                buf.drain(..drop);
            }
        }
        buf.extend(bytes.iter().copied());
        self.cv.notify_all();
    }

    fn finish(&self) {
        self.done.store(true, std::sync::atomic::Ordering::SeqCst);
        self.cv.notify_all();
    }

    fn buffered(&self) -> usize {
        self.audio.lock().unwrap().len()
    }
}

// Forward-only: a live stream cannot seek. Verified that Symphonia never asks
// to - it probes and decodes MP3/AAC without a single seek - so `tell` is the
// only thing this has to answer honestly.
struct RadioReader {
    stream: Arc<RadioStream>,
    pos: u64,
}

impl std::io::Read for RadioReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let mut buf = self.stream.audio.lock().unwrap();
        let deadline = std::time::Instant::now() + STREAM_STALL;
        while buf.is_empty() {
            if self.stream.done.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(0); // genuine end of stream
            }
            if std::time::Instant::now() >= deadline {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "radio stream stalled",
                ));
            }
            let (b, _) = self
                .stream
                .cv
                .wait_timeout(buf, Duration::from_millis(250))
                .unwrap();
            buf = b;
        }
        let n = out.len().min(buf.len());
        for (slot, byte) in out.iter_mut().zip(buf.drain(..n)) {
            *slot = byte;
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl std::io::Seek for RadioReader {
    fn seek(&mut self, from: std::io::SeekFrom) -> std::io::Result<u64> {
        match from {
            std::io::SeekFrom::Current(0) => Ok(self.pos),
            std::io::SeekFrom::Start(n) if n == self.pos => Ok(self.pos),
            _ => Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "a live stream cannot seek",
            )),
        }
    }
}

// ICY interleaves metadata into the audio: every `metaint` bytes there is a
// length byte, then that many 16-byte blocks of text, null padded. Leaving it
// in does not fail loudly - MP3 resyncs past it - it just adds a glitch every
// metaint bytes, so it has to come out.
fn icy_title(block: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(block);
    let text = text.trim_end_matches('\0');
    let start = text.find("StreamTitle=")? + "StreamTitle=".len();
    let rest = text[start..].trim_start();
    let quote = rest.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let end = rest[1..].find(quote)? + 1;
    let title = rest[1..end].trim().to_string();
    (!title.is_empty()).then_some(title)
}

// Pulls the stream into the buffer, taking ICY metadata out of the audio as it
// goes and publishing each new title. Runs until the stream ends, errors, or
// playback moves on and raises `cancel`.
//
// reqwest's bytes_stream() needs the "stream" feature, which this build does
// not enable; chunk() does the same job with what is already compiled in.
async fn pump_radio(
    client: reqwest::Client,
    url: String,
    stream: Arc<RadioStream>,
    status: SharedStatus,
) {
    let sent = client
        .get(&url)
        .header("User-Agent", format!("{PRODUCT_NAME}/{VERSION}"))
        .header("Icy-MetaData", "1")
        .send()
        .await;
    let mut resp = match sent {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            eprintln!("radio: {} for {}", r.status(), redact(&url));
            stream.finish();
            return;
        }
        Err(e) => {
            eprintln!("radio: {e:#}");
            stream.finish();
            return;
        }
    };
    // Absent when the station ignores the request, in which case the body is
    // pure audio and there is nothing to strip.
    let metaint: usize = resp
        .headers()
        .get("icy-metaint")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    let mut until_meta = metaint;
    let mut pending: Option<usize> = None;
    let mut meta = Vec::new();

    loop {
        if stream.cancel.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
        let chunk = match resp.chunk().await {
            Ok(Some(c)) => c,
            Ok(None) => break, // the station closed the connection
            Err(e) => {
                eprintln!("radio: stream ended: {e:#}");
                break;
            }
        };
        let mut i = 0usize;
        while i < chunk.len() {
            if let Some(remaining) = pending {
                let take = remaining.min(chunk.len() - i);
                meta.extend_from_slice(&chunk[i..i + take]);
                i += take;
                if take == remaining {
                    pending = None;
                    if let Some(t) = icy_title(&meta) {
                        set_radio_title(&status, t);
                    }
                    meta.clear();
                    until_meta = metaint;
                } else {
                    pending = Some(remaining - take);
                }
                continue;
            }
            if metaint > 0 && until_meta == 0 {
                // One length byte, counted in 16-byte blocks; zero means the
                // title has not changed.
                let len = chunk[i] as usize * 16;
                i += 1;
                if len == 0 {
                    until_meta = metaint;
                } else {
                    pending = Some(len);
                }
                continue;
            }
            let take = if metaint > 0 {
                until_meta.min(chunk.len() - i)
            } else {
                chunk.len() - i
            };
            stream.push(&chunk[i..i + take]);
            i += take;
            if metaint > 0 {
                until_meta -= take;
            }
        }
    }
    stream.finish();
}

// ---------- Background playback thread ----------
//
// Playback goes through the audio module (direct ALSA on Linux, cpal
// elsewhere).
// The thread owns the queue; web handlers send it commands over a channel
// and read its state back through SharedStatus.

struct QueuedTrack {
    title: String,
    artist: Option<String>,
    album: Option<String>,
    key: String,
    rating_key: String,
    // Where the now playing view's "go to album/artist" links point.
    album_rating_key: Option<String>,
    artist_rating_key: Option<String>,
    artist_thumb: Option<String>,
    user_rating: Option<f32>,
    play_queue_item_id: Option<u64>,
    duration_ms: u64,
    thumb: Option<String>,
    // Kept (not consumed) while the track plays so seeking can restart the
    // decoder; cleared once the track is over.
    bytes: Option<Arc<[u8]>>,
}

// Where the queue came from, for timeline reporting. Everything except the
// machine fields is absent for playback started from the local web UI.
#[derive(Clone, Serialize, Default, Debug)]
struct QueueInfo {
    machine_identifier: String,
    address: String,
    port: u16,
    protocol: String,
    container_key: Option<String>,
    play_queue_id: Option<u64>,
    play_queue_version: Option<u64>,
}

// Kept apart from the generic transport commands rather than reusing them.
// Music Assistant can send a pause while the Plex queue is what is actually
// playing — it has no idea the queue exists — and a shared `Pause` would stop
// that instead of being ignored.
enum SlimCmd {
    Play {
        stream: Arc<RadioStream>,
        link: Arc<slim::Link>,
    },
    Pause,
    Resume,
    Stop,
    // The server's volume for this player. Applied only while this mode is
    // the one playing: Music Assistant sends it on connect, before it has
    // played anything and whether or not it ever will, and letting that
    // reach the player's own volume turned a Plex queue down to 1% the
    // moment the daemon found a server.
    Volume(u8),
}

enum PlayerCmd {
    PlayQueue {
        serial: u64,
        tracks: Vec<QueuedTrack>,
        start_index: usize,
        start_offset_ms: u64,
        info: QueueInfo,
        paused: bool,
    },
    // Swap the queue contents without interrupting playback (queue edits).
    ReplaceQueue {
        serial: u64,
        tracks: Vec<QueuedTrack>,
        info: QueueInfo,
    },
    SetBytes(usize, Arc<[u8]>),
    Pause,
    Resume,
    PlayPause,
    SkipOne,
    SkipPrevious,
    SkipTo(usize),
    Seek(u64),
    SetVolume(u8),
    SetEq(EqSettings),
    SetRepeat(u8),
    SetShuffle(bool),
    // The player holds its own copy of each track, so a rating set from the
    // UI has to be reflected there or the next status poll undoes it.
    SetRating(String, f32),
    // Everything Music Assistant asks for, over SlimProto.
    Slim(SlimCmd),
    // Switches to an internet radio stream. The queue is left alone; radio is
    // a separate mode, not a queue entry.
    PlayRadio {
        name: String,
        favicon: String,
        stream: Arc<RadioStream>,
    },
    Stop,
}

// Plex's repeat vocabulary. Checked against Plexamp rather than assumed:
// 0 is off, 1 repeats the current track, 2 repeats the queue — not the
// 1-is-all ordering that gets quoted around.
const REPEAT_ONE: u8 = 1;
const REPEAT_ALL: u8 = 2;

#[derive(Clone, Serialize, Default)]
struct TrackInfo {
    title: String,
    artist: Option<String>,
    album: Option<String>,
    key: String,
    rating_key: String,
    album_rating_key: Option<String>,
    artist_rating_key: Option<String>,
    artist_thumb: Option<String>,
    user_rating: Option<f32>,
    play_queue_item_id: Option<u64>,
    duration_ms: u64,
    thumb: Option<String>,
}

// Set while Music Assistant is driving, and apart from `state` and the queue
// for exactly the reason a station is (decision 15): there is no Plex play
// queue behind it, and a timeline claiming to play without one is what makes
// Plex controllers stop the player (decision 2).
//
// Unlike a station this does *not* reach a Plex timeline at all, not even as
// inline metadata (decision 17). SlimProto carries no title for us to put
// there — the server sends the track name as pixels for a display this
// player does not have — so there would be nothing to show.
#[derive(Clone, Serialize, Default)]
struct SlimNow {
    paused: bool,
    // What Music Assistant said this stream carries. See `slim::SlimStat::title`
    // for why an HTTP response header is the only place this exists as text.
    title: Option<String>,
}

#[derive(Clone, Serialize, Default)]
struct RadioNow {
    name: String,
    favicon: String,
    // Whatever the station last said it was playing, via ICY metadata.
    title: Option<String>,
    paused: bool,
    // A controller adopts the metadata in a timeline only when the item id
    // changes; with a stable id it keeps showing whatever it displayed
    // before. So every new ICY title needs a new number. There is no Plex
    // play queue behind a station and this is not an item in one — it
    // exists only to mark "what is playing changed". Kept out of the status
    // JSON: the web UI reads the title itself.
    #[serde(skip)]
    item_id: u64,
}

#[derive(Clone, Serialize, Default)]
struct PlayerStatus {
    queue: Vec<TrackInfo>,
    current_index: Option<usize>,
    paused: bool,
    // "playing" | "paused" | "stopped" — the Plex timeline vocabulary
    state: String,
    position_ms: u64,
    volume: u8,
    // What the equaliser is set to. Published here, rather than read back
    // from settings.json, so the web UI learns about a change made from
    // another browser the same way it learns about volume.
    eq: EqSettings,
    // 0 off, 1 this track, 2 the queue.
    repeat: u8,
    // Set while an internet radio stream is playing. Deliberately separate
    // from `state` and the queue: radio has no Plex play queue, and a timeline
    // claiming to play with no playQueueID is what makes controllers stop the
    // player (decision 2). So Plex sees us idle and this drives the web UI.
    radio: Option<RadioNow>,
    // Set while Music Assistant is playing through us. See SlimNow.
    slim: Option<SlimNow>,
    // Whether there is a SlimProto server and whether we are talking to it,
    // which is a different question from whether it is playing. The targets
    // this runs on may keep no stderr at all, so without this there is no
    // way to tell a server that was never found from one that rejected us.
    slim_link: slim::LinkState,
    // A one-off message for the web UI to show. The player thread finds some
    // failures that no HTTP handler can report, because the request that
    // started the work has long since returned 200 - a station that will not
    // decode is the main one. notice_id is what lets the browser tell a new
    // message from the same one still sitting in the status.
    notice: Option<String>,
    notice_id: u64,
    // Picks the next track at random from the queue instead of taking the
    // one after this. The queue itself keeps its order.
    shuffle: bool,
    info: QueueInfo,
    // Identifies which PlayQueue command this state belongs to, so a
    // prefetcher for an old queue knows to stop.
    queue_serial: u64,
    // Set while the player is stalled waiting for a track's audio bytes.
    waiting_for: Option<usize>,
    // Bumped on every change other than position; long-polls watch this.
    generation: u64,
}

// Artwork for whatever is playing, as a reference rather than a URL: the two
// kinds are fetched through different proxies and only one of them can be
// resized, so the page turns this into a URL at the size it is about to draw
// (see `artUrl`). Asking for the size actually drawn is what keeps the
// transport bar's thumbnail off the 600px path -- decision 21 is about that
// link.
#[derive(Clone, Serialize)]
struct Art {
    // "plex" -> a library path, resized by the server's photo transcoder.
    // "station" -> a broadcaster URL, proxied by /api/radio/icon so the page
    // stays on one origin.
    kind: &'static str,
    path: String,
}

// One shape for "what is playing", whatever is producing it.
//
// The three modes underneath are unchanged and remain the single source of
// truth: `state` plus the queue for Plex, `radio` for a station, `slim` for
// Music Assistant. They have to be -- the prefetcher, the PMS reporter and
// `build_timeline_xml` all read them directly, and decisions 15 and 27 turn
// on a station and a Music Assistant stream deliberately *not* appearing in
// `state`. This is a view over them, so that everything which only wants to
// know what is playing -- the web UI, a shell script, a Home Assistant REST
// sensor -- reads one thing instead of branching three ways and getting the
// precedence wrong.
#[derive(Clone, Serialize)]
struct NowPlaying {
    // "queue" | "radio" | "slim". The page needs this for the one thing that
    // genuinely differs: only a library track has a rating, lyrics, and album
    // and artist to link to.
    source: &'static str,
    // The small kicker above the title in the now playing view.
    label: &'static str,
    title: String,
    // The line under the title. Empty rather than absent: every mode has the
    // slot, and the page draws nothing for an empty string anyway.
    subtitle: String,
    detail: Option<String>,
    art: Option<Art>,
    position_ms: u64,
    // 0 where the source has no end: a station, and a Music Assistant stream
    // whose length the server keeps to itself.
    duration_ms: u64,
    // Not sounding right now, for whatever reason the mode has. This is what
    // the transport icon reads, so it follows `state` for the queue rather
    // than `paused` -- a track that is stalled waiting for bytes is not
    // paused, but it is not playing either.
    paused: bool,
    // Whether `position_ms` advances on its own between polls, which is what
    // tells the page it may run its own clock forward from it.
    live: bool,
    // Whether the progress bar can be clicked. Only a queue track can seek:
    // a station has no earlier position to go back to (decision 16) and a
    // SlimProto stream is the server's to position, not ours.
    seekable: bool,
}

impl PlayerStatus {
    // Derived on the way out rather than stored. Storing it would mean a
    // fourth copy of the same facts and a setter that could forget to keep it
    // in step; every one of the three modes already has several.
    //
    // The order is the order the player thread resolves them in: a
    // `SlimCmd::Play` breaks out of radio, and radio breaks out of the queue,
    // so the mode checked first is the one that owns the audio device.
    fn now_playing(&self) -> Option<NowPlaying> {
        if let Some(sl) = &self.slim {
            return Some(NowPlaying {
                source: "slim",
                label: "Music Assistant",
                title: sl
                    .title
                    .clone()
                    .unwrap_or_else(|| "Music Assistant".to_string()),
                // One line of text is all this mode has (decision 28), so
                // there is nothing to put here when it is the title.
                subtitle: match sl.title {
                    Some(_) => String::new(),
                    None => "Use Music Assistant to choose what plays".to_string(),
                },
                detail: None,
                art: None,
                position_ms: 0,
                // Reporting 0 rather than leaving it is the point: the page
                // used to fall through to the *queue* track's duration here,
                // and drew a stream as 0:00 of whatever Plex played last.
                duration_ms: 0,
                paused: sl.paused,
                live: false,
                seekable: false,
            });
        }
        if let Some(r) = &self.radio {
            return Some(NowPlaying {
                source: "radio",
                label: "Internet radio",
                title: r.title.clone().unwrap_or_else(|| r.name.clone()),
                // The station becomes the second line once it has told us a
                // track; until then the title is the station itself and
                // repeating it would say nothing.
                subtitle: match r.title {
                    Some(_) => r.name.clone(),
                    None => String::new(),
                },
                detail: None,
                art: (!r.favicon.is_empty()).then(|| Art {
                    kind: "station",
                    path: r.favicon.clone(),
                }),
                position_ms: 0,
                duration_ms: 0,
                paused: r.paused,
                live: false,
                seekable: false,
            });
        }
        let t = self.queue.get(self.current_index?)?;
        Some(NowPlaying {
            source: "queue",
            label: "Now playing",
            title: t.title.clone(),
            subtitle: t.artist.clone().unwrap_or_default(),
            detail: t.album.clone(),
            art: t.thumb.clone().map(|path| Art {
                kind: "plex",
                path,
            }),
            position_ms: self.position_ms,
            duration_ms: t.duration_ms,
            paused: self.state != "playing",
            live: self.state == "playing",
            seekable: true,
        })
    }
}

type SharedStatus = Arc<Mutex<PlayerStatus>>;

fn set_status(
    status: &SharedStatus,
    queue: &[QueuedTrack],
    current_index: Option<usize>,
    paused: bool,
    volume: u8,
    info: &QueueInfo,
) {
    let mut s = status.lock().unwrap();
    s.queue = queue
        .iter()
        .map(|t| TrackInfo {
            title: t.title.clone(),
            artist: t.artist.clone(),
            album: t.album.clone(),
            key: t.key.clone(),
            rating_key: t.rating_key.clone(),
            album_rating_key: t.album_rating_key.clone(),
            artist_rating_key: t.artist_rating_key.clone(),
            artist_thumb: t.artist_thumb.clone(),
            user_rating: t.user_rating,
            play_queue_item_id: t.play_queue_item_id,
            duration_ms: t.duration_ms,
            thumb: t.thumb.clone(),
        })
        .collect();
    s.current_index = current_index;
    s.paused = paused;
    s.state = match (current_index, paused) {
        (None, _) => "stopped",
        (Some(_), true) => "paused",
        (Some(_), false) => "playing",
    }
    .to_string();
    s.volume = volume;
    s.info = info.clone();
    s.waiting_for = None;
    if current_index.is_none() {
        s.position_ms = 0;
    }
    s.generation += 1;
}

fn set_waiting(status: &SharedStatus, index: usize) {
    let mut s = status.lock().unwrap();
    if s.waiting_for != Some(index) {
        s.waiting_for = Some(index);
    }
}

fn set_serial(status: &SharedStatus, serial: u64) {
    let mut s = status.lock().unwrap();
    s.queue_serial = serial;
}

// Separate from set_status so the repeat mode survives every ordinary status
// update without threading it through all of them.
fn set_eq(status: &SharedStatus, eq: &EqSettings) {
    let mut s = status.lock().unwrap();
    s.eq = eq.clone();
    s.generation += 1;
}

fn set_repeat(status: &SharedStatus, repeat: u8) {
    let mut s = status.lock().unwrap();
    s.repeat = repeat;
    s.generation += 1;
}

// Switching in or out of SlimProto changes the volume without a command
// having asked for it, so the status has to be told; the web UI's slider
// reads it, and a slider that disagrees with what you hear is worse than
// one that moves on its own.
fn set_volume_field(status: &SharedStatus, volume: u8) {
    let mut s = status.lock().unwrap();
    s.volume = volume;
    s.generation += 1;
}

fn set_slim(status: &SharedStatus, now: Option<SlimNow>) {
    let mut s = status.lock().unwrap();
    if now.is_some() {
        s.notice = None;
    }
    s.slim = now;
    s.generation += 1;
}

fn set_slim_title(status: &SharedStatus, title: Option<String>) {
    let mut s = status.lock().unwrap();
    let Some(sl) = s.slim.as_mut() else { return };
    if sl.title == title {
        return;
    }
    sl.title = title;
    s.generation += 1;
}

fn set_slim_paused(status: &SharedStatus, paused: bool) {
    let mut s = status.lock().unwrap();
    if let Some(sl) = s.slim.as_mut() {
        sl.paused = paused;
    }
    s.generation += 1;
}

fn set_radio(status: &SharedStatus, now: Option<RadioNow>) {
    let mut s = status.lock().unwrap();
    // Tuning in answers whatever the last complaint was, so it should not
    // outlive the attempt it came from.
    if now.is_some() {
        s.notice = None;
    }
    s.radio = now;
    s.generation += 1;
}

fn set_notice(status: &SharedStatus, msg: String) {
    let mut s = status.lock().unwrap();
    eprintln!("{msg}");
    s.notice_id += 1;
    s.notice = Some(msg);
    s.generation += 1;
}

fn set_radio_title(status: &SharedStatus, title: String) {
    let mut s = status.lock().unwrap();
    if let Some(r) = s.radio.as_mut() {
        if r.title.as_deref() == Some(title.as_str()) {
            return;
        }
        r.title = Some(title);
        r.item_id += 1;
        s.generation += 1;
    }
}

fn set_radio_paused(status: &SharedStatus, paused: bool) {
    let mut s = status.lock().unwrap();
    if let Some(r) = s.radio.as_mut() {
        r.paused = paused;
        s.generation += 1;
    }
}

fn set_shuffle(status: &SharedStatus, shuffle: bool) {
    let mut s = status.lock().unwrap();
    s.shuffle = shuffle;
    s.generation += 1;
}

// A random index, without pulling in a PRNG crate: uuid is already a
// dependency and its v4 generator is backed by the OS entropy source. The
// modulo bias is irrelevant for choosing a track.
fn rand_below(n: usize) -> usize {
    if n <= 1 {
        return 0;
    }
    (Uuid::new_v4().as_u128() % n as u128) as usize
}

// Shuffle plays every track once before repeating any: pick at random from
// those not yet played this pass. Returns None when the pass is done and
// nothing should follow.
fn next_shuffled(
    len: usize,
    current: usize,
    played: &mut std::collections::HashSet<usize>,
    repeat: u8,
) -> Option<usize> {
    if len == 0 {
        return None;
    }
    if played.len() >= len {
        if repeat != REPEAT_ALL {
            return None;
        }
        played.clear();
    }
    // `current` is already in `played` mid-pass; the filter matters just after
    // the reset above, where it stops the track that has only just finished
    // from being the first pick of the new pass. A one-track queue is exempt,
    // since there is nothing else to play.
    let remaining: Vec<usize> = (0..len)
        .filter(|i| !(played.contains(i) || len > 1 && *i == current))
        .collect();
    remaining.get(rand_below(remaining.len())).copied()
}

fn set_position(status: &SharedStatus, position_ms: u64) {
    let mut s = status.lock().unwrap();
    s.position_ms = position_ms;
}

fn make_decoder(
    bytes: &Arc<[u8]>,
) -> anyhow::Result<rodio::Decoder<std::io::Cursor<Arc<[u8]>>>> {
    Ok(rodio::Decoder::new(std::io::Cursor::new(bytes.clone()))?)
}

// One peaking-EQ section from the RBJ cookbook, as direct form I. Direct
// form I because its state is the recent input and output rather than an
// internal accumulator, so new coefficients can be dropped in between
// samples — which is what dragging a slider does — and the filter carries
// on from where it was instead of jumping.
#[derive(Clone, Copy, Default)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl Biquad {
    // Passes everything through unchanged. Used for a band the output rate
    // cannot carry, so the number of bands never depends on the device.
    fn flat() -> Self {
        Self {
            b0: 1.0,
            ..Default::default()
        }
    }

    fn peaking(freq: f32, q: f32, gain_db: f32, rate: f32) -> Self {
        let a = 10f32.powf(gain_db / 40.0);
        let w0 = 2.0 * std::f32::consts::PI * freq / rate;
        let alpha = w0.sin() / (2.0 * q);
        let cos_w0 = w0.cos();
        let a0 = 1.0 + alpha / a;
        Self {
            b0: (1.0 + alpha * a) / a0,
            b1: -2.0 * cos_w0 / a0,
            b2: (1.0 - alpha * a) / a0,
            a1: -2.0 * cos_w0 / a0,
            a2: (1.0 - alpha / a) / a0,
            ..Default::default()
        }
    }

    // Takes the new response and keeps the history.
    fn retune(&mut self, next: &Biquad) {
        self.b0 = next.b0;
        self.b1 = next.b1;
        self.b2 = next.b2;
        self.a1 = next.a1;
        self.a2 = next.a2;
    }

    #[inline]
    fn run(&mut self, x: f32) -> f32 {
        let y =
            self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2 - self.a1 * self.y1
                - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

// The band filters for one open device. Built per device rather than once,
// because the output rate is whatever `audio::open` negotiated and differs
// between tracks.
struct Equalizer {
    rate: u32,
    // One chain per channel. The filters are stateful, and running both
    // channels through the same state would fold them into each other.
    chains: Vec<Vec<Biquad>>,
    preamp: f32,
    // Samples arrive interleaved, one at a time, so which channel the next
    // one belongs to has to be remembered between calls.
    phase: usize,
    // False when the settings describe no change at all, which is the
    // common case: it skips the filters entirely rather than running ten
    // of them per sample to multiply by one.
    active: bool,
}

impl Equalizer {
    fn new(settings: EqSettings, rate: u32, channels: u16) -> Self {
        let mut eq = Self {
            rate: rate.max(1),
            chains: vec![vec![Biquad::flat(); EQ_BANDS.len()]; channels.max(1) as usize],
            preamp: 1.0,
            phase: 0,
            active: false,
        };
        eq.set(&settings);
        eq
    }

    fn set(&mut self, settings: &EqSettings) {
        self.active = settings.enabled && !settings.is_flat();
        self.preamp = 10f32.powf(settings.preamp_db / 20.0);
        for (i, &freq) in EQ_BANDS.iter().enumerate() {
            // Two reasons to leave a section as a pass-through rather than
            // give it coefficients. A band at 0 dB has coefficients that
            // cancel in exact arithmetic but not in f32, so it would add a
            // little rounding noise to a band nobody touched; `flat` is
            // exactly transparent. And near Nyquist a peaking section
            // degenerates — sin(w0) goes to zero, the poles land on the unit
            // circle and it rings instead of filtering.
            //
            // Either way the section stays in the chain, so the sliders the
            // UI shows are the same whatever the device gave us, and a band
            // moved off zero already has the signal in its history rather
            // than starting from rest. AAC+ radio decodes at 22050 Hz, where
            // the top band has nowhere to sit.
            let next = if settings.bands[i] == 0.0 || freq >= self.rate as f32 * 0.45 {
                Biquad::flat()
            } else {
                Biquad::peaking(freq, EQ_Q, settings.bands[i], self.rate as f32)
            };
            for chain in &mut self.chains {
                chain[i].retune(&next);
            }
        }
    }

    // How many channels are interleaved in what it is filtering.
    // `fill_samples` needs this, and `phase`, to tell the meter which bar a
    // sample belongs to.
    fn channels(&self) -> usize {
        self.chains.len()
    }

    #[inline]
    fn process(&mut self, s: f32) -> f32 {
        let ch = self.phase;
        self.phase += 1;
        if self.phase >= self.chains.len() {
            self.phase = 0;
        }
        if !self.active {
            return s;
        }
        let mut v = s * self.preamp;
        for b in &mut self.chains[ch] {
            v = b.run(v);
        }
        v
    }
}

// ---------- Output metering ----------

// How long a published frame stays believable. The audio loop writes one
// per buffer — about 46 ms at 44.1 kHz — so anything older than this means
// it has stopped writing altogether: paused, stopped, between tracks, or a
// wedged device. Without the check the meter freezes at whatever the last
// buffer happened to contain, which reads as a player still going.
const LEVELS_STALE_MS: u64 = 300;

// A needle's worth of integration: long enough that the bar reads as the
// music's level rather than its waveform, short enough to follow a drum.
const METER_RMS_TAU: f32 = 0.15;
// Peak hold falls slowly, so a transient is still on screen at the next
// poll whatever rate the page happens to be polling at. Nothing here
// assumes the reader and the writer run at the same speed.
const METER_PEAK_TAU: f32 = 1.2;

// The output meter, published for the web UI.
//
// Deliberately *not* a field of `PlayerStatus`. `generation` wakes every
// companion long-poll at once, so a value that changes twenty times a
// second would have every Plex controller on the LAN re-polling at that
// rate to learn something none of them can draw. This gets its own
// endpoint and its own reader.
//
// Relaxed ordering throughout: one writer, readers that only draw the
// numbers, and nothing here guarding anything else. A reader that catches
// left from one buffer and right from the next is off by 46 ms on one bar.
struct Levels {
    // Monotonic base for `at_ms`. A Pi has no RTC and NTP steps the clock
    // once it finds a server, so wall time is not safe to subtract here.
    start: std::time::Instant,
    rms_l: AtomicU32,
    rms_r: AtomicU32,
    peak_l: AtomicU32,
    peak_r: AtomicU32,
    // Monotonic count of samples the clamp had to cut, so a reader polling
    // slower than the loop writes still learns that clipping happened and
    // not merely whether it is happening at the instant it asked.
    clips: AtomicU64,
    channels: AtomicU32,
    // Millis since `start`, or NEVER. It cannot use zero for "nothing has
    // been published", because zero is also what a frame written inside the
    // first millisecond stores, and then a meter that is running reads as
    // one that never started.
    at_ms: AtomicU64,
}

// 584 million years of milliseconds, so it cannot collide with a real one.
const LEVELS_NEVER: u64 = u64::MAX;

#[derive(Serialize)]
struct LevelsOut {
    rms: [f32; 2],
    peak: [f32; 2],
    clips: u64,
    channels: u32,
    live: bool,
}

impl Levels {
    fn new() -> Self {
        Self {
            start: std::time::Instant::now(),
            rms_l: AtomicU32::new(0),
            rms_r: AtomicU32::new(0),
            peak_l: AtomicU32::new(0),
            peak_r: AtomicU32::new(0),
            clips: AtomicU64::new(0),
            channels: AtomicU32::new(0),
            at_ms: AtomicU64::new(LEVELS_NEVER),
        }
    }

    fn read(&self) -> LevelsOut {
        let at = self.at_ms.load(Ordering::Relaxed);
        let now = self.start.elapsed().as_millis() as u64;
        // Order matters: NEVER would otherwise saturate to an age of zero
        // and read as the freshest frame there has ever been.
        let live = at != LEVELS_NEVER && now.saturating_sub(at) < LEVELS_STALE_MS;
        // Non-finite is checked for here rather than trusted away: one NaN
        // sample out of a decoder would otherwise reach serde, which writes
        // f32 NaN as JSON `null`, and the page would draw nothing at all
        // with no indication why.
        let v = |a: &AtomicU32| {
            let x = f32::from_bits(a.load(Ordering::Relaxed));
            if live && x.is_finite() {
                x.clamp(0.0, 1.0)
            } else {
                0.0
            }
        };
        LevelsOut {
            rms: [v(&self.rms_l), v(&self.rms_r)],
            peak: [v(&self.peak_l), v(&self.peak_r)],
            clips: self.clips.load(Ordering::Relaxed),
            channels: self.channels.load(Ordering::Relaxed),
            live,
        }
    }
}

// Per-device meter state. Built beside the equaliser and for the same
// reason: the ballistics are given in seconds and the loop counts samples,
// so they need whatever rate the device actually agreed to.
struct Meter {
    out: Arc<Levels>,
    rate: f32,
    // Smoothed, in the order the bars are drawn. A mono source fills only
    // the first; the page is told the channel count and draws one bar.
    rms: [f32; 2],
    peak: [f32; 2],
}

impl Meter {
    fn new(out: Arc<Levels>, rate: u32, channels: u16) -> Self {
        out.channels.store(channels.max(1) as u32, Ordering::Relaxed);
        Self {
            out,
            rate: rate.max(1) as f32,
            rms: [0.0; 2],
            peak: [0.0; 2],
        }
    }

    // `sum_sq` and `peak` describe what was written to the device, `frames`
    // is how many samples landed in each bin, and `clips` is how many the
    // clamp had to cut.
    fn publish(&mut self, sum_sq: [f32; 2], peak: [f32; 2], frames: [usize; 2], clips: u64) {
        if frames[0] == 0 && frames[1] == 0 {
            return;
        }
        for i in 0..2 {
            if frames[i] == 0 {
                continue;
            }
            let dt = frames[i] as f32 / self.rate;
            let target = (sum_sq[i] / frames[i] as f32).sqrt();
            let a = (-dt / METER_RMS_TAU).exp();
            self.rms[i] = a * self.rms[i] + (1.0 - a) * target;
            // Instant attack, slow release: a meter that smoothed its way up
            // to a peak would never show a short one. The comparison is `>=`
            // so that a signal pinned at full scale holds there instead of
            // decaying a step on every buffer that fails to beat it.
            if peak[i] >= self.peak[i] {
                self.peak[i] = peak[i];
            } else {
                self.peak[i] *= (-dt / METER_PEAK_TAU).exp();
            }
        }
        self.out.rms_l.store(self.rms[0].to_bits(), Ordering::Relaxed);
        self.out.rms_r.store(self.rms[1].to_bits(), Ordering::Relaxed);
        self.out.peak_l.store(self.peak[0].to_bits(), Ordering::Relaxed);
        self.out.peak_r.store(self.peak[1].to_bits(), Ordering::Relaxed);
        if clips > 0 {
            self.out.clips.fetch_add(clips, Ordering::Relaxed);
        }
        self.out
            .at_ms
            .store(self.out.start.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
}

// Pulls up to `buf.len()` samples from `source`, applies volume, meters the
// result, and returns how many it got. Fewer than `buf.len()` means the
// source ran out: a track that ended, or a station that stopped sending.
//
// Both playback paths go through here so that whatever is done per sample
// cannot end up applied to only one of them — a station and a library
// track get the same equaliser and the same meter, and a loudness gain
// would go here too.
fn fill_samples(
    source: &mut Box<dyn Iterator<Item = f32>>,
    buf: &mut [i16],
    volume: u8,
    eq: &mut Equalizer,
    meter: &mut Meter,
) -> usize {
    // Squared, so the fader's travel maps closer to perceived loudness
    // than a linear one would.
    let v = volume as f32 / 100.0;
    let gain = v * v;
    // Which channel the next sample belongs to. Taken from the equaliser
    // rather than assumed to be zero, because a buffer need not end on a
    // frame boundary: a source that runs out mid-frame leaves the next one
    // starting half way through.
    let nch = eq.channels().max(1);
    let mut ch = eq.phase % nch;
    let mut sum_sq = [0f32; 2];
    let mut peak = [0f32; 2];
    let mut frames = [0usize; 2];
    let mut clips = 0u64;
    let mut n = 0;
    while n < buf.len() {
        match source.next() {
            Some(s) => {
                // Volume after the equaliser, so how loud the player is set
                // does not change what the curve does, and the clamp stays
                // the last thing that happens. A boosted band at full volume
                // is the combination that clips; the preamp is the answer.
                let s = eq.process(s) * gain;
                // Counted before the clamp, which is the only place the
                // overflow is still visible: ten bands at +12 dB put a square
                // wave about 9x over full scale and the clamp hides every bit
                // of it. This is the feedback that makes the preamp usable.
                if !(-1.0..=1.0).contains(&s) {
                    clips += 1;
                }
                let s = s.clamp(-1.0, 1.0);
                // Metered after everything, so a flat meter means silence on
                // the wire rather than a signal the fader is holding down.
                // Channels past the second share the second bar; nothing here
                // opens more than two, and a meter is not worth a Vec in the
                // audio loop to be exact about a case that does not arise.
                let m = ch.min(1);
                let a = s.abs();
                if a > peak[m] {
                    peak[m] = a;
                }
                sum_sq[m] += s * s;
                frames[m] += 1;
                ch += 1;
                if ch >= nch {
                    ch = 0;
                }
                buf[n] = (s * i16::MAX as f32) as i16;
                n += 1;
            }
            None => break,
        }
    }
    meter.publish(sum_sq, peak, frames, clips);
    n
}

// Stops output immediately, then rewinds the decoder to the last frame
// that was actually heard (ALSA reports how much was still queued), so
// resuming picks up exactly where the listener left off.
fn pause_now<F>(
    out: &mut Box<dyn audio::AudioOut>,
    source: &mut Box<dyn Iterator<Item = f32>>,
    frames_played: &mut u64,
    sample_rate: u64,
    make_source: &F,
) where
    F: Fn(u64) -> Option<Box<dyn Iterator<Item = f32>>>,
{
    let queued = out.queued_frames();
    out.discard();
    let heard = frames_played.saturating_sub(queued);
    if queued > 0 {
        if let Some(s) = make_source(heard * 1000 / sample_rate) {
            *source = s;
            *frames_played = heard;
        }
    }
}

// Applies a replacement queue. Returns the new index of the item that was
// at `current_index`, or None if it was removed.
fn merge_queue(
    queue: &mut Vec<QueuedTrack>,
    current_index: usize,
    mut new_tracks: Vec<QueuedTrack>,
) -> Option<usize> {
    let current_id = queue.get(current_index).and_then(|t| t.play_queue_item_id);
    // Carry audio bytes across by play queue item id.
    for nt in new_tracks.iter_mut() {
        if let Some(id) = nt.play_queue_item_id {
            if let Some(old) = queue.iter_mut().find(|o| o.play_queue_item_id == Some(id)) {
                nt.bytes = old.bytes.take();
            }
        }
    }
    let new_index = current_id
        .and_then(|id| new_tracks.iter().position(|t| t.play_queue_item_id == Some(id)));
    *queue = new_tracks;
    new_index
}

enum TrackOutcome {
    Ended,
    Next,
    Previous,
    JumpTo(usize),
    Stopped,
    Requeued,
}

fn spawn_player_thread(
    status: SharedStatus,
    eq: EqSettings,
    levels: Arc<Levels>,
) -> std_mpsc::Sender<PlayerCmd> {
    use rodio::Source;

    let (tx, rx) = std_mpsc::channel::<PlayerCmd>();

    std::thread::spawn(move || {
        let mut queue: Vec<QueuedTrack> = Vec::new();
        let mut info = QueueInfo::default();
        let mut current_index: usize = 0;
        let mut paused = false;
        let mut volume: u8 = 100;
        // The settings; the filters themselves are built per open device,
        // since the output rate is whatever that device agreed to.
        let mut eq_settings = eq.sanitized();
        let mut repeat: u8 = 0;
        let mut shuffle = false;
        // A tuned-in station, played instead of the queue until it is stopped
        // or something starts queue playback again.
        let mut radio: Option<(String, String, Arc<RadioStream>)> = None;
        // A track Music Assistant has told us to play. Its own mode, like
        // radio: no Plex queue stands behind it.
        let mut slim: Option<(Arc<RadioStream>, Arc<slim::Link>)> = None;
        // What the SlimProto server last asked for, held until that mode
        // plays. The player's own volume is put back when it stops, so what
        // Music Assistant does to its playback does not outlive it.
        let mut slim_volume: u8 = 100;
        // Indices already played this shuffle pass, so every track gets a turn
        // before any repeats. Reset whenever the queue itself changes.
        let mut played: std::collections::HashSet<usize> = Default::default();
        let mut pending_seek_ms: u64 = 0;

        'outer: loop {
            // ---- Internet radio ----
            if let Some((name, favicon, stream)) = radio.take() {
                set_radio(
                    &status,
                    Some(RadioNow {
                        name: name.clone(),
                        favicon: favicon.clone(),
                        title: None,
                        paused: false,
                        item_id: 1,
                    }),
                );
                // Let some audio arrive before probing, or the decoder reads an
                // empty stream and gives up before the first bytes land.
                let began = std::time::Instant::now();
                while stream.buffered() < STREAM_PREBUFFER
                    && !stream.done.load(std::sync::atomic::Ordering::SeqCst)
                    && began.elapsed() < STREAM_STALL
                {
                    std::thread::sleep(Duration::from_millis(100));
                }

                let reader = RadioReader {
                    stream: stream.clone(),
                    pos: 0,
                };
                let decoded = match rodio::Decoder::new(reader) {
                    Ok(d) => d,
                    Err(e) => {
                        // Opus and FLV are the ones this happens to; see the
                        // codec notes in CLAUDE.md.
                        set_notice(
                            &status,
                            format!("Can't play {name}: this stream's format isn't supported ({e})"),
                        );
                        stream.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                        set_radio(&status, None);
                        continue;
                    }
                };
                let (src_rate, src_channels) = (decoded.sample_rate(), decoded.channels());
                let (mut out, out_rate, out_channels) = match audio::open(src_rate, src_channels) {
                    Ok(o) => o,
                    Err(e) => {
                        set_notice(&status, format!("Can't play {name}: no audio output ({e})"));
                        stream.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                        set_radio(&status, None);
                        continue;
                    }
                };
                let mut source: Box<dyn Iterator<Item = f32>> =
                    if out_rate != src_rate || out_channels != src_channels {
                        Box::new(rodio::source::UniformSourceIterator::new(
                            decoded,
                            out_channels,
                            out_rate,
                        ))
                    } else {
                        Box::new(decoded)
                    };

                let mut eq = Equalizer::new(eq_settings.clone(), out_rate, out_channels);
                let mut meter = Meter::new(levels.clone(), out_rate, out_channels);
                let mut buf = [0i16; 4096];
                let mut held = false;
                let mut next_queue: Option<PlayerCmd> = None;
                'radio: loop {
                    loop {
                        match rx.try_recv() {
                            Ok(PlayerCmd::Pause) if !held => {
                                held = true;
                                // The stream keeps arriving and the buffer drops
                                // its oldest audio, so resuming rejoins near live
                                // rather than replaying a backlog.
                                out.discard();
                                set_radio_paused(&status, true);
                            }
                            Ok(PlayerCmd::Resume) if held => {
                                held = false;
                                out.resume();
                                set_radio_paused(&status, false);
                            }
                            Ok(PlayerCmd::PlayPause) => {
                                held = !held;
                                if held {
                                    out.discard();
                                } else {
                                    out.resume();
                                }
                                set_radio_paused(&status, held);
                            }
                            Ok(PlayerCmd::SetVolume(v)) => {
                                volume = v.min(100);
                                let mut st = status.lock().unwrap();
                                st.volume = volume;
                                st.generation += 1;
                            }
                            Ok(PlayerCmd::SetEq(next)) => {
                                eq_settings = next.sanitized();
                                // Retuned rather than rebuilt, so dragging a
                                // slider does not restart the filters and
                                // click once per message.
                                eq.set(&eq_settings);
                                set_eq(&status, &eq_settings);
                            }
                            Ok(PlayerCmd::Stop) => break 'radio,
                            // Remembered, not applied: see the queue loop.
                            Ok(PlayerCmd::Slim(SlimCmd::Volume(v))) => {
                                slim_volume = v.min(100);
                            }
                            Ok(PlayerCmd::Slim(SlimCmd::Play {
                                stream: st,
                                link: lk,
                            })) => {
                                slim = Some((st, lk));
                                break 'radio;
                            }
                            Ok(PlayerCmd::PlayRadio {
                                name: n,
                                favicon: f,
                                stream: st,
                            }) => {
                                radio = Some((n, f, st));
                                break 'radio;
                            }
                            // Queue playback wins: stop radio and let the outer
                            // loop take the command once we are out of here.
                            Ok(cmd @ PlayerCmd::PlayQueue { .. }) => {
                                next_queue = Some(cmd);
                                break 'radio;
                            }
                            Ok(_) => {}
                            Err(std_mpsc::TryRecvError::Empty) => break,
                            Err(std_mpsc::TryRecvError::Disconnected) => break 'radio,
                        }
                    }
                    if held {
                        std::thread::sleep(Duration::from_millis(20));
                        continue 'radio;
                    }
                    let n = fill_samples(&mut source, &mut buf, volume, &mut eq, &mut meter);
                    if n == 0 {
                        // Ended on its own, or went quiet past the stall
                        // deadline. Either way the listener is owed an
                        // explanation: nothing else would appear.
                        set_notice(&status, format!("{name} stopped sending audio"));
                        break 'radio;
                    }
                    if let Err(e) = out.write(&buf[..n]) {
                        eprintln!("audio write error: {e}");
                        break 'radio;
                    }
                }
                out.discard();
                stream.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                set_radio(&status, None);
                if let Some(PlayerCmd::PlayQueue {
                    serial,
                    tracks,
                    start_index,
                    start_offset_ms,
                    info: new_info,
                    paused: start_paused,
                }) = next_queue
                {
                    queue = tracks;
                    info = new_info;
                    current_index = start_index;
                    pending_seek_ms = start_offset_ms;
                    paused = start_paused;
                    played.clear();
                    set_serial(&status, serial);
                    set_status(&status, &queue, Some(current_index), paused, volume, &info);
                }
                continue;
            }

            // ---- Music Assistant, over SlimProto ----
            //
            // The same shape as the radio branch above, and for the same
            // reason: the audio arrives over HTTP into a buffer someone else
            // is filling. What differs is who decides when it starts and
            // stops, and that this one has an end.
            if let Some((stream, link)) = slim.take() {
                set_slim(
                    &status,
                    Some(SlimNow {
                        paused: false,
                        title: None,
                    }),
                );
                let volume_before_slim = volume;
                volume = slim_volume;
                set_volume_field(&status, volume);
                let began = std::time::Instant::now();
                while stream.buffered() < STREAM_PREBUFFER
                    && !stream.done.load(std::sync::atomic::Ordering::SeqCst)
                    && began.elapsed() < STREAM_STALL
                {
                    std::thread::sleep(Duration::from_millis(50));
                }
                // Now, not before the wait: the name rides on the response
                // head, which the downloader parses as it opens the stream.
                set_slim_title(&status, link.stat.title.lock().unwrap().clone());

                let reader = RadioReader {
                    stream: stream.clone(),
                    pos: 0,
                };
                let decoded = match rodio::Decoder::new(reader) {
                    Ok(d) => d,
                    Err(e) => {
                        // The capability list says what we can take, so this
                        // is the server ignoring it or a transcode going
                        // wrong. Telling it keeps it from waiting for a
                        // track that is never going to start.
                        link.event(b"STMn");
                        set_notice(
                            &status,
                            format!("Music Assistant sent audio this player can't decode ({e})"),
                        );
                        stream.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                        set_slim(&status, None);
                        continue;
                    }
                };
                let (src_rate, src_channels) = (decoded.sample_rate(), decoded.channels());
                let (mut out, out_rate, out_channels) = match audio::open(src_rate, src_channels) {
                    Ok(o) => o,
                    Err(e) => {
                        link.event(b"STMn");
                        set_notice(&status, format!("Can't play: no audio output ({e})"));
                        stream.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                        set_slim(&status, None);
                        continue;
                    }
                };
                let mut source: Box<dyn Iterator<Item = f32>> =
                    if out_rate != src_rate || out_channels != src_channels {
                        Box::new(rodio::source::UniformSourceIterator::new(
                            decoded,
                            out_channels,
                            out_rate,
                        ))
                    } else {
                        Box::new(decoded)
                    };

                let mut eq = Equalizer::new(eq_settings.clone(), out_rate, out_channels);
                let mut meter = Meter::new(levels.clone(), out_rate, out_channels);
                let mut buf = [0i16; 4096];
                let mut held = false;
                let mut started = false;
                let mut frames_out: u64 = 0;
                let mut ended = false;
                let mut next_queue: Option<PlayerCmd> = None;
                'slim: loop {
                    loop {
                        match rx.try_recv() {
                            Ok(PlayerCmd::Slim(SlimCmd::Pause) | PlayerCmd::Pause) if !held => {
                                held = true;
                                // Deliberately no `discard()`, which is what
                                // both other paths do. A station discards to
                                // rejoin live (decision 16) and the queue
                                // discards and rewinds the decoder to keep
                                // the controls quick (decision 4) — but a
                                // stream cannot be rewound, so discarding
                                // here would silently drop whatever was in
                                // the device. Letting it drain costs a
                                // quarter second of late pause and loses
                                // nothing. The underrun that follows is
                                // recovered by the next write, which retries
                                // its buffer.
                                set_slim_paused(&status, true);
                            }
                            Ok(PlayerCmd::Slim(SlimCmd::Resume) | PlayerCmd::Resume) if held => {
                                held = false;
                                set_slim_paused(&status, false);
                            }
                            Ok(PlayerCmd::PlayPause) => {
                                held = !held;
                                set_slim_paused(&status, held);
                            }
                            Ok(PlayerCmd::Slim(SlimCmd::Stop)) => break 'slim,
                            Ok(PlayerCmd::Slim(SlimCmd::Play {
                                stream: st,
                                link: lk,
                            })) => {
                                slim = Some((st, lk));
                                break 'slim;
                            }
                            Ok(
                                PlayerCmd::SetVolume(v)
                                | PlayerCmd::Slim(SlimCmd::Volume(v)),
                            ) => {
                                volume = v.min(100);
                                // Kept, so the server's level survives a
                                // track change within this mode -- and so
                                // does a change made here, which is the more
                                // useful of the two to honour.
                                slim_volume = volume;
                                let mut st = status.lock().unwrap();
                                st.volume = volume;
                                st.generation += 1;
                            }
                            Ok(PlayerCmd::SetEq(next)) => {
                                eq_settings = next.sanitized();
                                eq.set(&eq_settings);
                                set_eq(&status, &eq_settings);
                            }
                            // Anything started here wins: someone at the web
                            // UI or the phone has asked for something else.
                            Ok(PlayerCmd::Stop) => break 'slim,
                            Ok(PlayerCmd::PlayRadio {
                                name: n,
                                favicon: f,
                                stream: st,
                            }) => {
                                radio = Some((n, f, st));
                                break 'slim;
                            }
                            Ok(cmd @ PlayerCmd::PlayQueue { .. }) => {
                                next_queue = Some(cmd);
                                break 'slim;
                            }
                            Ok(_) => {}
                            Err(std_mpsc::TryRecvError::Empty) => break,
                            Err(std_mpsc::TryRecvError::Disconnected) => break 'slim,
                        }
                    }
                    if held {
                        std::thread::sleep(Duration::from_millis(20));
                        continue 'slim;
                    }
                    let n = fill_samples(&mut source, &mut buf, volume, &mut eq, &mut meter);
                    if n == 0 {
                        ended = true;
                        break 'slim;
                    }
                    if let Err(e) = out.write(&buf[..n]) {
                        eprintln!("audio write error: {e}");
                        break 'slim;
                    }
                    if !started {
                        started = true;
                        link.event(b"STMs");
                    }
                    frames_out += (n / out_channels.max(1) as usize) as u64;
                    // What has actually been heard, not what has been handed
                    // over: the difference is the device buffer, and the
                    // server draws a progress bar with this.
                    let heard = frames_out.saturating_sub(out.queued_frames());
                    link.stat
                        .elapsed_ms
                        .store(heard * 1000 / out_rate.max(1) as u64, Ordering::Relaxed);
                    link.stat
                        .output_fullness
                        .store(out.queued_frames() as u32, Ordering::Relaxed);
                    // Also reported here, not only by the downloader. A short
                    // track finishes downloading in one go, and then nothing
                    // else would ever revise this -- the server would go on
                    // being told the buffer is full while the player drains
                    // it, which is exactly backwards for a value it may be
                    // pacing itself by.
                    link.stat
                        .buffer_fullness
                        .store(stream.buffered() as u32, Ordering::Relaxed);
                    link.stat.playing.store(true, Ordering::Relaxed);
                }
                if ended {
                    // Let the last of it be heard before saying so, or the
                    // server starts the next track over the top of this one.
                    out.drain();
                    // All of it has now been heard, which the loop had no
                    // chance to record: it stopped writing a device buffer
                    // ago. Set before raising the event, not after -- the
                    // event carries no values of its own, so whatever is
                    // stored when the connection task encodes the frame is
                    // what the server is told.
                    link.stat.elapsed_ms.store(
                        frames_out * 1000 / out_rate.max(1) as u64,
                        Ordering::Relaxed,
                    );
                    link.event(b"STMu");
                }
                out.discard();
                stream.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                volume = volume_before_slim;
                set_volume_field(&status, volume);
                link.stat.playing.store(false, Ordering::Relaxed);
                // Deliberately not zeroed. `strm s` resets it for the next
                // track, and zeroing here raced the event above: the server
                // was told a track it had just played ended at 0 ms.
                set_slim(&status, None);
                if let Some(PlayerCmd::PlayQueue {
                    serial,
                    tracks,
                    start_index,
                    start_offset_ms,
                    info: new_info,
                    paused: start_paused,
                }) = next_queue
                {
                    queue = tracks;
                    info = new_info;
                    current_index = start_index;
                    pending_seek_ms = start_offset_ms;
                    paused = start_paused;
                    played.clear();
                    set_serial(&status, serial);
                    set_status(&status, &queue, Some(current_index), paused, volume, &info);
                }
                continue;
            }

            let idle = queue.is_empty() || current_index >= queue.len();
            let waiting_bytes = !idle && queue[current_index].bytes.is_none();

            if idle || waiting_bytes {
                let cmd = if idle {
                    rx.recv().map_err(|_| ())
                } else {
                    set_waiting(&status, current_index);
                    match rx.recv_timeout(Duration::from_millis(200)) {
                        Ok(c) => Ok(c),
                        Err(std_mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(std_mpsc::RecvTimeoutError::Disconnected) => Err(()),
                    }
                };
                match cmd {
                    Ok(PlayerCmd::PlayQueue {
                        serial,
                        tracks,
                        start_index,
                        start_offset_ms,
                        info: new_info,
                        paused: start_paused,
                    }) => {
                        queue = tracks;
                        info = new_info;
                        current_index = start_index;
                        pending_seek_ms = start_offset_ms;
                        paused = start_paused;
                        played.clear();
                        set_serial(&status, serial);
                        let idx = if current_index < queue.len() {
                            Some(current_index)
                        } else {
                            None
                        };
                        set_status(&status, &queue, idx, paused, volume, &info);
                    }
                    Ok(PlayerCmd::SetBytes(index, bytes)) => {
                        if let Some(t) = queue.get_mut(index) {
                            t.bytes = Some(bytes);
                        }
                    }
                    Ok(PlayerCmd::ReplaceQueue {
                        serial,
                        tracks,
                        info: new_info,
                    }) => {
                        let was_idle = idle;
                        let new_idx = merge_queue(&mut queue, current_index, tracks);
                        info = new_info;
                        played.clear();
                        if !was_idle {
                            current_index = new_idx.unwrap_or(current_index.min(queue.len()));
                        }
                        set_serial(&status, serial);
                        let idx = if !was_idle && current_index < queue.len() {
                            Some(current_index)
                        } else {
                            None
                        };
                        set_status(&status, &queue, idx, paused, volume, &info);
                    }
                    Ok(PlayerCmd::SetVolume(v)) => {
                        volume = v.min(100);
                        let idx = if idle { None } else { Some(current_index) };
                        set_status(&status, &queue, idx, paused, volume, &info);
                    }
                    // Nothing is open, so there are no filters to retune:
                    // the next device to open builds them from this.
                    Ok(PlayerCmd::SetEq(next)) => {
                        eq_settings = next.sanitized();
                        set_eq(&status, &eq_settings);
                    }
                    Ok(PlayerCmd::SetRepeat(r)) => {
                        repeat = r.min(REPEAT_ALL);
                        set_repeat(&status, repeat);
                    }
                    Ok(PlayerCmd::SetShuffle(on)) => {
                        shuffle = on;
                        played.clear();
                        set_shuffle(&status, shuffle);
                    }
                    Ok(PlayerCmd::SetRating(rk, rating)) => {
                        for t in queue.iter_mut().filter(|t| t.rating_key == rk) {
                            t.user_rating = (rating >= 0.0).then_some(rating);
                        }
                        let idx = if idle { None } else { Some(current_index) };
                        set_status(&status, &queue, idx, paused, volume, &info);
                    }
                    Ok(PlayerCmd::PlayRadio {
                        name,
                        favicon,
                        stream,
                    }) => {
                        radio = Some((name, favicon, stream));
                    }
                    Ok(PlayerCmd::Slim(SlimCmd::Play {
                        stream: st,
                        link: lk,
                    })) => {
                        slim = Some((st, lk));
                    }
                    // Remembered, not applied. This is the arm that was
                    // doing the damage: the server sends its volume as soon
                    // as it connects, with nothing playing.
                    Ok(PlayerCmd::Slim(SlimCmd::Volume(v))) => {
                        slim_volume = v.min(100);
                    }
                    Ok(PlayerCmd::Stop) => {
                        queue.clear();
                        current_index = 0;
                        set_status(&status, &queue, None, false, volume, &info);
                    }
                    Ok(PlayerCmd::SkipOne) if !idle => {
                        current_index += 1;
                        let idx = if current_index < queue.len() {
                            Some(current_index)
                        } else {
                            None
                        };
                        set_status(&status, &queue, idx, paused, volume, &info);
                    }
                    Ok(PlayerCmd::Pause) if !idle => {
                        paused = true;
                        set_status(&status, &queue, Some(current_index), true, volume, &info);
                    }
                    Ok(PlayerCmd::Resume) | Ok(PlayerCmd::PlayPause) if !idle => {
                        paused = false;
                        set_status(&status, &queue, Some(current_index), false, volume, &info);
                    }
                    Ok(_) => {}
                    Err(()) => break 'outer,
                }
                continue;
            }

            // ---- Play queue[current_index] ----
            played.insert(current_index);
            let bytes = queue[current_index].bytes.clone().unwrap();
            set_status(&status, &queue, Some(current_index), paused, volume, &info);

            let probe = match make_decoder(&bytes) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("decode error: {e}");
                    current_index += 1;
                    continue;
                }
            };
            let src_rate = probe.sample_rate();
            let src_channels = probe.channels();
            drop(probe);

            // The device may not accept the track's format (WASAPI shared
            // mode usually won't); it reports what it opened with instead.
            let (mut out, out_rate, out_channels) = match audio::open(src_rate, src_channels) {
                Ok(o) => o,
                Err(e) => {
                    eprintln!("could not open audio output: {e}");
                    // Don't silently walk the whole queue on a dead device.
                    queue.clear();
                    current_index = 0;
                    set_status(&status, &queue, None, false, volume, &info);
                    continue;
                }
            };

            let needs_resample = out_rate != src_rate || out_channels != src_channels;

            // Position counts frames handed to the device, so it uses the
            // device's rate and channel count.
            let mut frames_played: u64 = 0;
            let ch = out_channels.max(1) as u64;
            let sr = out_rate.max(1) as u64;

            // Builds the sample stream positioned at `start_ms`, resampled
            // to the device format when needed. Seeking rebuilds it rather
            // than trying to seek through the resampler.
            let make_source = |start_ms: u64| -> Option<Box<dyn Iterator<Item = f32>>> {
                let mut d = make_decoder(&bytes).ok()?;
                if start_ms > 0 && d.try_seek(Duration::from_millis(start_ms)).is_err() {
                    let skip = (start_ms * src_rate as u64 * src_channels.max(1) as u64) / 1000;
                    for _ in 0..skip {
                        if d.next().is_none() {
                            break;
                        }
                    }
                }
                if needs_resample {
                    Some(Box::new(rodio::source::UniformSourceIterator::new(
                        d,
                        out_channels,
                        out_rate,
                    )))
                } else {
                    Some(Box::new(d))
                }
            };

            let mut source = match make_source(pending_seek_ms) {
                Some(s) => s,
                None => {
                    eprintln!("could not start decoding");
                    current_index += 1;
                    continue;
                }
            };
            if pending_seek_ms > 0 {
                frames_played = pending_seek_ms * sr / 1000;
            }
            pending_seek_ms = 0;

            let mut eq = Equalizer::new(eq_settings.clone(), out_rate, out_channels);
            let mut meter = Meter::new(levels.clone(), out_rate, out_channels);
            let mut buf = [0i16; 4096];
            let mut writes_since_status = 0u32;

            let outcome = 'track: loop {
                loop {
                    match rx.try_recv() {
                        Ok(PlayerCmd::Pause) => {
                            if !paused {
                                paused = true;
                                pause_now(&mut out, &mut source, &mut frames_played, sr, &make_source);
                                set_position(&status, frames_played * 1000 / sr);
                                set_status(&status, &queue, Some(current_index), true, volume, &info);
                            }
                        }
                        Ok(PlayerCmd::Resume) => {
                            if paused {
                                paused = false;
                                out.resume();
                                set_status(&status, &queue, Some(current_index), false, volume, &info);
                            }
                        }
                        Ok(PlayerCmd::PlayPause) => {
                            paused = !paused;
                            if paused {
                                pause_now(&mut out, &mut source, &mut frames_played, sr, &make_source);
                                set_position(&status, frames_played * 1000 / sr);
                            } else {
                                out.resume();
                            }
                            set_status(&status, &queue, Some(current_index), paused, volume, &info);
                        }
                        Ok(PlayerCmd::SkipOne) => break 'track TrackOutcome::Next,
                        Ok(PlayerCmd::SkipPrevious) => {
                            // Plex convention: restart the track if we're past
                            // a few seconds in, otherwise go to the previous one.
                            let pos_ms = frames_played * 1000 / sr;
                            if pos_ms > 3000 || current_index == 0 {
                                out.discard();
                                out.resume();
                                if let Some(s) = make_source(0) {
                                    source = s;
                                    frames_played = 0;
                                    set_position(&status, 0);
                                }
                            } else {
                                break 'track TrackOutcome::Previous;
                            }
                        }
                        Ok(PlayerCmd::SkipTo(i)) => break 'track TrackOutcome::JumpTo(i),
                        Ok(PlayerCmd::Seek(ms)) => {
                            out.discard();
                            out.resume();
                            if let Some(s) = make_source(ms) {
                                source = s;
                                frames_played = ms * sr / 1000;
                                set_position(&status, ms);
                            }
                        }
                        Ok(PlayerCmd::SetVolume(v)) => {
                            volume = v.min(100);
                            set_status(&status, &queue, Some(current_index), paused, volume, &info);
                        }
                        Ok(PlayerCmd::SetEq(next)) => {
                            eq_settings = next.sanitized();
                            eq.set(&eq_settings);
                            set_eq(&status, &eq_settings);
                        }
                        Ok(PlayerCmd::SetRepeat(r)) => {
                            repeat = r.min(REPEAT_ALL);
                            set_repeat(&status, repeat);
                        }
                        Ok(PlayerCmd::SetShuffle(on)) => {
                            shuffle = on;
                            played.clear();
                            set_shuffle(&status, shuffle);
                        }
                        Ok(PlayerCmd::SetRating(rk, rating)) => {
                            for t in queue.iter_mut().filter(|t| t.rating_key == rk) {
                                t.user_rating = (rating >= 0.0).then_some(rating);
                            }
                            set_status(&status, &queue, Some(current_index), paused, volume, &info);
                        }
                        Ok(PlayerCmd::PlayRadio {
                            name,
                            favicon,
                            stream,
                        }) => {
                            radio = Some((name, favicon, stream));
                            break 'track TrackOutcome::Stopped;
                        }
                        Ok(PlayerCmd::Slim(SlimCmd::Play {
                            stream: st,
                            link: lk,
                        })) => {
                            slim = Some((st, lk));
                            break 'track TrackOutcome::Stopped;
                        }
                        // Remembered, not applied: it belongs to the
                        // server's own playback, which is not what is
                        // coming out of the speakers right now.
                        Ok(PlayerCmd::Slim(SlimCmd::Volume(v))) => {
                            slim_volume = v.min(100);
                        }
                        // A pause or a stop from Music Assistant while the
                        // Plex queue is what is playing. It is talking about
                        // its own track, which is not this one, so there is
                        // nothing here to do -- and this is the whole reason
                        // these are not the generic transport commands.
                        Ok(PlayerCmd::Slim(_)) => {}
                        Ok(PlayerCmd::Stop) => break 'track TrackOutcome::Stopped,
                        Ok(PlayerCmd::SetBytes(index, b)) => {
                            if let Some(t) = queue.get_mut(index) {
                                t.bytes = Some(b);
                            }
                        }
                        Ok(PlayerCmd::ReplaceQueue {
                            serial,
                            tracks,
                            info: new_info,
                        }) => {
                            // Keep our own bytes so the merge can't drop the
                            // track that's playing right now.
                            let keep = queue.get_mut(current_index).and_then(|t| t.bytes.take());
                            let new_idx = merge_queue(&mut queue, current_index, tracks);
                            info = new_info;
                            played.clear();
                            set_serial(&status, serial);
                            match new_idx {
                                Some(i) => {
                                    current_index = i;
                                    if let Some(t) = queue.get_mut(i) {
                                        t.bytes = keep;
                                    }
                                    set_status(&status, &queue, Some(i), paused, volume, &info);
                                }
                                None => {
                                    // The playing track was removed: move on.
                                    if queue.is_empty() {
                                        break 'track TrackOutcome::Stopped;
                                    }
                                    break 'track TrackOutcome::JumpTo(
                                        current_index.min(queue.len() - 1),
                                    );
                                }
                            }
                        }
                        Ok(PlayerCmd::PlayQueue {
                            serial,
                            tracks,
                            start_index,
                            start_offset_ms,
                            info: new_info,
                            paused: start_paused,
                        }) => {
                            queue = tracks;
                            info = new_info;
                            current_index = start_index;
                            pending_seek_ms = start_offset_ms;
                            paused = start_paused;
                            played.clear();
                            set_serial(&status, serial);
                            break 'track TrackOutcome::Requeued;
                        }
                        Err(std_mpsc::TryRecvError::Empty) => break,
                        Err(std_mpsc::TryRecvError::Disconnected) => {
                            break 'track TrackOutcome::Stopped
                        }
                    }
                }

                if paused {
                    std::thread::sleep(Duration::from_millis(20));
                    continue 'track;
                }

                let n = fill_samples(&mut source, &mut buf, volume, &mut eq, &mut meter);
                if n == 0 {
                    break 'track TrackOutcome::Ended;
                }
                if let Err(e) = out.write(&buf[..n]) {
                    eprintln!("audio write error: {e}");
                    break 'track TrackOutcome::Stopped;
                }
                frames_played += (n as u64) / ch;
                writes_since_status += 1;
                if writes_since_status >= 5 {
                    writes_since_status = 0;
                    set_position(&status, frames_played * 1000 / sr);
                }
            };

            if matches!(outcome, TrackOutcome::Ended) {
                out.drain();
            } else {
                out.discard();
            }

            // Repeat-one replays this index, so its audio has to survive —
            // otherwise the player would stall waiting for the prefetcher to
            // fetch a track it just finished. An explicit skip still moves
            // on: repeat-one governs what happens when a track runs out,
            // not what the listener asked for.
            let replaying = matches!(outcome, TrackOutcome::Ended) && repeat == REPEAT_ONE;

            // Free this track's audio now that it's done (or abandoned).
            if let Some(t) = queue.get_mut(current_index) {
                if !matches!(outcome, TrackOutcome::Requeued) && !replaying {
                    t.bytes = None;
                }
            }

            match outcome {
                TrackOutcome::Ended if replaying => pending_seek_ms = 0,
                TrackOutcome::Ended | TrackOutcome::Next => {
                    if shuffle {
                        // Any track in the queue, not the one that happens to
                        // sit next in it. queue.len() parks the player on the
                        // idle path, the same as running off the end.
                        current_index = next_shuffled(
                            queue.len(),
                            current_index,
                            &mut played,
                            repeat,
                        )
                        .unwrap_or(queue.len());
                    } else {
                        current_index += 1;
                        // Repeat-all wraps rather than falling off the end.
                        if repeat == REPEAT_ALL && !queue.is_empty() && current_index >= queue.len()
                        {
                            current_index = 0;
                        }
                    }
                }
                TrackOutcome::Previous => current_index = current_index.saturating_sub(1),
                TrackOutcome::JumpTo(i) => current_index = i,
                TrackOutcome::Stopped => {
                    queue.clear();
                    current_index = 0;
                    paused = false;
                }
                TrackOutcome::Requeued => {}
            }
            let idx = if current_index < queue.len() {
                Some(current_index)
            } else {
                None
            };
            set_status(&status, &queue, idx, paused, volume, &info);
        }
    });

    tx
}

const INDEX_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>RustAmp</title>
<!-- Inline so the UI still loads nothing from anywhere: an SVG data URI,
     with every # written %23 (a bare # would cut the URI short, and would
     also end the Rust raw string this page lives in). -->
<link rel="icon" type="image/svg+xml" href="data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20viewBox='0%200%2064%2064'%3E%3Crect%20width='64'%20height='64'%20rx='14'%20fill='%23161618'/%3E%3Ctext%20x='32'%20y='46'%20font-family='Segoe%20UI,system-ui,Helvetica,Arial,sans-serif'%20font-size='40'%20font-weight='800'%20text-anchor='middle'%20letter-spacing='-2'%3E%3Ctspan%20fill='%23f2f2f2'%3ER%3C/tspan%3E%3Ctspan%20fill='%23ff8c42'%3EA%3C/tspan%3E%3C/text%3E%3C/svg%3E">
<style>
  :root {
    --bg: #0b0b0d;
    --panel: #161618;
    --panel-2: #1f1f22;
    --text: #f2f2f2;
    --muted: #9a9aa0;
    --accent: #ff8c42;
    --accent-2: #ffb27a;
    --radius: 10px;
  }
  * { box-sizing: border-box; }
  html, body { height: 100%; margin: 0; }
  body {
    background: var(--bg);
    color: var(--text);
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Helvetica, Arial, sans-serif;
    display: flex; flex-direction: column;
  }
  header {
    display: flex; align-items: center; gap: 14px;
    padding: 14px 20px;
    background: linear-gradient(180deg, #121214, var(--bg));
    position: sticky; top: 0; z-index: 5;
  }
  .wordmark { font-weight: 800; letter-spacing: .5px; font-size: 18px;
              cursor: pointer; user-select: none; }
  .wordmark:hover span { color: var(--accent-2); }
  .wordmark span { color: var(--accent); }
  #crumbs { display: flex; gap: 6px; align-items: center; color: var(--muted); font-size: 14px;
            flex-wrap: wrap; white-space: nowrap; }
  #crumbs a { color: var(--muted); cursor: pointer; text-decoration: none; }
  #crumbs a:hover { color: var(--text); }
  #crumbs .sep { opacity: .5; }
  #crumbs .here { color: var(--text); }

  main { flex: 1; overflow-y: auto; padding: 8px 20px 120px; }

  .hero {
    display: flex; gap: 22px; align-items: flex-end; margin: 10px 0 22px;
  }
  .hero img {
    width: 180px; height: 180px; object-fit: cover; border-radius: var(--radius);
    box-shadow: 0 12px 40px rgba(0,0,0,.6); background: var(--panel-2);
  }
  .hero h1 { margin: 0 0 6px; font-size: 32px; }
  .hero .sub { color: var(--muted); }
  .hero .actions { margin-top: 14px; }
  .btn {
    background: var(--accent); color: #111; border: 0; border-radius: 999px;
    padding: 10px 18px; font-weight: 700; cursor: pointer; font-size: 14px;
  }
  .btn:hover { background: var(--accent-2); }

  .grid {
    display: grid; gap: 18px;
    grid-template-columns: repeat(auto-fill, minmax(150px, 1fr));
  }
  .card { cursor: pointer; }
  .card .art {
    width: 100%; aspect-ratio: 1; object-fit: cover;
    border-radius: var(--radius); background: var(--panel-2);
    transition: transform .15s ease;
  }
  .card.round .art { border-radius: 50%; }
  .card:hover .art { transform: scale(1.03); }
  .card .t { margin-top: 8px; font-weight: 600; font-size: 14px;
             white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .card .s { color: var(--muted); font-size: 12px;
             white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }

  .tracks { list-style: none; margin: 0; padding: 0; }
  .tracks li {
    display: grid; grid-template-columns: 36px 1fr auto; gap: 12px;
    align-items: center; padding: 10px 12px; border-radius: 8px; cursor: pointer;
  }
  .tracks li:hover { background: var(--panel); }
  .tracks li.now { color: var(--accent); }
  .tracks .n { color: var(--muted); text-align: right; font-variant-numeric: tabular-nums; }
  .tracks li.now .n { color: var(--accent); }
  .tracks .d { color: var(--muted); font-variant-numeric: tabular-nums; font-size: 13px; }

  .empty { color: var(--muted); padding: 40px 0; text-align: center; }
  .busy { color: var(--muted); padding: 12px 0; font-size: 14px; }

  /* Now playing view */
  #npv { display: none; }
  #npv.on { display: flex; gap: 40px; align-items: center; padding: 20px 0 40px; flex-wrap: wrap; }
  #npv .cover, #npv .cover img {
    width: 340px; height: 340px; border-radius: var(--radius); flex: none;
    box-shadow: 0 20px 60px rgba(0,0,0,.65); background: var(--panel-2);
  }
  #npv .cover img { display: block; object-fit: cover; box-shadow: none; }
  #npv .cover.ph { display: grid; place-items: center; font-size: 110px; color: #4a4a52; }
  /* A station favicon is often 32 or 64 pixels square. Blown up to the full
     cover it is a blurry mess, so show it at its own size, centred. */
  #npv .cover.station { display: grid; place-items: center; }
  #npv .cover.station img { width: auto; height: auto; max-width: 100%; max-height: 100%; }
  #npv .info { min-width: 0; flex: 1; }
  #npv .sub { color: var(--muted); font-size: 13px; letter-spacing: .12em; text-transform: uppercase; }
  #npv h1 { margin: 10px 0 14px; font-size: 40px; line-height: 1.1; }
  #npv .meta { font-size: 17px; margin-bottom: 6px; }
  #npv .meta a { color: var(--accent-2); cursor: pointer; text-decoration: none; }
  #npv .meta a:hover { text-decoration: underline; }
  #npv .meta .muted { color: var(--muted); }
  #npv .empty { color: var(--muted); }
  #npv .stars { display: flex; gap: 4px; margin: 16px 0 4px; }
  #npv .stars button {
    background: none; border: 0; padding: 0; cursor: pointer; line-height: 1;
    font-size: 26px; color: #4a4a52;
  }
  #npv .stars button.lit { color: var(--accent); }
  #npv .stars button.pre { color: var(--accent-2); }
  #npv .lyrics {
    margin-top: 22px; max-height: 260px; overflow-y: auto;
    border-top: 1px solid #2a2a2e; padding-top: 14px;
  }
  #npv .lyrics .ln { color: var(--muted); padding: 3px 0; font-size: 15px; }
  #npv .lyrics .ln.on { color: var(--text); font-weight: 600; }
  #npv .lyrics .by { color: #5a5a62; font-size: 12px; margin-top: 10px; }
  @media (max-width: 720px) {
    #npv.on { gap: 20px; }
    #npv .cover, #npv .cover img { width: 200px; height: 200px; }
    #npv h1 { font-size: 26px; }
  }

  /* Output visualization. A rolling stereo envelope -- left above the centre
     line, right below, newest column at the right edge. It sits outside the
     block that renderNowPlaying() rewrites, so a track change does not throw
     the trace away along with the markup around it. */
  #npvu { display: none; }
  #npvu.on { display: block; margin: 0 0 36px; }
  #npvu .head {
    display: flex; align-items: baseline; gap: 10px; margin-bottom: 8px;
    color: var(--muted); font-size: 12px; letter-spacing: .12em; text-transform: uppercase;
  }
  #npvu .head .sp { flex: 1; }
  #npvu .head .scale { color: #5a5a62; letter-spacing: .06em; }
  #npvu .db {
    color: var(--text); font-size: 14px; letter-spacing: 0; text-transform: none;
    font-variant-numeric: tabular-nums;
  }
  #npvu .clip {
    display: flex; align-items: center; gap: 6px; color: #5a5a62;
    transition: color 120ms linear;
  }
  #npvu .clip.on { color: #ff4d4d; }
  #npvu .wrap {
    position: relative; background: var(--panel); border-radius: var(--radius);
    padding: 10px 12px; overflow: hidden;
  }
  #npvu canvas { display: block; width: 100%; height: 150px; }
  #npvu .ch { position: absolute; left: 18px; color: #4a4a52; font-size: 11px; letter-spacing: .1em; }
  #npvu .ch.l { top: 12px; }
  #npvu .ch.r { bottom: 12px; }
  @media (max-width: 720px) {
    #npvu.on { margin-bottom: 24px; }
    #npvu canvas { height: 104px; }
  }

  /* Artwork placeholder, for items the library has no image for */
  .ph { display: grid; place-items: center; background: var(--panel-2); color: #4a4a52; }
  .art.ph { font-size: 38px; }
  .hero .ph {
    width: 180px; height: 180px; border-radius: var(--radius); font-size: 56px;
    box-shadow: 0 12px 40px rgba(0,0,0,.6); flex: none;
  }
  .qi .ph { width: 40px; height: 40px; border-radius: 4px; font-size: 18px; }

  /* Section view switcher */
  .viewbar { display: flex; align-items: center; gap: 10px; margin: 6px 0 18px; }
  .tabs { display: flex; gap: 6px; }
  .tab {
    background: var(--panel-2); color: var(--muted); border: 0; border-radius: 999px;
    padding: 7px 14px; font-size: 13px; cursor: pointer;
  }
  .tab:hover { color: var(--text); }
  .tab.on { background: var(--accent); color: #111; font-weight: 700; }
  .viewbar .btn { margin-left: auto; }

  /* Radio */
  .radiobar { display: flex; align-items: center; gap: 10px; margin: 0 0 14px; }
  .radiobar input {
    background: var(--panel-2); border: 1px solid #2a2a2e; color: var(--text);
    border-radius: 999px; padding: 8px 14px; font-size: 14px; width: 280px;
    max-width: 60vw; outline: none;
  }
  .radiobar input:focus { border-color: var(--accent); }
  .radiobar input::placeholder { color: var(--muted); }
  .radiobar .hint { color: var(--muted); font-size: 13px; }
  .tracks li.station .d { font-size: 12px; }
  .codec { cursor: help; border-bottom: 1px dotted #45454c; }
  .codec.warn { color: #d8a657; border-bottom-color: #6b5324; }
  .codec.bad { color: #cf7b7b; border-bottom-color: #6b3434; }
  .sicon { width: 36px; height: 36px; border-radius: 6px; object-fit: cover; }
  .sicon.ph { font-size: 18px; }
  /* Always drawn, not revealed on hover like .acts: a saved station has to
     read as saved at a glance, and on a phone there is no hover at all. */
  .fav {
    background: none; border: 0; padding: 0 4px; cursor: pointer;
    font-size: 16px; line-height: 1; color: var(--muted); opacity: .3;
  }
  .tracks li:hover .fav { opacity: .7; }
  .fav.on, .tracks li:hover .fav.on { color: var(--accent); opacity: 1; }
  .btn.ghost.on { color: var(--accent); border-color: var(--accent); }

  /* Search */
  #q {
    margin-left: auto; flex: none; width: 240px; max-width: 40vw;
    background: var(--panel-2); border: 1px solid #2a2a2e; color: var(--text);
    border-radius: 999px; padding: 8px 14px; font-size: 14px; outline: none;
  }
  #q:focus { border-color: var(--accent); }
  #q::placeholder { color: var(--muted); }
  h2.sec { font-size: 15px; color: var(--muted); font-weight: 600; margin: 24px 0 10px; }
  h2.sec:first-child { margin-top: 4px; }
  .tracks .sub2 { color: var(--muted); font-weight: 400; }

  /* Now playing bar */
  #np {
    position: fixed; left: 0; right: 0; bottom: 0; z-index: 10;
    background: rgba(22,22,24,.97); backdrop-filter: blur(12px);
    border-top: 1px solid #2a2a2e;
    display: grid; grid-template-columns: 1fr auto 1fr; align-items: center;
    gap: 16px; padding: 10px 20px;
  }
  #np .meta { display: flex; align-items: center; gap: 12px; min-width: 0; }
  #np .meta .cover {
    width: 56px; height: 56px; border-radius: 6px; flex: none;
    background: var(--panel-2); display: grid; place-items: center;
    color: #555; font-size: 22px; position: relative;
  }
  /* The placeholder glyph is a bare text node, so it is an anonymous grid
     item. Leaving the image in grid flow puts the two in separate rows and
     squashes the artwork into the lower half; take the image out of flow so
     it covers the tile instead. */
  #np .meta .cover img {
    position: absolute; inset: 0; width: 100%; height: 100%;
    border-radius: 6px; object-fit: cover; display: none;
  }
  #np .meta .cover.has-art img { display: block; }
  #np .meta .cover.has-art { color: transparent; }
  #np .meta .t { font-weight: 600; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  #np .meta .a { color: var(--muted); font-size: 13px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  #np .center { display: flex; flex-direction: column; align-items: center; gap: 6px; min-width: 320px; }
  #np .ctl { display: flex; align-items: center; gap: 18px; }
  /* Lit when the clamp has had to cut samples. Ten bands at +12 dB put a
     square wave about 9x over full scale, and the clamp hides all of it, so
     without this the only symptom of too much preamp is that it sounds bad.
     It is in two places: the visualization, and beside the preamp that
     usually causes it, since that drawer opens over any view. */
  .cliplamp {
    flex: none; width: 8px; height: 8px; border-radius: 50%; background: #333;
    transition: background 120ms linear, box-shadow 120ms linear;
  }
  .cliplamp.on { background: #ff4d4d; box-shadow: 0 0 8px #ff4d4d; }
  .ib {
    background: none; border: 0; color: var(--text); cursor: pointer; padding: 4px;
    display: inline-flex; align-items: center; justify-content: center;
  }
  .ib svg { width: 22px; height: 22px; fill: currentColor; }
  .ib.big { background: var(--text); color: #111; border-radius: 50%; width: 40px; height: 40px; }
  .ib.big svg { width: 20px; height: 20px; }
  .ib:hover { color: var(--accent-2); }
  .ib.big:hover { background: var(--accent-2); color: #111; }
  .prog { display: flex; align-items: center; gap: 10px; width: 100%; font-size: 12px; color: var(--muted); font-variant-numeric: tabular-nums; }
  .bar { flex: 1; height: 4px; background: #333; border-radius: 2px; position: relative; cursor: pointer; }
  .bar .fill { height: 100%; background: var(--accent); border-radius: 2px; width: 0%; }
  #np .right { display: flex; justify-content: flex-end; align-items: center; gap: 10px; }
  input[type=range] { accent-color: var(--accent); width: 110px; }
  .tracks li { grid-template-columns: 36px 1fr auto auto; }
  .tracks .acts { display: none; gap: 4px; }
  .tracks li:hover .acts { display: flex; }
  @media (hover: none) { .tracks .acts { display: flex; } }
  .mini {
    background: var(--panel-2); color: var(--text); border: 0; border-radius: 6px;
    padding: 4px 8px; font-size: 12px; cursor: pointer;
  }
  .mini:hover { background: var(--accent); color: #111; }
  .btn.ghost { background: transparent; color: var(--text); border: 1px solid #444; margin-left: 8px; }
  .btn.ghost:hover { border-color: var(--accent); color: var(--accent-2); background: transparent; }

  /* Queue drawer */
  #qd {
    position: fixed; top: 0; right: 0; bottom: var(--np-h, 92px); width: 360px; max-width: 100%;
    background: var(--panel); border-left: 1px solid #2a2a2e; z-index: 9;
    transform: translateX(100%); transition: transform .2s ease;
    display: flex; flex-direction: column;
  }
  #qd.open { transform: none; }
  #qd header { position: static; background: none; padding: 16px 18px; justify-content: space-between; }
  #qd h2 { margin: 0; font-size: 16px; }
  #qd .list { overflow-y: auto; flex: 1; padding: 0 8px 12px; }
  .qi {
    display: grid; grid-template-columns: 40px 1fr auto; gap: 10px; align-items: center;
    padding: 8px; border-radius: 8px; cursor: pointer;
  }
  .qi:hover { background: var(--panel-2); }
  .qi img { width: 40px; height: 40px; border-radius: 4px; object-fit: cover; background: var(--panel-2); }
  .qi .t { font-size: 14px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .qi .a { font-size: 12px; color: var(--muted); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .qi.now .t { color: var(--accent); }
  .qi .x { background: none; border: 0; color: var(--muted); cursor: pointer; font-size: 18px; padding: 4px 8px; }
  .qi .x:hover { color: var(--accent-2); }
  .ib.on { color: var(--accent); }

  /* Equalizer drawer */
  #eqd {
    position: fixed; top: 0; right: 0; bottom: var(--np-h, 92px); width: 360px; max-width: 100%;
    background: var(--panel); border-left: 1px solid #2a2a2e; z-index: 9;
    transform: translateX(100%); transition: transform .2s ease;
    display: flex; flex-direction: column;
  }
  #eqd.open { transform: none; }
  #eqd header { position: static; background: none; padding: 16px 18px; justify-content: space-between; }
  #eqd h2 { margin: 0; font-size: 16px; }
  #eqd .body { overflow-y: auto; flex: 1; padding: 0 16px 16px; }
  .eqtop { display: flex; align-items: center; gap: 12px; padding: 0 0 10px; }
  .eqtop label { display: flex; align-items: center; gap: 6px; font-size: 13px; cursor: pointer; }
  .eqtop .sp { flex: 1; }
  /* The bands, as a row of vertical faders. Laid out as a grid so the
     labels under them line up however many bands the daemon reports. */
  .eqrow { display: grid; grid-auto-flow: column; grid-auto-columns: 1fr; gap: 2px; }
  .eqb { display: flex; flex-direction: column; align-items: center; gap: 4px; }
  .eqb .hz { font-size: 10px; color: var(--muted); }
  .eqb .db { font-size: 10px; color: var(--muted); font-variant-numeric: tabular-nums; }
  .eqb.set .db { color: var(--accent); }
  /* A vertical range input: writing-mode is how it is done now, the
     appearance keyword is what older WebKit understands. Both are harmless
     where the other applies. */
  .eqb input[type=range] {
    writing-mode: vertical-lr; direction: rtl;
    -webkit-appearance: slider-vertical; appearance: slider-vertical;
    width: 20px; height: 130px; padding: 0; margin: 0;
  }
  .eqpre { display: flex; align-items: center; gap: 10px; padding: 14px 0 0; font-size: 13px; }
  .eqpre input[type=range] { flex: 1; }
  .eqpre .db { color: var(--muted); font-variant-numeric: tabular-nums; min-width: 56px; text-align: right; }
  .eqnote { font-size: 12px; color: var(--muted); line-height: 1.5; margin: 14px 0 0; }

  #toast {
    position: fixed; left: 50%; bottom: 110px; transform: translateX(-50%) translateY(20px);
    background: #3a1f1f; color: #ffd9d9; border: 1px solid #7a2e2e; border-radius: 8px;
    padding: 10px 14px; font-size: 13px; max-width: 80%; opacity: 0; transition: all .2s; z-index: 20;
  }
  #toast.show { opacity: 1; transform: translateX(-50%); }

  @media (max-width: 720px) {
    /* A three-level trail wrapped onto three lines and left the header 116px
       tall on a phone. One line that scrolls instead, pinned to the end so
       the page you are on is what shows. */
    #crumbs { flex-wrap: nowrap; overflow-x: auto; scrollbar-width: none; }
    #crumbs > * { flex: none; }
    #crumbs::-webkit-scrollbar { display: none; }
    #np { grid-template-columns: 1fr; }
    #qd, #eqd { bottom: var(--np-h, 150px); }
    #np .center { min-width: 0; }
    #np .right { display: none; }
    .hero { flex-direction: column; align-items: flex-start; }
  }
</style>
</head>
<body>
<header>
  <div class="wordmark" id="home" title="Back to the library">Rust<span>Amp</span></div>
  <nav id="crumbs"></nav>
  <input id="q" type="search" placeholder="Search" autocomplete="off" spellcheck="false"
         oninput="onSearchInput(this.value)"
         onkeydown="if(event.key==='Escape'){this.value='';onSearchInput('')}">
</header>

<main>
  <div id="npv"></div>
  <div id="npvu">
    <div class="head">
      <span>Output</span>
      <span class="sp"></span>
      <span class="scale">peak</span>
      <span class="db" id="vu-db">&#8722;&#8734; dB</span>
      <span class="clip" id="vu-clipbox" title="The clamp is cutting samples - lower the equalizer preamp">
        <span class="cliplamp" id="vu-clip"></span>Clip</span>
    </div>
    <div class="wrap" title="Peak envelope with the RMS level inside it. The lines mark &#8722;6 and &#8722;20 dB.">
      <span class="ch l">L</span><span class="ch r">R</span>
      <canvas id="vu-cv" aria-hidden="true"></canvas>
    </div>
  </div>
  <div id="hero"></div>
  <div id="content"></div>
</main>

<div id="qd">
  <header><h2>Up next</h2><button class="ib" onclick="toggleQueue()" title="Close"><svg viewBox="0 0 24 24"><path d="M18.3 5.7 12 12l6.3 6.3-1.4 1.4L10.6 13.4 4.3 19.7 2.9 18.3 9.2 12 2.9 5.7l1.4-1.4 6.3 6.3 6.3-6.3z"/></svg></button></header>
  <div class="list" id="qlist"></div>
</div>

<div id="eqd">
  <header><h2>Equalizer</h2><button class="ib" onclick="toggleEq()" title="Close"><svg viewBox="0 0 24 24"><path d="M18.3 5.7 12 12l6.3 6.3-1.4 1.4L10.6 13.4 4.3 19.7 2.9 18.3 9.2 12 2.9 5.7l1.4-1.4 6.3 6.3 6.3-6.3z"/></svg></button></header>
  <div class="body">
    <div class="eqtop">
      <label><input type="checkbox" id="eq-on"> On</label>
      <span class="sp"></span>
      <button class="mini" id="eq-flat">Flat</button>
    </div>
    <div class="eqrow" id="eq-bands"></div>
    <div class="eqpre">
      <span>Preamp</span>
      <input type="range" id="eq-pre" min="-12" max="12" step="0.5" value="0">
      <span class="db" id="eq-pre-db">0.0 dB</span>
      <span class="cliplamp" id="eq-clip" title="The clamp is cutting samples - cut the preamp"></span>
    </div>
    <p class="eqnote">Boosting bands can clip, which sounds like crackle on
      loud passages. Cut the preamp by about as much as the largest boost to
      make room for it.</p>
  </div>
</div>

<div id="np">
  <div class="meta">
    <div class="cover" id="np-cover">♫<img id="np-art" alt=""></div>
    <div style="min-width:0">
      <div class="t" id="np-title">Nothing playing</div>
      <div class="a" id="np-artist"></div>
    </div>
  </div>
  <div class="center">
    <div class="ctl">
      <button class="ib" id="sh-btn" onclick="toggleShuffle()" title="Shuffle">
        <svg viewBox="0 0 24 24"><path d="M17 3l4 4-4 4V8h-2.2l-2.3 3.2 2.3 3.2H17v-3l4 4-4 4v-3h-3.2l-2.6-3.6L8.6 16H3v-2h4.6l2.6-3.6L7.6 8H3V6h5.6l2.6 3.6L13.8 6H17V3z"/></svg>
      </button>
      <button class="ib" onclick="post('/api/prev')" title="Previous">
        <svg viewBox="0 0 24 24"><path d="M6 6h2v12H6zm3.5 6 8.5 6V6z"/></svg>
      </button>
      <button class="ib big" id="np-play" onclick="post('/api/playpause')" title="Play/Pause">
        <svg id="ic-play" viewBox="0 0 24 24"><path d="M8 5v14l11-7z"/></svg>
        <svg id="ic-pause" viewBox="0 0 24 24" style="display:none"><path d="M6 5h4v14H6zm8 0h4v14h-4z"/></svg>
      </button>
      <button class="ib" onclick="post('/api/skip')" title="Next">
        <svg viewBox="0 0 24 24"><path d="M16 6h2v12h-2zM6 18l8.5-6L6 6z"/></svg>
      </button>
      <button class="ib" id="npv-btn" onclick="toggleNowPlaying()" title="Now playing">
        <svg viewBox="0 0 24 24"><path d="M12 3v10.55A4 4 0 1 0 14 17V7h4V3h-6z"/></svg>
      </button>
      <button class="ib" id="rp-btn" onclick="cycleRepeat()" title="Repeat">
        <svg id="ic-rp" viewBox="0 0 24 24"><path d="M7 7h10v3l4-4-4-4v3H5v6h2V7zm10 10H7v-3l-4 4 4 4v-3h12v-6h-2v4z"/></svg>
        <svg id="ic-rp1" viewBox="0 0 24 24" style="display:none"><path d="M7 7h10v3l4-4-4-4v3H5v6h2V7zm10 10H7v-3l-4 4 4 4v-3h12v-6h-2v4zm-5-6h-1.5l-2 1v1.5l1.5-.7V16h2v-5z"/></svg>
      </button>
      <button class="ib" id="eqbtn" onclick="toggleEq()" title="Equalizer">
        <svg viewBox="0 0 24 24"><path d="M4 3h2v18H4zM10 3h2v18h-2zM16 3h2v18h-2zM2 7h6v3H2zM8 14h6v3H8zM14 10h6v3h-6z"/></svg>
      </button>
      <button class="ib" id="qbtn" onclick="toggleQueue()" title="Queue">
        <svg viewBox="0 0 24 24"><path d="M3 6h12v2H3zm0 5h12v2H3zm0 5h8v2H3zm14-6v6.3a2.5 2.5 0 1 0 2 2.45V12h3v-2h-5z"/></svg>
      </button>
    </div>
    <div class="prog">
      <span id="np-pos">0:00</span>
      <div class="bar" id="np-bar" onclick="seekClick(event)"><div class="fill" id="np-fill"></div></div>
      <span id="np-dur">0:00</span>
    </div>
  </div>
  <div class="right">
    <svg class="ib" viewBox="0 0 24 24" style="width:20px;height:20px;fill:var(--muted)"><path d="M3 9v6h4l5 5V4L7 9zm13.5 3A4.5 4.5 0 0 0 14 8v8a4.5 4.5 0 0 0 2.5-4z"/></svg>
    <input type="range" id="np-vol" min="0" max="100" value="100" oninput="setVol(this.value)">
    <button class="ib" onclick="post('/api/stop')" title="Stop">
      <svg viewBox="0 0 24 24"><path d="M6 6h12v12H6z"/></svg>
    </button>
  </div>
</div>

<script>
const $ = id => document.getElementById(id);
// Station artwork goes through us, never straight to the station's host:
// see /api/radio/icon.
const stationIcon = (url) => url ? `/api/radio/icon?url=${encodeURIComponent(url)}` : "";
const thumb = (path, size) => path ? `/api/thumb?path=${encodeURIComponent(path)}&size=${size||300}` : "";
// NowPlaying.art is a reference, not a URL: the one place that resolves it.
// Station logos go through the daemon's proxy and ignore the size; Plex art is
// resized by the server's photo transcoder, and asking for the size actually
// drawn is what keeps the transport bar off the 600px path (decision 21).
const artUrl = (a, px) => !a ? "" : a.kind === "station" ? stationIcon(a.path) : thumb(a.path, px);

// Throttled artwork loader: browsers allow ~6 connections per host, and a
// grid of 200 covers would otherwise starve the API calls behind them.
// Only images near the viewport are requested, at most 3 at a time.
const artQueue = []; let artActive = 0; const ART_MAX = 3;
const artObserver = new IntersectionObserver((entries) => {
  for (const en of entries) if (en.isIntersecting) { artObserver.unobserve(en.target); artQueue.push(en.target); }
  pumpArt();
}, { rootMargin: "200px" });
function pumpArt() {
  while (artActive < ART_MAX && artQueue.length) {
    const img = artQueue.shift();
    if (!img.isConnected) continue;
    artActive++;
    const done = () => { artActive--; pumpArt(); };
    img.onload = done;
    // A thumb the server no longer has would otherwise stay a broken icon.
    img.onerror = () => { artFailed(img); done(); };
    img.src = img.dataset.src;
  }
}
// Swaps a thumb the server could not give us for the same placeholder tile
// an item with no artwork at all gets. Eager images need this as much as lazy
// ones: a hero whose thumb 404s drew the browser's broken-image icon.
function artFailed(img) {
  const ph = document.createElement("div");
  ph.className = `${img.className} ph`;
  ph.innerHTML = "&#9835;";
  img.replaceWith(ph);
}
function lazyArt(root) {
  root.querySelectorAll("img[data-src]").forEach(img => artObserver.observe(img));
}
// An <img> whose src resolves to nothing draws the browser's broken-image
// icon, so anything the library has no artwork for gets a placeholder tile.
function art(path, size, cls, lazy) {
  const c = cls || "";
  if (!path) return `<div class="${c} ph">&#9835;</div>`;
  const src = thumb(path, size);
  return lazy
    ? `<img class="${c}" data-src="${src}">`
    : `<img class="${c}" src="${src}" alt="" onerror="artFailed(this)">`;
}
// A track's own artist when it has one; grandparentTitle is the *album*
// artist, which on a compilation reads "Various Artists".
const trackArtist = t => t.originalTitle || t.grandparentTitle || "";
const fmt = ms => { const s = Math.floor((ms||0)/1000); return `${Math.floor(s/60)}:${String(s%60).padStart(2,"0")}`; };
// Returns whether the server agreed, so a caller that is about to change
// what the page shows can wait and find out. Most callers fire and forget.
const post = async (url, body) => {
  try {
    const opt = { method: "POST" };
    if (body !== undefined) {
      opt.headers = { "Content-Type": "application/json" };
      opt.body = JSON.stringify(body);
    }
    const r = await fetch(url, opt);
    if (!r.ok) toast(`${r.status}: ${(await r.text()).slice(0, 200)}`);
    return r.ok;
  } catch (e) { toast(String(e)); return false; }
};
let toastTimer;
function toast(msg) {
  let t = $("toast");
  if (!t) { t = document.createElement("div"); t.id = "toast"; document.body.appendChild(t); }
  t.textContent = msg; t.classList.add("show");
  clearTimeout(toastTimer); toastTimer = setTimeout(() => t.classList.remove("show"), 5000);
}

// Listings run to megabytes and barely change within a session, so keep what
// we have already parsed. Walking back up the breadcrumbs should cost nothing.
const listings = new Map();
const LISTING_TTL = 5 * 60 * 1000;
async function listing(url) {
  const hit = listings.get(url);
  if (hit && Date.now() - hit.at < LISTING_TTL) return hit.data;
  const r = await fetch(url);
  // Surface what the server said. Parsing an error page as JSON used to throw
  // a SyntaxError that named neither the request nor the reason.
  if (!r.ok) throw new Error(`${r.status}: ${(await r.text()).slice(0, 200)}`);
  const data = await r.json();
  listings.set(url, { at: Date.now(), data });   // only successes are cached
  return data;
}

// Says "loading" only once the wait is long enough to notice, so a cached
// view doesn't flash it.
let busyTimer;
function setBusy(on) {
  clearTimeout(busyTimer);
  const existing = $("busy");
  if (!on) { if (existing) existing.remove(); return; }
  if (existing) return;
  busyTimer = setTimeout(() => {
    if ($("busy")) return;
    $("content").prepend(el(`<div class="busy" id="busy">Loading…</div>`));
  }, 150);
}

let path = [];            // breadcrumb stack: {label, load: () => Promise}
let currentAlbumKey = null;
let nowRatingKey = null;

function renderCrumbs() {
  const c = $("crumbs"); c.innerHTML = "";
  path.forEach((p, i) => {
    if (i) { const s = document.createElement("span"); s.className = "sep"; s.textContent = "›"; c.appendChild(s); }
    // The page you are already on is a span, not an anchor: as a link it
    // invited a click that reloaded the same view.
    const here = i === path.length - 1;
    const a = document.createElement(here ? "span" : "a");
    a.textContent = p.label;
    if (here) a.className = "here";
    else a.onclick = () => { path = path.slice(0, i + 1); renderCrumbs(); navId++; p.load(); };
    c.appendChild(a);
  });
  // No-op where the trail fits; keeps the current page in view where it does
  // not (see the narrow-screen rule above).
  c.scrollLeft = c.scrollWidth;
}
let navId = 0;
function go(label, load) { path.push({ label, load }); renderCrumbs(); navId++; return load(); }
// Any load that awaited past a newer navigation must not touch the page.
function stale(my) { return my !== navId; }

function setHero(html) { $("hero").innerHTML = html || ""; }

async function showSections() {
  const my = navId;
  setHero("");
  let items;
  setBusy(true);
  // This is the first thing the UI loads. Without a catch here a server that
  // cannot read the library left the page empty and said nothing.
  try { items = await listing("/api/sections"); }
  catch (e) { return toast(`Could not read the library — ${e.message || e}`); }
  finally { setBusy(false); }
  if (stale(my)) return;
  sectionCount = items.length;
  // With a single music library the old trail opened on "Library > Music",
  // two crumbs that never led anywhere else. Go straight in.
  if (items.length === 1) {
    sectionTitle = items[0].title;
    return showSection(items[0].key);
  }
  path = [{ label: "Libraries", load: showSections }];
  renderCrumbs();
  const g = document.createElement("div"); g.className = "grid";
  items.forEach(s => {
    const card = el(`<div class="card"><div class="art" style="display:grid;place-items:center;font-size:40px">♫</div><div class="t">${esc(s.title)}</div><div class="s">Music library</div></div>`);
    card.onclick = () => { sectionTitle = s.title; showSection(s.key); };
    g.appendChild(card);
  });
  swap(g);
}

// Which way into the library is showing. Kept outside the function so the
// breadcrumb returns you to the view you were in.
let sectionView = "artists";
// The trail names the view rather than the library: switching tabs is what
// moves you, and a crumb reading "Music" for all four of them described
// nothing. Radio is a place of its own and not part of the Plex library, so
// it never sits under a library crumb.
const VIEW_LABELS = { artists: "Artists", albums: "Albums", songs: "Songs", radio: "Radio" };
let sectionKey = null, sectionTitle = "", sectionCount = 1;

async function showSection(key, view) {
  if (view) sectionView = view;
  sectionKey = key;
  const my = ++navId;
  const load = { artists: sectionArtists, albums: sectionAlbums, songs: sectionSongs,
                 radio: sectionRadio }[sectionView];
  let body;
  setBusy(true);
  // Leave the previous view on screen while this loads, rather than blanking
  // it and showing nothing for seconds.
  try { body = await load(key); }
  catch (e) { setBusy(false); return toast(String(e)); }
  finally { setBusy(false); }
  if (stale(my)) return;
  setHero("");

  const bar = el(`<div class="viewbar"><div class="tabs">
      <button class="tab" data-v="artists">Artists</button>
      <button class="tab" data-v="albums">Albums</button>
      <button class="tab" data-v="songs">Songs</button>
      <button class="tab" data-v="radio">Radio</button>
    </div><button class="btn ghost">Shuffle everything</button></div>`);
  bar.querySelectorAll(".tab").forEach(b => {
    b.classList.toggle("on", b.dataset.v === sectionView);
    b.onclick = () => showSection(key, b.dataset.v);
  });
  const shuffleBtn = bar.querySelector(".btn");
  if (sectionView === "radio") shuffleBtn.remove();
  else shuffleBtn.onclick = () => post(`/api/shuffle-library/${key}`);

  // Rebuilt rather than pushed: a tab switch replaces the view crumb instead
  // of stacking another one. Set after the load, so a slow switch leaves the
  // old view *and* its trail in place rather than labelling the wrong page.
  const base = sectionCount > 1 && sectionView !== "radio"
    ? [{ label: "Libraries", load: showSections }]
    : [];
  path = base.concat([{ label: VIEW_LABELS[sectionView], load: () => showSection(key, sectionView) }]);
  renderCrumbs();

  const box = document.createElement("div");
  box.appendChild(bar); box.appendChild(body);
  swap(box);
  markNow();
}

async function sectionArtists(key) {
  const items = (await listing(`/api/sections/${key}`)).MediaContainer.Metadata || [];
  const g = document.createElement("div"); g.className = "grid";
  items.forEach(a => {
    // Genre rather than the type, which just said "artist" on every card.
    // PMS sends it on the section listing (excludeFields=summary keeps it),
    // and it is blank for artists that have none.
    const genre = ((a.Genre || [])[0] || {}).tag || "";
    const card = el(`<div class="card round">${art(a.thumb, 300, "art", true)}<div class="t">${esc(a.title)}</div><div class="s">${esc(genre)}</div></div>`);
    card.onclick = () => go(a.title, () => showArtist(a));
    g.appendChild(card);
  });
  return g;
}

async function sectionAlbums(key) {
  const items = (await listing(`/api/sections/${key}/albums`)).MediaContainer.Metadata || [];
  const g = document.createElement("div"); g.className = "grid";
  items.forEach(al => {
    const card = el(`<div class="card">${art(al.thumb, 300, "art", true)}<div class="t">${esc(al.title)}</div><div class="s">${esc(al.parentTitle || "")}</div></div>`);
    card.onclick = () => go(al.title, () => showAlbum(al));
    g.appendChild(card);
  });
  return g;
}

// What this player will actually do with a station's codec, which is not the
// same as whether the station is any good. Every case here was checked by
// decoding a real capture with the same Symphonia build the player uses:
// MP3, AAC, FLAC and Ogg Vorbis play; AAC+ plays only its AAC-LC core, so it
// arrives at half the sample rate and sometimes in mono; Opus and FLV do not
// decode at all. radio-browser labels both Vorbis and Opus "OGG", so the only
// way to tell them apart before playing is the stream URL.
function codecNote(st) {
  const c = (st.codec || "").toUpperCase();
  const looksOpus = /opus/i.test(`${st.url_resolved || ""} ${st.url || ""} ${st.name || ""}`);
  let cls = "", note;
  if (c === "MP3" || c === "AAC" || c === "FLAC") {
    note = `${c} plays as-is.`;
  } else if (c === "AAC+") {
    cls = "warn";
    note = "AAC+ (HE-AAC) plays, but only its AAC-LC core decodes: it arrives "
         + "at half the sample rate, sounds dull, and some stations come "
         + "through in mono.";
  } else if (c === "OGG") {
    cls = looksOpus ? "bad" : "warn";
    note = looksOpus
      ? "Ogg Opus will not play: there is no Opus decoder here."
      : "Ogg usually means Vorbis or FLAC, which play. If this one turns out "
        + "to be Opus it will not.";
  } else if (c === "FLV") {
    cls = "bad";
    note = "FLV will not play: it is not an audio stream format this player reads.";
  } else {
    cls = "warn";
    note = `${c || "An unlabelled codec"} has not been tested here; it may not play.`;
  }
  // Bitrate is about how it sounds, not whether it works, so it is a separate
  // sentence and only worth saying when it is low enough to hear.
  if (st.bitrate && st.bitrate <= 64 && cls !== "bad") {
    note += ` At ${st.bitrate} kbps, expect audible compression.`;
  }
  return [cls, note];
}

// Internet radio, from radio-browser.info. Station artwork is proxied through
// /api/radio/icon rather than loaded from the broadcaster; see that handler
// for why. Favorites live on the daemon, not in this browser: the player is
// driven from a phone as well as a laptop and both should see one list.
async function sectionRadio() {
  const box = document.createElement("div");
  const bar = el(`<div class="radiobar">
      <input type="search" placeholder="Search stations" autocomplete="off" spellcheck="false">
      <button class="btn ghost" id="favonly" title="Show saved stations">&#9733; Favorites</button>
      <span class="hint">most listened to, worldwide</span>
    </div>`);
  const list = document.createElement("div");
  box.appendChild(bar);
  box.appendChild(list);
  const input = bar.querySelector("input");
  const favBtn = bar.querySelector("button");
  const hint = bar.querySelector(".hint");

  // The saved records, newest first, plus their ids for drawing stars on any
  // list. Held here rather than re-fetched per render: every browse and
  // search needs to know which rows are starred.
  let favs = [], favSet = new Set(), showingFavs = false, lastQuery = "";

  const loadFavs = async () => {
    try {
      favs = await (await fetch("/api/radio/favorites")).json();
    } catch (e) {
      favs = [];
      toast("Could not read favorites: " + e);
    }
    favSet = new Set(favs.map(f => f.stationuuid));
  };

  const render = (stations, emptyMsg) => {
    list.innerHTML = "";
    if (!stations.length) {
      list.appendChild(el(`<div class="empty">${esc(emptyMsg)}</div>`));
      return;
    }
    const ul = document.createElement("ul");
    ul.className = "tracks";
    stations.forEach(st => {
      const bits = [st.codec, st.bitrate ? st.bitrate + "k" : ""].filter(Boolean).join(" ");
      const [cls, note] = codecNote(st);
      const icon = stationIcon(st.favicon);
      // Lazy, like the grids: a search can list 60 stations on 60 different
      // hosts, and most of them never come into view.
      const tile = icon
        ? `<img class="sicon" data-src="${esc(icon)}" alt="">`
        : `<div class="sicon ph">&#9835;</div>`;
      const li = el(`<li class="station">${tile}
        <span class="t">${esc(st.name)}<span class="sub2"> &mdash; <span class="codec ${cls}" title="${esc(note)}">${esc(bits)}</span></span></span>
        <span class="d">${esc(st.countrycode || "")}</span></li>`);
      li.onclick = () => post("/api/radio/play?uuid=" + encodeURIComponent(st.stationuuid)
        + "&name=" + encodeURIComponent(st.name)
        + "&favicon=" + encodeURIComponent(st.favicon || "")
        // Sent so the daemon can play this without radio-browser answering.
        // url_resolved is the one with playlists and redirects already
        // followed, but the API leaves it empty for some entries.
        + "&url=" + encodeURIComponent(st.url_resolved || st.url || ""));

      const star = el(`<button class="fav">&#9733;</button>`);
      const paintStar = () => {
        const on = favSet.has(st.stationuuid);
        star.classList.toggle("on", on);
        star.title = on ? "Remove from favorites" : "Save to favorites";
      };
      paintStar();
      star.onclick = async (ev) => {
        // Without this the row behind the star starts playing the station.
        ev.stopPropagation();
        const on = favSet.has(st.stationuuid);
        const ok = on
          ? await post("/api/radio/favorites/remove?uuid=" + encodeURIComponent(st.stationuuid))
          : await post("/api/radio/favorites/add", st);
        // Leave the star alone if the daemon refused, so what is drawn is
        // what was actually saved rather than what was asked for.
        if (!ok) return;
        favs = favs.filter(f => f.stationuuid !== st.stationuuid);
        if (on) favSet.delete(st.stationuuid);
        else { favSet.add(st.stationuuid); favs.unshift(st); }
        paintStar();
        // In the favorites view the row has just stopped belonging here.
        if (showingFavs) showFavorites();
      };
      li.insertBefore(star, li.querySelector(".d"));
      ul.appendChild(li);
    });
    list.appendChild(ul);
    // swap() only observes what is on screen when it runs; a later search
    // renders into a list that is already there.
    lazyArt(list);
  };

  const showFavorites = () => {
    showingFavs = true;
    favBtn.classList.add("on");
    hint.textContent = favs.length === 1 ? "1 favorite" : `${favs.length} favorites`;
    render(favs, "No favorites yet. Star a station to keep it here.");
  };

  const run = async (q) => {
    showingFavs = false;
    lastQuery = q;
    favBtn.classList.remove("on");
    list.innerHTML = "";
    list.appendChild(el(`<div class="busy">Loading&#8230;</div>`));
    hint.textContent = q ? `results for "${q}"` : "most listened to, worldwide";
    try {
      const url = q ? "/api/radio/search?q=" + encodeURIComponent(q) : "/api/radio/top";
      render(await (await fetch(url)).json(), "No stations found.");
    } catch (e) {
      list.innerHTML = "";
      toast(String(e));
    }
  };

  favBtn.onclick = async () => {
    if (showingFavs) return run(lastQuery);
    // Re-read rather than trust what this page last saw: the phone may have
    // starred something since.
    await loadFavs();
    showFavorites();
  };

  let timer;
  input.oninput = () => {
    clearTimeout(timer);
    const q = input.value.trim();
    timer = setTimeout(() => run(q.length >= 2 ? q : ""), 300);
  };

  await loadFavs();
  // Someone who has saved stations came to this tab for those, not for the
  // worldwide top 80.
  if (favs.length) showFavorites(); else await run("");
  return box;
}

async function sectionSongs(key) {
  const items = (await listing(`/api/sections/${key}/tracks`)).MediaContainer.Metadata || [];
  const ul = document.createElement("ul"); ul.className = "tracks";
  items.forEach(t => {
    const li = el(`<li data-rk="${t.ratingKey}"><span class="n">&#9834;</span>
      <span class="t">${esc(t.title)}<span class="sub2"> &mdash; ${esc(trackArtist(t))}</span></span>
      <span class="acts">
        <button class="mini" data-act="next" title="Play next">Next</button>
        <button class="mini" data-act="add" title="Add to queue">+</button>
      </span><span class="d">${fmt(t.duration)}</span></li>`);
    li.onclick = (e) => {
      const act = e.target.dataset && e.target.dataset.act;
      if (act === "next") { e.stopPropagation(); return post(`/api/queue/add?rating_key=${t.ratingKey}&next=1`); }
      if (act === "add")  { e.stopPropagation(); return post(`/api/queue/add?rating_key=${t.ratingKey}`); }
      post(`/api/play/${t.ratingKey}`);
    };
    ul.appendChild(li);
  });
  return ul;
}

async function showArtist(artist) {
  const my = navId;
  // An artist rating key seeds a play queue just like an album one does.
  setHero(`<div class="hero">${art(artist.thumb, 400, "", false)}<div>
    <div class="sub">Artist</div><h1>${esc(artist.title)}</h1>
    <div class="actions">
      <button class="btn" onclick="post('/api/play-album/${artist.ratingKey}')">&#9654; Play all</button>
      <button class="btn ghost" onclick="post('/api/play-album/${artist.ratingKey}?shuffle=1')">Shuffle</button>
    </div></div></div>`);
  const albums = (await listing(`/api/browse/${artist.ratingKey}`)).MediaContainer.Metadata || [];
  if (stale(my)) return;
  const g = document.createElement("div"); g.className = "grid";
  albums.forEach(al => {
    const card = el(`<div class="card">${art(al.thumb, 300, "art", true)}<div class="t">${esc(al.title)}</div><div class="s">${al.year || ""}</div></div>`);
    card.onclick = () => go(al.title, () => showAlbum(al));
    g.appendChild(card);
  });
  swap(g);
}

async function showAlbum(album) {
  const my = navId;
  currentAlbumKey = album.ratingKey;
  setHero(`<div class="hero">${art(album.thumb, 400, "", false)}<div>
    <div class="sub">${esc(album.parentTitle || "")}</div><h1>${esc(album.title)}</h1>
    <div class="sub">${album.year || ""}</div>
    <div class="actions">
      <button class="btn" onclick="post('/api/play-album/${album.ratingKey}')">▶ Play</button>
      <button class="btn ghost" onclick="post('/api/play-album/${album.ratingKey}?shuffle=1')">Shuffle</button>
      <button class="btn ghost" onclick="post('/api/queue/add?rating_key=${album.ratingKey}&next=1')">Play next</button>
      <button class="btn ghost" onclick="post('/api/queue/add?rating_key=${album.ratingKey}')">Add to queue</button>
    </div>
  </div></div>`);
  const tracks = (await listing(`/api/browse/${album.ratingKey}`)).MediaContainer.Metadata || [];
  if (stale(my)) return;
  const ul = document.createElement("ul"); ul.className = "tracks";
  tracks.forEach((t, i) => {
    const li = el(`<li data-rk="${t.ratingKey}"><span class="n">${t.index ?? i + 1}</span><span class="t">${esc(t.title)}</span>
      <span class="acts">
        <button class="mini" data-act="next" title="Play next">Next</button>
        <button class="mini" data-act="add" title="Add to queue">+</button>
      </span><span class="d">${fmt(t.duration)}</span></li>`);
    li.onclick = (e) => {
      const act = e.target.dataset && e.target.dataset.act;
      if (act === "next") { e.stopPropagation(); return post(`/api/queue/add?rating_key=${t.ratingKey}&next=1`); }
      if (act === "add")  { e.stopPropagation(); return post(`/api/queue/add?rating_key=${t.ratingKey}`); }
      post(`/api/play-album/${album.ratingKey}?start=${i}`);
    };
    ul.appendChild(li);
  });
  swap(ul);
  markNow();
}

function swap(node) {
  // Artwork queued for the view being replaced is dead weight; pumpArt skips
  // detached images but the queue would still be walked.
  artQueue.length = 0;
  const c = $("content"); c.innerHTML = ""; c.appendChild(node); lazyArt(c);
}
function el(html) { const t = document.createElement("template"); t.innerHTML = html.trim(); return t.content.firstChild; }
function esc(s) { return String(s ?? "").replace(/[&<>"]/g, c => ({"&":"&amp;","<":"&lt;",">":"&gt;",'"':"&quot;"}[c])); }
function markNow() {
  document.querySelectorAll(".tracks li").forEach(li => li.classList.toggle("now", li.dataset.rk === nowRatingKey));
}

// ---- search ----
let searchTimer, lastQuery = "", searching = false;

function onSearchInput(v) {
  clearTimeout(searchTimer);
  const q = v.trim();
  searchTimer = setTimeout(() => {
    if (q === lastQuery) return;
    lastQuery = q;
    // One character matches most of a library; wait for a second one.
    if (q.length < 2) {
      // Only pull the view back to the library if search is what put us here.
      if (searching) {
        searching = false;
        if (sectionKey) showSection(sectionKey, sectionView); else showSections();
      }
      return;
    }
    searching = true;
    showSearch(q);
  }, 250);
}

// Leaving search means going back where you were, with the box emptied.
function leaveSearch() {
  $("q").value = ""; lastQuery = ""; searching = false;
  return sectionKey ? showSection(sectionKey, sectionView) : showSections();
}

async function showSearch(q) {
  // Replace the crumb stack rather than pushing, so typing doesn't leave a
  // trail of one crumb per keystroke. Picking a result still pushes onto it.
  path = [
    { label: VIEW_LABELS[sectionView] || "Library", load: leaveSearch },
    { label: `Search "${q}"`, load: () => showSearch(q) },
  ];
  renderCrumbs();
  const my = ++navId;
  setHero("");
  let r;
  try {
    r = await (await fetch(`/api/search?q=${encodeURIComponent(q)}`)).json();
  } catch (e) { return toast(String(e)); }
  if (stale(my)) return;

  const box = document.createElement("div");
  const section = (label, node) => {
    const h = document.createElement("h2");
    h.className = "sec"; h.textContent = label;
    box.appendChild(h); box.appendChild(node);
  };
  const cards = (items, round, pick) => {
    const g = document.createElement("div"); g.className = "grid";
    items.forEach(a => {
      const sub = round ? "Artist" : esc(a.parentTitle || "") || (a.year || "");
      const card = el(`<div class="card${round ? " round" : ""}">${art(a.thumb, 300, "art", true)}<div class="t">${esc(a.title)}</div><div class="s">${sub}</div></div>`);
      card.onclick = () => pick(a);
      g.appendChild(card);
    });
    return g;
  };

  if (r.artists.length) section("Artists", cards(r.artists, true, a => go(a.title, () => showArtist(a))));
  if (r.albums.length) section("Albums", cards(r.albums, false, al => go(al.title, () => showAlbum(al))));
  if (r.tracks.length) {
    const ul = document.createElement("ul"); ul.className = "tracks";
    r.tracks.forEach(t => {
      const li = el(`<li data-rk="${t.ratingKey}"><span class="n">♪</span>
        <span class="t">${esc(t.title)}<span class="sub2"> — ${esc(trackArtist(t))}</span></span>
        <span class="acts">
          <button class="mini" data-act="next" title="Play next">Next</button>
          <button class="mini" data-act="add" title="Add to queue">+</button>
        </span><span class="d">${fmt(t.duration)}</span></li>`);
      li.onclick = (e) => {
        const act = e.target.dataset && e.target.dataset.act;
        if (act === "next") { e.stopPropagation(); return post(`/api/queue/add?rating_key=${t.ratingKey}&next=1`); }
        if (act === "add")  { e.stopPropagation(); return post(`/api/queue/add?rating_key=${t.ratingKey}`); }
        // A track rating key makes a one-item play queue server-side, the
        // same route album playback takes.
        post(`/api/play/${t.ratingKey}`);
      };
      ul.appendChild(li);
    });
    section("Tracks", ul);
  }
  if (!box.childNodes.length) box.innerHTML = `<div class="empty">No results for "${esc(q)}"</div>`;
  swap(box);
  markNow();
}

// ---- now playing ----
// A toggled view rather than a route: the library stays exactly where it was,
// so turning it off puts you back without re-navigating.
let npvOpen = false, npvSig = "";

function toggleNowPlaying() {
  npvOpen = !npvOpen;
  $("npv-btn").classList.toggle("on", npvOpen);
  $("npv").classList.toggle("on", npvOpen);
  $("npvu").classList.toggle("on", npvOpen);
  // Hide the library rather than discard it; nothing needs re-fetching.
  $("hero").style.display = npvOpen ? "none" : "";
  $("content").style.display = npvOpen ? "none" : "";
  npvSig = "";
  if (npvOpen) drawVu();
  renderNowPlaying();
}

// Leaves the now playing view and navigates, so the links actually go
// somewhere visible.
function npvGo(label, load) {
  if (npvOpen) toggleNowPlaying();
  go(label, load);
}

// The queue entry behind `now`, or null when something other than the Plex
// queue is playing. The one thing that really does differ between the modes:
// only a library track has a rating, lyrics, and an album and artist worth
// linking to.
function nowTrack() {
  const n = last && last.now;
  return n && n.source === "queue" ? last.queue[last.current_index] : null;
}

function renderNowPlaying() {
  if (!npvOpen) return;
  const box = $("npv");
  const n = last && last.now;
  const t = nowTrack();
  // Re-render only when what is playing changes; paint() runs four times a
  // second. A track is identified by its place in the queue rather than by
  // its text, since two tracks can share a title.
  const sig = !n ? ""
    : t ? `queue|${t.rating_key}|${t.play_queue_item_id}`
        : `${n.source}|${n.title}|${n.subtitle}`;
  if (sig === npvSig) {
    // Same track, but the rating can still have changed under us.
    if (t) renderStars(t);
    return;
  }
  npvSig = sig;
  if (!n) {
    box.innerHTML = '<div class="empty">Nothing playing.</div>';
    return;
  }

  box.innerHTML = "";
  // A station logo is a logo, not a cover, so it keeps its aspect ratio
  // instead of being cropped square. Either way, on failure the cover itself
  // becomes the placeholder rather than swapping in a differently sized
  // element -- plenty of the favicons radio-browser lists are dead links.
  const url = artUrl(n.art, 600);
  const station = !!n.art && n.art.kind === "station";
  const cover = el(`<div class="cover${station ? " station" : ""}">${url ? `<img src="${esc(url)}" alt="">` : "&#9835;"}</div>`);
  if (!url) cover.classList.add("ph");
  const img = cover.querySelector("img");
  if (img) img.onerror = () => { cover.classList.add("ph"); cover.innerHTML = "&#9835;"; };
  box.appendChild(cover);
  box.appendChild(el(`<div class="info">
    <div class="sub">${esc(n.label)}</div>
    <h1>${esc(n.title)}</h1>
    <div class="meta" id="npv-artist"></div>
    <div class="meta" id="npv-album"></div>
    <div class="stars" id="npv-stars"></div>
    <div class="lyrics" id="npv-lyrics" style="display:none"></div>
  </div>`));

  if (!t) {
    // Nothing to link to, and nothing to look up: what the mode gave us is
    // all there is.
    $("npv-artist").textContent = n.subtitle;
    if (n.detail) $("npv-album").textContent = n.detail;
    return;
  }

  // Only link where we know the rating key; otherwise show plain text rather
  // than a link that goes nowhere.
  const line = (host, label, name, rk, pick) => {
    if (!name) return;
    host.appendChild(el(`<span class="muted">${label} </span>`));
    if (rk) {
      const a = el(`<a>${esc(name)}</a>`);
      a.onclick = () => pick();
      host.appendChild(a);
    } else {
      host.appendChild(document.createTextNode(name));
    }
  };
  line($("npv-artist"), "by", t.artist, t.artist_rating_key,
       () => npvGo(t.artist, () => showArtist({
         ratingKey: t.artist_rating_key, title: t.artist, thumb: t.artist_thumb })));
  line($("npv-album"), "from", t.album, t.album_rating_key,
       () => npvGo(t.album, () => showAlbum({
         ratingKey: t.album_rating_key, title: t.album, thumb: t.thumb, parentTitle: t.artist })));
  renderStars(t);
  loadLyrics(t);
}

// Plex stores 0-10; five stars, so each is worth two.
function renderStars(t) {
  const box = $("npv-stars");
  if (!box) return;
  const filled = Math.round((t.user_rating || 0) / 2);
  if (box.dataset.filled === String(filled) && box.dataset.rk === t.rating_key) return;
  box.dataset.filled = String(filled); box.dataset.rk = t.rating_key;
  box.innerHTML = "";
  for (let n = 1; n <= 5; n++) {
    const b = el(`<button title="${n} star${n > 1 ? "s" : ""}">&#9733;</button>`);
    if (n <= filled) b.classList.add("lit");
    // Clicking the star you already have clears the rating, which is the only
    // way back to unrated.
    // -1 removes the rating; 0 would store an explicit zero instead.
    b.onclick = () => post(`/api/rate?rating_key=${encodeURIComponent(t.rating_key)}&rating=${n === filled ? -1 : n * 2}`);
    b.onmouseenter = () => [...box.children].forEach((c, i) => c.classList.toggle("pre", i < n));
    box.appendChild(b);
  }
  box.onmouseleave = () => [...box.children].forEach(c => c.classList.remove("pre"));
}

// Rows kept above the active lyric line, so the rest of the panel shows what
// is still to come.
const LYRIC_LEAD = 4;
let lyricsFor = null, lyricsData = null, lyricLine = -1;

async function loadLyrics(t) {
  const box = $("npv-lyrics");
  if (!box) return;
  lyricsFor = t.rating_key; lyricsData = null; lyricLine = -1;
  box.style.display = "none"; box.innerHTML = "";
  let r;
  try { r = await (await fetch(`/api/lyrics/${t.rating_key}`)).json(); } catch (e) { return; }
  // The track may have changed while that was in flight.
  if (lyricsFor !== t.rating_key || !r || !r.lines || !r.lines.length) return;
  lyricsData = r;
  r.lines.forEach((l, i) => {
    const d = el(`<div class="ln" data-i="${i}">${esc(l.text || "")}</div>`);
    if (r.timed && l.start_ms != null) d.onclick = () => post(`/api/seek?ms=${l.start_ms}`);
    box.appendChild(d);
  });
  if (r.provider) box.appendChild(el(`<div class="by">${esc(r.provider)}</div>`));
  box.style.display = "";
}

// Highlights the line matching playback position; timed lyrics only.
function syncLyrics() {
  if (!npvOpen || !lyricsData || !lyricsData.timed || !last) return;
  let pos = last.position_ms || 0;
  if (last.state === "playing") pos += Date.now() - lastAt;
  let idx = -1;
  for (let i = 0; i < lyricsData.lines.length; i++) {
    const st = lyricsData.lines[i].start_ms;
    if (st == null) continue;
    if (st <= pos) idx = i; else break;
  }
  if (idx === lyricLine) return;
  lyricLine = idx;
  const box = $("npv-lyrics");
  if (!box) return;
  const lines = [...box.querySelectorAll(".ln")];
  lines.forEach((d, i) => d.classList.toggle("on", i === idx));
  if (idx < 0 || !lines.length) return;
  // Hold the active line a fixed few rows down the panel. scrollIntoView with
  // "nearest" only moves the minimum distance, so the line creeps to the
  // bottom edge and stays pinned there with nothing upcoming visible below it.
  // Anchoring the line LYRIC_LEAD rows earlier to the top keeps the sung and
  // unsung sides of the panel in proportion.
  const anchor = lines[Math.max(0, idx - LYRIC_LEAD)];
  box.scrollTo({ top: anchor.offsetTop - lines[0].offsetTop, behavior: "smooth" });
}

// ---- queue drawer ----
let queueOpen = false, lastQueueSig = "";
// ---- equalizer ----
// The daemon owns the band list: the page draws one fader per band the
// status reports and only takes the labels from here, so a band added on
// that side shows up as a number rather than not at all.
const EQ_HZ = ["31", "62", "125", "250", "500", "1k", "2k", "4k", "8k", "16k"];
let eqOpen = false, eqBands = -1, eqTimer = 0;

function toggleEq() {
  eqOpen = !eqOpen;
  $("eqd").classList.toggle("open", eqOpen);
  $("eqbtn").classList.toggle("on", eqOpen);
  if (eqOpen) paintEq();
}

function buildEq(n) {
  const box = $("eq-bands");
  box.innerHTML = "";
  for (let i = 0; i < n; i++) {
    const b = el(`<div class="eqb">
        <span class="db">0.0</span>
        <input type="range" min="-12" max="12" step="0.5" value="0">
        <span class="hz">${EQ_HZ[i] || i + 1}</span>
      </div>`);
    b.querySelector("input").oninput = eqSend;
    box.appendChild(b);
  }
  eqBands = n;
}

const eqDb = v => ((+v > 0 ? "+" : "") + (+v).toFixed(1));

function eqLabels() {
  $("eq-pre-db").textContent = eqDb($("eq-pre").value) + " dB";
  $("eq-bands").querySelectorAll(".eqb").forEach(b => {
    const v = +b.querySelector("input").value;
    b.querySelector(".db").textContent = eqDb(v);
    b.classList.toggle("set", v !== 0);
  });
}

// Sends the whole curve, at most ten times a second while a fader moves.
// The daemon retunes its filters without restarting them, so an intermediate
// value that never gets sent costs nothing — but a request and a settings
// write per mousemove would. The timer reads the faders when it fires, so
// wherever the fader was left is what the daemon ends up with.
function eqSend() {
  eqLabels();
  if (eqTimer) return;
  eqTimer = setTimeout(() => { eqTimer = 0; post("/api/eq", eqRead()); }, 100);
}

function eqRead() {
  return {
    enabled: $("eq-on").checked,
    preamp_db: +$("eq-pre").value,
    bands: [...$("eq-bands").querySelectorAll("input")].map(i => +i.value),
  };
}

// Takes the daemon's version, except for a fader the user is holding:
// activeElement is what tells them apart, the same way the volume slider
// does it.
function paintEq() {
  if (!last || !last.eq) return;
  const eq = last.eq;
  if (eqBands !== eq.bands.length) buildEq(eq.bands.length);
  $("eq-on").checked = eq.enabled;
  if (document.activeElement !== $("eq-pre")) $("eq-pre").value = eq.preamp_db;
  const faders = $("eq-bands").querySelectorAll("input");
  eq.bands.forEach((g, i) => {
    if (faders[i] && document.activeElement !== faders[i]) faders[i].value = g;
  });
  eqLabels();
}

$("eq-on").onchange = eqSend;
$("eq-pre").oninput = eqSend;
$("eq-flat").onclick = () => {
  $("eq-pre").value = 0;
  $("eq-bands").querySelectorAll("input").forEach(i => { i.value = 0; });
  eqSend();
};

function toggleQueue() {
  queueOpen = !queueOpen;
  $("qd").classList.toggle("open", queueOpen);
  $("qbtn").classList.toggle("on", queueOpen);
  lastQueueSig = ""; renderQueue();
}
function renderQueue() {
  if (!last || !queueOpen) return;
  const sig = last.queue.map(t => t.play_queue_item_id ?? t.rating_key).join(",") + "|" + last.current_index;
  if (sig === lastQueueSig) return;
  lastQueueSig = sig;
  const box = $("qlist"); box.innerHTML = "";
  if (!last.queue.length) { box.innerHTML = '<div class="empty">Queue is empty</div>'; return; }
  last.queue.forEach((t, i) => {
    const row = el(`<div class="qi ${i === last.current_index ? "now" : ""}">
      ${art(t.thumb, 80, "", true)}
      <div style="min-width:0"><div class="t">${esc(t.title)}</div><div class="a">${esc(t.artist || "")}</div></div>
      <button class="x" title="Remove">×</button></div>`);
    row.onclick = () => post(`/api/skipto?i=${i}`);
    row.querySelector(".x").onclick = (e) => {
      e.stopPropagation();
      if (t.play_queue_item_id != null) post(`/api/queue/remove?item=${t.play_queue_item_id}`);
    };
    box.appendChild(row);
  });
  lazyArt(box);
  const now = box.querySelector(".qi.now");
  if (now) now.scrollIntoView({ block: "nearest" });
}

// ---- now playing ----
let last = null, lastAt = 0, dragging = false, npArtFailed = "", shownNotice = 0;
function seekClick(e) {
  const n = last && last.now;
  // A station has no earlier position to go back to and a Music Assistant
  // stream is the server's to position, so only a queue track says seekable.
  if (!n || !n.seekable) return;
  const r = $("np-bar").getBoundingClientRect();
  const frac = Math.min(1, Math.max(0, (e.clientX - r.left) / r.width));
  post(`/api/seek?ms=${Math.floor(frac * (n.duration_ms || 0))}`);
}
function setVol(v) { post(`/api/volume?v=${v}`); }

// Reads back from status rather than tracking it here — the phone can
// change it too.
function toggleShuffle() {
  if (!last) return;
  post(`/api/shuffle?v=${last.shuffle ? 0 : 1}`);
}
// off -> whole queue -> this track -> off
function cycleRepeat() {
  if (!last) return;
  post(`/api/repeat?v=${({ 0: 2, 2: 1, 1: 0 })[last.repeat || 0]}`);
}

function paint() {
  if (!last) return;
  // One shape for all three modes -- the Plex queue, a station, Music
  // Assistant -- derived by the daemon so that the precedence between them
  // lives in one place rather than being re-decided in every reader.
  const n = last.now;
  $("np-title").textContent = n ? n.title : "Nothing playing";
  // The label when there is no second line: a station that has not sent a
  // title yet, and a Music Assistant stream whose name is already the title,
  // both leave the subtitle empty -- and the bar has no kicker of its own, so
  // without this it would not say where the audio is coming from.
  $("np-artist").textContent = n ? (n.subtitle || n.label) : "";
  const art = n ? artUrl(n.art, 120) : "";
  const cover = $("np-cover");
  // Remembering the URL that failed matters: paint() runs four times a
  // second, and clearing a broken src without it would re-request the same
  // dead image forever.
  if (art && art !== npArtFailed) {
    if ($("np-art").getAttribute("src") !== art) $("np-art").src = art;
    cover.classList.add("has-art");
  } else {
    $("np-art").removeAttribute("src");
    cover.classList.remove("has-art");
  }
  const sounding = !!n && !n.paused;
  $("ic-play").style.display = sounding ? "none" : "";
  $("ic-pause").style.display = sounding ? "" : "none";
  // The daemon's position is a snapshot taken at `lastAt`. Only a queue track
  // advances between polls, and `live` is what says so -- a station and a
  // Music Assistant stream report no position at all.
  let pos = n ? n.position_ms : 0;
  if (n && n.live) pos += Date.now() - lastAt;
  const dur = n ? n.duration_ms : 0;
  if (dur) pos = Math.min(pos, dur);
  $("np-pos").textContent = fmt(pos);
  $("np-dur").textContent = fmt(dur);
  $("np-fill").style.width = dur ? `${(pos / dur) * 100}%` : "0%";
  const rp = last.repeat || 0;
  $("rp-btn").classList.toggle("on", rp !== 0);
  $("ic-rp").style.display = rp === 1 ? "none" : "";
  $("ic-rp1").style.display = rp === 1 ? "" : "none";
  $("sh-btn").classList.toggle("on", !!last.shuffle);
  renderNowPlaying();
  syncLyrics();
  const nt = nowTrack();
  const rk = nt ? nt.rating_key : null;
  if (rk !== nowRatingKey) { nowRatingKey = rk; markNow(); }
}

async function poll() {
  try {
    const gen = last ? last.generation : -1;
    const s = await (await fetch(`/api/status?gen=${gen}`)).json();
    if (s.unchanged) {
      Object.assign(last, { state: s.state, position_ms: s.position_ms, volume: s.volume });
      // `now` is derived from the full payload, which this reply is not, so
      // its position has to be carried forward by hand. Only a queue track
      // has one that moves -- it is also the only field that changes without
      // bumping `generation`, which is why this reply exists at all.
      if (last.now && last.now.source === "queue") last.now.position_ms = s.position_ms;
      lastAt = Date.now();
      return;
    }
    const firstStatus = !last;
    last = s; lastAt = Date.now();
    // Things the player thread discovered on its own: a station that will not
    // decode, or one that stopped sending. The id distinguishes a new message
    // from the same one still sitting in the status; whatever is already
    // there when the page opens is adopted silently, since a complaint from
    // before you arrived is history rather than news.
    if (s.notice && s.notice_id !== shownNotice) {
      shownNotice = s.notice_id;
      if (!firstStatus) toast(s.notice);
    }
    if (document.activeElement !== $("np-vol")) $("np-vol").value = s.volume;
    renderQueue();
    if (eqOpen) paintEq();
  } catch (e) {}
}

// ---------- Output meter ----------
//
// Its own poll, several times a second. /api/status runs at 1 Hz, and
// `generation` -- which is what lets that poll skip re-sending everything --
// also wakes every companion long-poll, so putting levels there would have
// each Plex controller on the LAN re-polling at meter rate for something
// none of them can draw.
//
// Self-scheduling rather than setInterval: on a weak link a fixed timer
// stacks requests behind each other, and the browser's ~6 connections per
// host are already shared with the artwork loader.
const VU_MS = 90;
// Three pixels of trace and one of gap. The gap is what makes it read as a
// meter rather than a smear, and it fixes how much history fits -- about
// thirteen seconds across a desktop window.
const VU_COL = 4;
let vuClips = -1, vuClipAt = 0;
// One entry per poll, newest last. Trimmed to the number of columns that fit,
// so a narrow window shows less history rather than squeezing more into it.
let vuHist = [];
let vuGrad = null, vuGradH = 0;

// Amplitude to height. Not linear -- a linear envelope spends nearly all of
// its travel in the top few dB and makes quiet music look like silence. Not
// the sixty-dB scale a bar meter wants either: over that range a brickwalled
// rock master sits in the top third and the trace draws as a solid slab. The
// 0.7 power is close to how loudness is heard -- sones go roughly as pressure
// to the 0.6 -- and it is what separates the peak envelope from the RMS
// inside it, which is what makes this read as a waveform rather than a block
// of colour. A sample at -60 dB still rounds up to one pixel, so the usable
// floor is where the bar's was.
const vuFrac = (x) => (x > 0 ? Math.min(1, Math.pow(x, 0.7)) : 0);

function vuCtx() {
  const cv = $("vu-cv"), box = cv.getBoundingClientRect();
  if (!box.width) return null;
  // Device pixels, not CSS pixels: a one-pixel graticule line drawn into a
  // stretched backing store comes out as a grey smudge on a phone or on a
  // scaled display.
  const dpr = window.devicePixelRatio || 1;
  const w = Math.round(box.width * dpr), h = Math.round(box.height * dpr);
  if (cv.width !== w || cv.height !== h) { cv.width = w; cv.height = h; vuGrad = null; }
  return { g: cv.getContext("2d"), w, h, dpr, px: Math.max(1, Math.round(dpr)) };
}

function drawVu() {
  const c = vuCtx();
  if (!c) return;
  const { g, w, h, dpr, px } = c;
  const col = Math.max(2, Math.round(VU_COL * dpr));
  const bar = Math.max(1, col - px);
  const cols = Math.max(1, Math.floor(w / col));
  if (vuHist.length > cols) vuHist.splice(0, vuHist.length - cols);
  const mid = Math.round(h / 2), span = mid - 2 * px;

  g.clearRect(0, 0, w, h);
  // The graticule and the centre line are drawn with nothing playing too: an
  // empty strip with a scale in it reads as a meter at rest, an empty box
  // reads as something that failed to load.
  g.fillStyle = "rgba(255,255,255,.055)";
  for (const dB of [-6, -20]) {
    const y = Math.round(vuFrac(Math.pow(10, dB / 20)) * span);
    g.fillRect(0, mid - y, w, px); g.fillRect(0, mid + y, w, px);
  }
  g.fillStyle = "rgba(255,255,255,.14)";
  g.fillRect(0, mid, w, px);

  if (!vuGrad || vuGradH !== h) {
    // Mirrored outward from the centre, so a height means a colour on both
    // halves -- the same thing the bar this replaced did along its length.
    // Built once per size; a gradient per column would be most of the cost.
    // Colours are rgb() rather than hex because the page is a Rust raw
    // string, and a quote followed by a hash closes it.
    vuGrad = g.createLinearGradient(0, mid - span, 0, mid + span);
    for (const [at, hue] of [[0, "rgb(255,77,77)"], [.18, "rgb(255,209,102)"],
                             [.44, "rgb(255,140,66)"], [.5, "rgb(150,70,28)"],
                             [.56, "rgb(255,140,66)"], [.82, "rgb(255,209,102)"],
                             [1, "rgb(255,77,77)"]]) vuGrad.addColorStop(at, hue);
    vuGradH = h;
  }

  // Two passes rather than one: the peak envelope translucent, the RMS inside
  // it solid -- the shape a waveform has, and the reason the two are legible
  // at once. One fillStyle and one alpha for the lot; switching either per
  // column is most of what a draw costs.
  g.fillStyle = vuGrad;
  for (const rms of [false, true]) {
    g.globalAlpha = rms ? 1 : .34;
    for (let i = 0; i < vuHist.length; i++) {
      const f = vuHist[i];
      // Newest at the right edge, so the trace grows in from the right and
      // then scrolls, instead of starting mid-strip and jumping when it fills.
      const x = w - (vuHist.length - i) * col;
      const up = Math.round(vuFrac(rms ? f.l : f.pl) * span);
      const dn = Math.round(vuFrac(rms ? f.r : f.pr) * span);
      if (up > 0) g.fillRect(x, mid - up, bar, up);
      if (dn > 0) g.fillRect(x, mid + px, bar, dn);
    }
  }
  g.globalAlpha = 1;
  // Where the clamp cut something, over the column it happened in. The lamp
  // says only that it is happening; this says when and for how long, which is
  // what separates a preamp that is a little high from one that is far too
  // high.
  g.fillStyle = "rgb(255,77,77)";
  for (let i = 0; i < vuHist.length; i++) {
    if (vuHist[i].clip) g.fillRect(w - (vuHist.length - i) * col, 0, bar, 2 * px);
  }
}

// Both lamps at once: the one in the visualization and the one beside the
// preamp, which is reachable from any view.
function vuLamp(on) {
  $("vu-clipbox").classList.toggle("on", on);
  $("vu-clip").classList.toggle("on", on);
  $("eq-clip").classList.toggle("on", on);
}

function paintVu(d) {
  // The count only rises, so any increase means the clamp cut something since
  // the last poll however slowly the page is polling. It starts at -1 so that
  // clipping from before the page opened is adopted in silence, the same way
  // a notice already waiting in the status is.
  const clipped = vuClips >= 0 && d.clips > vuClips;
  if (clipped) vuClipAt = Date.now();
  vuClips = d.clips;
  // Mono arrives in one bin; mirroring it keeps the trace symmetric rather
  // than drawing half a meter.
  const mono = d.channels === 1;
  vuHist.push({ l: d.rms[0], r: mono ? d.rms[0] : d.rms[1],
                pl: d.peak[0], pr: mono ? d.peak[0] : d.peak[1], clip: clipped });
  const pk = Math.max(d.peak[0], d.peak[1]);
  $("vu-db").textContent = pk > 0 ? (20 * Math.log10(pk)).toFixed(1) + " dB" : "\u2212\u221E dB";
  vuLamp(Date.now() - vuClipAt < 1200);
  drawVu();
}

// Polled only while something is drawing it: the now playing view, or the
// equalizer drawer's lamp. Eleven requests a second is real traffic on a weak
// link, and no other view has anywhere to put a level. `now` is what makes
// this one test rather than three: a station and a Music Assistant stream
// both report `state` as stopped on purpose (decisions 15 and 27), so asking
// `state` alone would stop metering the moment either started.
const vuWanted = () => !document.hidden && (npvOpen || eqOpen) &&
                       !!(last && last.now) && !last.now.paused;

async function vuLoop() {
  const on = vuWanted();
  if (on) {
    try { paintVu(await (await fetch("/api/levels")).json()); } catch (e) {}
  } else if (vuHist.length) {
    // The trace is of what is playing now, so it goes rather than standing
    // frozen at whatever the last frame happened to be.
    vuHist = [];
    $("vu-db").textContent = "\u2212\u221E dB";
    vuLamp(false);
    drawVu();
  }
  setTimeout(vuLoop, on ? VU_MS : 400);
}

// The drawers stop at the top of the transport bar, whose height depends on
// what is in it -- the meter changed it. Published as a custom property so
// those offsets follow the bar rather than being numbers to keep in step
// with it by hand.
const npHeight = () => document.documentElement.style.setProperty("--np-h", $("np").offsetHeight + "px");

// The footer artwork is a fixed element, so it gets its fallback once rather
// than through art(): a station logo that 404s, or a thumb PMS no longer has,
// would otherwise leave an empty frame where the placeholder should be.
$("np-art").onerror = () => {
  npArtFailed = $("np-art").getAttribute("src") || "";
  $("np-art").removeAttribute("src");
  $("np-cover").classList.remove("has-art");
};
$("home").onclick = () => { if (npvOpen) toggleNowPlaying(); leaveSearch(); };
showSections();
poll(); setInterval(poll, 1000); setInterval(paint, 250);
npHeight(); new ResizeObserver(npHeight).observe($("np"));
new ResizeObserver(() => { if (npvOpen) drawVu(); }).observe($("vu-cv"));
vuLoop();
</script>
</body>
</html>"#;

// ---------- Web server ----------

#[derive(Clone)]
struct AppState {
    client: reqwest::Client,
    server_url: String,
    server_machine_id: String,
    token: String,
    player_name: String,
    player_tx: std_mpsc::Sender<PlayerCmd>,
    status: SharedStatus,
    queue_serial: Arc<std::sync::atomic::AtomicU64>,
    thumb_cache: Arc<Mutex<ThumbCache>>,
    // Station artwork, kept apart from Plex artwork so one cannot evict the
    // other: a long radio session would otherwise push the library's covers
    // out of a cache the grids depend on.
    icon_cache: Arc<Mutex<ThumbCache>>,
    listing_cache: Arc<Mutex<ListingCache>>,
    // Server URL and token the *active queue* came from. A queue created by
    // a phone may live on a different address (and use a different token)
    // than our configured one, and edits/refreshes must keep using it.
    queue_source: Arc<Mutex<(String, String)>>,
    // What the user has chosen, mirrored to settings.json on every change.
    settings: Arc<Mutex<Settings>>,
    // The output meter, read by its own endpoint at its own rate. See
    // `Levels` for why it is not part of the status.
    levels: Arc<Levels>,
}

// Raw PMS JSON for library listings, cached briefly. Passing the bytes
// straight through avoids a serde round-trip per navigation on the Pi.
#[derive(Default)]
struct ListingCache {
    map: std::collections::HashMap<String, (std::time::Instant, Arc<Vec<u8>>)>,
}
impl ListingCache {
    const TTL: Duration = Duration::from_secs(300);
    fn get(&self, k: &str) -> Option<Arc<Vec<u8>>> {
        self.map
            .get(k)
            .filter(|(t, _)| t.elapsed() < Self::TTL)
            .map(|(_, b)| b.clone())
    }
    fn put(&mut self, k: String, bytes: Vec<u8>) -> Arc<Vec<u8>> {
        if self.map.len() > 200 {
            self.map.clear();
        }
        let b = Arc::new(bytes);
        self.map.insert(k, (std::time::Instant::now(), b.clone()));
        b
    }
}

// PMS attributes that none of the four listings render. Excluding them at
// the source is the only cut that also saves the hop *into* the player,
// which on a weak wireless link is half the wait: it takes the songs
// listing from 3.85 MB to 1.97 MB before it is sent twice.
//
// `excludeElements` is not the same lever and barely helps here — notably
// it will not drop `Image`, which is 35% of what survives this cut. That is
// what `project` is for.
const LISTING_EXCLUDE: &str = "summary,guid,parentGuid,grandparentGuid,art,grandparentArt,\
parentThumb,grandparentThumb,key,parentKey,grandparentKey,titleSort,addedAt,updatedAt,\
lastViewedAt,viewCount,skipCount,ratingCount,librarySectionID,librarySectionTitle,\
librarySectionUUID";

// The fields each view actually draws. Everything else PMS sends is dropped
// before the page ever sees it — measured on a 3473-track library, that is
// 1.97 MB down to 0.40 MB, and the player's link is the slow part.
//
// These lists are load-bearing in a quiet way: read a new field in the page
// without adding it here and it arrives undefined, which shows up as a blank
// label rather than an error. The matching reader is named beside each one.
const KEEP_ARTISTS: &[&str] = &["ratingKey", "title", "thumb", "Genre"]; // sectionArtists
const KEEP_ALBUMS: &[&str] = &["ratingKey", "title", "thumb", "parentTitle", "year"]; // sectionAlbums
const KEEP_TRACKS: &[&str] = &[
    "ratingKey",
    "title",
    "duration",
    "index",
    "originalTitle",
    "grandparentTitle",
]; // sectionSongs
// /api/browse serves an artist's albums *and* an album's tracks, so it needs
// both sets; showAlbum reads parentTitle off whichever card was clicked.
const KEEP_CHILDREN: &[&str] = &[
    "ratingKey",
    "title",
    "thumb",
    "parentTitle",
    "year",
    "duration",
    "index",
    "originalTitle",
    "grandparentTitle",
];

// Drops every field of every item that `keep` does not name. Returns None if
// the body is not the shape we expect, and the caller then passes PMS's bytes
// through untouched: a listing that is bigger than it needs to be is a great
// deal better than a library that will not open.
fn project_listing(bytes: &[u8], keep: &[&str]) -> Option<Vec<u8>> {
    let mut v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let items = v
        .get_mut("MediaContainer")?
        .get_mut("Metadata")?
        .as_array_mut()?;
    for item in items.iter_mut() {
        if let Some(obj) = item.as_object_mut() {
            obj.retain(|k, _| keep.contains(&k.as_str()));
        }
    }
    serde_json::to_vec(&v).ok()
}

async fn cached_listing(state: &AppState, path: &str, keep: &[&str]) -> axum::response::Response {
    if let Some(b) = state.listing_cache.lock().unwrap().get(path) {
        return ([("Content-Type", "application/json")], b.as_ref().clone()).into_response();
    }
    let url = format!("{}{}", state.server_url, path);
    let req = state.client.get(&url).header("X-Plex-Token", &state.token);
    match plex_headers(req).send().await {
        Ok(resp) if resp.status().is_success() => match resp.bytes().await {
            Ok(b) => {
                // Cache what we send, not what PMS sent, so the projection is
                // paid for once per listing rather than once per view.
                let slim = project_listing(&b, keep).unwrap_or_else(|| b.to_vec());
                let bytes = state.listing_cache.lock().unwrap().put(path.to_string(), slim);
                ([("Content-Type", "application/json")], bytes.as_ref().clone()).into_response()
            }
            Err(e) => err_response(e.into()),
        },
        Ok(resp) => {
            let status = resp.status();
            report_pms_failure("library listing", &status.to_string(), &url);
            let body = resp.text().await.unwrap_or_default();
            let body: String = body.trim().chars().take(200).collect();
            (
                StatusCode::BAD_GATEWAY,
                format!("PMS returned {status}: {body}"),
            )
                .into_response()
        }
        Err(e) => {
            let e = anyhow::Error::from(e);
            report_pms_failure("library listing", &format!("{e:#}"), &url);
            err_response(e)
        }
    }
}

// Small in-memory cache of transcoded artwork so the browser's grids don't
// hit PMS's transcoder on every visit. Bounded by entry count; oldest out.
struct ThumbCache {
    map: std::collections::HashMap<String, (String, Vec<u8>)>,
    order: std::collections::VecDeque<String>,
    bytes: usize,
    max_bytes: usize,
}
impl Default for ThumbCache {
    fn default() -> Self {
        Self::with_budget(32 * 1024 * 1024)
    }
}
impl ThumbCache {
    const MAX: usize = 600;
    fn with_budget(max_bytes: usize) -> Self {
        Self {
            map: Default::default(),
            order: Default::default(),
            bytes: 0,
            max_bytes,
        }
    }
    fn get(&self, k: &str) -> Option<(String, Vec<u8>)> {
        self.map.get(k).cloned()
    }
    fn put(&mut self, k: String, ct: String, bytes: Vec<u8>) {
        let len = bytes.len();
        match self.map.insert(k.clone(), (ct, bytes)) {
            Some((_, old)) => self.bytes -= old.len(),
            None => self.order.push_back(k),
        }
        self.bytes += len;
        // Counting entries does not bound memory on its own: measured against
        // radio-browser's top 40, station logos run from 1.5 KB to 900 KB,
        // where a 300px album thumbnail is always small. Oldest out.
        while self.order.len() > Self::MAX || self.bytes > self.max_bytes {
            match self.order.pop_front() {
                Some(old) => {
                    if let Some((_, b)) = self.map.remove(&old) {
                        self.bytes -= b.len();
                    }
                }
                None => break,
            }
        }
    }
}

impl AppState {
    fn next_serial(&self) -> u64 {
        self.queue_serial
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1
    }

    fn local_queue_info(&self) -> QueueInfo {
        let (protocol, address, port) = split_url(&self.server_url);
        QueueInfo {
            machine_identifier: self.server_machine_id.clone(),
            address,
            port,
            protocol,
            container_key: None,
            play_queue_id: None,
            play_queue_version: None,
        }
    }

}

// Everything PMS tells us about a queue it just handed back.
// `base` says where the queue lives; only the per-response fields come from
// `mc`. A caller that just created a queue on our own server passes
// local_queue_info(); an edit to an existing queue must pass that queue's
// current info, because a queue the phone built can live on a different
// server and the timeline has to keep pointing at it.
fn queue_info_from(base: QueueInfo, mc: &MetadataContainer) -> QueueInfo {
    let mut info = base;
    info.play_queue_id = mc.play_queue_id;
    info.play_queue_version = mc.play_queue_version;
    info.container_key = mc.play_queue_id.map(|id| format!("/playQueues/{id}"));
    info
}

// "http://192.168.1.50:32400" -> ("http", "192.168.1.50", 32400)
fn split_url(url: &str) -> (String, String, u16) {
    let (proto, rest) = url.split_once("://").unwrap_or(("http", url));
    let rest = rest.trim_end_matches('/');
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => (h.to_string(), p.parse().unwrap()),
        _ => (
            rest.to_string(),
            if proto == "https" { 443 } else { 80 },
        ),
    };
    (proto.to_string(), host, port)
}

fn to_queued(t: &Metadata) -> QueuedTrack {
    QueuedTrack {
        title: t.title.clone(),
        artist: t
            .original_title
            .clone()
            .or_else(|| t.grandparent_title.clone()),
        album: t.parent_title.clone(),
        key: t
            .key
            .clone()
            .unwrap_or_else(|| format!("/library/metadata/{}", t.rating_key)),
        rating_key: t.rating_key.clone(),
        album_rating_key: t.parent_rating_key.clone(),
        artist_rating_key: t.grandparent_rating_key.clone(),
        artist_thumb: t.grandparent_thumb.clone(),
        user_rating: t.user_rating,
        play_queue_item_id: t.play_queue_item_id,
        duration_ms: t.duration.unwrap_or(0),
        thumb: t.thumb.clone().or_else(|| t.parent_thumb.clone()),
        bytes: None,
    }
}

// Asks the Plex server to build a play queue for `rating_key` (an album,
// artist, or track). Plex controllers expect remote players to always be
// playing from a server-side queue — the phone app stops a player whose
// timeline has no playQueueID when it tries to inspect its queue.
async fn create_play_queue(
    state: &AppState,
    rating_key: &str,
    start_track_key: Option<&str>,
    shuffle: bool,
) -> anyhow::Result<(Vec<Metadata>, usize, QueueInfo)> {
    let uri = format!(
        "server://{}/com.plexapp.plugins.library/library/metadata/{}",
        state.server_machine_id, rating_key
    );
    create_play_queue_uri(state, &uri, start_track_key, shuffle).await
}

// A whole library section as a queue source, rather than one item. The same
// endpoint takes either; only the uri differs.
fn section_uri(state: &AppState, section_key: &str) -> String {
    format!(
        "server://{}/com.plexapp.plugins.library/library/sections/{}/all",
        state.server_machine_id, section_key
    )
}

async fn create_play_queue_uri(
    state: &AppState,
    uri: &str,
    start_track_key: Option<&str>,
    shuffle: bool,
) -> anyhow::Result<(Vec<Metadata>, usize, QueueInfo)> {
    let (server_url, token) = (state.server_url.clone(), state.token.clone());
    create_play_queue_on(state, &server_url, &token, uri, start_track_key, shuffle).await
}

async fn create_play_queue_on(
    state: &AppState,
    server_url: &str,
    token: &str,
    uri: &str,
    start_track_key: Option<&str>,
    shuffle: bool,
) -> anyhow::Result<(Vec<Metadata>, usize, QueueInfo)> {
    let mut url = format!(
        "{}/playQueues?type=audio&uri={}&continuous=0&repeat=0&shuffle={}&includeChapters=1&own=1",
        server_url,
        urlencoding::encode(uri),
        u8::from(shuffle)
    );
    if let Some(k) = start_track_key {
        url.push_str(&format!("&key={}", urlencoding::encode(k)));
    }
    let req = state.client.post(&url).header("X-Plex-Token", token);
    let resp = plex_headers(req).send().await?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("create play queue failed: {status} — {body}");
    }
    let r: MetadataResponse = resp.json().await?;
    let mut mc = r.media_container;
    // The POST answers with a window, not the queue.
    if is_windowed(&mc) {
        if let Some(id) = mc.play_queue_id {
            mc = fetch_full_queue(&state.client, server_url, token, id).await?;
        }
    }
    let start = mc
        .metadata
        .iter()
        .position(|m| {
            m.play_queue_item_id.is_some()
                && m.play_queue_item_id == mc.play_queue_selected_item_id
        })
        .unwrap_or(0);
    let info = queue_info_from(state.local_queue_info(), &mc);
    Ok((mc.metadata, start, info))
}

// Starts playing `tracks` from `start_index`: downloads that one track,
// hands the whole (titles-only) queue to the player, then runs a prefetcher
// that keeps exactly the current and next tracks' audio resident.
async fn start_queue(
    state: &AppState,
    server_url: String,
    token: String,
    tracks: Vec<Metadata>,
    start_index: usize,
    start_offset_ms: u64,
    info: QueueInfo,
    paused: bool,
) -> anyhow::Result<()> {
    if tracks.is_empty() {
        anyhow::bail!("no tracks to play");
    }
    let start_index = start_index.min(tracks.len() - 1);
    let serial = state.next_serial();
    *state.queue_source.lock().unwrap() = (server_url.clone(), token.clone());

    let first_bytes: Arc<[u8]> =
        fetch_track_bytes(&state.client, &server_url, &token, &tracks[start_index]).await?;

    let mut queued: Vec<QueuedTrack> = tracks.iter().map(to_queued).collect();
    queued[start_index].bytes = Some(first_bytes);

    state
        .player_tx
        .send(PlayerCmd::PlayQueue {
            serial,
            tracks: queued,
            start_index,
            start_offset_ms,
            info,
            paused,
        })
        .map_err(|_| anyhow::anyhow!("player thread is gone"))?;

    spawn_prefetcher(state, serial, server_url, token, tracks, [start_index].into_iter().collect());
    Ok(())
}

// Prefetcher: fetches whatever the player is stalled on, plus one track
// ahead, and exits once a newer queue (serial) replaces this one.
fn spawn_prefetcher(
    state: &AppState,
    serial: u64,
    server_url: String,
    token: String,
    tracks: Vec<Metadata>,
    mut fetched: std::collections::HashSet<usize>,
) {
    let client = state.client.clone();
    let player_tx = state.player_tx.clone();
    let status = state.status.clone();
    tokio::spawn(async move {
        // When each index was last *attempted*, successfully or not.
        let mut last_try: std::collections::HashMap<usize, std::time::Instant> =
            Default::default();
        loop {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let (cur, waiting, alive) = {
                let s = status.lock().unwrap();
                (s.current_index, s.waiting_for, s.queue_serial == serial)
            };
            if !alive {
                return;
            }
            let Some(cur) = cur else { return }; // stopped
            // No index is retried more often than this, whether the last
            // attempt succeeded or failed. Gating on success alone let a
            // failing fetch retry on every tick — three times a second, with
            // a log line each — for the rest of the current track.
            const RETRY_AFTER: Duration = Duration::from_secs(5);
            let now = std::time::Instant::now();
            let due = |last: Option<&std::time::Instant>| {
                last.map(|t| now.duration_since(*t) > RETRY_AFTER)
                    .unwrap_or(true)
            };
            let mut wanted: Vec<usize> = Vec::new();
            if let Some(w) = waiting {
                // The player is stalled on `w`. Refetch it, but not more
                // often than that — if it's already been sent and the player
                // just hasn't consumed it yet, hammering PMS only makes
                // things worse.
                if due(last_try.get(&w)) {
                    wanted.push(w);
                    fetched.remove(&w);
                }
            }
            if cur + 1 < tracks.len() && due(last_try.get(&(cur + 1))) {
                wanted.push(cur + 1);
            }
            for idx in wanted {
                if fetched.contains(&idx) || idx >= tracks.len() {
                    continue;
                }
                let track = &tracks[idx];
                last_try.insert(idx, std::time::Instant::now());
                match fetch_track_bytes(&client, &server_url, &token, track).await {
                    Ok(bytes) => {
                        let _ = player_tx.send(PlayerCmd::SetBytes(idx, bytes));
                        fetched.insert(idx);
                    }
                    // {e:#} for anyhow's source chain: a truncated body and a
                    // JSON parse failure both print as "error decoding
                    // response body" on their own.
                    Err(e) => eprintln!("prefetch failed for \"{}\": {e:#}", track.title),
                }
            }
        }
    });
}

// ---------- Playback reporting ----------
//
// PMS records nothing for a client that doesn't tell it what it's doing —
// no play counts, no last-played, no "continue listening", and nothing for
// Last.fm to scrobble. So mirror the player's state to /:/timeline: a ping
// when a track starts, a keepalive while it runs, and a final "stopped"
// carrying the position the track actually reached. That last report is
// what makes the play count stick, so it has to be accurate.

// A snapshot of what the player is on, in the shape /:/timeline wants.
#[derive(Clone)]
struct TimelineReport {
    rating_key: String,
    key: String,
    play_queue_item_id: Option<u64>,
    play_queue_id: Option<u64>,
    play_queue_version: Option<u64>,
    container_key: Option<String>,
    duration_ms: u64,
    position_ms: u64,
    state: String,
}

impl TimelineReport {
    // Identifies the queue entry rather than the track: the same track can
    // sit in a queue twice, and each listen is reported separately.
    fn item(&self) -> (Option<u64>, String) {
        (self.play_queue_item_id, self.rating_key.clone())
    }
}

fn current_report(status: &SharedStatus) -> Option<TimelineReport> {
    let s = status.lock().unwrap();
    let track = s.queue.get(s.current_index?)?;
    Some(TimelineReport {
        rating_key: track.rating_key.clone(),
        key: track.key.clone(),
        play_queue_item_id: track.play_queue_item_id,
        play_queue_id: s.info.play_queue_id,
        play_queue_version: s.info.play_queue_version,
        container_key: s.info.container_key.clone(),
        duration_ms: track.duration_ms,
        position_ms: s.position_ms,
        state: s.state.clone(),
    })
}

// Plex's own clients send this as a GET with everything in the query
// string; the response body is empty.
async fn post_timeline(
    client: &reqwest::Client,
    server_url: &str,
    token: &str,
    r: &TimelineReport,
) -> anyhow::Result<()> {
    // Position counts frames handed to the device, so at the end of a track
    // it can land a little past the duration PMS has on file. Clamp it —
    // reporting a time beyond the item's own duration is nonsense whatever
    // the server chooses to do with it.
    let time = if r.duration_ms > 0 {
        r.position_ms.min(r.duration_ms)
    } else {
        r.position_ms
    };
    let mut url = format!(
        "{server_url}/:/timeline?identifier=com.plexapp.plugins.library&ratingKey={}&key={}&state={}&time={time}&duration={}",
        urlencoding::encode(&r.rating_key),
        urlencoding::encode(&r.key),
        r.state,
        r.duration_ms,
    );
    // Tie the report to the play queue, not just the track: without this
    // the server sees an isolated item and loses the queue context that
    // "continue listening" is built from. Deliberately not sending
    // hasMDE=1, which Plexamp sets — we direct-play and never ask the
    // server for a playback decision, so claiming it would be a lie.
    if let Some(id) = r.play_queue_item_id {
        url.push_str(&format!("&playQueueItemID={id}"));
    }
    if let Some(id) = r.play_queue_id {
        url.push_str(&format!("&playQueueID={id}"));
    }
    if let Some(v) = r.play_queue_version {
        url.push_str(&format!("&playQueueVersion={v}"));
    }
    if let Some(ck) = &r.container_key {
        url.push_str(&format!("&containerKey={}", urlencoding::encode(ck)));
    }
    let req = client.get(&url).header("X-Plex-Token", token);
    let resp = plex_headers(req).send().await?;
    if !resp.status().is_success() {
        anyhow::bail!("{} for {}", resp.status(), redact(&url));
    }
    Ok(())
}

async fn send_report(
    client: &reqwest::Client,
    queue_source: &Arc<Mutex<(String, String)>>,
    r: &TimelineReport,
    failing: &mut bool,
) {
    // Report to the server the queue came from: one started by the phone
    // may live on a different address, under a different token, and that's
    // where the item being played lives too.
    let (server_url, token) = queue_source.lock().unwrap().clone();
    match post_timeline(client, &server_url, &token, r).await {
        Ok(()) => *failing = false,
        Err(e) => {
            // Once per outage — otherwise a server that's down produces a
            // line every keepalive. Reporting never affects playback.
            if !*failing {
                *failing = true;
                eprintln!("playback reporting to {server_url} failed: {e}");
            }
        }
    }
}

// Watches SharedStatus and reports transitions to PMS. Runs as its own task
// so a slow or unreachable server can't stall the player or a web handler.
fn spawn_timeline_reporter(state: &AppState) {
    let client = state.client.clone();
    let status = state.status.clone();
    let queue_source = state.queue_source.clone();

    tokio::spawn(async move {
        // PMS expires a session it hasn't heard from and drops it out of
        // "continue listening" with it; Plex's clients ping every 10s.
        const KEEPALIVE: Duration = Duration::from_secs(10);

        // The most recent snapshot, kept so a track that ends can be closed
        // out at the position it reached rather than the one carried by the
        // last keepalive, which may be up to KEEPALIVE stale.
        let mut seen: Option<TimelineReport> = None;
        let mut sent_item: Option<(Option<u64>, String)> = None;
        let mut sent_state = String::new();
        let mut sent_at = std::time::Instant::now();
        let mut failing = false;

        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let current = current_report(&status);

            // The track advanced, was replaced, or playback ended: close
            // out the one we were reporting before announcing anything new.
            if let Some(prev) = &seen {
                let prev_item = prev.item();
                let gone = current.as_ref().map(|c| c.item()) != Some(prev_item.clone());
                if gone && sent_item.as_ref() == Some(&prev_item) {
                    let mut end = prev.clone();
                    end.state = "stopped".to_string();
                    send_report(&client, &queue_source, &end, &mut failing).await;
                    sent_item = None;
                    sent_state.clear();
                }
            }

            if let Some(c) = &current {
                let due = sent_item.as_ref() != Some(&c.item())
                    || sent_state != c.state
                    || sent_at.elapsed() >= KEEPALIVE;
                if due {
                    send_report(&client, &queue_source, c, &mut failing).await;
                    sent_item = Some(c.item());
                    sent_state = c.state.clone();
                    sent_at = std::time::Instant::now();
                }
            }

            seen = current;
        }
    });
}

// Pushes an edited play queue (as returned by the PMS queue API) into the
// player and restarts prefetching for the new track order.
fn apply_queue_edit(state: &AppState, mc: MetadataContainer) {
    let serial = state.next_serial();
    // Keep the queue where it already is. Rebuilding this from our configured
    // server repoints the timeline at the wrong machine for any queue the
    // phone created, and a controller that cannot reconcile its queue stops
    // the player (decision 2).
    let base = {
        let s = state.status.lock().unwrap();
        if s.info.machine_identifier.is_empty() {
            state.local_queue_info()
        } else {
            s.info.clone()
        }
    };
    let info = queue_info_from(base, &mc);
    let (src_url, src_token) = state.queue_source.lock().unwrap().clone();
    let queued: Vec<QueuedTrack> = mc.metadata.iter().map(to_queued).collect();
    let _ = state.player_tx.send(PlayerCmd::ReplaceQueue {
        serial,
        tracks: queued,
        info,
    });
    spawn_prefetcher(state, serial, src_url, src_token, mc.metadata, Default::default());
}

async fn queue_request(
    state: &AppState,
    method: reqwest::Method,
    url: &str,
) -> anyhow::Result<MetadataContainer> {
    let token = state.queue_source.lock().unwrap().1.clone();
    let req = state.client.request(method, url).header("X-Plex-Token", token);
    let resp = plex_headers(req).send().await?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!("queue edit failed: {status} — {body}");
    }
    let r: MetadataResponse = serde_json::from_str(&body)?;
    Ok(r.media_container)
}


// POST /api/queue/add?rating_key=X[&next=1] — add an album/track to the
// current queue (or start a new one if nothing is queued).
async fn queue_add_handler(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<Params>,
) -> axum::response::Response {
    let Some(rk) = params.get("rating_key") else {
        return (StatusCode::BAD_REQUEST, "missing rating_key").into_response();
    };
    let next = params.get("next").map(|v| v == "1").unwrap_or(false);
    let pq_id = state.status.lock().unwrap().info.play_queue_id;

    let Some(pq_id) = pq_id else {
        // Nothing queued yet: create and play.
        return match create_play_queue(&state, rk, None, false).await {
            Ok((tracks, start, info)) => match start_queue(
                &state,
                state.server_url.clone(),
                state.token.clone(),
                tracks,
                start,
                0,
                info,
                false,
            )
            .await
            {
                Ok(()) => StatusCode::OK.into_response(),
                Err(e) => err_response(e),
            },
            Err(e) => err_response(e),
        };
    };

    let queue_server = state.queue_source.lock().unwrap().0.clone();
    let url = format!(
        "{}/playQueues/{pq_id}?uri={}&includeChapters=1&own=1{}",
        queue_server,
        urlencoding::encode(&format!(
            "server://{}/com.plexapp.plugins.library/library/metadata/{}",
            state.server_machine_id, rk
        )),
        if next { "&next=1" } else { "" }
    );
    match queue_request(&state, reqwest::Method::PUT, &url).await {
        Ok(mc) => apply_edit_response(&state, mc).await,
        Err(e) => err_response(e),
    }
}

// POST /api/queue/remove?item=<playQueueItemID>
async fn queue_remove_handler(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<Params>,
) -> axum::response::Response {
    let Some(item) = params.get("item") else {
        return (StatusCode::BAD_REQUEST, "missing item").into_response();
    };
    let pq_id = state.status.lock().unwrap().info.play_queue_id;
    let Some(pq_id) = pq_id else {
        return (StatusCode::CONFLICT, "no active queue").into_response();
    };
    let queue_server = state.queue_source.lock().unwrap().0.clone();
    let url = format!("{queue_server}/playQueues/{pq_id}/items/{item}?includeChapters=1&own=1");
    match queue_request(&state, reqwest::Method::DELETE, &url).await {
        Ok(mc) => apply_edit_response(&state, mc).await,
        Err(e) => err_response(e),
    }
}

// A queue edit answers with a window rather than the queue, so read the whole
// thing back before handing it to the player.
async fn apply_edit_response(
    state: &AppState,
    mc: MetadataContainer,
) -> axum::response::Response {
    let mc = match mc.play_queue_id.filter(|_| is_windowed(&mc)) {
        Some(id) => {
            let (server_url, token) = state.queue_source.lock().unwrap().clone();
            match fetch_full_queue(&state.client, &server_url, &token, id).await {
                Ok(full) => full,
                Err(e) => return err_response(e),
            }
        }
        None => mc,
    };
    apply_queue_edit(state, mc);
    StatusCode::OK.into_response()
}

fn err_response(e: anyhow::Error) -> axum::response::Response {
    // {e:#}, not to_string(): the web UI shows this text verbatim, and
    // "error sending request for url (http://host:32400/...)" on its own does
    // not say whether that was DNS, a refused connection or a timeout. The
    // source chain is the whole diagnosis.
    (StatusCode::BAD_GATEWAY, format!("{e:#}")).into_response()
}

// ---- Browser UI API ----

async fn index_handler() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn sections_handler(State(state): State<AppState>) -> impl IntoResponse {
    match fetch_sections(&state.client, &state.server_url, &state.token).await {
        Ok(sections) => {
            let music: Vec<Directory> =
                sections.into_iter().filter(|d| d.kind == "artist").collect();
            Json(music).into_response()
        }
        Err(e) => err_response(e),
    }
}

// These return PMS's own MediaContainer JSON (the browser reads
// .MediaContainer.Metadata), cached for a few minutes.
// excludeFields=summary is worth ~10x here: artist biographies are the bulk of
// this payload (3.2MB of 3.6MB on a 589-artist library) and nothing displays
// them. Measured against PMS 1.43.4.
async fn section_items_handler(
    State(state): State<AppState>,
    Path(section_key): Path<String>,
) -> axum::response::Response {
    cached_listing(
        &state,
        &format!("/library/sections/{section_key}/all?excludeFields={LISTING_EXCLUDE}"),
        KEEP_ARTISTS,
    )
    .await
}

// Flat listings across the whole section, sorted by title, for browsing by
// album name or song title rather than drilling through artists.
//
// sort=title, not titleSort: the latter is what Plex's own UIs use but it comes
// back in an order that is not alphabetical by anything we display, which looks
// broken in a flat A-Z list. excludeFields=summary halves the album payload;
// tracks carry no summaries so it changes nothing there.
async fn section_albums_handler(
    State(state): State<AppState>,
    Path(section_key): Path<String>,
) -> axum::response::Response {
    cached_listing(
        &state,
        &format!(
            "/library/sections/{section_key}/all?type=9&sort=title&excludeFields={LISTING_EXCLUDE}"
        ),
        KEEP_ALBUMS,
    )
    .await
}

async fn section_tracks_handler(
    State(state): State<AppState>,
    Path(section_key): Path<String>,
) -> axum::response::Response {
    cached_listing(
        &state,
        // excludeElements=Media drops about a fifth of this payload. The song
        // list shows title, artist and duration, and plays through
        // /api/play/{ratingKey}, which builds the queue server-side - the
        // part keys are never read here.
        &format!(
            "/library/sections/{section_key}/all?type=10&sort=title&excludeElements=Media\
&excludeFields={LISTING_EXCLUDE}"
        ),
        KEEP_TRACKS,
    )
    .await
}

async fn browse_handler(
    State(state): State<AppState>,
    Path(rating_key): Path<String>,
) -> axum::response::Response {
    cached_listing(
        &state,
        &format!("/library/metadata/{rating_key}/children?excludeFields={LISTING_EXCLUDE}"),
        KEEP_CHILDREN,
    )
    .await
}

// Grouped the way the UI renders it, so the browser doesn't have to walk
// the Hub structure itself.
#[derive(Serialize, Default)]
struct SearchResults {
    artists: Vec<Metadata>,
    albums: Vec<Metadata>,
    tracks: Vec<Metadata>,
}

// GET /api/search?q= — deliberately not run through ListingCache: every
// keystroke is a distinct query, and 200 of them would evict the browse
// listings that cache exists to keep off the Pi's network path.
async fn search_handler(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<Params>,
) -> axum::response::Response {
    let q = params.get("q").map(|s| s.trim()).unwrap_or("");
    if q.is_empty() {
        return Json(SearchResults::default()).into_response();
    }
    // excludeFields=summary drops the long description blobs we never show.
    // Collections are left out because the UI has nowhere to put them.
    let url = format!(
        "{}/hubs/search?query={}&excludeFields=summary&limit=24&includeCollections=0",
        state.server_url,
        urlencoding::encode(q)
    );
    let r: HubsResponse = match plex_get_json(&state.client, &url, &state.token).await {
        Ok(r) => r,
        Err(e) => return err_response(e),
    };
    let mut out = SearchResults::default();
    for hub in r.media_container.hub {
        // An unscoped search covers every library on the server, so hubs for
        // movies, shows and the rest come back too; keep the three the
        // player can actually do something with.
        let bucket = match hub.kind.as_str() {
            "artist" => &mut out.artists,
            "album" => &mut out.albums,
            "track" => &mut out.tracks,
            _ => continue,
        };
        bucket.extend(hub.metadata);
    }
    Json(out).into_response()
}

async fn play_handler(
    State(state): State<AppState>,
    Path(rating_key): Path<String>,
) -> impl IntoResponse {
    let (tracks, start, info) = match create_play_queue(&state, &rating_key, None, false).await {
        Ok(v) => v,
        Err(e) => return err_response(e),
    };
    match start_queue(
        &state,
        state.server_url.clone(),
        state.token.clone(),
        tracks,
        start,
        0,
        info,
        false,
    )
    .await
    {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => err_response(e),
    }
}

async fn play_album_handler(
    State(state): State<AppState>,
    Path(rating_key): Path<String>,
    axum::extract::Query(params): axum::extract::Query<Params>,
) -> impl IntoResponse {
    // Shuffle play: a one-off shuffled queue built by the server, distinct
    // from shuffle mode. The order is baked into the queue, so the phone and
    // the web UI both see exactly what will play, and it starts from the top
    // rather than from any particular track.
    let shuffle = params.get("shuffle").map(|v| v == "1").unwrap_or(false);
    if shuffle {
        // Leaving shuffle mode on as well would re-randomise a queue that is
        // already in the order the listener asked for.
        let _ = state.player_tx.send(PlayerCmd::SetShuffle(false));
    }

    // `start` is an index into the album's track list; the play queue API
    // wants the starting track's key instead, so resolve it first. A shuffled
    // queue has no meaningful starting track.
    let start_key = match params.get("start").and_then(|v| v.parse::<usize>().ok()) {
        Some(i) if i > 0 && !shuffle => {
            match fetch_children(&state.client, &state.server_url, &state.token, &rating_key).await
            {
                Ok(t) => t.get(i).and_then(|m| m.key.clone()),
                Err(e) => return err_response(e),
            }
        }
        _ => None,
    };
    let (tracks, start, info) =
        match create_play_queue(&state, &rating_key, start_key.as_deref(), shuffle).await {
            Ok(v) => v,
            Err(e) => return err_response(e),
        };
    match start_queue(
        &state,
        state.server_url.clone(),
        state.token.clone(),
        tracks,
        start,
        0,
        info,
        false,
    )
    .await
    {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => err_response(e),
    }
}

fn send_cmd(state: &AppState, cmd: PlayerCmd) -> StatusCode {
    let _ = state.player_tx.send(cmd);
    StatusCode::OK
}

async fn pause_handler(State(state): State<AppState>) -> StatusCode {
    send_cmd(&state, PlayerCmd::Pause)
}
async fn resume_handler(State(state): State<AppState>) -> StatusCode {
    send_cmd(&state, PlayerCmd::Resume)
}
async fn skip_handler(State(state): State<AppState>) -> StatusCode {
    send_cmd(&state, PlayerCmd::SkipOne)
}
async fn stop_handler(State(state): State<AppState>) -> StatusCode {
    send_cmd(&state, PlayerCmd::Stop)
}

async fn playpause_handler(State(state): State<AppState>) -> StatusCode {
    send_cmd(&state, PlayerCmd::PlayPause)
}
async fn prev_handler(State(state): State<AppState>) -> StatusCode {
    send_cmd(&state, PlayerCmd::SkipPrevious)
}
async fn seek_handler(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<Params>,
) -> StatusCode {
    let ms = params.get("ms").and_then(|v| v.parse().ok()).unwrap_or(0);
    send_cmd(&state, PlayerCmd::Seek(ms))
}
async fn volume_handler(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<Params>,
) -> StatusCode {
    let v = params.get("v").and_then(|v| v.parse().ok()).unwrap_or(100);
    send_cmd(&state, PlayerCmd::SetVolume(v))
}
async fn skipto_handler(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<Params>,
) -> StatusCode {
    match params.get("i").and_then(|v| v.parse().ok()) {
        Some(i) => send_cmd(&state, PlayerCmd::SkipTo(i)),
        None => StatusCode::BAD_REQUEST,
    }
}

// POST /api/shuffle-library/:section_key — a shuffled queue of everything in
// the library, the same one-off shuffled queue an album's Shuffle button makes,
// just seeded from the whole section.
async fn shuffle_library_handler(
    State(state): State<AppState>,
    Path(section_key): Path<String>,
) -> axum::response::Response {
    // The queue is already in the order the listener asked for; shuffle mode on
    // top of it would only re-randomise it.
    let _ = state.player_tx.send(PlayerCmd::SetShuffle(false));
    let uri = section_uri(&state, &section_key);
    let (tracks, start, info) = match create_play_queue_uri(&state, &uri, None, true).await {
        Ok(v) => v,
        Err(e) => return err_response(e),
    };
    match start_queue(
        &state,
        state.server_url.clone(),
        state.token.clone(),
        tracks,
        start,
        0,
        info,
        false,
    )
    .await
    {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => err_response(e),
    }
}

// POST /api/rate?rating_key=X&rating=N — Plex's 0-10 scale, shown as five
// stars. -1 removes the rating: sending 0 instead stores a zero rating, which
// reads back as 0.0 rather than absent. Verified against PMS 1.43.4.
async fn rate_handler(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<Params>,
) -> axum::response::Response {
    let Some(rk) = params.get("rating_key") else {
        return (StatusCode::BAD_REQUEST, "missing rating_key").into_response();
    };
    let rating: f32 = params
        .get("rating")
        .and_then(|v| v.parse().ok())
        .unwrap_or(-1.0f32)
        .clamp(-1.0, 10.0);
    let url = format!(
        "{}/:/rate?key={}&identifier=com.plexapp.plugins.library&rating={rating}",
        state.server_url,
        urlencoding::encode(rk),
    );
    let req = state.client.put(&url).header("X-Plex-Token", &state.token);
    match plex_headers(req).send().await {
        Ok(r) if r.status().is_success() => {
            // The player's copy of the track still holds the old rating, and
            // nothing else will correct it until the queue changes.
            let _ = state.player_tx.send(PlayerCmd::SetRating(rk.clone(), rating));
            StatusCode::OK.into_response()
        }
        Ok(r) => (
            StatusCode::BAD_GATEWAY,
            format!("rating failed: {}", r.status()),
        )
            .into_response(),
        Err(e) => err_response(e.into()),
    }
}

#[derive(Serialize, Default)]
struct LyricLine {
    start_ms: Option<u64>,
    text: String,
}

#[derive(Serialize, Default)]
struct Lyrics {
    provider: Option<String>,
    // Whether lines carry timings; untimed lyrics are shown as a plain block.
    timed: bool,
    lines: Vec<LyricLine>,
}

#[derive(Deserialize, Debug, Default)]
struct PlexSpan {
    text: Option<String>,
}

#[derive(Deserialize, Debug, Default)]
struct PlexLine {
    #[serde(rename = "startOffset")]
    start_offset: Option<u64>,
    #[serde(rename = "Span", default)]
    span: Vec<PlexSpan>,
}

#[derive(Deserialize, Debug, Default)]
struct PlexLyrics {
    provider: Option<String>,
    timed: Option<serde_json::Value>,
    #[serde(rename = "Line", default)]
    line: Vec<PlexLine>,
}

#[derive(Deserialize, Debug, Default)]
struct LyricsContainer {
    // PMS returns an array here; accept a lone object too rather than fail.
    #[serde(rename = "Lyrics", default)]
    lyrics: serde_json::Value,
}

#[derive(Deserialize, Debug)]
struct LyricsResponse {
    #[serde(rename = "MediaContainer")]
    media_container: LyricsContainer,
}

// GET /api/lyrics/:rating_key — empty when the track has none, which is the
// common case; the UI hides the tab rather than showing an error.
async fn lyrics_handler(
    State(state): State<AppState>,
    Path(rating_key): Path<String>,
) -> axum::response::Response {
    let track = match fetch_item(&state.client, &state.server_url, &state.token, &rating_key).await
    {
        Ok(t) => t,
        Err(e) => return err_response(e),
    };
    // A track can carry several lyric streams and some of them 404 — PMS lists
    // stream ids that no longer resolve. So try each in turn, timed ("lrc")
    // first, and take the first that actually returns lines.
    let mut keys: Vec<(bool, String)> = track
        .media
        .iter()
        .flat_map(|m| m.part.iter())
        .flat_map(|p| p.stream.iter())
        .filter(|s| s.stream_type == Some(STREAM_TYPE_LYRIC))
        .filter_map(|s| {
            s.key
                .clone()
                .map(|k| (s.format.as_deref() == Some("lrc"), k))
        })
        .collect();
    keys.sort_by_key(|(is_lrc, _)| !is_lrc);

    for (_, stream_key) in keys {
        let url = format!("{}{stream_key}?includeInlineAttribution=1", state.server_url);
        let Ok(r) = plex_get_json::<LyricsResponse>(&state.client, &url, &state.token).await
        else {
            continue; // dead stream id; try the next one
        };
        let lyrics = to_lyrics(r.media_container.lyrics);
        if !lyrics.lines.is_empty() {
            return Json(lyrics).into_response();
        }
    }
    Json(Lyrics::default()).into_response()
}

fn to_lyrics(value: serde_json::Value) -> Lyrics {
    // PMS returns an array here; tolerate a bare object too.
    let first = match value {
        serde_json::Value::Array(mut a) if !a.is_empty() => a.remove(0),
        v @ serde_json::Value::Object(_) => v,
        _ => return Lyrics::default(),
    };
    let parsed: PlexLyrics = serde_json::from_value(first).unwrap_or_default();
    Lyrics {
        provider: parsed.provider,
        timed: parsed.timed.as_ref().map(truthy).unwrap_or(false),
        lines: parsed
            .line
            .into_iter()
            .filter_map(|l| {
                // Timed lyrics include zero-length marker lines carrying no
                // Span at all; they would render as blank rows and could take
                // the highlight away from a real line.
                let text = l
                    .span
                    .into_iter()
                    .filter_map(|s| s.text)
                    .collect::<Vec<_>>()
                    .join("");
                (!text.trim().is_empty()).then_some(LyricLine {
                    start_ms: l.start_offset,
                    text,
                })
            })
            .collect(),
    }
}

// PMS is inconsistent about whether flags come back as 1, "1" or true.
fn truthy(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::String(s) => s == "1" || s.eq_ignore_ascii_case("true"),
        serde_json::Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
        _ => false,
    }
}

// GET /api/radio/search?q= - stations matching a name, most listened first.
async fn radio_search_handler(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<Params>,
) -> axum::response::Response {
    let q = params.get("q").map(|s| s.trim()).unwrap_or("");
    if q.is_empty() {
        return Json(Vec::<Station>::new()).into_response();
    }
    let path = format!(
        "/json/stations/search?name={}&limit=60&hidebroken=true&order=clickcount&reverse=true",
        urlencoding::encode(q)
    );
    match radio_get::<Vec<Station>>(&state.client, &path).await {
        Ok(v) => Json(v.into_iter().filter(playable).collect::<Vec<_>>()).into_response(),
        Err(e) => err_response(e),
    }
}

// GET /api/radio/top - what the rest of radio-browser is listening to.
async fn radio_top_handler(State(state): State<AppState>) -> axum::response::Response {
    match radio_get::<Vec<Station>>(&state.client, "/json/stations/topclick/80?hidebroken=true").await
    {
        Ok(v) => Json(v.into_iter().filter(playable).collect::<Vec<_>>()).into_response(),
        Err(e) => err_response(e),
    }
}

// GET /api/radio/favorites — the saved stations, most recently added first.
async fn radio_favorites_handler(State(state): State<AppState>) -> axum::response::Response {
    let favs = state.settings.lock().unwrap().radio_favorites.clone();
    Json(favs).into_response()
}

// Applies a change to the settings and writes the file. The lock is held
// across the write so two requests cannot interleave and lose one of the two
// changes; the file is a few KB, so this is microseconds, not a stall.
fn edit_settings(
    state: &AppState,
    f: impl FnOnce(&mut Settings) -> Result<(), (StatusCode, String)>,
) -> axum::response::Response {
    let mut settings = state.settings.lock().unwrap();
    if let Err((code, msg)) = f(&mut settings) {
        return (code, msg).into_response();
    }
    if let Err(e) = save_settings(&settings) {
        // The change is live in memory but will not survive a restart, and
        // only the user can fix whatever is wrong with the file or the disk.
        eprintln!("could not save settings: {e:#}");
        return err_response(e);
    }
    StatusCode::OK.into_response()
}

// POST /api/radio/favorites/add — body is the station record, as
// radio-browser gave it to the page. Taken from the request rather than
// re-fetched by uuid so that starring a station needs no second round trip
// to radio-browser, and works from the favorites list itself.
async fn radio_favorite_add_handler(
    State(state): State<AppState>,
    Json(station): Json<Station>,
) -> axum::response::Response {
    if station.stationuuid.is_empty() {
        return (StatusCode::BAD_REQUEST, "station has no stationuuid").into_response();
    }
    edit_settings(&state, move |st| {
        let favs = &mut st.radio_favorites;
        // Starring one that is already there refreshes the stored record and
        // moves it to the front, which is what re-adding is for: the url or
        // the logo may have changed since it was saved.
        favs.retain(|f| f.stationuuid != station.stationuuid);
        if favs.len() >= MAX_FAVORITES {
            return Err((
                StatusCode::INSUFFICIENT_STORAGE,
                format!("{MAX_FAVORITES} favorites is the limit; remove one first"),
            ));
        }
        favs.insert(0, station);
        Ok(())
    })
}

// POST /api/eq — the whole equaliser as JSON, bands and all.
//
// One endpoint for all of it rather than one per band: a drag sends the
// complete state, so a request that gets lost cannot leave the stored
// settings describing a curve nobody asked for. The player is told before
// the file is written, so the sound follows the slider even if the write
// fails and the user is told about it.
async fn eq_handler(
    State(state): State<AppState>,
    Json(eq): Json<EqSettings>,
) -> axum::response::Response {
    let eq = eq.sanitized();
    let _ = state.player_tx.send(PlayerCmd::SetEq(eq.clone()));
    edit_settings(&state, move |st| {
        st.eq = eq;
        Ok(())
    })
}

// POST /api/radio/favorites/remove?uuid=
async fn radio_favorite_remove_handler(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<Params>,
) -> axum::response::Response {
    let Some(uuid) = params.get("uuid").cloned() else {
        return (StatusCode::BAD_REQUEST, "missing uuid").into_response();
    };
    edit_settings(&state, move |st| {
        st.radio_favorites.retain(|f| f.stationuuid != uuid);
        Ok(())
    })
}

#[derive(Deserialize)]
struct RadioClick {
    #[serde(default)]
    url: String,
}

// GET /api/radio/icon?url= - a station's artwork, fetched by us rather than
// by the browser.
//
// The UI loads no external assets, and a station's favicon lives on that
// station's own host: letting the page load it directly would tell every
// broadcaster in the list who is looking and when. Proxying keeps the browser
// on one origin and leaves only this daemon talking to them, which it already
// does to play the stream. It also caches, which those hosts need more than
// Plex does: they are small, far away and often slow.
//
// This is an open image fetcher for anything that can reach the daemon, which
// has no authentication to begin with, so it grants a LAN neighbour nothing
// they could not do from their own machine. It is still bounded: http(s)
// only, one short timeout, images only, and a hard ceiling on the body so a
// hostile or broken host cannot stream into memory forever.
// The ceiling is only here to stop a hostile or broken host streaming into
// memory forever, so it should sit past every real logo rather than near
// them. Measured over the 838 fetchable favicons in radio-browser's top
// 1500: median 13 KB, p90 103 KB, p99 1.0 MB, largest 4.6 MB. An earlier
// 1 MB ceiling was set from a 40-station sample and silently rejected 8 of
// those 838 - a station whose artwork is a 1536x1024 screenshot is odd, but
// it is not an attack.
const ICON_MAX: usize = 8 * 1024 * 1024;

// Cached only up to here, which covers 97% of them. The few multi-megabyte
// ones are still served, just not kept: one of them would evict hundreds of
// ordinary icons from the budget. Browsers hold them anyway, since every
// reply carries a day of Cache-Control.
const ICON_CACHE_MAX: usize = 512 * 1024;

async fn radio_icon_handler(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<Params>,
) -> axum::response::Response {
    let Some(url) = params.get("url").filter(|u| !u.is_empty()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Some((ct, bytes)) = state.icon_cache.lock().unwrap().get(url) {
        return (
            [
                ("Content-Type", ct),
                ("Cache-Control", "public, max-age=86400".to_string()),
            ],
            bytes,
        )
            .into_response();
    }

    let req = state
        .client
        .get(url)
        .header("User-Agent", format!("{PRODUCT_NAME}/{VERSION}"))
        // reqwest's timeout covers the whole request, so it has to agree with
        // ICON_MAX or it becomes the real ceiling: 6 seconds silently demanded
        // 1.4 MB/s. The largest logo measured took 8.5s at 527 KB/s from a
        // fast connection, and the Pi will do worse. Nothing waits on this -
        // icons load lazily and a failure draws the placeholder.
        .timeout(Duration::from_secs(20));
    let Ok(mut resp) = req.send().await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    // Plenty of the favicons radio-browser lists are dead and answer with an
    // HTML error page. The browser falls back to a placeholder on a 404.
    if !resp.status().is_success() || !ct.starts_with("image/") {
        return StatusCode::NOT_FOUND.into_response();
    }
    if resp.content_length().is_some_and(|n| n > ICON_MAX as u64) {
        return StatusCode::NOT_FOUND.into_response();
    }

    let mut bytes: Vec<u8> = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(c)) => {
                if bytes.len() + c.len() > ICON_MAX {
                    return StatusCode::NOT_FOUND.into_response();
                }
                bytes.extend_from_slice(&c);
            }
            Ok(None) => break,
            Err(_) => return StatusCode::NOT_FOUND.into_response(),
        }
    }

    if bytes.len() <= ICON_CACHE_MAX {
        state
            .icon_cache
            .lock()
            .unwrap()
            .put(url.clone(), ct.clone(), bytes.clone());
    }
    (
        [
            ("Content-Type", ct),
            ("Cache-Control", "public, max-age=86400".to_string()),
        ],
        bytes,
    )
        .into_response()
}

// POST /api/radio/play?uuid=&name=&favicon=&url=
//
// /json/url/{uuid} both registers the listen the API asks clients to report
// and hands back the stream URL, so one call does both jobs. The caller sends
// the URL it already holds as well, and neither job is one this will refuse to
// play over: a stored favorite has to be playable with radio-browser down, or
// storing the whole record (decision 19) buys nothing. Both ways the lookup
// can fail to produce a URL are handled, which is the bit that is easy to get
// half right -- it can answer with an empty url, and it can not answer at all.
// A lookup that fails costs the listen report and nothing else.
async fn radio_play_handler(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<Params>,
) -> axum::response::Response {
    let Some(uuid) = params.get("uuid") else {
        return (StatusCode::BAD_REQUEST, "missing uuid").into_response();
    };
    let stored = params.get("url").cloned().unwrap_or_default();
    let lookup = format!("/json/url/{}", urlencoding::encode(uuid));
    let url = match radio_get::<RadioClick>(&state.client, &lookup).await {
        Ok(c) if !c.url.is_empty() => c.url,
        Ok(_) => stored,
        Err(e) if !stored.is_empty() => {
            // Said once here because the next thing to go wrong is the stored
            // URL being stale too, and then its reason is two steps back.
            eprintln!("radio: lookup of {uuid} failed, playing the stored url: {e:#}");
            stored
        }
        Err(e) => return err_response(e),
    };
    if url.is_empty() {
        return (StatusCode::BAD_GATEWAY, "no stream url for that station").into_response();
    }

    let stream = Arc::new(RadioStream::radio());
    tokio::spawn(pump_radio(
        state.client.clone(),
        url,
        stream.clone(),
        state.status.clone(),
    ));
    let _ = state.player_tx.send(PlayerCmd::PlayRadio {
        name: params.get("name").cloned().unwrap_or_default(),
        favicon: params.get("favicon").cloned().unwrap_or_default(),
        stream,
    });
    StatusCode::OK.into_response()
}

// POST /api/repeat?v=0|1|2 — off, this track, the queue.
async fn repeat_handler(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<Params>,
) -> StatusCode {
    let v = params.get("v").and_then(|v| v.parse().ok()).unwrap_or(0);
    send_cmd(&state, PlayerCmd::SetRepeat(v))
}

// POST /api/shuffle?v=0|1 — a playback mode, not a queue edit: the queue
// keeps its order and the player picks from it at random.
async fn shuffle_handler(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<Params>,
) -> StatusCode {
    let on = params.get("v").map(|v| v == "1").unwrap_or(false);
    send_cmd(&state, PlayerCmd::SetShuffle(on))
}

#[derive(Serialize)]
struct LightStatus {
    generation: u64,
    state: String,
    position_ms: u64,
    volume: u8,
    unchanged: bool,
}

// The full status plus the derived view over it. Flattened, so `now` sits
// beside the three modes it is built from rather than nesting the lot.
#[derive(Serialize)]
struct StatusOut<'a> {
    #[serde(flatten)]
    base: &'a PlayerStatus,
    // Absent when nothing is playing, so a consumer can test one field.
    now: Option<NowPlaying>,
}

// GET /api/status[?gen=N] — full state, or a tiny "nothing changed since
// generation N" payload so the 1s poll stays cheap on the Pi.
async fn status_handler(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<Params>,
) -> axum::response::Response {
    let s = state.status.lock().unwrap();
    let seen: Option<u64> = params.get("gen").and_then(|g| g.parse().ok());
    if seen == Some(s.generation) {
        return Json(LightStatus {
            generation: s.generation,
            state: s.state.clone(),
            position_ms: s.position_ms,
            volume: s.volume,
            unchanged: true,
        })
        .into_response();
    }
    Json(StatusOut {
        now: s.now_playing(),
        base: &s,
    })
    .into_response()
}

// GET /api/levels — the output meter. Its own endpoint rather than a field
// of the status, because the page reads it several times a second and
// `generation` is shared with every companion controller on the LAN.
async fn levels_handler(State(state): State<AppState>) -> Json<LevelsOut> {
    Json(state.levels.read())
}

// Album art proxy: the browser has no Plex token, so images are fetched
// server-side through PMS's photo transcoder (which also resizes them).
async fn thumb_handler(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<Params>,
) -> axum::response::Response {
    let Some(path) = params.get("path") else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let size: u32 = params.get("size").and_then(|v| v.parse().ok()).unwrap_or(300);
    let cache_key = format!("{size}:{path}");
    if let Some((ct, bytes)) = state.thumb_cache.lock().unwrap().get(&cache_key) {
        return (
            [
                ("Content-Type", ct),
                ("Cache-Control", "public, max-age=86400".to_string()),
            ],
            bytes,
        )
            .into_response();
    }
    let url = format!(
        "{}/photo/:/transcode?width={size}&height={size}&minSize=1&upscale=1&url={}&X-Plex-Token={}",
        state.server_url,
        urlencoding::encode(path),
        state.token
    );
    match state.client.get(&url).send().await {
        Ok(resp) if resp.status().is_success() => {
            let ct = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("image/jpeg")
                .to_string();
            match resp.bytes().await {
                Ok(b) => {
                    let bytes = b.to_vec();
                    state
                        .thumb_cache
                        .lock()
                        .unwrap()
                        .put(cache_key, ct.clone(), bytes.clone());
                    (
                        [
                            ("Content-Type", ct),
                            ("Cache-Control", "public, max-age=86400".to_string()),
                        ],
                        bytes,
                    )
                        .into_response()
                }
                Err(_) => StatusCode::BAD_GATEWAY.into_response(),
            }
        }
        // The browser replaces a thumb it cannot fetch with a placeholder, so
        // a whole library of missing artwork is invisible unless we say so.
        Ok(resp) => {
            report_pms_failure("artwork", &resp.status().to_string(), &url);
            StatusCode::NOT_FOUND.into_response()
        }
        Err(e) => {
            report_pms_failure("artwork", &format!("{:#}", anyhow::Error::from(e)), &url);
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

// ---- Plex Companion (remote-control) protocol ----

type Params = std::collections::HashMap<String, String>;

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

// Every companion response must carry our identifier, or the controller
// ignores it.
fn plex_xml(body: String) -> axum::response::Response {
    (
        [
            ("Content-Type", "text/xml;charset=utf-8".to_string()),
            ("X-Plex-Client-Identifier", client_identifier().to_string()),
            ("X-Plex-Protocol", "1.0".to_string()),
            ("Access-Control-Allow-Origin", "*".to_string()),
        ],
        body,
    )
        .into_response()
}

// Companion replies are XML. Answering a controller with a bare status and a
// text body makes it report a generic failure, and tells us nothing about why.
fn plex_err(context: &str, e: anyhow::Error) -> axum::response::Response {
    eprintln!("companion {context} failed: {e:#}");
    plex_xml(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><Response code="500" status="{}"/>"#,
        xml_escape(&e.to_string())
    ))
}

// What the phone actually sent. Off unless RUSTAMP_DEBUG_COMPANION is set,
// because this is per-request logging; it is the only way to see a controller's
// side of a conversation that otherwise fails silently.
fn log_companion(path: &str, params: &Params) {
    if std::env::var_os("RUSTAMP_DEBUG_COMPANION").is_none() {
        return;
    }
    let mut kv: Vec<String> = params
        .iter()
        .map(|(k, v)| {
            let shown = if k.eq_ignore_ascii_case("token") || k.contains("Token") {
                "…"
            } else {
                v.as_str()
            };
            format!("{k}={shown}")
        })
        .collect();
    kv.sort();
    eprintln!("companion {path} {}", kv.join(" "));
}

fn plex_ok() -> axum::response::Response {
    plex_xml(r#"<?xml version="1.0" encoding="UTF-8"?><Response code="200" status="OK"/>"#.into())
}

async fn resources_handler(State(state): State<AppState>) -> impl IntoResponse {
    let xml = format!(
        concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?>"#,
            r#"<MediaContainer size="1">"#,
            r#"<Player machineIdentifier="{id}" deviceClass="{class}" platform="{platform}" "#,
            r#"platformVersion="1" product="{product}" protocol="plex" "#,
            r#"protocolVersion="{pv}" protocolCapabilities="{caps}" "#,
            r#"title="{title}" version="{version}"/>"#,
            r#"</MediaContainer>"#,
        ),
        id = client_identifier(),
        class = DEVICE_CLASS,
        platform = std::env::consts::OS,
        product = PRODUCT_NAME,
        pv = PROTOCOL_VERSION,
        caps = PROTOCOL_CAPABILITIES,
        title = xml_escape(&state.player_name),
        version = VERSION,
    );
    plex_xml(xml)
}

// ICY hands us one free-text line, conventionally "Artist - Title" but with
// nothing enforcing it. Split on the first " - " and read the halves as
// artist and track; with no separator the whole line is the track. It is a
// guess either way, which is why the web UI goes on showing the line
// verbatim — this split exists only because Plex has two fields to fill.
fn split_icy_title(title: Option<&str>, station: &str) -> (Option<String>, String) {
    let Some(t) = title.map(str::trim).filter(|t| !t.is_empty()) else {
        // Nothing has arrived yet, so the station is all we can name.
        return (None, station.to_string());
    };
    match t.split_once(" - ") {
        Some((a, b)) if !a.trim().is_empty() && !b.trim().is_empty() => {
            (Some(a.trim().to_string()), b.trim().to_string())
        }
        _ => (None, t.to_string()),
    }
}

// The <Track> a controller gets inline for a station, in place of the
// library lookup it would do for a real track.
//
// All three of Track, Media and Part have to be here, and Part needs at
// least one attribute: the controller maps over Media and Part
// unconditionally and reads Part's attributes without checking they exist,
// so a thinner element throws while it parses the poll. That loses the whole
// timeline, not just the artwork, and looks like the player going silent.
fn build_radio_track_xml(r: &RadioNow) -> String {
    let (artist, title) = split_icy_title(r.title.as_deref(), &r.name);
    let mut a: Vec<(&str, String)> = vec![
        ("type", "track".to_string()),
        ("title", title),
        ("parentTitle", r.name.clone()),
        // A live stream has no length. Reporting 0 is what keeps the
        // controller from drawing a progress bar it cannot fill.
        ("duration", "0".to_string()),
        ("playQueueItemID", r.item_id.to_string()),
    ];
    if let Some(artist) = artist {
        a.push(("grandparentTitle", artist));
    }
    if !r.favicon.is_empty() {
        // An absolute URL is handed to the server's photo transcoder as its
        // `url=` parameter, which fetches and resizes it — checked against
        // PMS with a real station logo. A value that does not start with
        // http is instead treated as a path on the server, where there is
        // nothing to find. The server does the fetching either way, so this
        // does not put the listener's browser in touch with the broadcaster.
        for k in ["thumb", "parentThumb", "grandparentThumb", "art"] {
            a.push((k, r.favicon.clone()));
        }
    }
    let attrs: String = a
        .iter()
        .map(|(k, v)| format!(r#" {k}="{}""#, xml_escape(v)))
        .collect();
    format!(
        r#"<Track{attrs}><Media duration="0"><Part duration="0" key="/radio"/></Media></Track>"#
    )
}

fn build_timeline_xml(
    status: &PlayerStatus,
    command_id: &str,
    // The controller asked for metadata in the timeline (includeMetadata=1),
    // so it can render a track we describe rather than one it looks up.
    include_metadata: bool,
    // Where our own server lives. Only radio needs it: a queue carries its
    // own machine fields, and per decision 14 those must be left alone.
    home: &QueueInfo,
) -> String {
    // A station is reported as playback only to a controller that asked for
    // inline metadata, because only that controller can show what is
    // playing. Everything else still sees us idle, which is what decision 15
    // was protecting: a timeline that claims to play with nothing to show
    // and no queue behind it is worse than an honest "stopped".
    let radio = status.radio.as_ref().filter(|_| include_metadata);

    let mut attrs = vec![
        ("type", "music".to_string()),
        ("itemType", "music".to_string()),
        (
            "state",
            match radio {
                Some(r) if r.paused => "paused".to_string(),
                Some(_) => "playing".to_string(),
                None => status.state.clone(),
            },
        ),
        ("volume", status.volume.to_string()),
        (
            "shuffle",
            if status.shuffle { "1" } else { "0" }.to_string(),
        ),
        ("repeat", status.repeat.to_string()),
    ];

    let mut controllable = vec![
        "volume",
        "repeat",
        "shuffle",
        "skipPrevious",
        "seekTo",
        "stepBack",
        "stepForward",
        "stop",
        "playPause",
    ];

    let mut track_xml = String::new();

    if let Some(r) = radio {
        // Nothing to seek within and nowhere to skip to, so offer only the
        // controls that do something. A button the player ignores reads as a
        // broken player.
        controllable = vec!["volume", "stop", "playPause"];
        attrs.push(("time", "0".to_string()));
        // Artwork is resolved against whichever device this names, so the
        // thumb URL below reaches the controller through our server's image
        // transcoder. Deliberately no playQueueID: there is no Plex queue
        // for a station and none can be built (decision 15). Plexamp's own
        // player reports this same shape — machine fields, inline metadata,
        // no queue — for offline playback.
        if !home.machine_identifier.is_empty() {
            attrs.push(("machineIdentifier", home.machine_identifier.clone()));
            attrs.push(("protocol", home.protocol.clone()));
            attrs.push(("address", home.address.clone()));
            attrs.push(("port", home.port.to_string()));
        }
        attrs.push(("playQueueItemID", r.item_id.to_string()));
        track_xml = build_radio_track_xml(r);
    } else if let Some(idx) = status.current_index {
        if let Some(track) = status.queue.get(idx) {
            attrs.push(("time", status.position_ms.to_string()));
            attrs.push(("duration", track.duration_ms.to_string()));
            attrs.push(("key", track.key.clone()));
            attrs.push(("ratingKey", track.rating_key.clone()));
            if let Some(id) = track.play_queue_item_id {
                attrs.push(("playQueueItemID", id.to_string()));
            }
        }
        if idx + 1 < status.queue.len() {
            controllable.push("skipNext");
        }
        let info = &status.info;
        if !info.machine_identifier.is_empty() {
            attrs.push(("machineIdentifier", info.machine_identifier.clone()));
            attrs.push(("protocol", info.protocol.clone()));
            attrs.push(("address", info.address.clone()));
            attrs.push(("port", info.port.to_string()));
        }
        if let Some(id) = info.play_queue_id {
            attrs.push(("playQueueID", id.to_string()));
        }
        if let Some(v) = info.play_queue_version {
            attrs.push(("playQueueVersion", v.to_string()));
        }
        if let Some(ck) = &info.container_key {
            attrs.push(("containerKey", ck.clone()));
        }
    }
    attrs.push(("controllable", controllable.join(",")));

    let music: String = attrs
        .iter()
        .map(|(k, v)| format!(r#" {k}="{}""#, xml_escape(v)))
        .collect();

    // Self-closing when there is nothing inside, so a timeline without
    // inline metadata stays byte-for-byte what it has always been.
    let timeline = if track_xml.is_empty() {
        format!("<Timeline{music}/>")
    } else {
        format!("<Timeline{music}>{track_xml}</Timeline>")
    };

    format!(
        concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?>"#,
            r#"<MediaContainer commandID="{cid}" location="navigation">"#,
            r#"{timeline}"#,
            r#"<Timeline type="video" state="stopped"/>"#,
            r#"<Timeline type="photo" state="stopped"/>"#,
            r#"</MediaContainer>"#,
        ),
        cid = xml_escape(command_id),
        timeline = timeline,
    )
}

async fn timeline_poll_handler(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<Params>,
) -> impl IntoResponse {
    let command_id = params.get("commandID").cloned().unwrap_or_default();
    let wait = params.get("wait").map(|w| w == "1").unwrap_or(false);
    let include_metadata = params
        .get("includeMetadata")
        .map(|v| v == "1")
        .unwrap_or(false);

    if wait {
        // Long-poll: hold until something changes, but never longer than the
        // controller's ~10s request timeout.
        let start_gen = state.status.lock().unwrap().generation;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            if state.status.lock().unwrap().generation != start_gen {
                break;
            }
        }
    }

    let snapshot = state.status.lock().unwrap().clone();
    plex_xml(build_timeline_xml(
        &snapshot,
        &command_id,
        include_metadata,
        &state.local_queue_info(),
    ))
}

async fn timeline_subscribe_handler() -> impl IntoResponse {
    // We don't push timelines to subscribers; controllers that subscribe
    // also poll, which is what Plexamp does.
    plex_ok()
}

// playMedia / createPlayQueue: the controller has already built a play
// queue on the server; we fetch it and play from the selected item.
async fn play_media_handler(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<Params>,
) -> impl IntoResponse {
    let protocol = params.get("protocol").cloned().unwrap_or_else(|| "http".into());
    let address = params.get("address").cloned();
    let port = params.get("port").cloned();
    let token = params
        .get("token")
        .cloned()
        .unwrap_or_else(|| state.token.clone());
    let machine_id = params
        .get("machineIdentifier")
        .cloned()
        .unwrap_or_else(|| state.server_machine_id.clone());
    let offset_ms: u64 = params
        .get("offset")
        .and_then(|o| o.parse().ok())
        .unwrap_or(0);
    let paused = params.get("paused").map(|p| p == "1").unwrap_or(false);
    log_companion("playMedia", &params);

    let server_url = match (&address, &port) {
        (Some(a), Some(p)) => format!("{protocol}://{a}:{p}"),
        _ => state.server_url.clone(),
    };
    let (proto, addr, port_num) = split_url(&server_url);

    let container_key = params.get("containerKey").cloned();
    let key = params.get("key").cloned();
    // The phone sends a literal "undefined" for absent values; treat an empty
    // or "undefined" uri as no uri at all.
    let uri = params
        .get("uri")
        .filter(|u| !u.is_empty() && u.as_str() != "undefined")
        .cloned();

    // The controller names its server by machineIdentifier and hands us one of
    // its addresses, usually a plex.direct HTTPS name. When that is the server
    // we are already configured for, build the queue over our own connection:
    // it is known to work from here, and does not depend on the hashed
    // hostname resolving or on TLS to a LAN address.
    let (queue_server, queue_token) = if machine_id == state.server_machine_id {
        (state.server_url.clone(), state.token.clone())
    } else {
        (server_url.clone(), token.clone())
    };

    let (tracks, start_index, info) = match &container_key {
        Some(ck) if ck.contains("/playQueues/") => {
            // Strip any existing query, then ask for the whole queue.
            let base = ck.split('?').next().unwrap_or(ck);
            let url = format!(
                "{server_url}{base}?own=1&includeChapters=1&includeRelated=0&window={QUEUE_WINDOW}"
            );
            let r: MetadataResponse =
                match plex_get_json(&state.client, &url, &token).await {
                    Ok(r) => r,
                    Err(e) => return plex_err("playMedia (reading the queue)", e),
                };
            let mc = r.media_container;
            let selected = mc.play_queue_selected_item_id;
            let start = mc
                .metadata
                .iter()
                .position(|m| m.play_queue_item_id.is_some() && m.play_queue_item_id == selected)
                .or_else(|| {
                    key.as_ref()
                        .and_then(|k| mc.metadata.iter().position(|m| m.key.as_deref() == Some(k)))
                })
                .unwrap_or(0);
            let info = QueueInfo {
                machine_identifier: machine_id,
                address: addr,
                port: port_num,
                protocol: proto,
                container_key: Some(base.to_string()),
                play_queue_id: mc.play_queue_id,
                play_queue_version: mc.play_queue_version,
            };
            (mc.metadata, start, info)
        }
        // No existing queue, but the controller named a source to build one
        // from. This is how the phone starts playback when we are idle: it
        // sends `uri` with no containerKey, and without this we answered
        // "missing key" and it reported "Can't start playback".
        _ if uri.is_some() => {
            let uri = uri.as_deref().unwrap_or_default();
            let shuffle = params.get("shuffle").map(|v| v == "1").unwrap_or(false);
            match create_play_queue_on(
                &state,
                &queue_server,
                &queue_token,
                uri,
                key.as_deref(),
                shuffle,
            )
            .await
            {
                Ok(v) => v,
                Err(e) => return plex_err("playMedia (building the queue)", e),
            }
        }
        _ => {
            // No play queue and no source: play the single item named by `key`.
            let Some(k) = key else {
                return plex_err(
                    "playMedia",
                    anyhow::anyhow!("no containerKey, uri or key in the request"),
                );
            };
            let rating_key = k.rsplit('/').next().unwrap_or(&k).to_string();
            let track = match fetch_item(&state.client, &server_url, &token, &rating_key).await {
                Ok(t) => t,
                Err(e) => return plex_err("playMedia (reading the item)", e),
            };
            let info = QueueInfo {
                machine_identifier: machine_id,
                address: addr,
                port: port_num,
                protocol: proto,
                container_key: None,
                play_queue_id: None,
                play_queue_version: None,
            };
            (vec![track], 0, info)
        }
    };

    match start_queue(
        &state,
        server_url,
        token,
        tracks,
        start_index,
        offset_ms,
        info,
        paused,
    )
    .await
    {
        Ok(()) => plex_ok(),
        Err(e) => plex_err("playMedia (starting playback)", e),
    }
}

async fn playback_cmd_handler(
    State(state): State<AppState>,
    Path(cmd): Path<String>,
    axum::extract::Query(params): axum::extract::Query<Params>,
) -> impl IntoResponse {
    log_companion(&cmd, &params);
    match cmd.as_str() {
        "play" => send_cmd(&state, PlayerCmd::Resume),
        "pause" => send_cmd(&state, PlayerCmd::Pause),
        "playPause" => send_cmd(&state, PlayerCmd::PlayPause),
        "stop" => send_cmd(&state, PlayerCmd::Stop),
        "skipNext" => send_cmd(&state, PlayerCmd::SkipOne),
        "skipPrevious" => send_cmd(&state, PlayerCmd::SkipPrevious),
        "seekTo" => {
            let ms: u64 = params
                .get("offset")
                .and_then(|o| o.parse().ok())
                .unwrap_or(0);
            send_cmd(&state, PlayerCmd::Seek(ms))
        }
        "skipTo" => {
            let target = params.get("playQueueItemID").and_then(|s| s.parse::<u64>().ok());
            let key = params.get("key").cloned();
            let idx = {
                let s = state.status.lock().unwrap();
                s.queue.iter().position(|t| {
                    (target.is_some() && t.play_queue_item_id == target)
                        || (key.is_some() && Some(&t.key) == key.as_ref())
                })
            };
            match idx {
                Some(i) => send_cmd(&state, PlayerCmd::SkipTo(i)),
                None => StatusCode::NOT_FOUND,
            }
        }
        "setParameters" => {
            if let Some(v) = params.get("volume").and_then(|v| v.parse::<u8>().ok()) {
                let _ = state.player_tx.send(PlayerCmd::SetVolume(v));
            }
            if let Some(r) = params.get("repeat").and_then(|v| v.parse::<u8>().ok()) {
                let _ = state.player_tx.send(PlayerCmd::SetRepeat(r));
            }
            if let Some(s) = params.get("shuffle") {
                let _ = state.player_tx.send(PlayerCmd::SetShuffle(s == "1"));
            }
            StatusCode::OK
        }
        "refreshPlayQueue" => {
            let pq_id = params
                .get("playQueueID")
                .and_then(|v| v.parse::<u64>().ok())
                .or_else(|| state.status.lock().unwrap().info.play_queue_id);
            if let Some(id) = pq_id {
                // Plain read — no own=1, which would claim the queue for
                // this client and can retire the one we're holding.
                let queue_server = state.queue_source.lock().unwrap().0.clone();
                let url = format!(
                    "{queue_server}/playQueues/{id}?includeChapters=1&window={QUEUE_WINDOW}"
                );
                match queue_request(&state, reqwest::Method::GET, &url).await {
                    Ok(mc) => apply_queue_edit(&state, mc),
                    Err(e) => eprintln!("queue refresh failed: {e}"),
                }
            }
            StatusCode::OK
        }
        other => {
            // Acknowledged anyway, because a controller that gets a non-Plex
            // reply reports a generic failure; but say so, since otherwise an
            // unimplemented command is indistinguishable from one that worked.
            eprintln!("companion command not implemented: {other}");
            StatusCode::OK
        }
    };
    plex_ok()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let client = reqwest::Client::new();

    let cfg = match load_config() {
        Some(cfg) => {
            CLIENT_IDENTIFIER.set(cfg.client_identifier.clone()).ok();
            println!("Loaded config for player '{}'.", cfg.player_name);
            cfg
        }
        None => {
            let prior = partial_config();
            let id = prior
                .as_ref()
                .map(|c| c.client_identifier.clone())
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            CLIENT_IDENTIFIER.set(id).ok();
            let cfg = first_run_setup(&client, prior).await?;
            save_config(&cfg)?;
            println!("Saved config to {:?}", config_path()?);
            cfg
        }
    };

    // /identity needs no token, so reaching the server says nothing about
    // whether we may read it. Ask for something that does require the token:
    // if it is stale, every browse and every thumbnail will fail while
    // playback the phone starts keeps working on the phone's own token, and
    // the symptom reads as a broken web UI rather than a dead credential.
    //
    // This runs before anything else talks to the server, because the
    // recovery below can change which server that is.
    let mut cfg = cfg;
    if let Err(e) = fetch_sections(&client, &cfg.server_url, &cfg.token).await {
        eprintln!("cannot read the library from {}: {e:#}", cfg.server_url);
        match recover_server(&client, &cfg).await {
            Some(found) => {
                // Stderr only, and deliberately. The web UI's notices are for
                // things that happen while someone is watching -- it adopts a
                // message that was already in the status when the page opened
                // without showing it -- and this one is always over before a
                // page can exist. The symptom it would explain is a library
                // that does not load, which recovering has just fixed.
                eprintln!("The Plex server has moved to {found}; using it for this run.");
                eprintln!(
                    "  Nothing has been written: put it in \"server_url\" in {:?} to make it stick.",
                    config_path()?
                );
                cfg.server_url = found;
            }
            None => {
                eprintln!(
                    "  Browsing and artwork in the web UI will be empty until this is fixed, while playback the phone starts keeps working on the address the phone supplies.
  If the connection was refused, the server has most likely moved: correct \"server_url\" in {:?}. If it was rejected, clear \"token\" there and restart to claim again.",
                    config_path()?
                );
            }
        }
    }

    let server_machine_id = match fetch_server_machine_id(&client, &cfg.server_url, &cfg.token).await
    {
        Ok(id) => id,
        Err(e) => {
            eprintln!("could not read server identity ({e}); timelines will lack machineIdentifier");
            String::new()
        }
    };

    spawn_registration_task(client.clone(), cfg.clone());

    // Answering GDM is what puts this player in a Plex server's client list,
    // and so in Home Assistant. See src/gdm.rs.
    gdm::spawn_responder(gdm::Player {
        name: cfg.player_name.clone(),
        resource_identifier: client_identifier().to_string(),
    });

    // Loaded before the player starts, so the equaliser is already set when
    // the first track opens a device rather than being corrected a moment
    // later.
    let settings = load_settings();

    let status: SharedStatus = Arc::new(Mutex::new(PlayerStatus {
        volume: 100,
        state: "stopped".into(),
        eq: settings.eq.clone(),
        ..Default::default()
    }));
    let levels = Arc::new(Levels::new());
    let player_tx = spawn_player_thread(status.clone(), settings.eq.clone(), levels.clone());

    // Music Assistant has no Plex player provider, so GDM above does not
    // reach it; this is the route that does. It also puts the player into
    // Home Assistant a second time, through the Music Assistant integration.
    slim::spawn(
        slim::Settings {
            enabled: settings.slim_enabled,
            name: cfg.player_name.clone(),
            server: settings.slim_server.clone(),
            mac: slim::mac_from_identifier(client_identifier()),
        },
        player_tx.clone(),
        status.clone(),
    );

    let state = AppState {
        client,
        server_url: cfg.server_url.clone(),
        server_machine_id,
        token: cfg.token.clone(),
        player_name: cfg.player_name.clone(),
        player_tx,
        status,
        queue_serial: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        thumb_cache: Arc::new(Mutex::new(ThumbCache::default())),
        // Measured: 30 usable icons out of radio-browser's top 40 come to
        // 2 MB all told, so this holds a great many and still cannot run away
        // with a Pi's memory.
        icon_cache: Arc::new(Mutex::new(ThumbCache::with_budget(16 * 1024 * 1024))),
        listing_cache: Arc::new(Mutex::new(ListingCache::default())),
        queue_source: Arc::new(Mutex::new((cfg.server_url.clone(), cfg.token.clone()))),
        settings: Arc::new(Mutex::new(settings)),
        levels,
    };

    spawn_timeline_reporter(&state);

    let app = Router::new()
        .route("/", get(index_handler))
        .route("/resources", get(resources_handler))
        .route("/player/timeline/poll", get(timeline_poll_handler))
        .route("/player/timeline/subscribe", get(timeline_subscribe_handler))
        .route("/player/timeline/unsubscribe", get(timeline_subscribe_handler))
        .route("/player/playback/playMedia", get(play_media_handler))
        .route("/player/playback/createPlayQueue", get(play_media_handler))
        .route("/player/playback/:cmd", get(playback_cmd_handler))
        .route("/api/sections", get(sections_handler))
        .route("/api/sections/:key", get(section_items_handler))
        .route("/api/browse/:rating_key", get(browse_handler))
        .route("/api/sections/:key/albums", get(section_albums_handler))
        .route("/api/sections/:key/tracks", get(section_tracks_handler))
        .route("/api/shuffle-library/:key", post(shuffle_library_handler))
        .route("/api/radio/search", get(radio_search_handler))
        .route("/api/radio/top", get(radio_top_handler))
        .route("/api/radio/play", post(radio_play_handler))
        .route("/api/radio/icon", get(radio_icon_handler))
        .route("/api/radio/favorites", get(radio_favorites_handler))
        .route("/api/radio/favorites/add", post(radio_favorite_add_handler))
        .route("/api/radio/favorites/remove", post(radio_favorite_remove_handler))
        .route("/api/rate", post(rate_handler))
        .route("/api/lyrics/:rating_key", get(lyrics_handler))
        .route("/api/search", get(search_handler))
        .route("/api/play/:rating_key", post(play_handler))
        .route("/api/play-album/:rating_key", post(play_album_handler))
        .route("/api/pause", post(pause_handler))
        .route("/api/resume", post(resume_handler))
        .route("/api/skip", post(skip_handler))
        .route("/api/stop", post(stop_handler))
        .route("/api/playpause", post(playpause_handler))
        .route("/api/prev", post(prev_handler))
        .route("/api/seek", post(seek_handler))
        .route("/api/volume", post(volume_handler))
        .route("/api/eq", post(eq_handler))
        .route("/api/skipto", post(skipto_handler))
        .route("/api/repeat", post(repeat_handler))
        .route("/api/shuffle", post(shuffle_handler))
        .route("/api/queue/add", post(queue_add_handler))
        .route("/api/queue/remove", post(queue_remove_handler))
        .route("/api/status", get(status_handler))
        .route("/api/levels", get(levels_handler))
        .route("/api/thumb", get(thumb_handler))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(("0.0.0.0", LISTEN_PORT)).await?;
    println!("RustAmp listening on http://0.0.0.0:{LISTEN_PORT}");
    axum::serve(listener, app).await?;

    Ok(())
}

// What `now_playing` makes of each mode, and the order it resolves them in.
//
// Worth pinning rather than reading off the code: the precedence has to match
// the order the player thread actually hands the audio device over in, and
// the two modes that report no position are the ones a reader is most likely
// to get wrong -- they look like ordinary playback from outside.
#[cfg(test)]
mod now_tests {
    use super::*;

    fn track() -> TrackInfo {
        TrackInfo {
            title: "Violent Delights".to_string(),
            artist: Some("CHVRCHES".to_string()),
            album: Some("Screen Violence".to_string()),
            thumb: Some("/library/metadata/1/thumb/1".to_string()),
            duration_ms: 225_000,
            ..Default::default()
        }
    }

    fn with_queue() -> PlayerStatus {
        PlayerStatus {
            queue: vec![track()],
            current_index: Some(0),
            state: "playing".to_string(),
            position_ms: 1_000,
            ..Default::default()
        }
    }

    #[test]
    fn nothing_playing_is_nothing() {
        assert!(PlayerStatus::default().now_playing().is_none());
        // A queue with no current track is not playing either.
        let mut s = with_queue();
        s.current_index = None;
        assert!(s.now_playing().is_none());
    }

    #[test]
    fn a_queue_track_carries_its_own_metadata() {
        let n = with_queue().now_playing().unwrap();
        assert_eq!(n.source, "queue");
        assert_eq!(n.title, "Violent Delights");
        assert_eq!(n.subtitle, "CHVRCHES");
        assert_eq!(n.detail.as_deref(), Some("Screen Violence"));
        assert_eq!(n.art.unwrap().kind, "plex");
        assert_eq!(n.position_ms, 1_000);
        assert_eq!(n.duration_ms, 225_000);
        assert!(n.live && n.seekable && !n.paused);
    }

    // `paused` is what the transport icon reads, so it has to mean "not
    // sounding" rather than "the user pressed pause": a track stalled waiting
    // for its bytes is neither playing nor paused.
    #[test]
    fn a_track_that_is_not_playing_is_not_live() {
        let mut s = with_queue();
        s.state = "stopped".to_string();
        let n = s.now_playing().unwrap();
        assert!(n.paused);
        assert!(!n.live);
    }

    #[test]
    fn a_station_reports_no_position_and_no_duration() {
        let mut s = with_queue();
        s.radio = Some(RadioNow {
            name: "FIP".to_string(),
            favicon: "https://example.com/fip.png".to_string(),
            ..Default::default()
        });
        let n = s.now_playing().unwrap();
        assert_eq!(n.source, "radio");
        // No ICY title yet, so the station is the title and the second line
        // would only repeat it.
        assert_eq!(n.title, "FIP");
        assert_eq!(n.subtitle, "");
        assert_eq!(n.art.unwrap().kind, "station");
        assert_eq!((n.position_ms, n.duration_ms), (0, 0));
        assert!(!n.live && !n.seekable);
    }

    #[test]
    fn an_icy_title_moves_the_station_down_a_line() {
        let s = PlayerStatus {
            radio: Some(RadioNow {
                name: "FIP".to_string(),
                title: Some("Ravel - Bolero".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let n = s.now_playing().unwrap();
        assert_eq!(n.title, "Ravel - Bolero");
        assert_eq!(n.subtitle, "FIP");
        // Nothing to show: radio-browser lists plenty of stations with no logo.
        assert!(n.art.is_none());
    }

    // The regression this refactor fixes: the page used to fall through to the
    // queue track's duration while Music Assistant was playing, and drew a
    // stream as 0:00 of whatever Plex had played last. The queue is still
    // loaded here on purpose -- nothing clears it when the server takes over.
    #[test]
    fn music_assistant_outranks_the_queue_it_interrupted() {
        let mut s = with_queue();
        s.slim = Some(SlimNow {
            paused: false,
            title: Some("CHVRCHES - Violent Delights".to_string()),
        });
        let n = s.now_playing().unwrap();
        assert_eq!(n.source, "slim");
        assert_eq!(n.title, "CHVRCHES - Violent Delights");
        assert_eq!(n.duration_ms, 0);
        assert_eq!(n.position_ms, 0);
        assert!(n.art.is_none());
        assert!(!n.seekable);
    }

    // A stream with no `icy-name` header: MA in continuous mode, or a server
    // that is not MA at all.
    #[test]
    fn a_nameless_stream_says_where_to_look() {
        let s = PlayerStatus {
            slim: Some(SlimNow {
                paused: false,
                title: None,
            }),
            ..Default::default()
        };
        let n = s.now_playing().unwrap();
        assert_eq!(n.title, "Music Assistant");
        assert!(!n.subtitle.is_empty());
    }

    // Both can be set at once -- the player thread sets `slim` on its way out
    // of the radio loop -- and the device belongs to whichever it checks
    // first, so the order here is not cosmetic.
    #[test]
    fn the_order_matches_who_owns_the_device() {
        let mut s = with_queue();
        s.radio = Some(RadioNow {
            name: "FIP".to_string(),
            ..Default::default()
        });
        assert_eq!(s.now_playing().unwrap().source, "radio");
        s.slim = Some(SlimNow {
            paused: false,
            title: None,
        });
        assert_eq!(s.now_playing().unwrap().source, "slim");
    }

    // The page tests one field to decide whether anything is playing, so an
    // absent `now` must not serialize as something truthy.
    #[test]
    fn nothing_playing_serializes_as_null() {
        let s = PlayerStatus::default();
        let out = serde_json::to_value(StatusOut {
            now: s.now_playing(),
            base: &s,
        })
        .unwrap();
        assert!(out["now"].is_null());
        // Flattened, not nested: `now` sits beside the modes it is built from.
        assert!(out["state"].is_string());
    }
}

#[cfg(test)]
mod settings_tests {
    use super::*;

    // A derived `Default` gives `false` where serde's gives `true`, and then
    // a missing settings file and an empty one behave differently -- which
    // nobody would find until a Pi wrote `{}` and SlimProto quietly stopped
    // working. This compares the two rather than trusting them to agree.
    #[test]
    fn no_file_and_an_empty_file_mean_the_same_thing() {
        let empty: Settings = serde_json::from_str("{}").expect("every field defaults");
        let fallback = Settings::default();
        assert_eq!(
            serde_json::to_value(&empty).unwrap(),
            serde_json::to_value(&fallback).unwrap()
        );
    }

    // Decision 18: a file from a newer build must survive a rollback, and one
    // from an older build must load here.
    #[test]
    fn an_unknown_field_does_not_stop_a_file_loading() {
        let s: Settings =
            serde_json::from_str(r#"{"something_from_a_later_build": 7}"#).expect("loads");
        assert!(s.slim_enabled);
    }
}

#[cfg(test)]
mod meter_tests {
    //! Same reason as `eq_tests`: what the meter reads for a given signal is
    //! a measurement, not something the code can be inspected for. These
    //! drive real buffers through `fill_samples` -- so the channel binning,
    //! the volume law and the clip count are covered along with the
    //! ballistics -- and need no Plex server and no audio device.

    use super::*;

    // Interleaved stereo, one tone, a different amplitude per channel.
    fn stereo_sine(rate: u32, secs: f32, freq: f32, amp_l: f32, amp_r: f32) -> Vec<f32> {
        let frames = (rate as f32 * secs) as usize;
        let mut v = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f32 / rate as f32;
            let x = (2.0 * std::f32::consts::PI * freq * t).sin();
            v.push(x * amp_l);
            v.push(x * amp_r);
        }
        v
    }

    // Runs a whole signal through the real sample loop, a buffer at a time,
    // with the equaliser off so what is measured is the meter.
    fn run_sized(src: Vec<f32>, volume: u8, rate: u32, channels: u16, bufsz: usize) -> Arc<Levels> {
        let levels = Arc::new(Levels::new());
        let mut eq = Equalizer::new(EqSettings::default(), rate, channels);
        let mut meter = Meter::new(levels.clone(), rate, channels);
        let mut it: Box<dyn Iterator<Item = f32>> = Box::new(src.into_iter());
        let mut buf = vec![0i16; bufsz];
        while fill_samples(&mut it, &mut buf, volume, &mut eq, &mut meter) == bufsz {}
        levels
    }

    fn run(src: Vec<f32>, volume: u8, rate: u32, channels: u16) -> Arc<Levels> {
        run_sized(src, volume, rate, channels, 4096)
    }

    #[test]
    fn a_full_scale_tone_reads_minus_three_db() {
        // RMS of a sine is 1/sqrt(2) of its peak, which is what a meter
        // should say -- not 1.0, and not the 0.636 of a rectified average.
        let l = run(stereo_sine(44100, 2.0, 440.0, 1.0, 1.0), 100, 44100, 2).read();
        assert!(
            (l.rms[0] - std::f32::consts::FRAC_1_SQRT_2).abs() < 0.02,
            "rms {:?}",
            l.rms
        );
        // Within a sample of full scale -- a sine sampled at discrete points
        // does not land exactly on its own maximum.
        assert!((l.peak[0] - 1.0).abs() < 0.001, "peak {:?}", l.peak);
        assert!(l.live);
    }

    #[test]
    fn the_meter_reads_what_the_volume_leaves() {
        // The fader is squared, so half travel is a quarter of the signal.
        // Metering before the gain would make a flat meter mean nothing
        // about whether the speakers are getting anything.
        let l = run(stereo_sine(44100, 2.0, 440.0, 1.0, 1.0), 50, 44100, 2).read();
        let want = std::f32::consts::FRAC_1_SQRT_2 * 0.25;
        assert!((l.rms[0] - want).abs() < 0.01, "rms {:?} want {want}", l.rms);
    }

    #[test]
    fn silence_reads_zero() {
        let l = run(vec![0.0; 44100 * 2], 100, 44100, 2).read();
        assert_eq!((l.rms, l.peak), ([0.0, 0.0], [0.0, 0.0]));
    }

    #[test]
    fn the_channels_are_metered_apart() {
        let l = run(stereo_sine(44100, 2.0, 440.0, 1.0, 0.0), 100, 44100, 2).read();
        assert!(l.rms[0] > 0.6, "left {:?}", l.rms);
        assert_eq!(l.rms[1], 0.0, "right {:?}", l.rms);
        assert_eq!(l.channels, 2);
    }

    #[test]
    fn a_mono_source_fills_one_bar() {
        let l = run(vec![1.0; 44100], 100, 44100, 1).read();
        assert_eq!(l.channels, 1);
        assert!(l.rms[0] > 0.9, "{:?}", l.rms);
        assert_eq!(l.rms[1], 0.0, "{:?}", l.rms);
    }

    #[test]
    fn the_channel_split_survives_a_buffer_that_ends_mid_frame() {
        // An odd buffer length leaves the next one starting half way through
        // a frame. The phase comes from the equaliser for that reason; reset
        // it per buffer and the two channels swap every time.
        // A full second, since the bar integrates over 150 ms and a shorter
        // run measures the smoother settling rather than the split.
        let mut src = Vec::new();
        for _ in 0..44100 {
            src.push(1.0);
            src.push(0.0);
        }
        let l = run_sized(src, 100, 44100, 2, 5).read();
        assert!(l.rms[0] > 0.9, "left {:?}", l.rms);
        assert_eq!(l.rms[1], 0.0, "right {:?}", l.rms);
    }

    #[test]
    fn clipping_is_counted_before_the_clamp_hides_it() {
        // Every sample is over full scale, and the clamp makes all of them
        // look like exactly full scale.
        let l = run(vec![2.0; 1000], 100, 44100, 1).read();
        assert_eq!(l.clips, 1000);
        // Exactly full scale: the clamp produces a true 1.0 every sample, and
        // the hold must stay there rather than decaying a step on each buffer
        // whose peak only ties the one already held.
        assert_eq!(l.peak[0], 1.0, "{:?}", l.peak);
        // Full scale itself is not clipping.
        let l = run(vec![1.0; 1000], 100, 44100, 1).read();
        assert_eq!(l.clips, 0);
        // Neither is a loud signal the fader has brought back inside.
        let l = run(vec![2.0; 1000], 50, 44100, 1).read();
        assert_eq!(l.clips, 0);
    }

    #[test]
    fn a_transient_is_still_on_screen_after_a_poll_or_two() {
        // Instant attack, slow release: a peak that decayed with the music
        // would be gone before any poll rate could catch it.
        let rate = 44100;
        let mut src = vec![1.0f32];
        src.extend(std::iter::repeat_n(0.0, rate as usize)); // one second
        let levels = Arc::new(Levels::new());
        let mut eq = Equalizer::new(EqSettings::default(), rate, 1);
        let mut meter = Meter::new(levels.clone(), rate, 1);
        let mut it: Box<dyn Iterator<Item = f32>> = Box::new(src.into_iter());
        let mut buf = vec![0i16; 4096];

        fill_samples(&mut it, &mut buf, 100, &mut eq, &mut meter);
        assert!((levels.read().peak[0] - 1.0).abs() < 0.001, "attack is not instant");

        // Three more buffers is about 0.28 s at this rate.
        for _ in 0..3 {
            fill_samples(&mut it, &mut buf, 100, &mut eq, &mut meter);
        }
        let held = levels.read().peak[0];
        assert!(held > 0.7, "peak fell too fast: {held}");

        // ...and it does eventually fall rather than sticking.
        while fill_samples(&mut it, &mut buf, 100, &mut eq, &mut meter) == buf.len() {}
        let later = levels.read().peak[0];
        assert!(later < held * 0.7, "peak did not fall: {held} -> {later}");
    }

    #[test]
    fn one_nan_sample_does_not_reach_the_wire() {
        // A NaN in the stream makes the smoothed value NaN for good, and
        // serde writes f32 NaN as JSON `null` -- which the page reads back as
        // a blank meter with nothing to say why. Caught on the way out.
        let l = run(vec![f32::NAN; 64], 100, 44100, 1).read();
        assert!(l.rms.iter().chain(l.peak.iter()).all(|v| v.is_finite()));
        let json = serde_json::to_string(&l).unwrap();
        assert!(!json.contains("null"), "{json}");
    }

    #[test]
    fn a_frame_stops_being_believed_once_it_is_old() {
        // Nothing zeroes the published values when playback stops -- the loop
        // simply stops writing them. Without the age check the meter would
        // sit at whatever the last buffer held and read as a player still
        // going.
        let levels = run(vec![1.0; 8192], 100, 44100, 1);
        assert!(levels.read().live);
        std::thread::sleep(Duration::from_millis(LEVELS_STALE_MS + 60));
        let l = levels.read();
        assert!(!l.live);
        assert_eq!((l.rms, l.peak), ([0.0, 0.0], [0.0, 0.0]));
    }

    #[test]
    fn nothing_is_published_before_anything_plays() {
        let l = Levels::new().read();
        assert!(!l.live);
        assert_eq!(l.clips, 0);
        assert_eq!(l.rms, [0.0, 0.0]);
    }
}

#[cfg(test)]
mod eq_tests {
    //! The equaliser is the one part of the player whose correctness cannot
    //! be read off the code: whether a band boosts what it should, by how
    //! much, is a measurement. These drive signals through it and check the
    //! answer, which needs no Plex server and no audio device.

    use super::*;

    fn settings(enabled: bool, preamp: f32, bands: Vec<f32>) -> EqSettings {
        EqSettings { enabled, preamp_db: preamp, bands }.sanitized()
    }

    // Drives a sine through one channel and reports the gain in dB, after
    // discarding the filter's start-up transient.
    fn gain_db_at(eq_settings: &EqSettings, freq: f32, rate: u32) -> f32 {
        let mut eq = Equalizer::new(eq_settings.clone(), rate, 1);
        let n = rate as usize * 2;
        let skip = rate as usize / 2;
        let mut sum_in = 0.0f64;
        let mut sum_out = 0.0f64;
        for i in 0..n {
            let t = i as f32 / rate as f32;
            let x = (2.0 * std::f32::consts::PI * freq * t).sin();
            let y = eq.process(x);
            if i >= skip {
                sum_in += (x as f64) * (x as f64);
                sum_out += (y as f64) * (y as f64);
            }
        }
        20.0 * (sum_out / sum_in).sqrt().log10() as f32
    }

    #[test]
    fn each_band_boosts_its_own_centre_frequency() {
        for (i, &f) in EQ_BANDS.iter().enumerate() {
            let mut bands = vec![0.0; EQ_BANDS.len()];
            bands[i] = 6.0;
            let got = gain_db_at(&settings(true, 0.0, bands), f, 44100);
            assert!(
                (got - 6.0).abs() < 0.6,
                "band {i} ({f} Hz): wanted +6 dB, got {got:.2} dB"
            );
        }
    }

    #[test]
    fn a_cut_is_a_cut_and_a_distant_band_is_untouched() {
        let mut bands = vec![0.0; EQ_BANDS.len()];
        bands[5] = -9.0; // 1 kHz
        let st = settings(true, 0.0, bands);
        let at_1k = gain_db_at(&st, 1000.0, 44100);
        assert!((at_1k + 9.0).abs() < 0.6, "1 kHz: got {at_1k:.2} dB");
        // Three octaves away the band should barely be felt.
        let at_125 = gain_db_at(&st, 125.0, 44100);
        assert!(at_125.abs() < 1.0, "125 Hz: got {at_125:.2} dB");
    }

    #[test]
    fn preamp_attenuates_everything_evenly() {
        let st = settings(true, -6.0, vec![0.0; EQ_BANDS.len()]);
        for f in [60.0, 400.0, 3000.0, 12000.0] {
            let got = gain_db_at(&st, f, 44100);
            assert!((got + 6.0).abs() < 0.2, "{f} Hz: got {got:.2} dB");
        }
    }

    #[test]
    fn flat_and_disabled_pass_samples_through_untouched() {
        let cases = [
            settings(true, 0.0, vec![0.0; EQ_BANDS.len()]),
            settings(false, -6.0, vec![9.0; EQ_BANDS.len()]),
        ];
        for st in cases {
            let mut eq = Equalizer::new(st.clone(), 44100, 2);
            for i in 0..10_000 {
                let x = ((i as f32) / 997.0).sin();
                assert_eq!(eq.process(x).to_bits(), x.to_bits(), "{st:?}");
            }
        }
    }

    #[test]
    fn bands_above_what_the_rate_can_carry_are_left_flat() {
        // 22050 Hz is what an AAC+ station decodes to. Nyquist is 11025, so
        // the 16 kHz band has nowhere to sit.
        let mut bands = vec![0.0; EQ_BANDS.len()];
        bands[9] = 12.0;
        let st = settings(true, 0.0, bands);
        let mut eq = Equalizer::new(st, 22050, 1);
        for i in 0..5_000 {
            let x = ((i as f32) / 31.0).sin();
            assert_eq!(eq.process(x).to_bits(), x.to_bits());
        }
    }

    #[test]
    fn the_channels_do_not_bleed_into_each_other() {
        let mut bands = vec![0.0; EQ_BANDS.len()];
        bands[5] = 12.0;
        let mut eq = Equalizer::new(settings(true, 0.0, bands), 44100, 2);
        // Left gets a signal, right gets silence. Right must stay silent.
        let mut right_peak = 0.0f32;
        for i in 0..20_000 {
            let t = i as f32 / 44100.0;
            eq.process((2.0 * std::f32::consts::PI * 1000.0 * t).sin());
            right_peak = right_peak.max(eq.process(0.0).abs());
        }
        assert_eq!(right_peak, 0.0, "signal crossed channels");
    }

    #[test]
    fn an_extreme_curve_stays_finite_and_bounded() {
        let st = settings(true, 0.0, vec![EQ_MAX_DB; EQ_BANDS.len()]);
        for rate in [22050u32, 32000, 44100, 48000, 96000] {
            let mut eq = Equalizer::new(st.clone(), rate, 2);
            let mut peak = 0.0f32;
            for i in 0..200_000 {
                // Full-scale square wave: the worst case for ringing.
                let x = if (i / 37) % 2 == 0 { 1.0 } else { -1.0 };
                let y = eq.process(x);
                assert!(y.is_finite(), "rate {rate} went non-finite at {i}");
                peak = peak.max(y.abs());
            }
            // Ten bands at +12 dB is 4x per band in the worst alignment; a
            // runaway filter would be orders of magnitude past this.
            assert!(peak < 32.0, "rate {rate} peaked at {peak}");
        }
    }

    #[test]
    fn garbage_settings_are_made_safe() {
        let st = settings(true, f32::NAN, vec![f32::NAN, 1e30, -1e30, 3.0]);
        assert_eq!(st.bands.len(), EQ_BANDS.len());
        assert_eq!(st.preamp_db, 0.0);
        assert_eq!(st.bands[0], 0.0);
        assert_eq!(st.bands[1], EQ_MAX_DB);
        assert_eq!(st.bands[2], -EQ_MAX_DB);
        assert_eq!(st.bands[3], 3.0);
        // Too many bands is truncated, not rejected.
        let long = settings(true, 0.0, vec![1.0; 40]);
        assert_eq!(long.bands.len(), EQ_BANDS.len());

        let mut eq = Equalizer::new(st, 44100, 2);
        for i in 0..10_000 {
            assert!(eq.process(((i as f32) / 13.0).sin()).is_finite());
        }
    }

    #[test]
    fn retuning_mid_stream_does_not_jump() {
        // Dragging a slider replaces coefficients between samples. The
        // output either side of that must stay continuous.
        let mut eq = Equalizer::new(
            settings(true, 0.0, vec![0.0; EQ_BANDS.len()]),
            44100,
            1,
        );
        let mut prev = 0.0f32;
        let mut worst_step = 0.0f32;
        for i in 0..44_100 {
            let t = i as f32 / 44100.0;
            let y = eq.process((2.0 * std::f32::consts::PI * 200.0 * t).sin());
            if i > 100 {
                worst_step = worst_step.max((y - prev).abs());
            }
            prev = y;
            if i % 441 == 0 {
                let g = (i / 441) as f32 * 0.25;
                let mut bands = vec![0.0; EQ_BANDS.len()];
                bands[3] = g.min(EQ_MAX_DB);
                eq.set(&settings(true, 0.0, bands));
            }
        }
        // A 200 Hz sine at 44.1 kHz steps ~0.028 per sample; a filter reset
        // would show a step of order 1.
        assert!(worst_step < 0.2, "worst step {worst_step}");
    }
}
