//! The Battlesnake app registers the phone it runs on, and takes it off again
//! (DEV-3536). Only the app's own tokens get here; see [`NativeAppUser`].

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::internal_error;
use crate::{
    models::phone::{self, AppleEnvironment, Registration},
    routes::auth::NativeAppUser,
    state::AppState,
};

/// Fields are optional so that a missing one is our own 400.
#[derive(Deserialize)]
pub struct RegisterPhoneRequest {
    token: Option<String>,
    environment: Option<String>,
}

#[derive(Serialize)]
pub struct RegisterPhoneResponse {
    id: Uuid,
}

fn bad_request(message: &str) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, message.to_owned())
}

/// POST /api/phones - Register this phone, or refresh its registration
pub async fn register(
    State(state): State<AppState>,
    app: NativeAppUser,
    body: Result<Json<RegisterPhoneRequest>, JsonRejection>,
) -> Result<Json<RegisterPhoneResponse>, (StatusCode, String)> {
    // The rejection's own text can quote the body, and the body holds the
    // push token: never return or log it.
    let Ok(Json(request)) = body else {
        return Err(bad_request(
            "expected a JSON object with \"token\" and \"environment\"",
        ));
    };
    let token = request
        .token
        .ok_or_else(|| bad_request("missing required field: token"))?;
    let environment = request
        .environment
        .ok_or_else(|| bad_request("missing required field: environment"))?;
    let token = phone::normalize_push_token(&token)
        .ok_or_else(|| bad_request("invalid token: expected Apple's push token in hex"))?;
    let environment = AppleEnvironment::parse(&environment).ok_or_else(|| {
        bad_request("invalid environment: expected \"sandbox\" or \"production\"")
    })?;

    match phone::register(&state.db, app.grant_id, &token, environment)
        .await
        .map_err(|error| internal_error("register a phone", &error))?
    {
        Registration::Registered(id) => {
            tracing::info!(user_id = %app.user_id, phone_id = %id, environment = environment.key(), "Phone registered");
            Ok(Json(RegisterPhoneResponse { id }))
        }
        Registration::GrantEnded => Err((
            StatusCode::UNAUTHORIZED,
            "Invalid or revoked token".to_owned(),
        )),
        Registration::TooMany => Err((
            StatusCode::CONFLICT,
            format!(
                "You already have {} other phones",
                phone::MAX_PHONES_PER_USER
            ),
        )),
    }
}

/// DELETE /api/phones/{id} - Take one of the player's phones off
pub async fn remove(
    State(state): State<AppState>,
    app: NativeAppUser,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    let removed = match Uuid::parse_str(&id) {
        Ok(id) => phone::remove(&state.db, app.user_id, id)
            .await
            .map_err(|error| internal_error("remove a phone", &error))?,
        Err(_) => false,
    };
    if removed {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err((StatusCode::NOT_FOUND, "Phone not found".to_owned()))
    }
}
