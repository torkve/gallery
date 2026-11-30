//! Phone people routes on top of `/people` (phase 7, DESIGN.md §11.3 "People"):
//! reference-face upload for the Contacts link and the proposed person ↔ contact
//! matches. Both accept a browser session or a device with the narrow `people`
//! scope; see [`crate::phone_people`].

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};

use gallery_types::PersonId;
use gallery_types::api::ErrorCode;
use gallery_types::api::sync::{ContactMatchesResponse, ReferenceFaceQuery, ReferenceFaceResponse};

use crate::auth::RequireRoleOrScope;
use crate::auth::roles::{Editor, Viewer};
use crate::auth::scopes::People;
use crate::error::{ApiError, ApiResult};
use crate::extract::{ApiPath, ApiQuery};
use crate::phone_people::{self, Scope};
use crate::state::AppState;

/// Routes of this feature.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/people/{id}/reference-faces", post(reference_face))
        .route("/people/contact-matches", get(contact_matches))
}

async fn reference_face(
    State(app): State<AppState>,
    p: RequireRoleOrScope<Editor, People>,
    ApiPath(id): ApiPath<PersonId>,
    ApiQuery(q): ApiQuery<ReferenceFaceQuery>,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<ReferenceFaceResponse>)> {
    let Some(device) = p.device_id() else {
        return Err(ApiError::new(
            ErrorCode::ValidationFailed,
            "reference faces belong to a paired device's contacts",
        ));
    };
    let face_id =
        phone_people::store_reference_face(&app, device, id, q.source, &q.external_id, &body)
            .await?;
    Ok((StatusCode::CREATED, Json(ReferenceFaceResponse { face_id })))
}

async fn contact_matches(
    State(app): State<AppState>,
    p: RequireRoleOrScope<Viewer, People>,
) -> ApiResult<Json<ContactMatchesResponse>> {
    let scope = match p.device_id() {
        Some(d) => Scope::Device(d),
        None => Scope::User(p.user_id),
    };
    Ok(Json(ContactMatchesResponse {
        items: phone_people::contact_matches(&app, scope).await?,
    }))
}
