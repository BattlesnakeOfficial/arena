//! Route-coverage guard: every authenticated `/api` route must be listed in
//! [`routes`] with its required permission, and a zero-permission token must
//! get a 403 naming the missing permission on each. A fourth test cross-checks
//! the table against the `api_routes` builder in `routes.rs` (between the
//! `API-ROUTES-START`/`API-ROUTES-END` markers), so a new route fails CI until
//! it is added here. A test that never sends a Bearer token is a false green
//! (401 ≠ 403) — the assertions below are body-exact.

use sqlx::PgPool;
use uuid::Uuid;

use crate::models::api_token::{NewApiToken, Permission, SnakeAccess, create_api_token};
use crate::models::battlesnake::{Battlesnake, CreateBattlesnake, Visibility, create_battlesnake};
use crate::routes::test_support::{api_app, create_user, send_api};
use crate::state::AppState;

struct Setup {
    regular_user: Uuid,
    admin_user: Uuid,
    /// A real snake owned by the regular user.
    snake: Uuid,
    /// A throwaway snake (DELETE /snakes/{id} consumes it).
    throwaway_snake: Uuid,
    /// A throwaway zero-permission token id (DELETE /tokens/{id} consumes
    /// it). Zero permissions so every revoking token's scope covers it.
    throwaway_token_id: Uuid,
}

async fn setup(db: &PgPool) -> Setup {
    let regular_user = create_user(db, 9930001, false).await;
    let admin_user = create_user(db, 9930002, true).await;

    let make = |name: String| CreateBattlesnake {
        name,
        url: "https://coverage.example".to_string(),
        visibility: Visibility::Public,
        engine_region: Default::default(),
    };
    let Battlesnake {
        battlesnake_id: snake,
        ..
    } = create_battlesnake(db, regular_user, make("coverage-snake".into()))
        .await
        .unwrap();
    let Battlesnake {
        battlesnake_id: throwaway_snake,
        ..
    } = create_battlesnake(db, regular_user, make("coverage-throwaway".into()))
        .await
        .unwrap();

    let NewApiToken { token, .. } = create_api_token(
        db,
        regular_user,
        "coverage-throwaway",
        &[],
        SnakeAccess::All,
        &[],
    )
    .await
    .unwrap();

    Setup {
        regular_user,
        admin_user,
        snake,
        throwaway_snake,
        throwaway_token_id: token.id,
    }
}

struct CoveredRoute {
    /// "GET" | "POST" | "PUT" | "DELETE"
    method: &'static str,
    /// BYTE-EXACT route literal from routes.rs (no /api prefix).
    route: &'static str,
    /// VALID body wherever the method takes Json — extractors run before
    /// handlers, so an invalid body dies with 422, not 403.
    body: fn(&Setup) -> Option<serde_json::Value>,
    /// Required permission; `None` = public route.
    permission: Option<Permission>,
    /// Mint the token for the admin user (admin routes).
    admin_user: bool,
    /// Only the Battlesnake app's own tokens get in. Such a route needs no
    /// permission, isn't public, and stays out of /docs/api.
    native_app: bool,
}

fn covered(
    method: &'static str,
    route: &'static str,
    body: fn(&Setup) -> Option<serde_json::Value>,
    permission: Option<Permission>,
    admin_user: bool,
) -> CoveredRoute {
    CoveredRoute {
        method,
        route,
        body,
        permission,
        admin_user,
        native_app: false,
    }
}

fn native(
    method: &'static str,
    route: &'static str,
    body: fn(&Setup) -> Option<serde_json::Value>,
) -> CoveredRoute {
    CoveredRoute {
        method,
        route,
        body,
        permission: None,
        admin_user: false,
        native_app: true,
    }
}

fn no_body(_: &Setup) -> Option<serde_json::Value> {
    None
}

/// Every route on the `api_routes` builder in `server/src/routes.rs`.
/// `route` must match the router literal byte for byte; the parser test
/// below enforces it.
fn routes() -> Vec<CoveredRoute> {
    vec![
        covered(
            "POST",
            "/tokens",
            |_s| {
                Some(serde_json::json!({
                    "name": "coverage",
                    // A subset of this row's own permission, so the
                    // exactly-listed test may really create it.
                    "permissions": ["tokens.manage"],
                    "snake_access": "all",
                }))
            },
            Some(Permission::TokensManage),
            false,
        ),
        covered(
            "GET",
            "/tokens",
            no_body,
            Some(Permission::TokensManage),
            false,
        ),
        covered(
            "DELETE",
            "/tokens/{id}",
            no_body,
            Some(Permission::TokensManage),
            false,
        ),
        covered("GET", "/me", no_body, Some(Permission::ProfileRead), false),
        covered(
            "GET",
            "/snakes/standings",
            no_body,
            Some(Permission::SnakesRead),
            false,
        ),
        covered(
            "GET",
            "/snakes",
            no_body,
            Some(Permission::SnakesRead),
            false,
        ),
        covered(
            "POST",
            "/snakes",
            |_s| {
                Some(serde_json::json!({
                    "name": "coverage-created",
                    "url": "https://coverage.example",
                    "is_public": true,
                }))
            },
            Some(Permission::SnakesCreate),
            false,
        ),
        covered(
            "GET",
            "/snakes/{id}",
            no_body,
            Some(Permission::SnakesRead),
            false,
        ),
        covered(
            "PUT",
            "/snakes/{id}",
            // is_public-only: no moderation call, no name-uniqueness hazard.
            |_s| Some(serde_json::json!({"is_public": true})),
            Some(Permission::SnakeEdit),
            false,
        ),
        covered(
            "DELETE",
            "/snakes/{id}",
            no_body,
            Some(Permission::SnakeDelete),
            false,
        ),
        // The generic concrete_path arm substitutes a random UUID for {id};
        // the handler's snake fetch 404s after the permission check passes,
        // satisfying both coverage assertions (see mark_hosting's doc).
        covered(
            "PUT",
            "/snakes/{id}/hosting",
            no_body,
            Some(Permission::SnakeUrlWrite),
            false,
        ),
        covered(
            "POST",
            "/games",
            |s| {
                Some(serde_json::json!({
                    "snakes": [s.snake.to_string()],
                }))
            },
            Some(Permission::GamesCreate),
            false,
        ),
        covered("GET", "/games", no_body, Some(Permission::GamesRead), false),
        covered(
            "GET",
            "/games/{id}/details",
            no_body,
            Some(Permission::GamesRead),
            false,
        ),
        covered(
            "POST",
            "/games/status",
            |_s| Some(serde_json::json!({"game_ids": []})),
            Some(Permission::GamesRead),
            false,
        ),
        covered(
            "POST",
            "/challenges/{slug}/start",
            |s| {
                Some(serde_json::json!({
                    "snake": s.snake.to_string(),
                    "tier": "base",
                }))
            },
            Some(Permission::GamesCreate),
            false,
        ),
        covered(
            "GET",
            "/admin/stats",
            no_body,
            Some(Permission::Admin),
            true,
        ),
        covered(
            "POST",
            "/admin/game-clips",
            |_s| {
                // A random game_id 404s in-handler — the Json extractor
                // must see a VALID body or it dies 422 before the auth
                // assertions run.
                Some(serde_json::json!({
                    "game_id": Uuid::new_v4().to_string()
                }))
            },
            Some(Permission::Admin),
            true,
        ),
        covered(
            "GET",
            "/admin/game-clips/{id}",
            no_body,
            Some(Permission::Admin),
            true,
        ),
        covered(
            "GET",
            "/admin/game-clips/{id}/file",
            no_body,
            Some(Permission::Admin),
            true,
        ),
        covered(
            "GET",
            "/admin/discord-links",
            no_body,
            Some(Permission::Admin),
            true,
        ),
        covered("GET", "/stats", no_body, Some(Permission::Admin), true),
        covered(
            "POST",
            "/leaderboards/{id}/entries",
            |s| {
                Some(serde_json::json!({
                    "battlesnake_id": s.snake.to_string(),
                }))
            },
            Some(Permission::SnakeCompete),
            false,
        ),
        covered(
            "DELETE",
            "/leaderboards/{id}/entries/{battlesnake_id}",
            no_body,
            Some(Permission::SnakeCompete),
            false,
        ),
        // Public routes — no auth extractor at all.
        covered("GET", "/games/{id}", no_body, None, false),
        covered("GET", "/games/{id}/events", no_body, None, false),
        covered("GET", "/games/{id}/frames", no_body, None, false),
        covered("GET", "/games/{id}/move-request", no_body, None, false),
        covered("GET", "/leaderboards", no_body, None, false),
        covered("GET", "/leaderboards/{id}/rankings", no_body, None, false),
        covered("GET", "/leaderboards/{id}/games", no_body, None, false),
        covered("GET", "/customizations/art", no_body, None, false),
        covered("GET", "/highlights", no_body, None, false),
        covered(
            "GET",
            "/leaderboards/{id}/entries/{battlesnake_id}/games",
            no_body,
            None,
            false,
        ),
        covered(
            "GET",
            "/leaderboards/{id}/entries/{battlesnake_id}/ratings",
            no_body,
            None,
            false,
        ),
        // The Battlesnake app's own endpoints.
        native("POST", "/phones", |_s| {
            Some(serde_json::json!({
                "token": "ab".repeat(32),
                "environment": "production",
            }))
        }),
        native("DELETE", "/phones/{id}", no_body),
        native("GET", "/notifications/settings", no_body),
        native("PUT", "/notifications/settings", |_s| {
            Some(serde_json::json!({
                "kind": "achievement_earned",
                "channel": "phone",
                "enabled": true,
            }))
        }),
        native("POST", "/notifications/{id}/read", no_body),
    ]
}

/// Build the concrete request URI for a row. Param segments get setup-owned
/// IDs where the handler's own semantics need them, a random UUID elsewhere
/// (the permission check precedes existence checks by design).
fn concrete_path(row: &CoveredRoute, s: &Setup) -> String {
    let random = Uuid::new_v4().to_string();
    let substituted = row
        .route
        .replace("{battlesnake_id}", &s.snake.to_string())
        .replace("{id}", &random);
    match (row.method, row.route) {
        // DELETE the throwaway token, not a random one.
        ("DELETE", "/tokens/{id}") => format!("/api/tokens/{}", s.throwaway_token_id),
        // Real owned snake for GET/PUT.
        ("GET", "/snakes/{id}") | ("PUT", "/snakes/{id}") => format!("/api/snakes/{}", s.snake),
        // DELETE the throwaway snake.
        ("DELETE", "/snakes/{id}") => format!("/api/snakes/{}", s.throwaway_snake),
        // A missing challenge slug: auth-first ordering means the
        // zero-permission test sees 403 and the exactly-listed test gets
        // the handler's 404 (exactly_listed only asserts not-401/403).
        ("POST", "/challenges/{slug}/start") => "/api/challenges/missing-slug/start".to_string(),
        _ => format!("/api{substituted}"),
    }
}

async fn mint(db: &PgPool, user_id: Uuid, permissions: &[Permission]) -> String {
    create_api_token(db, user_id, "coverage", permissions, SnakeAccess::All, &[])
        .await
        .unwrap()
        .secret
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn zero_permission_token_gets_403_on_every_authenticated_route(db: PgPool) {
    let state = AppState::test_from_pool(db.clone());
    let app = api_app(&state);
    let s = setup(&db).await;

    for row in routes().iter().filter(|r| r.permission.is_some()) {
        let user = if row.admin_user {
            s.admin_user
        } else {
            s.regular_user
        };
        // `all` access so the permission branch (not the access branch)
        // produces the body; the two-step AdminApiUser produces it for admin
        // rows too ("Admin access required" only fires for non-admin users).
        let token = mint(&db, user, &[]).await;
        let (status, body) = send_api(
            &app,
            row.method,
            &concrete_path(row, &s),
            Some(&token),
            (row.body)(&s),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::FORBIDDEN,
            "{} {}: body: {body}",
            row.method,
            row.route
        );
        assert!(
            body.contains("missing permission"),
            "{} {}: expected a permission 403, got body: {body}",
            row.method,
            row.route
        );
    }
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn exactly_listed_permission_passes_auth(db: PgPool) {
    let state = AppState::test_from_pool(db.clone());
    let app = api_app(&state);
    let s = setup(&db).await;

    for row in routes().iter().filter(|r| r.permission.is_some()) {
        let user = if row.admin_user {
            s.admin_user
        } else {
            s.regular_user
        };
        let permission = row.permission.unwrap();
        let token = mint(&db, user, &[permission]).await;
        let (status, body) = send_api(
            &app,
            row.method,
            &concrete_path(row, &s),
            Some(&token),
            (row.body)(&s),
        )
        .await;
        assert!(
            status != axum::http::StatusCode::UNAUTHORIZED
                && status != axum::http::StatusCode::FORBIDDEN,
            "{} {}: expected to pass auth, got {status} — body: {body}",
            row.method,
            row.route
        );
    }
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn public_api_routes_need_no_auth(db: PgPool) {
    let state = AppState::test_from_pool(db.clone());
    let app = api_app(&state);
    let s = setup(&db).await;

    for row in routes()
        .iter()
        .filter(|r| r.permission.is_none() && !r.native_app)
    {
        // No Authorization header at all.
        let (status, body) = send_api(
            &app,
            row.method,
            &concrete_path(row, &s),
            None,
            (row.body)(&s),
        )
        .await;
        assert!(
            status != axum::http::StatusCode::UNAUTHORIZED
                && status != axum::http::StatusCode::FORBIDDEN,
            "{} {}: public route must not require auth, got {status} — body: {body}",
            row.method,
            row.route
        );
    }
}

/// The app's endpoints let in the configured app's tokens and nothing else:
/// not a personal token with every permission, not a website's client, not
/// another native app, and nobody while no app is configured.
#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn native_app_routes_accept_only_the_app(db: PgPool) {
    use crate::models::oauth::{self, CreateOauthClientInput, OauthClientKind};
    use crate::models::phone::test_support::{configure_app, public_client, sign_in};
    use crate::routes::test_support::{
        create_user_session, send_api_with_cookie, signed_session_cookie,
    };
    use axum::http::StatusCode;

    const FORBIDDEN_BODY: &str = "Only the Battlesnake app can use this endpoint";
    let unconfigured = AppState::test_from_pool(db.clone());
    let mut state = unconfigured.clone();
    let client = configure_app(&mut state).await;
    let app = api_app(&state);
    let unconfigured = api_app(&unconfigured);
    let s = setup(&db).await;
    let session = create_user_session(&db, 9_930_003, false).await;
    let cookie = signed_session_cookie(&state, session);

    let native_token = sign_in(&db, &client, s.regular_user).await.secret;
    let another_app = public_client(&db, "Another app").await;
    let another_token = sign_in(&db, &another_app, s.regular_user).await.secret;
    let personal_token = mint(&db, s.admin_user, &Permission::ALL).await;
    let website = oauth::create_client(
        &db,
        CreateOauthClientInput {
            name: "A website".into(),
            logo_url: None,
            homepage_url: None,
            onboarding_url: None,
            description: None,
            kind: OauthClientKind::Standard,
            redirect_uris: vec!["https://website.example/callback".into()],
            hosting_domains: Vec::new(),
        },
    )
    .await
    .unwrap()
    .client;
    let website_grant: Uuid = sqlx::query_scalar(
        "INSERT INTO oauth_grants (user_id, oauth_client_id) VALUES ($1, $2) RETURNING id",
    )
    .bind(s.regular_user)
    .bind(website.id)
    .fetch_one(&db)
    .await
    .unwrap();
    let mut connection = db.acquire().await.unwrap();
    let website_token = crate::models::api_token::create_api_token_on(
        &mut connection,
        s.regular_user,
        "website",
        &[Permission::ProfileRead],
        SnakeAccess::All,
        &[],
        Some(website_grant),
    )
    .await
    .unwrap()
    .secret;
    drop(connection);

    let rows: Vec<CoveredRoute> = routes().into_iter().filter(|r| r.native_app).collect();
    assert_eq!(rows.len(), 5);
    for row in &rows {
        let path = concrete_path(row, &s);
        let (status, body) =
            send_api_with_cookie(&app, row.method, &path, &cookie, (row.body)(&s)).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "session: {} {path}: {body}",
            row.method
        );
        assert_eq!(body, FORBIDDEN_BODY, "session: {} {path}", row.method);
        for (who, app, token, expected) in [
            ("nobody", &app, None, StatusCode::UNAUTHORIZED),
            ("garbage", &app, Some("garbage"), StatusCode::UNAUTHORIZED),
            (
                "personal",
                &app,
                Some(personal_token.as_str()),
                StatusCode::FORBIDDEN,
            ),
            (
                "website",
                &app,
                Some(website_token.as_str()),
                StatusCode::FORBIDDEN,
            ),
            (
                "another app",
                &app,
                Some(another_token.as_str()),
                StatusCode::FORBIDDEN,
            ),
            (
                "no app configured",
                &unconfigured,
                Some(native_token.as_str()),
                StatusCode::FORBIDDEN,
            ),
        ] {
            let (status, body) = send_api(app, row.method, &path, token, (row.body)(&s)).await;
            assert_eq!(
                status, expected,
                "{who}: {} {}: {body}",
                row.method, row.route
            );
            if expected == StatusCode::FORBIDDEN {
                assert_eq!(body, FORBIDDEN_BODY, "{who}: {} {path}", row.method);
            }
        }
        let body = (row.body)(&s);
        let (status, body) = send_api(&app, row.method, &path, Some(&native_token), body).await;
        assert!(
            status != StatusCode::UNAUTHORIZED && status != StatusCode::FORBIDDEN,
            "{} {}: {status} {body}",
            row.method,
            row.route
        );
    }
}

/// They are private to the app, so the public reference doesn't name them.
#[test]
fn api_docs_page_leaves_out_the_native_app_routes() {
    let html = crate::routes::api_docs::api_docs_content().into_string();
    assert!(!html.contains("/api/phones"));
    assert!(!html.contains("/api/notifications"));
}

/// Every `(method, route)` pair on the `api_routes` builder in
/// server/src/routes.rs, parsed from source between the API-ROUTES
/// markers. Route literals are byte-exact (no /api prefix). Shared by
/// `table_covers_every_route_in_the_router` and the /docs/api drift
/// helpers below.
fn router_api_routes() -> Vec<(&'static str, &'static str)> {
    let source = include_str!("../../routes.rs");
    let start = source
        .find("// API-ROUTES-START\n")
        .expect("API-ROUTES-START marker")
        + "// API-ROUTES-START\n".len();
    let end = source
        .find("// API-ROUTES-END")
        .expect("API-ROUTES-END marker");
    let api_section = &source[start..end];

    let mut router_routes: Vec<(&str, &str)> = Vec::new();
    for chunk in api_section.split(".route(").skip(1) {
        // The first quoted string after `.route(` is the route literal.
        let route = chunk.split('"').nth(1).expect("route literal");
        // Collect EVERY method call in this chunk (before the next `.route(`)
        // so a chained method router like `get(a).post(b)` registers both —
        // each needs its own table row. The boundary check rejects
        // `widget_get(` matching `get(`. Arena is on axum 0.8 — params are
        // `{param}`.
        const METHODS: [(&str, &str); 5] = [
            ("get(", "GET"),
            ("post(", "POST"),
            ("put(", "PUT"),
            ("delete(", "DELETE"),
            ("patch(", "PATCH"),
        ];
        let chunk_methods: Vec<&str> = METHODS
            .iter()
            .filter(|(needle, _)| {
                chunk.match_indices(needle).any(|(pos, _)| {
                    pos == 0
                        || !chunk[..pos]
                            .chars()
                            .next_back()
                            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
                })
            })
            .map(|(_, method)| *method)
            .collect();
        assert!(
            !chunk_methods.is_empty(),
            "no method call found in .route({route}..."
        );
        for method in chunk_methods {
            router_routes.push((method, route));
        }
    }
    router_routes
}

/// The table must cover exactly the `(method, route)` pairs of the
/// `api_routes` builder in `routes.rs` — new routes fail here until added.
#[test]
fn table_covers_every_route_in_the_router() {
    let mut router_routes = router_api_routes();

    let mut table_routes: Vec<(&str, &str)> =
        routes().iter().map(|row| (row.method, row.route)).collect();

    router_routes.sort_unstable();
    table_routes.sort_unstable();

    assert_eq!(
        router_routes, table_routes,
        "route table out of sync with routes.rs — add the new route to ROUTES in route_coverage_tests.rs"
    );
}

fn is_native(method: &str, route: &str) -> bool {
    routes()
        .iter()
        .any(|row| row.native_app && row.method == method && row.route == route)
}

/// The endpoint-heading element needle the /docs/api drift tests use.
/// The full element (attributes + closing tag) anchors the needle, so a
/// route can never be satisfied by a longer sibling (`GET /api/games` vs
/// `GET /api/games/{id}`) or by a prose mention (prose `code` elements
/// never carry class="ep-route" — see api_docs::endpoint).
fn heading_needle(method: &str, route: &str) -> String {
    format!(r#"<code class="ep-route">{method} /api{route}</code>"#)
}

/// DEV-3071: non-admin router routes that /docs/api does NOT document
/// as exactly one endpoint heading (count == 1 — a missing OR
/// duplicated endpoint block fails). Empty = fully documented. Never
/// panics. (`/stats` is not under /admin, so it stays in scope.)
fn undocumented_routes(html: &str) -> Vec<String> {
    let mut missing = Vec::new();
    for (method, route) in router_api_routes() {
        if route.starts_with("/admin") {
            continue; // admin routes are not on the public page
        }
        if is_native(method, route) {
            continue; // nor are the app's own
        }
        if html.matches(&heading_needle(method, route)).count() != 1 {
            missing.push(format!("{method} /api{route}"));
        }
    }
    missing
}

/// DEV-3071: non-admin coverage-table rows whose /docs/api permission
/// pill disagrees with the table — the table is what CI proves about
/// the router. The expected pill is matched as the EXACT element inside
/// the endpoint's own h3: the slice runs from the route's heading
/// needle to the first `</h3>` after it, so neither prose nor a
/// sibling endpoint's pill can satisfy it. A missing heading counts as
/// a mismatch; a missing `</h3>` slices to end-of-HTML. Never panics.
/// When a route is missing entirely, undocumented_routes (test 1) is
/// the primary signal.
fn pill_mismatches(html: &str) -> Vec<String> {
    let mut mismatches = Vec::new();
    for row in routes() {
        if row.route.starts_with("/admin") || row.native_app {
            continue;
        }
        let heading = heading_needle(row.method, row.route);
        let Some(start) = html.find(&heading) else {
            mismatches.push(format!("{} /api{}", row.method, row.route));
            continue;
        };
        // The heading needle sits inside the endpoint's <h3>; the pill
        // span renders between it and the closing </h3>.
        let h3_end = html[start..]
            .find("</h3>")
            .map_or(html.len(), |offset| start + offset);
        let heading_block = &html[start..h3_end];
        let expected = match (row.method, row.route) {
            // The one field-dependent endpoint: the coverage row says
            // SnakeEdit; the page documents the per-field rule (both
            // permissions in one pill).
            ("PUT", "/snakes/{id}") => {
                r#"<span class="ep-perm">snake.url.write / snake.edit</span>"#.to_string()
            }
            _ => match row.permission {
                Some(permission) => {
                    format!(r#"<span class="ep-perm">{}</span>"#, permission.as_str())
                }
                None => r#"<span class="ep-perm pub">no token</span>"#.to_string(),
            },
        };
        if !heading_block.contains(&expected) {
            mismatches.push(format!("{} /api{}", row.method, row.route));
        }
    }
    mismatches
}

/// DEV-3071: every non-admin route on the api_routes builder must
/// appear on the public API reference page (/docs/api) as an endpoint
/// heading. This is the primary signal when a route is missing.
#[test]
fn api_docs_page_covers_every_non_admin_route() {
    let html = crate::routes::api_docs::api_docs_content().into_string();
    let missing = undocumented_routes(&html);
    assert!(
        missing.is_empty(),
        "/docs/api must document every non-admin route as exactly one \
         endpoint heading — missing or duplicated: {missing:?} — add or \
         update the endpoint blocks in api_docs.rs"
    );
}

/// DEV-3071: each endpoint's permission pill must match this file's
/// coverage table, so the page's permission copy can't drift from it.
#[test]
fn api_docs_page_pills_match_the_coverage_table() {
    let html = crate::routes::api_docs::api_docs_content().into_string();
    let mismatches = pill_mismatches(&html);
    assert!(
        mismatches.is_empty(),
        "endpoint permission pills must match the coverage table: {mismatches:?}"
    );
}

/// DEV-3071 bite-proof: deleting the `GET /api/games` heading from the
/// rendered page must report exactly that route — the prefix sibling
/// `GET /api/games/{id}` must NOT cover it. A non-empty result also
/// proves the parser and helper actually check, so the guard cannot
/// pass vacuously. (This endpoint is the one the community ask was
/// about.)
#[test]
fn api_docs_missing_route_is_reported_not_covered_by_sibling() {
    let html = crate::routes::api_docs::api_docs_content().into_string();
    let mutated = html.replacen(r#"<code class="ep-route">GET /api/games</code>"#, "", 1);
    assert_ne!(mutated, html, "the mutation must actually apply");
    assert_eq!(
        undocumented_routes(&mutated),
        vec!["GET /api/games".to_string()],
        "removing the GET /api/games heading must report exactly GET /api/games"
    );
}

/// DEV-3071 bite-proof: swapping the /stats admin pill for games.read
/// must report exactly GET /api/stats — only /stats carries the admin
/// pill, so exactly one row can fail, and prose mentions of `admin`
/// (the auth section's permissions table uses plain code elements)
/// cannot satisfy the exact-element check.
#[test]
fn api_docs_wrong_permission_pill_is_reported() {
    let html = crate::routes::api_docs::api_docs_content().into_string();
    let mutated = html.replacen(
        r#"<span class="ep-perm">admin</span>"#,
        r#"<span class="ep-perm">games.read</span>"#,
        1,
    );
    assert_ne!(mutated, html, "the mutation must actually apply");
    assert_eq!(
        pill_mismatches(&mutated),
        vec!["GET /api/stats".to_string()],
        "the wrong pill must report exactly GET /api/stats"
    );
}
