//! Reconstruct the serving schema independently of both embedded migrators.
use sha2::{Digest, Sha384};
use sqlx::{
    PgPool,
    migrate::{MigrateError, Migrator},
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
    sync::LazyLock,
    time::Duration,
};

const RENAME: i64 = 20_250_413_180_000;
const ADD: i64 = 20_250_413_182_934;
const DROP: i64 = 20_250_414_000_000;
const BRIDGE: [i64; 3] = [RENAME, ADD, DROP];
const POST: [i64; 16] = [
    20_261_220_190_000,
    20_261_222_000_100,
    20_261_222_000_101,
    20_261_222_000_102,
    20_261_228_000_100,
    20_261_228_000_101,
    20_261_228_000_102,
    20_261_229_120_000,
    20_270_104_120_000,
    20_270_107_120_000,
    20_270_107_120_001,
    20_270_107_120_002,
    20_270_108_120_000,
    20_270_109_120_000,
    20_270_110_120_000,
    20_270_111_120_000,
];
const LANGUAGE_TAGS: i64 = 20_261_227_000_000;
const PRIMARY: &str = "update_sessions_updated_at";
const LEGACY: &str = "update_sessions_updated_at_legacy";

type Identity = (i64, String, bool, String);
static OLD: LazyLock<Vec<Identity>> = LazyLock::new(|| {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../tests/fixtures/dev_3269_ledger.json")).unwrap();
    serde_json::from_value(fixture["ledger"].clone()).unwrap()
});

fn cja_checkout_migrations() -> PathBuf {
    let output = Command::new(env!("CARGO"))
        .args(["metadata", "--format-version=1", "--locked"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("run cargo metadata to locate the pinned cja dependency");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let manifests: Vec<_> = metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|package| package["name"] == "cja")
        .map(|package| package["manifest_path"].as_str().unwrap())
        .collect();
    assert_eq!(manifests.len(), 1, "expected exactly one cja dependency");
    Path::new(manifests[0]).parent().unwrap().join("migrations")
}

static FILES: LazyLock<BTreeMap<(i64, bool), PathBuf>> = LazyLock::new(|| {
    let mut files = BTreeMap::new();
    for dir in [
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../migrations"),
        cja_checkout_migrations(),
    ] {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap();
            if path.extension().and_then(std::ffi::OsStr::to_str) == Some("sql") {
                let version = name.split_once('_').unwrap().0.parse::<i64>().unwrap();
                let down = name.ends_with(".down.sql");
                assert!(
                    files.insert((version, down), path).is_none(),
                    "duplicate migration {version}"
                );
            }
        }
    }
    files
});

fn identity(version: i64) -> Identity {
    let path = &FILES[&(version, false)];
    let name = path
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .split_once('_')
        .unwrap()
        .1;
    let desc = name
        .trim_end_matches(".sql")
        .trim_end_matches(".up")
        .replace('_', " ");
    (
        version,
        desc,
        true,
        hex::encode(Sha384::digest(std::fs::read(path).unwrap())),
    )
}

fn expected(prefix: usize) -> Vec<Identity> {
    let mut rows = OLD.clone();
    for row in &rows {
        assert_eq!(&identity(row.0), row);
    }
    rows.extend(BRIDGE[..prefix].iter().copied().map(identity));
    rows.sort_by_key(|r| r.0);
    rows
}

fn expected_final() -> Vec<Identity> {
    let mut rows = expected(3);
    rows.extend(POST.into_iter().map(identity));
    rows.push(identity(LANGUAGE_TAGS));
    rows.sort_by_key(|r| r.0);
    rows
}

async fn historical(extra: &[i64]) -> Migrator {
    let dir = tempfile::tempdir().unwrap();
    for version in expected(0).iter().map(|r| r.0).chain(extra.iter().copied()) {
        for down in [false, true] {
            if let Some(path) = FILES.get(&(version, down)) {
                let dest = dir.path().join(path.file_name().unwrap());
                assert!(!dest.exists());
                std::fs::copy(path, dest).unwrap();
            } else {
                assert!(down);
            }
        }
    }
    Migrator::new(dir.path()).await.unwrap()
}

async fn ledger(pool: &PgPool) -> Vec<Identity> {
    sqlx::query_as("SELECT version,description,success,encode(checksum,'hex') FROM _sqlx_migrations ORDER BY version").fetch_all(pool).await.unwrap()
}

async fn snapshot(pool: &PgPool) -> BTreeMap<i64, String> {
    sqlx::query_as::<_, (i64, String)>(
        "SELECT version,row_to_json(m)::text FROM _sqlx_migrations m ORDER BY version",
    )
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .collect()
}

async fn catalog(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT fact FROM (
 SELECT 'column '||attnum||' '||attname||' '||format_type(atttypid,atttypmod)||' '||attnotnull||' '||coalesce(pg_get_expr(adbin,adrelid),'') fact
 FROM pg_attribute LEFT JOIN pg_attrdef ON adrelid=attrelid AND adnum=attnum
 WHERE attrelid='public.sessions'::regclass AND attnum>0 AND NOT attisdropped
 UNION ALL SELECT conname||' '||pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid='public.sessions'::regclass
 UNION ALL SELECT pg_get_indexdef(indexrelid)||' '||indisvalid||' '||indisready FROM pg_index WHERE indrelid='public.sessions'::regclass
 UNION ALL SELECT pg_get_functiondef('public.update_updated_at_column()'::regprocedure)
 UNION ALL SELECT n.nspname||'.'||c.relname||' '||pg_get_triggerdef(t.oid)||' '||tgenabled::text
 FROM pg_trigger t JOIN pg_class c ON c.oid=t.tgrelid JOIN pg_namespace n ON n.oid=c.relnamespace
 WHERE tgfoid='public.update_updated_at_column()'::regprocedure
 ) facts ORDER BY fact").fetch_all(pool).await.unwrap()
}

async fn trigger_set(pool: &PgPool, names: &[&str]) {
    let triggers = sqlx::query_as::<_, (String, bool)>("SELECT tgname::text,
 tgrelid='public.sessions'::regclass AND tgenabled='O' AND tgtype=19
 AND tgfoid='update_updated_at_column()'::regprocedure AND tgfoid='public.update_updated_at_column()'::regprocedure
 AND tgqual IS NULL AND tgattr=''::int2vector AND tgnargs=0 AND tgconstraint=0
 FROM pg_trigger WHERE tgrelid='sessions'::regclass AND NOT tgisinternal ORDER BY tgname").fetch_all(pool).await.unwrap();
    assert_eq!(
        triggers,
        names
            .iter()
            .map(|s| ((*s).to_owned(), true))
            .collect::<Vec<_>>()
    );
    timestamps(pool).await;
}

async fn timestamps(pool: &PgPool) {
    let mut tx = pool.begin().await.unwrap();
    let id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO sessions(updated_at) VALUES ('2020-01-01') RETURNING session_id",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    let changed: Vec<bool> = sqlx::query_scalar(
        "UPDATE sessions SET github_oauth_state='probe'
         WHERE session_id=$1 RETURNING updated_at=now()",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    assert_eq!(changed, [true]);
    let user: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO users(username,updated_at) VALUES ('probe3269','2020-01-01') RETURNING user_id",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    let changed: Vec<bool> = sqlx::query_scalar(
        "UPDATE users SET username='probe3269b' WHERE user_id=$1 RETURNING updated_at=now()",
    )
    .bind(user)
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    assert_eq!(changed, [true]);
    tx.rollback().await.unwrap();
}

async fn complete(pool: &PgPool) {
    assert_eq!(ledger(pool).await, expected_final());
    cja::db::check_schema(pool).await.unwrap();
    trigger_set(pool, &[PRIMARY]).await;
    if let Ok(url) = std::env::var("ARENA_REFERENCE_DATABASE_URL") {
        let reference = PgPool::connect(&url).await.unwrap();
        assert_eq!(ledger(&reference).await, *OLD);
        assert_eq!(catalog(pool).await, catalog(&reference).await);
        reference.close().await;
    }
}

async fn seed(pool: &PgPool) {
    historical(&[]).await.run(pool).await.unwrap();
    assert_eq!(ledger(pool).await, *OLD);
    sqlx::raw_sql("INSERT INTO users(user_id,username) VALUES ('00000000-0000-4000-8000-000000003269','adoption3269');
 INSERT INTO sessions(session_id,user_id,created_at,updated_at,expires_at,github_oauth_state,discord_oauth_state,flash_message,flash_type,is_cli_auth,github_link_intent)
 VALUES ('00000000-0000-4000-8000-000000003270','00000000-0000-4000-8000-000000003269','2020-01-01','2020-01-02','2040-01-01','github','discord','keep','info',true,true)").execute(pool).await.unwrap();
    trigger_set(pool, &[PRIMARY]).await;
}

async fn preserved(pool: &PgPool) -> (String, i64) {
    sqlx::query_as("SELECT row_to_json(s)::text,'public.update_updated_at_column()'::regprocedure::oid::bigint FROM sessions s WHERE session_id='00000000-0000-4000-8000-000000003270'").fetch_one(pool).await.unwrap()
}

async fn boot(pool: &PgPool) {
    cja::db::migrate_all(pool, &sqlx::migrate!("../migrations"))
        .await
        .unwrap();
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn merged_schema_contract_passes(pool: PgPool) {
    complete(&pool).await;
}

#[sqlx::test(migrator = "arena::MIGRATOR")]
async fn fresh_boot_matches_expected_ledger_and_schema(pool: PgPool) {
    let mut disk = FILES
        .keys()
        .filter(|(_, down)| !*down)
        .map(|(v, _)| identity(*v))
        .collect::<Vec<_>>();
    disk.sort_by_key(|r| r.0);
    assert_eq!(disk, expected_final());
    for (set, app_only) in [
        (&sqlx::migrate!("../migrations"), true),
        (&*arena::MIGRATOR, false),
    ] {
        let mut embedded = set
            .iter()
            .filter(|m| !m.migration_type.is_down_migration())
            .map(|m| {
                (
                    m.version,
                    m.description.to_string(),
                    true,
                    hex::encode(&m.checksum),
                )
            })
            .collect::<Vec<_>>();
        embedded.sort_by_key(|r| r.0);
        let reviewed = disk
            .iter()
            .filter(|r| !app_only || FILES[&(r.0, false)].starts_with(env!("CARGO_MANIFEST_DIR")))
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(embedded, reviewed);
    }
    complete(&pool).await;
}

async fn rejected(pool: &PgPool, extra: &[i64], version: i64, code: &str, message: &str) {
    let before = snapshot(pool).await;
    let definitions = catalog(pool).await;
    let mut conn = pool.acquire().await.unwrap();
    let error = historical(extra).await.run(&mut *conn).await.unwrap_err();
    conn.close().await.unwrap();
    let MigrateError::ExecuteMigration(error, at) = error else {
        panic!("{error:?}")
    };
    assert_eq!(at, version);
    let db = error.as_database_error().unwrap();
    assert_eq!(db.code().as_deref(), Some(code));
    assert!(db.message().contains(message), "{db:?}");
    assert_eq!(snapshot(pool).await, before);
    assert_eq!(catalog(pool).await, definitions);
}

#[sqlx::test(migrations = false)]
async fn guardless_merge_fails_on_duplicate_trigger(pool: PgPool) {
    let mut conn = pool.acquire().await.unwrap();
    let failure = historical(&[ADD]).await.run(&mut *conn).await.unwrap_err();
    conn.close().await.unwrap();
    let MigrateError::ExecuteMigration(error, ADD) = failure else {
        panic!("{failure:?}")
    };
    let db = error.as_database_error().unwrap();
    assert_eq!(db.code().as_deref(), Some("42710"));
    assert!(db.message().contains(PRIMARY));
    // At this boundary users still has the original GitHub-only schema.
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT max(version) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .unwrap(),
        20_250_413_170_913
    );
}

#[sqlx::test(migrations = false)]
async fn guardless_upgrade_fails_on_duplicate_trigger(pool: PgPool) {
    seed(&pool).await;
    rejected(&pool, &[ADD], ADD, "42710", PRIMARY).await;
}

#[sqlx::test(migrations = false)]
async fn cleanup_requires_working_primary(pool: PgPool) {
    seed(&pool).await;
    let old = preserved(&pool).await;
    historical(&[RENAME]).await.run(&pool).await.unwrap();
    rejected(
        &pool,
        &[RENAME, DROP],
        DROP,
        "P0001",
        "unexpected sessions trigger",
    )
    .await;
    trigger_set(&pool, &[LEGACY]).await;
    historical(&BRIDGE[..2]).await.run(&pool).await.unwrap();
    sqlx::query("ALTER TABLE sessions DISABLE TRIGGER update_sessions_updated_at")
        .execute(&pool)
        .await
        .unwrap();
    rejected(&pool, &BRIDGE, DROP, "P0001", "unexpected sessions trigger").await;
    timestamps(&pool).await;
    sqlx::query("ALTER TABLE sessions ENABLE TRIGGER update_sessions_updated_at")
        .execute(&pool)
        .await
        .unwrap();
    boot(&pool).await;
    assert_eq!(preserved(&pool).await, old);
    complete(&pool).await;
}

#[sqlx::test(migrations = false)]
async fn rename_rejects_unexpected_sources(pool: PgPool) {
    seed(&pool).await;
    for change in [
        "CREATE TRIGGER update_sessions_updated_at_legacy BEFORE UPDATE ON sessions
         FOR EACH ROW EXECUTE FUNCTION update_updated_at_column()",
        "DROP TRIGGER update_sessions_updated_at_legacy ON sessions;
         ALTER TABLE sessions DISABLE TRIGGER update_sessions_updated_at",
        "CREATE FUNCTION wrong() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RETURN NEW; END $$;
         CREATE OR REPLACE TRIGGER update_sessions_updated_at BEFORE UPDATE ON sessions
         FOR EACH ROW EXECUTE FUNCTION wrong()",
    ] {
        sqlx::raw_sql(change).execute(&pool).await.unwrap();
        rejected(
            &pool,
            &[RENAME],
            RENAME,
            "P0001",
            "unexpected sessions trigger",
        )
        .await;
    }
}

fn isolated_ci() -> bool {
    std::env::var_os("ARENA_REFERENCE_DATABASE_URL").is_some()
}

async fn observe(pool: &PgPool) {
    if !isolated_ci() {
        return;
    }
    sqlx::raw_sql(include_str!("../tests/fixtures/dev_3269_observer.sql"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE audit.sentinel(id int)")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DROP TABLE audit.sentinel")
        .execute(pool)
        .await
        .unwrap();
    let phases: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT phase FROM audit.events ORDER BY phase")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(phases, ["ddl_command_end", "ddl_command_start", "sql_drop"]);
    sqlx::query("DELETE FROM audit.events")
        .execute(pool)
        .await
        .unwrap();
}

/// Foreign key trigger names end in an OID that differs on every run.
fn without_trigger_oid(event: String) -> String {
    for prefix in ["\"RI_ConstraintTrigger_a_", "\"RI_ConstraintTrigger_c_"] {
        if let Some((before, after)) = event.split_once(prefix) {
            let rest = after.trim_start_matches(|c: char| c.is_ascii_digit());
            return format!("{before}{prefix}<oid>{rest}");
        }
    }
    event
}

async fn effects(pool: &PgPool, prefix: usize) {
    const ENSURE: &str = "CREATE TABLE IF NOT EXISTS _sqlx_migrations (
        version BIGINT PRIMARY KEY, description TEXT NOT NULL,
        installed_on TIMESTAMPTZ NOT NULL DEFAULT now(), success BOOLEAN NOT NULL,
        checksum BYTEA NOT NULL, execution_time BIGINT NOT NULL );";
    if !isolated_ci() {
        return;
    }
    let events: Vec<(String, String)> = sqlx::query_as(
        "SELECT phase||' '||tag||coalesce(' '||object_name,''),statement
         FROM audit.events ORDER BY seq",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut actual = Vec::new();
    for (event, statement) in events {
        if event == "ddl_command_start CREATE TABLE"
            && statement.split_whitespace().eq(ENSURE.split_whitespace())
        {
            continue;
        }
        actual.push((without_trigger_oid(event), statement.trim().to_owned()));
    }
    let mut wanted = Vec::new();
    let steps: [(i64, &[&str]); 3] = [
        (
            RENAME,
            &[
                "ddl_command_start ALTER TRIGGER",
                "ddl_command_end ALTER TRIGGER update_sessions_updated_at_legacy on public.sessions",
            ],
        ),
        (
            ADD,
            &[
                "ddl_command_start CREATE TABLE",
                "ddl_command_start CREATE FUNCTION",
                "ddl_command_end CREATE FUNCTION public.update_updated_at_column()",
                "ddl_command_start CREATE TRIGGER",
                "ddl_command_end CREATE TRIGGER update_sessions_updated_at on public.sessions",
            ],
        ),
        (
            DROP,
            &[
                "ddl_command_start DROP TRIGGER",
                "sql_drop DROP TRIGGER update_sessions_updated_at_legacy on public.sessions",
            ],
        ),
    ];
    for (version, events) in steps.into_iter().skip(prefix) {
        let sql = std::fs::read_to_string(&FILES[&(version, false)]).unwrap();
        wanted.extend(
            events
                .iter()
                .map(|e| ((*e).to_owned(), sql.trim().to_owned())),
        );
    }
    // Upgrades also apply Test Snake, the public result audit expansion, the
    // public board points, the engine proxy backends, the Royale hazard seed,
    // the featured snakes, the retired rating drops, the pin end time and the
    // region comparisons. A full bridge prefix denotes a no-op replay. The
    // Frankfurt rename (DEV-3562) is an UPDATE, so it has no DDL events.
    if prefix < BRIDGE.len() {
        let sql = std::fs::read_to_string(&FILES[&(POST[0], false)]).unwrap();
        let events = [
            "ddl_command_start CREATE TABLE",
            "ddl_command_end CREATE TABLE public.snake_test_runs",
            "ddl_command_end CREATE INDEX public.snake_test_runs_pkey",
            "ddl_command_end CREATE INDEX public.snake_test_runs_battlesnake_id_key",
            "ddl_command_end ALTER TABLE public.snake_test_runs",
            "ddl_command_start CREATE TABLE",
            "ddl_command_end CREATE TABLE public.snake_test_run_games",
            "ddl_command_end CREATE INDEX public.snake_test_run_games_pkey",
            "ddl_command_end ALTER TABLE public.snake_test_run_games",
            "ddl_command_start CREATE TABLE",
            "ddl_command_end CREATE TABLE public.snake_test_run_calls",
            "ddl_command_end CREATE INDEX public.snake_test_run_calls_pkey",
            "ddl_command_end ALTER TABLE public.snake_test_run_calls",
        ];
        wanted.extend(
            events
                .into_iter()
                .map(|event| (event.to_owned(), sql.trim().to_owned())),
        );
        let sql = std::fs::read_to_string(&FILES[&(POST[1], false)]).unwrap();
        let events = [
            "ddl_command_start ALTER TABLE",
            "ddl_command_end ALTER TABLE public.leaderboard_game_results",
        ];
        wanted.extend(
            events
                .into_iter()
                .map(|event| (event.to_owned(), sql.trim().to_owned())),
        );
        // DEV-3111: board points read the public score.
        let sql = std::fs::read_to_string(&FILES[&(POST[2], false)]).unwrap();
        let events = [
            "ddl_command_start CREATE FUNCTION",
            "ddl_command_end CREATE FUNCTION public.global_board_field(integer)",
        ];
        wanted.extend(
            events
                .into_iter()
                .map(|event| (event.to_owned(), sql.trim().to_owned())),
        );
        let sql = std::fs::read_to_string(&FILES[&(POST[3], false)]).unwrap();
        let events = [
            "ddl_command_start ALTER TABLE",
            "ddl_command_end ALTER TABLE public.leaderboard_game_results",
        ];
        wanted.extend(
            events
                .into_iter()
                .map(|event| (event.to_owned(), sql.trim().to_owned())),
        );
        // DEV-3550: engine proxy backends, then the per-game backend column.
        let sql = std::fs::read_to_string(&FILES[&(POST[4], false)]).unwrap();
        let events = [
            "ddl_command_start CREATE TABLE",
            "ddl_command_end CREATE TABLE public.engine_proxy_regions",
            "ddl_command_end CREATE INDEX public.engine_proxy_regions_pkey",
            "ddl_command_start CREATE TABLE",
            "ddl_command_end CREATE TABLE public.engine_proxy_backends",
            "ddl_command_end CREATE INDEX public.engine_proxy_backends_pkey",
            "ddl_command_end ALTER TABLE public.engine_proxy_backends",
            "ddl_command_start CREATE TABLE",
            "ddl_command_end CREATE TABLE public.engine_proxy_pins",
            "ddl_command_end CREATE INDEX public.engine_proxy_pins_pkey",
            "ddl_command_end ALTER TABLE public.engine_proxy_pins",
        ];
        wanted.extend(
            events
                .into_iter()
                .map(|event| (event.to_owned(), sql.trim().to_owned())),
        );
        let sql = std::fs::read_to_string(&FILES[&(POST[5], false)]).unwrap();
        let events = [
            "ddl_command_start ALTER TABLE",
            "ddl_command_end ALTER TABLE public.game_battlesnakes",
        ];
        wanted.extend(
            events
                .into_iter()
                .map(|event| (event.to_owned(), sql.trim().to_owned())),
        );
        // DEV-3601: the private Royale hazard seed.
        let sql = std::fs::read_to_string(&FILES[&(POST[7], false)]).unwrap();
        let events = [
            "ddl_command_start ALTER TABLE",
            "ddl_command_end ALTER TABLE public.game_resume_states",
        ];
        wanted.extend(
            events
                .into_iter()
                .map(|event| (event.to_owned(), sql.trim().to_owned())),
        );
        // DEV-3639: battlesnakes.featured_at, the owner's profile picks.
        let sql = std::fs::read_to_string(&FILES[&(POST[8], false)]).unwrap();
        let events = [
            "ddl_command_start ALTER TABLE",
            "ddl_command_end ALTER TABLE public.battlesnakes",
        ];
        wanted.extend(
            events
                .into_iter()
                .map(|event| (event.to_owned(), sql.trim().to_owned())),
        );
        // DEV-3112: the retired rating indexes, one concurrent drop per file.
        // The observer skips their command start, so only sql_drop is recorded.
        let sql = std::fs::read_to_string(&FILES[&(POST[9], false)]).unwrap();
        let events = ["sql_drop DROP INDEX public.idx_leaderboard_entries_season_smoothed"];
        wanted.extend(
            events
                .into_iter()
                .map(|event| (event.to_owned(), sql.trim().to_owned())),
        );
        let sql = std::fs::read_to_string(&FILES[&(POST[10], false)]).unwrap();
        let events = ["sql_drop DROP INDEX public.idx_leaderboard_entries_ranking"];
        wanted.extend(
            events
                .into_iter()
                .map(|event| (event.to_owned(), sql.trim().to_owned())),
        );
        // DEV-3112: the retired rating columns and table. Columns drop in reverse,
        // `for ...` is a column default, and the table also drops its row type.
        let sql = std::fs::read_to_string(&FILES[&(POST[11], false)]).unwrap();
        let events = [
            "ddl_command_start ALTER TABLE",
            "sql_drop ALTER TABLE public.leaderboard_entries.smoothed_score",
            "sql_drop ALTER TABLE for public.leaderboard_entries.smoothed_score",
            "sql_drop ALTER TABLE public.leaderboard_entries.display_score",
            "sql_drop ALTER TABLE for public.leaderboard_entries.display_score",
            "sql_drop ALTER TABLE public.leaderboard_entries.sigma",
            "sql_drop ALTER TABLE for public.leaderboard_entries.sigma",
            "sql_drop ALTER TABLE public.leaderboard_entries.mu",
            "sql_drop ALTER TABLE for public.leaderboard_entries.mu",
            "ddl_command_end ALTER TABLE public.leaderboard_entries",
            "ddl_command_start ALTER TABLE",
            "sql_drop ALTER TABLE public.leaderboard_game_results.display_score_change",
            "sql_drop ALTER TABLE public.leaderboard_game_results.sigma_after",
            "sql_drop ALTER TABLE public.leaderboard_game_results.sigma_before",
            "sql_drop ALTER TABLE public.leaderboard_game_results.mu_after",
            "sql_drop ALTER TABLE public.leaderboard_game_results.mu_before",
            "ddl_command_end ALTER TABLE public.leaderboard_game_results",
            "ddl_command_start DROP TABLE",
            "sql_drop DROP TABLE public.weng_lin_ratings",
            "sql_drop DROP TABLE public.weng_lin_ratings",
            "sql_drop DROP TABLE public.weng_lin_ratings[]",
            "sql_drop DROP TABLE for public.weng_lin_ratings.weng_lin_rating_id",
            "sql_drop DROP TABLE for public.weng_lin_ratings.mu",
            "sql_drop DROP TABLE for public.weng_lin_ratings.sigma",
            "sql_drop DROP TABLE for public.weng_lin_ratings.display_score",
            "sql_drop DROP TABLE for public.weng_lin_ratings.created_at",
            "sql_drop DROP TABLE for public.weng_lin_ratings.updated_at",
            "sql_drop DROP TABLE weng_lin_ratings_pkey on public.weng_lin_ratings",
            "sql_drop DROP TABLE public.weng_lin_ratings_pkey",
            "sql_drop DROP TABLE weng_lin_ratings_leaderboard_entry_id_key on public.weng_lin_ratings",
            "sql_drop DROP TABLE public.weng_lin_ratings_leaderboard_entry_id_key",
            "sql_drop DROP TABLE weng_lin_ratings_leaderboard_entry_id_fkey on public.weng_lin_ratings",
            r#"sql_drop DROP TABLE "RI_ConstraintTrigger_a_<oid>" on public.leaderboard_entries"#,
            r#"sql_drop DROP TABLE "RI_ConstraintTrigger_a_<oid>" on public.leaderboard_entries"#,
            r#"sql_drop DROP TABLE "RI_ConstraintTrigger_c_<oid>" on public.weng_lin_ratings"#,
            r#"sql_drop DROP TABLE "RI_ConstraintTrigger_c_<oid>" on public.weng_lin_ratings"#,
        ];
        wanted.extend(
            events
                .into_iter()
                .map(|event| (event.to_owned(), sql.trim().to_owned())),
        );
        // DEV-3536: phones and their messages.
        let sql = std::fs::read_to_string(&FILES[&(POST[12], false)]).unwrap();
        let events = [
            "ddl_command_start CREATE TABLE",
            "ddl_command_end CREATE TABLE public.phones",
            "ddl_command_end CREATE INDEX public.phones_pkey",
            "ddl_command_end CREATE INDEX public.phones_push_token_key",
            "ddl_command_end ALTER TABLE public.phones",
            "ddl_command_start CREATE INDEX",
            "ddl_command_end CREATE INDEX public.phones_user_id_idx",
            "ddl_command_start CREATE INDEX",
            "ddl_command_end CREATE INDEX public.phones_oauth_grant_id_idx",
            "ddl_command_start CREATE FUNCTION",
            "ddl_command_end CREATE FUNCTION public.delete_phones_of_revoked_grant()",
            "ddl_command_start CREATE TRIGGER",
            "ddl_command_end CREATE TRIGGER delete_phones_of_revoked_grant on public.oauth_grants",
            "ddl_command_start CREATE TABLE",
            "ddl_command_end CREATE TABLE public.notification_pushes",
            "ddl_command_end CREATE INDEX public.notification_pushes_pkey",
            "ddl_command_end ALTER TABLE public.notification_pushes",
            "ddl_command_start CREATE TABLE",
            "ddl_command_end CREATE TABLE public.notification_push_deliveries",
            "ddl_command_end CREATE INDEX public.notification_push_deliveries_pkey",
            "ddl_command_end ALTER TABLE public.notification_push_deliveries",
            "ddl_command_start CREATE INDEX",
            "ddl_command_end CREATE INDEX public.notification_push_accepted_phone_idx",
            "ddl_command_start CREATE FUNCTION",
            "ddl_command_end CREATE FUNCTION public.phone_push_outcome(pg_catalog.text[])",
            "ddl_command_start CREATE FUNCTION",
            "ddl_command_end CREATE FUNCTION public.finish_dead_lettered_phone_push()",
            "ddl_command_start CREATE TRIGGER",
            "ddl_command_end CREATE TRIGGER finish_dead_lettered_phone_push on public.dead_letter_jobs",
            "ddl_command_start ALTER TABLE",
            "sql_drop ALTER TABLE notification_preferences_channel_check on public.notification_preferences",
            "ddl_command_end ALTER TABLE public.notification_preferences",
        ];
        wanted.extend(
            events
                .into_iter()
                .map(|event| (event.to_owned(), sql.trim().to_owned())),
        );
        // DEV-3537: recorded ranks. No ALTER TABLE event: it has no foreign key.
        let sql = std::fs::read_to_string(&FILES[&(POST[13], false)]).unwrap();
        let events = [
            "ddl_command_start CREATE TABLE",
            "ddl_command_end CREATE TABLE public.leaderboard_entry_ranks",
            "ddl_command_end CREATE INDEX public.leaderboard_entry_ranks_pkey",
        ];
        wanted.extend(
            events
                .into_iter()
                .map(|event| (event.to_owned(), sql.trim().to_owned())),
        );
        // DEV-3656: engine proxy pins that end.
        let sql = std::fs::read_to_string(&FILES[&(POST[14], false)]).unwrap();
        let events = [
            "ddl_command_start ALTER TABLE",
            "ddl_command_end ALTER TABLE public.engine_proxy_pins",
        ];
        wanted.extend(
            events
                .into_iter()
                .map(|event| (event.to_owned(), sql.trim().to_owned())),
        );
        // DEV-3693: region comparisons.
        let sql = std::fs::read_to_string(&FILES[&(POST[15], false)]).unwrap();
        let events = [
            "ddl_command_start CREATE TABLE",
            "ddl_command_end CREATE TABLE public.snake_region_runs",
            "ddl_command_end CREATE INDEX public.snake_region_runs_pkey",
            "ddl_command_end CREATE INDEX public.snake_region_runs_battlesnake_id_key",
            "ddl_command_end ALTER TABLE public.snake_region_runs",
            "ddl_command_start CREATE TABLE",
            "ddl_command_end CREATE TABLE public.snake_region_run_calls",
            "ddl_command_end CREATE INDEX public.snake_region_run_calls_pkey",
            "ddl_command_end ALTER TABLE public.snake_region_run_calls",
        ];
        wanted.extend(
            events
                .into_iter()
                .map(|event| (event.to_owned(), sql.trim().to_owned())),
        );
    }
    assert_eq!(actual, wanted);
    sqlx::query("DELETE FROM audit.events")
        .execute(pool)
        .await
        .unwrap();
}

async fn database_url(pool: &PgPool) -> url::Url {
    let name: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(pool)
        .await
        .unwrap();
    let mut url = url::Url::parse(&std::env::var("DATABASE_URL").unwrap()).unwrap();
    url.set_path(&name);
    url
}

async fn cli(pool: &PgPool, action: &str, expected_exit: i32) -> String {
    let url = database_url(pool).await;
    let output = Command::new("cja")
        .args([
            "migrate",
            action,
            "--manifest-path",
            "server/Cargo.toml",
            "--source",
            "migrations",
        ])
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap())
        .env("DATABASE_URL", url.as_str())
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(expected_exit),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

async fn cli_status(pool: &PgPool, drift: usize, dirty: usize) {
    let before = snapshot(pool).await;
    let report = cli(pool, "status", i32::from(drift != 0 || dirty != 0)).await;
    for expected in [
        "schema contract: OK".to_owned(),
        format!("checksum drift: {drift}"),
        format!("dirty (failed) rows: {dirty}"),
    ] {
        assert!(
            report.lines().any(|line| line.trim() == expected),
            "missing {expected:?} in {report}"
        );
    }
    assert_eq!(snapshot(pool).await, before);
}

// The integration-test build in rust-tests.yml produces the plain binary.
// Clear ambient configuration so neither process can enable external services.
async fn arena_command(pool: &PgPool) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(std::env::var_os("ARENA_TEST_BINARY").unwrap());
    command
        .env_clear()
        .env("DATABASE_URL", database_url(pool).await.as_str())
        .kill_on_drop(true);
    command
}

async fn server_boot(pool: &PgPool) {
    let mut command = arena_command(pool).await;
    let port = std::net::TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut server = command
        .env("PORT", port.to_string())
        .env("BASE_URL", format!("http://localhost:{port}"))
        .env("JOBS_DISABLED", "true")
        .env("CRON_DISABLED", "true")
        .spawn()
        .unwrap();
    let health = format!("http://127.0.0.1:{port}/health");
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if let Some(status) = server.try_wait().unwrap() {
                panic!("Arena exited before readiness: {status}");
            }
            if let Ok(response) = client.get(&health).send().await
                && response.status() == reqwest::StatusCode::OK
            {
                let body: serde_json::Value = response.json().await.unwrap();
                assert_eq!(body["database_reachable"], true);
                assert_eq!(body["git_sha"], env!("VERGEN_GIT_SHA"));
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("Arena did not become ready");
    server.kill().await.unwrap();
}

#[derive(Clone, Copy)]
enum Runner {
    Helper,
    Cli,
    Server,
}

impl Runner {
    async fn migrate(self, pool: &PgPool) {
        match self {
            Self::Helper => boot(pool).await,
            Self::Cli => {
                cli(pool, "run", 0).await;
                cli_status(pool, 0, 0).await;
            }
            Self::Server => server_boot(pool).await,
        }
    }
}

async fn repeat(pool: &PgPool, runner: Runner) {
    let before = snapshot(pool).await;
    let schema = catalog(pool).await;
    runner.migrate(pool).await;
    assert_eq!(before, snapshot(pool).await);
    assert_eq!(schema, catalog(pool).await);
    effects(pool, 3).await;
    complete(pool).await;
}

async fn upgrade(pool: &PgPool, prefix: usize, runner: Runner) {
    seed(pool).await;
    let schema = catalog(pool).await;
    let original = preserved(pool).await;
    if prefix > 0 {
        historical(&BRIDGE[..prefix]).await.run(pool).await.unwrap();
        assert_eq!(ledger(pool).await, expected(prefix));
        trigger_set(
            pool,
            if prefix == 1 {
                &[LEGACY]
            } else {
                &[PRIMARY, LEGACY]
            },
        )
        .await;
    }
    let before = snapshot(pool).await;
    observe(pool).await;
    if matches!(runner, Runner::Cli) {
        cli_status(pool, 0, 0).await;
    }
    runner.migrate(pool).await;
    effects(pool, prefix).await;
    let after = snapshot(pool).await;
    for (v, row) in before {
        assert_eq!(after[&v], row);
    }
    assert_eq!(preserved(pool).await, original);
    assert_eq!(catalog(pool).await, schema);
    complete(pool).await;
    repeat(pool, runner).await;
    assert_eq!(preserved(pool).await, original);
}

#[sqlx::test(migrations = false)]
async fn second_boot_is_a_no_op(pool: PgPool) {
    boot(&pool).await;
    complete(&pool).await;
    observe(&pool).await;
    repeat(&pool, Runner::Helper).await;
}

#[sqlx::test(migrations = false)]
async fn upgrade_from_old_style_ledger_completes_and_preserves_data(pool: PgPool) {
    upgrade(&pool, 0, Runner::Helper).await;
}

#[sqlx::test(migrations = false)]
async fn interrupted_after_rename_still_updates_and_recovers(pool: PgPool) {
    upgrade(&pool, 1, Runner::Helper).await;
}

#[sqlx::test(migrations = false)]
async fn interrupted_after_cja_addsessions_still_updates_and_recovers(pool: PgPool) {
    upgrade(&pool, 2, Runner::Helper).await;
}

#[sqlx::test(migrations = false)]
async fn server_upgrades_old_ledger_and_restarts(pool: PgPool) {
    if isolated_ci() {
        upgrade(&pool, 0, Runner::Server).await;
    }
}

#[sqlx::test(migrations = false)]
async fn import_play_bootstraps_empty_destination(pool: PgPool) {
    if !isolated_ci() {
        return;
    }
    let play_url = std::env::var("ARENA_TEST_PLAY_DATABASE_URL").unwrap();
    let play = PgPool::connect(&play_url).await.unwrap();
    crate::play_import::tests::create_play_tables(&play)
        .await
        .unwrap();
    crate::play_import::tests::seed_play_data(&play)
        .await
        .unwrap();
    play.close().await;

    let empty: bool = sqlx::query_scalar(
        "SELECT to_regclass('_sqlx_migrations') IS NULL AND to_regclass('imported_accounts') IS NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(empty);
    let status = tokio::time::timeout(
        Duration::from_secs(90),
        arena_command(&pool)
            .await
            .arg("import-play")
            .env("PLAY_DATABASE_URL", play_url)
            .status(),
    )
    .await
    .expect("arena import-play timed out")
    .unwrap();
    assert!(status.success(), "arena import-play exited with {status}");
    complete(&pool).await;
    let staged: Vec<String> = sqlx::query_scalar(
        "SELECT a.play_user_id FROM imported_accounts a JOIN imported_snakes s
         USING (imported_account_id) WHERE s.play_snake_id = 'snk_1'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(staged, ["usr_linked"]);
}

#[sqlx::test(migrations = false)]
async fn cli_upgrade(pool: PgPool) {
    if isolated_ci() {
        upgrade(&pool, 0, Runner::Cli).await;
    }
}

#[sqlx::test(migrations = false)]
async fn cli_fresh(pool: PgPool) {
    if !isolated_ci() {
        return;
    }
    Runner::Cli.migrate(&pool).await;
    complete(&pool).await;
    observe(&pool).await;
    repeat(&pool, Runner::Cli).await;
    sqlx::query("UPDATE _sqlx_migrations SET success=false WHERE version=$1")
        .bind(ADD)
        .execute(&pool)
        .await
        .unwrap();
    cli_status(&pool, 0, 1).await;
    sqlx::query(
        "UPDATE _sqlx_migrations SET success=true, checksum=decode('deadbeef','hex')
         WHERE version=$1",
    )
    .bind(ADD)
    .execute(&pool)
    .await
    .unwrap();
    cli_status(&pool, 1, 0).await;
}

// Invoked once before the workspace suite, on the ephemeral CI service.
#[tokio::test]
#[ignore = "CI creates the independent reference database before running the suite"]
async fn prepare_reference() {
    let url = std::env::var("ARENA_REFERENCE_DATABASE_URL").unwrap();
    let pool = PgPool::connect(&url).await.unwrap();
    historical(&[]).await.run(&pool).await.unwrap();
    assert_eq!(ledger(&pool).await, *OLD);
    trigger_set(&pool, &[PRIMARY]).await;
}
