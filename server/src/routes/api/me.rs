use axum::{Json, extract::State, http::StatusCode, response::IntoResponse};
use serde::Serialize;
use uuid::Uuid;

use crate::{models::api_token::Permission, routes::auth::ApiUser, state::AppState};

/// Response for GET /api/me — the authenticated user's public profile.
///
/// The identity contract is `id` (stable UUID — the key clients should
/// store) plus `username` (the arena-owned handle — for display). The
/// response carries no GitHub-specific fields (docs/oauth.md).
///
/// The `email` key is included only when the auth context holds `email.read`
/// (sessions always do); it is absent otherwise. Deliberately excludes the
/// GitHub OAuth token, is_admin, themes, and backstory (MeResponse is a
/// projection, never `User` itself).
#[derive(Debug, Serialize)]
pub struct MeResponse {
    pub id: Uuid,
    pub username: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub pronouns: Option<String>,
    pub country: Option<String>,
    pub profile_url: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// GET /api/me - profile of the authenticated user (Bearer token or session).
pub async fn me(
    State(state): State<AppState>,
    ApiUser(auth): ApiUser,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    auth.require(Permission::ProfileRead)?;

    let base_url = state.config.base_url.trim_end_matches('/');
    let user = auth.user();
    let response = MeResponse {
        id: user.user_id,
        username: user.username.clone(),
        display_name: user.public_name().to_string(),
        avatar_url: user.avatar_url.clone(),
        pronouns: non_empty(&user.pronouns),
        country: non_empty(&user.country),
        profile_url: format!("{base_url}/users/{}", user.username),
        created_at: user.created_at,
    };

    let mut value = serde_json::to_value(&response).map_err(|e| {
        tracing::error!("Failed to serialize /api/me: {e}");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error".to_string(),
        )
    })?;
    // `email` is present only with the email.read permission; sessions
    // always have it. The user's email follows the same empty-as-null rule
    // as the other profile fields.
    if auth.has(Permission::EmailRead) {
        let identity = crate::models::github_identity::get_by_user_id(&state.db, user.user_id)
            .await
            .map_err(|e| {
                tracing::error!("Failed to load GitHub identity for /api/me: {e:#}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal server error".to_string(),
                )
            })?;
        let email = identity.and_then(|i| i.github_email).unwrap_or_default();
        value["email"] = non_empty(&email).into();
    }

    Ok(Json(value))
}

/// The DB stores NOT NULL DEFAULT '' for profile fields; expose empties as null.
fn non_empty(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_string())
}

#[cfg(test)]
mod tests {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use sqlx::PgPool;
    use tower::ServiceExt as _;
    use uuid::Uuid;

    use crate::models::api_token::{Permission, SnakeAccess, create_api_token, revoke_token};
    use crate::models::session::SESSION_COOKIE_NAME;
    use crate::routes::test_support::{create_user_session, signed_session_cookie};
    use crate::state::AppState;

    fn app(state: &AppState) -> axum::Router {
        crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router()
    }

    async fn send(
        app: &axum::Router,
        path: &str,
        bearer: Option<&str>,
        session_cookie: Option<&str>,
    ) -> (StatusCode, String) {
        let mut builder = Request::builder()
            .uri(path)
            .header(header::ORIGIN, "https://example.com");
        if let Some(token) = bearer {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        // `session_cookie` is the *signed (encrypted) value only* — the helper
        // owns the cookie name (same convention as stats.rs's route_response).
        if let Some(value) = session_cookie {
            builder = builder.header(header::COOKIE, format!("{SESSION_COOKIE_NAME}={value}"));
        }
        let response = app
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// Mint a full-power (all permissions, all snakes) token.
    async fn full_token(pool: &PgPool, user_id: Uuid) -> crate::models::api_token::NewApiToken {
        create_api_token(
            pool,
            user_id,
            "test",
            Permission::ALL.as_slice(),
            SnakeAccess::All,
            &[],
        )
        .await
        .unwrap()
    }

    /// Insert a fully-populated user with a linked GitHub identity whose
    /// current login differs from the arena username; returns the user id.
    async fn create_full_user(pool: &PgPool) -> Uuid {
        let user_id: Uuid = sqlx::query_scalar(
            "INSERT INTO users (username, display_name, pronouns, country)
             VALUES ('gh-me', 'Display Person', 'they/them', 'CA')
             RETURNING user_id",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO github_identities (user_id, github_id, github_login, github_avatar_url, github_email)
             VALUES ($1, 9961001, 'gh-renamed', 'https://avatars.example/octo.png', 'octo@example.com')",
        )
        .bind(user_id)
        .execute(pool)
        .await
        .unwrap();
        user_id
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn valid_bearer_token_returns_full_profile(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);
        let user_id = create_full_user(&pool).await;
        let token = full_token(&pool, user_id).await;

        let (status, body) = send(&app, "/api/me", Some(&token.secret), None).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");

        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["id"].as_str().unwrap(), user_id.to_string());
        // `username` is the arena handle, never the identity's current
        // GitHub login; no GitHub login is exposed at all.
        assert_eq!(json["username"], "gh-me");
        assert!(json.get("github_login").is_none());
        assert_eq!(json["display_name"], "Display Person");
        assert_eq!(json["avatar_url"], "https://avatars.example/octo.png");
        assert_eq!(json["pronouns"], "they/them");
        assert_eq!(json["country"], "CA");
        assert_eq!(json["profile_url"], "http://localhost:3000/users/gh-me");
        let created_at = json["created_at"].as_str().unwrap();
        assert!(chrono::DateTime::parse_from_rfc3339(created_at).is_ok());

        // Full-power token: the seeded email is included.
        assert_eq!(json["email"], "octo@example.com");
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn session_cookie_returns_profile(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);
        let session = create_user_session(&pool, 9961002, false).await;
        let cookie = signed_session_cookie(&state, session);

        let (status, body) = send(&app, "/api/me", None, Some(&cookie)).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");

        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["username"], "test-user-9961002");
        assert!(json.get("github_login").is_none());
        // Sessions have full power, so the key is present; the fixture user
        // has no email, so it serializes as null.
        assert_eq!(json.get("email"), Some(&serde_json::Value::Null));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn no_auth_returns_401(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);

        let (status, _) = send(&app, "/api/me", None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn revoked_token_returns_401(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);
        let user_id = create_full_user(&pool).await;
        let token = full_token(&pool, user_id).await;
        revoke_token(&pool, token.token.id, user_id).await.unwrap();

        let (status, _) = send(&app, "/api/me", Some(&token.secret), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn empty_pronouns_and_country_serialize_as_null(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);
        // Rely on column defaults: display_name NULL, pronouns '', country ''.
        let user_id: Uuid = sqlx::query_scalar(
            "INSERT INTO users (username)
             VALUES ('gh-bare')
             RETURNING user_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let token = full_token(&pool, user_id).await;

        let (status, body) = send(&app, "/api/me", Some(&token.secret), None).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");

        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(json["pronouns"].is_null());
        assert!(json["country"].is_null());
        // Empty display_name falls back to the username.
        assert_eq!(json["display_name"], "gh-bare");
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn email_absent_without_email_read(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);
        let user_id = create_full_user(&pool).await;
        let token = create_api_token(
            &pool,
            user_id,
            "no-email",
            &[Permission::ProfileRead],
            SnakeAccess::All,
            &[],
        )
        .await
        .unwrap();

        let (status, body) = send(&app, "/api/me", Some(&token.secret), None).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["id"], user_id.to_string());
        assert_eq!(json["username"], "gh-me");
        // The key is absent, not null: the user's email must not leak.
        assert!(json.get("email").is_none());
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn email_present_with_email_read_and_null_when_unset(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);
        let bare: Uuid = sqlx::query_scalar(
            "INSERT INTO users (username)
             VALUES ('gh-no-email') RETURNING user_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let token = create_api_token(
            &pool,
            bare,
            "with-email",
            &[Permission::ProfileRead, Permission::EmailRead],
            SnakeAccess::All,
            &[],
        )
        .await
        .unwrap();

        let (status, body) = send(&app, "/api/me", Some(&token.secret), None).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json.get("email"), Some(&serde_json::Value::Null));
        // Identity-less (rollout-window shape) user: username still resolves,
        // there is no avatar, and no GitHub login leaks.
        assert_eq!(json["username"], "gh-no-email");
        assert!(json["avatar_url"].is_null());
        assert!(json.get("github_login").is_none());
    }

    /// The `/api/me` contract carries no GitHub fields: a GitHub-linked user
    /// gets exactly the arena-owned keys.
    #[sqlx::test(migrations = "../migrations")]
    async fn response_has_no_github_fields(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);
        let user_id = create_full_user(&pool).await;
        let token = full_token(&pool, user_id).await;

        let (status, body) = send(&app, "/api/me", Some(&token.secret), None).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        let mut keys: Vec<&str> = json
            .as_object()
            .expect("object body")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "avatar_url",
                "country",
                "created_at",
                "display_name",
                "email",
                "id",
                "profile_url",
                "pronouns",
                "username",
            ]
        );
        assert!(json.get("github_login").is_none());
        assert_eq!(json["id"].as_str().unwrap(), user_id.to_string());
        assert_eq!(json["username"], "gh-me");
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn zero_permission_token_gets_403(pool: PgPool) {
        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);
        let user_id = create_full_user(&pool).await;
        let token = create_api_token(&pool, user_id, "zero", &[], SnakeAccess::All, &[])
            .await
            .unwrap();

        let (status, body) = send(&app, "/api/me", Some(&token.secret), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "body: {body}");
        assert_eq!(body, "missing permission: profile.read");
    }
}
