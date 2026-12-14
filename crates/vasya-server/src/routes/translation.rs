//! Human-session authenticated translation. Secrets are encrypted per user.
use crate::{auth::UserId, context::ServerContext, error::ApiError};
use axum::{extract::State, Extension, Json};
use serde::Deserialize;
use std::sync::Arc;
use axum::extract::Path;
use vasya_core::translation::{
    presets, ProfileUpdate, ProviderPreset, TranslationResult, TranslationService,
    TranslationSettings, TranslationSettingsUpdate,
};
fn service(ctx: &ServerContext, user: &UserId) -> TranslationService {
    TranslationService::new(
        ctx.data_dir
            .join("translation")
            .join(&user.0)
            .join("settings.enc"),
        ctx.manager.master_key_provider(),
    )
}
pub async fn get_settings(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
) -> Result<Json<TranslationSettings>, ApiError> {
    service(&ctx, &user)
        .settings()
        .await
        .map(Json)
        .map_err(ApiError::internal)
}
pub async fn put_settings(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Json(settings): Json<TranslationSettingsUpdate>,
) -> Result<Json<TranslationSettings>, ApiError> {
    service(&ctx, &user)
        .update(settings)
        .await
        .map(Json)
        .map_err(|error| ApiError::BadRequest(error.to_string()))
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranslateRequest {
    pub text: String,
    pub target_language: String,
    /// A saved profile id; omitted uses the active one.
    #[serde(default)]
    pub profile_id: Option<String>,
}
pub async fn translate(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Json(request): Json<TranslateRequest>,
) -> Result<Json<TranslationResult>, ApiError> {
    service(&ctx, &user)
        .translate_with(request.profile_id.as_deref(), &request.text, &request.target_language)
        .await
        .map(Json)
        .map_err(|error| ApiError::BadRequest(error.to_string()))
}

pub async fn list_presets() -> Json<Vec<ProviderPreset>> {
    Json(presets())
}
pub async fn create_profile(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Json(update): Json<ProfileUpdate>,
) -> Result<Json<TranslationSettings>, ApiError> {
    service(&ctx, &user)
        .save_profile(None, update)
        .await
        .map(Json)
        .map_err(|error| ApiError::BadRequest(error.to_string()))
}
pub async fn update_profile(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Path(id): Path<String>,
    Json(update): Json<ProfileUpdate>,
) -> Result<Json<TranslationSettings>, ApiError> {
    service(&ctx, &user)
        .save_profile(Some(id), update)
        .await
        .map(Json)
        .map_err(|error| ApiError::BadRequest(error.to_string()))
}
pub async fn delete_profile(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Path(id): Path<String>,
) -> Result<Json<TranslationSettings>, ApiError> {
    service(&ctx, &user)
        .delete_profile(&id)
        .await
        .map(Json)
        .map_err(|error| ApiError::BadRequest(error.to_string()))
}
pub async fn activate_profile(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Path(id): Path<String>,
) -> Result<Json<TranslationSettings>, ApiError> {
    service(&ctx, &user)
        .activate(&id)
        .await
        .map(Json)
        .map_err(|error| ApiError::BadRequest(error.to_string()))
}
