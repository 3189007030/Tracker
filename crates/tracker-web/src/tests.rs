use std::{path::Path, sync::Arc, time::Duration};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use rusqlite::{Connection, params};
use tempfile::TempDir;
use tower::ServiceExt;
use tracker_model::{
    Endpoint, Evidence, FamilyStatus, Infrastructure, Observation, Overview, PUBLIC_SCHEMA,
    VERSION, public_observation_target_index_sql,
};

use crate::{
    ReadError, Site, app, app_with_site,
    html::{Lang, compact_number},
    read_store,
    store::{PublicStore, public_tracker_url},
};

async fn get(router: &Router, uri: &str) -> (StatusCode, axum::http::HeaderMap, String) {
    get_with_language(router, uri, Some("zh-CN,zh;q=0.9")).await
}

async fn get_with_language(
    router: &Router,
    uri: &str,
    language: Option<&str>,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut request = Request::builder().uri(uri);
    if let Some(language) = language {
        request = request.header(header::ACCEPT_LANGUAGE, language);
    }
    let response = router
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    let body = to_bytes(body, 4 * 1024 * 1024).await.unwrap();
    (
        parts.status,
        parts.headers,
        String::from_utf8(body.to_vec()).unwrap(),
    )
}

#[tokio::test]
async fn browser_language_is_negotiated_without_shared_cache_leakage() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let router = app(dir.path().to_path_buf());
    for (accept, expected) in [
        (Some("zh-CN, en;q=0.9"), "zh"),
        (Some("zh-TW;q=0.4, fr;q=0.9"), "en"),
        (Some("en;q=0, zh-Hant;q=0.8"), "zh"),
        (Some("zh;q=0, de;q=0.5"), "en"),
        (Some("zh;q=garbage, en;q=0.1"), "en"),
        (None, "en"),
    ] {
        let (status, headers, body) = get_with_language(&router, "/", accept).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_LANGUAGE], expected);
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert!(
            headers
                .get_all(header::VARY)
                .iter()
                .any(|v| v == "Accept-Language")
        );
        assert!(body.contains(&format!("<html lang=\"{expected}\"")));
    }
    let (_, headers, body) = get_with_language(&router, "/?lang=zh", Some("en")).await;
    assert_eq!(headers[header::CONTENT_LANGUAGE], "zh");
    assert!(
        headers[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .contains("public")
    );
    assert!(body.contains("<html lang=\"zh\""));
    let (_, headers, _) = get_with_language(&router, "/?lang=invalid", Some("en")).await;
    assert_eq!(headers[header::CONTENT_LANGUAGE], "en");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    for path in [
        "/trackers?protocol=udp",
        "/trackers/partial?q=x",
        "/sources",
        "/declaration",
        "/tracker/missing",
        "/missing/deeper",
    ] {
        let (_, headers, _) = get_with_language(&router, path, Some("zh")).await;
        assert_eq!(headers[header::CONTENT_LANGUAGE], "zh", "{path}");
        assert_eq!(headers[header::CACHE_CONTROL], "no-store", "{path}");
    }
    let (status, headers, _) = get_with_language(&router, "/tools", Some("zh")).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(headers[header::LOCATION], "/?lang=zh#native-trackers");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    for path in ["/api/v1/overview", "/trackers.txt"] {
        let (_, en_headers, en_body) = get_with_language(&router, path, Some("en")).await;
        let (_, zh_headers, zh_body) = get_with_language(&router, path, Some("zh")).await;
        assert_eq!(en_body, zh_body);
        assert_eq!(
            en_headers.get(header::CACHE_CONTROL),
            zh_headers.get(header::CACHE_CONTROL)
        );
        assert!(en_headers.get(header::CONTENT_LANGUAGE).is_none());
    }
}

#[tokio::test]
async fn saturated_store_reads_return_fast_503() {
    let dir = TempDir::new().unwrap();
    let router = app_with_site(Site {
        store: PublicStore::new(dir.path()),
        read_permits: Arc::new(tokio::sync::Semaphore::new(0)),
        feed_permits: Arc::new(tokio::sync::Semaphore::new(1)),
    });
    let (status, headers, body) = get(&router, "/api/v1/overview").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers[header::RETRY_AFTER], "2");
    assert!(body.contains("public_snapshot_busy"));
}

#[tokio::test]
async fn cancelled_store_waiter_does_not_release_running_blocking_permit() {
    let dir = TempDir::new().unwrap();
    let site = Site {
        store: PublicStore::new(dir.path()),
        read_permits: Arc::new(tokio::sync::Semaphore::new(1)),
        feed_permits: Arc::new(tokio::sync::Semaphore::new(1)),
    };
    let started = Arc::new(tokio::sync::Notify::new());
    let started_in_job = Arc::clone(&started);
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let task_site = site.clone();
    let task = tokio::spawn(async move {
        read_store(&task_site, move |_store| {
            started_in_job.notify_one();
            release_rx.recv().unwrap();
            Ok(())
        })
        .await
    });
    started.notified().await;
    task.abort();
    let _ = task.await;

    assert!(matches!(
        read_store(&site, |_store| Ok(())).await,
        Err(ReadError::Busy)
    ));
    release_tx.send(()).unwrap();
    let permit = tokio::time::timeout(
        Duration::from_secs(3),
        site.read_permits.clone().acquire_owned(),
    )
    .await
    .unwrap()
    .unwrap();
    drop(permit);
}

#[tokio::test]
async fn timestamps_render_with_machine_values_and_utc_fallbacks() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    let timestamp = 1_793_522_600_i64;
    let overview = Overview {
        generated_at: timestamp,
        ..Default::default()
    };
    db.execute(
        "UPDATE documents SET payload=?1 WHERE key='overview'",
        [serde_json::to_string(&overview).unwrap()],
    )
    .unwrap();
    let router = app(dir.path().to_path_buf());
    let (_, _, home) = get(&router, "/?lang=en").await;
    let utc = chrono::DateTime::from_timestamp_secs(timestamp).unwrap();
    assert!(home.contains(&format!(
        "<time datetime=\"{}\">{}</time>",
        utc.format("%Y-%m-%dT%H:%M:%SZ"),
        utc.format("%Y-%m-%d %H:%M UTC")
    )));
    assert!(
        home.contains("data-local-time-label=\"X axis: local time.\">X axis: UTC time.</span>")
    );
    assert!(home.find("/assets/tools.js?").unwrap() < home.find("/assets/charts.js?").unwrap());

    let (_, _, detail) = get(&router, "/tracker/example_id?lang=en").await;
    assert!(detail.contains("data-title-timestamp="));
    assert!(detail.contains("data-title-utc="));
    assert!(detail.contains("<th>Time</th>"));
    assert!(detail.contains("/assets/charts.js?v=1.3.5"));
    assert!(!detail.contains("<th>Stage</th>"));
    assert!(detail.matches("<time datetime=").count() >= 3);
    assert!(detail.contains(" UTC</time>"));
}

fn add_endpoint(db: &Connection, endpoint: &Endpoint) {
    db.execute(
        "INSERT INTO endpoints(id,service_id,url,first_seen,baseline,updated_at,payload) VALUES(?1,?2,?3,?4,?5,?6,?7)",
        params![endpoint.id, endpoint.service_id, endpoint.url, endpoint.first_seen, endpoint.baseline, endpoint.updated_at, serde_json::to_string(endpoint).unwrap()],
    ).unwrap();
}

fn add_observation(db: &Connection, observation: &Observation) {
    db.execute(
        "INSERT INTO observations(endpoint_id,observed_at,family,payload) VALUES(?1,?2,?3,?4)",
        params![
            observation.endpoint_id,
            observation.observed_at,
            observation.family,
            serde_json::to_string(observation).unwrap()
        ],
    )
    .unwrap();
}

fn fixture(root: &Path) {
    let db = Connection::open(root.join("public.sqlite3")).unwrap();
    db.execute_batch(PUBLIC_SCHEMA).unwrap();
    db.execute_batch(&public_observation_target_index_sql())
        .unwrap();
    let now = tracker_model::unix_now();
    let overview = Overview {
        version: VERSION.to_owned(),
        generated_at: now,
        endpoints: 1,
        services: 1,
        standard_count: 1,
        best_count: 0,
        all_count: 1,
        warming: false,
    };
    db.execute(
        "INSERT INTO documents VALUES('overview',?1,?2)",
        params![serde_json::to_string(&overview).unwrap(), now],
    )
    .unwrap();
    let feed = "https://tracker.example.org/announce\nudp://tracker.example.org:6969/announce\nhttps://tracker.example.org/announce?passkey=secret\n";
    db.execute(
        "INSERT INTO documents VALUES('feed:trackers.txt',?1,?2)",
        params![serde_json::to_string(feed).unwrap(), now],
    )
    .unwrap();
    let endpoint = Endpoint {
        id: "example_id".into(),
        service_id: "tracker.example.org".into(),
        url: "https://tracker.example.org/announce".into(),
        protocol: "https".into(),
        host: "ignored-host".into(),
        first_seen: now - 60,
        baseline: false,
        updated_at: now,
        colocated: false,
        alias_of: None,
        families: vec![
            FamilyStatus {
                family: "ipv4".into(),
                state: "failed".into(),
                checked_at: Some(now - 5),
                valid_until: Some(now + 60),
                next_check_at: None,
                http_status: Some(200),
                protocol_result: Some("failed".into()),
                error_category: Some("tracker_rejection".into()),
                latency_ms: Some(19.0),
            },
            FamilyStatus {
                family: "ipv6".into(),
                state: "not_published".into(),
                checked_at: Some(now - 5),
                valid_until: Some(now + 60),
                ..Default::default()
            },
        ],
        evidence: Evidence {
            checks_24h: 4,
            successes_24h: 3,
            replies_24h: 4,
            reply_checks_24h: 4,
            success_rate_24h: Some(0.75),
            reply_rate_24h: Some(1.0),
            ..Default::default()
        },
        infrastructure: Infrastructure {
            asn: Some("AS64500".into()),
            organization: Some("<script>provider</script>".into()),
            country: Some("US".into()),
            updated_at: Some(now - 30),
        },
    };
    add_endpoint(&db, &endpoint);
    let private = Endpoint {
        id: "private_id".into(),
        service_id: "private".into(),
        url: "https://tracker.example.org/announce?passkey=secret".into(),
        ..endpoint.clone()
    };
    add_endpoint(&db, &private);
    let first = Observation {
        endpoint_id: "example_id".into(),
        observed_at: now - 120,
        family: "ipv4".into(),
        stage: "announce".into(),
        result: "accepted".into(),
        protocol_reply: true,
        http_status: Some(200),
        latency_ms: Some(11.0),
        error_category: None,
        target_ip: Some("93.184.216.34".into()),
    };
    add_observation(&db, &first);
    let timed_out = Observation {
        observed_at: now - 60,
        result: "failed".into(),
        protocol_reply: false,
        http_status: None,
        latency_ms: Some(5000.0),
        error_category: Some("timeout".into()),
        ..first.clone()
    };
    add_observation(&db, &timed_out);
    let last = Observation {
        observed_at: now - 5,
        latency_ms: Some(19.0),
        result: "failed".into(),
        error_category: Some("tracker_rejection".into()),
        ..first.clone()
    };
    add_observation(&db, &last);
    let v6 = Observation {
        family: "ipv6".into(),
        error_category: Some("203.0.113.44:9876".into()),
        ..first.clone()
    };
    add_observation(&db, &v6);
    let old = Observation {
        observed_at: now - 86_401,
        ..first.clone()
    };
    add_observation(&db, &old);
    let future = Observation {
        observed_at: now + 100,
        ..first
    };
    add_observation(&db, &future);
}

#[test]
fn detail_counts_visible_and_hidden_rows_with_focus_semantics() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    let now = tracker_model::unix_now();
    add_observation(
        &db,
        &Observation {
            endpoint_id: "example_id".into(),
            observed_at: now - 3,
            family: "ipv4".into(),
            stage: "announce".into(),
            result: "unsupported".into(),
            error_category: Some("unsupported".into()),
            ..Observation::default()
        },
    );
    add_observation(
        &db,
        &Observation {
            endpoint_id: "example_id".into(),
            observed_at: now - 2,
            family: "ipv6".into(),
            stage: "announce".into(),
            result: "failed".into(),
            error_category: Some("family_unavailable".into()),
            ..Observation::default()
        },
    );
    let focus_id: i64 = db
        .query_row("SELECT last_insert_rowid()", [], |row| row.get(0))
        .unwrap();
    drop(db);

    let store = PublicStore::new(dir.path());
    let hidden = store
        .detail_log("example_id", now, "24h", 1, false, None)
        .unwrap();
    assert_eq!(hidden.hidden_no_address, 2);
    assert_eq!(hidden.total, 4);
    assert!(!hidden.include_no_address);

    let included = store
        .detail_log("example_id", now, "24h", 1, true, None)
        .unwrap();
    assert_eq!(included.hidden_no_address, 2);
    assert_eq!(included.total, 6);
    assert!(included.include_no_address);

    let focused = store
        .detail_log("example_id", now, "24h", 1, false, Some(focus_id))
        .unwrap();
    assert_eq!(focused.hidden_no_address, 2);
    assert_eq!(focused.total, 6);
    assert!(focused.include_no_address);
    assert_eq!(focused.focus_id, Some(focus_id));
}

#[tokio::test]
async fn missing_public_data_stays_warming_without_creating_a_database() {
    let dir = TempDir::new().unwrap();
    let router = app(dir.path().to_path_buf());
    let (status, _, body) = get(&router, "/healthz").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(VERSION));
    assert_eq!(
        get(&router, "/readyz").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let (status, headers, body) = get(&router, "/trackers.txt").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(body.is_empty());
    let (_, _, body) = get(&router, "/api/v1/overview").await;
    let overview: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(overview["endpoints"].is_null());
    assert!(overview["generated_at"].is_null());
    let (_, _, body) = get(&router, "/api/v1/trackers").await;
    let page: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(page["total"].is_null());
    let (_, _, body) = get(&router, "/").await;
    assert!(body.contains("<strong>—</strong>"));
    assert!(!dir.path().join("public.sqlite3").exists());
}

#[tokio::test]
async fn initialized_empty_store_is_zero_but_a_missing_snapshot_remains_unknown() {
    let dir = TempDir::new().unwrap();
    let db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    db.execute_batch(PUBLIC_SCHEMA).unwrap();
    drop(db);
    let router = app(dir.path().to_path_buf());
    let (_, _, body) = get(&router, "/api/v1/trackers").await;
    let page: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(page["total"], 0);
    assert_eq!(page["has_snapshot"], false);
    let (_, _, body) = get(&router, "/trackers").await;
    assert!(body.contains("公开快照尚未生成"));
}

#[tokio::test]
async fn fresh_snapshot_is_ready_even_if_no_tracker_qualifies_yet() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    let overview = Overview {
        version: VERSION.to_owned(),
        generated_at: tracker_model::unix_now(),
        warming: true,
        ..Overview::default()
    };
    db.execute(
        "UPDATE documents SET payload=?1 WHERE key='overview'",
        [serde_json::to_string(&overview).unwrap()],
    )
    .unwrap();
    drop(db);
    let router = app(dir.path().to_path_buf());
    let (status, _, body) = get(&router, "/readyz").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("\"evidence\":\"warming\""));
    let (_, _, filtered) = get(&router, "/trackers?q=does-not-exist").await;
    assert!(filtered.contains("没有符合条件的端点"));
    assert!(!filtered.contains("公开快照尚未生成"));
}

#[tokio::test]
async fn details_explain_protocol_rejection_and_plot_only_observed_events() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let router = app(dir.path().to_path_buf());
    assert_eq!(get(&router, "/readyz").await.0, StatusCode::OK);
    let (status, headers, body) = get(&router, "/tracker/example_id").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("HTTP 200"));
    assert!(body.contains("协议拒绝"));
    assert!(body.contains("timeline-point neutral"));
    assert!(body.contains("timeline-point failure"));
    assert!(body.contains("未发现地址"));
    assert!(body.contains("新增"));
    assert!(body.contains("AS64500"));
    assert!(body.contains("&lt;script&gt;provider&lt;/script&gt;"));
    assert!(!body.contains("<script>provider</script>"));
    assert!(body.contains("不能精确定位机房"));
    assert!(!body.contains("203.0.113.44"));
    assert!(
        !body.contains("5000 ms"),
        "timeout duration is not shown as response latency"
    );
    assert!(
        !body.contains("class=\"chart-line ipv4\""),
        "a timeout breaks the line between successful observations"
    );
    assert!(
        headers[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .contains("default-src 'none'")
    );
    let (_, _, english) = get(&router, "/tracker/example_id?lang=en").await;
    assert!(english.contains("Protocol rejection"));
    assert!(english.contains("No address"));
}

#[tokio::test]
async fn stale_snapshot_is_marked_stale_and_not_ready() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    let overview = Overview {
        version: VERSION.to_owned(),
        generated_at: tracker_model::unix_now() - 601,
        warming: false,
        ..Overview::default()
    };
    db.execute(
        "UPDATE documents SET payload=?1 WHERE key='overview'",
        [serde_json::to_string(&overview).unwrap()],
    )
    .unwrap();
    drop(db);
    let router = app(dir.path().to_path_buf());
    assert_eq!(
        get(&router, "/readyz").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let (_, _, body) = get(&router, "/").await;
    assert!(body.contains("runtime-strip"));
    // The page still renders its hero section; the previous check looked for a
    // class the home page no longer produces ("hero" alone), so it never failed.
    assert!(body.contains("class=\"hero home-hero\""));
    // This fixture publishes no native minute sample, so the first KPI must
    // stay an explicit unknown instead of rendering a misleading zero.
    assert!(body.contains("暂无已发布采样"));
}

#[tokio::test]
async fn api_filters_future_old_wrong_family_and_untrusted_details() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let router = app(dir.path().to_path_buf());
    let (status, _, body) = get(
        &router,
        "/api/v1/trackers/example_id/observations?family=ipv4&window=24h",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["items"].as_array().unwrap().len(), 3);
    assert!(
        value["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["error_category"] == "timeout" && row["latency_ms"].is_null())
    );
    assert!(!body.contains("203.0.113.44"));
    assert_eq!(
        get(
            &router,
            "/api/v1/trackers/example_id/observations?family=other"
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        get(
            &router,
            "/api/v1/trackers/example_id/observations?limit=501"
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        get(&router, "/api/v1/trackers?limit=101").await.0,
        StatusCode::BAD_REQUEST
    );
    let (_, _, endpoints) = get(&router, "/api/v1/trackers").await;
    assert!(!endpoints.contains("passkey"));
    assert!(!endpoints.contains("secret"));
    assert!(!endpoints.contains("score"));
}

#[tokio::test]
async fn incomplete_reply_and_unusable_peers_remain_distinct() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    let now = tracker_model::unix_now();
    let incomplete = Observation {
        observed_at: now - 1,
        endpoint_id: "example_id".into(),
        family: "ipv4".into(),
        stage: "announce".into(),
        result: "unknown".into(),
        protocol_reply: false,
        http_status: Some(200),
        latency_ms: Some(1234.0),
        error_category: Some("incomplete_protocol".into()),
        target_ip: None,
    };
    add_observation(&db, &incomplete);
    add_observation(
        &db,
        &Observation {
            stage: "sample_announce".into(),
            result: "accepted".into(),
            protocol_reply: true,
            latency_ms: Some(17.0),
            error_category: Some("peers_unusable".into()),
            ..incomplete.clone()
        },
    );
    add_observation(
        &db,
        &Observation {
            stage: "sample_announce".into(),
            result: "empty".into(),
            protocol_reply: true,
            latency_ms: Some(18.0),
            error_category: None,
            ..incomplete.clone()
        },
    );
    add_observation(
        &db,
        &Observation {
            error_category: Some("secret-peer-address".into()),
            latency_ms: None,
            ..incomplete
        },
    );
    drop(db);
    let router = app(dir.path().to_path_buf());
    let (_, _, body) = get(&router, "/api/v1/trackers/example_id/observations").await;
    let payload: serde_json::Value = serde_json::from_str(&body).unwrap();
    let items = payload["items"].as_array().unwrap();
    let incomplete = items
        .iter()
        .find(|event| event["error_category"] == "incomplete_protocol")
        .unwrap();
    assert_eq!(incomplete["result"], "unknown");
    assert_eq!(incomplete["http_status"], 200);
    assert_eq!(incomplete["protocol_reply"], false);
    assert!(incomplete["latency_ms"].is_null());
    assert!(
        items
            .iter()
            .any(|event| event["error_category"] == "peers_unusable"
                && event["result"] == "accepted"
                && event["protocol_reply"] == true)
    );
    assert!(
        items
            .iter()
            .any(|event| event["stage"] == "sample_announce" && event["result"] == "empty")
    );
    assert!(!body.contains("secret-peer-address"));
    let (_, _, body) = get(
        &router,
        "/api/v1/trackers/example_id/observations?stage=handshake",
    )
    .await;
    let handshakes: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(handshakes["items"].as_array().unwrap().is_empty());

    let (_, _, chinese) = get(&router, "/tracker/example_id").await;
    assert!(chinese.contains("协议回复不完整，未验证"));
    assert!(!chinese.contains("有效回复，但无可用于验证的节点"));
    assert!(!chinese.contains("有效回复，节点为空"));
    assert!(!chinese.contains("已获得候选节点"));
    assert!(!chinese.contains("节点握手成功"));
    assert!(!chinese.contains("1234 ms"));
    assert!(chinese.contains("timeline-point unknown"));
    assert_eq!(chinese.matches("class=\"chart-point ").count(), 3);
    let (_, _, english) = get(&router, "/tracker/example_id?lang=en").await;
    assert!(english.contains("Incomplete protocol reply; unverified"));
    assert!(!english.contains("Valid reply, but no usable peers for verification"));
    assert!(!english.contains("Valid reply, no peers"));
}

#[tokio::test]
async fn diagnostic_stages_keep_empty_timeout_and_handshake_distinct() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    let now = tracker_model::unix_now();
    let base = Observation {
        observed_at: now - 2,
        endpoint_id: "example_id".into(),
        family: "ipv4".into(),
        stage: "sample_announce".into(),
        result: "accepted".into(),
        protocol_reply: true,
        http_status: Some(200),
        latency_ms: Some(23.0),
        error_category: None,
        target_ip: None,
    };
    add_observation(&db, &base);
    add_observation(
        &db,
        &Observation {
            result: "empty".into(),
            ..base.clone()
        },
    );
    add_observation(
        &db,
        &Observation {
            result: "failed".into(),
            protocol_reply: false,
            http_status: None,
            latency_ms: Some(9000.0),
            error_category: Some("timeout".into()),
            ..base.clone()
        },
    );
    add_observation(
        &db,
        &Observation {
            stage: "handshake".into(),
            result: "accepted".into(),
            // Invalid Tracker-only fields are discarded for peer handshakes.
            protocol_reply: true,
            http_status: Some(200),
            latency_ms: Some(13.0),
            ..base.clone()
        },
    );
    add_observation(
        &db,
        &Observation {
            stage: "handshake".into(),
            result: "failed".into(),
            protocol_reply: false,
            http_status: None,
            error_category: Some("transport".into()),
            ..base.clone()
        },
    );
    add_observation(
        &db,
        &Observation {
            stage: "handshake".into(),
            result: "unknown".into(),
            protocol_reply: false,
            http_status: None,
            error_category: Some("budget_exhausted".into()),
            ..base
        },
    );
    drop(db);
    let router = app(dir.path().to_path_buf());
    let (_, _, body) = get(
        &router,
        "/api/v1/trackers/example_id/observations?stage=sample_announce",
    )
    .await;
    let samples: serde_json::Value = serde_json::from_str(&body).unwrap();
    let samples = samples["items"].as_array().unwrap();
    assert_eq!(samples.len(), 3);
    assert!(
        samples
            .iter()
            .all(|event| event["stage"] == "sample_announce")
    );
    assert!(samples.iter().any(|event| event["result"] == "empty"));
    assert!(samples.iter().any(|event| event["result"] == "failed"
        && event["error_category"] == "timeout"
        && event["latency_ms"].is_null()));
    let (_, _, body) = get(
        &router,
        "/api/v1/trackers/example_id/observations?stage=handshake",
    )
    .await;
    let handshakes: serde_json::Value = serde_json::from_str(&body).unwrap();
    let handshakes = handshakes["items"].as_array().unwrap();
    assert_eq!(handshakes.len(), 3);
    assert!(handshakes.iter().all(|event| event["stage"] == "handshake"
        && event["http_status"].is_null()
        && event["protocol_reply"] == false));
    assert!(
        handshakes
            .iter()
            .any(|event| event["result"] == "accepted" && event["latency_ms"] == 13.0)
    );
    assert_eq!(
        get(
            &router,
            "/api/v1/trackers/example_id/observations?stage=unexpected"
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    let (_, _, chinese) = get(&router, "/tracker/example_id").await;
    for text in [
        "样本通告",
        "已获得候选节点",
        "有效回复，节点为空",
        "样本通告超时",
        "节点握手成功",
        "节点握手失败",
        "本地预算不足",
    ] {
        assert!(!chinese.contains(text), "removed diagnostic leaked: {text}");
    }
    assert_eq!(chinese.matches("class=\"timeline-point ").count(), 4);
    assert_eq!(chinese.matches("class=\"chart-point ").count(), 3);
    assert!(!chinese.contains("9000 ms"));
    let (_, _, english) = get(&router, "/tracker/example_id?lang=en").await;
    for text in [
        "Sample announce",
        "Candidate peers returned",
        "Valid reply, no peers",
        "Sample announce timed out",
        "Peer handshake succeeded",
        "Peer handshake failed",
        "Local budget exhausted",
    ] {
        assert!(!english.contains(text), "removed diagnostic leaked: {text}");
    }
}

#[tokio::test]
async fn many_diagnostic_events_do_not_hide_the_health_chart() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let mut db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    let tx = db.transaction().unwrap();
    let event = Observation {
        observed_at: tracker_model::unix_now(),
        endpoint_id: "example_id".into(),
        family: "ipv4".into(),
        stage: "sample_announce".into(),
        result: "empty".into(),
        protocol_reply: true,
        http_status: Some(200),
        latency_ms: Some(10.0),
        error_category: None,
        target_ip: None,
    };
    for _ in 0..501 {
        add_observation(&tx, &event);
    }
    tx.commit().unwrap();
    drop(db);
    let router = app(dir.path().to_path_buf());
    let (_, _, health) = get(
        &router,
        "/api/v1/trackers/example_id/observations?stage=announce",
    )
    .await;
    let health: serde_json::Value = serde_json::from_str(&health).unwrap();
    assert_eq!(health["items"].as_array().unwrap().len(), 4);
    let (_, _, page) = get(&router, "/tracker/example_id").await;
    assert_eq!(page.matches("class=\"timeline-point ").count(), 4);
    assert_eq!(page.matches("class=\"chart-point ").count(), 3);
}

#[tokio::test]
async fn udp_never_inherits_http_status_and_expired_family_is_stale() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    let payload: String = db
        .query_row(
            "SELECT payload FROM endpoints WHERE id='example_id'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let mut endpoint: Endpoint = serde_json::from_str(&payload).unwrap();
    endpoint.url = "udp://tracker.example.org:6969/announce".into();
    endpoint.protocol = "udp".into();
    let now = tracker_model::unix_now();
    endpoint.families[0].valid_until = Some(now - 1);
    endpoint.families[0].next_check_at = Some(now + 7200);
    endpoint.families[0].error_category = Some("timeout".into());
    endpoint.families[1].valid_until = endpoint.families[0].valid_until;
    endpoint.families[1].error_category = Some("family_unavailable".into());
    db.execute(
        "UPDATE endpoints SET url=?1,payload=?2 WHERE id='example_id'",
        params![endpoint.url, serde_json::to_string(&endpoint).unwrap()],
    )
    .unwrap();
    let (row_id, payload): (i64, String) = db.query_row("SELECT id,payload FROM observations WHERE endpoint_id='example_id' AND family='ipv4' ORDER BY observed_at DESC LIMIT 1", [], |r|Ok((r.get(0)?,r.get(1)?))).unwrap();
    let mut observation: Observation = serde_json::from_str(&payload).unwrap();
    observation.result = "failed".into();
    observation.protocol_reply = true; // UDP connect succeeded; announce then timed out.
    observation.error_category = Some("timeout".into());
    db.execute(
        "UPDATE observations SET payload=?1 WHERE id=?2",
        params![serde_json::to_string(&observation).unwrap(), row_id],
    )
    .unwrap();
    drop(db);
    let router = app(dir.path().to_path_buf());
    let (_, _, detail) = get(&router, "/api/v1/trackers/example_id").await;
    let value: serde_json::Value = serde_json::from_str(&detail).unwrap();
    assert_eq!(value["families"][0]["state"], "stale");
    assert_eq!(value["families"][0]["next_check_at"], now + 7200);
    assert!(value["families"][0]["http_status"].is_null());
    let (_, _, observations) = get(
        &router,
        "/api/v1/trackers/example_id/observations?family=ipv4",
    )
    .await;
    let value: serde_json::Value = serde_json::from_str(&observations).unwrap();
    assert!(
        value["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["http_status"].is_null())
    );
    assert!(
        value["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["protocol_reply"] == true && row["result"] == "failure")
    );
    let (_, _, html) = get(&router, "/tracker/example_id").await;
    assert!(!html.contains("HTTP 200"));
    assert!(html.contains("IPV4 · 等待复测"));
    assert!(html.contains("IPV6 · 待复测"));
    assert!(!html.contains("观测过期"));
    assert!(html.contains("最早可复测 · <time datetime="));
    assert!(html.contains("24h 成功率是过去 24 小时的历史统计"));
    let (_, _, listing) = get(&router, "/trackers?lang=zh").await;
    assert!(listing.contains("<small>上次检测 · 超时</small>"));
    assert!(listing.contains("<small>上次检测 · 未发现地址</small>"));
    let (_, _, listing) = get(&router, "/trackers/partial?lang=en").await;
    assert!(listing.contains("IPV4 · Waiting"));
    assert!(listing.contains("IPV6 · Recheck due"));
    assert!(listing.contains("<small>Last check · Timed out</small>"));
    assert!(listing.contains("<small>Last check · No address</small>"));
}

#[tokio::test]
async fn feed_formats_share_entries_and_support_conditional_responses() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let router = app(dir.path().to_path_buf());
    let (status, headers, text) = get(&router, "/trackers.txt").await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.ends_with('\n'));
    assert_eq!(text.lines().count(), 2);
    assert!(!text.contains("passkey"));
    let etag = headers[header::ETAG].clone();
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/trackers.txt")
                .header(header::IF_NONE_MATCH, etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    let (_, _, json) = get(&router, "/trackers.json").await;
    let values: Vec<String> = serde_json::from_str(&json).unwrap();
    assert_eq!(values, text.lines().map(str::to_owned).collect::<Vec<_>>());
    let (_, _, rss) = get(&router, "/trackers.rss").await;
    assert_eq!(rss.matches("<item>").count(), 2);
    assert!(!rss.contains("secret"));
    assert_eq!(
        get(&router, "/unsupported.txt").await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn large_feed_memory_is_bounded_until_the_response_body_is_released() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let router = app(dir.path().to_path_buf());
    let first = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/trackers.txt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let head = router
        .clone()
        .oneshot(
            Request::builder()
                .method("HEAD")
                .uri("/trackers.txt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(head.status(), StatusCode::OK);
    assert!(to_bytes(head.into_body(), 1024).await.unwrap().is_empty());
    let second = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/trackers_all.rss")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::SERVICE_UNAVAILABLE);
    drop(first);
    assert_eq!(get(&router, "/trackers.txt").await.0, StatusCode::OK);
}

#[tokio::test]
async fn search_input_is_escaped_and_corrupt_public_store_is_unavailable() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let router = app(dir.path().to_path_buf());
    let (_, _, body) = get(
        &router,
        "/trackers?q=%3Cscript%3Ealert%281%29%3C%2Fscript%3E",
    )
    .await;
    assert!(!body.contains("<script>"));
    assert!(body.contains("&lt;script&gt;"));
    let other = TempDir::new().unwrap();
    std::fs::write(other.path().join("public.sqlite3"), b"not a database").unwrap();
    let corrupt = app(other.path().to_path_buf());
    assert_eq!(
        get(&corrupt, "/api/v1/overview").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(get(&corrupt, "/healthz").await.0, StatusCode::OK);
}

#[tokio::test]
async fn ip_search_matches_normalized_hosts_shared_targets_and_canonical_aliases() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    let now = tracker_model::unix_now();
    let shared = Endpoint {
        id: "shared_ip_id".into(),
        service_id: "shared.example.org".into(),
        url: "https://shared.example.org/announce".into(),
        protocol: "https".into(),
        host: "shared.example.org".into(),
        updated_at: now,
        ..Endpoint::default()
    };
    add_endpoint(&db, &shared);
    add_observation(
        &db,
        &Observation {
            observed_at: now - 1,
            endpoint_id: shared.id.clone(),
            family: "ipv4".into(),
            stage: "announce".into(),
            result: "accepted".into(),
            protocol_reply: true,
            http_status: Some(200),
            latency_ms: Some(20.0),
            error_category: None,
            target_ip: Some("93.184.216.34".into()),
        },
    );
    let canonical = Endpoint {
        id: "canonical_v6_id".into(),
        service_id: "v6.example.org".into(),
        url: "https://v6.example.org/announce".into(),
        protocol: "https".into(),
        host: "v6.example.org".into(),
        updated_at: now,
        ..Endpoint::default()
    };
    add_endpoint(&db, &canonical);
    let alias = Endpoint {
        id: "v6_ip_alias".into(),
        service_id: canonical.service_id.clone(),
        url: "https://[2606:4700:4700::1111]/announce".into(),
        protocol: "https".into(),
        host: "2606:4700:4700::1111".into(),
        updated_at: now,
        alias_of: Some(canonical.id.clone()),
        ..Endpoint::default()
    };
    add_endpoint(&db, &alias);
    let path_only = Endpoint {
        id: "path_only_ip".into(),
        service_id: "path.example.org".into(),
        url: "https://path.example.org/announce/8.8.4.4".into(),
        protocol: "https".into(),
        host: "path.example.org".into(),
        updated_at: now,
        ..Endpoint::default()
    };
    add_endpoint(&db, &path_only);
    drop(db);

    let router = app(dir.path().to_path_buf());
    let (_, _, shared_page) = get(&router, "/trackers?q=93.184.216.34&lang=en").await;
    assert!(shared_page.contains("example_id"));
    assert!(shared_page.contains("shared_ip_id"));
    assert!(shared_page.contains("target-ip-match"));
    assert!(shared_page.contains("2 endpoints match this IP"));

    let (_, _, v6_page) = get(
        &router,
        "/trackers?q=%5B2606%3A4700%3A4700%3A0000%3A0000%3A0000%3A0000%3A1111%5D&lang=en",
    )
    .await;
    assert!(v6_page.contains("canonical_v6_id"));
    assert!(!v6_page.contains("v6_ip_alias"));
    assert!(!v6_page.contains("path_only_ip"));
    let (_, _, path_ip_page) = get(&router, "/trackers?q=8.8.4.4&lang=en").await;
    assert!(!path_ip_page.contains("path_only_ip"));

    let (_, _, api) = get(&router, "/api/v1/trackers?q=93.184.216.34&lang=en").await;
    let api: serde_json::Value = serde_json::from_str(&api).unwrap();
    assert!(api.get("matched_ip").is_none());
    assert!(api.get("shared_ip_count").is_none());
}

#[tokio::test]
async fn detail_log_paginates_windows_collapses_no_address_and_focuses_across_pages() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    db.execute(
        "DELETE FROM observations WHERE endpoint_id='example_id'",
        [],
    )
    .unwrap();
    let now = tracker_model::unix_now();
    let mut focus_id = None;
    let mut no_address_focus_id = None;
    for index in 0..60 {
        let no_address = index % 13 == 0;
        add_observation(
            &db,
            &Observation {
                endpoint_id: "example_id".into(),
                observed_at: now - index,
                family: "ipv4".into(),
                stage: "announce".into(),
                result: if no_address {
                    "unsupported"
                } else {
                    "accepted"
                }
                .into(),
                protocol_reply: !no_address,
                http_status: Some(200),
                latency_ms: Some(25.0),
                error_category: if no_address {
                    Some("family_unavailable".into())
                } else {
                    None
                },
                target_ip: (!no_address).then(|| "93.184.216.34".into()),
            },
        );
        if index == 57 {
            focus_id = Some(db.last_insert_rowid());
        }
        if index == 52 {
            no_address_focus_id = Some(db.last_insert_rowid());
        }
    }
    add_observation(
        &db,
        &Observation {
            endpoint_id: "example_id".into(),
            observed_at: now - 2 * 86_400,
            family: "ipv4".into(),
            stage: "announce".into(),
            result: "accepted".into(),
            protocol_reply: true,
            http_status: Some(200),
            latency_ms: Some(30.0),
            error_category: None,
            target_ip: Some("93.184.216.34".into()),
        },
    );
    drop(db);
    let router = app(dir.path().to_path_buf());

    let (_, _, first) = get(&router, "/tracker/example_id?lang=en").await;
    assert!(first.contains("Entries 1–50 / 55"));
    assert!(first.contains("Show no-address entries (5)"));
    assert_eq!(first.matches("<tr id=\"observation-").count(), 50);
    assert!(first.contains("response bodies or returned peer lists"));
    assert!(first.contains("Target IP is the Tracker address"));

    let id = focus_id.unwrap();
    let (_, _, focused) = get(&router, &format!("/tracker/example_id?lang=en&focus={id}")).await;
    assert!(focused.contains("Page 2 / 2"));
    assert!(focused.contains(&format!(
        "id=\"observation-{id}\" tabindex=\"-1\" class=\"observation-focus\""
    )));
    assert!(focused.contains(&format!("#observation-{id}")));

    let no_address_id = no_address_focus_id.unwrap();
    let (_, _, no_address_focused) = get(
        &router,
        &format!("/tracker/example_id?lang=en&focus={no_address_id}"),
    )
    .await;
    assert!(no_address_focused.contains("Entries 51–60 / 60"));
    assert!(no_address_focused.contains(&format!(
        "id=\"observation-{no_address_id}\" tabindex=\"-1\" class=\"observation-focus\""
    )));
    assert!(no_address_focused.contains("include_no_address=1"));

    let (_, _, expanded) = get(&router, "/tracker/example_id?lang=en&include_no_address=1").await;
    assert!(expanded.contains("Entries 1–50 / 60"));
    assert!(expanded.contains("Hide no-address entries (5)"));

    let (_, _, week) = get(&router, "/tracker/example_id?lang=en&window=7d").await;
    assert!(week.contains("Entries 1–50 / 56"));
    assert!(week.contains("window=7d"));

    let (_, _, invalid) = get(&router, "/tracker/example_id?lang=en&window=30d").await;
    assert_eq!(invalid, "invalid detail filters");
}

#[test]
fn tracker_url_filter_rejects_credentials_and_untrusted_schemes() {
    assert!(public_tracker_url("udp://example.org:6969/announce").is_some());
    assert!(public_tracker_url("https://example.org/announce").is_some());
    assert!(public_tracker_url("http://8.8.8.8/announce").is_some());
    for bad in [
        "file:///etc/passwd",
        "https://u:p@example.org/announce",
        "https://example.org/announce?passkey=secret",
        "https://example.org/%70asskey/announce",
        "https://example.org/0123456789abcdef0123456789abcdef/announce",
        "http://127.0.0.1/announce",
        "http://192.168.0.1/announce",
        "http://100.64.0.1/announce",
        "http://[::1]/announce",
        "http://localhost/announce",
        "http://tracker.local/announce",
    ] {
        assert!(public_tracker_url(bad).is_none(), "accepted {bad}");
    }
}

#[test]
fn protocol_reply_uses_its_own_denominator() {
    let endpoint = Endpoint {
        id: "sample".into(),
        host: "tracker.example.org".into(),
        evidence: Evidence {
            checks_24h: 4,
            successes_24h: 3,
            replies_24h: 5,
            reply_checks_24h: 5,
            reply_rate_24h: Some(1.0),
            ..Default::default()
        },
        ..Default::default()
    };
    let page = crate::html::detail(
        &endpoint,
        &crate::store::DetailLog::default(),
        tracker_model::unix_now(),
        crate::html::Lang::Zh,
    );
    assert!(page.contains("5 / 5"));
    assert!(!page.contains("5 / 4"));
}

#[tokio::test]
async fn legacy_pages_redirect_and_home_has_copyable_endpoints() {
    let dir = TempDir::new().unwrap();
    let router = app(dir.path().to_path_buf());
    let (status, headers, _) = get(&router, "/tools?lang=en").await;
    assert_eq!(status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(headers[header::LOCATION], "/?lang=en#native-trackers");
    let (status, headers, _) = get(&router, "/methodology?lang=zh").await;
    assert_eq!(status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(headers[header::LOCATION], "/sources?lang=zh");
    let (_, _, home) = get(&router, "/?lang=en").await;
    for url in [
        "https://tracker.augrains.com/announce",
        "http://tracker.augrains.com/announce",
        "udp://udp.augrains.com:6969/announce",
        "trackers_best.txt",
        "trackers_https.txt",
    ] {
        assert!(home.contains(url));
    }
    assert!(!home.contains("announce.augrains.com"));
    assert!(home.contains("id=\"native-trackers\""));
    for filename in [
        "trackers.txt",
        "trackers_best.txt",
        "trackers_all.txt",
        "trackers_udp.txt",
        "trackers_http.txt",
        "trackers_https.txt",
    ] {
        let url = format!("https://tracker.augrains.com/{filename}");
        assert!(home.contains(&format!(
            "<a href=\"/{filename}\" title=\"{url}\">{filename}</a>"
        )));
        assert!(home.contains(&format!("aria-label=\"Copy {filename}\"")));
        assert!(home.contains(&format!(
            "value=\"{url}\" aria-label=\"Subscription URL\" readonly spellcheck=\"false\" hidden"
        )));
    }
    assert_eq!(
        home.matches("class=\"subscription-row\" data-copy-row")
            .count(),
        6
    );
    assert!(home.contains("/assets/style.css?v=1.3.5"));
    assert!(home.contains("href=\"https://github.com/3189007030/Tracker\""));
    assert!(home.contains("/assets/tools.js?v=1.2.9"));
    assert!(home.contains("/assets/charts.js?v=1.3.5"));
    assert!(home.contains("/assets/chart.umd.js?v=4.6.1"));
    assert!(!home.contains("/api/v1/experiments"));
    assert!(!home.contains("href=\"/tools"));
    let (status, headers, js) = get(&router, "/assets/charts.js").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .contains("javascript")
    );
    assert!(js.contains("/api/v1/stats/history"));
}

#[tokio::test]
async fn legacy_sample_records_are_unreachable_and_history_stays_bounded() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    db.execute_batch("CREATE TABLE public_samples(id TEXT PRIMARY KEY,payload TEXT,updated_at INTEGER); CREATE TABLE public_runs(id TEXT PRIMARY KEY,endpoint_id TEXT,sample_id TEXT,observed_at INTEGER,family TEXT,payload TEXT);").unwrap();
    let now = tracker_model::unix_now();
    let sample = serde_json::json!({"id":"sample_1","pool":"software","source":"Debian","name":"Public sample","magnet":"magnet:?xt=urn:btih:0123456789012345678901234567890123456789","metadata_available":true,"discovered_at":now,"private_address":"203.0.113.77"});
    db.execute(
        "INSERT INTO public_samples VALUES(?1,?2,?3)",
        params!["sample_1", sample.to_string(), now],
    )
    .unwrap();
    let bad = serde_json::json!({"id":"sample_bad","pool":"forum","source":"论坛","name":"论坛","magnet":"magnet:?xt=urn:btih:0123456789012345678901234567890123456789&dn=secret","metadata_available":false,"discovered_at":now});
    db.execute(
        "INSERT INTO public_samples VALUES(?1,?2,?3)",
        params!["sample_bad", bad.to_string(), now],
    )
    .unwrap();
    let run = serde_json::json!({"id":"run_1","endpoint_id":"example_id","sample_id":"sample_1","observed_at":now,"family":"ipv4","announce_result":"accepted","error_category":null,"nodes":[{"ordinal":1,"handshake":true,"bitmap_available":true,"error_category":null,"peer_address":"203.0.113.77"}],"bitmap_observations":1,"coverage":0.5,"info_hash":"do-not-publish"});
    db.execute(
        "INSERT INTO public_runs VALUES(?1,?2,?3,?4,?5,?6)",
        params![
            "run_1",
            "example_id",
            "sample_1",
            now,
            "ipv4",
            run.to_string()
        ],
    )
    .unwrap();
    let point = serde_json::json!({"at":now-60,"instance":"boot_1","counters":{"accepted_announces":20,"untrusted_address":13},"gauges":{"peers":3.0,"secret":4.0}});
    db.execute(
        "INSERT INTO stats_history VALUES(?1,?2,?3)",
        params![now - 60, "boot_1", point.to_string()],
    )
    .unwrap();
    drop(db);
    let router = app(dir.path().to_path_buf());
    for path in [
        "/api/v1/samples/sample_1",
        "/api/v1/samples/sample_bad",
        "/api/v1/trackers/example_id/runs?page=1&limit=25",
    ] {
        let (status, _, body) = get(&router, path).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!body.contains("magnet:?xt=urn:btih:"));
        assert!(!body.contains("do-not-publish"));
    }
    let (status, _, body) = get(&router, "/api/v1/stats/history?window=24h").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("accepted_announces"));
    assert!(!body.contains("untrusted_address"));
    assert!(!body.contains("secret"));
    assert_eq!(
        get(&router, "/api/v1/stats/history?window=2y").await.0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn new_public_tables_warm_without_creating_or_writing_a_database() {
    let dir = TempDir::new().unwrap();
    let router = app(dir.path().to_path_buf());
    let (status, _, body) = get(&router, "/api/v1/stats/history?window=7d").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("\"items\":[]"));
    assert_eq!(
        get(&router, "/api/v1/samples/missing").await.0,
        StatusCode::NOT_FOUND
    );
    assert!(!dir.path().join("public.sqlite3").exists());
}

#[tokio::test]
async fn home_summary_uses_fresh_published_counts_and_keeps_missing_unknown() {
    let dir = TempDir::new().unwrap();
    let store = crate::store::PublicStore::new(dir.path());
    let now = tracker_model::unix_now();
    assert!(store.native_summary(now).unwrap().is_none());
    assert!(!dir.path().join("public.sqlite3").exists());
    fixture(dir.path());
    let db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    let point = serde_json::json!({"at":now-60,"instance":"boot_1","counters":{"accepted_announces":0,"private_counter":7},"gauges":{"peers":0.0,"swarms":0.0,"secret":9.0}});
    db.execute(
        "INSERT INTO stats_history VALUES(?1,?2,?3)",
        params![now - 60, "boot_1", point.to_string()],
    )
    .unwrap();
    let summary = store.native_summary(now).unwrap().unwrap();
    assert_eq!(summary["peers"], 0);
    assert_eq!(summary["swarms"], 0);
    assert_eq!(summary["announces"], 0);
    assert!(summary.get("secret").is_none());
    assert!(summary.get("private_counter").is_none());
    assert!(store.native_summary(now + 181).unwrap().is_none());
    let router = app(dir.path().to_path_buf());
    let (status, headers, _) = get(&router, "/status?lang=en").await;
    assert_eq!(status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(headers[header::LOCATION], "/?lang=en");
    let (status, _, body) = get(&router, "/declaration?lang=en").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("magnet:?xt=urn:btih:"));
}

#[tokio::test]
async fn pool_reasons_and_staleness_are_shown_independently() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    let now = tracker_model::unix_now();
    let pools = serde_json::json!([
        {"pool":"software","count":12,"target":100,"updated_at":now,"last_attempt_at":now,"stale":false,"status":"partial","error_category":"http_502"},
        {"pool":"forum","count":0,"target":100,"updated_at":0,"last_attempt_at":now,"stale":true,"status":"deferred","error_category":"robots_denied"}
    ]);
    db.execute(
        "INSERT INTO documents VALUES ('sample_pools',?1,?2)",
        params![pools.to_string(), now],
    )
    .unwrap();
    drop(db);
    let router = app(dir.path().to_path_buf());
    let (_, _, body) = get(&router, "/sources").await;
    assert!(body.contains("公共资源样本池"));
    assert!(!body.contains("公开软件样本池"));
    let software = body
        .split("<article class=\"metric\">")
        .nth(1)
        .unwrap()
        .split("</article>")
        .next()
        .unwrap();
    assert!(software.contains("部分就绪"));
    assert!(software.contains("来源返回 HTTP 502"));
    assert!(!software.contains("数据已过期"));
    assert!(body.contains("等待来源"));
    assert!(body.contains("来源 robots 规则不允许"));
    assert!(body.contains("更新时间: 未知"));
    let (_, _, english) = get(&router, "/sources?lang=en").await;
    assert!(english.contains("Public resource pool"));
    assert!(english.contains("fixed, reproducible test identifiers"));
    assert!(english.contains("do not establish malicious intent"));
    let (_, _, listing) = get(&router, "/trackers").await;
    assert!(listing.contains("href=\"/trackers.txt\""));
    assert!(listing.contains("复制标准订阅地址"));
}

#[tokio::test]
async fn partial_pool_without_error_does_not_claim_deferred_source() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    let now = tracker_model::unix_now();
    let pools = serde_json::json!([
        {"pool":"forum","count":12,"target":100,"updated_at":now,"last_attempt_at":now,"stale":false,"status":"partial","error_category":null}
    ]);
    db.execute(
        "INSERT INTO documents VALUES ('sample_pools',?1,?2)",
        params![pools.to_string(), now],
    )
    .unwrap();
    drop(db);
    let router = app(dir.path().to_path_buf());
    let (_, _, body) = get(&router, "/sources").await;
    assert!(body.contains("部分就绪"));
    assert!(!body.contains("部分来源延后"));
    assert!(body.contains("不会自动导致 Tracker 下架"));
}

#[tokio::test]
async fn family_breakdown_includes_sanitized_failures() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let router = app(dir.path().to_path_buf());
    let (_, _, body) = get(&router, "/tracker/example_id").await;
    assert!(body.contains("IPV4 1/3 · IPV6 1/1"));
    assert!(body.contains("IPV4 2/3 · IPV6 1/1"));
}

#[test]
fn incomplete_coverage_never_rounds_up_to_twenty_four_hours() {
    let overview = Overview {
        version: VERSION.to_owned(),
        generated_at: tracker_model::unix_now(),
        endpoints: 0,
        services: 0,
        standard_count: 0,
        best_count: 0,
        all_count: 0,
        warming: false,
    };
    let native = serde_json::json!({"covered_seconds_24h": 86_399});
    let body = crate::html::home(&overview, Some(&native), Lang::Zh);
    assert!(body.contains("采样覆盖 23.9 小时，非完整 24 小时"));
    assert!(!body.contains("系统在线"));
    assert!(!body.contains("公共快照持续更新"));
    let missing = Overview {
        generated_at: 0,
        endpoints: 42,
        services: 17,
        ..overview
    };
    let body = crate::html::home(&missing, None, Lang::Zh);
    assert!(body.contains(r#"class="snapshot-time">—"#));
    assert!(body.contains("<dt>公开端点</dt><dd>—</dd>"));
    assert!(body.contains("<dt>独立服务</dt><dd>—</dd>"));
}

#[tokio::test]
async fn list_page_uses_live_search_and_accessible_pagination() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    let now = tracker_model::unix_now();
    for index in 0..30 {
        let host = format!("extra{index}.example.org");
        let endpoint = Endpoint {
            id: format!("extra_{index}"),
            service_id: host.clone(),
            url: format!("https://{host}/announce"),
            protocol: "https".into(),
            host,
            first_seen: now - 120,
            baseline: false,
            updated_at: now,
            colocated: false,
            families: Vec::new(),
            evidence: Evidence {
                checks_24h: 1,
                successes_24h: 1,
                success_rate_24h: Some(1.0),
                ..Default::default()
            },
            infrastructure: Infrastructure::default(),
            alias_of: None,
        };
        add_endpoint(&db, &endpoint);
    }
    drop(db);
    let router = app(dir.path().to_path_buf());
    let (status, _, page) = get(&router, "/trackers?lang=zh").await;
    assert_eq!(status, StatusCode::OK);
    for needle in [
        "data-tracker-filters",
        "data-tracker-results",
        "/assets/list.js?v=1.3.5",
        "data-page-jump",
        "name=\"limit\"",
        "第 1 / 2",
        "data-page=\"2\"",
        "aria-live=\"polite\"",
    ] {
        assert!(page.contains(needle), "list page is missing {needle}");
    }
    let (status, headers, fragment) = get(&router, "/trackers/partial?lang=zh&page=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(!fragment.contains("<html"));
    assert!(fragment.contains("第 1 / 2"));
    let (_, _, second) = get(&router, "/trackers/partial?lang=zh&page=2").await;
    assert!(second.contains("第 2 / 2"));
    let (status, _, clamped) = get(&router, "/trackers/partial?lang=zh&page=99").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(clamped, second);
    let (status, _, _) = get(&router, "/trackers/partial?lang=zh&page=0").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (_, _, body) = get(&router, "/api/v1/trackers?q=extra&page=2&limit=100").await;
    let filtered: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(filtered["total"], 30);
    assert_eq!(filtered["page"], 1);
    assert_eq!(filtered["items"].as_array().unwrap().len(), 30);
}

#[tokio::test]
async fn detail_shows_target_ip_localized_reasons_and_dashes_for_no_address() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    let now = tracker_model::unix_now();
    add_observation(
        &db,
        &Observation {
            observed_at: now - 2,
            endpoint_id: "example_id".into(),
            family: "ipv6".into(),
            stage: "announce".into(),
            result: "unknown".into(),
            protocol_reply: false,
            http_status: None,
            latency_ms: None,
            error_category: Some("family_unavailable".into()),
            target_ip: None,
        },
    );
    let no_address_id = db.last_insert_rowid();
    add_observation(
        &db,
        &Observation {
            observed_at: now - 3,
            endpoint_id: "example_id".into(),
            family: "ipv4".into(),
            stage: "announce".into(),
            result: "failed".into(),
            protocol_reply: false,
            http_status: Some(502),
            latency_ms: None,
            error_category: Some("http_error".into()),
            target_ip: Some("93.184.216.34".into()),
        },
    );
    add_observation(
        &db,
        &Observation {
            observed_at: now - 1,
            endpoint_id: "example_id".into(),
            family: "ipv4".into(),
            stage: "announce".into(),
            result: "failed".into(),
            protocol_reply: false,
            http_status: Some(429),
            latency_ms: None,
            error_category: Some("rate_limited".into()),
            target_ip: Some("93.184.216.34".into()),
        },
    );
    drop(db);
    let router = app(dir.path().to_path_buf());
    let (status, _, body) = get(&router, "/tracker/example_id?lang=zh").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<th>\u{76ee}\u{6807} IP</th>"));
    assert!(body.contains("93.184.216.34"));
    assert!(body.contains("HTTP 429 \u{b7} \u{9891}\u{7387}\u{9650}\u{5236}"));
    assert!(body.contains("HTTP 502 \u{b7} \u{7f51}\u{5173}\u{9519}\u{8bef}"));
    assert!(!body.contains("rate_limited"));
    assert!(!body.contains("family_unavailable"));
    let default_rows = body
        .split("<tbody>")
        .nth(1)
        .unwrap()
        .split("</tbody>")
        .next()
        .unwrap();
    let no_address_row = format!("id=\"observation-{no_address_id}\"");
    assert!(!default_rows.contains(no_address_row.as_str()));
    assert!(!body.contains("<th>\u{9636}\u{6bb5}</th>"));
    let chart_json = body
        .split("<script type=\"application/json\" data-detail-observations>")
        .nth(1)
        .unwrap()
        .split("</script>")
        .next()
        .unwrap();
    let chart_data: serde_json::Value = serde_json::from_str(chart_json).unwrap();
    assert!(!chart_json.contains("error_category"));
    let rate_limited = chart_data
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["observation"]["http_status"] == 429)
        .unwrap();
    assert_eq!(rate_limited["observation"]["display_state"], "neutral");
    assert!(
        rate_limited["observation"]["display_reason"]
            .as_str()
            .unwrap()
            .contains("\u{9891}\u{7387}\u{9650}\u{5236}")
    );
    let (_, _, expanded) = get(&router, "/tracker/example_id?lang=zh&include_no_address=1").await;
    let expanded_row = expanded
        .split(&format!("<tr id=\"observation-{no_address_id}\""))
        .nth(1)
        .unwrap()
        .split("</tr>")
        .next()
        .unwrap();
    let cells: Vec<_> = expanded_row
        .split("<td>")
        .skip(1)
        .map(|cell| cell.split("</td>").next().unwrap())
        .collect();
    assert_eq!(cells.len(), 8);
    assert_eq!(cells[1], "IPV6");
    for index in [2, 4, 5, 6, 7] {
        assert_eq!(
            cells[index], "-",
            "unexpected cell {index} for event {no_address_id}: {expanded_row}"
        );
    }
    assert!(body.contains("\u{4e0d}\u{8ba1}\u{5165} 24h \u{6210}\u{529f}\u{7387}"));
    assert!(body.contains("\u{5408}\u{8ba1}"));
}

#[tokio::test]
async fn aliased_endpoint_is_hidden_from_the_list_and_redirects_to_canonical() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    let now = tracker_model::unix_now();
    db.execute("DELETE FROM endpoints WHERE id='private_id'", [])
        .unwrap();
    let alias = Endpoint {
        id: "alias_id".into(),
        service_id: "alias.example.net".into(),
        url: "http://93.184.216.34:6969/announce".into(),
        protocol: "http".into(),
        host: "93.184.216.34".into(),
        first_seen: now - 60,
        baseline: false,
        updated_at: now,
        colocated: false,
        families: Vec::new(),
        evidence: Evidence {
            checks_24h: 1,
            successes_24h: 1,
            success_rate_24h: Some(1.0),
            ..Default::default()
        },
        infrastructure: Infrastructure::default(),
        alias_of: Some("example_id".into()),
    };
    add_endpoint(&db, &alias);
    drop(db);
    let router = app(dir.path().to_path_buf());
    let (_, _, list) = get(&router, "/trackers?lang=zh").await;
    assert!(!list.contains("93.184.216.34"));
    assert!(list.contains("tracker.example.org"));
    let meta = list
        .find("list-meta")
        .map(|i| &list[i..(i + 260).min(list.len())])
        .unwrap_or("");
    assert!(list.contains("\u{7aef}\u{70b9}: 1"), "list-meta was {meta}");
    let (status, headers, _) = get(&router, "/tracker/alias_id?lang=zh").await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(headers[header::LOCATION], "/tracker/example_id?lang=zh");
    let (_, _, api) = get(&router, "/api/v1/trackers?lang=zh").await;
    let page: serde_json::Value = serde_json::from_str(&api).unwrap();
    assert_eq!(page["total"], 1);
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    let (_, _, detail) = get(&router, "/api/v1/trackers/alias_id").await;
    let alias_json: serde_json::Value = serde_json::from_str(&detail).unwrap();
    assert_eq!(alias_json["alias_of"], "example_id");
}

#[test]
fn english_compact_numbers_use_the_thousand_scale() {
    assert_eq!(compact_number(9_999.0, Lang::En), "9999");
    assert_eq!(compact_number(10_000.0, Lang::En), "10.0k");
    assert_eq!(compact_number(12_345.0, Lang::En), "12.3k");
    assert_eq!(compact_number(566_542.0, Lang::En), "566.5k");
    assert_eq!(compact_number(999_960.0, Lang::En), "1.0M");
    assert_eq!(compact_number(1_234_567.0, Lang::En), "1.2M");
    assert_eq!(compact_number(566_542.0, Lang::Zh), "56.7 万");
    assert_eq!(compact_number(1_234_567.0, Lang::Zh), "123.5 万");
}

#[tokio::test]
async fn failed_handshakes_are_reported_and_the_ghost_verdict_stays_unpublished() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    let now = tracker_model::unix_now();
    for category in ["poisoned_peers", "handshake_failed"] {
        add_observation(
            &db,
            &Observation {
                endpoint_id: "example_id".into(),
                observed_at: now - 10,
                family: "ipv4".into(),
                stage: "announce".into(),
                result: "failed".into(),
                protocol_reply: false,
                http_status: None,
                latency_ms: None,
                error_category: Some(category.to_owned()),
                target_ip: None,
            },
        );
    }
    drop(db);
    let router = app(dir.path().to_path_buf());
    let (status, _, body) = get(
        &router,
        "/api/v1/trackers/example_id/observations?family=ipv4&window=24h",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    let mut categories: Vec<&str> = Vec::new();
    for item in value["items"].as_array().unwrap() {
        let details = item.get("error_category");
        if let Some(category) = details.and_then(serde_json::Value::as_str) {
            categories.push(category);
        }
    }
    assert!(
        categories.contains(&"handshake_failed"),
        "categories: {categories:?}"
    );
    // The ghost-sample verdict is not reliable enough to publish as a label.
    assert!(
        !categories.contains(&"poisoned_peers"),
        "categories: {categories:?}"
    );
}

#[tokio::test]
async fn light_theme_palettes_stay_in_sync() {
    let dir = TempDir::new().unwrap();
    let router = app(dir.path().to_path_buf());
    let (status, headers, css) = get(&router, "/assets/style.css").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .contains("text/css")
    );
    // Both light palettes are required: the media-query one keeps a
    // system-light visitor from seeing a dark first paint, the attribute one
    // serves an explicit choice. They must therefore never diverge.
    let normalize = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let automatic = normalize(block_body(&css, ":root:not([data-theme=\"dark\"])"));
    let explicit = normalize(block_body(&css, "html[data-theme=\"light\"]"));
    for name in ["--faint", "--on-accent", "--chart-line-1"] {
        assert!(automatic.contains(name), "automatic palette lost {name}");
        assert!(explicit.contains(name), "explicit palette lost {name}");
    }
    assert_eq!(automatic, explicit, "the two light palettes diverged");
}

/// The declarations between the first `{` after `marker` and its matching `}`.
fn block_body<'a>(css: &'a str, marker: &str) -> &'a str {
    let Some(position) = css.find(marker) else {
        panic!("style.css no longer contains {marker}");
    };
    let rest = &css[position + marker.len()..];
    let Some(open) = rest.find('{') else {
        panic!("style.css has no block after {marker}");
    };
    let mut depth = 0usize;
    for (offset, character) in rest[open..].char_indices() {
        match character {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &rest[open + 1..open + offset];
                }
            }
            _ => {}
        }
    }
    panic!("style.css has an unbalanced block after {marker}");
}

// Build the publisher's compact projection locally so the same fixture can exercise
// a legacy database, a migration with no generation, and a completed publication.
fn publish_index(db: &Connection, generation: i64) {
    db.execute_batch(tracker_model::LIST_SCHEMA).unwrap();
    db.execute_batch(
        "DELETE FROM endpoint_view;
         INSERT INTO endpoint_view(id,url,protocol,service_id,rate,samples,latency,alias_of,
                                   standard,best,all_eligible,first_seen,baseline)
         SELECT id,url,json_extract(payload,'$.protocol'),service_id,
                json_extract(payload,'$.evidence.success_rate_24h'),
                json_extract(payload,'$.evidence.sample_count_7d'),
                json_extract(payload,'$.evidence.median_latency_ms'),
                json_extract(payload,'$.alias_of'),0,0,0,first_seen,baseline FROM endpoints;",
    )
    .unwrap();
    db.execute(
        "INSERT OR REPLACE INTO publication_meta(k,v) VALUES('generation',?1)",
        [generation],
    )
    .unwrap();
}

#[test]
fn generation_index_matches_legacy_sort_search_and_clamped_pages() {
    use crate::store::Filters;

    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    for (id, protocol, rate, samples, latency) in [
        ("z", "https", Some(1.0), 4, Some(20.0)),
        ("b", "https", Some(1.0), 4, Some(10.0)),
        ("A", "https", Some(1.0), 4, Some(10.0)),
        ("c", "udp", Some(1.0), 5, None),
        ("d", "http", None, 6, Some(5.0)),
    ] {
        add_endpoint(
            &db,
            &Endpoint {
                id: id.into(),
                url: format!("{protocol}://{id}.example.org/announce"),
                protocol: protocol.into(),
                service_id: "one_service".into(),
                evidence: Evidence {
                    success_rate_24h: rate,
                    sample_count_7d: samples,
                    median_latency_ms: latency,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
    }
    let store = PublicStore::new(dir.path());
    let now = tracker_model::unix_now();
    let pages = || {
        [
            ("", "", 1, 100),
            ("", "", 999, 4),
            ("EXAMPLE", "https", 2, 2),
            ("_", "", 1, 10),
            ("%", "", 1, 10),
            ("", "udp", 2, 1),
        ]
        .map(|(query, protocol, page, limit)| {
            let filters = Filters {
                query: query.into(),
                protocol: protocol.into(),
                page,
                limit,
            };
            serde_json::to_value(store.page(filters, now).unwrap()).unwrap()
        })
    };
    let legacy = pages();
    assert_eq!(legacy[0]["total"], 6);
    assert_eq!(legacy[0]["items"][0]["id"], "c");
    assert_eq!(legacy[0]["items"][1]["id"], "A");
    assert_eq!(legacy[1]["page"], 2);
    publish_index(&db, 1);
    assert_eq!(pages(), legacy);
    db.execute("DELETE FROM publication_meta WHERE k='generation'", [])
        .unwrap();
    db.execute("DELETE FROM endpoint_view", []).unwrap();
    assert_eq!(pages(), legacy);
}

#[test]
fn generation_reloads_without_clock_change_and_family_ttl_is_live() {
    use crate::store::{Filters, snapshot_fresh};

    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    publish_index(&db, 41);
    let store = PublicStore::new(dir.path());
    let now: i64 = db
        .query_row(
            "SELECT updated_at FROM documents WHERE key='overview'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let first = store.page(Filters::default(), now + 60).unwrap();
    assert_eq!(first.items[0].families[0].state, "failure");
    let next = store.clone().page(Filters::default(), now + 61).unwrap();
    assert_eq!(next.items[0].families[0].state, "stale");
    assert!(snapshot_fresh(now, now + 600));
    assert!(!snapshot_fresh(now, now + 601));
    assert!(!snapshot_fresh(now + 1, now));
    db.execute_batch(
        "BEGIN;
         DELETE FROM endpoints;
         DELETE FROM endpoint_view;
         UPDATE publication_meta SET v=42 WHERE k='generation';
         COMMIT;",
    )
    .unwrap();
    let empty = store.page(Filters::default(), now + 61).unwrap();
    assert_eq!(empty.total, Some(0));
    assert!(empty.has_snapshot);
    assert!(empty.items.is_empty());
}

#[tokio::test]
async fn projected_ip_search_keeps_aliases_private_and_preserves_cache_headers() {
    let dir = TempDir::new().unwrap();
    fixture(dir.path());
    let db = Connection::open(dir.path().join("public.sqlite3")).unwrap();
    add_endpoint(
        &db,
        &Endpoint {
            id: "alias_ip".into(),
            protocol: "https".into(),
            url: "https://[2606:4700:4700::1111]/announce".into(),
            alias_of: Some("example_id".into()),
            service_id: "tracker.example.org".into(),
            ..Default::default()
        },
    );
    publish_index(&db, 1);
    db.execute(
        "UPDATE endpoint_view SET ipv4='93.184.216.34' WHERE id='example_id'",
        [],
    )
    .unwrap();
    let router = app(dir.path().to_path_buf());
    for q in ["93.184.216.34", "%5B2606:4700:4700:0:0:0:0:1111%5D"] {
        let uri = format!("/api/v1/trackers?q={q}&protocol=https");
        let (status, headers, body) = get(&router, &uri).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers[header::CACHE_CONTROL],
            "public, max-age=15, s-maxage=30"
        );
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["total"], 1);
        assert_eq!(value["items"][0]["id"], "example_id");
        assert!(!body.contains("alias_ip"));
        assert!(!body.contains("matched_ip"));
        assert!(!body.contains("passkey"));
        let uri = format!("/trackers/partial?lang=en&q={q}");
        let (_, headers, html) = get(&router, &uri).await;
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert!(html.contains("target-ip-match"));
    }
    db.execute_batch(
        "DROP TABLE endpoint_view;
         CREATE TABLE endpoint_view(id TEXT PRIMARY KEY);
         UPDATE publication_meta SET v=2 WHERE k='generation';",
    )
    .unwrap();
    let (status, headers, body) = get(&router, "/api/v1/trackers").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(body.contains("public_snapshot_unavailable"));
    assert_eq!(get(&router, "/trackers.json").await.0, StatusCode::OK);
}
