use axum::{
    Form,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Redirect},
};
use color_eyre::eyre::Context as _;
use maud::{Markup, html};
use serde::Deserialize;
use uuid::Uuid;

use crate::{
    components::page_factory::PageFactory,
    django_password,
    errors::ServerResult,
    flasher::Flasher,
    models::imported_account::{self, ClaimCandidate},
    models::notification_email,
    routes::auth::CurrentUser,
    state::AppState,
};

/// Attempts per arena user per hour: stops one account from enumerating
/// many play emails.
const MAX_ATTEMPTS_PER_USER_PER_HOUR: i64 = 5;

/// Attempts per target play email per hour, across ALL arena users: the
/// real brute-force cap, since arena login is GitHub-only and an attacker
/// could otherwise mint a fresh per-user budget per throwaway account. A
/// legitimate owner needs one correct attempt, so this only bites abuse.
///
/// Accepted tradeoff: a cross-user per-email cap means an attacker can burn
/// this budget to lock a known play email out of *password* claim for an
/// hour. That's bounded and has escape hatches — GitHub auto-link (the
/// primary path) is unaffected, and the owner can retry after the window or
/// reach out on Discord. The alternative (per-user only) is the exact hole
/// this closes, so the DoS is the lesser evil. Revisit if griefing shows up.
const MAX_ATTEMPTS_PER_EMAIL_PER_HOUR: i64 = 10;

fn claim_form(error: Option<Markup>) -> Markup {
    html! {
        div class="form-page" {
            div class="crumb" { "Play migration" }
            div class="page-head" {
                h1 { "Claim your play account" }
            }
            p class="lede" {
                "If you played on play.battlesnake.com, your snakes, profile, and "
                "customization unlocks are waiting. Enter your old play email and "
                "password to bring them over to this account."
            }
            p class="fine" {
                "Had GitHub connected on play? Your account was linked "
                "automatically when you signed in here — check "
                a href="/battlesnakes" { "your battlesnakes" }
                ". This form is only needed if you signed up on play with "
                "email and password."
            }

            @if let Some(error) = error {
                div class="form-error" role="alert" { (error) }
            }

            form class="form-stack" method="post" action="/claim" {
                div class="field" {
                    label for="email" { "Play account email" }
                    input type="email" id="email" name="email" autocomplete="email" required;
                }
                div class="field" {
                    label for="password" { "Play account password" }
                    input type="password" id="password" name="password" autocomplete="current-password" required;
                }
                p class="fine" {
                    "Your old password is checked once to prove the account is "
                    "yours and is never stored. Battlesnake sign-in stays GitHub-only. "
                    "Imported play data is handled per our "
                    a href="/privacy" { "privacy policy" }
                    "."
                }
                button type="submit" class="btn solid" { "Claim account" }
            }

            p class="fine alt" {
                "Forgot your play password? "
                a href="/claim/email" { "Claim by email instead" }
                " — we'll send a one-time link to your old play address. Or "
                "contact us on "
                a href="/discord" { "Discord" }
                " and we'll verify you another way."
            }
        }
    }
}

/// GET /claim — the legacy account claim form.
pub async fn claim_page(
    CurrentUser(_user): CurrentUser,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    Ok(page_factory.create_page("Claim Play Account".to_string(), Box::new(claim_form(None))))
}

/// Prompt shown on /me until the user claims a play account or dismisses
/// it. This is the signed-in entry point to the claim flows; without it,
/// players who used email/password on play have no way to find `/claim`.
pub fn claim_prompt() -> Markup {
    html! {
        section class="claim-prompt" aria-labelledby="claim-prompt-title" {
            div class="claim-prompt-head" {
                h2 id="claim-prompt-title" { "Played on play.battlesnake.com?" }
                form method="post" action="/claim/dismiss-prompt" {
                    button type="submit" class="btn" { "Dismiss" }
                }
            }
            p {
                "Bring your old snakes, profile, and customization unlocks with you. "
                "How depends on how you signed in to play:"
            }
            (claim_options())
            p class="fine" {
                "New to Battlesnake? There's nothing to claim. Dismiss this and it won't come back."
            }
        }
    }
}

/// The ways to claim a play account, one per way people signed in to play.
/// Shared by the /me prompt and /welcome-back.
pub fn claim_options() -> Markup {
    html! {
        ul class="claim-options" {
            li {
                strong { "With GitHub: " }
                "it links automatically when you sign in here with the same GitHub "
                "account. Nothing came over? "
                a href="/login" { "Sign in again" }
                "."
            }
            li {
                strong { "With email and password: " }
                a href="/claim" { "enter your old play login" }
                " once to bring it over."
            }
            li {
                strong { "Forgot your password, or used a different GitHub account? " }
                a href="/claim/email" { "Get a one-time claim link" }
                " sent to your old play email."
            }
        }
    }
}

/// POST /claim/dismiss-prompt — hide the /me claim prompt for good.
pub async fn dismiss_claim_prompt(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
) -> ServerResult<Redirect, StatusCode> {
    imported_account::dismiss_claim_prompt(&state.db, user.user_id)
        .await
        .wrap_err("Failed to dismiss claim prompt")?;
    Ok(Redirect::to("/me"))
}

#[derive(Deserialize)]
pub struct ClaimForm {
    pub email: String,
    pub password: String,
}

/// POST /claim — verify the play password and claim the account.
pub async fn submit_claim(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    page_factory: PageFactory,
    flasher: Flasher,
    Form(form): Form<ClaimForm>,
) -> ServerResult<axum::response::Response, StatusCode> {
    // Record this attempt before doing any work, then read the counts —
    // that ordering is what makes the rate limit hold under concurrent
    // requests. Both the per-user and per-email windows must be under
    // budget.
    let counts =
        imported_account::record_and_count_claim_attempts(&state.db, user.user_id, &form.email)
            .await
            .wrap_err("Failed to record claim attempt")?;
    if counts.by_user > MAX_ATTEMPTS_PER_USER_PER_HOUR
        || counts.by_email > MAX_ATTEMPTS_PER_EMAIL_PER_HOUR
    {
        tracing::warn!(
            event_type = "play_claim_rate_limited",
            user_id = %user.user_id,
            by_user = counts.by_user,
            by_email = counts.by_email,
            "play account claim rate limited"
        );
        return Ok(page_factory
            .create_page(
                "Claim Play Account".to_string(),
                Box::new(claim_form(Some(html! {
                    "Too many attempts. Try again in an hour, or reach out on "
                    a href="/discord" { "Discord" }
                    " for help."
                }))),
            )
            .into_response());
    }

    let candidates = imported_account::find_unclaimed_by_email(&state.db, &form.email)
        .await
        .wrap_err("Failed to look up imported account")?;

    // Case-variant duplicate emails are possible; the password picks the
    // right one. Wrong email and wrong password get the same error so the
    // form doesn't confirm which emails exist.
    let matched = candidates
        .iter()
        .find(|account| django_password::verify(&form.password, &account.password_hash));

    let Some(account) = matched else {
        // No candidate matched. If the email was unknown we did zero PBKDF2
        // work above; spend one now so a non-existent email costs the same
        // as a wrong password and can't be told apart by response time.
        // Decoy against a real imported hash so its iteration count (and
        // thus timing) matches a genuine account rather than a guessed one.
        if candidates.is_empty() {
            let decoy = imported_account::representative_password_hash(&state.db)
                .await
                .wrap_err("Failed to fetch decoy hash")?
                .unwrap_or_else(|| django_password::FALLBACK_DECOY_HASH.to_string());
            django_password::spend_decoy_work(&form.password, &decoy);
        }
        tracing::info!(
            event_type = "play_claim_failed",
            user_id = %user.user_id,
            "failed play account claim attempt"
        );
        return Ok(page_factory
            .create_page(
                "Claim Play Account".to_string(),
                Box::new(claim_form(Some(html! {
                    "No unclaimed play account matches that email and password."
                }))),
            )
            .into_response());
    };

    let summary =
        imported_account::claim_account(&state.db, account.imported_account_id, user.user_id)
            .await
            .wrap_err("Failed to claim imported account")?;

    let Some(summary) = summary else {
        // Lost a race with another claim (e.g. auto-link in a parallel
        // session). Treat as failure without burning an attempt.
        return Ok(page_factory
            .create_page(
                "Claim Play Account".to_string(),
                Box::new(claim_form(Some(html! {
                    "That account was just claimed. If that wasn't you, reach out on "
                    a href="/discord" { "Discord" }
                    "."
                }))),
            )
            .into_response());
    };

    cja::product_event!(
        name: "play_claim_succeeded",
        user_id: Some(&user.user_id),
        message: "play account claimed via password",
        properties: {
            snakes = summary.snakes_created,
            grants = summary.grants_created,
        }
    );

    state
        .discord
        .notify_account_claimed(&summary.username, summary.snakes_created);

    flasher
        .add_flash(format!(
            "Welcome back, {}! Brought over {} snake(s) and {} customization unlock(s).",
            summary.username, summary.snakes_created, summary.grants_created
        ))
        .await?;
    Ok(Redirect::to("/battlesnakes").into_response())
}

// ---------------------------------------------------------------------------
// Email-recovery claim (BS-7e38): the last-resort path for play users with
// no usable password (OAuth-only play accounts) and no GitHub link. A
// logged-in arena user enters their old play email; if it matches an
// unclaimed imported account we mail that address a one-time link, and
// completing the link (as the same arena user) runs the normal claim.
// ---------------------------------------------------------------------------

fn email_claim_form(notice: Option<Markup>) -> Markup {
    html! {
        div class="form-page" {
            div class="crumb" {
                a href="/claim" { "Claim" }
                " / by email"
            }
            div class="page-head" {
                h1 { "Claim by email" }
            }
            p class="lede" {
                "No usable play password (signed up with GitHub on play, or "
                "just forgot it)? Enter your old play email and we'll send a "
                "one-time link there. Opening it while signed in here "
                "finishes the claim."
            }

            @if let Some(notice) = notice {
                (notice)
            }

            form class="form-stack" method="post" action="/claim/email" {
                div class="field" {
                    label for="email" { "Play account email" }
                    input type="email" id="email" name="email" autocomplete="email" required;
                }
                button type="submit" class="btn solid" { "Email me a claim link" }
            }

            p class="fine alt" {
                "Know your play password? "
                a href="/claim" { "Claim with it directly" }
                "."
            }
        }
    }
}

/// The one response POST /claim/email ever gives about the lookup, so the
/// form can't be used to probe which play emails exist.
fn email_claim_sent_notice() -> Markup {
    html! {
        div class="form-ok" role="status" {
            "If that address matches an unclaimed play account, a claim "
            "link is on its way. It works once, expires in 30 minutes, "
            "and only completes on this Battlesnake account."
        }
    }
}

/// GET /claim/email — request form for the recovery link.
pub async fn email_claim_page(
    CurrentUser(_user): CurrentUser,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    Ok(page_factory.create_page(
        "Claim by Email".to_string(),
        Box::new(email_claim_form(None)),
    ))
}

#[derive(Deserialize)]
pub struct EmailClaimForm {
    pub email: String,
}

/// POST /claim/email — maybe send a one-time claim link.
pub async fn submit_email_claim(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    page_factory: PageFactory,
    Form(form): Form<EmailClaimForm>,
) -> ServerResult<axum::response::Response, StatusCode> {
    // Shares the claim_attempts budget with the password form: both flows
    // probe the same "which emails exist" surface, so they spend the same
    // per-user and per-email allowances. Record-before-check, as ever.
    let counts =
        imported_account::record_and_count_claim_attempts(&state.db, user.user_id, &form.email)
            .await
            .wrap_err("Failed to record claim attempt")?;
    if counts.by_user > MAX_ATTEMPTS_PER_USER_PER_HOUR
        || counts.by_email > MAX_ATTEMPTS_PER_EMAIL_PER_HOUR
    {
        tracing::warn!(
            event_type = "email_claim_rate_limited",
            user_id = %user.user_id,
            by_user = counts.by_user,
            by_email = counts.by_email,
            "email claim rate limited"
        );
        return Ok(page_factory
            .create_page(
                "Claim by Email".to_string(),
                Box::new(email_claim_form(Some(html! {
                    div class="form-error" role="alert" {
                        "Too many attempts. Try again in an hour, or reach out on "
                        a href="/discord" { "Discord" }
                        " for help."
                    }
                }))),
            )
            .into_response());
    }

    let candidates = imported_account::find_unclaimed_by_email(&state.db, &form.email)
        .await
        .wrap_err("Failed to look up imported account")?;

    // Case-variant duplicates are possible; with no password to
    // disambiguate, prefer an account whose email play had verified.
    let target = candidates
        .iter()
        .find(|a| a.is_email_verified)
        .or_else(|| candidates.first());

    if let Some(account) = target {
        let event = crate::notifications::NewNotification {
            user_id: user.user_id,
            kind: crate::notifications::NotificationKind::ClaimVerification,
            title: "Finish claiming your Battlesnake account".to_string(),
            body: format!("Claim verification requested for {}.", account.username),
            link: None,
            email: Some(crate::notifications::NewEmail {
                subject: None,
                text: None,
                html_body: None,
                recipient: crate::notifications::EmailRecipient::Override(account.email.clone()),
                claim_imported_account_id: Some(account.imported_account_id),
                notification_email_request_id: None,
                recovery_user_id: None,
            }),
        };
        if let Err(error) = crate::notifications::record(&state.db, event).await {
            tracing::error!(
                error = format!("{error:#}"),
                "Failed to record claim verification notification"
            );
        }

        tracing::info!(
            event_type = "email_claim_link_requested",
            user_id = %user.user_id,
            "email claim link requested"
        );
    } else {
        tracing::info!(
            event_type = "email_claim_no_match",
            user_id = %user.user_id,
            "email claim requested for unknown or claimed email"
        );
    }

    // Uniform response whether or not anything matched or sent.
    Ok(page_factory
        .create_page(
            "Claim by Email".to_string(),
            Box::new(email_claim_form(Some(email_claim_sent_notice()))),
        )
        .into_response())
}

#[derive(Deserialize)]
pub struct VerifyQuery {
    pub token: String,
}

/// GET /claim/email/verify?token=… — confirmation page. The claim itself
/// happens on the POST below, so a link prefetched by a mail scanner (or
/// opened twice) consumes nothing.
pub async fn email_claim_verify_page(
    CurrentUser(_user): CurrentUser,
    page_factory: PageFactory,
    axum::extract::Query(query): axum::extract::Query<VerifyQuery>,
) -> ServerResult<impl IntoResponse, StatusCode> {
    Ok(page_factory.create_page(
        "Finish Claiming".to_string(),
        Box::new(html! {
            div class="form-page" {
                div class="crumb" { "Play migration" }
                div class="page-head" {
                    h1 { "Finish claiming your play account" }
                }
                p class="lede" {
                    "You're about to attach the play account from your claim "
                    "email to this Battlesnake login, bringing its snakes and "
                    "customization unlocks with it."
                }
                form class="form-stack" method="post" action="/claim/email/verify" {
                    input type="hidden" name="token" value=(query.token);
                    button type="submit" class="btn solid" { "Complete claim" }
                }
            }
        }),
    ))
}

#[derive(Deserialize)]
pub struct VerifyForm {
    pub token: String,
}

/// POST /claim/email/verify — redeem the one-time token and claim.
pub async fn complete_email_claim(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    page_factory: PageFactory,
    flasher: Flasher,
    Form(form): Form<VerifyForm>,
) -> ServerResult<axum::response::Response, StatusCode> {
    // One uniform failure page for unknown/expired/used/wrong-user tokens;
    // the CAS inside `consume` decides, we don't say which check failed.
    let failed = |page_factory: PageFactory| {
        page_factory
            .create_page(
                "Finish Claiming".to_string(),
                Box::new(html! {
                    div class="form-page" {
                        div class="crumb" { "Play migration" }
                        div class="page-head" {
                            h1 { "That link didn't work" }
                        }
                        p class="lede" {
                            "The claim link is invalid, expired, already used, "
                            "or was requested from a different Battlesnake account. "
                            "You can "
                            a href="/claim/email" { "request a fresh one" }
                            "."
                        }
                    }
                }),
            )
            .into_response()
    };

    let outcome = imported_account::redeem_email_claim(&state.db, &form.token, user.user_id)
        .await
        .wrap_err("Failed to claim imported account via email link")?;

    let summary = match outcome {
        imported_account::EmailClaimOutcome::InvalidToken
        | imported_account::EmailClaimOutcome::AlreadyClaimed => {
            // Unknown/expired/used/wrong-user token, or the account got
            // claimed between link request and click (e.g. by GitHub
            // auto-link in another session — the token is spent either
            // way; a claimed account has nothing left to unlock).
            return Ok(failed(page_factory));
        }
        imported_account::EmailClaimOutcome::Claimed(summary) => summary,
    };

    cja::product_event!(
        name: "play_claim_succeeded",
        user_id: Some(&user.user_id),
        message: "play account claimed via email link",
        properties: {
            snakes = summary.snakes_created,
            grants = summary.grants_created,
        }
    );

    state
        .discord
        .notify_account_claimed(&summary.username, summary.snakes_created);

    flasher
        .add_flash(format!(
            "Welcome back, {}! Brought over {} snake(s) and {} customization unlock(s).",
            summary.username, summary.snakes_created, summary.grants_created
        ))
        .await?;
    Ok(Redirect::to("/battlesnakes").into_response())
}

// ---------------------------------------------------------------------------
// Verified-email claim offer (DEV-2852, decision 7): after a native user
// verifies their email (or any user with a confirmed email), offer the
// unclaimed play accounts matching that email case-insensitively.
// Offer-only, never auto-claim. Branching: 1 match → single offer; 2 with
// exactly one having staged snakes → offer that one; otherwise (both or
// neither with snakes, or 3+) a picker with one claim button per row.
// The POST validates only unclaimed + case-insensitive email match — never
// the branch the GET chose (claiming the other row of a pair later "just
// works" since it remains an unclaimed match).
// ---------------------------------------------------------------------------

/// One claim-button form row for the offer/picker pages. `waiting` picks
/// the single-offer copy ("N snake(s) waiting to come over") over the
/// picker row copy ("@name — N snake(s)").
fn claim_button_row(candidate: &ClaimCandidate, waiting: bool) -> Markup {
    let action = format!("/claim/verified/{}", candidate.imported_account_id);
    html! {
        div class="claim-candidate" style="margin: 12px 0;" {
            p style="margin: 0 0 8px; font-size: 16px;" {
                strong { "@" (candidate.username) }
                " — " (candidate.snake_count) " snake(s)"
                @if waiting { " waiting to come over" }
            }
            form method="post" action=(action) {
                button type="submit" class="btn solid" style="min-height: 44px; font-size: 16px;" {
                    "Claim @" (candidate.username)
                }
            }
        }
    }
}

/// GET /claim/verified — offer play accounts matching the signed-in user's
/// verified email.
pub async fn verified_claim_page(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    let email = notification_email::settings(&state.db, user.user_id)
        .await?
        .confirmed_email;
    let Some(email) = email else {
        let page = page_factory.create_page(
            "Claim your play account".to_string(),
            Box::new(html! {
                div class="form-page" style="max-width: 480px;" {
                    h1 { "Verify an email address first" }
                    p { "Verify an email address on your profile first, then come back here to see whether a play account matches it." }
                    a href="/me" class="btn" style="min-height: 44px; font-size: 16px;" { "Go to your profile" }
                }
            }),
        );
        return Ok(page);
    };

    let candidates = imported_account::claim_candidates_by_email(&state.db, &email).await?;

    let body = if candidates.is_empty() {
        html! {
            div class="form-page" style="max-width: 480px;" {
                div class="page-head" {
                    h1 { "No matching play account" }
                }
                p { "No unclaimed play account matches " (email) "." }
                div class="cta-row" {
                    a href="/claim" class="btn" style="min-height: 44px; font-size: 16px;" { "Other claim options" }
                    a href="/me" class="btn" style="min-height: 44px; font-size: 16px;" { "Your profile" }
                }
            }
        }
    } else {
        // One candidate, or exactly one of two carrying staged snakes: a
        // single offer for that one. Otherwise (both or neither with
        // snakes, or 3+): a picker with one claim button per row.
        let with_snakes = candidates.iter().filter(|c| c.snake_count > 0).count();
        let single = candidates.len() == 1 || (candidates.len() == 2 && with_snakes == 1);
        if single {
            let offer = candidates
                .iter()
                .find(|c| c.snake_count > 0)
                .unwrap_or(&candidates[0]);
            html! {
                div class="form-page" style="max-width: 480px;" {
                    div class="page-head" {
                        h1 { "Claim your play account" }
                    }
                    p class="lede" {
                        "A play account for " (email) " is waiting to come over:"
                    }
                    (claim_button_row(offer, true))
                    p class="fine" {
                        "Its snakes, profile, and customization unlocks move to this Battlesnake account."
                    }
                }
            }
        } else {
            html! {
                div class="form-page" style="max-width: 480px;" {
                    div class="page-head" {
                        h1 { "Pick the play account to claim" }
                    }
                    p class="lede" {
                        "More than one play account matches " (email) ". Pick the one that's yours — the others stay available here."
                    }
                    @for candidate in &candidates {
                        (claim_button_row(candidate, false))
                    }
                }
            }
        }
    };
    let page = page_factory.create_page("Claim your play account".to_string(), Box::new(body));
    Ok(page)
}

/// POST /claim/verified/{id} — claim one play account, validated only by
/// unclaimed + case-insensitive email match with the user's verified email
/// (never by which branch the GET page chose).
pub async fn claim_verified_account(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    flasher: Flasher,
    Path(imported_account_id): Path<Uuid>,
) -> ServerResult<Redirect, StatusCode> {
    let confirmed = notification_email::settings(&state.db, user.user_id)
        .await?
        .confirmed_email;
    let Some(confirmed) = confirmed else {
        flasher
            .error("Verify an email address on your profile first.")
            .await?;
        return Ok(Redirect::to("/me"));
    };

    // The POST validates with the SAME predicate as the GET page: the
    // account must exist, be unclaimed, and match the user's verified
    // email case-insensitively — never which branch the GET chose. The
    // match lives in SQL (lower(email) = lower($2)), not a Rust
    // comparison.
    let account = sqlx::query!(
        "SELECT imported_account_id FROM imported_accounts
         WHERE imported_account_id = $1
           AND claimed_by_user_id IS NULL
           AND lower(email) = lower($2)",
        imported_account_id,
        confirmed,
    )
    .fetch_optional(&state.db)
    .await
    .wrap_err("Failed to fetch play account for verified claim")?;
    if account.is_none() {
        flasher
            .error("That play account doesn't match your verified email.")
            .await?;
        return Ok(Redirect::to("/claim/verified"));
    }

    let summary = imported_account::claim_account(&state.db, imported_account_id, user.user_id)
        .await
        .wrap_err("Failed to claim imported account via verified email")?;

    let Some(summary) = summary else {
        flasher
            .error("That account was just claimed. If that wasn't you, reach out on Discord.")
            .await?;
        return Ok(Redirect::to("/claim/verified"));
    };

    cja::product_event!(
        name: "play_claim_succeeded",
        user_id: Some(&user.user_id),
        message: "play account claimed via verified email",
        properties: {
            snakes = summary.snakes_created,
            grants = summary.grants_created,
        }
    );

    state
        .discord
        .notify_account_claimed(&summary.username, summary.snakes_created);

    flasher
        .add_flash(format!(
            "Welcome back, {}! Brought over {} snake(s) and {} customization unlock(s).",
            summary.username, summary.snakes_created, summary.grants_created
        ))
        .await?;
    Ok(Redirect::to("/battlesnakes"))
}

#[cfg(test)]
mod tests {
    use axum::{
        body::{Body, to_bytes},
        http::{Method, Request, StatusCode, header},
    };
    use sqlx::PgPool;
    use tower::ServiceExt as _;

    use crate::{
        models::claim_email_token,
        routes::test_support::{
            create_native_user_session, create_user_session, session_user_id, signed_session_cookie,
        },
        state::AppState,
    };

    const PROMPT_TITLE: &str = "Played on play.battlesnake.com?";

    fn app(state: &AppState) -> axum::Router {
        crate::routes::routes(state.clone())
            .expect("asset router")
            .into_router()
    }

    async fn send(
        app: &axum::Router,
        method: Method,
        path: &str,
        session_cookie: Option<&str>,
    ) -> axum::response::Response {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(session_cookie) = session_cookie {
            builder = builder.header(
                header::COOKIE,
                format!(
                    "{}={session_cookie}",
                    crate::models::session::SESSION_COOKIE_NAME
                ),
            );
        }
        app.clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn post_form(
        app: &axum::Router,
        path: &str,
        cookie: &str,
        form: &str,
    ) -> axum::response::Response {
        app.clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .header(
                        header::COOKIE,
                        format!("{}={cookie}", crate::models::session::SESSION_COOKIE_NAME),
                    )
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(form.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn seed_play_account(pool: &PgPool, suffix: i32) -> cja::Result<uuid::Uuid> {
        let id = sqlx::query_scalar!(
            "INSERT INTO imported_accounts (play_user_id, play_account_id, email, username, password_hash, is_email_verified)
             VALUES ($1, $2, $3, $4, $5, true) RETURNING imported_account_id",
            format!("claim-route-user-{suffix}"),
            format!("claim-route-account-{suffix}"),
            format!("play-{suffix}@example.com"),
            format!("play-{suffix}"),
            "pbkdf2_sha256$260000$saltysalt$fdr4GEVFxx0kLHYGvrnFQUyTekgaAA8DbWRR6Z+A7/A=",
        )
        .fetch_one(pool)
        .await?;
        Ok(id)
    }

    async fn seed_claim_assets(
        pool: &PgPool,
        account_id: uuid::Uuid,
        suffix: i32,
        snakes: usize,
        grants: usize,
    ) -> cja::Result<()> {
        for index in 0..snakes {
            sqlx::query!(
                "INSERT INTO imported_snakes (imported_account_id, play_snake_id, name, url, head, tail, color, is_public, engine_region)
                 VALUES ($1, $2, 'Imported snake', 'https://s.example', 'default', 'default', '#123456', true, 'us-west1')",
                account_id,
                format!("claim-route-snake-{suffix}-{index}"),
            )
            .execute(pool)
            .await?;
        }
        for (kind, slug) in [("head", "alligator"), ("tail", "alligator")]
            .into_iter()
            .take(grants)
        {
            sqlx::query!(
                "INSERT INTO imported_grants (imported_account_id, customization_type, slug)
                 VALUES ($1, $2, $3)",
                account_id,
                kind,
                slug,
            )
            .execute(pool)
            .await?;
        }
        Ok(())
    }

    async fn assert_claim_materialized(
        pool: &PgPool,
        account_id: uuid::Uuid,
        user_id: uuid::Uuid,
        snakes: i64,
        grants: i64,
    ) -> cja::Result<()> {
        let claimed_by: Option<uuid::Uuid> = sqlx::query_scalar!(
            "SELECT claimed_by_user_id FROM imported_accounts WHERE imported_account_id = $1",
            account_id,
        )
        .fetch_one(pool)
        .await?;
        assert_eq!(claimed_by, Some(user_id));
        let materialized_snakes: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!" FROM imported_snakes WHERE imported_account_id = $1 AND materialized_battlesnake_id IS NOT NULL"#,
            account_id,
        )
        .fetch_one(pool)
        .await?;
        assert_eq!(materialized_snakes, snakes);
        let materialized_grants: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!" FROM customization_grants WHERE user_id = $1 AND source = 'play_import'"#,
            user_id,
        )
        .fetch_one(pool)
        .await?;
        assert_eq!(materialized_grants, grants);
        Ok(())
    }

    async fn assert_claim_notice(
        pool: &PgPool,
        user_id: uuid::Uuid,
        address: &str,
    ) -> cja::Result<()> {
        let rows = sqlx::query!(
            "SELECT n.kind, e.recipient_override, j.name
             FROM notifications n
             JOIN notification_emails e USING (notification_id)
             JOIN jobs j ON j.payload->>'notification_id' = n.notification_id::text
             WHERE n.user_id = $1 AND n.kind = 'play_account_claimed'",
            user_id,
        )
        .fetch_all(pool)
        .await?;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].kind, "play_account_claimed");
        assert_eq!(rows[0].recipient_override.as_deref(), Some(address));
        assert_eq!(rows[0].name, "SendNotificationEmailJob");
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn email_claim_request_has_uniform_response_and_only_match_queues_delivery(
        pool: PgPool,
    ) -> cja::Result<()> {
        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);
        let session = create_user_session(&pool, 1673110, false).await;
        let user_id = session_user_id(&pool, session).await;
        let cookie = signed_session_cookie(&state, session);
        let account_id = seed_play_account(&pool, 110).await?;

        let match_response = post_form(
            &app,
            "/claim/email",
            &cookie,
            "email=play-110%40example.com",
        )
        .await;
        let match_status = match_response.status();
        let match_body = to_bytes(match_response.into_body(), usize::MAX).await?;
        let miss_response =
            post_form(&app, "/claim/email", &cookie, "email=absent%40example.com").await;
        assert_eq!(match_status, miss_response.status());
        let miss_body = to_bytes(miss_response.into_body(), usize::MAX).await?;
        assert_eq!(
            match_body, miss_body,
            "matched and unknown addresses must render the same response"
        );

        let notices = sqlx::query!(
            "SELECT n.kind, n.user_id, e.recipient_override, e.claim_imported_account_id, j.name
             FROM notifications n JOIN notification_emails e USING (notification_id)
             JOIN jobs j ON j.payload->>'notification_id' = n.notification_id::text",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert_eq!(notices[0].kind, "claim_verification");
        assert_eq!(notices[0].user_id, user_id);
        assert_eq!(
            notices[0].recipient_override.as_deref(),
            Some("play-110@example.com")
        );
        assert_eq!(notices[0].claim_imported_account_id, Some(account_id));
        assert_eq!(notices[0].name, "SendNotificationEmailJob");
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn password_and_email_link_claim_routes_queue_original_play_address(
        pool: PgPool,
    ) -> cja::Result<()> {
        let capture = crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);
        let session = create_user_session(&pool, 1673111, false).await;
        let user_id = session_user_id(&pool, session).await;
        let cookie = signed_session_cookie(&state, session);
        let account_id = seed_play_account(&pool, 111).await?;
        seed_claim_assets(&pool, account_id, 111, 2, 1).await?;
        let response = post_form(
            &app,
            "/claim",
            &cookie,
            "email=play-111%40example.com&password=hunter2",
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_claim_notice(&pool, user_id, "play-111@example.com").await?;
        assert_claim_materialized(&pool, account_id, user_id, 2, 1).await?;
        let events = capture.events("play_claim_succeeded", user_id);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].get("snakes").map(String::as_str), Some("2"));
        assert_eq!(events[0].get("grants").map(String::as_str), Some("1"));
        assert!(!events[0].contains_key("play_username"));

        let session = create_user_session(&pool, 1673112, false).await;
        let user_id = session_user_id(&pool, session).await;
        let cookie = signed_session_cookie(&state, session);
        let account_id = seed_play_account(&pool, 112).await?;
        seed_claim_assets(&pool, account_id, 112, 1, 2).await?;
        let mut connection = pool.acquire().await?;
        let token = claim_email_token::create(&mut connection, account_id, user_id).await?;
        drop(connection);
        let response = post_form(
            &app,
            "/claim/email/verify",
            &cookie,
            &format!("token={token}"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_claim_notice(&pool, user_id, "play-112@example.com").await?;
        assert_claim_materialized(&pool, account_id, user_id, 1, 2).await?;
        let events = capture.events("play_claim_succeeded", user_id);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].get("snakes").map(String::as_str), Some("1"));
        assert_eq!(events[0].get("grants").map(String::as_str), Some("2"));
        assert!(!events[0].contains_key("play_username"));
        Ok(())
    }

    /// DEV-2185: the token CAS and the claim body share one transaction, so
    /// a failure inside the claim rolls the consume back — the link
    /// survives a transient error instead of being burned by it (a fresh
    /// link costs one of 5 hourly claim attempts).
    #[sqlx::test(migrations = "../migrations")]
    async fn email_claim_failure_rolls_back_token_so_link_survives(
        pool: PgPool,
    ) -> cja::Result<()> {
        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);
        let session = create_user_session(&pool, 1674101, false).await;
        let user_id = session_user_id(&pool, session).await;
        let cookie = signed_session_cookie(&state, session);
        let account_id = seed_play_account(&pool, 101).await?;
        sqlx::query!(
            "INSERT INTO imported_snakes (imported_account_id, play_snake_id, name, url, head, tail, color, is_public, engine_region)
             VALUES ($1, 'snake-1', 'n', 'https://s.example', 'default', 'default', '#123456', true, 'us-west1')",
            account_id,
        )
        .execute(&pool)
        .await?;

        let mut connection = pool.acquire().await?;
        let token = claim_email_token::create(&mut connection, account_id, user_id).await?;
        drop(connection);

        // Force a mid-claim failure: materializing the staged snake aborts.
        // (DDL through `query!` is precedented: oauth_tests.rs does exactly
        // this CREATE/DROP FUNCTION + TRIGGER pair.)
        sqlx::query!(
            "CREATE FUNCTION battlesnakes_insert_boom() RETURNS trigger
             LANGUAGE plpgsql AS 'BEGIN RAISE EXCEPTION ''boom''; END'"
        )
        .execute(&pool)
        .await?;
        sqlx::query!(
            "CREATE TRIGGER fail_battlesnakes_insert BEFORE INSERT ON battlesnakes
             FOR EACH ROW EXECUTE FUNCTION battlesnakes_insert_boom()"
        )
        .execute(&pool)
        .await?;

        let response = post_form(
            &app,
            "/claim/email/verify",
            &cookie,
            &format!("token={token}"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

        // The link survived: neither the token nor the account transitioned.
        let token_unused: bool = sqlx::query_scalar!(
            r#"SELECT used_at IS NULL AS "token_unused!" FROM claim_email_tokens
             WHERE imported_account_id = $1 AND requested_by_user_id = $2"#,
            account_id,
            user_id,
        )
        .fetch_one(&pool)
        .await?;
        assert!(token_unused, "transient claim failure burned the link");
        let unclaimed: bool = sqlx::query_scalar!(
            r#"SELECT claimed_by_user_id IS NULL AS "unclaimed!" FROM imported_accounts WHERE imported_account_id = $1"#,
            account_id,
        )
        .fetch_one(&pool)
        .await?;
        assert!(unclaimed);

        // Repair the failure mode: the SAME link now completes the claim.
        sqlx::query!("DROP TRIGGER fail_battlesnakes_insert ON battlesnakes")
            .execute(&pool)
            .await?;
        sqlx::query!("DROP FUNCTION battlesnakes_insert_boom()")
            .execute(&pool)
            .await?;
        let response = post_form(
            &app,
            "/claim/email/verify",
            &cookie,
            &format!("token={token}"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|l| l.to_str().ok())
            .map(str::to_string);
        assert_eq!(location.as_deref(), Some("/battlesnakes"));

        let token_used: bool = sqlx::query_scalar!(
            r#"SELECT used_at IS NOT NULL AS "token_used!" FROM claim_email_tokens
             WHERE imported_account_id = $1 AND requested_by_user_id = $2"#,
            account_id,
            user_id,
        )
        .fetch_one(&pool)
        .await?;
        assert!(token_used);
        let claimed_by: Option<uuid::Uuid> = sqlx::query_scalar!(
            "SELECT claimed_by_user_id FROM imported_accounts WHERE imported_account_id = $1",
            account_id,
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(claimed_by, Some(user_id));
        let materialized: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!" FROM imported_snakes
             WHERE imported_account_id = $1 AND materialized_battlesnake_id IS NOT NULL"#,
            account_id,
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(materialized, 1);
        Ok(())
    }

    async fn profile_html(app: &axum::Router, session_cookie: &str) -> String {
        let response = send(app, Method::GET, "/me", Some(session_cookie)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn profile_shows_claim_prompt_until_dismissed(db: sqlx::PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let app = app(&state);
        let session = create_user_session(&db, 31001, false).await;
        let cookie = signed_session_cookie(&state, session);

        let page = profile_html(&app, &cookie).await;
        assert!(page.contains(PROMPT_TITLE));
        for target in [
            r#"href="/login""#,
            r#"href="/claim""#,
            r#"href="/claim/email""#,
            r#"action="/claim/dismiss-prompt""#,
        ] {
            assert!(page.contains(target), "claim prompt is missing {target}");
        }

        let dismissed = send(&app, Method::POST, "/claim/dismiss-prompt", Some(&cookie)).await;
        assert_eq!(dismissed.status(), StatusCode::SEE_OTHER);
        assert_eq!(dismissed.headers()[header::LOCATION], "/me");

        let page = profile_html(&app, &cookie).await;
        assert!(page.contains("My Profile"));
        assert!(!page.contains(PROMPT_TITLE));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn profile_hides_claim_prompt_once_claimed(db: sqlx::PgPool) {
        let state = AppState::test_from_pool(db.clone());
        let app = app(&state);
        let session = create_user_session(&db, 31002, false).await;
        let user_id = session_user_id(&db, session).await;
        sqlx::query!(
            "INSERT INTO imported_accounts
                 (play_user_id, play_account_id, email, username, claimed_by_user_id, claimed_at)
             VALUES ('usr_31002', 'act_31002', 'p31002@example.com', 'p31002', $1, NOW())",
            user_id,
        )
        .execute(&db)
        .await
        .unwrap();

        let page = profile_html(&app, &signed_session_cookie(&state, session)).await;
        assert!(page.contains("My Profile"));
        assert!(!page.contains(PROMPT_TITLE));
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn dismissing_claim_prompt_requires_sign_in(db: sqlx::PgPool) {
        let state = AppState::test_from_pool(db);
        let response = send(&app(&state), Method::POST, "/claim/dismiss-prompt", None).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    // -----------------------------------------------------------------
    // DEV-2852: the verified-email claim offer and its decision-7
    // branches, plus login-method-agnostic password/email-link claims.
    // -----------------------------------------------------------------

    /// A native user with a pending verification request and a seeded
    /// token; returns (session, user_id, cookie).
    async fn native_user_with_pending(
        state: &AppState,
        pool: &PgPool,
        username: &str,
        email: &str,
    ) -> cja::Result<(uuid::Uuid, uuid::Uuid, String, String)> {
        let session = create_native_user_session(pool, username).await;
        let user_id = session_user_id(pool, session).await;
        let cookie = signed_session_cookie(state, session);
        let mut tx = pool.begin().await?;
        crate::models::notification_email::request_confirmation(&mut tx, user_id, email).await?;
        tx.commit().await?;
        let secret = crate::models::notification_email::new_secret();
        sqlx::query!(
            "UPDATE notification_email_requests SET token_hash = $2, expires_at = NOW() + INTERVAL '24 hours' WHERE request_id = (SELECT pending_notification_email_request_id FROM users WHERE user_id = $1)",
            user_id,
            crate::models::notification_email::hash_secret(&secret),
        )
        .execute(pool)
        .await?;
        Ok((session, user_id, cookie, secret))
    }

    async fn flash_of(pool: &PgPool, session_id: uuid::Uuid) -> Option<String> {
        sqlx::query_scalar!(
            "SELECT flash_message FROM sessions WHERE session_id = $1",
            session_id,
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn seed_account_with_email(
        pool: &PgPool,
        play_user_id: &str,
        email: &str,
        username: &str,
        password_hash: &str,
    ) -> cja::Result<uuid::Uuid> {
        let id = sqlx::query_scalar!(
            "INSERT INTO imported_accounts (play_user_id, play_account_id, email, username, password_hash, is_email_verified)
             VALUES ($1, $2, $3, $4, $5, true) RETURNING imported_account_id",
            play_user_id,
            format!("{play_user_id}-account"),
            email,
            username,
            password_hash,
        )
        .fetch_one(pool)
        .await?;
        Ok(id)
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn confirm_with_no_matches_goes_home(pool: PgPool) -> cja::Result<()> {
        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);
        let (_session, _user_id, cookie, secret) =
            native_user_with_pending(&state, &pool, "claim-no-match", "claim-no@example.com")
                .await?;

        let response = post_form(
            &app,
            "/settings/notification-email/confirm",
            &cookie,
            &format!("token={secret}"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/me");
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn confirm_with_one_match_offers_claim(pool: PgPool) -> cja::Result<()> {
        let capture = crate::test_capture::Capture::shared();
        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);
        let (session, user_id, cookie, secret) =
            native_user_with_pending(&state, &pool, "claim-one", "play-9@example.com").await?;
        let account_id = seed_account_with_email(
            &pool,
            "claim-one-user",
            "PLAY-9@Example.com",
            "play-9",
            "unused",
        )
        .await?;
        seed_claim_assets(&pool, account_id, 901, 2, 1).await?;

        let response = post_form(
            &app,
            "/settings/notification-email/confirm",
            &cookie,
            &format!("token={secret}"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/claim/verified");

        // The offer page: a single row and a single claim button.
        let page = send(&app, Method::GET, "/claim/verified", Some(&cookie)).await;
        assert_eq!(page.status(), StatusCode::OK);
        let body = to_bytes(page.into_body(), usize::MAX).await?;
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("@play-9"), "{body}");
        assert!(body.contains("2 snake(s)"), "{body}");
        assert_eq!(
            body.matches(&format!(r#"action="/claim/verified/{account_id}""#))
                .count(),
            1,
            "{body}"
        );

        // POST the button: the claim tail matches the other paths.
        let response = post_form(&app, &format!("/claim/verified/{account_id}"), &cookie, "").await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/battlesnakes");
        assert!(
            flash_of(&pool, session)
                .await
                .unwrap()
                .contains("Welcome back"),
            "flash"
        );
        assert_claim_materialized(&pool, account_id, user_id, 2, 1).await?;
        assert_claim_notice(&pool, user_id, "PLAY-9@Example.com").await?;
        let events = capture.events("play_claim_succeeded", user_id);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].get("snakes").map(String::as_str), Some("2"));
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn two_matches_one_with_snakes_offers_only_that_one(pool: PgPool) -> cja::Result<()> {
        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);
        let (_session, _user_id, cookie, secret) =
            native_user_with_pending(&state, &pool, "claim-two", "play-9@example.com").await?;
        let with_snakes = seed_account_with_email(
            &pool,
            "claim-two-a",
            "PLAY-9@Example.com",
            "play-9",
            "unused",
        )
        .await?;
        let without = seed_account_with_email(
            &pool,
            "claim-two-b",
            "play-9@example.com",
            "play-9b",
            "unused",
        )
        .await?;
        seed_claim_assets(&pool, with_snakes, 902, 1, 0).await?;

        let response = post_form(
            &app,
            "/settings/notification-email/confirm",
            &cookie,
            &format!("token={secret}"),
        )
        .await;
        assert_eq!(response.headers()[header::LOCATION], "/claim/verified");

        let page = send(&app, Method::GET, "/claim/verified", Some(&cookie)).await;
        let body = to_bytes(page.into_body(), usize::MAX).await?;
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("@play-9"), "{body}");
        assert!(
            !body.contains("play-9b"),
            "the snake-less row is not offered: {body}"
        );

        // Claiming the snake-less id DIRECTLY still works — it remains an
        // unclaimed match ("claiming the other later just works").
        let user_id = _user_id;
        let response = post_form(&app, &format!("/claim/verified/{without}"), &cookie, "").await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/battlesnakes");
        assert_claim_materialized(&pool, without, user_id, 0, 0).await?;
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn two_matches_both_with_snakes_render_a_picker(pool: PgPool) -> cja::Result<()> {
        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);
        let (_session, user_id, cookie, secret) =
            native_user_with_pending(&state, &pool, "claim-picker", "play-9@example.com").await?;
        let first = seed_account_with_email(
            &pool,
            "claim-picker-a",
            "PLAY-9@Example.com",
            "play-9",
            "unused",
        )
        .await?;
        let second = seed_account_with_email(
            &pool,
            "claim-picker-b",
            "play-9@example.com",
            "play-9b",
            "unused",
        )
        .await?;
        seed_claim_assets(&pool, first, 903, 1, 0).await?;
        seed_claim_assets(&pool, second, 904, 1, 0).await?;

        let response = post_form(
            &app,
            "/settings/notification-email/confirm",
            &cookie,
            &format!("token={secret}"),
        )
        .await;
        assert_eq!(response.headers()[header::LOCATION], "/claim/verified");

        // The picker: one claim button per row.
        let page = send(&app, Method::GET, "/claim/verified", Some(&cookie)).await;
        let body = to_bytes(page.into_body(), usize::MAX).await?;
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("Pick the play account to claim"), "{body}");
        assert!(body.contains("@play-9"), "{body}");
        assert!(body.contains("@play-9b"), "{body}");
        assert_eq!(
            body.matches(r#"action="/claim/verified/"#).count(),
            2,
            "{body}"
        );

        // Claim one; the other remains unclaimed and claimable.
        let response = post_form(&app, &format!("/claim/verified/{first}"), &cookie, "").await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/battlesnakes");
        assert_claim_materialized(&pool, first, user_id, 1, 0).await?;
        let claimed: Option<uuid::Uuid> = sqlx::query_scalar!(
            "SELECT claimed_by_user_id FROM imported_accounts WHERE imported_account_id = $1",
            second,
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(claimed, None, "the other row stays unclaimed");

        let response = post_form(&app, &format!("/claim/verified/{second}"), &cookie, "").await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/battlesnakes");
        assert_claim_materialized(&pool, second, user_id, 1, 0).await?;
        Ok(())
    }

    #[sqlx::test(migrations = "../migrations")]
    async fn verified_claim_post_rejects_non_matching_accounts(pool: PgPool) -> cja::Result<()> {
        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);
        let (session, user_id, cookie, secret) =
            native_user_with_pending(&state, &pool, "claim-mismatch", "mine@example.com").await?;
        let other = seed_account_with_email(
            &pool,
            "claim-mismatch-user",
            "someone-else@example.com",
            "someone-else",
            "unused",
        )
        .await?;
        let response = post_form(
            &app,
            "/settings/notification-email/confirm",
            &cookie,
            &format!("token={secret}"),
        )
        .await;
        // The user's verified email matches no seeded play account, so the
        // confirm redirect is /me (the same rule signup_tests asserts for
        // no-match verifications), not the claim offer.
        assert_eq!(response.headers()[header::LOCATION], "/me");

        // Unverified user (no confirmed email yet): directed to /me.
        let unverified = create_native_user_session(&pool, "claim-unverified").await;
        let unverified_cookie = signed_session_cookie(&state, unverified);
        let response = post_form(
            &app,
            &format!("/claim/verified/{other}"),
            &unverified_cookie,
            "",
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/me");
        assert_eq!(
            flash_of(&pool, unverified).await.as_deref(),
            Some("Verify an email address on your profile first.")
        );

        // Verified but non-matching account: refused, nothing claimed.
        let response = post_form(&app, &format!("/claim/verified/{other}"), &cookie, "").await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/claim/verified");
        assert_eq!(
            flash_of(&pool, session).await.as_deref(),
            Some("That play account doesn't match your verified email.")
        );
        let claimed: Option<uuid::Uuid> = sqlx::query_scalar!(
            "SELECT claimed_by_user_id FROM imported_accounts WHERE imported_account_id = $1",
            other,
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(claimed, None);
        let snakes: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!" FROM battlesnakes WHERE user_id = $1"#,
            user_id,
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(snakes, 0);
        Ok(())
    }

    /// Password and email-link claims are login-method-agnostic: both work
    /// for passkey-only (native) users.
    #[sqlx::test(migrations = "../migrations")]
    async fn password_and_email_link_claims_work_for_passkey_only_users(
        pool: PgPool,
    ) -> cja::Result<()> {
        let state = AppState::test_from_pool(pool.clone());
        let app = app(&state);

        // Password claim: native user, pbkdf2-hashed play account.
        let session = create_native_user_session(&pool, "passkey-password").await;
        let user_id = session_user_id(&pool, session).await;
        let cookie = signed_session_cookie(&state, session);
        let account_id = seed_play_account(&pool, 120).await?;
        seed_claim_assets(&pool, account_id, 120, 1, 0).await?;
        let response = post_form(
            &app,
            "/claim",
            &cookie,
            "email=play-120%40example.com&password=hunter2",
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_claim_materialized(&pool, account_id, user_id, 1, 0).await?;

        // Email-link claim: a second native user redeems a one-time token.
        let session = create_native_user_session(&pool, "passkey-email-link").await;
        let user_id = session_user_id(&pool, session).await;
        let cookie = signed_session_cookie(&state, session);
        let account_id = seed_play_account(&pool, 121).await?;
        seed_claim_assets(&pool, account_id, 121, 1, 0).await?;
        let mut connection = pool.acquire().await?;
        let token = claim_email_token::create(&mut connection, account_id, user_id).await?;
        drop(connection);
        let response = post_form(
            &app,
            "/claim/email/verify",
            &cookie,
            &format!("token={token}"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_claim_materialized(&pool, account_id, user_id, 1, 0).await?;
        Ok(())
    }
}
