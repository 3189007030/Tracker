# Native deployment

This guide describes the current immutable-release procedure for the Tracker Observatory services. It is version-neutral: use the release version, source commit and validation ledger that are actually being promoted. A procedure is not evidence that a release was built, deployed or accepted by a third party; record those facts in `docs/releases/<version>.md`.

## Build an immutable release

Build on the target Debian 12 host or an equivalent Linux x86-64 builder with the toolchain pinned by `rust-toolchain.toml` and the committed `Cargo.lock`. Stop capacity tests while compiling. From a clean checkout:

```sh
rustup toolchain install 1.99.1 --profile minimal --component rustfmt --component clippy
cargo fmt --all -- --check
cargo test --workspace --locked -j 1
cargo clippy --workspace --all-targets --locked -j 1 -- -D warnings
cargo build --workspace --release --locked -j 1
```

Record the source commit, exact toolchain output and SHA-256 of `tracker-server`, `observatory`, `tracker-web` and `tracker-loadgen`. Keep binaries root-owned under `/opt/tracker-v1/releases/<version>-<commit>/`, then atomically point `/opt/tracker-v1/current` at that immutable directory. Preserve the preceding qualified release for rollback.

Install `nginx`, `certbot`, `build-essential`, `pkg-config`, `libssl-dev`, `ca-certificates` and `curl` using the OS package manager. Run the services as the dedicated `tracker` user with no login shell. Copy `config/config.example.toml` and the private `sources.toml` to `/etc/tracker-v1/`, owned by `root:tracker` with mode `0640`; create `/var/lib/tracker-v1` owned by `tracker:tracker` with mode `0750`. Only the observatory writes its data directory. The website opens `public.sqlite3` read-only.

The baseline process memory caps are deployment settings, not capacity evidence. Keep OS, Nginx and network headroom and verify actual RSS after each promotion. Do not run two observatory writers against the same data directory.

## Services and ingress

Install the tracker-server, observatory and tracker-web systemd units, run `systemctl daemon-reload`, and enable the units. Restart only the services needed to activate the release. Verify `/healthz` and `/readyz` for the native and web listeners before exposing the release.

Use `deploy/nginx.conf`, `deploy/ingress.conf`, `deploy/tracker-browser.conf` and `deploy/tracker-locations.inc` as the reviewed Nginx templates. The canonical public hosts are `tracker.augrains.com` for HTTP/HTTPS announce, scrape and the website, and `udp.augrains.com` for direct UDP. Keep announce, scrape, health, readiness and metrics uncached. Never expose the loopback Rust listener or trust an arbitrary forwarded-address header.

Cloudflare-proxied ingress must trust `CF-Connecting-IP` only from the current Cloudflare IPv4 and IPv6 ranges, overwrite `X-Real-IP`, and retain the last known-good ranges if refresh or `nginx -t` fails. Access logging remains disabled because announce queries can contain sensitive addresses and hashes. Use readiness, aggregate metrics and systemd state for operations instead of raw request logs.

Before every firewall or Nginx change, keep a timed rollback and verify an independent SSH session. Do not apply a template without adapting SSH access, certificates, interfaces and private source settings to the actual host.

The browser-only `/announce` redirect points to `/#native-trackers` so the Web service can select the page language. When promoting that ingress change, validate the effective configuration with `nginx -t` and reload Nginx gracefully. Check that the redirect preserves its fragment and that a real BitTorrent announce still reaches the native listener. At the public edge, check that unqualified page URLs return `Cache-Control: no-store` and `Vary: Accept-Language` and render each requested language.

## Data and restart behavior

`private.sqlite3` contains measurement evidence and must never be published. The public website reads only the sanitized public projection. Restarting `tracker-server` clears its in-memory peer registrations and counters. Normal announces rebuild the registry.

For a Web-only promotion, restart only `tracker-web`. Keep the native Tracker and Observatory running so peer registrations and data collection continue. Record the running versions and executable hashes separately from `current`. Services still running from the previous release will use the new directory when they next restart.

Tracker pages and subscription feeds share the single Web listener on port 8080. A restart can briefly interrupt uncached requests. When a release requires continuous Web serving, first validate a second read-only Web instance on a separate loopback port using the same public snapshot. Check readiness, page rendering and all feeds there before switching the Nginx upstream, then let existing connections drain before stopping the old instance. Follow the Nginx validation and rollback procedure above for that cutover.

Check the native `/healthz`, `/readyz` and `/stats.json`, and the website `/readyz`, through the intended ingress host. Confirm systemd restart/OOM counters, snapshot freshness, probe progress and real cross-transport discovery. A fresh public snapshot may still be warming strict lists.

## Promotion and rollback

Create a protected rollback copy of the current release and configuration before promotion. Switch `/opt/tracker-v1/current` atomically, restart only changed services, and verify readiness, the public API, feeds and real announce behavior. If a check fails, point `current` back to the preceding immutable directory and restart the affected units. Native peer state cannot be rolled back because it is not persisted.

Keep only the current release and the immediately preceding qualified rollback release on S1. After the new release passes post-cutover checks, remove older release directories and duplicate build or rollback copies after verifying that no active unit, `current` link, ledger, checksum manifest or rollback record references them. Keep the release ledger and exact gate logs in the repository or its evidence directory.

Keep private SSH, firewall, TLS, configuration, database and evidence backups off-host. Never place secrets, raw logs, private databases or keys in a source/runtime archive or in the public `/releases/` directory. Publish a release archive only after its validation ledger and checksum manifest have been reviewed.

## Capacity and fresh database cutover

On S1 keep the native 1 GiB engine budget, 1408 MiB MemoryHigh and 1536 MiB MemoryMax. The 3.5 million registration and 2 million resource caps are independent ceilings. Verify the actual shape before raising either. Below 768 MiB host available memory, allow 2048 new registration attempts per five seconds. Below 640 MiB or at MemoryHigh, suspend new registrations. Restore normal admission after 60 seconds at or above 832 MiB without another high event. Keep 512 MiB host headroom and stop isolated jobs before crossing it.

For an incompatible schema create a separate, empty tracker-owned directory on the same filesystem. Validate the paired private and public databases there with only one writer. Stop the old writer and Web reader before moving their entire directory, including WAL sidecars, to the protected rollback path. Rename the staged directory into place, activate the matching configuration and switch the release symlink atomically. Restart the three units and check the public generation, health, feeds and new observations. To undo the change, stop the new writer and reader, save the new directory separately, restore the old directory, configuration and release symlink, then restart and recheck. Never mix generations or run the old writer against a new database.
