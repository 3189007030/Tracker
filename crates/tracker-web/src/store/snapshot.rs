//! One compact, ordered index per publication. The SQLite read transaction pins
//! generation, overview and page payloads together, even across a concurrent publish.
use std::{collections::HashSet, net::IpAddr, sync::RwLock};

use rusqlite::{Connection, OptionalExtension, params};
use tracker_model::PUBLIC_ANNOUNCE_STAGE_EXPR;

use super::{
    Filters, Page, PublicStore, StoreError, has_table, public_search_ip, public_tracker_url,
    valid_id,
};

const CACHE_BYTES: usize = 16 * 1024 * 1024;
// Two allocations per index. Leave room for the lock, headers and alignment.
const SLOT_BYTES: usize = CACHE_BYTES / 2 - 4096;

// Aliases precede their canonical entries so even an uncached scan can resolve
// literal IP aliases in a single pass. The remaining keys match the legacy SQL.
const ORDERED: &str = "SELECT id, url, protocol, alias_of FROM endpoint_view
    WHERE length(CAST(id AS BLOB)) BETWEEN 1 AND 64
      AND length(CAST(url AS BLOB)) BETWEEN 1 AND 512
      AND length(CAST(service_id AS BLOB)) <= 255
      AND length(CAST(protocol AS BLOB)) <= 5
      AND (alias_of IS NULL OR length(CAST(alias_of AS BLOB)) BETWEEN 1 AND 64)
    ORDER BY (alias_of IS NULL), COALESCE(rate,-1.0) DESC,
             COALESCE(samples,0) DESC, COALESCE(latency,1.0e99), url COLLATE NOCASE";

pub(super) fn generation(db: &Connection) -> Result<Option<i64>, StoreError> {
    if !has_table(db, "publication_meta")? || !has_table(db, "endpoint_view")? {
        return Ok(None);
    }
    Ok(db
        .query_row(
            "SELECT v FROM publication_meta WHERE k='generation'",
            [],
            |r| r.get(0),
        )
        .optional()?)
}

#[derive(Default)]
pub(super) struct Cache(RwLock<Option<Snapshot>>);

struct Snapshot {
    generation: i64,
    // Remember oversize generations to avoid retrying allocation on every read.
    index: Option<Index>,
}

struct Index {
    entries: Vec<Entry>,
    text: String,
}

#[derive(Clone, Copy)]
struct Keys {
    alias: bool,
    literal: Option<IpAddr>,
}

struct Entry {
    start: usize,
    split: usize,
    end: usize,
    keys: Keys,
}

impl Index {
    fn load(db: &Connection, budget: usize) -> Result<Option<Self>, StoreError> {
        // Preflight both buffers before allocating either. No growth or per-row
        // heap objects are retained. Alias entries store the canonical id.
        let (count, bytes): (usize, usize) = db.query_row(
            "SELECT count(*), COALESCE(sum(
                length(CAST(COALESCE(alias_of,id) AS BLOB)) + length(CAST(url AS BLOB))
             ), 0) FROM endpoint_view",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let required =
            |n: usize, len: usize| n.saturating_mul(size_of::<Entry>()).saturating_add(len);
        if required(count, bytes) > budget {
            return Ok(None);
        }
        let mut index = Self {
            entries: Vec::with_capacity(count),
            text: String::with_capacity(bytes),
        };
        if required(index.entries.capacity(), index.text.capacity()) > budget {
            return Ok(None);
        }
        scan(db, |id, url, keys| {
            let start = index.text.len();
            let split = start + id.len();
            let end = split + url.len();
            if end > bytes || index.entries.len() >= count {
                return Err(StoreError);
            }
            index.text.push_str(id);
            index.text.push_str(url);
            index.text[split..end].make_ascii_lowercase();
            index.entries.push(Entry {
                start,
                split,
                end,
                keys,
            });
            Ok(())
        })?;
        Ok(Some(index))
    }

    fn select(&self, selection: &mut Selection) {
        if selection.query.is_empty() && selection.prefix.is_empty() {
            let first = self.entries.partition_point(|entry| entry.keys.alias);
            let visible = &self.entries[first..];
            selection.total = visible.len();
            let offset = (selection.page_number() - 1) * selection.limit;
            for entry in visible.iter().skip(offset).take(selection.limit) {
                selection
                    .rows
                    .push(self.text[entry.start..entry.split].to_owned());
            }
            return;
        }
        for entry in &self.entries {
            selection.visit(
                &self.text[entry.start..entry.split],
                &self.text[entry.split..entry.end],
                entry.keys,
            );
        }
    }
}

fn scan(
    db: &Connection,
    mut visit: impl FnMut(&str, &str, Keys) -> Result<(), StoreError>,
) -> Result<(), StoreError> {
    let mut statement = db.prepare(ORDERED)?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let id = row.get_ref(0)?.as_str().map_err(|_| StoreError)?;
        let raw = row.get_ref(1)?.as_str().map_err(|_| StoreError)?;
        let Some(url) = public_tracker_url(raw) else {
            continue;
        };
        if !valid_id(id) || row.get_ref(2)?.as_str().ok() != Some(url.scheme()) {
            continue;
        }
        let literal = match url.host() {
            Some(url::Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
            Some(url::Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
            _ => None,
        };
        let alias = row.get::<_, Option<String>>(3)?;
        if let Some(canonical) = &alias
            && (literal.is_none() || !valid_id(canonical) || canonical == id)
        {
            continue;
        }
        let keys = Keys {
            alias: alias.is_some(),
            literal,
        };
        visit(alias.as_deref().unwrap_or(id), raw, keys)?;
    }
    Ok(())
}

// Only IP searches touch observation timestamps. Seek matching projected
// addresses first, then check the seven-day expiry for that family. An empty
// observation history can occur during backfill: the published target is then
// bounded by the snapshot timestamp. Literal URL matches do not expire.
fn target_ids(
    db: &Connection,
    ip: IpAddr,
    now: i64,
    generated_at: i64,
) -> Result<HashSet<String>, StoreError> {
    let mut ids = HashSet::new();
    let ip = ip.to_string();
    for family in ["ipv4", "ipv6"] {
        let mut statement = db.prepare(&format!(
            "SELECT e.id FROM endpoint_view e
             WHERE e.{family}=?1 AND e.alias_of IS NULL AND length(CAST(e.id AS BLOB))<=64
               AND COALESCE((SELECT observed_at FROM observations
                   WHERE endpoint_id=e.id AND family=?2 AND ({PUBLIC_ANNOUNCE_STAGE_EXPR})=1
                     AND observed_at<=?3 ORDER BY observed_at DESC,id DESC LIMIT 1), ?4)
                   BETWEEN ?5 AND ?3"
        ))?;
        let mut rows = statement.query(params![
            ip,
            family,
            now,
            generated_at,
            now.saturating_sub(7 * 86_400)
        ])?;
        while let Some(row) = rows.next()? {
            ids.insert(row.get(0)?);
        }
    }
    Ok(ids)
}

impl Cache {
    pub(super) fn page(
        &self,
        db: &Connection,
        generation: i64,
        filters: &Filters,
        now: i64,
        generated_at: i64,
    ) -> Result<Page, StoreError> {
        let mut selection = Selection::new(filters);
        if let Some(ip) = selection.ip {
            selection.targets = target_ids(db, ip, now, generated_at)?;
        }
        if !self.select(db, generation, &mut selection)? {
            crate::alerts::OVERSIZE.warn("snapshot_cache_limit");
            scan(db, |id, url, keys| {
                selection.visit(id, &url.to_ascii_lowercase(), keys);
                Ok(())
            })?;
        }
        // No cache guard or reference to an old generation crosses this point.
        selection.hydrate(db, now)
    }

    fn select(
        &self,
        db: &Connection,
        generation: i64,
        selection: &mut Selection,
    ) -> Result<bool, StoreError> {
        {
            let current = self.0.read().map_err(|_| StoreError)?;
            if let Some(snapshot) = current.as_ref()
                && snapshot.generation == generation
            {
                return Ok(snapshot.select(selection));
            }
        }
        // One builder. A delayed reader with an older SQLite snapshot may use
        // its own index but must never replace the newer shared generation.
        let mut current = self.0.write().map_err(|_| StoreError)?;
        if let Some(snapshot) = current.as_ref()
            && snapshot.generation == generation
        {
            return Ok(snapshot.select(selection));
        }
        let next = Snapshot {
            generation,
            index: Index::load(db, SLOT_BYTES)?,
        };
        let selected = next.select(selection);
        if current
            .as_ref()
            .is_none_or(|old| old.generation < generation)
        {
            *current = Some(next);
        }
        Ok(selected)
    }
}

impl Snapshot {
    fn select(&self, selection: &mut Selection) -> bool {
        if let Some(index) = &self.index {
            index.select(selection);
            true
        } else {
            false
        }
    }
}

struct Selection {
    query: String,
    prefix: String,
    ip: Option<IpAddr>,
    url_ids: HashSet<String>,
    targets: HashSet<String>,
    requested: usize,
    limit: usize,
    total: usize,
    rows: Vec<String>,
}

impl Selection {
    fn new(filters: &Filters) -> Self {
        let mut query: String = filters.query.chars().take(128).collect();
        query.make_ascii_lowercase();
        let ip = public_search_ip(&query).and_then(|s| s.parse().ok());
        let prefix = match filters.protocol.as_str() {
            "udp" | "http" | "https" => format!("{}://", filters.protocol),
            _ => String::new(),
        };
        let limit = filters.limit.clamp(1, 100);
        Self {
            query,
            prefix,
            ip,
            url_ids: HashSet::new(),
            targets: HashSet::new(),
            requested: filters.page.clamp(1, 10_000),
            limit,
            total: 0,
            rows: Vec::with_capacity(limit),
        }
    }

    fn page_number(&self) -> usize {
        self.requested.min(self.total.div_ceil(self.limit).max(1))
    }

    fn visit(&mut self, id: &str, url: &str, keys: Keys) {
        let protocol = url.starts_with(&self.prefix);
        if keys.alias {
            if protocol && self.ip.is_some() && keys.literal == self.ip {
                self.url_ids.insert(id.to_owned());
            }
            return;
        }
        if let Some(ip) = self.ip {
            let target = self.targets.contains(id);
            let literal = keys.literal == Some(ip) || self.url_ids.contains(id);
            // The shared-address note includes targets across protocols, while
            // URL matches and the actual list respect the selected protocol.
            if protocol && keys.literal == Some(ip) {
                self.url_ids.insert(id.to_owned());
            }
            if !(protocol && (target || literal)) {
                return;
            }
        } else if !protocol || !url.contains(&self.query) {
            return;
        }
        // Keep the last nonempty page until the requested page starts. This
        // also clamps oversized page numbers without a second search pass.
        if self.total < self.requested * self.limit {
            let index = self.total % self.limit;
            if let Some(row) = self.rows.get_mut(index) {
                id.clone_into(row);
            } else {
                self.rows.push(id.to_owned());
            }
        }
        self.total += 1;
    }

    fn hydrate(self, db: &Connection, now: i64) -> Result<Page, StoreError> {
        let page_number = self.page_number();
        let mut page = Page {
            items: Vec::with_capacity(self.rows.len()),
            total: Some(self.total as u64),
            page: page_number,
            limit: self.limit,
            warming: false,
            has_snapshot: false,
            matched_ip: self.ip.map(|ip| ip.to_string()),
            shared_ip_count: self.targets.union(&self.url_ids).count(),
            ip_match_ids: self.targets,
            url_ip_match_ids: self.url_ids,
        };
        let remaining = self.total.saturating_sub((page_number - 1) * self.limit);
        for id in self.rows.into_iter().take(remaining) {
            let Some(endpoint) = PublicStore::endpoint_from_db(db, &id, now)? else {
                continue;
            };
            if endpoint.id != id || endpoint.alias_of.is_some() {
                continue;
            }
            page.items.push(endpoint);
        }
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracker_model::{LIST_SCHEMA, PUBLIC_SCHEMA};

    fn projection() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(PUBLIC_SCHEMA).unwrap();
        db.execute_batch(LIST_SCHEMA).unwrap();
        db.execute_batch(
            "INSERT INTO endpoint_view(id,url,protocol,service_id,samples,standard,best,
                                       all_eligible,first_seen,baseline)
             VALUES ('one','https://one.example.org/announce','https','one',0,0,0,0,0,0);",
        )
        .unwrap();
        db
    }

    #[test]
    fn index_budget_counts_both_buffers_and_limits_overlapping_generations() {
        let db = projection();
        let index = Index::load(&db, SLOT_BYTES).unwrap().unwrap();
        let bytes = index.entries.capacity() * size_of::<Entry>() + index.text.capacity();
        assert!(bytes <= SLOT_BYTES);
        assert!(Index::load(&db, bytes - 1).unwrap().is_none());
        assert!(Index::load(&db, bytes).unwrap().is_some());
        let overhead = size_of::<Cache>() + size_of::<Snapshot>();
        assert!(2 * SLOT_BYTES + overhead <= CACHE_BYTES);

        // A projection too large to cache must still serve the current list.
        // Use a deliberately oversized invalid URL to exercise the budget
        // without having to populate thousands of rows or retain its text.
        db.execute_batch(
            "INSERT INTO endpoint_view(id,url,protocol,service_id,samples,standard,best,
                                       all_eligible,first_seen,baseline)
             VALUES ('oversize',zeroblob(8388608),'https','bad',0,0,0,0,0,0);
             INSERT INTO endpoints VALUES('one','one','https://one.example.org/announce',0,0,0,'');",
        )
        .unwrap();
        let endpoint = tracker_model::Endpoint {
            id: "one".into(),
            url: "https://one.example.org/announce".into(),
            service_id: "one".into(),
            ..Default::default()
        };
        db.execute(
            "UPDATE endpoints SET payload=?1 WHERE id='one'",
            [serde_json::to_string(&endpoint).unwrap()],
        )
        .unwrap();
        let cache = Cache::default();
        for _ in 0..2 {
            let page = cache.page(&db, 1, &Filters::default(), 10, 10).unwrap();
            assert_eq!(page.total, Some(1));
            assert_eq!(page.items[0].id, "one");
            assert!(cache.0.read().unwrap().as_ref().unwrap().index.is_none());
        }
    }

    #[test]
    fn delayed_reader_cannot_republish_an_older_generation() {
        let old = projection();
        let new = projection();
        new.execute("UPDATE endpoint_view SET id='two'", [])
            .unwrap();
        let cache = Cache::default();
        let select = |db: &Connection, generation| {
            let mut selection = Selection::new(&Filters::default());
            assert!(cache.select(db, generation, &mut selection).unwrap());
            selection.rows
        };
        assert_eq!(select(&new, 2), ["two"]);
        assert_eq!(select(&old, 1), ["one"]);
        // A hit cannot read the projection or any endpoint payloads.
        new.execute_batch("DROP TABLE endpoint_view; DROP TABLE endpoints;")
            .unwrap();
        assert_eq!(select(&new, 2), ["two"]);
    }

    #[test]
    fn target_expires_at_the_rolling_boundary_even_without_a_new_generation() {
        let db = projection();
        db.execute_batch(
            "UPDATE endpoint_view SET ipv4='8.8.8.8';
             INSERT INTO observations(endpoint_id,observed_at,family,payload)
             VALUES ('one',100,'ipv4','{\"stage\":\"announce\",\"target_ip\":\"8.8.8.8\"}'),
                    ('one',200,'ipv4','{\"stage\":\"handshake\"}');",
        )
        .unwrap();
        let ip = "8.8.8.8".parse().unwrap();
        let end = 100 + 7 * 86_400;
        assert!(target_ids(&db, ip, end, end).unwrap().contains("one"));
        assert!(target_ids(&db, ip, end + 1, end).unwrap().is_empty());
    }
}
