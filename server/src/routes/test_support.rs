//! Helpers for driving the real router as a signed-in user in route tests.

use uuid::Uuid;

use crate::state::AppState;

/// Insert a GitHub-linked user (arena `username` plus its
/// `github_identities` row); returns the user id.
pub async fn create_user(db: &sqlx::PgPool, github_id: i64, is_admin: bool) -> Uuid {
    let login = format!("test-user-{github_id}");
    let user_id: Uuid = sqlx::query_scalar(
        "INSERT INTO users (username, is_admin) VALUES ($1, $2) RETURNING user_id",
    )
    .bind(&login)
    .bind(is_admin)
    .fetch_one(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO github_identities (user_id, github_id, github_login) VALUES ($1, $2, $3)",
    )
    .bind(user_id)
    .bind(github_id)
    .bind(&login)
    .execute(db)
    .await
    .unwrap();
    user_id
}

/// Set the GitHub email on the user's linked identity, first linking a
/// `github_identities` row (login = the arena username, next free
/// `github_id`) when the user was seeded without one. GitHub-derived reads
/// (email resolution) come from the identity.
pub async fn set_github_email(db: &sqlx::PgPool, user_id: Uuid, email: Option<&str>) {
    sqlx::query!(
        "INSERT INTO github_identities (user_id, github_id, github_login)
         SELECT user_id, (SELECT COALESCE(MAX(github_id), 0) + 1 FROM github_identities), username
         FROM users WHERE user_id = $1
         ON CONFLICT (user_id) DO NOTHING",
        user_id,
    )
    .execute(db)
    .await
    .unwrap();
    sqlx::query!(
        "UPDATE github_identities SET github_email = $2 WHERE user_id = $1",
        user_id,
        email,
    )
    .execute(db)
    .await
    .unwrap();
}

/// The real app router — cja's full stack (TraceLayer + CookieManagerLayer)
/// applied to each host branch by `into_router()`, so tests exercise
/// exactly what production serves.
pub fn api_app(state: &AppState) -> axum::Router {
    crate::routes::routes(state.clone())
        .expect("asset router")
        .into_router()
}

/// Send a JSON (or empty) request to the API app. `bearer` sets the
/// Authorization header; `body` sends a JSON body with the content type.
pub async fn send_api(
    app: &axum::Router,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<serde_json::Value>,
) -> (axum::http::StatusCode, String) {
    send_api_request(app, method, path, bearer, None, body).await
}

/// Send a request with an explicit Host header through the full app
/// router (cja stack + host dispatch) via tower oneshot. `headers` are
/// extra request headers (Origin, preflight headers, ...). Returns the
/// raw response so tests can assert status, body, and response headers.
pub async fn send_with_host(
    app: &axum::Router,
    method: &str,
    path: &str,
    host: &str,
    headers: &[(&'static str, &str)],
) -> axum::response::Response {
    use tower::ServiceExt as _;

    let mut builder = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header(axum::http::header::HOST, host);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let request = builder.body(axum::body::Body::empty()).unwrap();
    app.clone().oneshot(request).await.unwrap()
}

/// Like [`send_api`] but authenticates with a signed session cookie instead
/// of a Bearer token.
pub async fn send_api_with_cookie(
    app: &axum::Router,
    method: &str,
    path: &str,
    cookie: &str,
    body: Option<serde_json::Value>,
) -> (axum::http::StatusCode, String) {
    send_api_request(app, method, path, None, Some(cookie), body).await
}

async fn send_api_request(
    app: &axum::Router,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    cookie: Option<&str>,
    body: Option<serde_json::Value>,
) -> (axum::http::StatusCode, String) {
    use tower::ServiceExt as _;

    let mut builder = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header(axum::http::header::ORIGIN, "https://example.com");
    if let Some(token) = bearer {
        builder = builder.header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(value) = cookie {
        builder = builder.header(
            axum::http::header::COOKIE,
            format!("{}={value}", crate::models::session::SESSION_COOKIE_NAME),
        );
    }
    if body.is_some() {
        builder = builder.header(axum::http::header::CONTENT_TYPE, "application/json");
    }
    let request = if let Some(body) = body {
        builder
            .body(axum::body::Body::from(body.to_string()))
            .unwrap()
    } else {
        builder.body(axum::body::Body::empty()).unwrap()
    };
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// The private (encrypted) session cookie value the auth extractors accept
/// for `session_id`.
pub fn signed_session_cookie(state: &AppState, session_id: Uuid) -> String {
    let cookies = tower_cookies::Cookies::default();
    cookies
        .private(&state.cookie_key.0)
        .add(tower_cookies::Cookie::new(
            crate::models::session::SESSION_COOKIE_NAME,
            session_id.to_string(),
        ));
    cookies
        .get(crate::models::session::SESSION_COOKIE_NAME)
        .unwrap()
        .value()
        .to_string()
}

/// Insert a user plus a session logged in as them; returns the session ID.
pub async fn create_user_session(db: &sqlx::PgPool, github_id: i64, is_admin: bool) -> Uuid {
    let user_id = create_user(db, github_id, is_admin).await;
    let session_id: Uuid =
        sqlx::query_scalar("INSERT INTO sessions (user_id) VALUES ($1) RETURNING session_id")
            .bind(user_id)
            .fetch_one(db)
            .await
            .unwrap();
    session_id
}

/// Insert a Battlesnake-native user (no identity row — passkey-only shape);
/// returns the user id. (DEV-2852)
pub async fn create_native_user(db: &sqlx::PgPool, username: &str) -> Uuid {
    sqlx::query_scalar!(
        "INSERT INTO users (username) VALUES ($1) RETURNING user_id",
        username,
    )
    .fetch_one(db)
    .await
    .unwrap()
}

/// Insert a native user plus a session logged in as them; returns the
/// session ID. (DEV-2852)
pub async fn create_native_user_session(db: &sqlx::PgPool, username: &str) -> Uuid {
    let user_id = create_native_user(db, username).await;
    sqlx::query_scalar!(
        "INSERT INTO sessions (user_id) VALUES ($1) RETURNING session_id",
        user_id,
    )
    .fetch_one(db)
    .await
    .unwrap()
}

/// The user a session is logged in as.
pub async fn session_user_id(db: &sqlx::PgPool, session_id: Uuid) -> Uuid {
    sqlx::query_scalar("SELECT user_id FROM sessions WHERE session_id = $1")
        .bind(session_id)
        .fetch_one(db)
        .await
        .unwrap()
}

/// `game_end` `Data` is the engine's 10-field game-object projection:
/// field-for-field equal to the same game's `GET /games/{id}` `Game`,
/// with `ID` the arena id and exactly those keys (no `ArenaStatus`).
pub fn assert_game_end(message: &serde_json::Value, id: Uuid, game_info_game: &serde_json::Value) {
    assert_eq!(message["Type"], "game_end");
    let data = &message["Data"];
    for key in [
        "ID",
        "Status",
        "Width",
        "Height",
        "Ruleset",
        "SnakeTimeout",
        "Source",
        "RulesetName",
        "RulesStages",
        "Map",
    ] {
        assert_eq!(
            data[key], game_info_game[key],
            "game_end Data[{key}] must equal Game[{key}]"
        );
    }
    assert_eq!(data["ID"], id.to_string());
    let mut expected: Vec<&str> = [
        "ID",
        "Status",
        "Width",
        "Height",
        "Ruleset",
        "SnakeTimeout",
        "Source",
        "RulesetName",
        "RulesStages",
        "Map",
    ]
    .into();
    expected.sort_unstable();
    let mut keys: Vec<&str> = data
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, expected);
}

/// Register every (league, snake) a snake has raw-inserted fixture entries
/// in, copying each entry's membership columns, as PR 1's sync trigger did
/// before DEV-2642 PR 2 dropped it. Fixtures that feed registration-sourced
/// surfaces (profile, rail, directory, global rankings, highlights) need
/// this.
pub async fn register_snake_entries<'e, E: sqlx::PgExecutor<'e>>(db: E, battlesnake_id: Uuid) {
    sqlx::query(
        "INSERT INTO leaderboard_registrations (leaderboard_id, battlesnake_id, disabled_at,
             disabled_reason, health_consecutive_failures, health_consecutive_successes,
             health_last_checked_at, health_last_failure)
         SELECT leaderboard_id, battlesnake_id, disabled_at, disabled_reason,
                health_consecutive_failures, health_consecutive_successes,
                health_last_checked_at, health_last_failure
         FROM leaderboard_entries WHERE battlesnake_id = $1
         ON CONFLICT (leaderboard_id, battlesnake_id) DO NOTHING",
    )
    .bind(battlesnake_id)
    .execute(db)
    .await
    .unwrap();
}

/// Flatten an inner response function's `ServerResult<Response,
/// StatusCode>` to the HTTP status it resolves to: successes are
/// `Ok(response)`, gate failures `Err(ServerError(status))` — unwrap()
/// would panic on the expected 404s (the plan's clip/POST 404 shape).
pub(crate) fn resolved_response_status(
    result: Result<axum::response::Response, crate::errors::ServerError<axum::http::StatusCode>>,
) -> axum::http::StatusCode {
    match result {
        Ok(response) => response.status(),
        Err(err) => err.1,
    }
}

/// Flatten an inner POST core's `ServerResult<StatusCode, StatusCode>`
/// to the HTTP status it resolves to — same Err shape, same rule.
pub(crate) fn resolved_post_status(
    result: Result<axum::http::StatusCode, crate::errors::ServerError<axum::http::StatusCode>>,
) -> axum::http::StatusCode {
    match result {
        Ok(status) => status,
        Err(err) => err.1,
    }
}

/// Every needle an unreleased def could leak at `now`, derived from
/// the REAL production registries so future defs are covered
/// automatically: for each challenge/moment def whose release is not
/// live at `now`, its name, snake_case slug, description, tier names
/// (base + hard when defined), and reward display names + art URLs
/// (`image_url()`); for each set, its name, slug, description, and
/// reward display names + art URLs. Display names ARE needles here
/// (unlike DEV-2864's set-card sweep): clear-share pages never print
/// a set's identity except on the set's own page, whose def is live at
/// its sweep instant, so the season-one reward-display-name/set-name
/// collision that forced DEV-2864 to exclude display names cannot
/// false-positive this sweep.
pub(crate) fn unreleased_needles(now: chrono::DateTime<chrono::Utc>) -> Vec<String> {
    let mut needles: Vec<String> = Vec::new();
    for def in crate::customizations::challenges::production_registry() {
        if !def.release.live(now) {
            needles.push(def.name.to_string());
            needles.push(def.slug.to_string());
            needles.push(def.description.to_string());
            needles.push(def.base.name.to_string());
            needles.extend(def.hard.iter().map(|tier| tier.name.to_string()));
            if let Some(reward) = def.reward {
                needles.push(reward.head.def().display_name.to_string());
                needles.push(reward.head.image_url());
                if let Some(tail) = reward.tail {
                    needles.push(tail.def().display_name.to_string());
                    needles.push(tail.image_url());
                }
            }
        }
    }
    for def in crate::customizations::moments::production_registry() {
        if !def.release.live(now) {
            needles.push(def.name.to_string());
            needles.push(def.slug.to_string());
            needles.push(def.description.to_string());
            needles.push(def.base.name.to_string());
            needles.extend(def.hard.iter().map(|tier| tier.name.to_string()));
            if let Some(reward) = def.reward {
                needles.push(reward.head.def().display_name.to_string());
                needles.push(reward.head.image_url());
                if let Some(tail) = reward.tail {
                    needles.push(tail.def().display_name.to_string());
                    needles.push(tail.image_url());
                }
            }
        }
    }
    for def in crate::customizations::sets::production_registry() {
        if !def.release.live(now) {
            needles.push(def.name.to_string());
            needles.push(def.slug.to_string());
            needles.push(def.description.to_string());
            needles.push(def.reward.head.def().display_name.to_string());
            needles.push(def.reward.head.image_url());
            if let Some(tail) = def.reward.tail {
                needles.push(tail.def().display_name.to_string());
                needles.push(tail.image_url());
            }
        }
    }
    needles
}
