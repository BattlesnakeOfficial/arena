//! Runs the real cja sync against a local fake `PostHog` and checks what the
//! "Arena media and exporter" dashboard becomes there (DEV-3490). The fake is
//! adapted from cja's `tests/posthog_sync.rs` at the revision Arena pins.
use arena::observability_declarations::{LEGACY_GIF_RESULT, LEGACY_RESPONSE, declarations};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{OriginalUri, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use cja::observability::posthog::{self, SyncConfig, SyncReport};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::Duration,
};

const DASHBOARD: &str = "cja:arena:dashboard:arena-media-exporter";
const INSIGHT: &str = "cja:arena:insight:";
const PAGE: usize = 20;

#[derive(Default)]
struct Store {
    rows: BTreeMap<(String, String), Value>,
    log: Vec<(Method, String, Value)>,
    next: u32,
}
type Shared = Arc<Mutex<Store>>;
struct Mock {
    state: Shared,
    host: String,
}
impl Mock {
    async fn start() -> Self {
        let state = Shared::default();
        let router = Router::new().fallback(handle).with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { state, host }
    }
    async fn sync(&self) -> SyncReport {
        let config = SyncConfig::from_parts(
            Some(self.host.clone()),
            Some("dummy".into()),
            Some("1".into()),
            "arena",
        )
        .unwrap()
        .unwrap();
        let declarations = declarations().unwrap();
        let client = posthog::SyncClient::new().unwrap();
        tokio::time::timeout(
            Duration::from_secs(60),
            posthog::sync(&config, &declarations, &client),
        )
        .await
        .unwrap()
        .unwrap()
    }
    /// Drain the request log, keeping only the writes.
    fn writes(&self) -> Vec<(Method, String, Value)> {
        std::mem::take(&mut self.state.lock().unwrap().log)
            .into_iter()
            .filter(|(method, _, _)| method != Method::GET)
            .collect()
    }
}

fn create(store: &mut Store, kind: &str, mut body: Value) -> Value {
    store.next += 1;
    let number = store.next;
    let key = if kind == "alerts" {
        uuid::Uuid::from_u128(number.into()).to_string()
    } else {
        number.to_string()
    };
    body["id"] = if kind == "alerts" {
        json!(key)
    } else {
        json!(number)
    };
    if kind == "dashboards" {
        body["tiles"] = json!([]);
    }
    store.rows.insert((kind.into(), key), body.clone());
    body
}

fn list_page(results: &[Value], uri: &Uri, headers: &HeaderMap, kind: &str) -> Value {
    let offset = uri
        .query()
        .unwrap_or_default()
        .split('&')
        .find_map(|pair| pair.strip_prefix("offset="))
        .map_or(0, |n| n.parse().unwrap());
    let next = (offset + PAGE < results.len()).then(|| {
        format!(
            "http://{}/api/projects/1/{kind}/?limit={PAGE}&offset={}",
            headers["host"].to_str().unwrap(),
            offset + PAGE
        )
    });
    let page: Vec<_> = results.iter().skip(offset).take(PAGE).collect();
    json!({"count": results.len(), "results": page, "next": next})
}

async fn handle(
    State(shared): State<Shared>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    assert_eq!(headers["authorization"], "Bearer dummy");
    let path = uri.path().strip_prefix("/api/projects/1/").unwrap();
    let parts = path.trim_end_matches('/').split('/').collect::<Vec<_>>();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let mut store = shared.lock().unwrap();
    store.log.push((method.clone(), path.into(), body.clone()));
    let result = match (method, parts.as_slice()) {
        (Method::GET, [kind]) => {
            let rows = store
                .rows
                .iter()
                .filter(|((k, _), _)| k == kind)
                .map(|(_, row)| row.clone())
                .collect::<Vec<_>>();
            list_page(&rows, &uri, &headers, kind)
        }
        (Method::POST, [kind]) => create(&mut store, kind, body),
        (Method::GET, [kind, id]) => store.rows[&((*kind).into(), (*id).into())].clone(),
        (Method::PATCH, [kind, id]) => {
            let row = store.rows.get_mut(&((*kind).into(), (*id).into())).unwrap();
            row.as_object_mut()
                .unwrap()
                .extend(body.as_object().unwrap().clone());
            row.clone()
        }
        (Method::POST, ["dashboards", id, action]) => {
            store.next += 1;
            let tile = store.next;
            let row = store
                .rows
                .get_mut(&("dashboards".into(), (*id).into()))
                .unwrap();
            let tiles = row["tiles"].as_array_mut().unwrap();
            match *action {
                "add_insight" => {
                    tiles.push(json!({"id": tile, "insight": {"id": body["insight_id"]}}));
                }
                "delete_tile" => tiles.retain(|t| t["id"] != body["tile_id"]),
                _ => panic!("unknown action {action}"),
            }
            json!({})
        }
        _ => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
    };
    Json(result).into_response()
}

fn posted<'a>(writes: &'a [(Method, String, Value)], kind: &str, tag: &str) -> &'a Value {
    let found = writes
        .iter()
        .filter(|(method, path, body)| {
            method == Method::POST && path == kind && body["tags"] == json!([tag])
        })
        .map(|(_, _, body)| body)
        .collect::<Vec<_>>();
    assert_eq!(found.len(), 1, "{tag}");
    found[0]
}

#[tokio::test]
async fn media_dashboard_reaches_posthog_whole_and_settles() {
    let mock = Mock::start().await;
    let report = mock.sync().await;

    // Only the two telemetry alerts were Eyes-only before this dashboard.
    let skipped = report
        .skipped
        .iter()
        .map(|line| line.split(": ").next().unwrap())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        skipped,
        BTreeSet::from([
            "cja:arena:alert:game-queue-delay",
            "cja:arena:alert:turn-storage-latency",
        ]),
        "{:?}",
        report.skipped
    );

    let writes = mock.writes();
    let dashboard = posted(&writes, "dashboards/", DASHBOARD);
    assert_eq!(dashboard["name"], "Arena media and exporter");

    const RESPONSE: &str = LEGACY_RESPONSE;
    // (id, chart, message, attribute filters, grouping attribute)
    type Tile = (
        &'static str,
        &'static str,
        &'static str,
        &'static [(&'static str, &'static str)],
        Option<&'static str>,
    );
    const MEDIA: &[(&str, &str)] = &[("legacy_host", "media")];
    const EXPORTER: &[(&str, &str)] = &[("legacy_host", "exporter")];
    const GIF: &[(&str, &str)] = &[("legacy_host", "exporter"), ("legacy_kind", "gif")];
    const LINE: &str = "ActionsLineGraph";
    const TABLE: &str = "ActionsTable";
    let tiles: [Tile; 8] = [
        ("legacy.media.series", LINE, RESPONSE, MEDIA, None),
        ("legacy.exporter.series", LINE, RESPONSE, EXPORTER, None),
        (
            "legacy.media.kinds",
            TABLE,
            RESPONSE,
            MEDIA,
            Some("legacy_kind"),
        ),
        (
            "legacy.exporter.kinds",
            TABLE,
            RESPONSE,
            EXPORTER,
            Some("legacy_kind"),
        ),
        (
            "legacy.gif.status",
            TABLE,
            RESPONSE,
            GIF,
            Some("legacy_status"),
        ),
        (
            "legacy.gif.crawlers",
            TABLE,
            RESPONSE,
            GIF,
            Some("legacy_crawler"),
        ),
        ("legacy.gif.latency", LINE, RESPONSE, GIF, None),
        (
            "legacy.gif.results",
            TABLE,
            LEGACY_GIF_RESULT,
            GIF,
            Some("legacy_result"),
        ),
    ];
    let mut bodies = BTreeSet::new();
    let mut wanted = BTreeSet::new();
    for (id, chart, message, filters, group) in tiles {
        let tag = format!("{INSIGHT}{id}");
        assert!(report.created.contains(&tag), "{id}");
        let query = &posted(&writes, "insights/", &tag)["query"];
        assert_eq!(query["kind"], "DataVisualizationNode", "{id}");
        assert_eq!(query["display"], chart, "{id}");
        assert_eq!(query["source"]["kind"], "HogQLQuery", "{id}");
        let sql = query["source"]["query"].as_str().unwrap();
        assert!(sql.contains("FROM logs"), "{sql}");
        assert!(
            sql.contains("timestamp >= now() - INTERVAL 86400 SECOND"),
            "{sql}"
        );
        assert!(sql.contains(&format!("body = '{message}'")), "{sql}");
        for (key, value) in filters {
            assert!(
                sql.contains(&format!("attributes['{key}'] = '{value}'")),
                "{sql}"
            );
        }
        if filters.len() == 1 {
            assert!(!sql.contains("attributes['legacy_kind'] ="), "{sql}");
        }
        match group {
            Some(key) => {
                assert!(
                    sql.contains(&format!("attributes['{key}'] AS _dim_0")),
                    "{sql}"
                );
                assert!(!sql.contains("toStartOfInterval"), "{sql}");
            }
            None => {
                assert!(
                    sql.contains("toStartOfInterval(timestamp, INTERVAL 300 SECOND)"),
                    "{sql}"
                );
                assert!(!sql.contains("_dim_0"), "{sql}");
            }
        }
        assert!(!sql.contains("_dim_1"), "{sql}");
        let p95 = id == "legacy.gif.latency";
        assert_eq!(sql.contains("quantile(0.95)(_metric_value)"), p95, "{sql}");
        assert_eq!(
            sql.contains("toFloatOrNull(attributes['legacy_elapsed_ms'])"),
            p95,
            "{sql}"
        );
        assert_eq!(sql.contains("SELECT count() AS value"), !p95, "{sql}");
        assert!(bodies.insert(sql.to_owned()), "duplicate query for {id}");
        wanted.insert(tag);
    }

    // The dashboard holds exactly these eight insights.
    {
        let store = mock.state.lock().unwrap();
        let attached = store
            .rows
            .values()
            .find(|row| row["tags"] == json!([DASHBOARD]))
            .unwrap()["tiles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tile| {
                let key = ("insights".to_owned(), tile["insight"]["id"].to_string());
                store.rows[&key]["tags"][0].as_str().unwrap().to_owned()
            })
            .collect::<Vec<_>>();
        assert_eq!(attached.len(), 8, "{attached:?}");
        assert_eq!(attached.into_iter().collect::<BTreeSet<_>>(), wanted);
    }

    // The same declarations settle: a second sync writes nothing.
    let report = mock.sync().await;
    assert_eq!(mock.writes(), []);
    assert!(
        report.created.is_empty() && report.updated.is_empty() && report.deleted.is_empty(),
        "{report}"
    );
}
