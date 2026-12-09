use clap::{Parser, Subcommand};
use color_eyre::eyre::{Context as _, eyre};
use std::time::Duration;

// Library modules for the CLI binary
use arena_api_scope::Permission;
use battlesnake_cli::config::{AuthConfig, CliConfig};
use battlesnake_cli::output::{
    OutputFormat, format_timestamp, print_field, print_success, print_table, status_colored,
};

#[derive(Parser)]
#[command(name = "battlesnake")]
#[command(about = "Battlesnake CLI", long_about = None)]
#[command(version)] // CARGO_PKG_VERSION — must equal the cli-v<semver> tag (DEV-2149)
struct Cli {
    /// Output format: 'json' or 'human'. Default: human for TTY, json for pipes.
    #[arg(long, global = true)]
    format: Option<String>,

    /// Enable debug logging (play's verbose POST lines)
    // `global = true` like the Go CLI's cobra persistent flag, so it parses
    // both before and after the subcommand.
    #[arg(long, global = true)]
    verbose: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Authentication commands
    Auth {
        #[command(subcommand)]
        command: AuthCommands,
    },
    /// Show who you are logged in as
    Whoami,
    /// Battlesnake management commands
    Snakes {
        #[command(subcommand)]
        command: SnakesCommands,
    },
    /// Game management commands
    Games {
        #[command(subcommand)]
        command: GamesCommands,
    },
    /// Play a game of Battlesnake locally.
    Play {
        #[command(flatten)]
        args: battlesnake_cli::play::PlayArgs,
    },
    /// Display map information
    Map {
        #[command(subcommand)]
        command: Option<MapCommands>,
    },
    /// Generate shell completion scripts.
    Completion { shell: clap_complete::Shell },
}

#[derive(Subcommand)]
enum AuthCommands {
    /// Login via GitHub OAuth and store API token
    Login,
    /// Logout and clear stored token
    Logout,
    /// API token management
    Token {
        #[command(subcommand)]
        command: TokenCommands,
    },
}

#[derive(Subcommand)]
enum TokenCommands {
    /// Create a new API token
    Create {
        /// Name for the token (e.g., "My laptop", "CI")
        #[arg(short, long)]
        name: Option<String>,
        /// Permission to grant (repeatable). Combines with --all-permissions as a union.
        #[arg(long = "permission", value_name = "PERM")]
        permission: Vec<String>,
        /// Grant every non-admin permission (add --permission admin on top if you're an admin)
        #[arg(long)]
        all_permissions: bool,
        /// Restrict the token to these snake IDs (repeatable; omitted means all snakes)
        #[arg(long = "snake", value_name = "ID")]
        snake: Vec<String>,
    },
    /// List all active API tokens
    List,
    /// Revoke an API token
    Revoke {
        /// Token ID to revoke
        id: String,
    },
}

/// Build the `POST /api/tokens` body for `token create`. Snake IDs are
/// checked client-side; permission names go through as given, so the
/// server's 400 (which names the bad permission) is the single authority and
/// an older CLI can still request permissions a newer server added.
fn build_create_token_body(
    name: &str,
    permission: &[String],
    all_permissions: bool,
    snake: &[String],
) -> color_eyre::Result<serde_json::Value> {
    if permission.is_empty() && !all_permissions {
        return Err(eyre!(
            "pass --permission <p> (repeatable), --all-permissions, or both"
        ));
    }
    let mut permissions: Vec<String> = Vec::new();
    if all_permissions {
        permissions.extend(
            Permission::ALL
                .into_iter()
                .filter(|p| *p != Permission::Admin)
                .map(|p| p.as_str().to_string()),
        );
    }
    for permission_name in permission {
        // Union, de-duplicated (order-preserving).
        if !permissions.contains(permission_name) {
            permissions.push(permission_name.clone());
        }
    }
    if snake.is_empty() {
        Ok(serde_json::json!({
            "name": name,
            "permissions": permissions,
            "snake_access": "all",
        }))
    } else {
        let snake_ids: Vec<String> = snake
            .iter()
            .map(|id| {
                uuid::Uuid::parse_str(id)
                    .map(|id| id.to_string())
                    .map_err(|_| eyre!("invalid snake id: {id}"))
            })
            .collect::<color_eyre::Result<_>>()?;
        Ok(serde_json::json!({
            "name": name,
            "permissions": permissions,
            "snake_access": "selected",
            "snake_ids": snake_ids,
        }))
    }
}

/// Failure of a token-create request: either the server answered no
/// (status + body) or the request never landed.
#[derive(Debug)]
enum CreateTokenError {
    Status(reqwest::StatusCode, String),
    Transport(color_eyre::Report),
}

impl CreateTokenError {
    fn into_report(self) -> color_eyre::Report {
        match self {
            // The subset-rule 403: tokens minted before scoped permissions
            // lack email.read, so `--all-permissions` from one of them hits it.
            CreateTokenError::Status(status, body)
                if status == reqwest::StatusCode::FORBIDDEN
                    && body.contains("exceed this token's") =>
            {
                eyre!(
                    "Failed to create token: {status} - {body}\n\
                     A token can only create tokens within its own permissions and snake \
                     access. If you logged in before token permissions existed, run \
                     'battlesnake auth login' for a token with every permission."
                )
            }
            CreateTokenError::Status(status, body) => {
                eyre!("Failed to create token: {status} - {body}")
            }
            CreateTokenError::Transport(report) => report,
        }
    }
}

/// Send the token-create request. Split from `handle_token_command` so tests
/// can target a wiremock server (`CliConfig::load()` reads the real home
/// config, which is not injectable).
async fn post_create_token(
    base_url: &str,
    token: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value, CreateTokenError> {
    let response = reqwest::Client::new()
        .post(format!("{base_url}/api/tokens"))
        .bearer_auth(token)
        .json(body)
        .send()
        .await
        .map_err(|e| CreateTokenError::Transport(eyre!("Failed to create token: {e}")))?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(CreateTokenError::Status(status, body));
    }
    response
        .json()
        .await
        .map_err(|e| CreateTokenError::Transport(eyre!("Failed to parse token response: {e}")))
}

#[derive(Subcommand)]
enum SnakesCommands {
    /// List all your snakes
    List,
    /// Create a new snake
    Create {
        /// Name for the snake
        name: String,
        /// URL for the snake server
        url: String,
        /// Make the snake public (visible to other users)
        #[arg(long)]
        public: bool,
    },
    /// Show details of a snake
    Show {
        /// Snake ID
        id: String,
    },
    /// Edit an existing snake
    Edit {
        /// Snake ID
        id: String,
        /// New name for the snake
        #[arg(long)]
        name: Option<String>,
        /// New URL for the snake server
        #[arg(long)]
        url: Option<String>,
        /// Make the snake public
        #[arg(long, conflicts_with = "private")]
        public: bool,
        /// Make the snake private
        #[arg(long, conflicts_with = "public")]
        private: bool,
    },
    /// Delete a snake
    Delete {
        /// Snake ID
        id: String,
    },
}

/// Map commands — Go's `cli/commands/map.go`, `list.go`, `info.go`.
#[derive(Subcommand)]
enum MapCommands {
    /// List available game maps
    List,
    /// Display metadata for given map(s)
    Info {
        /// Display information for all maps
        #[arg(short = 'a', long)]
        all: bool,
        /// Map IDs to display
        #[arg(value_name = "MAP_NAME")]
        ids: Vec<String>,
    },
}

#[derive(Subcommand)]
enum GamesCommands {
    /// List your games
    List {
        /// Filter by snake ID
        #[arg(long)]
        snake: Option<String>,
        /// Maximum number of games to return
        #[arg(long, default_value = "20")]
        limit: u32,
    },
    /// Create a new game
    Create {
        /// Comma-separated snake IDs (required)
        #[arg(long)]
        snakes: String,
        /// Board size (7x7, 11x11, 19x19)
        #[arg(long, default_value = "11x11")]
        board: String,
        /// Game type (standard, royale, constrictor, snail)
        #[arg(long = "type", default_value = "standard")]
        game_type: String,
    },
    /// Show game details
    Show {
        /// Game ID
        id: String,
    },
    /// Watch a game
    Watch {
        /// Game ID
        id: String,
        /// Open in browser instead of polling
        #[arg(long)]
        web: bool,
    },
    /// Render an MP4 clip of a finished game's turn window (admin)
    Clip {
        /// Game ID (arena id or legacy Play id)
        id: String,
        /// First turn of the window (default: the last 30 turns)
        #[arg(long)]
        from: Option<i32>,
        /// Last turn of the window (default: the game's last turn)
        #[arg(long)]
        to: Option<i32>,
        /// Window length in turns (default 30, max 150; exclusive with --from)
        #[arg(long)]
        turns: Option<i32>,
        /// 9:16 1080x1920 instead of square 1080x1080
        #[arg(long)]
        vertical: bool,
        /// Reset a failed clip and re-render (a failed row is not retried without this)
        #[arg(long)]
        retry: bool,
        /// Poll until the render finishes, then download the MP4
        #[arg(long)]
        wait: bool,
        /// Give up waiting after this many seconds (with --wait). Renders
        /// run at nice-19 on a shared slot and can take tens of wall-minutes
        /// under load — a 150-turn window may need --timeout 3600. On
        /// timeout the render is NOT cancelled: re-run the same command to
        /// resume (a finished render is served from the cache).
        #[arg(long, default_value = "900")]
        timeout: u64,
        /// Output file (default: <game-id>-<from>-<to>-<variant>.mp4)
        #[arg(long)]
        out: Option<String>,
    },
}

#[tokio::main]
async fn main() -> color_eyre::Result<()> {
    color_eyre::install()?;

    let cli = Cli::parse();

    // Determine output format based on flag and TTY detection
    let output_format =
        OutputFormat::from_flag(cli.format.as_deref()).map_err(|e| eyre!("{}", e))?;

    match cli.command {
        Commands::Auth { command } => handle_auth_command(command).await?,
        Commands::Whoami => handle_whoami(output_format).await?,
        Commands::Snakes { command } => handle_snakes_command(command, output_format).await?,
        Commands::Games { command } => handle_games_command(command, output_format).await?,
        Commands::Play { args } => battlesnake_cli::play::run_play(args, cli.verbose).await,
        Commands::Map { command } => run_map(command),
        Commands::Completion { shell } => {
            use clap::CommandFactory as _;
            clap_complete::generate(
                shell,
                &mut Cli::command(),
                "battlesnake",
                &mut std::io::stdout(),
            );
        }
    }

    Ok(())
}

async fn handle_auth_command(command: AuthCommands) -> color_eyre::Result<()> {
    match command {
        AuthCommands::Login => {
            login().await?;
        }
        AuthCommands::Logout => {
            logout()?;
        }
        AuthCommands::Token { command } => {
            handle_token_command(command).await?;
        }
    }
    Ok(())
}

async fn handle_token_command(command: TokenCommands) -> color_eyre::Result<()> {
    let config = CliConfig::load()?;
    let token = config
        .auth
        .as_ref()
        .and_then(|a| a.token.as_ref())
        .ok_or_else(|| eyre!("Not logged in. Run 'battlesnake auth login' first."))?;

    let client = reqwest::Client::new();
    let base_url = config.api_url();

    match command {
        TokenCommands::Create {
            name,
            permission,
            all_permissions,
            snake,
        } => {
            let name = name.unwrap_or_else(|| {
                hostname::get()
                    .ok()
                    .and_then(|h| h.into_string().ok())
                    .unwrap_or_else(|| "CLI Token".to_string())
            });

            let body = build_create_token_body(&name, &permission, all_permissions, &snake)?;
            let result = post_create_token(base_url, token, &body)
                .await
                .map_err(CreateTokenError::into_report)?;

            println!("Token created successfully!");
            println!("ID: {}", result["id"]);
            println!("Name: {}", result["name"]);
            let permissions = result["permissions"]
                .as_array()
                .map(|p| {
                    p.iter()
                        .filter_map(|v| v.as_str())
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_default();
            println!("Permissions: {permissions}");
            let access = result["snake_access"].as_str().unwrap_or("all");
            let ids = result["snake_ids"].as_array().map(|a| a.len()).unwrap_or(0);
            if access == "selected" {
                println!(
                    "Access: selected ({ids} snake{})",
                    if ids == 1 { "" } else { "s" }
                );
            } else {
                println!("Access: all");
            }
            println!("\nSecret (save this - it won't be shown again):");
            println!("{}", result["secret"]);
        }
        TokenCommands::List => {
            let response = client
                .get(format!("{}/api/tokens", base_url))
                .bearer_auth(token)
                .send()
                .await
                .wrap_err("Failed to list tokens")?;

            if !response.status().is_success() {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                return Err(eyre!("Failed to list tokens: {} - {}", status, body));
            }

            let tokens: Vec<serde_json::Value> = response.json().await?;

            if tokens.is_empty() {
                println!("No active tokens found.");
            } else {
                // PERMISSIONS is last and unpadded: a full token's list runs
                // ~150 characters, so no fixed width fits it.
                println!(
                    "{:<38} {:<20} {:<20} {:<14} PERMISSIONS",
                    "ID", "NAME", "LAST USED", "ACCESS"
                );
                println!("{}", "-".repeat(106));
                for token in tokens {
                    let last_used = token["last_used_at"].as_str().unwrap_or("Never");
                    let permissions = token["permissions"]
                        .as_array()
                        .map(|p| {
                            p.iter()
                                .filter_map(|v| v.as_str())
                                .collect::<Vec<_>>()
                                .join(",")
                        })
                        .unwrap_or_default();
                    let access = match token["snake_access"].as_str() {
                        Some("selected") => format!(
                            "selected ({})",
                            token["snake_ids"].as_array().map(|a| a.len()).unwrap_or(0)
                        ),
                        _ => "all".to_string(),
                    };
                    println!(
                        "{:<38} {:<20} {:<20} {:<14} {}",
                        token["id"].as_str().unwrap_or(""),
                        token["name"].as_str().unwrap_or(""),
                        last_used,
                        access,
                        permissions
                    );
                }
            }
        }
        TokenCommands::Revoke { id } => {
            let response = client
                .delete(format!("{}/api/tokens/{}", base_url, id))
                .bearer_auth(token)
                .send()
                .await
                .wrap_err("Failed to revoke token")?;

            if response.status() == reqwest::StatusCode::NO_CONTENT {
                println!("Token revoked successfully.");
            } else if response.status() == reqwest::StatusCode::NOT_FOUND {
                return Err(eyre!("Token not found or already revoked."));
            } else {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                return Err(eyre!("Failed to revoke token: {} - {}", status, body));
            }
        }
    }

    Ok(())
}

async fn handle_snakes_command(
    command: SnakesCommands,
    output_format: OutputFormat,
) -> color_eyre::Result<()> {
    let config = CliConfig::load()?;
    let token = config
        .auth
        .as_ref()
        .and_then(|a| a.token.as_ref())
        .ok_or_else(|| eyre!("Not logged in. Run 'battlesnake auth login' first."))?;

    let client = reqwest::Client::new();
    let base_url = config.api_url();

    match command {
        SnakesCommands::List => {
            let response = client
                .get(format!("{}/api/snakes", base_url))
                .bearer_auth(token)
                .send()
                .await
                .wrap_err("Failed to list snakes")?;

            if !response.status().is_success() {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                return Err(eyre!("Failed to list snakes: {} - {}", status, body));
            }

            let snakes: Vec<serde_json::Value> = response.json().await?;

            match output_format {
                OutputFormat::Json => {
                    println!("{}", serde_json::to_string_pretty(&snakes)?);
                }
                OutputFormat::Human => {
                    if snakes.is_empty() {
                        println!("No snakes found. Create one with 'battlesnake snakes create'.");
                    } else {
                        println!("Your snakes:\n");
                        let rows: Vec<Vec<String>> = snakes
                            .iter()
                            .map(|snake| {
                                let visibility = if snake["is_public"].as_bool().unwrap_or(false) {
                                    "public"
                                } else {
                                    "private"
                                };
                                vec![
                                    snake["name"].as_str().unwrap_or("").to_string(),
                                    snake["url"].as_str().unwrap_or("").to_string(),
                                    status_colored(visibility),
                                ]
                            })
                            .collect();
                        print_table(vec!["NAME", "URL", "VISIBILITY"], rows);
                    }
                }
            }
        }
        SnakesCommands::Create { name, url, public } => {
            let response = client
                .post(format!("{}/api/snakes", base_url))
                .bearer_auth(token)
                .json(&serde_json::json!({
                    "name": name,
                    "url": url,
                    "is_public": public
                }))
                .send()
                .await
                .wrap_err("Failed to create snake")?;

            if !response.status().is_success() {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                return Err(eyre!("Failed to create snake: {} - {}", status, body));
            }

            let snake: serde_json::Value = response.json().await?;

            match output_format {
                OutputFormat::Json => {
                    println!("{}", serde_json::to_string_pretty(&snake)?);
                }
                OutputFormat::Human => {
                    print_success("Snake created successfully!\n");
                    print_snake_details(&snake);
                }
            }
        }
        SnakesCommands::Show { id } => {
            let response = client
                .get(format!("{}/api/snakes/{}", base_url, id))
                .bearer_auth(token)
                .send()
                .await
                .wrap_err("Failed to get snake")?;

            if response.status() == reqwest::StatusCode::NOT_FOUND {
                return Err(eyre!("Snake not found."));
            } else if !response.status().is_success() {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                return Err(eyre!("Failed to get snake: {} - {}", status, body));
            }

            let snake: serde_json::Value = response.json().await?;

            match output_format {
                OutputFormat::Json => {
                    println!("{}", serde_json::to_string_pretty(&snake)?);
                }
                OutputFormat::Human => {
                    print_snake_details(&snake);
                }
            }
        }
        SnakesCommands::Edit {
            id,
            name,
            url,
            public,
            private,
        } => {
            // Build the update payload with only provided fields
            let mut update: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
            if let Some(name) = name {
                update.insert("name".to_string(), serde_json::Value::String(name));
            }
            if let Some(url) = url {
                update.insert("url".to_string(), serde_json::Value::String(url));
            }
            if public {
                update.insert("is_public".to_string(), serde_json::Value::Bool(true));
            } else if private {
                update.insert("is_public".to_string(), serde_json::Value::Bool(false));
            }

            let response = client
                .put(format!("{}/api/snakes/{}", base_url, id))
                .bearer_auth(token)
                .json(&update)
                .send()
                .await
                .wrap_err("Failed to update snake")?;

            if response.status() == reqwest::StatusCode::NOT_FOUND {
                return Err(eyre!("Snake not found."));
            } else if !response.status().is_success() {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                return Err(eyre!("Failed to update snake: {} - {}", status, body));
            }

            let snake: serde_json::Value = response.json().await?;

            match output_format {
                OutputFormat::Json => {
                    println!("{}", serde_json::to_string_pretty(&snake)?);
                }
                OutputFormat::Human => {
                    print_success("Snake updated successfully!\n");
                    print_snake_details(&snake);
                }
            }
        }
        SnakesCommands::Delete { id } => {
            let response = client
                .delete(format!("{}/api/snakes/{}", base_url, id))
                .bearer_auth(token)
                .send()
                .await
                .wrap_err("Failed to delete snake")?;

            if response.status() == reqwest::StatusCode::NO_CONTENT {
                match output_format {
                    OutputFormat::Json => {
                        println!(
                            "{}",
                            serde_json::json!({
                                "status": "deleted",
                                "id": id
                            })
                        );
                    }
                    OutputFormat::Human => {
                        print_success("Snake deleted successfully.");
                    }
                }
            } else if response.status() == reqwest::StatusCode::NOT_FOUND {
                return Err(eyre!("Snake not found."));
            } else {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                return Err(eyre!("Failed to delete snake: {} - {}", status, body));
            }
        }
    }

    Ok(())
}

/// Print snake details in human-readable format.
fn print_snake_details(snake: &serde_json::Value) {
    print_field("Name", snake["name"].as_str().unwrap_or(""));
    print_field("ID", snake["id"].as_str().unwrap_or(""));
    print_field("URL", snake["url"].as_str().unwrap_or(""));

    let visibility = if snake["is_public"].as_bool().unwrap_or(false) {
        "public"
    } else {
        "private"
    };
    print_field("Visibility", &status_colored(visibility));

    if let Some(created) = snake["created_at"].as_str()
        && let Ok(dt) = chrono::DateTime::parse_from_rfc3339(created)
    {
        print_field("Created", &format_timestamp(dt.with_timezone(&chrono::Utc)));
    }

    if let Some(updated) = snake["updated_at"].as_str()
        && let Ok(dt) = chrono::DateTime::parse_from_rfc3339(updated)
    {
        print_field("Updated", &format_timestamp(dt.with_timezone(&chrono::Utc)));
    }
}

/// Error from `fetch_me`: distinguishes "the server answered no" (invalid or
/// expired token, server error) from "we never got an answer" (transport).
#[derive(Debug)]
enum FetchMeError {
    /// Non-2xx HTTP response, with the body for context.
    Status(reqwest::StatusCode, String),
    /// Transport or parse failure; the eyre context chain is preserved.
    Request(color_eyre::Report),
}

/// GET /api/me with the given token; returns the parsed response body.
async fn fetch_me(base_url: &str, token: &str) -> Result<serde_json::Value, FetchMeError> {
    let client = reqwest::Client::new();
    let response = client
        .get(format!("{base_url}/api/me"))
        .bearer_auth(token)
        .send()
        .await
        .wrap_err("Failed to contact arena")
        .map_err(FetchMeError::Request)?;

    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(FetchMeError::Status(status, body));
    }

    response
        .json()
        .await
        .wrap_err("Failed to parse response")
        .map_err(FetchMeError::Request)
}

/// The label/value rows `whoami` prints.
fn whoami_fields(me: &serde_json::Value) -> Vec<(&'static str, String)> {
    vec![
        ("Login", me["username"].as_str().unwrap_or("").to_string()),
        (
            "Display name",
            me["display_name"].as_str().unwrap_or("").to_string(),
        ),
        ("ID", me["id"].as_str().unwrap_or("").to_string()),
    ]
}

async fn handle_whoami(output_format: OutputFormat) -> color_eyre::Result<()> {
    let config = CliConfig::load()?;
    let token = config
        .auth
        .as_ref()
        .and_then(|a| a.token.as_ref())
        .ok_or_else(|| eyre!("Not logged in. Run 'battlesnake auth login' first."))?;

    let me = match fetch_me(config.api_url(), token).await {
        Ok(me) => me,
        // whoami's whole job is reporting auth state: a 401 IS the answer, so
        // say it in the same friendly terms as the not-logged-in path rather
        // than dumping a raw HTTP error like the other authed commands do.
        Err(FetchMeError::Status(reqwest::StatusCode::UNAUTHORIZED, _)) => {
            return Err(eyre!(
                "Token rejected (revoked or expired). Run 'battlesnake auth login' first."
            ));
        }
        Err(FetchMeError::Status(status, body)) => {
            return Err(eyre!("Failed to fetch current user: {status} - {body}"));
        }
        Err(FetchMeError::Request(report)) => return Err(report),
    };

    match output_format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&me)?),
        OutputFormat::Human => {
            for (label, value) in whoami_fields(&me) {
                print_field(label, &value);
            }
        }
    }
    Ok(())
}

async fn login() -> color_eyre::Result<()> {
    let config = CliConfig::load()?;
    let base_url = config.api_url();

    println!("Opening browser to sign in to Battlesnake...");
    println!(
        "If the browser doesn't open, visit: {}/login?cli=true",
        base_url
    );

    // Try to open browser
    let _ = open::that(format!("{}/login?cli=true", base_url));

    // For now, prompt user to enter the token manually
    println!("\nAfter authenticating, you'll receive an API token.");
    println!("Enter your API token:");

    let mut token = String::new();
    std::io::stdin().read_line(&mut token)?;
    let token = token.trim().to_string();

    if token.is_empty() {
        return Err(eyre!("No token provided"));
    }

    // Validate the token by fetching our own profile (GET /api/me)
    let me = match fetch_me(base_url, &token).await {
        Ok(me) => me,
        // The server answered: any non-2xx means the token is no good.
        Err(FetchMeError::Status(_, _)) => return Err(eyre!("Invalid token")),
        // Transport/parse failures are not the token's fault; preserve today's
        // wording ("Failed to validate token: <cause>") so an unreachable server
        // is never misreported as a bad token.
        Err(FetchMeError::Request(report)) => {
            return Err(report.wrap_err("Failed to validate token"));
        }
    };

    // Save the token
    let mut config = config;
    config.auth = Some(AuthConfig { token: Some(token) });
    config.save()?;

    let login = me["username"].as_str().unwrap_or("unknown");
    println!("Logged in as {login}");
    println!("Token saved.");
    Ok(())
}

fn logout() -> color_eyre::Result<()> {
    let mut config = CliConfig::load()?;
    config.auth = None;
    config.save()?;
    println!("Logged out successfully.");
    Ok(())
}

/// Statuses the watch loop keeps polling on. Anything else — `finished`,
/// `failed`, or an unknown future status — ends the loop (mirrors the
/// server's `GameStatus::is_terminal()`; the games.status CHECK pins the
/// domain to these four).
fn watch_still_live(status: &str) -> bool {
    matches!(status, "waiting" | "running")
}

/// Poll `/api/games/{id}/details` until the game leaves `waiting`/`running`,
/// clearing the screen and printing the game each tick. Returns the final
/// status string. `poll_interval` is a parameter so tests can pass
/// `Duration::ZERO`.
async fn watch_game(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    id: &str,
    poll_interval: Duration,
) -> color_eyre::Result<String> {
    loop {
        let response = client
            .get(format!("{}/api/games/{}/details", base_url, id))
            .bearer_auth(token)
            .send()
            .await
            .wrap_err("Failed to get game")?;

        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(eyre!("Game not found."));
        } else if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(eyre!("Failed to get game: {} - {}", status, body));
        }

        let game: serde_json::Value = response.json().await?;

        print!("\x1B[2J\x1B[1;1H");
        println!("{}", serde_json::to_string_pretty(&game)?);

        let status = game["status"].as_str().unwrap_or_default().to_string();
        if !watch_still_live(&status) {
            return Ok(status);
        }

        tokio::time::sleep(poll_interval).await;
    }
}

async fn handle_games_command(
    command: GamesCommands,
    output_format: OutputFormat,
) -> color_eyre::Result<()> {
    let config = CliConfig::load()?;
    let token = config
        .auth
        .as_ref()
        .and_then(|a| a.token.as_ref())
        .ok_or_else(|| eyre!("Not logged in. Run 'battlesnake auth login' first."))?;

    let client = reqwest::Client::new();
    let base_url = config.api_url();

    match command {
        GamesCommands::List { snake, limit } => {
            let mut url = format!("{}/api/games?limit={}", base_url, limit);
            if let Some(snake_id) = snake {
                url.push_str(&format!("&snake_id={}", snake_id));
            }

            let response = client
                .get(&url)
                .bearer_auth(token)
                .send()
                .await
                .wrap_err("Failed to list games")?;

            if !response.status().is_success() {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                return Err(eyre!("Failed to list games: {} - {}", status, body));
            }

            let games: Vec<serde_json::Value> = response.json().await?;
            println!("{}", serde_json::to_string_pretty(&games)?);
        }
        GamesCommands::Create {
            snakes,
            board,
            game_type,
        } => {
            // Parse comma-separated snake IDs
            let snake_ids: Vec<&str> = snakes.split(',').map(|s| s.trim()).collect();

            let response = client
                .post(format!("{}/api/games", base_url))
                .bearer_auth(token)
                .json(&serde_json::json!({
                    "snakes": snake_ids,
                    "board": board,
                    "game_type": game_type
                }))
                .send()
                .await
                .wrap_err("Failed to create game")?;

            if !response.status().is_success() {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                return Err(eyre!("Failed to create game: {} - {}", status, body));
            }

            let game: serde_json::Value = response.json().await?;
            println!("{}", serde_json::to_string_pretty(&game)?);
        }
        GamesCommands::Show { id } => {
            let response = client
                .get(format!("{}/api/games/{}/details", base_url, id))
                .bearer_auth(token)
                .send()
                .await
                .wrap_err("Failed to get game")?;

            if response.status() == reqwest::StatusCode::NOT_FOUND {
                return Err(eyre!("Game not found."));
            } else if !response.status().is_success() {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                return Err(eyre!("Failed to get game: {} - {}", status, body));
            }

            let game: serde_json::Value = response.json().await?;
            println!("{}", serde_json::to_string_pretty(&game)?);
        }
        GamesCommands::Watch { id, web } => {
            if web {
                let url = format!("{}/games/{}", base_url, id);
                println!("Opening game in browser...");
                open::that(&url).wrap_err("Failed to open browser")?;
            } else {
                let final_status =
                    watch_game(&client, base_url, token, &id, Duration::from_secs(2)).await?;
                match final_status.as_str() {
                    "finished" => println!("\nGame finished!"),
                    "failed" => {
                        println!("\nGame failed.");
                        return Err(eyre!("Game ended in failed state"));
                    }
                    other => println!("\nGame ended with status: {other}"),
                }
            }
        }
        GamesCommands::Clip {
            id,
            from,
            to,
            turns,
            vertical,
            retry,
            wait,
            timeout,
            out,
        } => {
            handle_game_clip(
                &config,
                token,
                &id,
                &from,
                &to,
                &turns,
                vertical,
                retry,
                wait,
                timeout,
                out.as_deref(),
                output_format,
            )
            .await?;
        }
    }

    Ok(())
}

/// `battlesnake games clip …` — a thin API client over the admin
/// game-clips routes: POST the request, optionally poll, download the
/// MP4. The CLI never renders anything itself (no server/DB deps by
/// design). A failed row needs an explicit `--retry`; a `--wait` timeout
/// does NOT cancel the render — re-running the same command resumes it.
#[allow(clippy::too_many_arguments)] // mirrors the Clip subcommand's flag set
async fn handle_game_clip(
    config: &CliConfig,
    token: &str,
    id: &str,
    from: &Option<i32>,
    to: &Option<i32>,
    turns: &Option<i32>,
    vertical: bool,
    retry: bool,
    wait: bool,
    timeout: u64,
    out: Option<&str>,
    output_format: OutputFormat,
) -> color_eyre::Result<()> {
    let base_url = config.api_url();
    let mut body = serde_json::json!({
        "game_id": id,
        "variant": if vertical { "vertical" } else { "square" },
    });
    if let Some(from) = from {
        body["from"] = (*from).into();
    }
    if let Some(to) = to {
        body["to"] = (*to).into();
    }
    if let Some(turns) = turns {
        body["turns"] = (*turns).into();
    }
    if retry {
        body["retry"] = serde_json::Value::Bool(true);
    }

    let clip = post_game_clip(base_url, token, &body)
        .await
        .map_err(GameClipError::into_report)?;
    if output_format == OutputFormat::Json {
        // The raw JSON is the full status object; human lines follow for
        // the interactive flow.
        println!("{}", serde_json::to_string_pretty(&clip)?);
    }

    let status = clip["status"].as_str().unwrap_or_default().to_string();
    if status == "rendered" {
        download_game_clip_to_file(base_url, token, &clip, out).await?;
        return Ok(());
    }
    if status == "failed" {
        // No polling: a failed row stays failed without an explicit
        // --retry (a looping script re-fetches the failed status cheaply
        // instead of re-burning renders).
        return Err(failed_clip_error(&clip));
    }
    if !wait {
        print_clip_status(&clip, output_format);
        return Ok(());
    }

    let clip_id = clip["game_clip_id"]
        .as_str()
        .and_then(|s| uuid::Uuid::parse_str(s).ok())
        .ok_or_else(|| eyre!("Server response is missing a game_clip_id"))?;
    let clip = poll_game_clip(base_url, token, clip_id, Duration::from_secs(timeout))
        .await
        .map_err(GameClipError::into_report)?;
    let status = clip["status"].as_str().unwrap_or_default().to_string();
    if status == "failed" {
        return Err(failed_clip_error(&clip));
    }
    if output_format == OutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(&clip)?);
    } else {
        print_clip_status(&clip, OutputFormat::Human);
    }
    download_game_clip_to_file(base_url, token, &clip, out).await?;
    Ok(())
}

fn print_clip_status(clip: &serde_json::Value, output_format: OutputFormat) {
    if output_format == OutputFormat::Json {
        // The JSON was already printed whole by the caller.
        return;
    }
    let fields = [
        (
            "Game clip ID",
            clip["game_clip_id"].as_str().unwrap_or("-").to_string(),
        ),
        ("Game", clip["game_id"].as_str().unwrap_or("-").to_string()),
        (
            "Window",
            format!(
                "turns {}-{}",
                clip["from_turn"].as_i64().unwrap_or(0),
                clip["to_turn"].as_i64().unwrap_or(0)
            ),
        ),
        (
            "Variant",
            clip["variant"].as_str().unwrap_or("-").to_string(),
        ),
        ("Status", clip["status"].as_str().unwrap_or("-").to_string()),
        (
            "Attempts",
            clip["attempts"].as_i64().unwrap_or(0).to_string(),
        ),
    ];
    for (name, value) in fields {
        print_field(name, &value);
    }
    if clip["status"].as_str() == Some("pending") && !clip["game_clip_id"].is_null() {
        println!("Poll with: battlesnake games clip --wait …");
    }
}

async fn download_game_clip_to_file(
    base_url: &str,
    token: &str,
    clip: &serde_json::Value,
    out: Option<&str>,
) -> color_eyre::Result<()> {
    let clip_id = clip["game_clip_id"]
        .as_str()
        .and_then(|s| uuid::Uuid::parse_str(s).ok())
        .ok_or_else(|| eyre!("Server response is missing a game_clip_id"))?;
    let bytes = download_game_clip(base_url, token, clip_id)
        .await
        .map_err(GameClipError::into_report)?;
    // The JSON's game_id is the canonical arena id, so the default
    // filename is id-kind-stable.
    let default_name = format!(
        "{}-{}-{}-{}.mp4",
        clip["game_id"].as_str().unwrap_or("game"),
        clip["from_turn"].as_i64().unwrap_or(0),
        clip["to_turn"].as_i64().unwrap_or(0),
        clip["variant"].as_str().unwrap_or("square"),
    );
    let path = std::path::PathBuf::from(out.unwrap_or(&default_name));
    std::fs::write(&path, &bytes)
        .wrap_err_with(|| format!("Failed to write the clip to {}", path.display()))?;
    println!("Wrote {} ({} bytes)", path.display(), bytes.len());
    Ok(())
}

/// Failure of a game-clip request: the server answered no (status +
/// body), the wait timed out, or the request never landed.
#[derive(Debug)]
enum GameClipError {
    Status(reqwest::StatusCode, String),
    Timeout(u64),
    Transport(color_eyre::Report),
}

impl GameClipError {
    fn into_report(self) -> color_eyre::Report {
        match self {
            GameClipError::Status(status, body) if status == reqwest::StatusCode::UNAUTHORIZED => {
                eyre!("Not logged in. Run 'battlesnake auth login' first. ({status} - {body})")
            }
            GameClipError::Status(status, body)
                if status == reqwest::StatusCode::FORBIDDEN
                    && (body.contains("Admin access required")
                        // An ADMIN user whose token lacks the admin scope:
                        // `AdminApiUser` answers `missing permission:
                        // admin` — the most likely misconfiguration for
                        // Byte's own token, and exactly what the mint
                        // hint is for.
                        || body.contains("missing permission: admin")) =>
            {
                eyre!(
                    "Admin access required: the token needs the admin permission \
                     (mint one with `battlesnake auth token create --permission admin` from \
                     an admin account)"
                )
            }
            GameClipError::Status(status, body) => {
                eyre!("Game clip request failed: {status} - {body}")
            }
            GameClipError::Timeout(secs) => eyre!("{}", timeout_hint(secs)),
            GameClipError::Transport(report) => report,
        }
    }
}

/// The failed-status error: no polling, the `--retry` hint. Shared by
/// the immediate failed-status arm and the post-poll arm so both carry
/// the same message (and so tests can pin it against a status JSON).
fn failed_clip_error(clip: &serde_json::Value) -> color_eyre::Report {
    let attempts = clip["attempts"].as_i64().unwrap_or(0);
    eyre!("Clip failed after {attempts} attempt(s); pass --retry to re-render")
}

/// The --wait timeout message: the render keeps running server-side.
fn timeout_hint(timeout_secs: u64) -> String {
    format!(
        "Timed out after {timeout_secs}s waiting for the render — it may still be \
         running (shared render slot, nice-19 priority). Re-run the same command to \
         resume; a finished render is served from the cache."
    )
}

/// POST the clip request. Split from the handler so tests can target a
/// wiremock server.
async fn post_game_clip(
    base_url: &str,
    token: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value, GameClipError> {
    let response = reqwest::Client::new()
        .post(format!("{base_url}/api/admin/game-clips"))
        .bearer_auth(token)
        .json(body)
        .send()
        .await
        .map_err(|e| GameClipError::Transport(eyre!("Failed to request game clip: {e}")))?;
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(GameClipError::Status(status, body));
    }
    response
        .json()
        .await
        .map_err(|e| GameClipError::Transport(eyre!("Failed to parse game clip response: {e}")))
}

/// GET one clip's status row.
async fn fetch_game_clip_status(
    base_url: &str,
    token: &str,
    id: uuid::Uuid,
) -> Result<serde_json::Value, GameClipError> {
    let response = reqwest::Client::new()
        .get(format!("{base_url}/api/admin/game-clips/{id}"))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| GameClipError::Transport(eyre!("Failed to poll game clip: {e}")))?;
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(GameClipError::Status(status, body));
    }
    response
        .json()
        .await
        .map_err(|e| GameClipError::Transport(eyre!("Failed to parse game clip status: {e}")))
}

/// GET one clip's rendered bytes.
async fn download_game_clip(
    base_url: &str,
    token: &str,
    id: uuid::Uuid,
) -> Result<Vec<u8>, GameClipError> {
    let response = reqwest::Client::new()
        .get(format!("{base_url}/api/admin/game-clips/{id}/file"))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| GameClipError::Transport(eyre!("Failed to download game clip: {e}")))?;
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(GameClipError::Status(status, body));
    }
    response
        .bytes()
        .await
        .map(|b| b.to_vec())
        .map_err(|e| GameClipError::Transport(eyre!("Failed to read game clip bytes: {e}")))
}

/// Poll every 5 s until the row is rendered or failed (check first, then
/// sleep — the first poll answers immediately), or the timeout elapses
/// (the render is NOT cancelled server-side).
async fn poll_game_clip(
    base_url: &str,
    token: &str,
    id: uuid::Uuid,
    timeout: Duration,
) -> Result<serde_json::Value, GameClipError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let status = fetch_game_clip_status(base_url, token, id).await?;
        if matches!(status["status"].as_str(), Some("rendered") | Some("failed")) {
            return Ok(status);
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(GameClipError::Timeout(timeout.as_secs()));
        }
        // Sleep no later than the deadline so the timeout is honest.
        tokio::time::sleep((deadline - now).min(Duration::from_secs(5))).await;
    }
}

/// `battlesnake map …` — Go's map commands as a read-only view over the
/// `rules::maps` registry. Offline: no config load, no HTTP, no account.
/// The global `--format` flag is deliberately ignored, like `play`.
/// Failures print a plain one-line `Error: …` and exit 1 HERE — the
/// error must never reach `main`'s `color_eyre::Result`, which renders
/// a full multi-line report (Location, backtrace hints).
fn run_map(command: Option<MapCommands>) {
    if let Err(error) = handle_map_command(command) {
        eprintln!("Error: {error:#}");
        std::process::exit(1);
    }
}

/// The fallible body of `battlesnake map …`; errors flow to `run_map`.
fn handle_map_command(command: Option<MapCommands>) -> color_eyre::Result<()> {
    match command {
        // Go's `map` parent Run prints the help and exits 0.
        None => print_map_help()?,
        Some(MapCommands::List) => {
            for id in battlesnake_cli::map::sorted_map_ids() {
                println!("{id}");
            }
        }
        Some(MapCommands::Info { all, ids }) => {
            if all {
                // Go checks --all first: the flag wins over positional IDs.
                print_info_blocks(&battlesnake_cli::map::sorted_map_ids())?;
            } else if ids.is_empty() {
                // Go's `map info` with no args prints its own help, exit 0.
                print_map_info_help()?;
            } else {
                print_info_blocks(&ids)?;
            }
        }
    }
    Ok(())
}

/// Print map info blocks with a blank line BETWEEN blocks (Go's info
/// Run: `display(m)` then `fmt.Print("\n")` for every map but the last —
/// a single ID gets no trailing blank line, duplicates print twice).
/// Every write ends in `\n` and stdout is a LineWriter, so blocks are
/// flushed before any later `exit(1)` — never wrap stdout in a BufWriter.
fn print_info_blocks(ids: &[impl AsRef<str>]) -> color_eyre::Result<()> {
    for (i, id) in ids.iter().enumerate() {
        battlesnake_cli::map::print_map_info(id.as_ref())?;
        if i + 1 < ids.len() {
            println!();
        }
    }
    Ok(())
}

/// Print clap's generated help for the `map` subcommand (stdout, exit 0 —
/// Go's bare-`map` behavior). `root.build()` before `find_subcommand_mut`
/// is REQUIRED: on an unbuilt tree the subcommand's help prints
/// `Usage: map [COMMAND]` and omits the propagated `--format`/`--verbose`
/// globals, because bin names and global args only propagate during a
/// full build (`print_help` builds the subcommand alone). The
/// `ok_or_else`s are exhaustiveness armor: the variant is declared, so
/// they cannot fire.
fn print_map_help() -> color_eyre::Result<()> {
    use clap::CommandFactory as _;
    let mut root = Cli::command();
    root.build();
    let map_cmd = root
        .find_subcommand_mut("map")
        .ok_or_else(|| eyre!("map subcommand missing from the CLI definition"))?;
    map_cmd.print_help().wrap_err("Failed to print map help")
}

/// Same, for the nested `map info` subcommand.
fn print_map_info_help() -> color_eyre::Result<()> {
    use clap::CommandFactory as _;
    let mut root = Cli::command();
    root.build();
    let info_cmd = root
        .find_subcommand_mut("map")
        .and_then(|m| m.find_subcommand_mut("info"))
        .ok_or_else(|| eyre!("map info subcommand missing from the CLI definition"))?;
    info_cmd
        .print_help()
        .wrap_err("Failed to print map info help")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use reqwest::StatusCode;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{Cli, FetchMeError, fetch_me, watch_game, watch_still_live, whoami_fields};

    #[test]
    fn version_flag_reports_the_crate_version() {
        use clap::CommandFactory as _;
        assert_eq!(
            Cli::command().get_version(),
            Some(env!("CARGO_PKG_VERSION"))
        );
    }

    fn me_body() -> serde_json::Value {
        serde_json::json!({
            "id": "4f0a3c2e-1111-4222-8333-444455556666",
            "username": "gh-me",
            "display_name": "Display Person",
            "avatar_url": null,
            "pronouns": null,
            "country": null,
            "profile_url": "http://localhost:3000/users/gh-me",
            "created_at": "2026-10-14T00:00:00Z",
        })
    }

    #[test]
    fn whoami_fields_lists_login_display_name_and_id() {
        let fields = whoami_fields(&me_body());
        assert_eq!(
            fields,
            vec![
                ("Login", "gh-me".to_string()),
                ("Display name", "Display Person".to_string()),
                ("ID", "4f0a3c2e-1111-4222-8333-444455556666".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn fetch_me_sends_bearer_token_and_parses_response() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/me"))
            .and(header("Authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(me_body()))
            .mount(&server)
            .await;

        let me = fetch_me(&server.uri(), "test-token").await.unwrap();
        assert_eq!(me["username"], "gh-me");
        assert_eq!(me["display_name"], "Display Person");
        assert_eq!(me["id"], "4f0a3c2e-1111-4222-8333-444455556666");
    }

    #[tokio::test]
    async fn fetch_me_distinguishes_status_from_transport_failure() {
        // A 401 is a Status error — the server answered no.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/me"))
            .respond_with(ResponseTemplate::new(401).set_body_string("unauthorized"))
            .mount(&server)
            .await;
        match fetch_me(&server.uri(), "bad-token").await {
            Err(FetchMeError::Status(StatusCode::UNAUTHORIZED, body)) => {
                assert_eq!(body, "unauthorized");
            }
            other => panic!("expected Status(UNAUTHORIZED), got {other:?}"),
        }

        // So is a 500.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/me"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;
        match fetch_me(&server.uri(), "any-token").await {
            Err(FetchMeError::Status(StatusCode::INTERNAL_SERVER_ERROR, _)) => {}
            other => panic!("expected Status(INTERNAL_SERVER_ERROR), got {other:?}"),
        }

        // An unreachable server is a Request error, not a bad token.
        match fetch_me("http://127.0.0.1:1", "any-token").await {
            Err(FetchMeError::Request(_)) => {}
            other => panic!("expected Request, got {other:?}"),
        }
    }

    #[test]
    fn watch_still_live_only_for_waiting_and_running() {
        for s in ["waiting", "running"] {
            assert!(watch_still_live(s));
        }
        for s in ["finished", "failed", "complete", ""] {
            assert!(!watch_still_live(s));
        }
    }

    fn watch_body(status: &str) -> serde_json::Value {
        serde_json::json!({ "id": "g", "status": status, "snakes": [], "frames": [] })
    }

    #[tokio::test]
    async fn watch_game_ends_on_failed() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/games/abc/details"))
            .and(header("Authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(watch_body("failed")))
            .expect(1)
            .mount(&server)
            .await;
        let client = reqwest::Client::new();
        let status = tokio::time::timeout(
            Duration::from_secs(5),
            watch_game(&client, &server.uri(), "test-token", "abc", Duration::ZERO),
        )
        .await
        .expect("watch loop must terminate on a failed game")
        .unwrap();
        assert_eq!(status, "failed");
    }

    #[tokio::test]
    async fn watch_game_ends_on_finished() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/games/abc/details"))
            .and(header("Authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(watch_body("finished")))
            .expect(1)
            .mount(&server)
            .await;
        let client = reqwest::Client::new();
        let status = tokio::time::timeout(
            Duration::from_secs(5),
            watch_game(&client, &server.uri(), "test-token", "abc", Duration::ZERO),
        )
        .await
        .expect("watch loop must terminate on a finished game")
        .unwrap();
        assert_eq!(status, "finished");
    }
}

#[cfg(test)]
mod token_create_tests {
    use super::{Cli, Commands};
    use clap::Parser as _;
    use wiremock::matchers::{body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use arena_api_scope::Permission;

    use super::{CreateTokenError, build_create_token_body, post_create_token};
    fn token_response() -> serde_json::Value {
        serde_json::json!({
            "id": "4f0a3c2e-1111-4222-8333-444455556666",
            "name": "CLI Token",
            "secret": "deadbeef",
            "permissions": ["profile.read"],
            "snake_access": "all",
            "snake_ids": [],
            "created_at": "2026-10-14T00:00:00Z",
        })
    }

    fn perms(
        name: &str,
        all_permissions: bool,
        permission: &[&str],
        snake: &[&str],
    ) -> serde_json::Value {
        let permission: Vec<String> = permission.iter().map(|s| s.to_string()).collect();
        let snake: Vec<String> = snake.iter().map(|s| s.to_string()).collect();
        build_create_token_body(name, &permission, all_permissions, &snake).unwrap()
    }

    #[test]
    fn neither_flag_is_a_client_side_error() {
        let err = build_create_token_body("x", &[], false, &[]).unwrap_err();
        assert!(err.to_string().contains("--all-permissions"), "{err}");
    }

    #[test]
    fn unknown_permission_is_left_to_the_server() {
        let body = perms("x", false, &["not.a.permission"], &[]);
        assert_eq!(body["permissions"], serde_json::json!(["not.a.permission"]));
    }

    #[test]
    fn malformed_snake_id_is_a_client_side_error() {
        let err = build_create_token_body(
            "x",
            &["profile.read".to_string()],
            false,
            &["nope".to_string()],
        )
        .unwrap_err();
        assert!(err.to_string().contains("invalid snake id"));
    }

    fn sent(body: &serde_json::Value) -> Vec<&str> {
        body["permissions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect()
    }

    #[test]
    fn all_permissions_is_every_permission_but_admin() {
        let body = perms("x", true, &[], &[]);
        let expected: Vec<&str> = Permission::ALL
            .into_iter()
            .filter(|p| *p != Permission::Admin)
            .map(Permission::as_str)
            .collect();
        assert_eq!(sent(&body), expected);
        assert!(expected.contains(&"email.read"));
        assert_eq!(expected.len(), 12);
    }

    #[test]
    fn all_permissions_union_admin_sends_all_thirteen() {
        let body = perms("x", true, &["admin"], &[]);
        assert_eq!(sent(&body).len(), 13);
    }

    #[test]
    fn all_permissions_union_existing_still_deduplicates() {
        let body = perms("x", true, &["snakes.read"], &[]);
        assert_eq!(sent(&body).len(), 12, "{body}");
    }

    #[test]
    fn scope_403_suggests_logging_in_again() {
        let report = CreateTokenError::Status(
            reqwest::StatusCode::FORBIDDEN,
            "requested permissions or snake access exceed this token's".to_string(),
        )
        .into_report()
        .to_string();
        assert!(report.contains("exceed this token's"), "{report}");
        assert!(report.contains("battlesnake auth login"), "{report}");

        // Other 403s are reported as-is.
        let report = CreateTokenError::Status(
            reqwest::StatusCode::FORBIDDEN,
            "missing permission: tokens.manage".to_string(),
        )
        .into_report()
        .to_string();
        assert!(!report.contains("battlesnake auth login"), "{report}");
    }

    #[test]
    fn omitted_snake_sends_all_access_without_snake_ids() {
        let body = perms("x", true, &[], &[]);
        assert_eq!(body["snake_access"], "all");
        assert!(body.get("snake_ids").is_none());
    }

    #[test]
    fn snake_flags_send_selected_with_ids() {
        let body = perms(
            "x",
            false,
            &["profile.read"],
            &["4f0a3c2e-1111-4222-8333-444455556666"],
        );
        assert_eq!(body["snake_access"], "selected");
        assert_eq!(
            body["snake_ids"],
            serde_json::json!(["4f0a3c2e-1111-4222-8333-444455556666"])
        );
    }

    #[tokio::test]
    async fn token_create_sends_bearer_and_scope_body() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/tokens"))
            .and(header("Authorization", "Bearer test-token"))
            .and(body_partial_json(serde_json::json!({
                "permissions": ["profile.read"],
                "snake_access": "all",
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(token_response()))
            .expect(1)
            .mount(&server)
            .await;

        let body = perms("CLI Token", false, &["profile.read"], &[]);
        let created = post_create_token(&server.uri(), "test-token", &body)
            .await
            .unwrap();
        assert_eq!(created["name"], "CLI Token");
    }

    #[tokio::test]
    async fn token_create_surfaces_status_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/tokens"))
            .respond_with(
                ResponseTemplate::new(403).set_body_string("cannot grant admin permission"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let body = perms("x", true, &["admin"], &[]);
        match post_create_token(&server.uri(), "t", &body).await {
            Err(super::CreateTokenError::Status(reqwest::StatusCode::FORBIDDEN, body)) => {
                assert_eq!(body, "cannot grant admin permission");
            }
            other => panic!("expected FORBIDDEN, got {other:?}"),
        }
    }

    /// `--verbose` is global (like the Go CLI's cobra persistent flag), so
    /// it must parse before the subcommand AND at the trailing position.
    #[test]
    fn verbose_parses_before_and_after_the_subcommand() {
        let before = Cli::try_parse_from([
            "battlesnake",
            "--verbose",
            "play",
            "-n",
            "A",
            "-u",
            "http://127.0.0.1:1",
        ])
        .expect("leading --verbose parses");
        assert!(before.verbose);

        let after = Cli::try_parse_from([
            "battlesnake",
            "play",
            "-n",
            "A",
            "-u",
            "http://127.0.0.1:1",
            "--verbose",
        ])
        .expect("trailing --verbose parses");
        assert!(after.verbose);
    }

    #[test]
    fn play_flags_parse_through_the_real_cli() {
        let cli = Cli::try_parse_from([
            "battlesnake",
            "play",
            "-W",
            "11",
            "-H",
            "11",
            "--name",
            "Rust Starter Project",
            "--url",
            "http://localhost:8000",
            "-g",
            "solo",
        ])
        .expect("README command parses");
        match cli.command {
            Commands::Play { args } => {
                assert_eq!(args.width, 11);
                assert_eq!(args.height, 11);
                assert_eq!(args.names, ["Rust Starter Project"]);
                assert_eq!(args.urls, ["http://localhost:8000"]);
                assert_eq!(args.gametype, "solo");
            }
            _ => panic!("expected Play"),
        }
    }

    #[test]
    fn completion_takes_a_shell() {
        let cli = Cli::try_parse_from(["battlesnake", "completion", "bash"]).expect("parses");
        assert!(matches!(cli.command, Commands::Completion { .. }));
    }
}

#[cfg(test)]
mod game_clip_tests {
    use std::time::Duration;

    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{
        GameClipError, download_game_clip, failed_clip_error, poll_game_clip, post_game_clip,
        timeout_hint,
    };

    fn clip_status(status: &str) -> serde_json::Value {
        serde_json::json!({
            "game_clip_id": "4f0a3c2e-1111-4222-8333-444455556666",
            "game_id": "c984f594-1c4f-4483-a277-55c7bcf498ee",
            "from_turn": 833,
            "to_turn": 862,
            "variant": "square",
            "status": status,
            "attempts": 1,
            "byte_size": if status == "rendered" { 5_000_000 } else { 0 },
            "render_ms": 12_700,
            "last_attempt_at": "2026-12-08T00:00:00Z",
            "rendered_at": (if status == "rendered" {
                Some("2026-12-08T00:00:12Z")
            } else {
                None
            }),
        })
    }

    /// E1: the POST body carries the window fields and the variant; the
    /// response parses. The exact-body match also proves `retry` is
    /// absent unless set (the handler only adds it for --retry).
    #[tokio::test]
    async fn game_clip_post_builds_body_and_parses_status() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/admin/game-clips"))
            .and(header("Authorization", "Bearer test-token"))
            .and(body_json(serde_json::json!({
                "game_id": "c984f594-1c4f-4483-a277-55c7bcf498ee",
                "from": 833,
                "to": 862,
                "variant": "square",
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(clip_status("pending")))
            .expect(1)
            .mount(&server)
            .await;

        let body = serde_json::json!({
            "game_id": "c984f594-1c4f-4483-a277-55c7bcf498ee",
            "from": 833,
            "to": 862,
            "variant": "square",
        });
        let clip = post_game_clip(&server.uri(), "test-token", &body)
            .await
            .unwrap();
        assert_eq!(clip["status"], "pending");
        assert_eq!(clip["from_turn"], 833);
        assert_eq!(clip["to_turn"], 862);
    }

    /// E2: check-before-sleep — a rendered answer on the first poll
    /// returns immediately (no sleep needed).
    #[tokio::test]
    async fn game_clip_poll_returns_rendered_without_sleeping() {
        let server = MockServer::start().await;
        let id = uuid::Uuid::parse_str("4f0a3c2e-1111-4222-8333-444455556666").unwrap();
        Mock::given(method("GET"))
            .and(path(format!("/api/admin/game-clips/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(clip_status("rendered")))
            .expect(1)
            .mount(&server)
            .await;

        let started = std::time::Instant::now();
        let clip = tokio::time::timeout(
            Duration::from_secs(5),
            poll_game_clip(&server.uri(), "test-token", id, Duration::from_secs(30)),
        )
        .await
        .expect("a rendered row must end the poll immediately")
        .unwrap();
        assert_eq!(clip["status"], "rendered");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    /// E2b: a pending-then-rendered sequence — wiremock answers with the
    /// FIRST mounted match, so the pending mock needs `up_to_n_times(1)`
    /// (arena PR #327: a later mount does not override an earlier one).
    /// The 2 s poll timeout bounds the inter-poll sleep so the whole
    /// sequence fits the harness timeout.
    #[tokio::test]
    async fn game_clip_poll_polls_pending_then_rendered() {
        let server = MockServer::start().await;
        let id = uuid::Uuid::parse_str("4f0a3c2e-1111-4222-8333-444455556666").unwrap();
        Mock::given(method("GET"))
            .and(path(format!("/api/admin/game-clips/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(clip_status("pending")))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/api/admin/game-clips/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(clip_status("rendered")))
            .mount(&server)
            .await;

        let clip = tokio::time::timeout(
            Duration::from_secs(5),
            poll_game_clip(&server.uri(), "test-token", id, Duration::from_secs(2)),
        )
        .await
        .expect("the poll must reach the rendered row")
        .unwrap();
        assert_eq!(clip["status"], "rendered");
    }

    /// E3: the download fetches raw bytes.
    #[tokio::test]
    async fn game_clip_download_fetches_bytes() {
        let server = MockServer::start().await;
        let id = uuid::Uuid::parse_str("4f0a3c2e-1111-4222-8333-444455556666").unwrap();
        Mock::given(method("GET"))
            .and(path(format!("/api/admin/game-clips/{id}/file")))
            .and(header("Authorization", "Bearer test-token"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(vec![0x00, 0x00, 0x00, 0x1f, 0x66, 0x74, 0x79, 0x70]),
            )
            .expect(1)
            .mount(&server)
            .await;

        let bytes = download_game_clip(&server.uri(), "test-token", id)
            .await
            .unwrap();
        assert_eq!(bytes, vec![0x00, 0x00, 0x00, 0x1f, 0x66, 0x74, 0x79, 0x70]);
    }

    /// E4: the 403-with-admin-body maps to the admin-hint error text, and
    /// a pending row against a tiny timeout errors with the resume hint.
    #[tokio::test]
    async fn game_clip_error_mapping() {
        // The admin-gate 403.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/admin/game-clips"))
            .respond_with(ResponseTemplate::new(403).set_body_string("Admin access required"))
            .mount(&server)
            .await;
        let body = serde_json::json!({ "game_id": "c984f594-1c4f-4483-a277-55c7bcf498ee" });
        let report = post_game_clip(&server.uri(), "t", &body)
            .await
            .unwrap_err()
            .into_report();
        let text = report.to_string();
        assert!(
            text.contains("auth token create --permission admin"),
            "{text}"
        );

        // The failed-status error carries the --retry hint against a
        // real status JSON (the helper backs BOTH handler arms — see
        // `game_clip_failed_status_error_carries_the_retry_hint`).

        // A pending row against a tiny timeout → Timeout with the hint
        // (a sub-second timeout formats as 0s — the hint text is what
        // matters; timeout_hint(900) pins the seconds formatting).
        let server = MockServer::start().await;
        let id = uuid::Uuid::parse_str("4f0a3c2e-1111-4222-8333-444455556666").unwrap();
        Mock::given(method("GET"))
            .and(path(format!("/api/admin/game-clips/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(clip_status("pending")))
            .mount(&server)
            .await;
        match tokio::time::timeout(
            Duration::from_secs(5),
            poll_game_clip(&server.uri(), "test-token", id, Duration::from_millis(60)),
        )
        .await
        .expect("the tiny timeout must fire within the harness bound")
        .unwrap_err()
        {
            GameClipError::Timeout(_) => {
                let text = GameClipError::Timeout(60).into_report().to_string();
                assert!(text.contains("Timed out after 60s"), "{text}");
                assert!(text.contains("Re-run the same command to resume"), "{text}");
                assert!(text.contains("served from the cache"), "{text}");
            }
            other => panic!("expected Timeout, got {other:?}"),
        }
    }

    /// PR review pin (DEV-2886 round 1): the plan maps the admin-gate 403
    /// to the mint hint. `AdminApiUser` answers an ADMIN user whose token
    /// lacks the admin scope with `missing permission: admin` (the most
    /// likely misconfiguration for Byte's token) — that 403 must also
    /// surface the `--permission admin` mint hint.
    #[tokio::test]
    async fn game_clip_scoped_token_403_surfaces_the_admin_mint_hint() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/admin/game-clips"))
            .respond_with(ResponseTemplate::new(403).set_body_string("missing permission: admin"))
            .mount(&server)
            .await;
        let body = serde_json::json!({ "game_id": "c984f594-1c4f-4483-a277-55c7bcf498ee" });
        let text = post_game_clip(&server.uri(), "t", &body)
            .await
            .unwrap_err()
            .into_report()
            .to_string();
        assert!(
            text.contains("auth token create --permission admin"),
            "a missing-admin-scope 403 must carry the mint hint, got: {text}"
        );
    }

    /// PR review round 1 (issue 7): the failed-status message is built
    /// by a helper shared by BOTH handler arms (the immediate
    /// failed-status check and the post-poll check) — pin it against a
    /// real status JSON so the mapping is exercised, not a literal
    /// checked against itself.
    #[test]
    fn game_clip_failed_status_error_carries_the_retry_hint() {
        let report = failed_clip_error(&clip_status("failed"));
        let text = report.to_string();
        assert!(text.contains("pass --retry to re-render"), "{text}");
        // The attempts count comes from the status JSON, not a literal.
        assert!(text.contains("1 attempt(s)"), "{text}");
        let report = failed_clip_error(&serde_json::json!({ "status": "failed", "attempts": 3 }));
        let text = report.to_string();
        assert!(text.contains("3 attempt(s)"), "{text}");
    }

    /// PR review round 1 (issue 7): a failed row ends the poll
    /// immediately (no sleep) — the handler's post-poll arm then maps it
    /// through `failed_clip_error`. This pins the poll-side wiring: a
    /// failed status exits the loop, not just rendered.
    #[tokio::test]
    async fn game_clip_poll_returns_failed_without_sleeping() {
        let server = MockServer::start().await;
        let id = uuid::Uuid::parse_str("4f0a3c2e-1111-4222-8333-444455556666").unwrap();
        Mock::given(method("GET"))
            .and(path(format!("/api/admin/game-clips/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(clip_status("failed")))
            .expect(1)
            .mount(&server)
            .await;

        let started = std::time::Instant::now();
        let clip = tokio::time::timeout(
            Duration::from_secs(5),
            poll_game_clip(&server.uri(), "test-token", id, Duration::from_secs(30)),
        )
        .await
        .expect("a failed row must end the poll immediately")
        .unwrap();
        assert_eq!(clip["status"], "failed");
        assert!(started.elapsed() < Duration::from_secs(2));
        // The handler-level mapping the CLI surfaces for that answer:
        let text = failed_clip_error(&clip).to_string();
        assert!(text.contains("pass --retry to re-render"), "{text}");
    }

    /// E5: the timeout hint names the resume path (pure — no mock).
    #[test]
    fn game_clip_timeout_hint_names_resume() {
        let hint = timeout_hint(900);
        assert!(hint.contains("Timed out after 900s"), "{hint}");
        assert!(hint.contains("Re-run the same command to resume"), "{hint}");
        assert!(hint.contains("served from the cache"), "{hint}");
    }
}
