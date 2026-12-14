//! Bounded source discovery and per-address-family protocol observations.
use crate::{
    Config,
    scheduler::{self, Lane, Pressure, PressureGate, Progress, pressure_allows},
    stats::refresh_pressure,
    store::{Store, normalize},
};
use anyhow::{Context, Result};
use bt_protocol::bencode::{Value, decode};
use hickory_resolver::{TokioAsyncResolver, error::ResolveErrorKind};
use serde::Deserialize;
use sha1::{Digest, Sha1};
use std::{
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};
use tracker_model::{Observation, unix_now};
use url::Url;

struct StopMonitor(tokio::task::JoinHandle<()>);
impl Drop for StopMonitor {
    fn drop(&mut self) {
        self.0.abort();
    }
}
#[derive(Deserialize)]
struct Sources {
    tracker_lists: Vec<String>,
    #[serde(default)]
    seed_endpoints: Vec<String>,
}

fn public_ip(ip: IpAddr) -> bool {
    crate::peer::public_ip(ip)
}
fn deadline(now: i64, delay: u64) -> i64 {
    (i128::from(now) + i128::from(delay)).min(i128::from(i64::MAX)) as i64
}
fn retry_delay(value: Option<&str>, now: std::time::SystemTime) -> u64 {
    value
        .and_then(|s| {
            let s = s.trim();
            if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
                return Some(s.parse::<u64>().unwrap_or(u64::MAX));
            }
            httpdate::parse_http_date(s)
                .ok()?
                .duration_since(now)
                .ok()
                .map(|d| {
                    d.as_secs()
                        .saturating_add(if d.subsec_nanos() > 0 { 1 } else { 0 })
                })
        })
        .unwrap_or(1800)
        .max(1800)
}
fn local_network_error(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut next = Some(error);
    while let Some(e) = next {
        if let Some(io) = e.downcast_ref::<std::io::Error>()
            && matches!(
                io.kind(),
                std::io::ErrorKind::AddrNotAvailable
                    | std::io::ErrorKind::NetworkUnreachable
                    | std::io::ErrorKind::NetworkDown
            )
        {
            return true;
        }
        next = e.source();
    }
    false
}
async fn pinned(host: &str, port: u16, family: Option<bool>) -> Result<Vec<SocketAddr>> {
    if let Ok(ip) = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    {
        anyhow::ensure!(public_ip(ip), "non-public address");
        return Ok(if family.is_none_or(|v| ip.is_ipv6() == v) {
            vec![SocketAddr::new(ip, port)]
        } else {
            Vec::new()
        });
    }
    let resolver = TokioAsyncResolver::tokio_from_system_conf()?;
    let mut result = Vec::new();
    if family != Some(true) {
        match tokio::time::timeout(Duration::from_secs(5), resolver.ipv4_lookup(host)).await? {
            Ok(answer) => {
                for item in answer.iter() {
                    let ip: IpAddr = item.to_string().parse()?;
                    anyhow::ensure!(public_ip(ip), "non-public A answer");
                    result.push(SocketAddr::new(ip, port));
                }
            }
            Err(e) => {
                if !matches!(e.kind(), ResolveErrorKind::NoRecordsFound { .. }) {
                    return Err(e.into());
                }
            }
        }
    }
    if family != Some(false) {
        match tokio::time::timeout(Duration::from_secs(5), resolver.ipv6_lookup(host)).await? {
            Ok(answer) => {
                for item in answer.iter() {
                    let ip: IpAddr = item.to_string().parse()?;
                    anyhow::ensure!(public_ip(ip), "non-public AAAA answer");
                    result.push(SocketAddr::new(ip, port));
                }
            }
            Err(e) => {
                if !matches!(e.kind(), ResolveErrorKind::NoRecordsFound { .. }) {
                    return Err(e.into());
                }
            }
        }
    }
    Ok(result)
}

/// Read system DNS TXT; malformed/temporary errors defer rather than probing.
async fn policy_allows(host: &str, scheme: &str, port: u16) -> Result<bool> {
    if host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .is_ok()
    {
        return Ok(true);
    }
    let resolver = TokioAsyncResolver::tokio_from_system_conf()?;
    let lookup = tokio::time::timeout(Duration::from_secs(3), resolver.txt_lookup(host)).await?;
    let answer = match lookup {
        Ok(a) => a,
        Err(e) => match e.kind() {
            ResolveErrorKind::NoRecordsFound { .. } => return Ok(true),
            _ => return Err(e.into()),
        },
    };
    let mut count = 0;
    for record in answer.iter() {
        count += 1;
        anyhow::ensure!(count <= 32, "too many TXT records");
        let mut data = Vec::new();
        for part in record.txt_data() {
            data.extend_from_slice(part);
        }
        anyhow::ensure!(data.len() <= 4096, "TXT too long");
        let words: Vec<_> = data
            .split(|b| b.is_ascii_whitespace())
            .filter(|w| !w.is_empty())
            .collect();
        if words.first().copied() != Some(b"BITTORRENT".as_slice()) {
            continue;
        }
        anyhow::ensure!(words.len() <= 128, "TXT policy too long");
        let wanted = format!("{}:{}", if scheme == "udp" { "UDP" } else { "TCP" }, port);
        if !words.iter().skip(1).any(|w| *w == wanted.as_bytes()) {
            return Ok(false);
        }
    }
    Ok(true)
}
async fn client_for(
    url: &Url,
    family: Option<bool>,
) -> Result<Option<(reqwest::Client, SocketAddr)>> {
    let host = url.host_str().context("missing host")?;
    let port = url.port_or_known_default().unwrap_or(80);
    let addresses = pinned(host, port, family).await?;
    let Some(address) = addresses.first().copied() else {
        return Ok(None);
    };
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(12))
        .resolve(host, address)
        .build()?;
    Ok(Some((client, address)))
}
async fn source(url: &str) -> Result<(Vec<String>, Option<u64>)> {
    let url = Url::parse(url)?;
    anyhow::ensure!(
        url.scheme() == "https"
            && matches!(
                url.host_str(),
                Some("raw.githubusercontent.com" | "newtrackon.com")
            )
            && url.username().is_empty()
            && url.password().is_none(),
        "unapproved source"
    );
    let (client, _) = client_for(&url, None).await?.context("no source address")?;
    let mut response = client.get(url).send().await?;
    if matches!(response.status().as_u16(), 403 | 429 | 503)
        || response
            .headers()
            .contains_key(reqwest::header::RETRY_AFTER)
    {
        let delay = retry_delay(
            response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|x| x.to_str().ok()),
            std::time::SystemTime::now(),
        );
        return Ok((Vec::new(), Some(delay)));
    }
    anyhow::ensure!(
        response.status().is_success(),
        "source returned non-success"
    );
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        anyhow::ensure!(
            body.len() + chunk.len() <= 2 * 1024 * 1024,
            "source too large"
        );
        body.extend_from_slice(&chunk);
    }
    Ok((
        String::from_utf8(body)?
            .lines()
            .filter_map(normalize)
            .take(20_000)
            .collect(),
        None,
    ))
}

const MAX_HEALTH_BODY: usize = 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum HttpHealthReply {
    Accepted { interval: u64, min_interval: u64 },
    Rejected,
    Invalid,
}

fn valid_expanded_peer(value: &Value) -> bool {
    let Value::Dict(peer) = value else {
        return false;
    };
    let Some(Value::Bytes(raw_ip)) = peer.get(b"ip".as_slice()) else {
        return false;
    };
    let Ok(host) = std::str::from_utf8(raw_ip) else {
        return false;
    };
    if host.is_empty()
        || host.len() > 253
        || host.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return false;
    }
    if host.parse::<IpAddr>().is_err() && url::Host::parse(host).is_err() {
        return false;
    }
    if !matches!(peer.get(b"port".as_slice()), Some(Value::Int(port)) if (1..=65535).contains(port))
    {
        return false;
    }
    match peer.get(b"peer id".as_slice()) {
        None => true,
        Some(Value::Bytes(id)) => id.len() == 20,
        _ => false,
    }
}

fn classify_http_health(data: &[u8]) -> HttpHealthReply {
    if data.len() > MAX_HEALTH_BODY {
        return HttpHealthReply::Invalid;
    }
    let Ok(Value::Dict(dict)) = decode(data) else {
        return HttpHealthReply::Invalid;
    };
    if let Some(reason) = dict.get(b"failure reason".as_slice()) {
        return if matches!(reason, Value::Bytes(_)) {
            HttpHealthReply::Rejected
        } else {
            HttpHealthReply::Invalid
        };
    }
    let Some(Value::Int(interval)) = dict.get(b"interval".as_slice()) else {
        return HttpHealthReply::Invalid;
    };
    if *interval <= 0 {
        return HttpHealthReply::Invalid;
    }
    if let Some(peers6) = dict.get(b"peers6".as_slice())
        && !matches!(peers6, Value::Bytes(bytes) if bytes.len().is_multiple_of(18))
    {
        return HttpHealthReply::Invalid;
    }
    match dict.get(b"peers".as_slice()) {
        None => (),
        Some(Value::Bytes(bytes)) if bytes.len().is_multiple_of(6) => (),
        Some(Value::List(peers)) if peers.iter().all(valid_expanded_peer) => (),
        _ => return HttpHealthReply::Invalid,
    }
    let min_interval = match dict.get(b"min interval".as_slice()) {
        Some(Value::Int(value)) if *value > 0 => *value as u64,
        _ => 0,
    };
    HttpHealthReply::Accepted {
        interval: *interval as u64,
        min_interval,
    }
}

/// Apply exactly the classification used for persisted health observations.
fn apply_http_health(data: &[u8], obs: &mut Observation) -> Option<u64> {
    match classify_http_health(data) {
        HttpHealthReply::Accepted {
            interval,
            min_interval,
        } => {
            obs.result = "accepted".into();
            obs.protocol_reply = true;
            Some(interval.max(min_interval))
        }
        HttpHealthReply::Rejected => {
            obs.result = "unknown".into();
            obs.error_category = Some("tracker_rejection".into());
            obs.protocol_reply = true;
            None
        }
        HttpHealthReply::Invalid => {
            obs.result = "failed".into();
            obs.error_category = Some("invalid_protocol".into());
            obs.protocol_reply = false;
            None
        }
    }
}

async fn probe_http(id: &str, url: &Url, ipv6: bool) -> (Observation, u64, u64, Option<IpAddr>) {
    let started = Instant::now();
    let mut defer_secs = 1800u64;
    let mut host_backoff = 0u64;
    let mut actual_ip = None;
    let mut classified_at = None;
    let mut obs = Observation {
        observed_at: unix_now(),
        endpoint_id: id.into(),
        family: if ipv6 { "ipv6" } else { "ipv4" }.into(),
        stage: "announce".into(),
        result: "unknown".into(),
        ..Default::default()
    };
    let result: Result<()> = async {
        let host=url.host_str().context("host")?; let port=url.port_or_known_default().unwrap_or(80);
        if !policy_allows(host,url.scheme(),port).await? { obs.error_category=Some("operator_denied".into()); return Ok(()); }
        let Some((client,address))=client_for(url,Some(ipv6)).await? else { obs.error_category=Some("family_unavailable".into()); return Ok(()); };
        actual_ip=Some(address.ip());
        // Keep the address even when the request later times out: diagnostics
        // must distinguish a stale/changed address from an unreachable one.
        obs.target_ip=Some(address.ip().to_string());
        let digest=Sha1::digest(url.as_str().as_bytes());
        let hash = digest.iter().map(|b|format!("%{b:02X}")).collect::<String>();
        let peer_id=if ipv6 {"-TO1000-abcdefghijk6"} else {"-TO1000-abcdefghijk4"};
        let target=format!("{}?info_hash={}&peer_id={}&port=6881&uploaded=0&downloaded=0&left=1&compact=1&numwant=0",url,hash,peer_id);
        let mut response=match client.get(&target).send().await { Ok(v)=>v,Err(e)=>{ if local_network_error(&e) {obs.error_category=Some("local_unavailable".into());} else if e.is_timeout() {obs.result="failed".into();obs.error_category=Some("timeout".into());} else if e.is_connect() {obs.result="failed".into();obs.error_category=Some("transport".into());} else {obs.error_category=Some("local_or_network_unknown".into());} return Ok(()); } };
        let status=response.status().as_u16(); obs.http_status=Some(status);
        if let Some(value)=response.headers().get(reqwest::header::RETRY_AFTER).and_then(|x|x.to_str().ok()) {host_backoff=retry_delay(Some(value),std::time::SystemTime::now());defer_secs=defer_secs.max(host_backoff);}
        if status==429 || status==503 || status==403 {
            defer_secs=retry_delay(response.headers().get(reqwest::header::RETRY_AFTER).and_then(|x|x.to_str().ok()),std::time::SystemTime::now());
            host_backoff=defer_secs;
            obs.error_category=Some(if status==429 { "rate_limited" } else { "http_error" }.into());
            if status!=429 { obs.result="failed".into(); }
            return Ok(());
        }
        if !(200..300).contains(&status) { obs.result="failed".into(); obs.error_category=Some("http_error".into()); return Ok(()); }
        let mut data=Vec::new(); while let Some(chunk)=response.chunk().await? { anyhow::ensure!(data.len()+chunk.len()<=MAX_HEALTH_BODY,"response too large");data.extend_from_slice(&chunk); }
        if let Some(interval) = apply_http_health(&data, &mut obs) {
            defer_secs=defer_secs.max(interval);
            classified_at=Some(unix_now());
            obs.latency_ms=Some(started.elapsed().as_secs_f64()*1000.0);
            // Best-effort stopped for this exact synthetic identity.
            if host_backoff==0 { let _ = client.get(format!("{target}&event=stopped")).send().await; }
        }
        Ok(())
    }.await;
    if result.is_err() {
        obs.error_category = Some("local_or_network_unknown".into());
    }
    obs.observed_at = classified_at.unwrap_or_else(unix_now);
    if obs.latency_ms.is_none() {
        obs.latency_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
    }
    (obs, defer_secs, host_backoff, actual_ip)
}

async fn probe_udp(id: &str, url: &Url, ipv6: bool) -> (Observation, u64, u64, Option<IpAddr>) {
    use bt_protocol::{
        AnnounceEvent, AnnounceRequest, decode_udp_announce_response, decode_udp_connect_response,
        encode_udp_announce_request, encode_udp_connect_request,
    };
    let started = Instant::now();
    let mut obs = Observation {
        observed_at: unix_now(),
        endpoint_id: id.into(),
        family: if ipv6 { "ipv6" } else { "ipv4" }.into(),
        stage: "announce".into(),
        result: "unknown".into(),
        ..Default::default()
    };
    let mut defer = 1800u64;
    let mut classified_at = None;
    let mut actual_ip = None;
    let mut sent = false;
    let result: Result<()> = async {
        let host = url.host_str().context("missing host")?;
        let port = url.port().unwrap_or(80);
        if !policy_allows(host, "udp", port).await? {
            obs.error_category = Some("operator_denied".into());
            return Ok(());
        }
        let Some(address) = pinned(host, port, Some(ipv6)).await?.first().copied() else {
            obs.error_category = Some("family_unavailable".into());
            return Ok(());
        };
        actual_ip = Some(address.ip());
        // Record the selected address before any I/O, so a later timeout still
        // reports which origin address the probe actually contacted.
        obs.target_ip = Some(address.ip().to_string());
        let sock = tokio::net::UdpSocket::bind(if ipv6 { "[::]:0" } else { "0.0.0.0:0" }).await?;
        sock.connect(address).await?;
        let mut data = [0u8; 65507];
        let tx = rand::random::<u32>();
        sock.send(&encode_udp_connect_request(tx)).await?;
        sent = true;
        let n = tokio::time::timeout(Duration::from_secs(5), sock.recv(&mut data)).await??;
        let conn = decode_udp_connect_response(&data[..n], tx)?;
        obs.protocol_reply = true;
        let tx2 = rand::random::<u32>();
        let request = AnnounceRequest {
            info_hash: Sha1::digest(url.as_str().as_bytes()).into(),
            peer_id: if ipv6 {
                *b"-TO1000-abcdefghijk6"
            } else {
                *b"-TO1000-abcdefghijk4"
            },
            ip: sock.local_addr()?.ip(),
            port: 6881,
            uploaded: 0,
            downloaded: 0,
            left: 1,
            event: AnnounceEvent::None,
            numwant: 0,
        };
        sock.send(&encode_udp_announce_request(conn, tx2, &request))
            .await?;
        let n = tokio::time::timeout(Duration::from_secs(5), sock.recv(&mut data)).await??;
        if n >= 8
            && u32::from_be_bytes(data[0..4].try_into()?) == 3
            && u32::from_be_bytes(data[4..8].try_into()?) == tx2
        {
            obs.error_category = Some("tracker_rejection".into());
            return Ok(());
        }
        let response = decode_udp_announce_response(&data[..n], tx2, ipv6)?;
        defer = defer.max(response.interval as u64);
        obs.result = "accepted".into();
        classified_at = Some(unix_now());
        obs.latency_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
        let mut stop = request;
        stop.event = AnnounceEvent::Stopped;
        let _ = sock
            .send(&encode_udp_announce_request(conn, rand::random(), &stop))
            .await;
        Ok(())
    }
    .await;
    if let Err(error) = result {
        if sent
            && error
                .downcast_ref::<tokio::time::error::Elapsed>()
                .is_some()
        {
            obs.result = "failed".into();
            obs.error_category = Some("timeout".into());
        } else {
            obs.error_category = Some("local_or_network_unknown".into());
        }
    }
    obs.observed_at = classified_at.unwrap_or_else(unix_now);
    if obs.latency_ms.is_none() {
        obs.latency_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
    }
    (obs, defer, 0, actual_ip)
}

fn compact_peers(data: &[u8], v6: bool) -> Vec<SocketAddr> {
    let width = if v6 { 18 } else { 6 };
    if !data.len().is_multiple_of(width) {
        return Vec::new();
    }
    data.chunks_exact(width)
        .filter_map(|part| {
            let addr = if v6 {
                IpAddr::V6(std::net::Ipv6Addr::from(
                    <[u8; 16]>::try_from(&part[..16]).ok()?,
                ))
            } else {
                IpAddr::V4(std::net::Ipv4Addr::new(part[0], part[1], part[2], part[3]))
            };
            let port = u16::from_be_bytes([part[width - 2], part[width - 1]]);
            (port > 0 && public_ip(addr)).then_some(SocketAddr::new(addr, port))
        })
        .take(32)
        .collect()
}

#[derive(Debug)]
struct ActivityHttpReply {
    interval: u64,
    peers: Vec<SocketAddr>,
    has_reported_peers: bool,
}

// Validate with the same policy as health; extraction deliberately never
// resolves a peer hostname or connects to a peer.
fn activity_http_body(body: &[u8]) -> std::result::Result<ActivityHttpReply, HttpHealthReply> {
    let interval = match classify_http_health(body) {
        HttpHealthReply::Accepted {
            interval,
            min_interval,
        } => interval.max(min_interval),
        other => return Err(other),
    };
    let Ok(Value::Dict(dict)) = decode(body) else {
        return Err(HttpHealthReply::Invalid);
    };
    let mut peers = Vec::new();
    let mut has_reported_peers = false;
    for (field, v6) in [(b"peers".as_slice(), false), (b"peers6".as_slice(), true)] {
        match dict.get(field) {
            Some(Value::Bytes(raw)) => {
                has_reported_peers |= !raw.is_empty();
                peers.extend(compact_peers(raw, v6));
            }
            Some(Value::List(rows)) if !v6 => {
                has_reported_peers |= !rows.is_empty();
                for row in rows.iter().take(32) {
                    if let Value::Dict(peer) = row
                        && let (Some(Value::Bytes(ip)), Some(Value::Int(port))) =
                            (peer.get(b"ip".as_slice()), peer.get(b"port".as_slice()))
                        && let Ok(ip) = std::str::from_utf8(ip).unwrap_or("").parse::<IpAddr>()
                        && (1..=65535).contains(port)
                        && public_ip(ip)
                    {
                        peers.push(SocketAddr::new(ip, *port as u16));
                    }
                }
            }
            None => (),
            // classify_http_health already checked the type and lengths.
            _ => return Err(HttpHealthReply::Invalid),
        }
    }
    peers.truncate(32);
    Ok(ActivityHttpReply {
        interval,
        peers,
        has_reported_peers,
    })
}

#[derive(Debug)]
struct ActivityFault {
    category: &'static str,
    result: &'static str,
}
impl std::fmt::Display for ActivityFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.category)
    }
}
impl std::error::Error for ActivityFault {}
fn activity_fault(category: &'static str, result: &'static str) -> anyhow::Error {
    ActivityFault { category, result }.into()
}
fn apply_activity_http(body: &[u8], announce: &mut Observation) -> Result<ActivityHttpReply> {
    match activity_http_body(body) {
        Ok(parsed) => {
            announce.protocol_reply = true;
            Ok(parsed)
        }
        Err(HttpHealthReply::Rejected) => {
            announce.protocol_reply = true;
            Err(activity_fault("tracker_rejection", "unknown"))
        }
        Err(_) => Err(activity_fault("invalid_protocol", "failed")),
    }
}
fn activity_success(announce: &mut Observation, peers: &[SocketAddr], has_reported_peers: bool) {
    if peers.is_empty() && has_reported_peers {
        announce.error_category = Some("peers_unusable".into());
    }
    announce.result = if peers.is_empty() && !has_reported_peers {
        "empty"
    } else {
        "accepted"
    }
    .into();
}
fn activity_http_status(status: u16) -> Option<(&'static str, &'static str)> {
    match status {
        429 => Some(("rate_limited", "unknown")),
        200..=299 => None,
        _ => Some(("http_error", "failed")),
    }
}
struct ActivityOutcome {
    delay: u64,
    backoff: bool,
    peers: Vec<SocketAddr>,
    bitmaps: usize,
    coverage: Option<f64>,
    stages: Vec<Observation>,
}
fn activity_event(id: &str, family: bool, stage: &str) -> Observation {
    Observation {
        endpoint_id: id.into(),
        family: if family { "ipv6" } else { "ipv4" }.into(),
        stage: stage.into(),
        observed_at: unix_now(),
        result: "unknown".into(),
        ..Default::default()
    }
}
async fn observe_sample(
    id: &str,
    url: &Url,
    sample: &crate::samples::Sample,
    ipv6: bool,
    gate: &PressureGate,
) -> ActivityOutcome {
    use bt_protocol::{
        AnnounceEvent, AnnounceRequest, decode_udp_announce_response, decode_udp_connect_response,
        encode_http_announce_query, encode_udp_announce_request, encode_udp_connect_request,
    };
    let mut announce = activity_event(id, ipv6, "sample_announce");
    let started = Instant::now();
    let mut delay = 1800u64;
    let mut backoff = false;
    let run = async {
        let host = url
            .host_str()
            .ok_or_else(|| activity_fault("local_unavailable", "unknown"))?;
        let port = url.port_or_known_default().unwrap_or(80);
        let policy = policy_allows(host, url.scheme(), port)
            .await
            .map_err(|_| activity_fault("local_unavailable", "unknown"))?;
        if !policy {
            return Err(activity_fault("operator_denied", "unknown"));
        }
        let mut request = AnnounceRequest {
            info_hash: sample.info_hash,
            peer_id: *b"-TO1000-abcdefghijkl",
            ip: if ipv6 {
                "::".parse().unwrap()
            } else {
                "0.0.0.0".parse().unwrap()
            },
            port: 6881,
            uploaded: 0,
            downloaded: 0,
            left: 1,
            event: AnnounceEvent::None,
            numwant: 20,
        };
        if url.scheme() == "udp" {
            let address = pinned(host, port, Some(ipv6))
                .await
                .map_err(|_| activity_fault("local_unavailable", "unknown"))?
                .first()
                .copied()
                .ok_or_else(|| activity_fault("family_unavailable", "unknown"))?;
            let socket = tokio::net::UdpSocket::bind(if ipv6 { "[::]:0" } else { "0.0.0.0:0" })
                .await
                .map_err(|_| activity_fault("local_unavailable", "unknown"))?;
            socket
                .connect(address)
                .await
                .map_err(|_| activity_fault("local_unavailable", "unknown"))?;
            let mut buf = [0u8; 65507];
            let tx = rand::random();
            socket
                .send(&encode_udp_connect_request(tx))
                .await
                .map_err(|_| activity_fault("transport", "failed"))?;
            let n = tokio::time::timeout(Duration::from_secs(5), socket.recv(&mut buf))
                .await
                .map_err(|_| activity_fault("timeout", "failed"))?
                .map_err(|_| activity_fault("transport", "failed"))?;
            let conn = decode_udp_connect_response(&buf[..n], tx)
                .map_err(|_| activity_fault("invalid_protocol", "failed"))?;
            announce.protocol_reply = true;
            let tx = rand::random();
            socket
                .send(&encode_udp_announce_request(conn, tx, &request))
                .await
                .map_err(|_| activity_fault("transport", "failed"))?;
            let n = tokio::time::timeout(Duration::from_secs(5), socket.recv(&mut buf))
                .await
                .map_err(|_| activity_fault("timeout", "failed"))?
                .map_err(|_| activity_fault("transport", "failed"))?;
            if n >= 8
                && u32::from_be_bytes(buf[..4].try_into().unwrap()) == 3
                && u32::from_be_bytes(buf[4..8].try_into().unwrap()) == tx
            {
                return Err(activity_fault("tracker_rejection", "unknown"));
            }
            let response = decode_udp_announce_response(&buf[..n], tx, ipv6)
                .map_err(|_| activity_fault("invalid_protocol", "failed"))?;
            delay = u64::from(response.interval).max(1800);
            announce.observed_at = unix_now();
            announce.latency_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
            request.event = AnnounceEvent::Stopped;
            let _ = socket
                .send(&encode_udp_announce_request(conn, rand::random(), &request))
                .await;
            let is_ghost = crate::pool::is_ghost_hash(&sample.info_hash);
            if is_ghost && (!response.peers.is_empty() || response.complete > 0) {
                return Err(activity_fault("poisoned_peers", "failed"));
            }
            let has_reported_peers = !response.peers.is_empty();
            Ok((
                response
                    .peers
                    .into_iter()
                    .filter(|p| p.port() > 0 && public_ip(p.ip()))
                    .take(32)
                    .collect::<Vec<_>>(),
                has_reported_peers,
            ))
        } else {
            let (client, _) = client_for(url, Some(ipv6))
                .await
                .map_err(|_| activity_fault("local_unavailable", "unknown"))?
                .ok_or_else(|| activity_fault("family_unavailable", "unknown"))?;
            let target = format!("{}?{}", url, encode_http_announce_query(&request));
            let mut response = client.get(&target).send().await.map_err(|e| {
                if local_network_error(&e) {
                    activity_fault("local_unavailable", "unknown")
                } else if e.is_timeout() {
                    activity_fault("timeout", "failed")
                } else if e.is_connect() {
                    activity_fault("transport", "failed")
                } else {
                    activity_fault("unknown", "unknown")
                }
            })?;
            let status = response.status().as_u16();
            announce.http_status = Some(status);
            let explicit = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|x| x.to_str().ok())
                .map(|s| retry_delay(Some(s), std::time::SystemTime::now()));
            if let Some(d) = explicit {
                delay = delay.max(d);
                backoff = true;
            }
            if matches!(status, 429 | 403 | 503) {
                delay = delay.max(explicit.unwrap_or(1800));
                backoff = true;
            }
            if let Some((category, result)) = activity_http_status(status) {
                return Err(activity_fault(category, result));
            }
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|e| {
                if e.is_timeout() {
                    activity_fault("timeout", "failed")
                } else {
                    activity_fault("transport", "failed")
                }
            })? {
                if body.len() + chunk.len() > MAX_HEALTH_BODY {
                    return Err(activity_fault("invalid_protocol", "failed"));
                }
                body.extend_from_slice(&chunk);
            }
            let parsed = apply_activity_http(&body, &mut announce)?;
            announce.observed_at = unix_now();
            announce.latency_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
            delay = delay.max(parsed.interval);
            if !backoff {
                request.event = AnnounceEvent::Stopped;
                let stop = client.get(format!("{}?{}", url, encode_http_announce_query(&request)));
                let _ = tokio::time::timeout(Duration::from_secs(1), stop.send()).await;
            }
            let is_ghost = crate::pool::is_ghost_hash(&sample.info_hash);
            if is_ghost && (!parsed.peers.is_empty() || parsed.has_reported_peers) {
                return Err(activity_fault("poisoned_peers", "failed"));
            }
            Ok((parsed.peers, parsed.has_reported_peers))
        }
    };
    // Bound the announce separately from the eight 3s peer observations so
    // a slow peer cannot discard an upstream deadline or a completed result.
    let result = tokio::time::timeout(Duration::from_secs(22), run).await;
    let peers = match result {
        Ok(Ok((peers, has_reported_peers))) => {
            activity_success(&mut announce, &peers, has_reported_peers);
            peers
        }
        Ok(Err(error)) => {
            let fault = error.downcast_ref::<ActivityFault>();
            announce.result = fault.map(|f| f.result).unwrap_or("unknown").into();
            announce.error_category = Some(fault.map(|f| f.category).unwrap_or("unknown").into());
            Vec::new()
        }
        Err(_) => {
            announce.error_category = Some("budget_exhausted".into());
            Vec::new()
        }
    };
    if announce.latency_ms.is_none() {
        announce.observed_at = unix_now();
        announce.latency_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
    }
    let mut stages = vec![announce];
    let mut seen = std::collections::HashSet::new();
    let mut handshakes = Vec::new();
    let mut bitmaps = Vec::new();
    let mut attempted = [0usize; 2];
    let mut succeeded = [0usize; 2];
    let mut timed_out = [false; 2];
    let mut interrupted = false;
    let mut local_error = [false; 2];
    for peer in peers.into_iter().filter(|p| seen.insert(*p)).take(8) {
        if !pressure_allows(gate).await {
            interrupted = true;
            break;
        }
        let family = usize::from(peer.is_ipv6());
        attempted[family] += 1;
        match crate::peer::observe_peer(
            peer,
            sample.info_hash,
            *b"-TO1000-abcdefghijkl",
            sample.piece_count,
            Duration::from_secs(3),
        )
        .await
        {
            Ok(e) => {
                if e.handshake {
                    succeeded[family] += 1;
                    handshakes.push(peer);
                }
                if let Some(bits) = e.bitmap {
                    bitmaps.push(bits);
                }
            }
            Err(e) => {
                if local_network_error(e.as_ref()) {
                    local_error[family] = true;
                } else if e.downcast_ref::<tokio::time::error::Elapsed>().is_some() {
                    timed_out[family] = true;
                }
            }
        }
    }
    interrupted |= !pressure_allows(gate).await;
    for family in 0..2 {
        if attempted[family] > 0 && (succeeded[family] > 0 || !(interrupted || local_error[family]))
        {
            let mut handshake = activity_event(id, family == 1, "handshake");
            handshake.result = if succeeded[family] == 0 {
                "failed"
            } else {
                "accepted"
            }
            .into();
            if succeeded[family] == 0 {
                handshake.error_category = Some(
                    if timed_out[family] {
                        "timeout"
                    } else {
                        "handshake_failed"
                    }
                    .into(),
                );
            }
            stages.push(handshake);
        }
    }
    let coverage = crate::peer::union_coverage(
        &bitmaps,
        sample.piece_count,
        sample.piece_length,
        sample.total_length,
    );
    ActivityOutcome {
        delay,
        backoff,
        peers: handshakes,
        bitmaps: bitmaps.len(),
        coverage,
        stages,
    }
}

const SOURCE_CHECK_INTERVAL: i64 = 6 * 3600;
const SOURCE_RETRY_DELAY: i64 = 15 * 60;
const SOURCE_CHECK_BUDGET: Duration = Duration::from_secs(60);

fn begin_discovery(store: &Store, now: i64) -> Result<bool> {
    if store
        .value("sources_completed_at")?
        .is_some_and(|at| at > 0 && now.saturating_sub(at) < SOURCE_CHECK_INTERVAL)
        || store
            .value("sources_attempted_at")?
            .is_some_and(|at| now.saturating_sub(at) < SOURCE_RETRY_DELAY)
    {
        return Ok(false);
    }
    // Persist before any fallible or cancellable work. A timeout or process
    // restart must neither look successful nor cause a retry every minute.
    store.set_value("sources_attempted_at", now)?;
    Ok(true)
}

async fn discovery_completed(
    work: impl std::future::Future<Output = Result<bool>>,
    budget: Duration,
) -> bool {
    match tokio::time::timeout(budget, work).await {
        Ok(Ok(complete)) => complete,
        // Do not log errors that may contain private source URLs.
        Ok(Err(_)) => {
            tracing::warn!("source check failed; retry deferred");
            false
        }
        Err(_) => {
            tracing::warn!("source check timed out; retry deferred");
            false
        }
    }
}

fn finish_discovery(store: &Store, complete: bool, now: i64) -> Result<()> {
    if complete {
        store.set_value("sources_completed_at", now)?;
    }
    Ok(())
}

// Only owned inputs cross the task boundary. The scheduler remains the sole
// writer of the database, including host backoff and discovery checkpoints.
#[derive(Default)]
struct ListUpdate {
    items: std::collections::BTreeSet<String>,
    pauses: std::collections::HashMap<String, i64>,
    skipped: std::collections::HashSet<String>,
    next: usize,
    completed: bool,
    lists: usize,
}

async fn fetch_lists(
    urls: Vec<String>,
    start: usize,
    gate: PressureGate,
    mut update: ListUpdate,
) -> ListUpdate {
    let count = urls.len();
    let work = async {
        let mut complete = true;
        for offset in 0..count {
            if !gate.read().await.sources() {
                return Ok(false);
            }
            let index = (start + offset) % count;
            update.next = (index + 1) % count;
            let url = &urls[index];
            let host = source_host(url);
            if update.skipped.contains(&host)
                || update.pauses.get(&host).is_some_and(|at| *at > unix_now())
            {
                complete = false;
                continue;
            }
            match source(url).await {
                Ok((_, Some(delay))) => {
                    update.pauses.insert(host, deadline(unix_now(), delay));
                    complete = false;
                }
                Ok((items, None)) => {
                    for item in items {
                        if update.items.len() == 20_000 {
                            break;
                        }
                        update.items.insert(item);
                    }
                    update.lists += 1;
                }
                Err(_) => complete = false,
            }
            if offset + 1 < count {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
        Ok(complete)
    };
    let completed = discovery_completed(work, SOURCE_CHECK_BUDGET).await;
    update.completed = completed;
    update
}

fn source_host(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|host| format!("source:{host}")))
        .unwrap_or_default()
}

enum SourceOutput {
    Lists(ListUpdate),
    Pool(crate::pool::Collection),
}

type SourceTasks = tokio::task::JoinSet<Result<SourceOutput>>;

fn start_lists(
    config: &Config,
    store: &mut Store,
    gate: &PressureGate,
    jobs: &mut SourceTasks,
) -> Result<()> {
    let text = std::fs::read_to_string(&config.settings.sources_file)?;
    let sources: Sources = toml::from_str(&text)?;
    store.ingest(&sources.seed_endpoints, &config.settings.service_aliases)?;
    let urls = sources.tracker_lists;
    let count = urls.len();
    if count == 0 {
        store.finish_baseline()?;
        return finish_discovery(store, true, unix_now());
    }
    let start = store
        .value("tracker_list_cursor")?
        .unwrap_or(0)
        .rem_euclid(count as i64) as usize;
    let mut update = ListUpdate::default();
    let now = unix_now();
    for url in &urls {
        let host = source_host(url);
        if store.paused(&host, now)? {
            // The exact pause remains in SQLite. Skip this host for this pass.
            update.skipped.insert(host);
        }
    }
    store.set_value("tracker_list_cursor", ((start + 1) % count) as i64)?;
    let gate = gate.clone();
    jobs.spawn(async move {
        Ok(SourceOutput::Lists(
            fetch_lists(urls, start, gate, update).await,
        ))
    });
    Ok(())
}

async fn health_task(
    id: String,
    url: Url,
    ipv6: bool,
    gate: PressureGate,
) -> (
    String,
    Observation,
    u64,
    u64,
    Option<tracker_model::Infrastructure>,
) {
    let host = url.host_str().unwrap_or_default().to_string();
    let (obs, defer, host_delay, ip) = if url.scheme() == "udp" {
        probe_udp(&id, &url, ipv6).await
    } else {
        probe_http(&id, &url, ipv6).await
    };
    let infrastructure = if (obs.protocol_reply || obs.http_status.is_some())
        && let Some(ip) = ip
        && *gate.read().await == Pressure::Clear
    {
        Some(crate::infrastructure::lookup(ip).await)
    } else {
        None
    };
    (host, obs, defer, host_delay.max(5), infrastructure)
}

type Health = (String, Url, bool);

async fn health_batch(
    config: &Config,
    store: &mut Store,
    batch: &[Health],
    gate: &PressureGate,
) -> Result<usize> {
    let mut tasks = tokio::task::JoinSet::new();
    for (id, url, ipv6) in batch {
        if tasks.len() >= gate.read().await.health() {
            break;
        }
        let host = url.host_str().unwrap_or_default();
        let family = if *ipv6 { "ipv6" } else { "ipv4" };
        let now = unix_now();
        if store.paused(host, now)? || !store.announce_allowed(id, family, "health", now)? {
            continue;
        }
        store.pause(host, deadline(now, 5))?;
        store.defer_announce(
            id,
            family,
            "health",
            deadline(now, config.settings.interval_seconds),
        )?;
        tasks.spawn(health_task(id.clone(), url.clone(), *ipv6, gate.clone()));
    }
    let mut tick = tokio::time::interval(Duration::from_secs(15));
    tick.tick().await;
    let mut settled = 0usize;
    while !tasks.is_empty() {
        tokio::select! {
            result=tasks.join_next()=>if let Some(Ok((host,event,defer,backoff,infrastructure)))=result {
                if let Some(infra)=infrastructure {store.save_infrastructure(&host,&infra)?;}
                store.defer_announce(&event.endpoint_id,&event.family,"health",deadline(unix_now(),defer.max(config.settings.interval_seconds)))?;
                store.record(&event)?;
                store.pause(&host,deadline(unix_now(),backoff))?;settled+=1;
            },
            _=tick.tick()=>{publish(config,store).await?;},
        }
    }
    Ok(settled)
}

type Activity = (String, Url, String, crate::samples::Sample, String, bool);
fn choose_due_family(prefer_v6: bool, ipv4_due: bool, ipv6_due: bool) -> Option<bool> {
    match (ipv4_due, ipv6_due) {
        (false, false) => None,
        (true, false) => Some(false),
        (false, true) => Some(true),
        (true, true) => Some(prefer_v6),
    }
}
fn health_candidates(store: &Store, now: i64) -> Result<Vec<Health>> {
    let mut hosts = std::collections::HashSet::new();
    let mut health = Vec::new();
    for (id, raw, ipv6) in store.due_targets(now)? {
        let url = Url::parse(&raw)?;
        let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
        let family = if ipv6 { "ipv6" } else { "ipv4" };
        if store.paused(&host, now)?
            || hosts.contains(&host)
            || !store.announce_allowed(&id, family, "health", now)?
        {
            continue;
        }
        hosts.insert(host);
        health.push((id, url, ipv6));
        if health.len() >= 256 {
            break;
        }
    }
    Ok(health)
}
// Walk the oldest-first target list once per turn. A missing software sample
// at one endpoint must not let an available ghost consume the reserved slot.
fn activity_candidates(
    store: &Store,
    targets: &mut impl Iterator<Item = (String, String)>,
    width: usize,
    lane: Lane,
) -> Result<Vec<Activity>> {
    let mut hosts = std::collections::HashSet::new();
    let mut batch = Vec::new();
    for _ in 0..width.min(scheduler::EXTERNAL_LIMIT) {
        for (id, raw) in targets.by_ref() {
            let url = Url::parse(&raw)?;
            let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
            let now = unix_now();
            if hosts.contains(&host) || store.paused(&host, now)? {
                continue;
            }
            let selected = store.next_sample_in(&id, lane.pool())?;
            let Some((source, item)) = selected else {
                continue;
            };
            if crate::pool::is_ghost_hash(&item.info_hash) != (lane == Lane::Ghost) {
                continue;
            }
            let resource = hex::encode(item.info_hash);
            let v4 = store.announce_allowed(&id, "ipv4", &resource, now)?;
            let v6 = store.announce_allowed(&id, "ipv6", &resource, now)?;
            let prefer_v6 = match url.host() {
                Some(url::Host::Ipv4(_)) => false,
                Some(url::Host::Ipv6(_)) => true,
                _ => rand::random(),
            };
            let Some(family) = choose_due_family(prefer_v6, v4, v6) else {
                continue;
            };
            hosts.insert(host);
            batch.push((id, url, source, item, resource, family));
            break;
        }
    }
    Ok(batch)
}

async fn activity_batch(
    config: &Config,
    store: &mut Store,
    batch: &[Activity],
    gate: &PressureGate,
    progress: &mut Progress,
) -> Result<()> {
    let mut tasks = tokio::task::JoinSet::new();
    for (id, url, source, item, resource, family) in batch {
        let pressure = *gate.read().await;
        if tasks.len() >= pressure.background() {
            progress.deferred += 1;
            break;
        }
        let ghost = crate::pool::is_ghost_hash(&item.info_hash);
        let host = url.host_str().unwrap_or_default();
        let family_name = if *family { "ipv6" } else { "ipv4" };
        let now = unix_now();
        if (ghost && !matches!(pressure, Pressure::Clear | Pressure::Logical))
            || store.paused(host, now)?
            || !store.announce_allowed(id, family_name, resource, now)?
        {
            continue;
        }
        store.mark_activity(id, now)?;
        store.pause(host, deadline(now, 5))?;
        store.defer_announce(
            id,
            family_name,
            resource,
            deadline(now, config.settings.interval_seconds),
        )?;
        let (id, url, source, item, resource, family) = (
            id.clone(),
            url.clone(),
            source.clone(),
            item.clone(),
            resource.clone(),
            *family,
        );
        let gate = gate.clone();
        tasks.spawn(async move {
            let report = observe_sample(&id, &url, &item, family, &gate).await;
            (id, url, source, item, resource, family, ghost, report)
        });
    }
    let mut tick = tokio::time::interval(Duration::from_secs(15));
    tick.tick().await;
    while !tasks.is_empty() {
        let result = tokio::select! {
            result = tasks.join_next() => result,
            _ = tick.tick() => {
                publish(config, store).await?;
                continue;
            }
        };
        let Some(Ok((id, url, source, item, resource, family, ghost, report))) = result else {
            progress.deferred += 1;
            continue;
        };
        let now = unix_now();
        store.defer_announce(
            &id,
            if family { "ipv6" } else { "ipv4" },
            &resource,
            deadline(now, report.delay.max(config.settings.interval_seconds)),
        )?;
        if report.backoff {
            store.pause(
                url.host_str().unwrap_or_default(),
                deadline(now, report.delay),
            )?;
        }
        store.sample_evidence(crate::store::ActivityEvidence {
            endpoint: &id,
            source: &source,
            sample: &item,
            peers: &report.peers,
            bitmaps: report.bitmaps as u64,
            coverage: report.coverage,
            stages: &report.stages,
        })?;
        if ghost {
            progress.ghost += 1;
        } else {
            progress.real += 1;
            progress.real_replies += usize::from(
                report
                    .stages
                    .iter()
                    .any(|event| event.stage == "sample_announce" && event.protocol_reply),
            );
            progress.handshakes += report.peers.len();
        }
    }
    Ok(())
}

async fn publish(config: &Config, store: &mut Store) -> Result<()> {
    let _ = crate::stats::collect(store).await;
    store.publish(config.settings.interval_seconds, &config.settings.own_hosts)
}

fn commit_sources(
    store: &mut Store,
    turn: crate::pool::Collection,
    progress: &mut Progress,
) -> Result<()> {
    let succeeded = turn
        .update
        .sources
        .iter()
        .filter(|s| !s.source.is_forum() && s.status == "ok")
        .count();
    store.set_value("pool_resume", i64::from(turn.interrupted || succeeded == 0))?;
    store.set_value("pool_source_cursor", turn.next as i64)?;
    store.replace_pool(turn.update)?;
    progress.sources += succeeded;
    progress.deferred += usize::from(turn.interrupted || succeeded == 0);
    Ok(())
}

pub(crate) struct Runner {
    gate: PressureGate,
    _monitor: Option<StopMonitor>,
    jobs: SourceTasks,
}

impl Runner {
    pub(crate) async fn new() -> Self {
        let gate: PressureGate = std::sync::Arc::new(tokio::sync::RwLock::new(Pressure::Unknown));
        let monitor = if let Ok(client) = crate::stats::client() {
            let mut tick = tokio::time::interval(Duration::from_secs(scheduler::MONITOR_SECS));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            tick.tick().await;
            refresh_pressure(&client, &gate).await;
            let gate = gate.clone();
            Some(StopMonitor(tokio::spawn(async move {
                loop {
                    tick.tick().await;
                    refresh_pressure(&client, &gate).await;
                }
            })))
        } else {
            None
        };
        Self {
            gate,
            _monitor: monitor,
            jobs: SourceTasks::new(),
        }
    }

    pub(crate) fn collecting(&self) -> bool {
        !self.jobs.is_empty()
    }

    fn drain(&mut self, config: &Config, store: &mut Store, progress: &mut Progress) -> Result<()> {
        while let Some(result) = self.jobs.try_join_next() {
            match result {
                Ok(Ok(SourceOutput::Lists(update))) => {
                    for (host, until) in update.pauses {
                        store.pause(&host, until)?;
                    }
                    let items: Vec<_> = update.items.into_iter().collect();
                    store.ingest(&items, &config.settings.service_aliases)?;
                    store.finish_baseline()?;
                    store.set_value("tracker_list_cursor", update.next as i64)?;
                    finish_discovery(store, update.completed, unix_now())?;
                    progress.lists += update.lists;
                    progress.deferred += usize::from(!update.completed);
                }
                Ok(Ok(SourceOutput::Pool(turn))) => commit_sources(store, turn, progress)?,
                Ok(Err(_)) | Err(_) => {
                    progress.deferred += 1;
                    tracing::warn!("source collection deferred");
                }
            }
        }
        Ok(())
    }

    // Only one source job at a time. The list retry floor leaves room for a
    // due pool refresh on the next turn, even if every list request fails.
    fn start_sources(
        &mut self,
        config: &Config,
        store: &mut Store,
        progress: &mut Progress,
    ) -> Result<()> {
        let now = unix_now();
        if begin_discovery(store, now)? {
            if start_lists(config, store, &self.gate, &mut self.jobs).is_err() {
                progress.deferred += 1;
                tracing::warn!("tracker list discovery deferred");
            }
            if self.collecting() {
                return Ok(());
            }
        }
        let due = store.value("pool_resume")? == Some(1)
            || store
                .value("pool_updated_at")?
                .is_none_or(|at| now.saturating_sub(at) >= 86400);
        if due
            && store
                .value("pool_last_attempt")?
                .is_none_or(|at| now.saturating_sub(at) >= 1800)
        {
            let previous = store.previous_pool()?;
            let start = store.value("pool_source_cursor")?.unwrap_or(0).max(0) as usize;
            store.set_value("pool_last_attempt", now)?;
            let gate = self.gate.clone();
            self.jobs.spawn(async move {
                let turn = crate::pool::collect_turn(&previous, now, Some(gate), start).await?;
                Ok(SourceOutput::Pool(turn))
            });
        }
        Ok(())
    }

    pub(crate) async fn turn(
        &mut self,
        config: &Config,
        store: &mut Store,
        full: bool,
    ) -> Result<()> {
        use scheduler::Work;
        let mut progress = Progress::default();
        self.drain(config, store, &mut progress)?;
        let pressure = *self.gate.read().await;
        let plan = scheduler::plan(
            pressure,
            full,
            self.collecting(),
            unix_now(),
            store.value("scheduler_ghost_at")?,
        );
        let mut targets = if plan.real > 0 {
            store.activity_targets()?.into_iter()
        } else {
            Vec::new().into_iter()
        };
        let wave = Instant::now();
        for work in plan.work() {
            let available = scheduler::available(self.collecting());
            match work {
                Work::Sources => self.start_sources(config, store, &mut progress)?,
                Work::Real(width) => {
                    let batch =
                        activity_candidates(store, &mut targets, width.min(available), Lane::Real)?;
                    activity_batch(config, store, &batch, &self.gate, &mut progress).await?;
                }
                Work::Health(width) => {
                    let mut batch = health_candidates(store, unix_now())?;
                    batch.truncate(width.min(available));
                    progress.health += health_batch(config, store, &batch, &self.gate).await?;
                }
                Work::Ghost => {
                    let mut ghosts = store.activity_targets()?.into_iter();
                    let batch = activity_candidates(store, &mut ghosts, 1, Lane::Ghost)?;
                    activity_batch(config, store, &batch, &self.gate, &mut progress).await?;
                }
                Work::Publish => publish(config, store).await?,
            }
        }
        // Only clear turns may spend spare time on additional samples.
        if full && pressure == Pressure::Clear {
            for _ in 1..scheduler::MAX_WAVES {
                if wave.elapsed() >= Duration::from_secs(15)
                    || *self.gate.read().await != Pressure::Clear
                {
                    break;
                }
                let width = scheduler::available(self.collecting());
                let batch = activity_candidates(store, &mut targets, width, Lane::Real)?;
                if batch.is_empty() {
                    break;
                }
                activity_batch(config, store, &batch, &self.gate, &mut progress).await?;
            }
        }
        self.drain(config, store, &mut progress)?;
        let now = unix_now();
        progress.report(store, pressure, now)?;
        scheduler::alerts(store, now)?;
        Ok(())
    }
}

// A one-shot invocation owns its workers until both source types have had a
// turn. Keep servicing health and publication while the workers run.
pub async fn cycle(config: &Config, store: &mut Store, full_cycle: bool) -> Result<()> {
    let mut runner = Runner::new().await;
    runner.turn(config, store, full_cycle).await?;
    if full_cycle {
        for pass in 0..2 {
            while runner.collecting() {
                tokio::time::sleep(Duration::from_secs(scheduler::MONITOR_SECS)).await;
                runner.turn(config, store, false).await?;
            }
            if pass == 0 && runner.gate.read().await.sources() {
                let mut progress = Progress::default();
                runner.start_sources(config, store, &mut progress)?;
                progress.report(store, *runner.gate.read().await, unix_now())?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::pressure_from_json;

    #[test]
    fn failed_publication_rolls_back_generation_and_replays_private_events() -> Result<()> {
        fn snapshot(db: &rusqlite::Connection) -> rusqlite::Result<(i64, i64, i64)> {
            db.query_row(
                "SELECT (SELECT v FROM publication_meta WHERE k='generation'),
                        (SELECT v FROM publication_meta WHERE k='event_cursor'),
                        (SELECT COUNT(*) FROM observations)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
        }
        let dir =
            std::env::temp_dir().join(format!("tracker-generation-{}", rand::random::<u64>()));
        let mut store = Store::open(&dir)?;
        store.ingest(
            &["https://plan.example.org/announce".into()],
            &Default::default(),
        )?;
        store.publish(1800, &[])?;
        let mut reader = rusqlite::Connection::open(dir.join("public.sqlite3"))?;
        let before = snapshot(&reader)?;
        store.record(&Observation {
            endpoint_id: store.targets()?[0].0.clone(),
            family: "ipv4".into(),
            stage: "announce".into(),
            observed_at: unix_now(),
            result: "accepted".into(),
            protocol_reply: true,
            ..Default::default()
        })?;
        // Fail the last write, after generation and the event cursor advanced.
        reader.execute_batch(
            "CREATE TRIGGER fail_overview BEFORE INSERT ON documents WHEN NEW.key='overview'
             BEGIN SELECT RAISE(ABORT, 'mock publication failure'); END;",
        )?;
        let error = store.publish(1800, &[]).unwrap_err();
        assert!(error.to_string().contains("mock publication failure"));
        assert_eq!(snapshot(&reader)?, before);
        reader.execute_batch("DROP TRIGGER fail_overview")?;
        let pinned = reader.transaction()?;
        assert_eq!(snapshot(&pinned)?, before);
        store.publish(1800, &[])?;
        assert_eq!(snapshot(&pinned)?, before);
        pinned.commit()?;
        let after = snapshot(&reader)?;
        assert_eq!(after.0, before.0 + 1);
        assert!(after.1 > before.1);
        assert_eq!(after.2, before.2 + 1);
        drop(reader);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn pending_source_cannot_block_a_turn_or_publication() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("tracker-pending-{}", rand::random::<u64>()));
        let mut store = Store::open(&dir)?;
        // Empty target set and cached metrics keep this test entirely offline.
        store.set_value("native_stats_last", i64::MAX)?;
        let config = Config {
            data_dir: dir.clone(),
            settings: Default::default(),
        };
        let mut runner = Runner {
            gate: std::sync::Arc::new(tokio::sync::RwLock::new(Pressure::Logical)),
            _monitor: None,
            jobs: SourceTasks::new(),
        };
        runner.jobs.spawn(std::future::pending());
        tokio::time::timeout(
            Duration::from_secs(5),
            runner.turn(&config, &mut store, true),
        )
        .await??;
        assert!(runner.collecting());
        assert!(store.value("scheduler_started_at")?.is_some());
        drop(runner);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn real_lane_skips_blocked_families_without_consuming_a_ghost() -> Result<()> {
        use crate::pool::{PoolKind, PoolUpdate, SampleRecord, Source, ghost_samples};
        let dir = std::env::temp_dir().join(format!("tracker-lanes-{}", rand::random::<u64>()));
        let mut store = Store::open(&dir)?;
        let now = unix_now();
        let mut samples = ghost_samples(now);
        samples.push(SampleRecord {
            info_hash: [7; 20],
            pool: PoolKind::Official,
            source: Source::Debian,
            name: "test".into(),
            discovered_at: now,
            geometry: Some((1, 10, 10)),
        });
        store.replace_pool(PoolUpdate {
            samples,
            sources: Vec::new(),
            collected_at: now,
        })?;
        let resource = hex::encode([7; 20]);
        for id in ["first", "second"] {
            store.defer_announce(id, "ipv4", &resource, i64::MAX)?;
        }
        store.defer_announce("first", "ipv6", &resource, i64::MAX)?;
        let targets = || {
            [
                (
                    String::from("first"),
                    String::from("https://one.example/announce"),
                ),
                (
                    String::from("second"),
                    String::from("https://two.example/announce"),
                ),
            ]
            .into_iter()
        };
        let real = activity_candidates(&store, &mut targets(), 1, Lane::Real)?;
        assert_eq!(real.len(), 1);
        assert_eq!(real[0].0, "second");
        assert!(real[0].5);
        let ghost = activity_candidates(&store, &mut targets(), 1, Lane::Ghost)?;
        assert_eq!(ghost[0].0, "first");
        assert!(crate::pool::is_ghost_hash(&ghost[0].3.info_hash));
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn discovery_attempts_back_off_and_completion_controls_six_hour_interval() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "tracker-source-discovery-{}",
            rand::random::<u64>()
        ));
        let store = Store::open(&dir)?;
        let first_attempt = 1_700_000_000;

        // The legacy key could be written before source work began. It must
        // not be treated as proof that a discovery completed successfully.
        store.set_value("sources_checked_at", first_attempt)?;
        assert!(begin_discovery(&store, first_attempt)?);
        finish_discovery(&store, false, first_attempt + 30)?;
        assert_eq!(store.value("sources_completed_at")?, None);
        assert_eq!(store.value("sources_attempted_at")?, Some(first_attempt));
        assert!(!begin_discovery(
            &store,
            first_attempt + SOURCE_RETRY_DELAY - 1
        )?);

        let retry_at = first_attempt + SOURCE_RETRY_DELAY;
        assert!(begin_discovery(&store, retry_at)?);
        finish_discovery(&store, true, retry_at)?;
        assert_eq!(store.value("sources_completed_at")?, Some(retry_at));
        assert!(!begin_discovery(
            &store,
            retry_at + SOURCE_CHECK_INTERVAL - 1
        )?);
        assert!(begin_discovery(&store, retry_at + SOURCE_CHECK_INTERVAL)?);

        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn discovery_completion_rejects_errors_and_timeouts() {
        assert!(discovery_completed(async { Ok(true) }, Duration::from_secs(1)).await);
        assert!(!discovery_completed(async { Ok(false) }, Duration::from_secs(1)).await);
        assert!(
            !discovery_completed(
                async { Err(anyhow::anyhow!("source failure")) },
                Duration::from_secs(1)
            )
            .await
        );
        assert!(
            !discovery_completed(
                async {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    Ok(true)
                },
                Duration::from_millis(1)
            )
            .await
        );
    }

    #[test]
    fn activity_family_selection_never_bypasses_due_and_can_pick_both() {
        assert_eq!(choose_due_family(false, true, true), Some(false));
        assert_eq!(choose_due_family(true, true, true), Some(true));
        assert_eq!(choose_due_family(true, true, false), Some(false));
        assert_eq!(choose_due_family(false, false, true), Some(true));
        assert_eq!(choose_due_family(false, false, false), None);
    }

    fn health_dict(entries: Vec<(&str, Value)>) -> Value {
        Value::Dict(
            entries
                .into_iter()
                .map(|(k, v)| (k.as_bytes().to_vec(), v))
                .collect(),
        )
    }

    fn health_body(peers: Value) -> Vec<u8> {
        bt_protocol::bencode::encode(&health_dict(vec![
            ("interval", Value::Int(1800)),
            ("peers", peers),
        ]))
    }

    fn peer(ip: &str, port: i64, id: Option<Value>) -> Value {
        let mut entries = vec![
            ("ip", Value::Bytes(ip.as_bytes().to_vec())),
            ("port", Value::Int(port)),
        ];
        if let Some(id) = id {
            entries.push(("peer id", id));
        }
        health_dict(entries)
    }

    #[test]
    fn sample_http_uses_health_classification_and_distinguishes_unusable_peers() {
        let cases = [
            (
                bt_protocol::bencode::encode(&health_dict(vec![(
                    "failure reason",
                    Value::Bytes(b"no".to_vec()),
                )])),
                "tracker_rejection",
                "unknown",
                true,
            ),
            (
                bt_protocol::bencode::encode(&health_dict(vec![
                    ("failure reason", Value::Int(1)),
                    ("interval", Value::Int(1800)),
                    ("peers", Value::Bytes(vec![])),
                ])),
                "invalid_protocol",
                "failed",
                false,
            ),
            (
                health_body(Value::List(vec![
                    peer("1.1.1.1", 6881, None),
                    peer("example.org", 0, None),
                ])),
                "invalid_protocol",
                "failed",
                false,
            ),
            (
                health_body(Value::Bytes(vec![0; 5])),
                "invalid_protocol",
                "failed",
                false,
            ),
            (
                bt_protocol::bencode::encode(&health_dict(vec![
                    ("interval", Value::Int(1800)),
                    ("peers", Value::Bytes(vec![])),
                    ("peers6", Value::Bytes(vec![0; 17])),
                ])),
                "invalid_protocol",
                "failed",
                false,
            ),
        ];
        for (body, category, result, protocol_reply) in cases {
            let mut obs = Observation::default();
            let err = apply_activity_http(&body, &mut obs).unwrap_err();
            let fault = err.downcast_ref::<ActivityFault>().unwrap();
            assert_eq!(
                (fault.category, fault.result, obs.protocol_reply),
                (category, result, protocol_reply)
            );
        }

        let success_cases = [
            (health_body(Value::Bytes(vec![])), false, 0, "empty", None),
            (health_body(Value::List(vec![])), false, 0, "empty", None),
            (
                health_body(Value::List(vec![peer("example.org", 6881, None)])),
                true,
                0,
                "accepted",
                Some("peers_unusable"),
            ),
            (
                health_body(Value::Bytes(vec![127, 0, 0, 1, 0x1a, 0xe1])),
                true,
                0,
                "accepted",
                Some("peers_unusable"),
            ),
            (
                health_body(Value::List(vec![peer(
                    "1.1.1.1",
                    6881,
                    Some(Value::Bytes(vec![0; 20])),
                )])),
                true,
                1,
                "accepted",
                None,
            ),
            (
                health_body(Value::Bytes(vec![1, 1, 1, 1, 0x1a, 0xe1])),
                true,
                1,
                "accepted",
                None,
            ),
            (
                bt_protocol::bencode::encode(&health_dict(vec![
                    ("interval", Value::Int(1800)),
                    ("peers", Value::Bytes(vec![])),
                    ("peers6", Value::Bytes(vec![0; 18])),
                ])),
                true,
                0,
                "accepted",
                Some("peers_unusable"),
            ),
        ];
        for (body, reported, count, result, category) in success_cases {
            let mut obs = Observation::default();
            let parsed = apply_activity_http(&body, &mut obs).unwrap();
            assert!(obs.protocol_reply);
            assert_eq!(parsed.has_reported_peers, reported);
            assert_eq!(parsed.peers.len(), count);
            activity_success(&mut obs, &parsed.peers, parsed.has_reported_peers);
            assert_eq!(obs.result, result);
            assert_eq!(obs.error_category.as_deref(), category);
        }
    }

    #[test]
    fn http_health_classifies_accepted_rejected_and_invalid() {
        let accepted = [
            health_body(Value::Bytes(vec![])),
            health_body(Value::Bytes(vec![0; 6])),
            health_body(Value::List(vec![])),
            health_body(Value::List(vec![
                peer("example.org", 6881, None),
                peer("2001:db8::1", 1, Some(Value::Bytes(vec![0; 20]))),
            ])),
            bt_protocol::bencode::encode(&health_dict(vec![
                ("interval", Value::Int(5)),
                ("min interval", Value::Int(9)),
                ("peers", Value::Bytes(vec![])),
                ("peers6", Value::Bytes(vec![0; 18])),
            ])),
            bt_protocol::bencode::encode(&health_dict(vec![("interval", Value::Int(1800))])),
            bt_protocol::bencode::encode(&health_dict(vec![
                ("interval", Value::Int(1800)),
                ("peers6", Value::Bytes(vec![])),
            ])),
        ];
        for body in accepted {
            let mut obs = Observation::default();
            assert!(apply_http_health(&body, &mut obs).is_some());
            assert_eq!(obs.result, "accepted");
            assert!(obs.protocol_reply);
        }
        let rejection = bt_protocol::bencode::encode(&health_dict(vec![(
            "failure reason",
            Value::Bytes(b"rejected".to_vec()),
        )]));
        let mut obs = Observation::default();
        assert_eq!(apply_http_health(&rejection, &mut obs), None);
        assert_eq!(obs.result, "unknown");
        assert_eq!(obs.error_category.as_deref(), Some("tracker_rejection"));
        assert!(obs.protocol_reply);

        let invalid = vec![
            health_body(Value::Bytes(vec![0; 5])),
            health_body(Value::Int(1)),
            health_body(Value::List(vec![Value::Int(1)])),
            health_body(Value::List(vec![peer("", 6881, None)])),
            health_body(Value::List(vec![peer("example.org", 0, None)])),
            health_body(Value::List(vec![peer("example.org", 65536, None)])),
            health_body(Value::List(vec![peer(
                "example.org",
                6881,
                Some(Value::Bytes(vec![0; 19])),
            )])),
            health_body(Value::List(vec![peer(
                "example.org",
                6881,
                Some(Value::Int(20)),
            )])),
            bt_protocol::bencode::encode(&health_dict(vec![
                ("interval", Value::Int(0)),
                ("peers", Value::Bytes(vec![])),
            ])),
            bt_protocol::bencode::encode(&health_dict(vec![
                ("interval", Value::Int(1800)),
                ("peers", Value::Bytes(vec![])),
                ("peers6", Value::Bytes(vec![0; 17])),
            ])),
            bt_protocol::bencode::encode(&health_dict(vec![
                ("interval", Value::Int(1800)),
                ("peers", Value::Bytes(vec![])),
                ("peers6", Value::Int(1)),
            ])),
            bt_protocol::bencode::encode(&health_dict(vec![
                ("failure reason", Value::Int(1)),
                ("interval", Value::Int(1800)),
                ("peers", Value::Bytes(vec![])),
            ])),
            vec![b'x'; MAX_HEALTH_BODY + 1],
        ];
        for body in invalid {
            let mut obs = Observation::default();
            assert_eq!(apply_http_health(&body, &mut obs), None);
            assert_eq!(obs.result, "failed");
            assert_eq!(obs.error_category.as_deref(), Some("invalid_protocol"));
            assert!(!obs.protocol_reply);
        }
    }

    #[test]
    fn only_complete_health_enters_all_and_handshakes_remain_required_for_standard() -> Result<()> {
        let dir =
            std::env::temp_dir().join(format!("tracker-http-health-{}", rand::random::<u64>()));
        let mut store = Store::open(&dir)?;
        let urls = [
            "https://good.example/announce",
            "https://rejected.example/announce",
            "https://bad.example/announce",
        ];
        store.ingest(
            &urls.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            &Default::default(),
        )?;
        for (id, url, _) in store.targets()? {
            let body = if url == urls[0] {
                health_body(Value::Bytes(vec![]))
            } else if url == urls[1] {
                bt_protocol::bencode::encode(&health_dict(vec![(
                    "failure reason",
                    Value::Bytes(b"rejected".to_vec()),
                )]))
            } else {
                health_body(Value::Bytes(vec![0; 5]))
            };
            let repeats = if url == urls[0] { 5 } else { 1 };
            for n in 0..repeats {
                let mut obs = Observation {
                    endpoint_id: id.clone(),
                    family: if n == 4 { "ipv6" } else { "ipv4" }.into(),
                    stage: "announce".into(),
                    observed_at: unix_now(),
                    http_status: Some(200),
                    ..Default::default()
                };
                apply_http_health(&body, &mut obs);
                store.record(&obs)?;
            }
        }
        store.publish(1800, &[])?;
        let public = rusqlite::Connection::open(dir.join("public.sqlite3"))?;
        let payload: String = public.query_row(
            "SELECT payload FROM documents WHERE key='feed:trackers_all.txt'",
            [],
            |r| r.get(0),
        )?;
        let all: String = serde_json::from_str(&payload)?;
        assert!(all.contains(urls[0]));
        assert!(!all.contains(urls[1]));
        assert!(!all.contains(urls[2]));
        let payload: String = public.query_row(
            "SELECT payload FROM endpoints WHERE url=?1",
            [urls[0]],
            |r| r.get(0),
        )?;
        let endpoint: tracker_model::Endpoint = serde_json::from_str(&payload)?;
        assert_eq!(endpoint.evidence.successes_24h, 5);
        assert!(!endpoint.evidence.standard_eligible);
        drop(public);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[tokio::test]
    async fn pressure_gates_noncritical_work_and_unknown_is_conservative() {
        assert_eq!(
            pressure_from_json(br#"{"pressure":{"active":false,"reason":"none"}}"#),
            Pressure::Clear
        );
        assert_eq!(
            pressure_from_json(br#"{"pressure":{"active":true,"reason":"memory_admission"}}"#),
            Pressure::Unknown
        );
        assert_eq!(
            pressure_from_json(br#"{"pressure":{"active":true,"reason":"http_concurrency"}}"#),
            Pressure::Congested
        );
        assert_eq!(pressure_from_json(b"unavailable"), Pressure::Unknown);
        assert_eq!(
            pressure_from_json(br#"{"pressure":{"active":false}}"#),
            Pressure::Unknown
        );
        let gate: PressureGate = std::sync::Arc::new(tokio::sync::RwLock::new(Pressure::Unknown));
        assert!(!pressure_allows(&gate).await);
        *gate.write().await = Pressure::Congested;
        assert!(!pressure_allows(&gate).await);
        *gate.write().await = Pressure::Clear;
        assert!(pressure_allows(&gate).await);
    }
    #[tokio::test]
    async fn paused_or_unavailable_pressure_never_adds_failure_evidence() -> Result<()> {
        let dir =
            std::env::temp_dir().join(format!("tracker-pressure-gate-{}", rand::random::<u64>()));
        let mut store = Store::open(&dir)?;
        store.ingest(
            &["https://example.org/announce".into()],
            &Default::default(),
        )?;
        let id = store.targets()?[0].0.clone();
        let now = unix_now();
        store.record(&Observation {
            endpoint_id: id.clone(),
            family: "ipv4".into(),
            stage: "announce".into(),
            observed_at: now,
            result: "accepted".into(),
            protocol_reply: true,
            ..Default::default()
        })?;
        let sample = crate::samples::Sample {
            info_hash: [7; 20],
            piece_count: 1,
            piece_length: 10,
            total_length: 10,
        };
        let activity = vec![(
            id.clone(),
            Url::parse("https://example.org/announce")?,
            "test".into(),
            sample,
            "sample".into(),
            false,
        )];
        let config = Config {
            data_dir: dir.clone(),
            settings: Default::default(),
        };
        let gate: PressureGate = std::sync::Arc::new(tokio::sync::RwLock::new(Pressure::Unknown));
        activity_batch(
            &config,
            &mut store,
            &activity,
            &gate,
            &mut Progress::default(),
        )
        .await?;
        *gate.write().await = Pressure::Congested;
        activity_batch(
            &config,
            &mut store,
            &activity,
            &gate,
            &mut Progress::default(),
        )
        .await?;
        assert_eq!(health_candidates(&store, now)?.len(), 1);
        store.publish(1800, &[])?;
        let public = rusqlite::Connection::open(dir.join("public.sqlite3"))?;
        let count: i64 = public.query_row("SELECT COUNT(*) FROM observations", [], |r| r.get(0))?;
        assert_eq!(count, 1);
        let payload: String =
            public.query_row("SELECT payload FROM endpoints WHERE id=?1", [id], |r| {
                r.get(0)
            })?;
        let endpoint: tracker_model::Endpoint = serde_json::from_str(&payload)?;
        assert_eq!(endpoint.evidence.checks_24h, 1);
        assert_eq!(endpoint.evidence.successes_24h, 1);
        drop(public);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[test]
    fn public_address_guard() {
        assert!(!public_ip("127.0.0.1".parse().unwrap()));
        assert!(!public_ip("192.168.1.1".parse().unwrap()));
        assert!(!public_ip("::1".parse().unwrap()));
        assert!(public_ip("1.1.1.1".parse().unwrap()));
    }
    #[test]
    fn retry_after_seconds_and_dates() {
        let now = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(retry_delay(Some("7200"), now), 7200);
        let date = httpdate::fmt_http_date(now + Duration::from_secs(3600));
        assert_eq!(retry_delay(Some(&date), now), 3600);
        assert_eq!(retry_delay(Some("not a date"), now), 1800);
    }
    #[test]
    fn upstream_long_intervals_and_deadlines_are_never_shortened() -> Result<()> {
        let now = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let ten_days = 10 * 86400;
        assert_eq!(retry_delay(Some("0"), now), 1800);
        assert_eq!(retry_delay(Some("864000"), now), ten_days);
        let date = httpdate::fmt_http_date(now + Duration::from_secs(ten_days));
        assert_eq!(retry_delay(Some(&date), now), ten_days);
        assert_eq!(retry_delay(Some("18446744073709551616000"), now), u64::MAX);
        assert_eq!(deadline(1_700_000_000, 1800), 1_700_001_800);
        assert_eq!(deadline(1_700_000_000, ten_days), 1_700_864_000);
        assert_eq!(deadline(1_700_000_000, u64::MAX), i64::MAX);
        assert_eq!(deadline(i64::MAX - 1, 1800), i64::MAX);
        assert_eq!(deadline(-100, 1800), 1700);
        let body = bt_protocol::bencode::encode(&health_dict(vec![
            ("interval", Value::Int(i64::MAX)),
            ("min interval", Value::Int(ten_days as i64)),
            ("peers", Value::Bytes(vec![])),
        ]));
        let mut obs = Observation::default();
        assert_eq!(apply_http_health(&body, &mut obs), Some(i64::MAX as u64));
        assert_eq!(activity_http_body(&body).unwrap().interval, i64::MAX as u64);
        let body = bt_protocol::bencode::encode(&health_dict(vec![
            ("interval", Value::Int(1800)),
            ("min interval", Value::Int(ten_days as i64)),
            ("peers", Value::List(vec![])),
        ]));
        assert_eq!(activity_http_body(&body).unwrap().interval, ten_days);
        assert_eq!(
            apply_http_health(&body, &mut Observation::default()),
            Some(ten_days)
        );

        let dir =
            std::env::temp_dir().join(format!("tracker-long-deadline-{}", rand::random::<u64>()));
        let store = Store::open(&dir)?;
        store.pause("example.org", deadline(1_700_000_000, u64::MAX))?;
        store.defer_announce(
            "example",
            "ipv4",
            "health",
            deadline(1_700_000_000, u64::MAX),
        )?;
        assert!(store.paused("example.org", i64::MAX - 1)?);
        assert!(!store.announce_allowed("example", "ipv4", "health", i64::MAX - 1)?);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[test]
    fn reject_private_and_truncated_compact_peers() {
        assert!(compact_peers(&[127, 0, 0, 1, 0x1a, 0xe1], false).is_empty());
        assert!(compact_peers(&[1, 2, 3], false).is_empty());
        assert_eq!(compact_peers(&[1, 1, 1, 1, 0x1a, 0xe1], false).len(), 1);
    }
    #[test]
    fn newly_due_health_is_visible_during_activity_backlog() -> Result<()> {
        let dir =
            std::env::temp_dir().join(format!("tracker-health-refresh-{}", rand::random::<u64>()));
        let mut store = Store::open(&dir)?;
        store.ingest(
            &["https://example.org/announce".into()],
            &Default::default(),
        )?;
        let id = store.targets()?[0].0.clone();
        store.defer_announce(&id, "ipv4", "health", 200)?;
        store.defer_announce(&id, "ipv6", "health", 200)?;
        assert!(health_candidates(&store, 199)?.is_empty());
        assert_eq!(health_candidates(&store, 200)?.len(), 1);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[tokio::test]
    async fn health_batch_rechecks_family_deadline_and_host_pause() -> Result<()> {
        let dir =
            std::env::temp_dir().join(format!("tracker-health-dispatch-{}", rand::random::<u64>()));
        let mut store = Store::open(&dir)?;
        store.ingest(
            &["https://example.org/announce".into()],
            &Default::default(),
        )?;
        let id = store.targets()?[0].0.clone();
        let url = Url::parse("https://example.org/announce")?;
        let config = Config {
            data_dir: dir.clone(),
            settings: Default::default(),
        };
        let gate: PressureGate = std::sync::Arc::new(tokio::sync::RwLock::new(Pressure::Unknown));
        let now = unix_now();
        store.defer_announce(&id, "ipv4", "health", deadline(now, 60))?;

        health_batch(
            &config,
            &mut store,
            &[(id.clone(), url.clone(), false)],
            &gate,
        )
        .await?;
        assert!(store.announce_allowed(&id, "ipv4", "health", deadline(now, 60))?);
        assert!(store.announce_allowed(&id, "ipv6", "health", now)?);
        assert!(!store.paused("example.org", now)?);

        store.pause("example.org", deadline(now, 60))?;
        health_batch(&config, &mut store, &[(id.clone(), url, true)], &gate).await?;
        assert!(store.announce_allowed(&id, "ipv6", "health", now)?);
        assert!(store.paused("example.org", now)?);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[test]
    fn same_host_not_due_endpoint_does_not_hide_due_sibling() -> Result<()> {
        let dir =
            std::env::temp_dir().join(format!("tracker-health-host-{}", rand::random::<u64>()));
        let mut store = Store::open(&dir)?;
        store.ingest(
            &[
                "https://example.org/announce".into(),
                "udp://example.org:6969/announce".into(),
            ],
            &Default::default(),
        )?;
        let ordered = store.targets()?;
        let not_due = ordered[0].0.clone();
        let expected = ordered[1].0.clone();
        store.defer_announce(&not_due, "ipv4", "health", 200)?;
        store.defer_announce(&not_due, "ipv6", "health", 200)?;
        let candidates = health_candidates(&store, 150)?;
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].0, expected);
        assert_eq!(health_candidates(&store, 200)?.len(), 1);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[test]
    fn activity_http_rate_limit_is_neutral_and_gateway_failure_is_not_empty() {
        assert_eq!(activity_http_status(429), Some(("rate_limited", "unknown")));
        assert_eq!(activity_http_status(502), Some(("http_error", "failed")));
        assert_eq!(activity_http_status(200), None);
    }
}
