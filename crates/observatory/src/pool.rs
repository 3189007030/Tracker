//! Independent, bounded daily candidate collection. All records are private.
//! The caller owns the transaction that commits the whole returned pool and
//! source state together; a failed collection must never partially replace it.
use crate::scheduler::PressureGate;
use anyhow::{Context, Result, ensure};
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::{Instant, sleep, timeout};
use url::Url;

pub(crate) const MAX_POOL: usize = 100;
pub(crate) const GHOST_SAMPLE_COUNT: usize = 16;
const MAX_REQUESTS: usize = 40;
const MAX_PAGE: usize = 2 * 1024 * 1024;
const MAX_TORRENT: usize = 4 * 1024 * 1024;
// Covers the bounded official fetches plus TPB feeds while limiting
// the aggregate response-body volume of a complete collection cycle.
const MAX_COLLECTION_BYTES: usize = 128 * 1024 * 1024;
const AGENT: &str = "TrackerObservatory";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Source {
    Debian,
    Ubuntu,
    Fedora,
    Arch,
    Hjd,
    FbyLt1,
    Fby418,
    TpbRecent,
    TpbAll,
}

impl Source {
    pub fn public_label(self) -> &'static str {
        match self {
            Self::Debian => "Debian",
            Self::Ubuntu => "Ubuntu",
            Self::Fedora => "Fedora",
            Self::Arch => "Arch Linux",
            Self::TpbRecent | Self::TpbAll => "TPB",
            _ => "幽灵样本",
        }
    }
    pub fn is_forum(self) -> bool {
        matches!(self, Self::Hjd | Self::FbyLt1 | Self::Fby418)
    }
    fn is_index(self) -> bool {
        matches!(self, Self::TpbRecent | Self::TpbAll)
    }
}

/// Compatibility only. These values are ignored and never used for requests.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ForumNavigationRoots {
    pub fby_lt1: Option<String>,
    pub fby_418: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SampleRecord {
    pub info_hash: [u8; 20],
    pub pool: PoolKind,
    pub source: Source,
    /// Curated source label; forum titles and source addresses are never used.
    pub name: String,
    pub discovered_at: i64,
    /// None means hash-only, and is not evidence that the torrent is public.
    pub geometry: Option<(usize, u64, u64)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PoolKind {
    Official,
    Forum,
}

impl SampleRecord {
    pub fn public_confirmed(&self) -> bool {
        self.geometry.is_some()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PoolStatus {
    pub source: Source,
    pub status: String,
    pub retry_at: i64,
    #[serde(default)]
    pub error_category: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
pub struct PreviousPool {
    pub samples: Vec<SampleRecord>,
    pub sources: Vec<PoolStatus>,
}

#[derive(Serialize, Deserialize)]
pub struct PoolUpdate {
    pub samples: Vec<SampleRecord>,
    pub sources: Vec<PoolStatus>,
    pub collected_at: i64,
}

const SOURCES: [Source; 6] = [
    Source::Debian,
    Source::Ubuntu,
    Source::Fedora,
    Source::Arch,
    Source::TpbRecent,
    Source::TpbAll,
];
fn root(source: Source) -> Option<&'static str> {
    match source {
        Source::Debian => Some("https://cdimage.debian.org/debian-cd/current/amd64/bt-cd/"),
        Source::Ubuntu => Some("https://releases.ubuntu.com/"),
        Source::Fedora => Some("https://torrent.fedoraproject.org/torrents.json"),
        Source::Arch => Some("https://archlinux.org/download/"),
        Source::TpbRecent => Some("https://apibay.org/precompiled/data_top100_48h.json"),
        Source::TpbAll => Some("https://apibay.org/precompiled/data_top100_all.json"),
        Source::Hjd | Source::FbyLt1 | Source::Fby418 => None,
    }
}

/// Strict origin/path allowlist; even URLs extracted from approved pages are untrusted.
fn allowed(source: Source, url: &Url) -> bool {
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port_or_known_default() != Some(443)
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path().contains('%')
    {
        return false;
    }
    let p = url.path();
    match source {
        Source::Debian => {
            url.host_str() == Some("cdimage.debian.org")
                && p.starts_with("/debian-cd/current/amd64/bt-cd/")
        }
        Source::Ubuntu => url.host_str() == Some("releases.ubuntu.com") && p.starts_with('/'),
        Source::Fedora => {
            url.host_str() == Some("torrent.fedoraproject.org")
                && (p == "/torrents.json" || p.starts_with("/torrents/"))
        }
        Source::Arch => {
            url.host_str() == Some("archlinux.org")
                && (p == "/download/" || p.starts_with("/releng/releases/"))
        }
        Source::Hjd | Source::FbyLt1 | Source::Fby418 => false,
        Source::TpbRecent | Source::TpbAll => {
            url.host_str() == Some("apibay.org")
                && (p == "/robots.txt"
                    || p == "/precompiled/data_top100_48h.json"
                    || p == "/precompiled/data_top100_all.json")
        }
    }
}

fn is_official_torrent(source: Source, url: &Url) -> bool {
    if !allowed(source, url) {
        return false;
    }
    if url.path().ends_with(".torrent") {
        return true;
    }
    if source != Source::Arch {
        return false;
    }
    let Some(date) = url
        .path()
        .strip_prefix("/releng/releases/")
        .and_then(|p| p.strip_suffix("/torrent/"))
    else {
        return false;
    };
    date.len() == 10
        && date.bytes().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                b == b'.'
            } else {
                b.is_ascii_digit()
            }
        })
}

struct Collector {
    requests: usize,
    last: HashMap<String, Instant>,
    retry_at: HashMap<Source, i64>,
    now: i64,
    gate: Option<PressureGate>,
    deadline: Instant,
    interrupted: bool,
    received_bytes: usize,
}
impl Collector {
    async fn admitted(&mut self) -> bool {
        let blocked = match &self.gate {
            Some(gate) => !gate.read().await.sources(),
            None => false,
        };
        if blocked || Instant::now() >= self.deadline {
            self.interrupted = true;
        }
        !self.interrupted
    }

    fn account_bytes(&mut self, count: usize) -> Result<()> {
        self.received_bytes = self.received_bytes.saturating_add(count);
        ensure!(
            self.received_bytes <= MAX_COLLECTION_BYTES,
            "collection byte budget exhausted"
        );
        Ok(())
    }
    async fn fetch(&mut self, source: Source, url: &Url, limit: usize) -> Result<Vec<u8>> {
        ensure!(allowed(source, url), "unapproved source URL");
        ensure!(self.admitted().await, "collection paused");
        ensure!(
            self.requests < MAX_REQUESTS,
            "source request budget exhausted"
        );
        let current = current_time(self.now);
        if self.retry_at.get(&source).copied().unwrap_or(0) > current {
            anyhow::bail!("source deferred");
        }
        let host = url.host_str().context("missing host")?;
        if let Some(last) = self.last.get(host) {
            let wait = Duration::from_secs(2).saturating_sub(last.elapsed());
            if !wait.is_zero() {
                sleep(wait).await;
            }
        }
        ensure!(self.admitted().await, "collection paused");
        self.requests += 1;
        self.last.insert(host.to_string(), Instant::now());
        let addresses =
            timeout(Duration::from_secs(5), tokio::net::lookup_host((host, 443))).await??;
        let mut found: Vec<SocketAddr> = Vec::new();
        for address in addresses.take(32) {
            ensure!(
                crate::peer::public_ip(address.ip()),
                "non-public DNS response"
            );
            found.push(address);
        }
        let address = *found.first().context("no public DNS address")?;
        ensure!(self.admitted().await, "collection paused");
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .resolve(host, address)
            .user_agent(AGENT)
            .timeout(Duration::from_secs(12))
            .build()?;
        let mut response = client.get(url.clone()).send().await?;
        if matches!(response.status().as_u16(), 403 | 429 | 502 | 503)
            || response
                .headers()
                .contains_key(reqwest::header::RETRY_AFTER)
        {
            let status = response.status().as_u16();
            let raw = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|h| h.to_str().ok());
            let received = current_time(self.now);
            let delay = retry_after(raw, received).max(1800);
            // Same exact host shares a pause across source IDs, including TPB feeds.
            for item in SOURCES {
                if root(item)
                    .and_then(|s| Url::parse(s).ok())
                    .and_then(|x| x.host_str().map(str::to_string))
                    .as_deref()
                    == Some(host)
                {
                    let until = self.retry_at.entry(item).or_default();
                    *until = (*until).max(received.saturating_add(delay));
                }
            }
            if status == 502 {
                anyhow::bail!("http_502");
            }
            anyhow::bail!("source deferred");
        }
        if response.status().as_u16() == 404 && url.path() == "/robots.txt" {
            return Ok(b"User-agent: *\nDisallow:\n".to_vec());
        }
        ensure!(
            response.status().is_success(),
            "source response was not successful"
        );
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            self.account_bytes(chunk.len())?;
            ensure!(
                body.len().saturating_add(chunk.len()) <= limit,
                "source response too large"
            );
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

fn current_time(fallback: i64) -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(fallback)
        .max(fallback)
}

fn retry_after(value: Option<&str>, now: i64) -> i64 {
    let Some(value) = value else { return 1800 };
    if !value.trim().is_empty() && value.trim().bytes().all(|x| x.is_ascii_digit()) {
        return value
            .trim()
            .parse::<u64>()
            .ok()
            .and_then(|seconds| i64::try_from(seconds).ok())
            .unwrap_or(i64::MAX);
    }
    if let Ok(date) = httpdate::parse_http_date(value) {
        return date
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_secs()).ok())
            .unwrap_or(now)
            .saturating_sub(now)
            .max(0);
    }
    1800
}

// Conservative robots parser. Unsupported directives or malformed rules defer
// the entire source rather than infer permission. Select the most-specific user
// agent group and the longest applicable path rule, with Allow winning ties.
type RobotsGroup = (Vec<String>, Vec<(bool, String)>);

fn robots_allow(bytes: &[u8], path: &str) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let mut groups: Vec<RobotsGroup> = Vec::new();
    let mut agents = Vec::new();
    let mut rules = Vec::new();
    let mut had_rules = false;
    for raw in text.lines().take(100_000) {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let Some((key, val)) = line.split_once(':') else {
            return false;
        };
        let key = key.trim().to_ascii_lowercase();
        let val = val.trim();
        match key.as_str() {
            "user-agent" => {
                if had_rules {
                    groups.push((std::mem::take(&mut agents), std::mem::take(&mut rules)));
                    had_rules = false;
                }
                if val.is_empty() {
                    return false;
                }
                agents.push(val.to_ascii_lowercase());
            }
            "allow" | "disallow" => {
                if agents.is_empty() {
                    return false;
                }
                had_rules = true;
                if !val.is_empty() {
                    if !val.starts_with('/')
                        || val.contains('*')
                        || val.contains('$')
                        || val.contains('%')
                    {
                        return false;
                    }
                    rules.push((key == "allow", val.to_string()));
                }
            }
            "sitemap" | "crawl-delay" | "host" => (),
            _ => return false,
        }
    }
    if !agents.is_empty() {
        groups.push((agents, rules));
    }
    // An empty or comment-only robots file has no disallow rules. Malformed
    // directives have already returned false above.
    if groups.is_empty() {
        return true;
    }
    let agent = AGENT.to_ascii_lowercase();
    let match_len = |names: &[String]| {
        names
            .iter()
            .filter_map(|name| {
                if name == "*" {
                    Some(0)
                } else if agent.contains(name) {
                    Some(name.len())
                } else {
                    None
                }
            })
            .max()
    };
    let Some(best) = groups
        .iter()
        .filter_map(|(names, _)| match_len(names))
        .max()
    else {
        return false;
    };
    let mut result = (0usize, true);
    for (names, rules) in groups {
        if match_len(&names) != Some(best) {
            continue;
        }
        for (allow, prefix) in rules {
            if path.starts_with(&prefix)
                && (prefix.len() > result.0 || (prefix.len() == result.0 && allow))
            {
                result = (prefix.len(), allow);
            }
        }
    }
    result.1
}

fn sample_from_torrent(source: Source, bytes: &[u8], now: i64) -> Option<SampleRecord> {
    let geometry = crate::samples::validate_torrent(bytes).ok()?;
    let name = official_name(bytes).unwrap_or_else(|| source.public_label().into());
    Some(SampleRecord {
        info_hash: geometry.info_hash,
        pool: PoolKind::Official,
        source,
        name,
        discovered_at: now,
        geometry: Some((
            geometry.piece_count,
            geometry.piece_length,
            geometry.total_length,
        )),
    })
}

fn safe_name(raw: &str) -> Option<String> {
    let clean: String = raw
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.' | '+' | '(' | ')'))
        .take(80)
        .collect();
    let clean = clean.trim();
    (!clean.is_empty()).then(|| clean.to_string())
}
fn official_name(bytes: &[u8]) -> Option<String> {
    use bt_protocol::bencode::Value;
    let Value::Dict(top) = bt_protocol::bencode::decode(bytes).ok()? else {
        return None;
    };
    let Some(Value::Dict(info)) = top.get(b"info".as_slice()) else {
        return None;
    };
    let Some(Value::Bytes(name)) = info.get(b"name".as_slice()) else {
        return None;
    };
    safe_name(std::str::from_utf8(name).ok()?)
}
fn hash_sample(source: Source, value: &str, now: i64) -> Option<SampleRecord> {
    if value.len() != 40 || !value.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut info_hash = [0u8; 20];
    hex::decode_to_slice(value, &mut info_hash).ok()?;
    if !source.is_index() || is_ghost_hash(&info_hash) {
        return None;
    }
    Some(SampleRecord {
        info_hash,
        pool: PoolKind::Official,
        source,
        name: "TPB".into(),
        discovered_at: now,
        geometry: None,
    })
}

async fn index_samples(c: &mut Collector, source: Source, now: i64) -> Result<Vec<SampleRecord>> {
    let url = Url::parse(root(source).context("source_not_configured")?)?;
    let robots = url.join("/robots.txt")?;
    let policy = c.fetch(source, &robots, 256 * 1024).await?;
    ensure!(
        robots_allow(&policy, url.path()),
        "robots policy not confirmed"
    );
    let body = c.fetch(source, &url, MAX_PAGE).await?;
    let values: Vec<Value> = serde_json::from_slice(&body)?;
    let items: Vec<_> = values
        .into_iter()
        .take(1000)
        .filter_map(|v| {
            let mut item = hash_sample(source, v.get("info_hash").and_then(Value::as_str)?, now)?;
            item.name = v
                .get("name")
                .and_then(Value::as_str)
                .and_then(safe_name)
                .unwrap_or_else(|| "TPB".into());
            Some(item)
        })
        .collect();
    ensure!(!items.is_empty(), "no recognized index samples");
    Ok(items)
}

async fn official(c: &mut Collector, source: Source, now: i64) -> Result<Vec<SampleRecord>> {
    let root = Url::parse(root(source).context("source_not_configured")?)?;
    let body = c.fetch(source, &root, MAX_PAGE).await?;
    let mut links = Vec::new();
    if source == Source::Fedora {
        let releases: Vec<Value> = serde_json::from_slice(&body)?;
        for release in releases.iter().rev().take(200) {
            if let Some(torrents) = release.get("torrents").and_then(Value::as_array) {
                for item in torrents.iter().take(200) {
                    if let Some(name) = item.get("torrent").and_then(Value::as_str)
                        && name.len() <= 200
                        && name.ends_with(".torrent")
                        && name
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
                    {
                        links.push(root.join(&format!("/torrents/{name}"))?);
                    }
                }
            }
        }
    } else {
        let text = std::str::from_utf8(&body)?;
        let mut subpages = Vec::new();
        for part in text.split(['\"', '\'']).take(4096) {
            if let Ok(link) = root.join(part)
                && allowed(source, &link)
            {
                if is_official_torrent(source, &link) {
                    links.push(link);
                } else if link.path().ends_with('/') && link != root {
                    subpages.push(link);
                }
            }
        }
        subpages.sort_by(|a, b| b.as_str().cmp(a.as_str()));
        subpages.dedup();
        for page in subpages.into_iter().take(2) {
            if let Ok(bytes) = c.fetch(source, &page, MAX_PAGE).await
                && let Ok(text) = std::str::from_utf8(&bytes)
            {
                for part in text.split(['\"', '\'']).take(4096) {
                    if let Ok(link) = page.join(part)
                        && allowed(source, &link)
                        && is_official_torrent(source, &link)
                    {
                        links.push(link);
                    }
                }
            }
        }
    }
    links.sort_by(|a, b| b.as_str().cmp(a.as_str()));
    links.dedup();
    let mut samples = Vec::new();
    let mut seen = HashSet::new();
    for link in links.into_iter().take(4) {
        if let Ok(bytes) = c.fetch(source, &link, MAX_TORRENT).await
            && let Some(item) = sample_from_torrent(source, &bytes, now)
            && seen.insert(item.info_hash)
        {
            samples.push(item);
        }
    }
    ensure!(!samples.is_empty(), "no validated public samples");
    Ok(samples)
}

/// The legacy forum slot now contains only locally constructed diagnostic hashes.
pub fn ghost_samples(now: i64) -> Vec<SampleRecord> {
    use sha1::{Digest, Sha1};
    (0..GHOST_SAMPLE_COUNT)
        .map(|i| {
            let mut hasher = Sha1::new();
            hasher.update(format!("tracker-observatory:ghost:v1:sample-{}", i).as_bytes());
            let info_hash: [u8; 20] = hasher.finalize().into();
            SampleRecord {
                info_hash,
                pool: PoolKind::Forum,
                source: Source::Hjd,
                name: "幽灵样本".into(),
                discovered_at: now,
                geometry: None,
            }
        })
        .collect()
}

pub fn is_ghost_hash(hash: &[u8; 20]) -> bool {
    use sha1::{Digest, Sha1};
    (0..GHOST_SAMPLE_COUNT).any(|i| {
        let mut hasher = Sha1::new();
        hasher.update(format!("tracker-observatory:ghost:v1:sample-{}", i).as_bytes());
        let expected: [u8; 20] = hasher.finalize().into();
        expected == *hash
    })
}

pub async fn collect_daily(
    previous: &PreviousPool,
    now: i64,
    _forum_api_origin: Option<&str>,
    _navigation: &ForumNavigationRoots,
) -> Result<PoolUpdate> {
    Ok(collect_turn(previous, now, None, 0).await?.update)
}

pub(crate) struct Collection {
    pub(crate) update: PoolUpdate,
    pub(crate) next: usize,
    pub(crate) interrupted: bool,
}

// A soft deadline stops new requests. Let the last bounded request return so
// its shared-host retry deadline survives even when the pressure changes.
pub(crate) async fn collect_turn(
    previous: &PreviousPool,
    now: i64,
    gate: Option<PressureGate>,
    start: usize,
) -> Result<Collection> {
    ensure!(now >= 0, "invalid clock");
    let mut collector = Collector {
        requests: 0,
        last: HashMap::new(),
        retry_at: previous
            .sources
            .iter()
            .map(|x| (x.source, x.retry_at))
            .collect(),
        now,
        gate,
        deadline: Instant::now() + Duration::from_secs(75),
        interrupted: false,
        received_bytes: 0,
    };
    let mut old_first: HashMap<[u8; 20], i64> = HashMap::new();
    for item in &previous.samples {
        old_first
            .entry(item.info_hash)
            .and_modify(|x| *x = (*x).min(item.discovered_at))
            .or_insert(item.discovered_at);
    }
    let mut all = ghost_samples(now);
    let mut states = vec![PoolStatus {
        source: Source::Hjd,
        status: "ok".into(),
        retry_at: 0,
        error_category: None,
    }];
    let start = start % SOURCES.len();
    let mut next = (start + 1) % SOURCES.len();
    for offset in 0..SOURCES.len() {
        let index = (start + offset) % SOURCES.len();
        let source = SOURCES[index];
        let mut result = if !collector.admitted().await {
            Err(anyhow::anyhow!("source deferred"))
        } else {
            next = (index + 1) % SOURCES.len();
            if source.is_index() {
                index_samples(&mut collector, source, now).await
            } else {
                official(&mut collector, source, now).await
            }
        };
        if result.is_ok()
            && collector.retry_at.get(&source).copied().unwrap_or(0) > current_time(now)
        {
            result = Err(anyhow::anyhow!("source deferred"));
        }
        let status = if result.is_ok() { "ok" } else { "deferred" };
        let error_category = result.as_ref().err().map(|e| {
            match e.to_string().as_str() {
                "http_502" => "http_502",
                "robots_denied" => "robots_denied",
                "source_not_configured" => "source_not_configured",
                _ => "source_deferred",
            }
            .to_string()
        });
        let items = match result {
            Ok(items) => items,
            Err(_) => previous
                .samples
                .iter()
                .filter(|x| x.source == source)
                .cloned()
                .collect(),
        };
        all.extend(items);
        states.push(PoolStatus {
            source,
            status: status.into(),
            retry_at: 0,
            error_category,
        });
    }
    for state in &mut states {
        state.retry_at = collector.retry_at.get(&state.source).copied().unwrap_or(0);
    }
    Ok(Collection {
        update: PoolUpdate {
            samples: select_daily(all, &old_first),
            sources: states,
            collected_at: now,
        },
        next,
        interrupted: collector.interrupted,
    })
}

fn select_daily(all: Vec<SampleRecord>, old_first: &HashMap<[u8; 20], i64>) -> Vec<SampleRecord> {
    let (mut official, mut forum, mut index) = (Vec::new(), Vec::new(), Vec::new());
    for item in all {
        if item.source.is_forum() {
            forum.push(item);
        } else if is_ghost_hash(&item.info_hash) {
            continue;
        } else if item.source.is_index() {
            index.push(item);
        } else {
            official.push(item);
        }
    }
    let mut rng = rand::rng();
    official.shuffle(&mut rng);
    forum.shuffle(&mut rng);
    index.shuffle(&mut rng);
    let mut selected = Vec::new();
    let mut seen = HashSet::new();
    let mut counts = [0usize; 2];
    // Official distributions get first claim; forum gets second; TPB fills
    // remaining software slots only after both earlier sets are fixed.
    for group in [official, forum, index] {
        for mut item in group {
            let is_forum = item.source.is_forum();
            let slot = usize::from(is_forum);
            if counts[slot] >= MAX_POOL || !seen.insert(item.info_hash) {
                continue;
            }
            item.pool = if is_forum {
                PoolKind::Forum
            } else {
                PoolKind::Official
            };
            item.name = if is_forum {
                "幽灵样本".into()
            } else {
                safe_name(&item.name).unwrap_or_else(|| item.source.public_label().into())
            };
            if let Some(first) = old_first.get(&item.info_hash) {
                item.discovered_at = item.discovered_at.min(*first);
            }
            counts[slot] += 1;
            selected.push(item);
        }
    }
    selected
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn arch_extensionless_torrents_are_downloads_not_directories() {
        let valid =
            Url::parse("https://archlinux.org/releng/releases/2026.11.01/torrent/").unwrap();
        assert!(is_official_torrent(Source::Arch, &valid));
        for value in [
            "https://archlinux.org/releng/releases/2026.11.01/",
            "https://archlinux.org/releng/releases/latest/torrent/",
            "https://archlinux.org/releng/releases/2026.11.01/torrent/?token=x",
            "https://example.org/releng/releases/2026.11.01/torrent/",
        ] {
            assert!(!is_official_torrent(
                Source::Arch,
                &Url::parse(value).unwrap()
            ));
        }
        assert!(!is_official_torrent(Source::Debian, &valid));
    }
    #[test]
    fn body_budget_is_global() {
        let mut collector = Collector {
            requests: 0,
            last: HashMap::new(),
            retry_at: HashMap::new(),
            now: 0,
            gate: None,
            interrupted: false,
            deadline: Instant::now(),
            received_bytes: 0,
        };
        assert!(collector.account_bytes(MAX_COLLECTION_BYTES - 1).is_ok());
        assert!(collector.account_bytes(1).is_ok());
        assert!(collector.account_bytes(1).is_err());
    }
    #[tokio::test]
    async fn paused_turn_preserves_software_and_replaces_legacy_forum_data() {
        let mut previous = PreviousPool::default();
        let mut old = ghost_samples(1).remove(0);
        old.source = Source::Fby418;
        old.info_hash = [42; 20];
        previous.samples.push(old);
        previous
            .samples
            .push(hash_sample(Source::TpbAll, &"01".repeat(20), 1).unwrap());
        previous.sources.push(PoolStatus {
            source: Source::TpbAll,
            status: "deferred".into(),
            retry_at: i64::MAX,
            error_category: None,
        });
        let gate = std::sync::Arc::new(tokio::sync::RwLock::new(
            crate::scheduler::Pressure::Critical,
        ));
        let turn = collect_turn(&previous, 5, Some(gate), 2).await.unwrap();
        assert!(turn.interrupted);
        assert_eq!(turn.update.samples.len(), GHOST_SAMPLE_COUNT + 1);
        assert!(
            turn.update
                .samples
                .iter()
                .all(|s| !s.source.is_forum() || is_ghost_hash(&s.info_hash))
        );
        assert!(
            turn.update
                .sources
                .iter()
                .any(|s| s.source == Source::TpbAll && s.retry_at == i64::MAX)
        );
        assert!(SOURCES.iter().all(|s| !s.is_forum()));
    }

    #[test]
    fn robots_group_and_longest_rule() {
        assert!(robots_allow(b"", "/precompiled/data_top100_48h.json"));
        assert!(robots_allow(
            b"# one\n\n # another\n",
            "/precompiled/data_top100_48h.json"
        ));
        assert!(!robots_allow(b"User-agent: *\nDisallow: /\n", "/bt/"));
        assert!(robots_allow(
            b"User-agent: *\nDisallow: /\nAllow: /bt/\n",
            "/bt/"
        ));
        assert!(!robots_allow(b"User-agent: *\nDisallow: /bt/*\n", "/bt/"));
        assert!(!robots_allow(b"garbage", "/bt/"));
    }
    #[test]
    fn approved_paths_and_hashes() {
        assert!(!allowed(
            Source::TpbAll,
            &Url::parse("https://apibay.org/precompiled/data_top100_all.json?x=1").unwrap()
        ));
        assert!(!allowed(
            Source::TpbAll,
            &Url::parse("https://apibay.org@evil.example/precompiled/data_top100_all.json")
                .unwrap()
        ));
        assert!(
            hash_sample(
                Source::TpbAll,
                "0123456789012345678901234567890123456789",
                1
            )
            .is_some()
        );
        assert!(hash_sample(Source::TpbAll, "xyz", 1).is_none());
        assert_eq!(Source::TpbAll.public_label(), "TPB");
    }
    #[test]
    fn daily_selection_prioritizes_official_then_forum_then_tpb() {
        let sample = |source, byte| SampleRecord {
            info_hash: [byte; 20],
            pool: PoolKind::Official,
            source,
            name: "label".into(),
            discovered_at: 20,
            geometry: None,
        };
        let result = select_daily(
            vec![
                sample(Source::TpbAll, 1),
                sample(Source::TpbRecent, 2),
                sample(Source::Debian, 1),
                sample(Source::Hjd, 2),
                sample(Source::TpbAll, 3),
            ],
            &HashMap::from([([1; 20], 10)]),
        );
        assert_eq!(result.len(), 3);
        let one = result.iter().find(|s| s.info_hash == [1; 20]).unwrap();
        assert_eq!(one.source, Source::Debian);
        assert_eq!(one.discovered_at, 10);
        let two = result.iter().find(|s| s.info_hash == [2; 20]).unwrap();
        assert_eq!(two.source, Source::Hjd);
        assert_eq!(two.pool, PoolKind::Forum);
        assert_eq!(two.name, "幽灵样本");
        let three = result.iter().find(|s| s.info_hash == [3; 20]).unwrap();
        assert_eq!(three.pool, PoolKind::Official);
        assert_eq!(three.source, Source::TpbAll);
    }
    #[test]
    fn ghost_samples_generate_deterministic_hashes_and_match() {
        let samples = ghost_samples(100);
        assert_eq!(samples.len(), 16);
        for s in &samples {
            assert!(is_ghost_hash(&s.info_hash));
            assert_eq!(s.pool, PoolKind::Forum);
            assert_eq!(s.name, "幽灵样本");
        }
        assert!(!is_ghost_hash(&[0u8; 20]));
    }
}
