pub mod challenges;
pub mod customization_art;
pub mod discord_links;
pub mod game_clips;
pub mod games;
pub mod highlights;
pub mod leaderboard_games;
pub mod leaderboards;
pub mod me;
pub mod notifications;
pub mod phones;
pub mod snakes;
pub mod tokens;

/// Log a failure and answer 500 without its details.
fn internal_error(
    action: &str,
    error: &cja::color_eyre::Report,
) -> (axum::http::StatusCode, String) {
    tracing::error!(error = %format!("{error:#}"), "Failed to {action}");
    (
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        "Internal server error".to_owned(),
    )
}

#[cfg(test)]
mod notification_api_tests;
#[cfg(test)]
mod route_coverage_tests;
