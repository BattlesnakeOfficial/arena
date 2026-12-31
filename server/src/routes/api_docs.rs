//! Public API reference (DEV-3071): every token-usable endpoint under
//! `/api`, server-rendered at `/docs/api`. Route-coverage guarded: two
//! pure helpers in `routes/api/route_coverage_tests.rs`
//! (`undocumented_routes`, `pill_mismatches`) assert every non-admin
//! route on the `api_routes` builder appears in [`api_docs_content`]'s
//! output as exactly one `ep-route` heading, and that each endpoint's
//! permission pill matches the coverage table; two mutation tests prove
//! those helpers bite. An inline test below asserts every endpoint
//! block carries an example.

use axum::http::StatusCode;
use axum::response::IntoResponse;
use maud::{Markup, html};

use crate::{
    components::page_factory::PageFactory, errors::ServerResult, models::api_token::Permission,
};

pub const API_DOCS_PATH: &str = "/docs/api";

pub async fn api_docs_page(
    page_factory: PageFactory,
) -> ServerResult<impl IntoResponse, StatusCode> {
    Ok(page_factory
        .create_page("API Reference".to_string(), Box::new(api_docs_content()))
        .with_description(
            "Reference for the Battlesnake API: authentication with API tokens, \
             every endpoint, permissions, examples, and rate limits.",
        ))
}

/// The page body. `pub` so route_coverage_tests can render it directly.
pub fn api_docs_content() -> Markup {
    html! {
        div class="guide api-docs" data-testid="api-docs" {
            div class="page-head" {
                h1 { "API Reference" }
                div class="sub" {
                    "The Battlesnake API: manage your battlesnakes, start and
                     follow games, and read leaderboards — with a personal API
                     token or the battlesnake CLI."
                }
            }
            p {
                "Everything is served from " code { "https://arena.battlesnake.com" }
                " and speaks JSON. Common tasks are easiest with the "
                a href="#cli" { "battlesnake CLI" }
                "; scripts can talk to the endpoints below with a personal API
                 token. Read "
                a href="#authentication" { "Authentication" }
                " first — most endpoints need one."
            }
            (toc())
            (authentication_section())
            (rate_limits_section())
            (cli_section())
            (errors_section())
            (me_section())
            (snakes_section())
            (games_section())
            (public_games_section())
            (challenges_section())
            (leaderboards_section())
            (tokens_section())
            (stats_section())
        }
    }
}

fn toc() -> Markup {
    html! {
        nav class="guide-toc" aria-label="On this page" {
            ul {
                li { a href="#authentication" { "Authentication" } }
                li { a href="#rate-limits" { "Rate limits" } }
                li { a href="#cli" { "The battlesnake CLI" } }
                li { a href="#errors" { "Errors" } }
                li { a href="#me" { "Your profile" } }
                li { a href="#snakes" { "Battlesnakes" } }
                li { a href="#games" { "Games" } }
                li { a href="#public-games" { "Public game data" } }
                li { a href="#challenges" { "Solo Challenges" } }
                li { a href="#leaderboards" { "Leaderboards" } }
                li { a href="#tokens" { "Tokens" } }
                li { a href="#stats" { "Platform stats" } }
            }
        }
    }
}

fn authentication_section() -> Markup {
    html! {
        section #authentication class="guide-section" aria-labelledby="h2-authentication" {
            h2 #h2-authentication { "Authentication" }
            p {
                "Create a token under "
                a href="/settings/api-tokens" { "Settings \u{2192} API tokens" }
                " or with " code { "POST /api/tokens" } " below. The token is a
                 64-hex secret shown exactly once, at creation — copy it then."
            }
            p {
                "Send it on every request as "
                code { "Authorization: Bearer <secret>" }
                ". A signed-in browser session cookie also works: API routes
                 accept either."
            }
            p {
                "Each token carries a set of permissions. Requests that lack
                 the permission an endpoint needs get "
                code { "403" } " with a body naming it, e.g. "
                code { "missing permission: games.read" } "."
            }
            (permissions_table())
            p {
                "A token can be snake-scoped: " code { "snake_access" } " of "
                code { "\"all\"" } " (the default when omitted) or "
                code { "\"selected\"" } " limits the five per-snake
                 permissions (" code { "snake.url.read" } ", "
                code { "snake.url.write" } ", " code { "snake.edit" } ", "
                code { "snake.delete" } ", " code { "snake.compete" } ") to
                 the snakes you pick. The selection doesn't limit starting or
                 reading games, which work with any of your snakes — and can
                 use any public snake too."
            }
            p {
                "Requests with a token are limited per account — see "
                a href="/rate-limits" { "API & Rate Limits" }
                "."
            }
        }
    }
}

/// The 13 permissions, generated from `Permission::ALL` so the names can't
/// drift from the wire format.
fn permissions_table() -> Markup {
    html! {
        div class="table-scroll" {
            table class="data" {
                thead {
                    tr {
                        th { "Permission" }
                        th { "What it allows" }
                    }
                }
                tbody {
                    @for permission in Permission::ALL {
                        tr {
                            td { code { (permission.as_str()) } }
                            td { (permission.description()) }
                        }
                    }
                }
            }
        }
        p class="guide-muted" {
            code { "admin" } " can only be granted by admins."
        }
    }
}

fn rate_limits_section() -> Markup {
    let multiplier = crate::rate_limit::POLICY.signed_in_multiplier;
    html! {
        section #rate-limits class="guide-section" aria-labelledby="h2-rate-limits" {
            h2 #h2-rate-limits { "Rate limits" }
            p {
                "Anonymous requests are limited per IP address; requests with
                 a token are limited per account, at " (multiplier) "\u{00D7}
                 the anonymous limits. Going over returns " code { "429" } "
                 with a " code { "Retry-After" } " header (seconds) — wait at
                 least that long before retrying. Game creation has its own
                 per-account budget, shared with the web flow. The full table
                 is on the "
                a href="/rate-limits" { "API & Rate Limits" }
                " page, and the "
                a href="https://battlesnakeofficial.github.io/arena/" {
                    "spec report"
                }
                " links each rule to the code and tests behind it."
            }
        }
    }
}

fn cli_section() -> Markup {
    html! {
        section #cli class="guide-section" aria-labelledby="h2-cli" {
            h2 #h2-cli { "The battlesnake CLI" }
            p {
                "The easiest path for common tasks is the "
                code { "battlesnake" } " CLI: sign in once, then list snakes,
                 list games, and start games without handling tokens or JSON
                 yourself."
            }
            pre { code {
                "battlesnake auth login\n\
                 battlesnake snakes list\n\
                 battlesnake games list --snake <id> --limit 50\n\
                 battlesnake games create --snakes id1,id2"
            } }
            p {
                "Prebuilt binaries for every platform are on the "
                a href="https://github.com/BattlesnakeOfficial/arena/releases" {
                    "releases page"
                }
                "; the CLI's source and README live in the "
                a href="https://github.com/BattlesnakeOfficial/arena/tree/main/cli" {
                    "cli directory"
                }
                ". With Rust installed: "
                code {
                    "cargo install --locked --git \
                     https://github.com/BattlesnakeOfficial/arena battlesnake"
                }
                "."
            }
        }
    }
}

fn errors_section() -> Markup {
    html! {
        section #errors class="guide-section" aria-labelledby="h2-errors" {
            h2 #h2-errors { "Errors" }
            p {
                "Error responses are plain text: the body names the problem,
                 e.g. " code { "missing permission: games.read" } " or "
                code { "Snake not found or not accessible" } "."
            }
            (error_codes_table())
        }
    }
}

fn error_codes_table() -> Markup {
    html! {
        div class="table-scroll" {
            table class="data" {
                thead {
                    tr {
                        th { "Status" }
                        th { "Meaning" }
                    }
                }
                tbody {
                    tr { td { code { "400" } } td { "Invalid parameter — the plain-text body names the field" } }
                    tr { td { code { "401" } } td { "Missing, invalid, or revoked token (" code { "Invalid or revoked token" } ")" } }
                    tr { td { code { "403" } } td { "Token lacks the permission (" code { "missing permission: games.read" } ") or an account gate (verify your email)" } }
                    tr { td { code { "404" } } td { "Not found — or not yours (no existence oracle for other players' resources)" } }
                    tr { td { code { "410" } } td { "Gone — the resource is soft-deleted (" code { "Battlesnake deleted" } ")" } }
                    tr { td { code { "409" } } td { "Conflict (duplicate snake name, retired snake, active tournament)" } }
                    tr { td { code { "422" } } td { "Malformed JSON body" } }
                    tr { td { code { "429" } } td { "Rate limited — " code { "Retry-After" } " header, wait at least that long" } }
                }
            }
        }
    }
}

fn me_section() -> Markup {
    html! {
        section #me class="guide-section" aria-labelledby="h2-me" {
            h2 #h2-me { "Your profile" }
            (endpoint(
                "GET",
                "/api/me",
                Some("profile.read"),
                html! {
                    p {
                        "Your profile. The " code { "email" } " key appears only
                         when the token also has " code { "email.read" } " ("
                        code { "null" } " when unset); empty profile fields
                         serialize as " code { "null" } "."
                    }
                    (example(
                        "curl -s -H \"Authorization: Bearer $TOKEN\" https://arena.battlesnake.com/api/me",
                        r#"{
  "id": "d1d0d306-a3f4-4a2b-8b9c-1e2f3a4b5c6d",
  "username": "sergii",
  "display_name": "Sergii",
  "avatar_url": "https://avatars.githubusercontent.com/u/1234?v=4",
  "pronouns": null,
  "country": "UA",
  "profile_url": "https://arena.battlesnake.com/users/sergii",
  "created_at": "2026-09-14T10:12:33Z"
}"#,
                    ))
                },
            ))
        }
    }
}

fn snakes_section() -> Markup {
    html! {
        section #snakes class="guide-section" aria-labelledby="h2-snakes" {
            h2 #h2-snakes { "Battlesnakes" }

            (endpoint(
                "GET",
                "/api/snakes",
                Some("snakes.read"),
                html! {
                    p {
                        "Your snakes. " code { "url" } " is present only if the
                         token also has " code { "snake.url.read" } " and access
                         to that snake."
                    }
                    (example(
                        "curl -s -H \"Authorization: Bearer $TOKEN\" https://arena.battlesnake.com/api/snakes",
                        r#"[
  {
    "id": "9b2f6c1e-0000-4a2b-8b9c-1e2f3a4b5c6d",
    "name": "my-snake",
    "is_public": true,
    "engine_region": "us-west1",
    "created_at": "2026-11-02T09:00:00Z",
    "updated_at": "2026-12-01T09:00:00Z",
    "retired_at": null
  }
]"#,
                    ))
                },
            ))

            (endpoint(
                "GET",
                "/api/snakes/standings",
                Some("snakes.read"),
                html! {
                    p { "All your snakes, including retired snakes, regardless of token selection. An empty account returns []. Unregistered snakes have an empty standings array." }
                    p { "Each registration uses the rankings default season, either the current season or the latest ended season. Without either, season_id is null. Missing entries have a null leaderboard_entry_id, null score and zero games. An active board has a current season and no admin pause. is_public means publicly listed." }
                    p { "Ranked entries have a one-based rank across the full ladder. Placement entries show min_games. A disabled registration during a current season is paused even during placement. Ended seasons retain their results." }
                    (example(
                        "curl -s -H \"Authorization: Bearer $TOKEN\" https://arena.battlesnake.com/api/snakes/standings",
                        r#"[
  {
    "battlesnake_id": "4a3ad2fb-13f9-403e-b19b-b00b9ce657b4",
    "standings": [
      {
        "leaderboard": {
          "id": "5ace0e66-ace2-49d2-abad-eea5157e83db",
          "name": "Spring",
          "game_type": "Standard",
          "board_size": "11x11",
          "match_size": 4,
          "active": true,
          "is_public": true,
          "created_at": "2026-01-01T00:00:00Z"
        },
        "season_id": "5786cc61-c9bb-4a25-af74-008fb3b979cc",
        "leaderboard_entry_id": "0d3f3f5e-6f1b-4c39-9a53-7a0f2f3b8f11",
        "status": "ranked",
        "score": 32.5,
        "games_played": 22,
        "rank": 150
      },
      {
        "leaderboard": {
          "id": "fa48d16b-b840-4142-ab74-e6cb720d3b01",
          "name": "Summer",
          "game_type": "Standard",
          "board_size": "11x11",
          "match_size": 4,
          "active": false,
          "is_public": true,
          "created_at": "2026-01-01T00:00:00Z"
        },
        "season_id": null,
        "leaderboard_entry_id": null,
        "status": "placement",
        "score": null,
        "games_played": 0,
        "min_games": 10
      },
      {
        "leaderboard": {
          "id": "c998ec42-42f1-46c6-8fba-14367a614baa",
          "name": "Winter",
          "game_type": "Standard",
          "board_size": "11x11",
          "match_size": 4,
          "active": true,
          "is_public": false,
          "created_at": "2026-01-01T00:00:00Z"
        },
        "season_id": "bf07292f-67d6-42f9-ba16-83c6d614f2e3",
        "leaderboard_entry_id": "b81c7d52-2f0e-4c1c-8d5a-61e0a9f4c2d7",
        "status": "paused",
        "score": 12.5,
        "games_played": 6
      }
    ]
  }
]"#,
                    ))
                },
            ))

            (endpoint(
                "POST",
                "/api/snakes",
                Some("snakes.create"),
                html! {
                    p { "Creates a snake. Responds " code { "201" } " with the created snake (same shape as the list above)." }
                    (params_table(&[
                        ("name", "required", "Unique name for your account"),
                        ("url", "required (https)", "Where your snake's server runs"),
                        ("is_public", "bool, default false", "Public snakes can join open ladders"),
                        ("engine_region", "\"us-west1\" (default) | \"us-east4\" | \"europe-west4\"", "Region games run in"),
                    ]))
                    (example(
                        r#"curl -s -X POST \
    -H "Authorization: Bearer $TOKEN" \
    -H "Content-Type: application/json" \
    -d '{"name":"my-snake","url":"https://my-snake.example","is_public":true}' \
    https://arena.battlesnake.com/api/snakes"#,
                        r#"{
  "id": "9b2f6c1e-0000-4a2b-8b9c-1e2f3a4b5c6d",
  "name": "my-snake",
  "is_public": true,
  "engine_region": "us-west1",
  "created_at": "2026-12-12T12:00:00Z",
  "updated_at": "2026-12-12T12:00:00Z",
  "retired_at": null
}"#,
                    ))
                    p class="guide-muted" { "Errors: " code { "400" } " name/URL validation, " code { "403" } " email unverified, " code { "409" } " you already have a snake with that name." }
                },
            ))

            (endpoint(
                "GET",
                "/api/snakes/{id}",
                Some("snakes.read"),
                html! {
                    p {
                        "One of your snakes. Another player's snake — even a
                         public one — is " code { "404" } ": there is no
                         existence oracle for snakes you don't own. The
                         response is the same single-object shape as "
                        code { "GET /api/snakes" } "."
                    }
                    (example(
                        "curl -s -H \"Authorization: Bearer $TOKEN\" https://arena.battlesnake.com/api/snakes/9b2f6c1e-...",
                        r#"{
  "id": "9b2f6c1e-0000-4a2b-8b9c-1e2f3a4b5c6d",
  "name": "my-snake",
  "is_public": true,
  "engine_region": "us-west1",
  "created_at": "2026-11-02T09:00:00Z",
  "updated_at": "2026-12-01T09:00:00Z",
  "retired_at": null
}"#,
                    ))
                },
            ))

            (endpoint(
                "PUT",
                "/api/snakes/{id}",
                Some("snake.url.write / snake.edit"),
                html! {
                    p {
                        "Updates a snake you own. The permission depends on
                         the fields you touch: changing " code { "url" } "
                         needs " code { "snake.url.write" } "; changing "
                        code { "name" } ", " code { "is_public" } ", or "
                        code { "engine_region" } " needs "
                        code { "snake.edit" } ". Responds " code { "200" } "
                         with the updated snake."
                    }
                    (params_table(&[
                        ("name", "optional", "New unique name"),
                        ("url", "optional (https)", "New server URL — needs snake.url.write"),
                        ("is_public", "optional bool", "Visibility"),
                        ("engine_region", "optional", "One of the three regions"),
                    ]))
                    p class="guide-muted" { "All fields optional; only provided fields change. An empty body needs " code { "snake.edit" } "." }
                    (example(
                        r#"curl -s -X PUT \
    -H "Authorization: Bearer $TOKEN" \
    -H "Content-Type: application/json" \
    -d '{"is_public":false}' \
    https://arena.battlesnake.com/api/snakes/9b2f6c1e-..."#,
                        r#"{
  "id": "9b2f6c1e-0000-4a2b-8b9c-1e2f3a4b5c6d",
  "name": "my-snake",
  "is_public": false,
  "engine_region": "us-west1",
  "created_at": "2026-11-02T09:00:00Z",
  "updated_at": "2026-12-13T09:30:00Z",
  "retired_at": null
}"#,
                    ))
                    p class="guide-muted" { "Errors: " code { "400" } ", " code { "404" } ", " code { "409" } " (name taken)." }
                },
            ))

            (endpoint(
                "PUT",
                "/api/snakes/{id}/hosting",
                Some("snake.url.write"),
                html! {
                    p {
                        "For hosting providers: marks a snake as hosted. Only
                         hosting-provider OAuth clients may call it — a
                         personal token gets " code { "403" } " ("
                        code { "only hosting provider apps can mark hosting" }
                        "). Empty body; responds " code { "204 No Content" } "."
                    }
                    (example(
                        r#"curl -s -X PUT -H "Authorization: Bearer $HOSTING_APP_TOKEN" \
    https://arena.battlesnake.com/api/snakes/9b2f6c1e-.../hosting"#,
                        "204 No Content (empty body)",
                    ))
                    p class="guide-muted" { "Errors: " code { "409" } " if the snake is already hosted by another provider, or its URL changed since the request (retry)." }
                },
            ))

            (endpoint(
                "DELETE",
                "/api/snakes/{id}",
                Some("snake.delete"),
                html! {
                    p {
                        "Deletes a snake you own. " code { "204 No Content" } ".
                         OAuth-client tokens may only delete snakes their own
                         client created."
                    }
                    (example(
                        "curl -s -X DELETE -H \"Authorization: Bearer $TOKEN\" https://arena.battlesnake.com/api/snakes/9b2f6c1e-...",
                        "204 No Content (empty body)",
                    ))
                    p class="guide-muted" { "Errors: " code { "409" } " if the snake is registered in an open or running tournament (withdraw first)." }
                },
            ))
        }
    }
}

fn games_section() -> Markup {
    html! {
        section #games class="guide-section" aria-labelledby="h2-games" {
            h2 #h2-games { "Games" }

            (endpoint(
                "POST",
                "/api/games",
                Some("games.create"),
                html! {
                    p {
                        "Creates a game and queues it. The "
                        code { "snakes" } " array takes your own snakes or any
                         public snake that is not deleted and not retired;
                         anything else is " code { "400" } " ("
                        code { "Snake not found or not accessible" } "). Poll "
                        code { "POST /api/games/status" } " or open the game
                         page to follow it."
                    }
                    (params_table(&[
                        ("snakes", "array of 1\u{2013}4 snake UUIDs (solo: exactly 1)", "Your snakes, or eligible public ones"),
                        ("board", "\"7x7\" | \"11x11\" (default) | \"19x19\"", "Board size"),
                        ("game_type", "\"standard\" (default) | \"royale\" | \"constrictor\" | \"snail\" | \"solo\"", "Game rules"),
                    ]))
                    (example(
                        r#"curl -s -X POST \
    -H "Authorization: Bearer $TOKEN" \
    -H "Content-Type: application/json" \
    -d '{"snakes":["9b2f6c1e-...","7c1e0a2b-..."]}' \
    https://arena.battlesnake.com/api/games"#,
                        r#"{
  "id": "2f764ee7-1247-4d41-b1b5-c121daa20ba0",
  "status": "waiting"
}"#,
                    ))
                    p class="guide-muted" { "Errors: " code { "400" } " (bad board/type/snake count, or a snake that is unknown, someone else's private snake, deleted, or retired), " code { "403" } " email unverified, " code { "429" } " game-creation budget (with " code { "Retry-After" } ")." }
                },
            ))

            (endpoint(
                "GET",
                "/api/games",
                Some("games.read"),
                html! {
                    p {
                        "Lists the games your snakes played, newest first: this is
                         the endpoint for \"which games did I play?\". There is no
                         pagination yet; use " code { "limit" } " to cap how
                         many come back."
                    }
                    (params_table(&[
                        ("snake_id", "snake UUID", "Filter to games one of your snakes (or any public snake) played"),
                        ("limit", "default 20, max 100", "How many games to return"),
                    ]))
                    (example(
                        "curl -s -H \"Authorization: Bearer $TOKEN\" \"https://arena.battlesnake.com/api/games?limit=2\"",
                        r#"[
  {
    "id": "2f764ee7-1247-4d41-b1b5-c121daa20ba0",
    "status": "finished",
    "winner": "9b2f6c1e-0000-4a2b-8b9c-1e2f3a4b5c6d",
    "snakes": [
      { "id": "9b2f6c1e-...", "name": "my-snake" },
      { "id": "7c1e0a2b-...", "name": "rival-snake" }
    ],
    "board": "11x11",
    "game_type": "Standard",
    "created_at": "2026-12-10T18:02:11Z",
    "updated_at": "2026-12-10T18:03:44Z",
    "enqueued_at": "2026-12-10T18:02:12Z"
  }
]"#,
                    ))
                    p class="guide-muted" {
                        code { "status" } " is " code { "waiting" } " | "
                        code { "running" } " | " code { "finished" } " | "
                        code { "failed" } "; " code { "winner" } " is "
                        code { "null" } " until finished and " code { "null" }
                        " on a draw."
                    }
                },
            ))

            (endpoint(
                "GET",
                "/api/games/{id}/details",
                Some("games.read"),
                html! {
                    p {
                        "Any game by ID — not just games your snakes played.
                         The full game, including every frame: one engine
                         frame object per turn."
                    }
                    (example(
                        "curl -s -H \"Authorization: Bearer $TOKEN\" https://arena.battlesnake.com/api/games/2f764ee7-.../details",
                        r#"{
  "id": "2f764ee7-1247-4d41-b1b5-c121daa20ba0",
  "status": "finished",
  "winner": "9b2f6c1e-0000-4a2b-8b9c-1e2f3a4b5c6d",
  "snakes": [ { "id": "9b2f6c1e-...", "name": "my-snake" } ],
  "frames": [ { "Turn": 0, "…": "…" } ],
  "board": "11x11",
  "game_type": "Standard",
  "created_at": "2026-12-10T18:02:11Z"
}"#,
                    ))
                },
            ))

            (endpoint(
                "POST",
                "/api/games/status",
                Some("games.read"),
                html! {
                    p {
                        "Batch status check — the polling companion to "
                        code { "POST /api/games" } ". Only games your snakes
                         played are returned; others are silently omitted."
                    }
                    (params_table(&[
                        ("game_ids", "array of game UUIDs, max 500", "Which games to check"),
                    ]))
                    (example(
                        r#"curl -s -X POST \
    -H "Authorization: Bearer $TOKEN" \
    -H "Content-Type: application/json" \
    -d '{"game_ids":["2f764ee7-..."]}' \
    https://arena.battlesnake.com/api/games/status"#,
                        r#"[
  {
    "id": "2f764ee7-1247-4d41-b1b5-c121daa20ba0",
    "status": "finished",
    "created_at": "2026-12-10T18:02:11Z",
    "updated_at": "2026-12-10T18:03:44Z",
    "enqueued_at": "2026-12-10T18:02:12Z"
  }
]"#,
                    ))
                },
            ))
        }
    }
}

fn public_games_section() -> Markup {
    html! {
        section #public-games class="guide-section" aria-labelledby="h2-public-games" {
            h2 #h2-public-games { "Public game data" }
            p {
                "Game data is public — these four endpoints need no token.
                 They use the engine's PascalCase shapes (the board viewer
                 and GIF exporter are built on them)."
            }

            (endpoint(
                "GET",
                "/api/games/{id}",
                None,
                html! {
                    p {
                        "A game in the engine-compatible board-viewer shape. "
                        code { "LastFrame" } " is omitted before turn 0."
                    }
                    (example(
                        "curl -s https://arena.battlesnake.com/api/games/2f764ee7-...",
                        r#"{
  "Game": { "ID": "2f764ee7-...", "Ruleset": { "name": "standard", "…": "…" }, "RulesetName": "standard", "Width": 11, "…": "…" },
  "LastFrame": { "Turn": 42, "…": "…" }
}"#,
                    ))
                },
            ))

            (endpoint(
                "GET",
                "/api/games/{id}/frames",
                None,
                html! {
                    p {
                        "Frame history, paged. " code { "Count" } " is the
                         number of frames in this page. Finished games never
                         change — cache them. Each snake's " code { "ID" }
                        " inside " code { "Snakes" } " is its per-game ID:
                         every snake gets a fresh one for each game, distinct
                         from the account snake ID from "
                        code { "GET /api/snakes" } "."
                    }
                    (params_table(&[
                        ("offset", "default 0", "Frame index to start from"),
                        ("limit", "default 100, max 100", "Frames per page"),
                    ]))
                    (example(
                        "curl -s \"https://arena.battlesnake.com/api/games/2f764ee7-.../frames?offset=0&limit=2\"",
                        r#"{
  "Count": 2,
  "Frames": [
    { "Turn": 0, "Snakes": [ { "ID": "b7e4d2a1-...", "Name": "my-snake", "…": "…" } ], "…": "…" },
    { "Turn": 1, "…": "…" }
  ]
}"#,
                    ))
                },
            ))

            (endpoint(
                "GET",
                "/api/games/{id}/events",
                None,
                html! {
                    p {
                        "WebSocket replay stream (curl can't speak WebSocket).
                         Streams one JSON message per event: "
                        code { "{\"Type\":\"frame\",\"Data\":{…}}" } " per
                         turn, " code { "{\"Type\":\"game_end\",\"Data\":{…}}" }
                        " at the end (then a normal close), "
                        code { "{\"Type\":\"error\",\"Data\":{\"message\":\"…\"}}" }
                        " on failure. " code { "startFrame" } " resumes a
                         replay at turn N. Replay sockets count against the "
                        a href="/rate-limits" { "replay concurrency limit" } "."
                    }
                    (example(
                        "websocat wss://arena.battlesnake.com/api/games/2f764ee7-.../events",
                        "{\"Type\":\"frame\",\"Data\":{\"Turn\":12,\"…\":\"…\"}}",
                    ))
                },
            ))

            (endpoint(
                "GET",
                "/api/games/{id}/move-request",
                None,
                html! {
                    p {
                        "The exact JSON body the engine sent (or would send)
                         to one snake on one turn, as a pretty-printed JSON
                         download (" code { "Content-Disposition" } "
                         attachment). Great for debugging your snake's
                         decisions."
                    }
                    p {
                        code { "you" } " takes the snake's per-game ID — the
                         " code { "ID" } " inside " code { "Snakes" } " in
                         that game's frames (the frames endpoint above, or
                         the board viewer), not the account snake ID: every
                         snake gets a fresh per-game ID for each game."
                    }
                    (params_table(&[
                        ("turn", "int, required", "Which turn's request"),
                        ("you", "per-game snake ID, required", "The snake's ID in that game's frames — Snakes[].ID, not your account snake ID"),
                    ]))
                    (example(
                        "curl -s \"https://arena.battlesnake.com/api/games/2f764ee7-.../move-request?turn=42&you=b7e4d2a1-...\"",
                        r#"{
  "board": { "…": "…" },
  "you": { "…": "…" }
}"#,
                    ))
                    p class="guide-muted" { code { "404" } " with a plain-text reason when the turn hasn't been played or the snake had no request." }
                },
            ))
        }
    }
}

fn challenges_section() -> Markup {
    html! {
        section #challenges class="guide-section" aria-labelledby="h2-challenges" {
            h2 #h2-challenges { "Solo Challenges" }

            (endpoint(
                "POST",
                "/api/challenges/{slug}/start",
                Some("games.create"),
                html! {
                    p {
                        "Starts a run of a "
                        a href="/challenges" { "solo challenge" }
                        ". The challenge's configured setup is used; board and
                         type can't be altered. The " code { "snake" } " must
                         be one of your battlesnakes — ownership is enforced
                         here, unlike " code { "POST /api/games" } ", which
                         accepts any eligible public snake, because challenge
                         scoring credits the snake's owner."
                    }
                    (params_table(&[
                        ("snake", "your snake's UUID, required", "Ownership is enforced"),
                        ("tier", "\"base\" (default) | \"hard\"", "Difficulty tier"),
                    ]))
                    (example(
                        r#"curl -s -X POST \
    -H "Authorization: Bearer $TOKEN" \
    -H "Content-Type: application/json" \
    -d '{"snake":"9b2f6c1e-..."}' \
    https://arena.battlesnake.com/api/challenges/<slug>/start"#,
                        r#"{
  "id": "2f764ee7-1247-4d41-b1b5-c121daa20ba0",
  "status": "waiting",
  "challenge": "<slug>",
  "tier": "base"
}"#,
                    ))
                    p class="guide-muted" { "Errors: " code { "404" } " for unknown or unreleased slugs; the same game-creation budget as " code { "POST /api/games" } "." }
                },
            ))
        }
    }
}

fn leaderboards_section() -> Markup {
    html! {
        section #leaderboards class="guide-section" aria-labelledby="h2-leaderboards" {
            h2 #h2-leaderboards { "Leaderboards" }

            (endpoint(
                "GET",
                "/api/leaderboards",
                None,
                html! {
                    p { "The public leaderboards." }
                    (example(
                        "curl -s https://arena.battlesnake.com/api/leaderboards",
                        r#"[
  {
    "id": "3c8d1e2f-0000-4a2b-8b9c-1e2f3a4b5c6d",
    "name": "Standard 11x11",
    "game_type": "Standard",
    "board_size": "11x11",
    "match_size": 4,
    "active": true,
    "created_at": "2026-08-01T00:00:00Z"
  }
]"#,
                    ))
                },
            ))

            (endpoint(
                "GET",
                "/api/leaderboards/{id}/rankings",
                None,
                html! {
                    p {
                        "One leaderboard's standings. Entries in "
                        code { "placement" } " haven't reached "
                        code { "min_games" } " yet; " code { "snake_name" }
                        ", " code { "owner" } ", and " code { "owner_name" }
                        " are " code { "null" } " for soft-deleted snakes. "
                        code { "ranked" } " orders by " code { "public_score" }
                        " (μ−3σ), with ties ordered by ascending entry UUID. Matchmaking uses the same score. Version changes and manual boosts raise τ from " (arena::rating_math::PUBLIC_DYNAMICS_FACTOR) " to " (arena::rating_math::PEAK_TAU) " for " (arena::rating_math::WINDOW_GAMES) " rated games. " code { "display_score" } " and "
                        code { "scores.weng_lin" } " repeat it."
                    }
                    (params_table(&[
                        ("sort", "\"rating\" (default) | \"food_eaten\"", "Sort order"),
                        ("season", "season UUID", "Defaults to the current or last season"),
                    ]))
                    (example(
                        "curl -s \"https://arena.battlesnake.com/api/leaderboards/3c8d1e2f-.../rankings?sort=rating\"",
                        r#"{
  "leaderboard_id": "3c8d1e2f-0000-4a2b-8b9c-1e2f3a4b5c6d",
  "leaderboard_name": "Standard 11x11",
  "min_games": 10,
  "ranked": [
    {
      "rank": 1,
      "battlesnake_id": "9b2f6c1e-0000-4a2b-8b9c-1e2f3a4b5c6d",
      "snake_name": "my-snake",
      "owner": "d1d0d306-...",
      "owner_name": "sergii",
      "deleted": false,
      "display_score": 1001.0,
      "public_score": 1001.0,
      "games_played": 120,
      "first_place_finishes": 40,
      "non_first_finishes": 80,
      "first_place_rate": 0.33,
      "scores": { "…": "…" }
    }
  ],
  "placement": [ { "…": "…" } ]
}"#,
                    ))
                },
            ))

            (endpoint(
                "GET",
                "/api/leaderboards/{id}/games",
                None,
                html! {
                    p {
                        "One leaderboard's recent and live games in a single
                         season, newest first. Failed games are never listed.
                         A league that only has future seasons returns "
                        code { "[]" } ". " code { "winner" } " is "
                        code { "null" } " until the game finishes and for a
                         draw; each snake's " code { "placement" } " is "
                        code { "null" } " until the game finishes."
                    }
                    (params_table(&[
                        ("status", "\"waiting\" | \"running\" | \"finished\"", "Omit to list all three"),
                        ("limit", "1–50, default 20", "Out-of-range values are clamped"),
                        ("season", "season UUID", "Defaults to the current or last season, as for rankings"),
                    ]))
                    (example(
                        r#"curl -s \
    "https://arena.battlesnake.com/api/leaderboards/3c8d1e2f-.../games?status=finished&limit=1""#,
                        r#"[
  {
    "id": "5a1c3e7b-0000-4a2b-8b9c-1e2f3a4b5c6d",
    "status": "finished",
    "winner": "9b2f6c1e-0000-4a2b-8b9c-1e2f3a4b5c6d",
    "snakes": [
      {
        "id": "9b2f6c1e-0000-4a2b-8b9c-1e2f3a4b5c6d",
        "name": "my-snake",
        "owner": "my-login",
        "owner_name": "My Name",
        "deleted": false,
        "placement": 1
      },
      { "…": "…" }
    ],
    "board": "11x11",
    "game_type": "Standard",
    "created_at": "2026-12-12T18:00:00Z",
    "updated_at": "2026-12-12T18:03:10Z",
    "finished_at": "2026-12-12T18:03:10Z"
  }
]"#,
                    ))
                    p class="guide-muted" { "Errors: " code { "400" } " (bad " code { "status" } ", " code { "limit" } ", or " code { "season" } "), " code { "404" } " " code { "Leaderboard not found" } " / " code { "Season not found" } "." }
                },
            ))

            (endpoint(
                "GET",
                "/api/leaderboards/{id}/entries/{battlesnake_id}/games",
                None,
                html! {
                    p {
                        "One entry's games on this leaderboard, newest first. It takes the
                         same " code { "status" } ", " code { "limit" } ", and "
                        code { "season" } " params and returns the same shape as
                         the leaderboard's games list above."
                    }
                    (example(
                        r#"curl -s \
    "https://arena.battlesnake.com/api/leaderboards/3c8d1e2f-.../entries/9b2f6c1e-.../games?status=running""#,
                        r#"[
  {
    "id": "7d2e4f6a-0000-4a2b-8b9c-1e2f3a4b5c6d",
    "status": "running",
    "winner": null,
    "snakes": [ { "…": "…" } ],
    "board": "11x11",
    "game_type": "Standard",
    "created_at": "2026-12-12T18:10:00Z",
    "updated_at": "2026-12-12T18:10:42Z",
    "finished_at": null
  }
]"#,
                    ))
                    p class="guide-muted" { "Errors: " code { "400" } ", " code { "404" } " " code { "Entry not found" } " when the snake has no entry in the selected season; " code { "Leaderboard not found" } " / " code { "Season not found" } " as above." }
                },
            ))

            (highlights_endpoint())

            (endpoint(
                "GET",
                "/api/customizations/art",
                None,
                html! {
                    p {
                        "Every released head and tail as vector art, keyed by the slug a
                         game frame carries in " code { "HeadType" } " / " code { "TailType" } ".
                         Each " code { "d" } " is absolute M/L/Q/C/Z path commands in a
                         100×100 box: heads face right, tails join the body on their left
                         edge and point right. Fill the base path with the snake's colour,
                         then paint each layer in its fixed " code { "fill" } " on top.
                         Unknown slugs should be drawn as " code { "default" } ". Responses
                         carry an " code { "ETag" } " (the " code { "version" } ") and are
                         cacheable for an hour."
                    }
                    (example(
                        r#"curl -s https://arena.battlesnake.com/api/customizations/art"#,
                        r##"{
  "version": "3f9a1c2b7d4e5f60",
  "heads": {
    "beluga": { "d": "M…Z", "fill_rule": "nonzero", "layers": [] },
    "beach-puffin-special": {
      "d": "M…Z",
      "fill_rule": "nonzero",
      "layers": [ { "fill": "#e84600", "d": "M…Z", "fill_rule": "evenodd" } ]
    }
  },
  "tails": { "swoop": { "d": "M…Z", "fill_rule": "nonzero", "layers": [] } }
}"##,
                    ))
                },
            ))

            (endpoint(
                "GET",
                "/api/leaderboards/{id}/entries/{battlesnake_id}/ratings",
                None,
                html! {
                    p {
                        "One entry's rating trajectory: the same data the entry
                         page's rating chart plots, one point per rated game,
                         in rating application order. " code { "public_score" }
                        " is μ−3σ after each game ("
                        code { "display_score" } " repeats it), so the newest
                         point matches the entry's " code { "rankings[].public_score" }
                        " for the same season. " code { "points" } " is capped
                         at the entry page chart's most recent games and is an
                         empty array for an entry with no rated games."
                    }
                    (params_table(&[
                        ("season", "season UUID", "Defaults to the current or last season, as for rankings"),
                    ]))
                    (example(
                        r#"curl -s "https://arena.battlesnake.com/api/leaderboards/3c8d1e2f-.../entries/9b2f6c1e-.../ratings""#,
                        r#"{
  "leaderboard_id": "3c8d1e2f-0000-4a2b-8b9c-1e2f3a4b5c6d",
  "season_id": "a1b2c3d4-0000-4a2b-8b9c-1e2f3a4b5c6d",
  "battlesnake_id": "9b2f6c1e-0000-4a2b-8b9c-1e2f3a4b5c6d",
  "points": [
    {
      "game_created_at": "2026-12-09T14:05:00Z",
      "display_score": 998.4,
      "public_score": 998.4
    },
    { "…": "…" }
  ]
}"#,
                    ))
                    p class="guide-muted" { "Errors: " code { "400" } " (bad " code { "season" } "), " code { "404" } " " code { "Leaderboard not found" } " / " code { "Season not found" } " / " code { "Entry not found" } ", " code { "410" } " " code { "Battlesnake deleted" } " for a soft-deleted snake (as on the entry page)." }
                },
            ))

            (endpoint(
                "POST",
                "/api/leaderboards/{id}/entries",
                Some("snake.compete"),
                html! {
                    p {
                        "Enters your snake on a leaderboard. Ownership is
                         enforced (" code { "403" } " "
                        code { "You don't own this battlesnake" } "
                         otherwise). " code { "leaderboard_entry_id" } " is "
                        code { "null" } " between seasons."
                    }
                    (params_table(&[
                        ("battlesnake_id", "your snake's UUID, required", "Ownership is enforced"),
                        ("invite_code", "optional", "Required to join a private leaderboard you're not a member of"),
                    ]))
                    (example(
                        r#"curl -s -X POST \
    -H "Authorization: Bearer $TOKEN" \
    -H "Content-Type: application/json" \
    -d '{"battlesnake_id":"9b2f6c1e-..."}' \
    https://arena.battlesnake.com/api/leaderboards/3c8d1e2f-.../entries"#,
                        r#"{
  "leaderboard_entry_id": "e4f9a7b2-0000-4a2b-8b9c-1e2f3a4b5c6d",
  "battlesnake_id": "9b2f6c1e-0000-4a2b-8b9c-1e2f3a4b5c6d",
  "display_score": 0.0,
  "games_played": 0,
  "first_place_finishes": 0,
  "non_first_finishes": 0,
  "active": true
}"#,
                    ))
                    p class="guide-muted" { "Errors: " code { "403" } " (email unverified / invite code), " code { "404" } ", " code { "409" } " retired snake (unretire first)." }
                },
            ))

            (endpoint(
                "DELETE",
                "/api/leaderboards/{id}/entries/{battlesnake_id}",
                Some("snake.compete"),
                html! {
                    p {
                        "Withdraws your snake from a leaderboard. "
                        code { "204 No Content" } "."
                    }
                    (example(
                        r#"curl -s -X DELETE -H "Authorization: Bearer $TOKEN" \
    https://arena.battlesnake.com/api/leaderboards/3c8d1e2f-.../entries/9b2f6c1e-..."#,
                        "204 No Content (empty body)",
                    ))
                    p class="guide-muted" { "Errors: " code { "404" } " if not registered." }
                },
            ))
        }
    }
}

/// Its own function to keep `leaderboards_section`'s `html!` body from
/// growing: large bodies push up rustc's memory.
fn highlights_endpoint() -> Markup {
    endpoint(
        "GET",
        "/api/highlights",
        None,
        html! {
            p {
                "Games worth watching from the latest weekly highlights, across
                 the public leaderboards. The window is one week, ending
                 Saturday 12:00 UTC. Before the first highlights exist, "
                code { "items" } " is empty and both window dates are "
                code { "null" } "."
            }
            p {
                code { "text" } " is plain text, not Markdown. It is written on
                 each request, so it can change between two reads of the same
                 week: names follow renames, and the \"on turn\" part of "
                code { "fumes" } " goes away once turn data is pruned after 30
                 days. Deleted snakes appear as \"Deleted snake\". New kinds may
                 be added, so show " code { "heading" } " and " code { "text" }
                " for a " code { "kind" } " you don't know."
            }
            p {
                code { "start_turn" } " is a good turn to start the replay from:
                 pass it as " code { "startFrame" } " to "
                code { "/api/games/{id}/events" } ". When it is " code { "null" }
                ", start a little before the end. Responses are cacheable for
                 five minutes."
            }
            p { "What " code { "value" } " means for each " code { "kind" } ":" }
            (params_table(&[
                ("throne", "null", "A leaderboard had a new #1"),
                ("newcomers", "null", "A new snake's first win"),
                ("upsets", "The winner's chance before the game, 0 to 1", "An unlikely winner"),
                ("photo_finishes", "Final turn", "A last-turn head-to-head won by one length"),
                ("mutual_destruction", "Final turn", "The last snakes went out together"),
                ("fumes", "The winner's health at the end", "A win with almost no health left"),
                ("hat_tricks", "Final turn", "The winner eliminated all three opponents"),
                ("marathons", "Final turn", "The longest game on this leaderboard that week"),
            ]))
            (example(
                "curl -s https://arena.battlesnake.com/api/highlights",
                r#"{
  "window_start": "2026-12-12T12:00:00Z",
  "window_end": "2026-12-19T12:00:00Z",
  "items": [
    {
      "kind": "photo_finishes",
      "heading": "Photo finishes",
      "leaderboard_id": "3c8d1e2f-0000-4a2b-8b9c-1e2f3a4b5c6d",
      "leaderboard_name": "Duels 11x11",
      "game_id": "5a1c3e7b-0000-4a2b-8b9c-1e2f3a4b5c6d",
      "text": "my-snake won a last-turn head-to-head on turn 853, longer by one.",
      "value": 853.0,
      "start_turn": 824
    }
  ]
}"#,
            ))
        },
    )
}

fn tokens_section() -> Markup {
    html! {
        section #tokens class="guide-section" aria-labelledby="h2-tokens" {
            h2 #h2-tokens { "Tokens" }

            (endpoint(
                "POST",
                "/api/tokens",
                Some("tokens.manage"),
                html! {
                    p {
                        "Creates a token. The " code { "201" } " response
                         includes " code { "secret" } " — the only time it is
                         ever shown."
                    }
                    (params_table(&[
                        ("name", "required", "Label for the token"),
                        ("permissions", "array of permission names", "See the table above"),
                        ("snake_access", "\"all\" | \"selected\"", "Defaults to \"all\" when omitted"),
                        ("snake_ids", "array of your snake UUIDs", "Required when \"selected\", must be empty when \"all\""),
                    ]))
                    (example(
                        r#"curl -s -X POST \
    -H "Authorization: Bearer $TOKEN" \
    -H "Content-Type: application/json" \
    -d '{"name":"CI","permissions":["games.read","snakes.read"],"snake_access":"all"}' \
    https://arena.battlesnake.com/api/tokens"#,
                        r#"{
  "id": "a5b6c7d8-0000-4a2b-8b9c-1e2f3a4b5c6d",
  "name": "CI",
  "secret": "<64-hex secret — copy it now>",
  "created_at": "2026-12-12T12:00:00Z",
  "permissions": ["games.read", "snakes.read"],
  "snake_access": "all",
  "snake_ids": []
}"#,
                    ))
                    p class="guide-muted" { "Errors: " code { "400" } " (missing/unknown permission name, bad snake_access, foreign snake_ids), " code { "403" } " (non-admin granting " code { "admin" } "; a token minting beyond its own scope)." }
                },
            ))

            (endpoint(
                "GET",
                "/api/tokens",
                Some("tokens.manage"),
                html! {
                    p {
                        "Your active tokens, no secrets. "
                        code { "last_used_at" } " is " code { "null" } " when
                         never used."
                    }
                    (example(
                        "curl -s -H \"Authorization: Bearer $TOKEN\" https://arena.battlesnake.com/api/tokens",
                        r#"[
  {
    "id": "a5b6c7d8-0000-4a2b-8b9c-1e2f3a4b5c6d",
    "name": "CI",
    "last_used_at": "2026-12-12T11:41:09Z",
    "created_at": "2026-12-12T12:00:00Z",
    "permissions": ["games.read", "snakes.read"],
    "snake_access": "all",
    "snake_ids": []
  }
]"#,
                    ))
                },
            ))

            (endpoint(
                "DELETE",
                "/api/tokens/{id}",
                Some("tokens.manage"),
                html! {
                    p {
                        "Revokes a token. " code { "204 No Content" } ". A
                         token can only revoke tokens within its own scope;
                         unknown or foreign tokens are " code { "404" } "."
                    }
                    (example(
                        "curl -s -X DELETE -H \"Authorization: Bearer $TOKEN\" https://arena.battlesnake.com/api/tokens/a5b6c7d8-...",
                        "204 No Content (empty body)",
                    ))
                },
            ))
        }
    }
}

fn stats_section() -> Markup {
    html! {
        section #stats class="guide-section" aria-labelledby="h2-stats" {
            h2 #h2-stats { "Platform stats" }

            (endpoint(
                "GET",
                "/api/stats",
                Some("admin"),
                html! {
                    p {
                        "The aggregate platform snapshot. Requires a token
                         with the " code { "admin" } " permission — only
                         admins can create one. Not for normal clients;
                         listed for completeness."
                    }
                    (example(
                        "curl -s -H \"Authorization: Bearer $ADMIN_TOKEN\" https://arena.battlesnake.com/api/stats",
                        r#"{
  "as_of_utc_date": "2026-12-12",
  "headlines": { "…": "…" },
  "daily_active_users": { "…": "…" }
}"#,
                    ))
                },
            ))
        }
    }
}

/// One endpoint block. The heading renders method + full path as ONE
/// contiguous string inside a single `code.ep-route` element — the drift
/// helpers needle on the full element `<code class="ep-route">METHOD
/// /api{path}</code>` and assert it appears EXACTLY once, so:
///   - never split method and path into separate elements;
///   - `class="ep-route"` is reserved for these headings and
///     `class="ep-perm"` for the pill below — a route or permission
///     mentioned in prose must use a plain `code` element (no class);
///   - the pill renders inside the SAME `h3`, immediately after the
///     heading, before the closing `</h3>` (the pill check slices from
///     the heading to that `</h3>`);
///   - build the heading text with `format!` + interpolation so route
///     braces (`{id}`) render verbatim.
fn endpoint(
    method: &'static str,
    path: &'static str,
    permission: Option<&'static str>,
    detail: Markup,
) -> Markup {
    html! {
        div class="ep" id=(endpoint_id(method, path)) {
            h3 {
                code class="ep-route" { (format!("{method} {path}")) }
                @match permission {
                    Some(p) => span class="ep-perm" { (p) },
                    None => span class="ep-perm pub" { "no token" },
                }
            }
            (detail)
        }
    }
}

/// Anchor slug, e.g. ("GET", "/api/games") -> "get-api-games". All 27 ids
/// in the endpoint inventory are distinct under this derivation.
fn endpoint_id(method: &str, path: &str) -> String {
    format!(
        "{}-{}",
        method.to_lowercase(),
        path.trim_start_matches('/')
            .replace('/', "-")
            .replace(['{', '}'], "")
    )
}

/// A curl example + its (trimmed) JSON response, as two labelled pre
/// blocks. EVERY endpoint block calls this (the events websocket passes
/// its `websocat` command as the "curl") — the inline test
/// `every_endpoint_block_has_an_example` asserts the count of `Example`
/// labels equals the count of endpoint headings, and
/// `every_endpoint_block_has_a_response_body` asserts the response half
/// is a real body (not a `//` comment), so a future block without either
/// fails CI.
fn example(curl: &str, response: &str) -> Markup {
    html! {
        p class="ep-label" { "Example" }
        pre { code { (curl) } }
        p class="ep-label" { "Response" }
        pre { code { (response) } }
    }
}

/// (name, value, description) rows, rendered as a `table.data` inside
/// `.table-scroll` (both classes exist in arena.css).
fn params_table(rows: &[(&str, &str, &str)]) -> Markup {
    html! {
        div class="table-scroll" {
            table class="data" {
                thead {
                    tr {
                        th { "Name" }
                        th { "Value" }
                        th { "Description" }
                    }
                }
                tbody {
                    @for (name, value, description) in rows {
                        tr {
                            td { code { (name) } }
                            td { (value) }
                            td { (description) }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_docs_content_renders_key_sections() {
        let html = api_docs_content().into_string();
        // Needles avoid `"`, `<`, `>`, and raw `&` — maud escapes those in
        // text (`&` renders as `&amp;`, e.g. in "API &amp; Rate Limits").
        for needle in [
            "API Reference",
            "Authentication",
            "Authorization: Bearer",
            r#"href="/settings/api-tokens""#,
            r#"href="/rate-limits""#,
            "battlesnake auth login",
            "Errors",
            "429",
            "The battlesnake CLI",
            "Rate limits",
            "Your profile",
            "Battlesnakes",
            "Public game data",
            "Solo Challenges",
            "Leaderboards",
            "Tokens",
            "Platform stats",
        ] {
            assert!(html.contains(needle), "missing {needle:?}");
        }
    }

    #[test]
    fn api_docs_content_names_every_permission() {
        let html = api_docs_content().into_string();
        for permission in Permission::ALL {
            assert!(
                html.contains(permission.as_str()),
                "missing permission {}",
                permission.as_str()
            );
        }
    }

    /// Every endpoint block needs exactly one example() call — the count of
    /// `Example` labels must equal the count of endpoint headings. A block
    /// added without an example fails here, and so does a block with two.
    #[test]
    fn every_endpoint_block_has_an_example() {
        let html = api_docs_content().into_string();
        let headings = html.matches(r#"<code class="ep-route">"#).count();
        let examples = html.matches(r#"<p class="ep-label">Example</p>"#).count();
        assert_eq!(
            examples, headings,
            "every endpoint block needs exactly one example() call — \
             {headings} headings, {examples} examples"
        );
    }

    /// Every endpoint block's Response section must carry a body, not a
    /// comment placeholder: the text between the `Response` label's
    /// `pre` and its closing tag is non-empty and does not start with `//`
    /// (a shell comment, not a payload). 204 endpoints document their empty
    /// body as the text "204 No Content", which passes. Splitting on the
    /// label is sound because maud renders `example()` with no whitespace
    /// between elements and escapes the payload, so it can never contain
    /// the `</code></pre>` sentinel.
    #[test]
    fn every_endpoint_block_has_a_response_body() {
        let html = api_docs_content().into_string();
        let headings = html.matches(r#"<code class="ep-route">"#).count();
        let mut bodies = 0;
        for block in html.split(r#"<p class="ep-label">Response</p>"#).skip(1) {
            let body = block
                .strip_prefix("<pre><code>")
                .and_then(|rest| rest.split("</code></pre>").next())
                .unwrap_or_default();
            assert!(
                !body.is_empty() && !body.starts_with("//"),
                "every Response section needs a real body, not a comment \
                 placeholder — found {body:?}"
            );
            bodies += 1;
        }
        assert_eq!(
            bodies, headings,
            "each endpoint block needs exactly one Response section — \
             {headings} headings, {bodies} response bodies"
        );
    }

    #[test]
    fn api_docs_content_has_one_representative_example_per_group() {
        let html = api_docs_content().into_string();
        // One needle per endpoint group (plus websocat for the events
        // example). `&` renders as `&amp;`, hence the query-string needle.
        for needle in [
            "api/me",
            "curl -s -X PUT",
            "api/games?limit=2",
            "offset=0&amp;limit=2",
            "api/challenges/",
            "sort=rating",
            "snake_access",
            "ADMIN_TOKEN",
            "websocat",
        ] {
            assert!(html.contains(needle), "missing example needle {needle:?}");
        }
    }

    #[test]
    fn api_docs_toc_links_all_resolve() {
        let html = api_docs_content().into_string();
        for id in [
            "authentication",
            "rate-limits",
            "cli",
            "errors",
            "me",
            "snakes",
            "games",
            "public-games",
            "challenges",
            "leaderboards",
            "tokens",
            "stats",
        ] {
            assert_eq!(
                html.matches(&format!(r#"id="{id}""#)).count(),
                1,
                "TOC target #{id} must resolve to exactly one element"
            );
        }
    }

    #[test]
    fn api_docs_never_says_arena() {
        // Belt-and-braces: branding_tests::anonymous_public_pages_carry_no_arena
        // covers the rendered page through the router; this catches the
        // content fn directly.
        let html = api_docs_content().into_string();
        assert!(
            !html.contains("Arena"),
            "the product is \"Battlesnake\", never standalone \"Arena\""
        );
    }
}
