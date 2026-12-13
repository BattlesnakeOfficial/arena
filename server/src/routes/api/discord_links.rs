//! Admin lookup of Discord links by arena username (DEV-3011) — for the
//! #social-feed follower. The follower's only player signal is post *text*
//! matched against arena usernames, so the batch is keyed by usernames.

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

use crate::{models::discord_identity, routes::auth::AdminApiUser, state::AppState};

/// GET /api/admin/discord-links?usernames=a,b,c — resolve arena usernames
/// to linked Discord ids, for the #social-feed follower (DEV-3011).
/// Contract: comma-separated `usernames` (1..=100, case-insensitive,
/// URL-safe — usernames are `[A-Za-z0-9-]`); 200 with a JSON array
/// containing only the linked users; unknown/unlinked names are simply
/// absent; 400 for a missing/oversized batch; 401/403 from AdminApiUser.
/// `discord_user_id` is a string on the wire (Discord snowflakes exceed JS
/// Number precision and Discord's own API returns them as strings).
#[derive(Debug, Deserialize)]
pub struct LookupQuery {
    #[serde(default)]
    pub usernames: String,
}

#[derive(Debug, Serialize)]
pub struct LookupEntry {
    pub user_id: Uuid,
    pub username: String,
    pub discord_user_id: String,
}

/// Cap on the batch: the follower extracts candidate words from a post's
/// text, which is naturally small; the cap bounds the SQL.
const MAX_USERNAMES: usize = 100;

pub async fn lookup(
    State(state): State<AppState>,
    AdminApiUser(_auth): AdminApiUser,
    Query(query): Query<LookupQuery>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let names: BTreeSet<String> = query
        .usernames
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_lowercase)
        .collect();
    if names.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "usernames query parameter is required".to_string(),
        ));
    }
    if names.len() > MAX_USERNAMES {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("at most {MAX_USERNAMES} usernames per request"),
        ));
    }
    let usernames: Vec<String> = names.into_iter().collect();
    let entries = discord_identity::lookup_by_usernames(&state.db, &usernames)
        .await
        .map_err(|e| {
            tracing::error!("discord link lookup failed: {e:#}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "lookup failed".to_string(),
            )
        })?;
    let entries: Vec<LookupEntry> = entries
        .into_iter()
        .map(|entry| LookupEntry {
            user_id: entry.user_id,
            username: entry.username,
            discord_user_id: entry.discord_user_id.to_string(),
        })
        .collect();
    Ok(Json(entries))
}
