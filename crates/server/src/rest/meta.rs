//! Health / manifest / library-list handlers.

use axum::{extract::State, Json};
use serde::Serialize;
use tokito_symbols::search::LibInfo;

use crate::{
    error::AppError,
    generated_api::GeneratedStatus,
    state::{AppState, Manifest},
};

/// The baked artifact's metadata plus the live state of the generated
/// catalog (additive: older clients ignore `generated`).
#[derive(Serialize)]
pub struct ManifestResponse {
    #[serde(flatten)]
    pub catalog: Manifest,
    pub generated: GeneratedStatus,
}

pub async fn health() -> &'static str {
    "ok"
}

pub async fn manifest(State(s): State<AppState>) -> Json<ManifestResponse> {
    Json(ManifestResponse {
        catalog: (*s.manifest).clone(),
        generated: s.generated_status(),
    })
}

pub async fn libraries(State(s): State<AppState>) -> Result<Json<Vec<LibInfo>>, AppError> {
    let libs = s.pool.run(tokito_symbols::search::list_libraries).await??;
    Ok(Json(libs))
}
