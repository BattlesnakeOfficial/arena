//! Arena library crate
//!
//! Pure, AppState-free libraries shared by the server and integration tests.

pub mod design_kit;
pub mod observability_declarations;
pub mod player_docs;
pub mod rating_math;
pub mod studio_worker;

/// `SQLx` tests share the merged set. cja's macro assumes server/migrations,
/// while Arena embeds the repository root. Boot propagates conflicts as errors.
pub static MIGRATOR: std::sync::LazyLock<sqlx::migrate::Migrator> =
    std::sync::LazyLock::new(|| {
        cja::db::combined_migrator(&sqlx::migrate!("../migrations"))
            .expect("cja + arena migrations conflict (see docs/job-migrations.md)")
    });
