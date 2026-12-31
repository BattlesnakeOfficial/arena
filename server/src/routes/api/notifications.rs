//! Notification switches and read marks for the Battlesnake app (DEV-3536).
//! Only the app's own tokens get here; see [`NativeAppUser`].

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::internal_error;
use crate::{
    models::{
        notification::{self, enabled_in},
        phone::AppleEnvironment,
    },
    notifications::{NotificationChannel, NotificationKind},
    routes::auth::NativeAppUser,
    state::AppState,
};

/// Can phones of each build environment get messages at all?
#[derive(Serialize)]
pub struct PushEnabled {
    production: bool,
    sandbox: bool,
}

#[derive(Serialize)]
pub struct SettingsResponse {
    push_enabled: PushEnabled,
    /// Only the kinds a player can switch.
    kinds: Vec<KindSettings>,
}

#[derive(Serialize)]
pub struct KindSettings {
    kind: &'static str,
    name: &'static str,
    description: &'static str,
    /// Only the channels this kind supports.
    channels: Vec<ChannelSetting>,
}

#[derive(Serialize)]
pub struct ChannelSetting {
    channel: &'static str,
    name: &'static str,
    enabled: bool,
}

fn kind_settings(preferences: &[(String, String, bool)], kind: NotificationKind) -> KindSettings {
    KindSettings {
        kind: kind.key(),
        name: kind.name(),
        description: kind.description(),
        channels: NotificationChannel::ALL
            .into_iter()
            .filter(|channel| kind.supports(*channel))
            .map(|channel| ChannelSetting {
                channel: channel.key(),
                name: channel.name(),
                enabled: enabled_in(preferences, kind, channel),
            })
            .collect(),
    }
}

/// GET /api/notifications/settings - The player's switches
pub async fn settings(
    State(state): State<AppState>,
    app: NativeAppUser,
) -> Result<Json<SettingsResponse>, (StatusCode, String)> {
    let preferences = notification::preferences(&state.db, app.user_id)
        .await
        .map_err(|error| internal_error("load notification settings", &error))?;
    Ok(Json(SettingsResponse {
        push_enabled: PushEnabled {
            production: state.phone_push.is_enabled(AppleEnvironment::Production),
            sandbox: state.phone_push.is_enabled(AppleEnvironment::Sandbox),
        },
        kinds: NotificationKind::ALL
            .into_iter()
            .filter(|kind| kind.toggleable())
            .map(|kind| kind_settings(&preferences, kind))
            .collect(),
    }))
}

/// Fields are optional so that a missing one is our own 422.
#[derive(Deserialize)]
pub struct ChangeSettingRequest {
    kind: Option<String>,
    channel: Option<String>,
    enabled: Option<bool>,
}

/// PUT /api/notifications/settings - Change one switch
pub async fn change_setting(
    State(state): State<AppState>,
    app: NativeAppUser,
    Json(request): Json<ChangeSettingRequest>,
) -> Result<Json<KindSettings>, (StatusCode, String)> {
    let unprocessable = |message: &str| (StatusCode::UNPROCESSABLE_ENTITY, message.to_owned());
    let kind = request
        .kind
        .as_deref()
        .and_then(NotificationKind::parse)
        .ok_or_else(|| unprocessable("missing or unknown kind"))?;
    let channel = request
        .channel
        .as_deref()
        .and_then(NotificationChannel::parse)
        .ok_or_else(|| unprocessable("missing or unknown channel"))?;
    let enabled = request
        .enabled
        .ok_or_else(|| unprocessable("missing required field: enabled"))?;
    if !kind.toggleable() || !kind.supports(channel) {
        return Err(unprocessable("this notification can't be switched"));
    }

    let failed = |error| internal_error("change a notification setting", &error);
    {
        let mut connection = state
            .db
            .acquire()
            .await
            .map_err(|error| failed(error.into()))?;
        notification::set_preference(&mut connection, app.user_id, kind, channel, enabled)
            .await
            .map_err(failed)?;
    }
    let preferences = notification::preferences(&state.db, app.user_id)
        .await
        .map_err(failed)?;
    Ok(Json(kind_settings(&preferences, kind)))
}

/// POST /api/notifications/{id}/read - Mark one of the player's own read
pub async fn mark_read(
    State(state): State<AppState>,
    app: NativeAppUser,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    let found = match Uuid::parse_str(&id) {
        Ok(id) => notification::mark_own_read(&state.db, app.user_id, id)
            .await
            .map_err(|error| internal_error("mark a notification read", &error))?,
        Err(_) => false,
    };
    if found {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err((StatusCode::NOT_FOUND, "Notification not found".to_owned()))
    }
}
