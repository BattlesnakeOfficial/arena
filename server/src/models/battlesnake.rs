use color_eyre::eyre::Context as _;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool, Type};
use std::collections::HashSet;
use std::str::FromStr;
use uuid::Uuid;

use crate::models::user::User;

// Public/private visibility, shared by battlesnakes and leaderboards
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Type)]
#[sqlx(type_name = "text", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum Visibility {
    #[default]
    Public,
    Private,
}

impl Visibility {
    pub fn as_str(&self) -> &'static str {
        match self {
            Visibility::Public => "public",
            Visibility::Private => "private",
        }
    }
}

impl FromStr for Visibility {
    type Err = color_eyre::eyre::Report;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "public" => Ok(Visibility::Public),
            "private" => Ok(Visibility::Private),
            _ => Err(color_eyre::eyre::eyre!("Invalid visibility: {}", s)),
        }
    }
}

/// Region where the engine should measure snake requests. West calls directly.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[sqlx(type_name = "text")]
pub enum EngineRegion {
    #[default]
    #[serde(rename = "us-west1")]
    #[sqlx(rename = "us-west1")]
    UsWest1,
    #[serde(rename = "us-east4")]
    #[sqlx(rename = "us-east4")]
    UsEast4,
    #[serde(rename = "europe-west4")]
    #[sqlx(rename = "europe-west4")]
    EuropeWest4,
}

impl EngineRegion {
    pub const ALL: [Self; 3] = [Self::UsWest1, Self::UsEast4, Self::EuropeWest4];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UsWest1 => "us-west1",
            Self::UsEast4 => "us-east4",
            Self::EuropeWest4 => "europe-west4",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::UsWest1 => "US-West (Oregon)",
            Self::UsEast4 => "US-East (Virginia)",
            Self::EuropeWest4 => "Europe (Frankfurt)",
        }
    }
}

impl FromStr for EngineRegion {
    type Err = color_eyre::eyre::Report;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|region| region.as_str() == s)
            .ok_or_else(|| color_eyre::eyre::eyre!("Invalid engine region: {s}"))
    }
}

// Default implementation for Visibility - default to Public

// Battlesnake model for our application
#[derive(Debug, Serialize, Deserialize)]
pub struct Battlesnake {
    pub battlesnake_id: Uuid,
    pub user_id: Uuid,
    pub name: String,
    pub url: String,
    pub visibility: Visibility,
    pub engine_region: EngineRegion,
    pub color: String,
    pub head: String,
    pub tail: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub retired_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Return the requested snakes that are selectable by this user. Missing,
/// deleted, and another user's private snakes are intentionally indistinguishable.
pub async fn eligible_battlesnake_ids(
    pool: &PgPool,
    requester: Uuid,
    requested: &[Uuid],
) -> cja::Result<HashSet<Uuid>> {
    let rows = sqlx::query!(
        r#"SELECT battlesnake_id FROM battlesnakes
           WHERE battlesnake_id = ANY($1)
             AND (user_id = $2 OR visibility = 'public')
             AND deleted_at IS NULL
             AND retired_at IS NULL
           ORDER BY battlesnake_id"#,
        requested,
        requester
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to validate battlesnake eligibility")?;
    Ok(rows.into_iter().map(|row| row.battlesnake_id).collect())
}

/// Transactional eligibility check. The deterministic shared locks prevent a
/// visibility change or deletion racing game creation.
pub async fn lock_eligible_battlesnake_ids(
    conn: &mut PgConnection,
    requester: Uuid,
    requested: &[Uuid],
) -> cja::Result<HashSet<Uuid>> {
    let rows = sqlx::query!(
        r#"SELECT battlesnake_id FROM battlesnakes
           WHERE battlesnake_id = ANY($1)
             AND (user_id = $2 OR visibility = 'public')
             AND deleted_at IS NULL
             AND retired_at IS NULL
           ORDER BY battlesnake_id
           FOR SHARE"#,
        requested,
        requester
    )
    .fetch_all(conn)
    .await
    .wrap_err("Failed to lock battlesnake eligibility")?;
    Ok(rows.into_iter().map(|row| row.battlesnake_id).collect())
}

/// Validate that a snake URL parses and uses http or https. Shared by the
/// web form (after hostname normalization) and the JSON API.
pub fn validate_url(url: &str) -> Result<(), &'static str> {
    match url::Url::parse(url) {
        Ok(parsed) if parsed.scheme() == "http" || parsed.scheme() == "https" => Ok(()),
        Ok(_) => Err("URL must use HTTP or HTTPS scheme"),
        Err(_) => Err("Invalid URL format"),
    }
}

/// Maximum length of a battlesnake name, in characters.
pub const MAX_NAME_LEN: usize = 64;

/// Validate and normalize a user-supplied battlesnake name.
///
/// Trims surrounding whitespace, rejects empty names, and enforces
/// [`MAX_NAME_LEN`]. Shared by the web form and the JSON API so both
/// surfaces accept exactly the same names.
pub fn validate_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Name is required".to_string());
    }
    if trimmed.chars().count() > MAX_NAME_LEN {
        return Err(format!("Name must be {MAX_NAME_LEN} characters or fewer"));
    }
    Ok(trimmed.to_string())
}

// For creating a new battlesnake
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct CreateBattlesnake {
    pub name: String,
    pub url: String,
    pub visibility: Visibility,
    #[serde(default)]
    pub engine_region: EngineRegion,
}

// For updating an existing battlesnake
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct UpdateBattlesnake {
    pub name: String,
    pub url: String,
    pub visibility: Visibility,
    #[serde(default)]
    pub engine_region: Option<EngineRegion>,
}

// Database functions for battlesnake management

/// How a snake looks: its colour, head and tail.
#[derive(Debug, Clone)]
pub struct Cosmetics {
    pub color: String,
    pub head: String,
    pub tail: String,
}

/// The cosmetics of each live snake in `ids`, for lists whose rows carry only
/// a name and colour (leaderboard entries, tournament registrations). Deleted
/// and unknown snakes are absent from the map.
pub async fn get_cosmetics_by_ids(
    pool: &PgPool,
    ids: &[Uuid],
) -> cja::Result<std::collections::HashMap<Uuid, Cosmetics>> {
    let rows = sqlx::query!(
        r#"
        SELECT battlesnake_id, color, head, tail
        FROM battlesnakes
        WHERE battlesnake_id = ANY($1)
          AND deleted_at IS NULL
        "#,
        ids
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to fetch battlesnake cosmetics")?;

    Ok(rows
        .into_iter()
        .map(|r| {
            let cosmetics = Cosmetics {
                color: r.color,
                head: r.head,
                tail: r.tail,
            };
            (r.battlesnake_id, cosmetics)
        })
        .collect())
}

// Get all battlesnakes for a user
pub async fn get_battlesnakes_by_user_id(
    pool: &PgPool,
    user_id: Uuid,
) -> cja::Result<Vec<Battlesnake>> {
    let battlesnakes = sqlx::query_as!(
        Battlesnake,
        r#"
        SELECT
            battlesnake_id,
            user_id,
            name,
            url,
            visibility as "visibility: Visibility",
            engine_region as "engine_region: EngineRegion",
            color,
            head,
            tail,
            created_at,
            updated_at,
            retired_at
        FROM battlesnakes
        WHERE user_id = $1
          AND deleted_at IS NULL
        ORDER BY name ASC
        "#,
        user_id
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to fetch battlesnakes from database")?;

    Ok(battlesnakes)
}

/// The user's snakes in the order their own profile shows them: featured picks,
/// then snakes competing on a ladder they can see, other active snakes, and
/// retired ones. Picks keep the order they were added, the rest go by name.
pub async fn get_battlesnakes_in_profile_order(
    pool: &PgPool,
    user: &User,
) -> cja::Result<Vec<Battlesnake>> {
    sqlx::query_as!(
        Battlesnake,
        r#"
        SELECT
            b.battlesnake_id,
            b.user_id,
            b.name,
            b.url,
            b.visibility as "visibility: Visibility",
            b.engine_region as "engine_region: EngineRegion",
            b.color,
            b.head,
            b.tail,
            b.created_at,
            b.updated_at,
            b.retired_at
        FROM battlesnakes b
        WHERE b.user_id = $1
          AND b.deleted_at IS NULL
        ORDER BY
            b.featured_at ASC NULLS LAST,
            CASE WHEN b.featured_at IS NOT NULL THEN b.battlesnake_id END,
            b.retired_at IS NOT NULL,
            NOT EXISTS (
                SELECT 1
                FROM leaderboard_registrations r
                JOIN leaderboards l ON l.leaderboard_id = r.leaderboard_id
                WHERE r.battlesnake_id = b.battlesnake_id
                  AND r.disabled_at IS NULL
                  AND (l.visibility = 'public' OR $2 OR leaderboard_member(l.leaderboard_id, $1))
            ),
            b.name ASC
        "#,
        user.user_id,
        user.is_admin
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to fetch battlesnakes in profile order")
}

// Get a single battlesnake by ID
pub async fn get_battlesnake_by_id(
    pool: &PgPool,
    battlesnake_id: Uuid,
) -> cja::Result<Option<Battlesnake>> {
    let battlesnake = sqlx::query_as!(
        Battlesnake,
        r#"
        SELECT
            battlesnake_id,
            user_id,
            name,
            url,
            visibility as "visibility: Visibility",
            engine_region as "engine_region: EngineRegion",
            color,
            head,
            tail,
            created_at,
            updated_at,
            retired_at
        FROM battlesnakes
        WHERE battlesnake_id = $1
          AND deleted_at IS NULL
        "#,
        battlesnake_id
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to fetch battlesnake from database")?;

    Ok(battlesnake)
}

// Create a new battlesnake
pub async fn create_battlesnake<'e, E>(
    executor: E,
    user_id: Uuid,
    data: CreateBattlesnake,
) -> cja::Result<Battlesnake>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let visibility_str = data.visibility.as_str();

    let result = sqlx::query_as!(
        Battlesnake,
        r#"
        INSERT INTO battlesnakes (
            user_id,
            name,
            url,
            visibility,
            engine_region
        )
        VALUES ($1, $2, $3, $4, $5)
        RETURNING
            battlesnake_id,
            user_id,
            name,
            url,
            visibility as "visibility: Visibility",
            engine_region as "engine_region: EngineRegion",
            color,
            head,
            tail,
            created_at,
            updated_at,
            retired_at
        "#,
        user_id,
        data.name,
        data.url,
        visibility_str,
        data.engine_region.as_str()
    )
    .fetch_one(executor)
    .await;

    match result {
        Ok(battlesnake) => Ok(battlesnake),
        Err(err) => {
            // Check if this is a unique violation error
            if let Some(db_err) = err.as_database_error()
                && let Some(constraint) = db_err.constraint()
                && constraint == "unique_battlesnake_name_per_user"
            {
                return Err(cja::color_eyre::eyre::eyre!(
                    "You already have a battlesnake named '{}'. Please choose a different name.",
                    data.name
                ));
            }

            // If it's not a unique constraint violation, wrap with a generic error
            Err(err).wrap_err("Failed to create battlesnake in database")
        }
    }
}

// Update an existing battlesnake
// r[impl oauth.hosting.cleared]
pub async fn update_battlesnake(
    pool: &PgPool,
    battlesnake_id: Uuid,
    user_id: Uuid,
    data: UpdateBattlesnake,
) -> cja::Result<Battlesnake> {
    let visibility_str = data.visibility.as_str();

    // The badge always matches the URL: extract the new URL's host with the
    // ONE host extractor (oauth::url_host — the same fn the mark endpoint's
    // domain check uses; the url crate lowercases hosts, drops ports,
    // punycodes IDN, and PRESERVES trailing dots, which then fail to match)
    // and clear the hosting mark in this same UPDATE when it no longer sits
    // on the marked client's registered domains. Unparseable URL => no host
    // => mark cleared. In a SET clause the column reference reads the OLD
    // row value, which is exactly what the invariant needs.
    let new_host = crate::models::oauth::url_host(&data.url);

    let result = sqlx::query_as!(
        Battlesnake,
        r#"
        UPDATE battlesnakes
        SET
            name = $3,
            url = $4,
            visibility = $5,
            engine_region = COALESCE($6, engine_region),
            hosted_by_oauth_client_id = CASE
                WHEN hosted_by_oauth_client_id IS NULL THEN NULL
                WHEN $7::text IS NULL THEN NULL
                WHEN EXISTS (
                    SELECT 1 FROM oauth_client_hosting_domains d
                    WHERE d.oauth_client_id = battlesnakes.hosted_by_oauth_client_id
                      AND ($7::text = d.domain
                           OR right($7::text, length(d.domain) + 1) = '.' || d.domain)
                ) THEN hosted_by_oauth_client_id
                ELSE NULL
            END
        WHERE
            battlesnake_id = $1
            AND user_id = $2
            AND deleted_at IS NULL
        RETURNING
            battlesnake_id,
            user_id,
            name,
            url,
            visibility as "visibility: Visibility",
            engine_region as "engine_region: EngineRegion",
            color,
            head,
            tail,
            created_at,
            updated_at,
            retired_at
        "#,
        battlesnake_id,
        user_id,
        data.name,
        data.url,
        visibility_str,
        data.engine_region.map(EngineRegion::as_str),
        new_host
    )
    .fetch_one(pool)
    .await;

    match result {
        Ok(battlesnake) => Ok(battlesnake),
        Err(err) => {
            // Check if this is a unique violation error
            if let Some(db_err) = err.as_database_error()
                && let Some(constraint) = db_err.constraint()
                && constraint == "unique_battlesnake_name_per_user"
            {
                return Err(cja::color_eyre::eyre::eyre!(
                    "You already have a battlesnake named '{}'. Please choose a different name.",
                    data.name
                ));
            }

            // If it's not a unique constraint violation, wrap with a generic error
            Err(err).wrap_err("Failed to update battlesnake in database")
        }
    }
}

/// Outcome of marking a snake hosted by a client. The decision table is
/// normative (see the plan's Binding Decision 4): 1 row ⇒ `Marked`; 0 rows
/// disambiguated by a follow-up SELECT on the live owned row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkHostingOutcome {
    Marked,
    /// Live owned snake, already hosted by a different client.
    AlreadyHosted,
    /// The snake's URL changed after the caller's domain check
    /// (the mark UPDATE's `AND url = checked_url` missed).
    UrlChanged,
    NotFound,
}

/// Set hosted_by_oauth_client_id on a live snake owned by `user_id`.
/// `checked_url` is the exact URL the caller domain-checked; the
/// conditional UPDATE re-asserts it, so a URL that changed between the
/// check and the mark makes the mark miss (EvalPlanQual re-evaluates
/// the WHERE on the concurrently updated row under READ COMMITTED).
/// Either interleaving is safe: mark-first ⇒ the later URL update goes
/// through `update_battlesnake`, whose CASE clears it off-domain;
/// update-first ⇒ `url <> checked_url` ⇒ 0 rows ⇒ `UrlChanged`.
// r[impl oauth.hosting.conflict]
pub async fn mark_hosted_by(
    pool: &PgPool,
    battlesnake_id: Uuid,
    user_id: Uuid,
    oauth_client_id: Uuid,
    checked_url: &str,
) -> cja::Result<MarkHostingOutcome> {
    // The conditional mark: url must still be byte-identical to what the
    // caller checked, and no OTHER client may hold the mark.
    let marked = sqlx::query!(
        r#"
        UPDATE battlesnakes
        SET hosted_by_oauth_client_id = $3
        WHERE battlesnake_id = $1
          AND user_id = $2
          AND deleted_at IS NULL
          AND url = $4
          AND (hosted_by_oauth_client_id IS NULL OR hosted_by_oauth_client_id = $3)
        "#,
        battlesnake_id,
        user_id,
        oauth_client_id,
        checked_url
    )
    .execute(pool)
    .await
    .wrap_err("Failed to mark battlesnake hosted")?;
    if marked.rows_affected() == 1 {
        return Ok(MarkHostingOutcome::Marked);
    }

    // Disambiguate the miss on the live owned row.
    let live = sqlx::query!(
        r#"
        SELECT url, hosted_by_oauth_client_id
        FROM battlesnakes
        WHERE battlesnake_id = $1 AND user_id = $2 AND deleted_at IS NULL
        "#,
        battlesnake_id,
        user_id
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to load battlesnake for hosting-mark disambiguation")?;
    let Some(live) = live else {
        return Ok(MarkHostingOutcome::NotFound);
    };
    if live.url != checked_url {
        return Ok(MarkHostingOutcome::UrlChanged);
    }
    if let Some(other) = live.hosted_by_oauth_client_id
        && other != oauth_client_id
    {
        return Ok(MarkHostingOutcome::AlreadyHosted);
    }

    // hosted_by is NULL here: a concurrent `update_battlesnake` cleared
    // the old mark between the two statements. Re-run the identical
    // conditional UPDATE once; another miss is `AlreadyHosted`
    // (conservative — the caller's 409-then-retry resolves precisely).
    let retry = sqlx::query!(
        r#"
        UPDATE battlesnakes
        SET hosted_by_oauth_client_id = $3
        WHERE battlesnake_id = $1
          AND user_id = $2
          AND deleted_at IS NULL
          AND url = $4
          AND (hosted_by_oauth_client_id IS NULL OR hosted_by_oauth_client_id = $3)
        "#,
        battlesnake_id,
        user_id,
        oauth_client_id,
        checked_url
    )
    .execute(pool)
    .await
    .wrap_err("Failed to mark battlesnake hosted (retry)")?;
    Ok(if retry.rows_affected() == 1 {
        MarkHostingOutcome::Marked
    } else {
        MarkHostingOutcome::AlreadyHosted
    })
}

/// Stamp which OAuth client created this snake (same transaction as the
/// INSERT). Only called when the creating credential is an OAuth token.
pub async fn set_created_by_client<'e, E>(
    executor: E,
    snake_id: Uuid,
    oauth_client_id: Uuid,
) -> cja::Result<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query!(
        r#"
        UPDATE battlesnakes
        SET created_by_oauth_client_id = $2
        WHERE battlesnake_id = $1
        "#,
        snake_id,
        oauth_client_id
    )
    .execute(executor)
    .await
    .wrap_err("Failed to stamp snake's creating OAuth client")?;
    Ok(())
}

/// Which OAuth client created this snake, scoped to the owner: `None` =
/// no such live snake of this user's (missing OR another user's — both
/// fall through to the caller's 404, so the guard leaks no existence
/// oracle); `Some(None)` = created by the player (not through a client);
/// `Some(Some)` = created through that client's token.
pub async fn snake_creator_client(
    pool: &PgPool,
    snake_id: Uuid,
    user_id: Uuid,
) -> cja::Result<Option<Option<Uuid>>> {
    let row = sqlx::query_scalar!(
        r#"
        SELECT created_by_oauth_client_id
        FROM battlesnakes
        WHERE battlesnake_id = $1 AND user_id = $2 AND deleted_at IS NULL
        "#,
        snake_id,
        user_id
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to load snake's creating OAuth client")?;

    Ok(row)
}

/// `leaderboard_registrations.disabled_reason` for registrations of a deleted snake.
/// Nothing re-enables these: health reactivation only touches `health`
/// registrations, and owner pause/resume refuses them.
pub const DISABLED_REASON_DELETED: &str = "deleted";
pub const DISABLED_REASON_RETIRED: &str = "retired";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetireBattlesnakeOutcome {
    Retired { withdrawn_registrations: usize },
    AlreadyRetired,
    NotFound,
    InActiveTournament,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnretireBattlesnakeOutcome {
    Unretired,
    AlreadyActive,
    NotFound,
}

pub async fn retire_battlesnake(
    pool: &PgPool,
    battlesnake_id: Uuid,
    user_id: Uuid,
) -> cja::Result<RetireBattlesnakeOutcome> {
    use crate::models::tournament::{self, TournamentStatus};

    let mut tx = pool.begin().await.wrap_err("Failed to begin retirement")?;
    let locked = sqlx::query_scalar!(
        "SELECT retired_at FROM battlesnakes WHERE battlesnake_id = $1 AND user_id = $2 AND deleted_at IS NULL FOR UPDATE",
        battlesnake_id,
        user_id
    )
    .fetch_optional(&mut *tx)
    .await
    .wrap_err("Failed to lock battlesnake for retirement")?;
    let Some(retired_at) = locked else {
        return Ok(RetireBattlesnakeOutcome::NotFound);
    };
    if retired_at.is_some() {
        return Ok(RetireBattlesnakeOutcome::AlreadyRetired);
    }
    if tournament::count_active_tournament_registrations(&mut *tx, battlesnake_id).await? > 0 {
        return Ok(RetireBattlesnakeOutcome::InActiveTournament);
    }

    let pending = sqlx::query!(
        r#"SELECT tr.registration_id, tr.tournament_id
           FROM tournament_registrations tr
           JOIN tournaments t ON t.tournament_id = tr.tournament_id
           WHERE tr.battlesnake_id = $1 AND t.status = 'created'
           ORDER BY tr.tournament_id"#,
        battlesnake_id
    )
    .fetch_all(&mut *tx)
    .await
    .wrap_err("Failed to find unopened tournament registrations")?;
    let mut withdrawn_registrations = 0;
    for registration in pending {
        let status = tournament::get_tournament_for_update(&mut tx, registration.tournament_id)
            .await?
            .map(|t| t.status);
        match status {
            Some(TournamentStatus::Created) => {
                if tournament::delete_registration_and_renumber(
                    &mut tx,
                    registration.tournament_id,
                    registration.registration_id,
                )
                .await?
                {
                    withdrawn_registrations += 1;
                }
            }
            Some(TournamentStatus::Registration | TournamentStatus::InProgress) => {
                return Ok(RetireBattlesnakeOutcome::InActiveTournament);
            }
            Some(TournamentStatus::Completed | TournamentStatus::Canceled) | None => {}
        }
    }

    sqlx::query!(
        "UPDATE battlesnakes SET retired_at = NOW() WHERE battlesnake_id = $1",
        battlesnake_id
    )
    .execute(&mut *tx)
    .await
    .wrap_err("Failed to mark battlesnake retired")?;
    crate::models::leaderboard_registration::pause_registrations_for_snake(
        &mut tx,
        battlesnake_id,
        DISABLED_REASON_RETIRED,
    )
    .await?;
    tx.commit().await.wrap_err("Failed to commit retirement")?;
    Ok(RetireBattlesnakeOutcome::Retired {
        withdrawn_registrations,
    })
}

pub async fn unretire_battlesnake(
    pool: &PgPool,
    battlesnake_id: Uuid,
    user_id: Uuid,
) -> cja::Result<UnretireBattlesnakeOutcome> {
    let mut tx = pool
        .begin()
        .await
        .wrap_err("Failed to begin unretirement")?;
    let locked = sqlx::query_scalar!(
        "SELECT retired_at FROM battlesnakes WHERE battlesnake_id = $1 AND user_id = $2 AND deleted_at IS NULL FOR UPDATE",
        battlesnake_id,
        user_id
    )
    .fetch_optional(&mut *tx)
    .await
    .wrap_err("Failed to lock battlesnake for unretirement")?;
    let Some(retired_at) = locked else {
        return Ok(UnretireBattlesnakeOutcome::NotFound);
    };
    if retired_at.is_none() {
        return Ok(UnretireBattlesnakeOutcome::AlreadyActive);
    }
    sqlx::query!(
        "UPDATE battlesnakes SET retired_at = NULL WHERE battlesnake_id = $1",
        battlesnake_id
    )
    .execute(&mut *tx)
    .await
    .wrap_err("Failed to clear battlesnake retirement")?;
    crate::models::leaderboard_registration::resume_registrations_for_snake(
        &mut tx,
        battlesnake_id,
        DISABLED_REASON_RETIRED,
    )
    .await?;
    tx.commit()
        .await
        .wrap_err("Failed to commit unretirement")?;
    Ok(UnretireBattlesnakeOutcome::Unretired)
}

/// Most snakes one player can feature on their profile.
pub const MAX_FEATURED_BATTLESNAKES: i64 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeatureBattlesnakeOutcome {
    Featured,
    /// Nothing changed: the snake keeps its place in the order.
    AlreadyFeatured,
    /// The owner already features [`MAX_FEATURED_BATTLESNAKES`] snakes.
    LimitReached,
    /// No live snake with this ID belongs to the user.
    NotFound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnfeatureBattlesnakeOutcome {
    Unfeatured,
    NotFeatured,
    /// No live snake with this ID belongs to the user.
    NotFound,
}

/// The user's featured snakes, in the order they were added. Kept out of
/// [`Battlesnake`] because that struct is serialized into API responses.
pub async fn get_featured_battlesnake_ids(pool: &PgPool, user_id: Uuid) -> cja::Result<Vec<Uuid>> {
    sqlx::query_scalar!(
        "SELECT battlesnake_id FROM battlesnakes WHERE user_id = $1 AND featured_at IS NOT NULL AND deleted_at IS NULL ORDER BY featured_at, battlesnake_id",
        user_id
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to fetch featured battlesnakes")
}

/// Feature a snake on its owner's profile, after any already featured.
///
/// Lock order: the owner's `users` row, then the snake row, never the other
/// way round. The owner lock runs one owner's adds one at a time, so the limit
/// holds when two different snakes are added at once. Delete, retire,
/// unretire and unfeature lock only the snake (their foreign-key checks take
/// `FOR KEY SHARE` on `users`, which `FOR NO KEY UPDATE` allows), so none of
/// them can deadlock with an add.
pub async fn feature_battlesnake(
    pool: &PgPool,
    battlesnake_id: Uuid,
    user_id: Uuid,
) -> cja::Result<FeatureBattlesnakeOutcome> {
    let mut tx = pool.begin().await.wrap_err("Failed to begin featuring")?;
    let owner = sqlx::query!(
        "SELECT user_id FROM users WHERE user_id = $1 FOR NO KEY UPDATE",
        user_id
    )
    .fetch_optional(&mut *tx)
    .await
    .wrap_err("Failed to lock owner for featuring")?;
    if owner.is_none() {
        return Ok(FeatureBattlesnakeOutcome::NotFound);
    }

    let locked = sqlx::query_scalar!(
        "SELECT featured_at FROM battlesnakes WHERE battlesnake_id = $1 AND user_id = $2 AND deleted_at IS NULL FOR UPDATE",
        battlesnake_id,
        user_id
    )
    .fetch_optional(&mut *tx)
    .await
    .wrap_err("Failed to lock battlesnake for featuring")?;
    let Some(featured_at) = locked else {
        return Ok(FeatureBattlesnakeOutcome::NotFound);
    };
    if featured_at.is_some() {
        return Ok(FeatureBattlesnakeOutcome::AlreadyFeatured);
    }

    // Its own statement, after both locks, so it sees the previous add's commit.
    let featured = sqlx::query!(
        r#"SELECT COUNT(*) AS "count!", MAX(featured_at) AS last_featured_at FROM battlesnakes WHERE user_id = $1 AND featured_at IS NOT NULL AND deleted_at IS NULL"#,
        user_id
    )
    .fetch_one(&mut *tx)
    .await
    .wrap_err("Failed to count featured battlesnakes")?;
    if featured.count >= MAX_FEATURED_BATTLESNAKES {
        return Ok(FeatureBattlesnakeOutcome::LimitReached);
    }

    // Keeps add order even if the clock moves back. GREATEST ignores the NULL
    // when nothing else is featured.
    sqlx::query!(
        "UPDATE battlesnakes SET featured_at = GREATEST(clock_timestamp(), $2::timestamptz + interval '1 microsecond') WHERE battlesnake_id = $1",
        battlesnake_id,
        featured.last_featured_at
    )
    .execute(&mut *tx)
    .await
    .wrap_err("Failed to feature battlesnake")?;
    tx.commit().await.wrap_err("Failed to commit featuring")?;
    Ok(FeatureBattlesnakeOutcome::Featured)
}

/// Stop featuring a snake. Removing can't break the limit, so this needs no
/// owner lock.
pub async fn unfeature_battlesnake(
    pool: &PgPool,
    battlesnake_id: Uuid,
    user_id: Uuid,
) -> cja::Result<UnfeatureBattlesnakeOutcome> {
    let updated = sqlx::query!(
        "UPDATE battlesnakes SET featured_at = NULL WHERE battlesnake_id = $1 AND user_id = $2 AND deleted_at IS NULL AND featured_at IS NOT NULL",
        battlesnake_id,
        user_id
    )
    .execute(pool)
    .await
    .wrap_err("Failed to unfeature battlesnake")?;
    if updated.rows_affected() > 0 {
        return Ok(UnfeatureBattlesnakeOutcome::Unfeatured);
    }
    if belongs_to_user(pool, battlesnake_id, user_id).await? {
        Ok(UnfeatureBattlesnakeOutcome::NotFeatured)
    } else {
        Ok(UnfeatureBattlesnakeOutcome::NotFound)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteBattlesnakeOutcome {
    Deleted,
    /// No live snake with this ID belongs to the user.
    NotFound,
    /// Registered in a tournament that is open for registration or running;
    /// the owner has to withdraw it first.
    InActiveTournament,
}

/// Soft-delete a battlesnake so the games, placements and tournament results
/// it took part in stay intact for everyone else.
///
/// In one transaction: refuses if the snake is in an active tournament,
/// withdraws it from not-yet-opened (`created`) tournaments, stamps
/// `deleted_at`, and disables its leaderboard entries so matchmaking and the
/// rankings drop it.
pub async fn delete_battlesnake(
    pool: &PgPool,
    battlesnake_id: Uuid,
    user_id: Uuid,
) -> cja::Result<DeleteBattlesnakeOutcome> {
    use crate::models::tournament::{self, TournamentStatus};

    let mut tx = pool
        .begin()
        .await
        .wrap_err("Failed to begin delete transaction")?;

    // Row lock serializes against tournament registration and leaderboard
    // join (`leaderboard_registration::get_or_create_registration`), which both take a FOR SHARE
    // lock on the snake before inserting. Joins wait on this transaction, so
    // keep slow work out of it.
    let locked = sqlx::query_scalar!(
        r#"
        SELECT battlesnake_id
        FROM battlesnakes
        WHERE battlesnake_id = $1
          AND user_id = $2
          AND deleted_at IS NULL
        FOR UPDATE
        "#,
        battlesnake_id,
        user_id
    )
    .fetch_optional(&mut *tx)
    .await
    .wrap_err("Failed to lock battlesnake for deletion")?;
    if locked.is_none() {
        return Ok(DeleteBattlesnakeOutcome::NotFound);
    }

    if tournament::count_active_tournament_registrations(&mut *tx, battlesnake_id).await? > 0 {
        return Ok(DeleteBattlesnakeOutcome::InActiveTournament);
    }

    let pending = sqlx::query!(
        r#"
        SELECT tr.registration_id, tr.tournament_id
        FROM tournament_registrations tr
        JOIN tournaments t ON t.tournament_id = tr.tournament_id
        WHERE tr.battlesnake_id = $1
          AND t.status = 'created'
        ORDER BY tr.tournament_id
        "#,
        battlesnake_id
    )
    .fetch_all(&mut *tx)
    .await
    .wrap_err("Failed to find registrations in unopened tournaments")?;

    for registration in pending {
        // The status may have moved on since the read above; re-check it on
        // the locked row.
        let status = tournament::get_tournament_for_update(&mut tx, registration.tournament_id)
            .await?
            .map(|t| t.status);
        match status {
            Some(TournamentStatus::Created) => {
                tournament::delete_registration_and_renumber(
                    &mut tx,
                    registration.tournament_id,
                    registration.registration_id,
                )
                .await?;
            }
            Some(TournamentStatus::Registration | TournamentStatus::InProgress) => {
                return Ok(DeleteBattlesnakeOutcome::InActiveTournament);
            }
            Some(TournamentStatus::Completed | TournamentStatus::Canceled) | None => {}
        }
    }

    sqlx::query!(
        "UPDATE battlesnakes SET deleted_at = NOW(), featured_at = NULL WHERE battlesnake_id = $1",
        battlesnake_id
    )
    .execute(&mut *tx)
    .await
    .wrap_err("Failed to mark battlesnake deleted")?;

    // Soft-delete doesn't fire ON DELETE CASCADE; drop the Test Snake run and
    // the region comparison (and, by cascade, their games and calls)
    // explicitly. Their jobs treat a missing run as cancellation.
    sqlx::query!(
        "DELETE FROM snake_test_runs WHERE battlesnake_id = $1",
        battlesnake_id
    )
    .execute(&mut *tx)
    .await
    .wrap_err("Failed to delete snake test run")?;
    sqlx::query!(
        "DELETE FROM snake_region_runs WHERE battlesnake_id = $1",
        battlesnake_id
    )
    .execute(&mut *tx)
    .await
    .wrap_err("Failed to delete region comparison")?;

    crate::models::leaderboard_registration::mark_registrations_deleted_for_snake(
        &mut tx,
        battlesnake_id,
    )
    .await?;

    tx.commit()
        .await
        .wrap_err("Failed to commit battlesnake deletion")?;

    Ok(DeleteBattlesnakeOutcome::Deleted)
}

/// Name of a soft-deleted battlesnake, for rendering its "deleted" page.
/// `None` when the snake is live or never existed.
pub async fn get_deleted_battlesnake_name(
    pool: &PgPool,
    battlesnake_id: Uuid,
) -> cja::Result<Option<String>> {
    sqlx::query_scalar!(
        r#"
        SELECT name
        FROM battlesnakes
        WHERE battlesnake_id = $1
          AND deleted_at IS NOT NULL
        "#,
        battlesnake_id
    )
    .fetch_optional(pool)
    .await
    .wrap_err("Failed to fetch deleted battlesnake")
}

// Check if a battlesnake belongs to a user
pub async fn belongs_to_user(
    pool: &PgPool,
    battlesnake_id: Uuid,
    user_id: Uuid,
) -> cja::Result<bool> {
    let result = sqlx::query!(
        r#"
        SELECT EXISTS(
            SELECT 1
            FROM battlesnakes
            WHERE
                battlesnake_id = $1
                AND user_id = $2
                AND deleted_at IS NULL
        ) as "exists!"
        "#,
        battlesnake_id,
        user_id
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to check if battlesnake belongs to user")?;

    Ok(result.exists)
}

// Get all public battlesnakes (for other users to select)
pub async fn get_public_battlesnakes(pool: &PgPool) -> cja::Result<Vec<Battlesnake>> {
    let battlesnakes = sqlx::query_as!(
        Battlesnake,
        r#"
        SELECT
            battlesnake_id,
            user_id,
            name,
            url,
            visibility as "visibility: Visibility",
            engine_region as "engine_region: EngineRegion",
            color,
            head,
            tail,
            created_at,
            updated_at,
            retired_at
        FROM battlesnakes
        WHERE visibility = 'public'
          AND deleted_at IS NULL
        ORDER BY name ASC
        "#
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to fetch public battlesnakes from database")?;

    Ok(battlesnakes)
}

// A public battlesnake as shown in the public /snakes directory. Joined with
// the owner's login (link key) and public name (display text) so the listing
// doesn't need a per-row user lookup.
// Deliberately omits `url` — a snake's server URL is only shown to its owner.
#[derive(Debug)]
pub struct PublicBattlesnakeListItem {
    pub battlesnake_id: Uuid,
    pub name: String,
    pub color: String,
    pub head: String,
    pub tail: String,
    pub owner_login: String,
    pub owner_name: String,
    pub retired_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Clone)]
pub struct PublicBattlesnakeQuery<'a> {
    pub search: &'a str,
    pub excluded_owner_id: Option<Uuid>,
    pub page: i64,
    pub per_page: i64,
    pub selectable_only: bool,
}

// Count public snakes matching a literal, case-insensitive name or owner
// (login or display name) substring. An empty search matches every public snake.
pub async fn count_public_battlesnakes(
    pool: &PgPool,
    query: &PublicBattlesnakeQuery<'_>,
) -> cja::Result<i64> {
    let count = sqlx::query_scalar!(
        r#"
        SELECT COUNT(*) AS "count!"
        FROM battlesnakes b
        JOIN users u ON b.user_id = u.user_id
        WHERE b.visibility = 'public'
          AND b.deleted_at IS NULL
          AND (NOT $3::bool OR b.retired_at IS NULL)
          AND ($2::uuid IS NULL OR b.user_id != $2)
          AND (strpos(lower(b.name), lower($1)) > 0
               OR strpos(lower(u.username), lower($1)) > 0
               OR strpos(lower(COALESCE(u.display_name, '')), lower($1)) > 0)
        "#,
        query.search,
        query.excluded_owner_id,
        query.selectable_only
    )
    .fetch_one(pool)
    .await
    .wrap_err("Failed to count public battlesnakes in database")?;

    Ok(count)
}

// One page of public battlesnakes, ordered by name. `battlesnake_id` breaks
// ties so duplicate names can't shuffle rows between pages.
pub async fn get_public_battlesnakes_paginated(
    pool: &PgPool,
    query: &PublicBattlesnakeQuery<'_>,
) -> cja::Result<Vec<PublicBattlesnakeListItem>> {
    let offset = query.page * query.per_page;

    let battlesnakes = sqlx::query_as!(
        PublicBattlesnakeListItem,
        r#"
        SELECT
            b.battlesnake_id,
            b.name,
            b.color,
            b.head,
            b.tail,
            b.retired_at,
            u.username AS owner_login,
            COALESCE(NULLIF(u.display_name, ''), u.username) AS "owner_name!"
        FROM battlesnakes b
        JOIN users u ON b.user_id = u.user_id
        WHERE b.visibility = 'public'
          AND b.deleted_at IS NULL
          AND (NOT $5::bool OR b.retired_at IS NULL)
          AND ($4::uuid IS NULL OR b.user_id != $4)
          AND (strpos(lower(b.name), lower($3)) > 0
               OR strpos(lower(u.username), lower($3)) > 0
               OR strpos(lower(COALESCE(u.display_name, '')), lower($3)) > 0)
        ORDER BY b.name ASC, b.battlesnake_id ASC
        LIMIT $1 OFFSET $2
        "#,
        query.per_page,
        offset,
        query.search,
        query.excluded_owner_id,
        query.selectable_only
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to fetch paginated public battlesnakes from database")?;

    Ok(battlesnakes)
}

// Get all battlesnakes available to a user (their own + public ones)
pub async fn get_available_battlesnakes(
    pool: &PgPool,
    user_id: Uuid,
) -> cja::Result<Vec<Battlesnake>> {
    let battlesnakes = sqlx::query_as!(
        Battlesnake,
        r#"
        SELECT
            battlesnake_id,
            user_id,
            name,
            url,
            visibility as "visibility: Visibility",
            engine_region as "engine_region: EngineRegion",
            color,
            head,
            tail,
            created_at,
            updated_at,
            retired_at
        FROM battlesnakes
        WHERE (user_id = $1 OR visibility = 'public')
          AND deleted_at IS NULL
        ORDER BY name ASC
        "#,
        user_id
    )
    .fetch_all(pool)
    .await
    .wrap_err("Failed to fetch available battlesnakes from database")?;

    Ok(battlesnakes)
}

pub async fn update_battlesnake_customizations(
    pool: &PgPool,
    battlesnake_id: Uuid,
    color: &str,
    head: &str,
    tail: &str,
) -> cja::Result<()> {
    sqlx::query!(
        r#"
        UPDATE battlesnakes
        SET color = $2, head = $3, tail = $4
        WHERE battlesnake_id = $1
          AND deleted_at IS NULL
        "#,
        battlesnake_id,
        color,
        head,
        tail,
    )
    .execute(pool)
    .await
    .wrap_err("Failed to update battlesnake customizations")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_url_accepts_http_and_https() {
        assert!(validate_url("https://snake.example.com/v1").is_ok());
        assert!(validate_url("http://localhost:8000").is_ok());
    }

    #[test]
    fn validate_url_rejects_garbage_and_other_schemes() {
        assert_eq!(
            validate_url("https://not a url").unwrap_err(),
            "Invalid URL format"
        );
        assert_eq!(validate_url("not a url").unwrap_err(), "Invalid URL format");
        assert_eq!(
            validate_url("ftp://snake.example.com").unwrap_err(),
            "URL must use HTTP or HTTPS scheme"
        );
    }

    #[test]
    fn validate_name_trims_and_accepts() {
        assert_eq!(validate_name("  Bob  ").unwrap(), "Bob");
        assert_eq!(
            validate_name(&"x".repeat(MAX_NAME_LEN)).unwrap().len(),
            MAX_NAME_LEN
        );
    }

    #[test]
    fn validate_name_rejects_empty_and_whitespace() {
        assert_eq!(validate_name("").unwrap_err(), "Name is required");
        assert_eq!(validate_name("   ").unwrap_err(), "Name is required");
    }

    #[test]
    fn validate_name_rejects_overlong() {
        let err = validate_name(&"x".repeat(MAX_NAME_LEN + 1)).unwrap_err();
        assert!(err.contains("64 characters"), "{err}");
        // Multi-byte characters count as one character each.
        assert!(validate_name(&"é".repeat(MAX_NAME_LEN)).is_ok());
    }

    async fn create_user(pool: &PgPool, login: &str) -> cja::Result<Uuid> {
        let row = sqlx::query!(
            "INSERT INTO users (username)
             VALUES ($1)
             RETURNING user_id",
            login
        )
        .fetch_one(pool)
        .await?;

        Ok(row.user_id)
    }

    async fn create_snake(
        pool: &PgPool,
        user_id: Uuid,
        name: &str,
        visibility: Visibility,
    ) -> cja::Result<Uuid> {
        let row = sqlx::query!(
            "INSERT INTO battlesnakes (user_id, name, url, visibility)
             VALUES ($1, $2, 'http://localhost:8000', $3)
             RETURNING battlesnake_id",
            user_id,
            name,
            visibility.as_str()
        )
        .fetch_one(pool)
        .await?;

        Ok(row.battlesnake_id)
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn retirement_restores_only_entries_it_disabled(pool: PgPool) -> cja::Result<()> {
        let owner = create_user(&pool, "retire-owner").await?;
        let other = create_user(&pool, "retire-other").await?;
        let snake = create_snake(&pool, owner, "Retire Test", Visibility::Public).await?;
        let mut entries = Vec::new();
        for (index, reason) in [None, Some("manual"), Some("health")].iter().enumerate() {
            let leaderboard_id: Uuid = sqlx::query_scalar(
                "INSERT INTO leaderboards (name) VALUES ($1) RETURNING leaderboard_id",
            )
            .bind(format!("Retire Test {index}"))
            .fetch_one(&pool)
            .await?;
            let entry =
                crate::models::leaderboard::get_or_create_entry(&pool, leaderboard_id, snake)
                    .await?
                    .expect("live snake joins");
            if reason.is_some() {
                sqlx::query("UPDATE leaderboard_registrations SET disabled_at = NOW(), disabled_reason = $2 WHERE leaderboard_id = $3 AND battlesnake_id = $4")
                    .bind(entry.leaderboard_entry_id)
                    .bind(if *reason == Some("manual") { None } else { *reason })
                    .bind(leaderboard_id)
                    .bind(snake)
                    .execute(&pool)
                    .await?;
            }
            sqlx::query("UPDATE leaderboard_entries SET games_played = 11, public_sigma = 0, public_mu = 42.5 WHERE leaderboard_entry_id = $1")
                .bind(entry.leaderboard_entry_id)
                .execute(&pool)
                .await?;
            entries.push((leaderboard_id, entry.leaderboard_entry_id));
        }

        let score_before = crate::models::global_ranking::get_global_player_score(&pool, owner)
            .await?
            .expect("enabled ranked entry contributes");
        assert_eq!(score_before.total_score, 50.0);

        assert_eq!(
            retire_battlesnake(&pool, snake, other).await?,
            RetireBattlesnakeOutcome::NotFound
        );
        assert_eq!(
            retire_battlesnake(&pool, snake, owner).await?,
            RetireBattlesnakeOutcome::Retired {
                withdrawn_registrations: 0
            }
        );
        let retired_at = get_battlesnake_by_id(&pool, snake)
            .await?
            .unwrap()
            .retired_at;
        assert!(retired_at.is_some());
        assert_eq!(
            retire_battlesnake(&pool, snake, owner).await?,
            RetireBattlesnakeOutcome::AlreadyRetired
        );
        assert_eq!(
            get_battlesnake_by_id(&pool, snake)
                .await?
                .unwrap()
                .retired_at,
            retired_at
        );
        assert_eq!(
            eligible_battlesnake_ids(&pool, owner, &[snake]).await?,
            HashSet::new()
        );
        assert!(
            crate::models::global_ranking::get_global_player_score(&pool, owner)
                .await?
                .is_none()
        );
        let directory = PublicBattlesnakeQuery {
            search: "Retire Test",
            excluded_owner_id: None,
            page: 0,
            per_page: 10,
            selectable_only: false,
        };
        assert_eq!(count_public_battlesnakes(&pool, &directory).await?, 1);
        assert_eq!(
            get_public_battlesnakes_paginated(&pool, &directory).await?[0].retired_at,
            retired_at
        );
        let picker = PublicBattlesnakeQuery {
            selectable_only: true,
            ..directory
        };
        assert_eq!(count_public_battlesnakes(&pool, &picker).await?, 0);
        assert!(
            get_public_battlesnakes_paginated(&pool, &picker)
                .await?
                .is_empty()
        );
        assert_eq!(
            crate::models::leaderboard_registration::reactivate_snake(&pool, snake).await?,
            0
        );
        // A manually paused entry has no reason, so only the snake lock can
        // prevent this direct resume while retirement is active.
        crate::models::leaderboard_registration::set_registration_disabled(
            &pool,
            entries[1].0,
            snake,
            None,
        )
        .await?;
        let manual_while_retired =
            crate::models::leaderboard_registration::get_registration(&pool, entries[1].0, snake)
                .await?
                .unwrap();
        assert!(manual_while_retired.disabled_at.is_some());
        assert!(manual_while_retired.disabled_reason.is_none());
        crate::models::leaderboard_registration::set_registration_disabled(
            &pool,
            entries[0].0,
            snake,
            None,
        )
        .await?;
        assert!(
            crate::models::leaderboard::get_active_entries(&pool, entries[0].0)
                .await?
                .is_empty()
        );
        for (index, (leaderboard_id, entry_id)) in entries.iter().enumerate() {
            let entry = crate::models::leaderboard::get_entry(&pool, *leaderboard_id, snake)
                .await?
                .expect("history remains");
            assert_eq!(entry.leaderboard_entry_id, *entry_id);
            assert_eq!(entry.games_played, 11);
            assert_eq!(entry.public_score, 42.5);
            let registration = crate::models::leaderboard_registration::get_registration(
                &pool,
                *leaderboard_id,
                snake,
            )
            .await?
            .unwrap();
            assert_eq!(
                registration.disabled_reason.as_deref(),
                [Some("retired"), None, Some("health")][index]
            );
            assert!(registration.disabled_at.is_some());
            assert!(
                crate::models::leaderboard::get_or_create_entry(&pool, *leaderboard_id, snake)
                    .await?
                    .is_none()
            );
        }

        assert_eq!(
            unretire_battlesnake(&pool, snake, other).await?,
            UnretireBattlesnakeOutcome::NotFound
        );
        assert_eq!(
            unretire_battlesnake(&pool, snake, owner).await?,
            UnretireBattlesnakeOutcome::Unretired
        );
        assert_eq!(
            unretire_battlesnake(&pool, snake, owner).await?,
            UnretireBattlesnakeOutcome::AlreadyActive
        );
        assert_eq!(
            get_battlesnake_by_id(&pool, snake)
                .await?
                .unwrap()
                .retired_at,
            None
        );
        assert_eq!(
            eligible_battlesnake_ids(&pool, owner, &[snake]).await?,
            HashSet::from([snake])
        );
        assert_eq!(count_public_battlesnakes(&pool, &picker).await?, 1);
        assert_eq!(
            crate::models::global_ranking::get_global_player_score(&pool, owner)
                .await?
                .unwrap()
                .total_score,
            score_before.total_score
        );
        for (index, (leaderboard_id, entry_id)) in entries.iter().enumerate() {
            let entry = crate::models::leaderboard::get_entry(&pool, *leaderboard_id, snake)
                .await?
                .unwrap();
            assert_eq!(entry.leaderboard_entry_id, *entry_id);
            assert_eq!(entry.games_played, 11);
            assert_eq!(entry.public_score, 42.5);
            let registration = crate::models::leaderboard_registration::get_registration(
                &pool,
                *leaderboard_id,
                snake,
            )
            .await?
            .unwrap();
            assert_eq!(registration.disabled_at.is_none(), index == 0);
            assert_eq!(
                registration.disabled_reason.as_deref(),
                [None, None, Some("health")][index]
            );
        }
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn count_public_battlesnakes_excludes_private(pool: PgPool) -> cja::Result<()> {
        let owner = create_user(&pool, "count-owner").await?;
        create_snake(&pool, owner, "Alpha", Visibility::Public).await?;
        create_snake(&pool, owner, "Beta", Visibility::Public).await?;
        create_snake(&pool, owner, "Hidden", Visibility::Private).await?;

        let query = PublicBattlesnakeQuery {
            selectable_only: false,
            search: "",
            excluded_owner_id: None,
            page: 0,
            per_page: 50,
        };
        assert_eq!(count_public_battlesnakes(&pool, &query).await?, 2);

        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn paginated_public_battlesnakes_exclude_private_and_join_owner(
        pool: PgPool,
    ) -> cja::Result<()> {
        let first_owner = create_user(&pool, "first-owner").await?;
        let second_owner = create_user(&pool, "second-owner").await?;

        create_snake(&pool, first_owner, "Anaconda", Visibility::Public).await?;
        create_snake(&pool, second_owner, "Boa", Visibility::Public).await?;
        create_snake(&pool, second_owner, "Secret", Visibility::Private).await?;

        let query = PublicBattlesnakeQuery {
            selectable_only: false,
            search: "",
            excluded_owner_id: None,
            page: 0,
            per_page: 50,
        };
        let snakes = get_public_battlesnakes_paginated(&pool, &query).await?;

        let listed: Vec<(&str, &str)> = snakes
            .iter()
            .map(|s| (s.name.as_str(), s.owner_login.as_str()))
            .collect();
        assert_eq!(
            listed,
            vec![("Anaconda", "first-owner"), ("Boa", "second-owner")]
        );

        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn paginated_public_battlesnakes_honor_page_boundaries(pool: PgPool) -> cja::Result<()> {
        let owner = create_user(&pool, "page-owner").await?;
        for i in 0..5 {
            create_snake(&pool, owner, &format!("Snake {i:02}"), Visibility::Public).await?;
        }

        let page = |page| PublicBattlesnakeQuery {
            selectable_only: false,
            search: "",
            excluded_owner_id: None,
            page,
            per_page: 2,
        };
        let first = get_public_battlesnakes_paginated(&pool, &page(0)).await?;
        let second = get_public_battlesnakes_paginated(&pool, &page(1)).await?;
        let third = get_public_battlesnakes_paginated(&pool, &page(2)).await?;

        let names = |snakes: &[PublicBattlesnakeListItem]| {
            snakes.iter().map(|s| s.name.clone()).collect::<Vec<_>>()
        };
        assert_eq!(names(&first), vec!["Snake 00", "Snake 01"]);
        assert_eq!(names(&second), vec!["Snake 02", "Snake 03"]);
        assert_eq!(names(&third), vec!["Snake 04"]);

        // Past the final page there is simply nothing left.
        assert!(
            get_public_battlesnakes_paginated(&pool, &page(3))
                .await?
                .is_empty()
        );

        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn public_query_searches_name_and_owner_and_excludes_owner(
        pool: PgPool,
    ) -> cja::Result<()> {
        let excluded = create_user(&pool, "excluded-owner").await?;
        let included = create_user(&pool, "NeedleOwner").await?;
        create_snake(&pool, excluded, "Needle Snake", Visibility::Public).await?;
        create_snake(&pool, included, "Ordinary", Visibility::Public).await?;
        create_snake(&pool, included, "Needle Hidden", Visibility::Private).await?;

        let query = PublicBattlesnakeQuery {
            selectable_only: false,
            search: "needle",
            excluded_owner_id: Some(excluded),
            page: 0,
            per_page: 10,
        };
        assert_eq!(count_public_battlesnakes(&pool, &query).await?, 1);
        let snakes = get_public_battlesnakes_paginated(&pool, &query).await?;
        assert_eq!(snakes.len(), 1);
        assert_eq!(snakes[0].name, "Ordinary");
        assert_eq!(snakes[0].owner_login, "NeedleOwner");

        let literal = PublicBattlesnakeQuery {
            selectable_only: false,
            search: "%_",
            excluded_owner_id: None,
            page: 0,
            per_page: 10,
        };
        assert_eq!(count_public_battlesnakes(&pool, &literal).await?, 0);
        Ok(())
    }

    async fn create_leaderboard_entry(
        pool: &PgPool,
        leaderboard_id: Uuid,
        battlesnake_id: Uuid,
    ) -> cja::Result<Uuid> {
        let entry = sqlx::query_scalar!(
            "INSERT INTO leaderboard_entries (leaderboard_id, season_id, battlesnake_id)
             VALUES ($1, (SELECT season_id FROM leaderboard_seasons WHERE leaderboard_id = $1), $2)
             RETURNING leaderboard_entry_id",
            leaderboard_id,
            battlesnake_id
        )
        .fetch_one(pool)
        .await?;
        crate::routes::test_support::register_snake_entries(pool, battlesnake_id).await;
        Ok(entry)
    }

    async fn create_finished_game(pool: &PgPool) -> cja::Result<Uuid> {
        Ok(sqlx::query_scalar!(
            "INSERT INTO games (board_size, game_type, status)
             VALUES ('11x11', 'Standard', 'finished')
             RETURNING game_id"
        )
        .fetch_one(pool)
        .await?)
    }

    async fn create_tournament_in(pool: &PgPool, owner: Uuid, status: &str) -> cja::Result<Uuid> {
        Ok(sqlx::query_scalar!(
            "INSERT INTO tournaments (name, user_id, status)
             VALUES ('Delete Test', $1, $2)
             RETURNING tournament_id",
            owner,
            status
        )
        .fetch_one(pool)
        .await?)
    }

    async fn register(
        pool: &PgPool,
        tournament_id: Uuid,
        battlesnake_id: Uuid,
        user_id: Uuid,
        seed: i32,
    ) -> cja::Result<()> {
        crate::models::tournament::create_registration(
            pool,
            tournament_id,
            battlesnake_id,
            user_id,
            seed,
        )
        .await?;
        Ok(())
    }

    /// Membership state of the registration behind a fixture entry.
    async fn registration_state(
        pool: &PgPool,
        entry_id: Uuid,
    ) -> cja::Result<(bool, Option<String>)> {
        let row = sqlx::query!(
            "SELECT r.disabled_at IS NOT NULL AS \"disabled!\", r.disabled_reason
             FROM leaderboard_registrations r
             JOIN leaderboard_entries le
               ON le.leaderboard_id = r.leaderboard_id AND le.battlesnake_id = r.battlesnake_id
             WHERE le.leaderboard_entry_id = $1",
            entry_id
        )
        .fetch_one(pool)
        .await?;
        Ok((row.disabled, row.disabled_reason))
    }

    // Regression: deleting a snake that had played a leaderboard game used to
    // 500 on game_battlesnakes_snake_or_entry_required. Soft delete keeps every
    // game row, so other players' results (including who won) are untouched.
    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn delete_battlesnake_keeps_leaderboard_and_casual_game_history(
        pool: PgPool,
    ) -> cja::Result<()> {
        use crate::models::game::{add_battlesnake_to_game, add_leaderboard_entry_to_game};
        use crate::models::game_battlesnake::{AddBattlesnakeToGame, get_battlesnakes_by_game_id};

        let owner = create_user(&pool, "delete-owner").await?;
        let rival_owner = create_user(&pool, "rival-owner").await?;
        let doomed = create_snake(&pool, owner, "Doomed", Visibility::Public).await?;
        let rival = create_snake(&pool, rival_owner, "Rival", Visibility::Public).await?;

        let leaderboard_id = sqlx::query_scalar!(
            "INSERT INTO leaderboards (name) VALUES ('Delete Test') RETURNING leaderboard_id"
        )
        .fetch_one(&pool)
        .await?;
        let doomed_entry = create_leaderboard_entry(&pool, leaderboard_id, doomed).await?;
        let rival_entry = create_leaderboard_entry(&pool, leaderboard_id, rival).await?;

        let leaderboard_game = create_finished_game(&pool).await?;
        let casual_game = create_finished_game(&pool).await?;
        for entry_id in [doomed_entry, rival_entry] {
            add_leaderboard_entry_to_game(&pool, leaderboard_game, entry_id).await?;
        }
        for battlesnake_id in [doomed, rival] {
            add_battlesnake_to_game(&pool, casual_game, AddBattlesnakeToGame { battlesnake_id })
                .await?;
        }
        // The soon-to-be-deleted snake won both games.
        sqlx::query!(
            "UPDATE game_battlesnakes gb
             SET placement = CASE WHEN COALESCE(
                 gb.battlesnake_id,
                 (SELECT le.battlesnake_id FROM leaderboard_entries le
                  WHERE le.leaderboard_entry_id = gb.leaderboard_entry_id)
             ) = $1 THEN 1 ELSE 2 END",
            doomed
        )
        .execute(&pool)
        .await?;

        assert_eq!(
            delete_battlesnake(&pool, doomed, owner).await?,
            DeleteBattlesnakeOutcome::Deleted
        );

        for game_id in [leaderboard_game, casual_game] {
            let results: Vec<(Uuid, Option<i32>)> = get_battlesnakes_by_game_id(&pool, game_id)
                .await?
                .into_iter()
                .map(|gb| (gb.battlesnake_id, gb.placement))
                .collect();
            assert_eq!(results, vec![(doomed, Some(1)), (rival, Some(2))]);
        }

        assert!(get_battlesnake_by_id(&pool, doomed).await?.is_none());
        assert_eq!(
            get_deleted_battlesnake_name(&pool, doomed)
                .await?
                .as_deref(),
            Some("Doomed")
        );
        assert_eq!(get_deleted_battlesnake_name(&pool, rival).await?, None);

        // Out of matchmaking and the rankings; the rival is unaffected.
        assert_eq!(
            registration_state(&pool, doomed_entry).await?,
            (true, Some(DISABLED_REASON_DELETED.to_string()))
        );
        assert_eq!(registration_state(&pool, rival_entry).await?, (false, None));

        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn deleted_battlesnake_is_hidden_from_active_queries(pool: PgPool) -> cja::Result<()> {
        let owner = create_user(&pool, "hidden-owner").await?;
        let other = create_user(&pool, "hidden-other").await?;
        let live = create_snake(&pool, owner, "Live", Visibility::Public).await?;
        let gone = create_snake(&pool, owner, "Gone", Visibility::Public).await?;
        assert_eq!(
            delete_battlesnake(&pool, gone, owner).await?,
            DeleteBattlesnakeOutcome::Deleted
        );

        let ids = |snakes: Vec<Battlesnake>| {
            snakes
                .into_iter()
                .map(|s| s.battlesnake_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(get_battlesnakes_by_user_id(&pool, owner).await?),
            vec![live]
        );
        assert_eq!(ids(get_public_battlesnakes(&pool).await?), vec![live]);
        assert_eq!(
            ids(get_available_battlesnakes(&pool, other).await?),
            vec![live]
        );

        let query = PublicBattlesnakeQuery {
            selectable_only: false,
            search: "",
            excluded_owner_id: None,
            page: 0,
            per_page: 50,
        };
        assert_eq!(count_public_battlesnakes(&pool, &query).await?, 1);
        assert_eq!(
            get_public_battlesnakes_paginated(&pool, &query)
                .await?
                .len(),
            1
        );

        assert_eq!(
            eligible_battlesnake_ids(&pool, owner, &[live, gone]).await?,
            HashSet::from([live])
        );
        let mut conn = pool.acquire().await?;
        assert_eq!(
            lock_eligible_battlesnake_ids(&mut conn, owner, &[live, gone]).await?,
            HashSet::from([live])
        );
        drop(conn);

        assert!(!belongs_to_user(&pool, gone, owner).await?);
        assert!(
            update_battlesnake(
                &pool,
                gone,
                owner,
                UpdateBattlesnake {
                    engine_region: None,
                    name: "Revived".to_string(),
                    url: "http://localhost:8000".to_string(),
                    visibility: Visibility::Public,
                },
            )
            .await
            .is_err()
        );

        // Deleting twice is a not-found, not a second delete.
        assert_eq!(
            delete_battlesnake(&pool, gone, owner).await?,
            DeleteBattlesnakeOutcome::NotFound
        );
        // Only the owner can delete.
        assert_eq!(
            delete_battlesnake(&pool, live, other).await?,
            DeleteBattlesnakeOutcome::NotFound
        );

        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn deleted_battlesnake_name_can_be_reused(pool: PgPool) -> cja::Result<()> {
        let owner = create_user(&pool, "reuse-owner").await?;
        let first = create_snake(&pool, owner, "Reuse", Visibility::Public).await?;
        delete_battlesnake(&pool, first, owner).await?;

        let data = CreateBattlesnake {
            name: "Reuse".to_string(),
            url: "http://localhost:8000".to_string(),
            visibility: Visibility::Public,
            engine_region: EngineRegion::UsWest1,
        };
        let second = create_battlesnake(&pool, owner, data.clone()).await?;
        assert_ne!(second.battlesnake_id, first);

        // Live snakes still can't share a name.
        let err = create_battlesnake(&pool, owner, data).await.unwrap_err();
        assert!(
            err.to_string().contains("already have a battlesnake named"),
            "{err}"
        );

        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn delete_refuses_active_tournaments_and_withdraws_from_unopened_ones(
        pool: PgPool,
    ) -> cja::Result<()> {
        let owner = create_user(&pool, "tourney-owner").await?;
        let other = create_user(&pool, "tourney-other").await?;
        let doomed = create_snake(&pool, owner, "Doomed", Visibility::Public).await?;
        let a = create_snake(&pool, other, "A", Visibility::Public).await?;
        let b = create_snake(&pool, other, "B", Visibility::Public).await?;

        // Open for registration: refused, nothing changes.
        let open = create_tournament_in(&pool, other, "registration").await?;
        register(&pool, open, doomed, owner, 1).await?;
        assert_eq!(
            delete_battlesnake(&pool, doomed, owner).await?,
            DeleteBattlesnakeOutcome::InActiveTournament
        );
        assert!(get_battlesnake_by_id(&pool, doomed).await?.is_some());

        sqlx::query!(
            "UPDATE tournaments SET status = 'completed' WHERE tournament_id = $1",
            open
        )
        .execute(&pool)
        .await?;

        // Not opened yet: withdrawn, and the remaining seeds close the gap.
        let draft = create_tournament_in(&pool, other, "created").await?;
        register(&pool, draft, a, other, 1).await?;
        register(&pool, draft, doomed, owner, 2).await?;
        register(&pool, draft, b, other, 3).await?;
        assert_eq!(
            delete_battlesnake(&pool, doomed, owner).await?,
            DeleteBattlesnakeOutcome::Deleted
        );

        let seeds = sqlx::query!(
            "SELECT battlesnake_id, seed FROM tournament_registrations
             WHERE tournament_id = $1 ORDER BY seed",
            draft
        )
        .fetch_all(&pool)
        .await?
        .into_iter()
        .map(|r| (r.battlesnake_id, r.seed))
        .collect::<Vec<_>>();
        assert_eq!(seeds, vec![(a, 1), (b, 2)]);

        // The finished tournament keeps its history.
        let kept = sqlx::query_scalar!(
            "SELECT COUNT(*) AS \"count!\" FROM tournament_registrations
             WHERE tournament_id = $1 AND battlesnake_id = $2",
            open,
            doomed
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(kept, 1);

        // And a deleted snake can't be registered anywhere.
        let later = create_tournament_in(&pool, other, "registration").await?;
        assert!(register(&pool, later, doomed, owner, 1).await.is_err());

        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn retire_refuses_active_tournaments_and_withdraws_created_registrations(
        pool: PgPool,
    ) -> cja::Result<()> {
        let owner = create_user(&pool, "retire-tournament-owner").await?;
        let other = create_user(&pool, "retire-tournament-other").await?;
        let snake = create_snake(&pool, owner, "Retiring", Visibility::Public).await?;
        let first = create_snake(&pool, other, "First", Visibility::Public).await?;
        let last = create_snake(&pool, other, "Last", Visibility::Public).await?;
        let open = create_tournament_in(&pool, other, "registration").await?;
        register(&pool, open, snake, owner, 1).await?;
        assert_eq!(
            retire_battlesnake(&pool, snake, owner).await?,
            RetireBattlesnakeOutcome::InActiveTournament
        );
        assert!(
            get_battlesnake_by_id(&pool, snake)
                .await?
                .unwrap()
                .retired_at
                .is_none()
        );
        sqlx::query("UPDATE tournaments SET status = 'completed' WHERE tournament_id = $1")
            .bind(open)
            .execute(&pool)
            .await?;

        let draft = create_tournament_in(&pool, other, "created").await?;
        register(&pool, draft, first, other, 1).await?;
        register(&pool, draft, snake, owner, 2).await?;
        register(&pool, draft, last, other, 3).await?;
        assert_eq!(
            retire_battlesnake(&pool, snake, owner).await?,
            RetireBattlesnakeOutcome::Retired {
                withdrawn_registrations: 1
            }
        );
        let seeds: Vec<(Uuid, i32)> = sqlx::query_as(
            "SELECT battlesnake_id, seed FROM tournament_registrations WHERE tournament_id = $1 ORDER BY seed",
        )
        .bind(draft)
        .fetch_all(&pool)
        .await?;
        assert_eq!(seeds, vec![(first, 1), (last, 2)]);
        let history_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tournament_registrations WHERE tournament_id = $1 AND battlesnake_id = $2",
        )
        .bind(open)
        .bind(snake)
        .fetch_one(&pool)
        .await?;
        assert_eq!(history_count, 1);
        let later = create_tournament_in(&pool, other, "registration").await?;
        assert!(register(&pool, later, snake, owner, 1).await.is_err());
        assert_eq!(
            unretire_battlesnake(&pool, snake, owner).await?,
            UnretireBattlesnakeOutcome::Unretired
        );
        register(&pool, later, snake, owner, 1).await?;
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn deleted_snake_leaderboard_entry_cannot_be_resumed(pool: PgPool) -> cja::Result<()> {
        let owner = create_user(&pool, "resume-owner").await?;
        let doomed = create_snake(&pool, owner, "Doomed", Visibility::Public).await?;
        let leaderboard_id = sqlx::query_scalar!(
            "INSERT INTO leaderboards (name) VALUES ('Resume Test') RETURNING leaderboard_id"
        )
        .fetch_one(&pool)
        .await?;
        let entry = create_leaderboard_entry(&pool, leaderboard_id, doomed).await?;
        delete_battlesnake(&pool, doomed, owner).await?;

        crate::models::leaderboard_registration::set_registration_disabled(
            &pool,
            leaderboard_id,
            doomed,
            None,
        )
        .await?;

        assert_eq!(
            registration_state(&pool, entry).await?,
            (true, Some(DISABLED_REASON_DELETED.to_string()))
        );

        Ok(())
    }

    async fn create_hosting_client(
        pool: &PgPool,
        name: &str,
        domains: &[&str],
    ) -> cja::Result<Uuid> {
        let created = crate::models::oauth::create_client(
            pool,
            crate::models::oauth::CreateOauthClientInput {
                name: name.to_string(),
                logo_url: None,
                homepage_url: None,
                onboarding_url: Some("https://partner.example/start".to_string()),
                description: None,
                kind: crate::models::oauth::OauthClientKind::HostingProvider,
                redirect_uris: vec!["https://partner.example/cb".to_string()],
                hosting_domains: domains.iter().map(|d| d.to_string()).collect(),
            },
        )
        .await?;
        Ok(created.client.id)
    }

    async fn snake_with_url(
        pool: &PgPool,
        user_id: Uuid,
        name: &str,
        url: &str,
    ) -> cja::Result<Uuid> {
        let row = sqlx::query!(
            "INSERT INTO battlesnakes (user_id, name, url) VALUES ($1, $2, $3) RETURNING battlesnake_id",
            user_id,
            name,
            url
        )
        .fetch_one(pool)
        .await?;
        Ok(row.battlesnake_id)
    }

    async fn hosted_by(pool: &PgPool, snake_id: Uuid) -> cja::Result<Option<Uuid>> {
        let mark = sqlx::query_scalar!(
            "SELECT hosted_by_oauth_client_id FROM battlesnakes WHERE battlesnake_id = $1",
            snake_id
        )
        .fetch_one(pool)
        .await?;
        Ok(mark)
    }

    async fn update_url(
        pool: &PgPool,
        snake_id: Uuid,
        user_id: Uuid,
        url: &str,
    ) -> cja::Result<()> {
        update_battlesnake(
            pool,
            snake_id,
            user_id,
            UpdateBattlesnake {
                name: "Hosting Case".to_string(),
                url: url.to_string(),
                visibility: Visibility::Private,
                engine_region: None,
            },
        )
        .await?;
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn hosting_mark_follows_url_updates(pool: PgPool) -> cja::Result<()> {
        let owner = create_user(&pool, "hosting-owner").await?;
        let client = create_hosting_client(&pool, "Softmax Host", &["softmax.com"]).await?;

        // Marked snake on-domain.
        let snake = snake_with_url(&pool, owner, "Hosting Case", "https://softmax.com/s").await?;
        assert_eq!(
            mark_hosted_by(&pool, snake, owner, client, "https://softmax.com/s").await?,
            MarkHostingOutcome::Marked
        );

        // (a) URL change to another subdomain of the same client: kept.
        update_url(&pool, snake, owner, "https://api.softmax.com/s").await?;
        assert_eq!(hosted_by(&pool, snake).await?, Some(client));

        // (c) lookalike `softmax.com.evil.io`: cleared — pins the SQL
        // right() twin to the Rust label-boundary rule.
        update_url(&pool, snake, owner, "https://softmax.com.evil.io/s").await?;
        assert_eq!(hosted_by(&pool, snake).await?, None);

        // Re-mark, then (f) userinfo trick `https://softmax.com@evil.io/s`
        // (host is evil.io): cleared.
        update_url(&pool, snake, owner, "https://softmax.com/s").await?;
        assert_eq!(
            mark_hosted_by(&pool, snake, owner, client, "https://softmax.com/s").await?,
            MarkHostingOutcome::Marked
        );
        update_url(&pool, snake, owner, "https://softmax.com@evil.io/s").await?;
        assert_eq!(hosted_by(&pool, snake).await?, None);

        // Re-mark, then (g) trailing-dot host `softmax.com.`: cleared
        // (deliberately NOT normalized anywhere).
        update_url(&pool, snake, owner, "https://softmax.com/s").await?;
        assert_eq!(
            mark_hosted_by(&pool, snake, owner, client, "https://softmax.com/s").await?,
            MarkHostingOutcome::Marked
        );
        update_url(&pool, snake, owner, "https://softmax.com./s").await?;
        assert_eq!(hosted_by(&pool, snake).await?, None);

        // Re-mark, then (b) plain off-domain host: cleared.
        update_url(&pool, snake, owner, "https://softmax.com/s").await?;
        assert_eq!(
            mark_hosted_by(&pool, snake, owner, client, "https://softmax.com/s").await?,
            MarkHostingOutcome::Marked
        );
        update_url(&pool, snake, owner, "https://elsewhere.example/s").await?;
        assert_eq!(hosted_by(&pool, snake).await?, None);

        // (d) an unmarked snake stays unmarked through a URL update.
        update_url(&pool, snake, owner, "https://api.softmax.com/s").await?;
        assert_eq!(hosted_by(&pool, snake).await?, None);

        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn hosting_mark_kept_on_same_url_and_name_only_edit(pool: PgPool) -> cja::Result<()> {
        let owner = create_user(&pool, "hosting-owner-2").await?;
        let client = create_hosting_client(&pool, "Softmax Host 2", &["softmax.com"]).await?;
        let snake = snake_with_url(&pool, owner, "Hosting Case 2", "https://softmax.com/s").await?;
        assert_eq!(
            mark_hosted_by(&pool, snake, owner, client, "https://softmax.com/s").await?,
            MarkHostingOutcome::Marked
        );

        // Resubmitting the SAME URL (what today's forms always do): kept.
        update_url(&pool, snake, owner, "https://softmax.com/s").await?;
        assert_eq!(hosted_by(&pool, snake).await?, Some(client));

        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn mark_refuses_when_url_changed_since_check(pool: PgPool) -> cja::Result<()> {
        let owner = create_user(&pool, "hosting-owner-3").await?;
        let client = create_hosting_client(&pool, "Softmax Host 3", &["softmax.com"]).await?;
        // Snake stored OFF-domain; the caller domain-checked a different
        // URL — the deterministic pin of the EvalPlanQual race guard.
        let snake = snake_with_url(
            &pool,
            owner,
            "Hosting Case 3",
            "https://elsewhere.example/s",
        )
        .await?;
        assert_eq!(
            mark_hosted_by(&pool, snake, owner, client, "https://softmax.com/s").await?,
            MarkHostingOutcome::UrlChanged
        );
        assert_eq!(hosted_by(&pool, snake).await?, None);

        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn mark_hosting_outcomes_for_missing_other_owner_and_conflict(
        pool: PgPool,
    ) -> cja::Result<()> {
        let owner = create_user(&pool, "hosting-owner-4").await?;
        let stranger = create_user(&pool, "hosting-owner-5").await?;
        let client_a = create_hosting_client(&pool, "Host A", &["a.example"]).await?;
        let client_b = create_hosting_client(&pool, "Host B", &["b.example"]).await?;

        // Unknown snake.
        assert_eq!(
            mark_hosted_by(
                &pool,
                Uuid::new_v4(),
                owner,
                client_a,
                "https://a.example/s"
            )
            .await?,
            MarkHostingOutcome::NotFound
        );
        // Another user's snake: indistinguishable from missing.
        let foreign =
            snake_with_url(&pool, stranger, "Hosting Foreign", "https://a.example/s").await?;
        assert_eq!(
            mark_hosted_by(&pool, foreign, owner, client_a, "https://a.example/s").await?,
            MarkHostingOutcome::NotFound
        );

        // Another client holds the mark: AlreadyHosted; same client re-mark
        // is idempotent Marked.
        let snake = snake_with_url(&pool, owner, "Hosting Case 4", "https://a.example/s").await?;
        assert_eq!(
            mark_hosted_by(&pool, snake, owner, client_a, "https://a.example/s").await?,
            MarkHostingOutcome::Marked
        );
        assert_eq!(
            mark_hosted_by(&pool, snake, owner, client_b, "https://a.example/s").await?,
            MarkHostingOutcome::AlreadyHosted
        );
        assert_eq!(hosted_by(&pool, snake).await?, Some(client_a));
        assert_eq!(
            mark_hosted_by(&pool, snake, owner, client_a, "https://a.example/s").await?,
            MarkHostingOutcome::Marked
        );
        assert_eq!(hosted_by(&pool, snake).await?, Some(client_a));

        Ok(())
    }

    /// `n` snakes for `owner`, named `{prefix}-0`, `{prefix}-1`, ...
    async fn create_snakes(
        pool: &PgPool,
        owner: Uuid,
        prefix: &str,
        n: usize,
    ) -> cja::Result<Vec<Uuid>> {
        let mut ids = Vec::with_capacity(n);
        for i in 0..n {
            ids.push(
                create_snake(pool, owner, &format!("{prefix}-{i}"), Visibility::Public).await?,
            );
        }
        Ok(ids)
    }

    async fn feature_all(pool: &PgPool, owner: Uuid, snakes: &[Uuid]) -> cja::Result<()> {
        for snake in snakes {
            assert_eq!(
                feature_battlesnake(pool, *snake, owner).await?,
                FeatureBattlesnakeOutcome::Featured
            );
        }
        Ok(())
    }

    async fn stored_featured_at(
        pool: &PgPool,
        snake: Uuid,
    ) -> cja::Result<Option<chrono::DateTime<chrono::Utc>>> {
        Ok(
            sqlx::query_scalar("SELECT featured_at FROM battlesnakes WHERE battlesnake_id = $1")
                .bind(snake)
                .fetch_one(pool)
                .await?,
        )
    }

    /// Wait until `expected` statements starting with `prefix` are blocked on a
    /// lock in this database.
    async fn wait_for_lock_waiters(pool: &PgPool, prefix: &str, expected: i64) -> cja::Result<()> {
        let wait = async {
            loop {
                let waiting: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*)::bigint FROM pg_stat_activity WHERE query LIKE $1 AND wait_event_type = 'Lock' AND datname = current_database()",
                )
                .bind(format!("{prefix}%"))
                .fetch_one(pool)
                .await?;
                if waiting == expected {
                    break Ok::<(), cja::color_eyre::Report>(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(15), wait).await?
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn concurrent_features_respect_the_limit(pool: PgPool) -> cja::Result<()> {
        let owner = create_user(&pool, "feature-race").await?;
        let snakes = create_snakes(&pool, owner, "race", 4).await?;
        feature_all(&pool, owner, &snakes[..2]).await?;

        let mut blocker = pool.begin().await?;
        sqlx::query("SELECT user_id FROM users WHERE user_id = $1 FOR NO KEY UPDATE")
            .bind(owner)
            .fetch_one(&mut *blocker)
            .await?;
        let [first, second] = [snakes[2], snakes[3]].map(|snake| {
            let pool = pool.clone();
            tokio::spawn(async move { feature_battlesnake(&pool, snake, owner).await })
        });
        wait_for_lock_waiters(
            &pool,
            "SELECT user_id FROM users WHERE user_id = $1 FOR NO KEY UPDATE",
            2,
        )
        .await?;
        blocker.commit().await?;

        let limit = std::time::Duration::from_secs(15);
        let outcomes = [
            tokio::time::timeout(limit, first).await???,
            tokio::time::timeout(limit, second).await???,
        ];
        for wanted in [
            FeatureBattlesnakeOutcome::Featured,
            FeatureBattlesnakeOutcome::LimitReached,
        ] {
            assert_eq!(
                outcomes.iter().filter(|got| **got == wanted).count(),
                1,
                "{outcomes:?}"
            );
        }
        assert_eq!(get_featured_battlesnake_ids(&pool, owner).await?.len(), 3);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn feature_racing_a_delete_is_not_found(pool: PgPool) -> cja::Result<()> {
        let owner = create_user(&pool, "feature-delete-race").await?;
        let snakes = create_snakes(&pool, owner, "delete-race", 4).await?;
        let doomed = snakes[0];

        // While this is open the test must not wait on a lock the add holds.
        let mut blocker = pool.begin().await?;
        sqlx::query("UPDATE battlesnakes SET deleted_at = NOW() WHERE battlesnake_id = $1")
            .bind(doomed)
            .execute(&mut *blocker)
            .await?;
        let add = {
            let pool = pool.clone();
            tokio::spawn(async move { feature_battlesnake(&pool, doomed, owner).await })
        };
        wait_for_lock_waiters(&pool, "SELECT featured_at FROM battlesnakes", 1).await?;
        blocker.commit().await?;

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(15), add).await???;
        assert_eq!(outcome, FeatureBattlesnakeOutcome::NotFound);
        assert_eq!(stored_featured_at(&pool, doomed).await?, None);
        feature_all(&pool, owner, &snakes[1..]).await?;
        assert_eq!(
            get_featured_battlesnake_ids(&pool, owner).await?,
            snakes[1..]
        );
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn featured_order_is_add_order(pool: PgPool) -> cja::Result<()> {
        let owner = create_user(&pool, "feature-order").await?;
        let snakes = create_snakes(&pool, owner, "order", 4).await?;
        let (a, b, c, spare) = (snakes[0], snakes[1], snakes[2], snakes[3]);
        assert!(get_featured_battlesnake_ids(&pool, owner).await?.is_empty());
        feature_all(&pool, owner, &[c, a]).await?;
        assert_eq!(
            feature_battlesnake(&pool, c, owner).await?,
            FeatureBattlesnakeOutcome::AlreadyFeatured
        );
        feature_all(&pool, owner, &[b]).await?;
        assert_eq!(get_featured_battlesnake_ids(&pool, owner).await?, [c, a, b]);

        // At the limit, a repeat is still a harmless no-op, not a refusal.
        assert_eq!(
            feature_battlesnake(&pool, a, owner).await?,
            FeatureBattlesnakeOutcome::AlreadyFeatured
        );
        assert_eq!(
            feature_battlesnake(&pool, spare, owner).await?,
            FeatureBattlesnakeOutcome::LimitReached
        );
        assert_eq!(
            unfeature_battlesnake(&pool, spare, owner).await?,
            UnfeatureBattlesnakeOutcome::NotFeatured
        );
        assert_eq!(get_featured_battlesnake_ids(&pool, owner).await?, [c, a, b]);

        // Removing and adding again puts a snake last.
        assert_eq!(
            unfeature_battlesnake(&pool, c, owner).await?,
            UnfeatureBattlesnakeOutcome::Unfeatured
        );
        assert_eq!(get_featured_battlesnake_ids(&pool, owner).await?, [a, b]);
        feature_all(&pool, owner, &[c]).await?;
        assert_eq!(get_featured_battlesnake_ids(&pool, owner).await?, [a, b, c]);

        // The clock moved back an hour after the first pick.
        let owner = create_user(&pool, "feature-clock").await?;
        let snakes = create_snakes(&pool, owner, "clock", 3).await?;
        let (x, y, z) = (snakes[0], snakes[1], snakes[2]);
        feature_all(&pool, owner, &[z]).await?;
        sqlx::query(
            "UPDATE battlesnakes SET featured_at = NOW() + interval '1 hour' WHERE battlesnake_id = $1",
        )
        .bind(z)
        .execute(&pool)
        .await?;
        feature_all(&pool, owner, &[y, x]).await?;
        assert_eq!(get_featured_battlesnake_ids(&pool, owner).await?, [z, y, x]);
        let (at_z, at_y, at_x) = (
            stored_featured_at(&pool, z).await?,
            stored_featured_at(&pool, y).await?,
            stored_featured_at(&pool, x).await?,
        );
        assert!(at_z < at_y && at_y < at_x, "{at_z:?} {at_y:?} {at_x:?}");
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn deleted_featured_snake_frees_its_slot(pool: PgPool) -> cja::Result<()> {
        for raw_delete in [false, true] {
            let owner = create_user(&pool, &format!("feature-slot-{raw_delete}")).await?;
            let snakes = create_snakes(&pool, owner, "slot", 4).await?;
            feature_all(&pool, owner, &snakes[..3]).await?;
            assert_eq!(
                feature_battlesnake(&pool, snakes[3], owner).await?,
                FeatureBattlesnakeOutcome::LimitReached
            );
            if raw_delete {
                // Leaves featured_at set, so only the read filter frees the slot.
                sqlx::query("UPDATE battlesnakes SET deleted_at = NOW() WHERE battlesnake_id = $1")
                    .bind(snakes[1])
                    .execute(&pool)
                    .await?;
            } else {
                assert_eq!(
                    delete_battlesnake(&pool, snakes[1], owner).await?,
                    DeleteBattlesnakeOutcome::Deleted
                );
            }
            assert_eq!(
                stored_featured_at(&pool, snakes[1]).await?.is_some(),
                raw_delete
            );
            assert_eq!(
                get_featured_battlesnake_ids(&pool, owner).await?,
                [snakes[0], snakes[2]]
            );
            feature_all(&pool, owner, &snakes[3..]).await?;
            assert_eq!(
                get_featured_battlesnake_ids(&pool, owner).await?,
                [snakes[0], snakes[2], snakes[3]]
            );
        }
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn retired_snake_stays_featured(pool: PgPool) -> cja::Result<()> {
        let owner = create_user(&pool, "feature-retire").await?;
        let snakes = create_snakes(&pool, owner, "retire", 2).await?;
        feature_all(&pool, owner, &snakes[..1]).await?;
        for snake in &snakes {
            assert_eq!(
                retire_battlesnake(&pool, *snake, owner).await?,
                RetireBattlesnakeOutcome::Retired {
                    withdrawn_registrations: 0
                }
            );
        }
        assert_eq!(
            get_featured_battlesnake_ids(&pool, owner).await?,
            snakes[..1]
        );
        // A snake that is already retired can be added too.
        feature_all(&pool, owner, &snakes[1..]).await?;
        assert_eq!(
            unretire_battlesnake(&pool, snakes[0], owner).await?,
            UnretireBattlesnakeOutcome::Unretired
        );
        assert_eq!(get_featured_battlesnake_ids(&pool, owner).await?, snakes);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn limit_is_per_owner_and_only_owners_can_feature(pool: PgPool) -> cja::Result<()> {
        let owner = create_user(&pool, "feature-owner").await?;
        let other = create_user(&pool, "feature-other").await?;
        let mine = create_snakes(&pool, owner, "mine", 4).await?;
        let theirs = create_snakes(&pool, other, "theirs", 3).await?;
        feature_all(&pool, owner, &mine[..3]).await?;
        assert_eq!(
            feature_battlesnake(&pool, mine[3], owner).await?,
            FeatureBattlesnakeOutcome::LimitReached
        );
        // The first owner being full doesn't count against the second.
        feature_all(&pool, other, &theirs).await?;

        let deleted = create_snake(&pool, owner, "gone", Visibility::Public).await?;
        assert_eq!(
            delete_battlesnake(&pool, deleted, owner).await?,
            DeleteBattlesnakeOutcome::Deleted
        );
        for snake in [theirs[0], Uuid::new_v4(), deleted] {
            assert_eq!(
                feature_battlesnake(&pool, snake, owner).await?,
                FeatureBattlesnakeOutcome::NotFound
            );
            assert_eq!(
                unfeature_battlesnake(&pool, snake, owner).await?,
                UnfeatureBattlesnakeOutcome::NotFound
            );
        }
        assert_eq!(
            feature_battlesnake(&pool, mine[3], Uuid::new_v4()).await?,
            FeatureBattlesnakeOutcome::NotFound
        );
        assert_eq!(get_featured_battlesnake_ids(&pool, owner).await?, mine[..3]);
        assert_eq!(get_featured_battlesnake_ids(&pool, other).await?, theirs);
        Ok(())
    }

    #[sqlx::test(migrator = "arena::MIGRATOR")]
    async fn featured_state_stays_out_of_the_serialized_snake(pool: PgPool) -> cja::Result<()> {
        let owner = create_user(&pool, "feature-api").await?;
        let snakes = create_snakes(&pool, owner, "api", 1).await?;
        feature_all(&pool, owner, &snakes).await?;
        let snake = get_battlesnake_by_id(&pool, snakes[0])
            .await?
            .expect("live snake");
        let json = serde_json::to_value(&snake)?;
        let keys: Vec<&String> = json.as_object().expect("an object").keys().collect();
        assert!(keys.iter().any(|key| *key == "retired_at"), "{keys:?}");
        assert!(!keys.iter().any(|key| key.contains("featured")), "{keys:?}");
        Ok(())
    }
}
