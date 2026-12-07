//! The post-login resume allowlist (moved from `github_auth.rs` with the
//! shared login tail, DEV-2851).

use super::login::is_resumable_post_login_path;

#[test]
fn notification_email_confirm_is_resumable_only_exactly() {
    assert!(is_resumable_post_login_path(
        "/settings/notification-email/confirm"
    ));
    assert!(is_resumable_post_login_path(
        "/settings/notification-email/confirm?token=abc"
    ));

    for path in [
        "/settings/notification-email",
        "/settings/notification-email/confirmx",
        "/settings/notification-email/confirm/extra",
        "/settings/notification-email/confirm/../admin",
        "//evil.com/settings/notification-email/confirm?token=x",
        "https://evil.com/settings/notification-email/confirm?token=x",
    ] {
        assert!(!is_resumable_post_login_path(path), "{path}");
    }
}

#[test]
fn tournament_pages_are_resumable_but_nothing_else_under_tournaments() {
    let id = uuid::Uuid::new_v4();
    assert!(is_resumable_post_login_path(&format!("/tournaments/{id}")));
    assert!(is_resumable_post_login_path("/welcome-back"));
    assert!(is_resumable_post_login_path("/oauth/authorize?client_id=x"));

    for path in [
        "/tournaments/".to_string(),
        "/tournaments/not-a-uuid".to_string(),
        format!("/tournaments/{id}/edit"),
        format!("/tournaments/{id}?x=1"),
        format!("/tournaments/{id}//evil.example"),
        format!("//evil.example/tournaments/{id}"),
        "/tournaments".to_string(),
        "https://evil.example".to_string(),
    ] {
        assert!(!is_resumable_post_login_path(&path), "{path}");
    }
}

#[test]
fn challenge_pages_are_resumable_but_nothing_else_under_challenges() {
    // A guest's sign-in CTA stores the canonical registry slug
    // (validated [a-z0-9_]+ by validate_registry), so the prefix
    // allowlist can't become an open redirect.
    assert!(is_resumable_post_login_path("/challenges/survive_box"));

    for path in [
        "/challenges".to_string(),
        "//evil.com".to_string(),
        "https://evil.com".to_string(),
    ] {
        assert!(!is_resumable_post_login_path(&path), "{path}");
    }
}
