CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY,v TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS endpoints(id TEXT PRIMARY KEY,service_id TEXT NOT NULL,url TEXT NOT NULL UNIQUE,first_seen INTEGER NOT NULL,baseline INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS observations(id INTEGER PRIMARY KEY AUTOINCREMENT,endpoint_id TEXT NOT NULL,observed_at INTEGER NOT NULL,family TEXT NOT NULL,
 stage TEXT NOT NULL,result TEXT NOT NULL,protocol_reply INTEGER NOT NULL,
 http_status INTEGER,latency_ms REAL,error_category TEXT,target_ip TEXT,
 payload TEXT AS (json_object('observed_at',observed_at,'endpoint_id',endpoint_id,'family',family,
  'stage',stage,'result',result,'protocol_reply',json(iif(protocol_reply,'true','false')),
  'http_status',http_status,'latency_ms',latency_ms,'error_category',error_category,'target_ip',target_ip)) VIRTUAL);
CREATE INDEX IF NOT EXISTS observations_lookup ON observations(endpoint_id,observed_at);
CREATE TABLE IF NOT EXISTS daily(endpoint_id TEXT NOT NULL, day INTEGER NOT NULL, family TEXT NOT NULL, checks INTEGER NOT NULL, successes INTEGER NOT NULL, replies INTEGER NOT NULL,reply_checks INTEGER NOT NULL, PRIMARY KEY(endpoint_id,day,family));
CREATE TABLE IF NOT EXISTS samples(id INTEGER PRIMARY KEY AUTOINCREMENT,endpoint_id TEXT NOT NULL,sample_id TEXT NOT NULL,source TEXT NOT NULL,observed_at INTEGER NOT NULL,handshakes INTEGER NOT NULL,bitmap_observations INTEGER NOT NULL,coverage REAL);
CREATE TABLE IF NOT EXISTS pauses(host TEXT PRIMARY KEY, until INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS sample_catalog(sample_id TEXT PRIMARY KEY,source TEXT NOT NULL,info_hash BLOB NOT NULL,piece_count INTEGER NOT NULL,piece_length INTEGER NOT NULL,total_length INTEGER NOT NULL,observed_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS sample_catalog_hash ON sample_catalog(info_hash);
CREATE TABLE IF NOT EXISTS observed_peers(endpoint_id TEXT NOT NULL,sample_id TEXT NOT NULL,peer_key TEXT NOT NULL,observed_at INTEGER NOT NULL,PRIMARY KEY(endpoint_id,sample_id,peer_key));
CREATE INDEX IF NOT EXISTS sample_endpoint_time ON samples(endpoint_id,observed_at);
CREATE INDEX IF NOT EXISTS sample_lookup ON samples(endpoint_id,sample_id,observed_at);
CREATE INDEX IF NOT EXISTS observed_peers_time ON observed_peers(endpoint_id,observed_at);
CREATE INDEX IF NOT EXISTS sample_age ON samples(observed_at);
CREATE INDEX IF NOT EXISTS observed_peers_age ON observed_peers(observed_at);
CREATE INDEX IF NOT EXISTS observations_age ON observations(observed_at);
CREATE INDEX IF NOT EXISTS observation_revision ON observations(endpoint_id,id DESC);
CREATE INDEX IF NOT EXISTS sample_revision ON samples(endpoint_id,id DESC);
CREATE INDEX IF NOT EXISTS health_endpoint_time ON observations(endpoint_id,observed_at) WHERE stage='announce';
CREATE TABLE IF NOT EXISTS announce_due(endpoint_id TEXT NOT NULL,family TEXT NOT NULL,resource TEXT NOT NULL,until INTEGER NOT NULL,PRIMARY KEY(endpoint_id,family,resource));
CREATE INDEX IF NOT EXISTS announce_due_expiry ON announce_due(until);
CREATE TABLE IF NOT EXISTS activity_cursor(endpoint_id TEXT PRIMARY KEY,last_attempt INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS activity_cursor_order ON activity_cursor(last_attempt);
CREATE TABLE IF NOT EXISTS endpoint_alias(alias_id TEXT PRIMARY KEY,canonical_id TEXT NOT NULL,target_ip TEXT NOT NULL,updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS infrastructure(host TEXT PRIMARY KEY,payload TEXT NOT NULL,updated_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS infrastructure_age ON infrastructure(updated_at);
CREATE TABLE IF NOT EXISTS pool_registry(sample_id TEXT PRIMARY KEY,hash BLOB NOT NULL,pool TEXT NOT NULL,source TEXT NOT NULL,payload TEXT NOT NULL,active INTEGER NOT NULL,updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS native_history(bucket INTEGER PRIMARY KEY,instance TEXT NOT NULL,payload TEXT NOT NULL);
DROP TABLE IF EXISTS probe_traces;
CREATE INDEX IF NOT EXISTS health_latest_family ON observations(endpoint_id,family,observed_at DESC,id DESC) WHERE stage='announce';
CREATE INDEX IF NOT EXISTS endpoints_by_service ON endpoints(service_id,first_seen);
CREATE INDEX IF NOT EXISTS sample_source_time ON samples(endpoint_id,observed_at,sample_id,source);
CREATE INDEX IF NOT EXISTS peer_window ON observed_peers(endpoint_id,observed_at,peer_key);
CREATE VIEW IF NOT EXISTS services AS SELECT service_id, MIN(first_seen) AS first_seen, MAX(baseline) AS baseline FROM endpoints GROUP BY service_id;
PRAGMA user_version=140;
