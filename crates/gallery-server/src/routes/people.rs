//! `/people*` (phase 6). The media of a person are listed by `GET /media?person=`, its
//! faces by `GET /people/{id}/faces`.

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};

use gallery_types::PersonId;
use gallery_types::api::Page;
use gallery_types::api::common::effective_limit;
use gallery_types::api::faces::FaceInfo;
use gallery_types::api::people::*;

use crate::auth::roles::{Editor, Viewer};
use crate::auth::scopes::People;
use crate::auth::{RequireRole, RequireRoleOrScope};
use crate::error::ApiResult;
use crate::extract::{ApiJson, ApiPath, ApiQuery};
use crate::state::AppState;

/// Routes of this feature.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/people", get(list).post(create))
        .route("/people/merge", post(merge))
        .route(
            "/people/{id}",
            get(detail).patch(update).delete(delete_person),
        )
        .route("/people/{id}/links", post(add_link).delete(remove_link))
        .route("/people/{id}/faces", get(person_faces))
}

async fn list(
    State(state): State<AppState>,
    _p: RequireRoleOrScope<Viewer, People>,
    ApiQuery(q): ApiQuery<PeopleQuery>,
) -> ApiResult<Json<Page<PersonSummary>>> {
    let limit = effective_limit(q.limit);
    Ok(Json(state.faces().list_people(q, limit).await?))
}

async fn create(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    ApiJson(r): ApiJson<CreatePersonRequest>,
) -> ApiResult<(StatusCode, Json<PersonDetail>)> {
    let d = state
        .faces()
        .create_person(r, p.visibility(), state.now())
        .await?;
    Ok((StatusCode::CREATED, Json(d)))
}

async fn detail(
    State(state): State<AppState>,
    p: RequireRoleOrScope<Viewer, People>,
    ApiPath(id): ApiPath<PersonId>,
) -> ApiResult<Json<PersonDetail>> {
    // Phase 7: a `people`-scoped device sees only its own links.
    let d = state.faces().person(id).await?;
    Ok(Json(crate::phone_people::visible_detail(&p, d)))
}

async fn person_faces(
    State(state): State<AppState>,
    _p: RequireRole<Viewer>,
    ApiPath(id): ApiPath<PersonId>,
    ApiQuery(q): ApiQuery<PersonFacesQuery>,
) -> ApiResult<Json<Page<FaceInfo>>> {
    let limit = effective_limit(q.limit);
    Ok(Json(
        state
            .faces()
            .person_faces(id, q.state, limit, q.cursor)
            .await?,
    ))
}

async fn update(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    ApiPath(id): ApiPath<PersonId>,
    ApiJson(r): ApiJson<UpdatePersonRequest>,
) -> ApiResult<Json<PersonDetail>> {
    Ok(Json(
        state
            .faces()
            .update_person(id, r, p.visibility(), state.now())
            .await?,
    ))
}

async fn delete_person(
    State(state): State<AppState>,
    _p: RequireRole<Editor>,
    ApiPath(id): ApiPath<PersonId>,
) -> ApiResult<StatusCode> {
    state.faces().delete_person(id, state.now()).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn merge(
    State(state): State<AppState>,
    _p: RequireRole<Editor>,
    ApiJson(r): ApiJson<MergePeopleRequest>,
) -> ApiResult<Json<PersonDetail>> {
    let now = state.now();
    let d = state
        .db()
        .write(move |tx| -> Result<PersonDetail, gallery_faces::Error> {
            // Phone reference faces (and so their person-level seeds, which the merge
            // moves) keep standing for the same human: they move to `into` instead of
            // being deleted with the merged people. Same transaction as the merge.
            tx.execute(
                "UPDATE reference_faces SET person_id = ?1, updated_at = ?2 \
                  WHERE person_id IN (SELECT value FROM json_each(?3)) AND person_id <> ?1 \
                    AND EXISTS (SELECT 1 FROM persons WHERE id = ?1)",
                gallery_db::rusqlite::params![
                    r.into,
                    now,
                    serde_json::to_string(&r.people).unwrap_or_else(|_| "[]".into())
                ],
            )?;
            gallery_faces::ops::merge_people(tx, &r, now)
        })
        .await?;
    state.db().notify_jobs();
    Ok(Json(d))
}

async fn add_link(
    State(state): State<AppState>,
    p: RequireRoleOrScope<Editor, People>,
    ApiPath(id): ApiPath<PersonId>,
    ApiJson(r): ApiJson<PersonLink>,
) -> ApiResult<Json<PersonDetail>> {
    // Phase 7: a device creates only its own contact/album links.
    let r = crate::phone_people::scope_link(&p, r)?;
    let album = r.source == PersonLinkSource::Album;
    let d = state.faces().add_link(id, r, state.now()).await?;
    if album {
        crate::phone_people::album_links_changed(&state).await;
    }
    Ok(Json(crate::phone_people::visible_detail(&p, d)))
}

async fn remove_link(
    State(state): State<AppState>,
    p: RequireRoleOrScope<Editor, People>,
    ApiPath(id): ApiPath<PersonId>,
    ApiQuery(q): ApiQuery<PersonLinkQuery>,
) -> ApiResult<Json<PersonDetail>> {
    // Phase 7: a device removes only its own contact/album links.
    let q = crate::phone_people::scope_link_query(&p, q)?;
    let d = state
        .faces()
        .remove_link(id, q.source, q.external_id, q.device_id, state.now())
        .await?;
    Ok(Json(crate::phone_people::visible_detail(&p, d)))
}
