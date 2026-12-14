# Architecture

This page describes the request, evidence and publication paths and operating boundaries in the current source. See the [changelog](<../CHANGELOG.md>) and [release records](<releases/README.md>) for source changes and version-specific validation and deployment evidence; architecture alone is not proof of capacity or third-party acceptance.

## Request path

Nginx terminates HTTP/HTTPS and overwrites the trusted client-address header. The Rust HTTP listener is loopback-only. The UDP listener independently validates an unpredictable source-bound connection cookie. Both adapters use the same in-process sharded registry.

The registry stores only live resource registrations and bounded indexes. The 64 shards own segmented arenas with local 32-bit IDs. Groups hold up to four IDs inline, up to 32 in a single buffer, then use indexed membership, sampling pools and a deadline heap. An ordered wheel schedules only the earliest deadline per group. Monotonic time drives expiry. Maintenance rotates the starting shard and releases its lock at least every 64 removals. Allocations reserve replacement and old storage together until a successful swap. The byte budget covers engine buffers. RSS, allocator retention, sockets and SQLite require separate monitoring. Capacity refusal is explicit. Neither a successful HTTP status nor a liveness response establishes accepted announces under pressure.

The scrape completion counter is in-memory and lasts only while the swarm remains resident. It counts client-reported completed events, at most once for the same active endpoint and peer ID, not independently verified downloads. Removing or expiring the final peer discards the swarm counter; restart also resets it, and a later registration may count again.

The native request path returns only same-resource peers genuinely registered in local state and does not query other trackers. Native swarm registrations and scrape counts remain local. State is not synchronized across multiple tracker-server processes: run exactly one production registry on S1. Actual performance and monitor compatibility require validation.

## Independent evidence path

Public tracker lists and selected public torrents feed the observatory when their configured sources are available. Daily collection keeps bounded official and secondary pools, preserves source status and retry state, and never fabricates public samples when a source is unavailable. An unconfigured forum-source slot is filled with deterministic ghost hashes intended to detect poisoned or fake-seeding responses; those hashes are not real content and are not presented as community samples. A tracker that returns peers for a ghost hash is flagged privately. The flag does not change feed eligibility, address-family status or success rates, and is not published as an observation `error_category`. Measured on the production host, it fires on about a fifth of listed endpoints, long-established trackers included; the [release ledger](<releases/1.2.5.md>) explains why it remains a diagnostic, not a verdict. The observatory resolves and validates addresses, checks IPv4 and IPv6 separately, and records transport, protocol and local outcomes. A bounded pool verifies returned peer handshakes and bitmaps without requesting payload.

Private sample state is separated from the public SQLite contract. The website and public APIs no longer expose individual sample records or magnets; ordinary client hashes, peer endpoints, credentials and private forum source details remain private. The migration drops the old public sample and run tables; private sampling, handshake/bitmap evidence and subscription thresholds remain in use. Public endpoints and observations use typed allowlisted models from `tracker-model`. The website opens public data read-only. Web requests never initiate a probe or open the private sample store.

The home page reads the latest published minute record for native peers, swarms and accepted announces; records older than 180 seconds are unknown. This read-only publication path avoids an HTTP request to the native service per visitor. Four browser charts use published data; detail timelines show actual IPv4 and IPv6 observations separately with family-specific labels and tooltips.

Health checks, peer verification and metadata collection share the observatory's bounded network budget. Request intervals and Retry-After remain upstream constraints. A locally deferred operation does not become a remote failure.

The native service samples host memory, cgroup high-water usage and CPU/IO stall signals every five seconds. The loopback pressure signal distinguishes logical capacity, host warning, critical memory, HTTP contention and missing telemetry. A full minute above the recovery threshold clears the memory latch. Critical or missing memory telemetry blocks new registrations, while existing peers may refresh and stop.

The observatory samples this signal independently. One source worker can remain in flight while health checks and publication advance. At most four external slots are scheduled. Logical saturation retains one real-sample slot and periodic ghost checks. Host warning defers source collection but still permits a real sample. Critical, congested or unknown conditions retain only health and local publication. In-flight work keeps its original deadlines. Real attempts and handshakes have separate persisted alert clocks.

## Publication

Private typed events feed an append cursor and a rolling 64-row repair scan. The public transaction commits its cursor, generation, overview, typed list projection, feeds and sanitized events together. Endpoint cache keys include evidence revisions and time boundaries. A read-only Web transaction pins the generation and page payloads. Compact indexes share 16 MiB across two generations and fall back to an ordered scan when too large. Detailed observations retain seven days; daily summaries retain ninety. Feeds use endpoint-specific evidence and all explicitly advertised address families, with one eligible endpoint per configured service. Shared IP addresses do not prove shared tracker identity.

Unknown values are null. The system has no composite score. Definitions and policy defaults are versioned with the source; warmup evidence is never fabricated.

## Operations

Native tracker, observatory and website run as independent systemd services with bounded memory and different CPU priorities. The native service may use both CPUs. Nginx and operating-system memory are included in the host budget.

Cloudflare-proxied ingress must trust `CF-Connecting-IP` only from Cloudflare's current IPv4 and IPv6 networks, then pass the resolved address as `X-Real-IP $remote_addr` to the loopback listener. The bootstrap helper obtains the ranges from the [official IP API](https://api.cloudflare.com/client/v4/ips); it does not by itself establish ongoing refresh. Production operations must periodically refresh both families, validate and stage the new configuration, test Nginx before reload, retain the last known good configuration on failure, and alert on refresh failures. Inspect `nginx -T` and verify real client addresses and forged headers through the actual ingress paths. Do not rely on a permanently frozen CIDR list.

Benchmark instances use separate ports and state and are discarded before public promotion. Application byte counts exclude TLS, transport overhead and retransmission; host interface counters bound the total test budget. S1 internal measurements and remote client results are reported separately.

## Discovery and peer evidence boundaries

The public NEW window belongs to the stable service identity, with the earliest discovery and baseline flag shared across its explicitly grouped endpoints. Private endpoint discovery times remain available internally. A completed, matching BitTorrent handshake remains evidence even if the subsequent bitmap wait times out; the bitmap stays unknown and both stages share the original total network deadline. No file-piece request is sent.
