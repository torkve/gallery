//! The faces façade used by the HTTP layer: people, faces, clusters, suggestions,
//! links, manual boxes and crops; the swappable engine slot (models loaded while the
//! server runs) and the "faces detected" hook.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use gallery_db::Db;
use gallery_types::api::Page;
use gallery_types::api::admin::LoadedFaceModels;
use gallery_types::api::common::Cursor;
use gallery_types::api::faces::{
    AssignClusterResponse, ClusterDismissResponse, FaceCluster, FaceInfo,
};
use gallery_types::api::people::{
    CreatePersonRequest, MergePeopleRequest, PeopleQuery, PersonDetail, PersonLink,
    PersonLinkSource, PersonSummary, UpdatePersonRequest,
};
use gallery_types::{
    DeviceId, FaceBox, FaceClusterId, FaceId, FaceState, MediaId, PersonId, Timestamp, Visibility,
};
use rusqlite::{Connection, OptionalExtension};

use crate::engine::FaceEngine;
use crate::error::{Error, Result};
use crate::pipeline::{Pipeline, PixelError, PixelSource};
use crate::settings::FacesSettings;
use crate::{ops, status, store};

/// Called inside the `faces` job's completing transaction when a scan stored new or
/// re-detected faces for a media item (`apply` inserted or updated detector rows). It
/// must stay cheap (an indexed check and at most a job enqueue): it holds the writer,
/// and an error rolls the scan back (the job is retried).
pub type DetectedHook = Arc<dyn Fn(&Connection, MediaId, Timestamp) -> Result<()> + Send + Sync>;

/// The loaded face engine, shared by every clone of [`Faces`] and read at the start of
/// each job, so a swap takes effect between jobs, never during one.
#[derive(Default)]
pub struct EngineSlot {
    inner: RwLock<Option<(Arc<dyn FaceEngine>, Timestamp)>>,
}

impl EngineSlot {
    /// The current engine.
    pub fn get(&self) -> Option<Arc<dyn FaceEngine>> {
        match self.inner.read() {
            Ok(g) => g.as_ref().map(|(e, _)| e.clone()),
            Err(p) => p.into_inner().as_ref().map(|(e, _)| e.clone()),
        }
    }

    /// Whether an engine is loaded.
    pub fn is_loaded(&self) -> bool {
        self.get().is_some()
    }

    fn loaded(&self) -> Option<LoadedFaceModels> {
        let read = |g: &Option<(Arc<dyn FaceEngine>, Timestamp)>| {
            g.as_ref().map(|(e, at)| LoadedFaceModels {
                detector: e.detector_id().to_owned(),
                recognizer: e.recognizer().id.clone(),
                loaded_at: *at,
            })
        };
        match self.inner.read() {
            Ok(g) => read(&g),
            Err(p) => read(&p.into_inner()),
        }
    }

    fn set(&self, engine: Arc<dyn FaceEngine>, at: Timestamp) {
        let mut g = match self.inner.write() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        *g = Some((engine, at));
    }
}

impl std::fmt::Debug for EngineSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineSlot")
            .field("loaded", &self.is_loaded())
            .finish()
    }
}

/// The faces domain service. Cheap to clone.
#[derive(Clone)]
pub struct Faces {
    db: Db,
    settings: Arc<FacesSettings>,
    engine: Arc<EngineSlot>,
    pixels: Arc<dyn PixelSource>,
    recognizer: String,
    detector: String,
    on_detected: Option<DetectedHook>,
}

impl std::fmt::Debug for Faces {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Faces")
            .field("detector", &self.detector)
            .field("recognizer", &self.recognizer)
            .field("engine", &self.engine.is_loaded())
            .finish_non_exhaustive()
    }
}

impl Faces {
    /// The service. `engine` is `None` when the models are not available; then
    /// `detector`/`recognizer` name the configured models.
    pub fn new(
        db: Db,
        settings: FacesSettings,
        engine: Option<Arc<dyn FaceEngine>>,
        pixels: Arc<dyn PixelSource>,
        detector: impl Into<String>,
        recognizer: impl Into<String>,
    ) -> Self {
        let (detector, recognizer) = match &engine {
            Some(e) => (e.detector_id().to_owned(), e.recognizer().id.clone()),
            None => (detector.into(), recognizer.into()),
        };
        let slot = EngineSlot::default();
        if let Some(e) = engine {
            slot.set(e, Timestamp::now());
        }
        Self {
            db,
            settings: Arc::new(settings),
            engine: Arc::new(slot),
            pixels,
            recognizer,
            detector,
            on_detected: None,
        }
    }

    /// Installs the "faces detected" hook (before the service is cloned into jobs).
    pub fn with_detected_hook(mut self, hook: DetectedHook) -> Self {
        self.on_detected = Some(hook);
        self
    }

    /// Loads `engine` into the running service (models that appeared after start-up).
    /// It must implement the configured models; jobs pick it up from their next run.
    /// Afterwards the caller schedules the backfill and the index pass
    /// ([`Faces::engine_loaded`]).
    pub fn set_engine(&self, engine: Arc<dyn FaceEngine>, now: Timestamp) -> Result<()> {
        if engine.detector_id() != self.detector || engine.recognizer().id != self.recognizer {
            return Err(Error::Conflict(format!(
                "engine implements {}/{}, configured are {}/{}",
                engine.detector_id(),
                engine.recognizer().id,
                self.detector,
                self.recognizer
            )));
        }
        self.engine.set(engine, now);
        Ok(())
    }

    /// Follow-up of a newly loaded engine: the backfill (photos without a current scan,
    /// kept faces without an embedding — which also covers `faces` jobs that completed
    /// without work while no engine was loaded) and a recognition pass.
    pub async fn engine_loaded(&self, now: Timestamp) -> Result<()> {
        self.schedule_backfill(now).await?;
        self.schedule_index(now).await
    }

    /// The shared engine slot.
    pub fn engine_slot(&self) -> &Arc<EngineSlot> {
        &self.engine
    }

    /// Settings.
    pub fn settings(&self) -> &Arc<FacesSettings> {
        &self.settings
    }

    /// The engine, if loaded (a snapshot: hold it for one unit of work).
    pub fn engine(&self) -> Option<Arc<dyn FaceEngine>> {
        self.engine.get()
    }

    /// Detector model id.
    pub fn detector_id(&self) -> &str {
        &self.detector
    }

    /// Recogniser model id.
    pub fn recognizer_id(&self) -> &str {
        &self.recognizer
    }

    /// The pipeline for the `faces` job with the current engine (when one is loaded).
    pub fn pipeline(&self) -> Option<Pipeline> {
        self.engine.get().map(|e| Pipeline {
            engine: e,
            pixels: self.pixels.clone(),
            settings: self.settings.clone(),
            on_detected: self.on_detected.clone(),
        })
    }

    /// Registers the job handlers (see [`crate::jobs::register`]).
    pub fn register_jobs(&self, engine: &mut gallery_db::jobs::JobEngine, concurrency: usize) {
        crate::jobs::register(engine, self, concurrency);
    }

    /// Schedules a recognition + clustering pass (start-up: picks up changed
    /// thresholds, see [`crate::index::fingerprint`]).
    pub async fn schedule_index(&self, now: Timestamp) -> Result<()> {
        self.write(move |c| ops::schedule_index(c, now, 60_000))
            .await
    }

    /// Enqueues the start-up backfill.
    pub async fn schedule_backfill(&self, now: Timestamp) -> Result<()> {
        crate::jobs::schedule_backfill(&self.db, now).await
    }

    async fn read<T: Send + 'static>(
        &self,
        f: impl FnOnce(&rusqlite::Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.db.read(move |tx| f(tx)).await
    }

    async fn write<T: Send + 'static>(
        &self,
        f: impl FnOnce(&rusqlite::Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let r = self.db.write(move |tx| f(tx)).await;
        self.db.notify_jobs();
        r
    }

    /// `GET /people`.
    pub async fn list_people(&self, q: PeopleQuery, limit: u32) -> Result<Page<PersonSummary>> {
        self.read(move |c| store::list_people(c, &q, limit)).await
    }

    /// `GET /people/{id}`.
    pub async fn person(&self, id: PersonId) -> Result<PersonDetail> {
        self.read(move |c| store::person_detail(c, id)).await
    }

    /// `POST /people`.
    pub async fn create_person(
        &self,
        req: CreatePersonRequest,
        vis: Visibility,
        now: Timestamp,
    ) -> Result<PersonDetail> {
        self.write(move |c| ops::create_person(c, &req, vis, now))
            .await
    }

    /// `PATCH /people/{id}`.
    pub async fn update_person(
        &self,
        id: PersonId,
        req: UpdatePersonRequest,
        vis: Visibility,
        now: Timestamp,
    ) -> Result<PersonDetail> {
        self.write(move |c| ops::update_person(c, id, &req, vis, now))
            .await
    }

    /// `DELETE /people/{id}`.
    pub async fn delete_person(&self, id: PersonId, now: Timestamp) -> Result<()> {
        self.write(move |c| ops::delete_person(c, id, now)).await
    }

    /// `POST /people/merge`.
    pub async fn merge_people(
        &self,
        req: MergePeopleRequest,
        now: Timestamp,
    ) -> Result<PersonDetail> {
        self.write(move |c| ops::merge_people(c, &req, now)).await
    }

    /// `POST /people/{id}/links`.
    pub async fn add_link(
        &self,
        id: PersonId,
        link: PersonLink,
        now: Timestamp,
    ) -> Result<PersonDetail> {
        self.write(move |c| ops::add_link(c, id, &link, now)).await
    }

    /// `DELETE /people/{id}/links`.
    pub async fn remove_link(
        &self,
        id: PersonId,
        source: PersonLinkSource,
        external_id: String,
        device_id: Option<DeviceId>,
        now: Timestamp,
    ) -> Result<PersonDetail> {
        self.write(move |c| ops::remove_link(c, id, source, &external_id, device_id, now))
            .await
    }

    /// `GET /faces/clusters`.
    pub async fn clusters(&self, limit: u32, cursor: Option<Cursor>) -> Result<Page<FaceCluster>> {
        let min = self.settings.min_cluster_size;
        self.read(move |c| store::list_clusters(c, min, limit, cursor.as_ref()))
            .await
    }

    /// `GET /faces/clusters/{id}/faces`.
    pub async fn cluster_faces(
        &self,
        cluster: FaceClusterId,
        limit: u32,
        cursor: Option<Cursor>,
    ) -> Result<Page<FaceInfo>> {
        self.read(move |c| store::list_cluster_faces(c, cluster, limit, cursor.as_ref()))
            .await
    }

    /// `POST /faces/clusters/{id}/assign`.
    pub async fn assign_cluster(
        &self,
        cluster: FaceClusterId,
        person: PersonId,
        now: Timestamp,
    ) -> Result<AssignClusterResponse> {
        self.write(move |c| ops::assign_cluster(c, cluster, person, now))
            .await
    }

    /// `POST /faces/clusters/{id}/dismiss`.
    pub async fn dismiss_cluster(
        &self,
        cluster: FaceClusterId,
        now: Timestamp,
    ) -> Result<ClusterDismissResponse> {
        self.write(move |c| ops::dismiss_cluster(c, cluster, now))
            .await
    }

    /// `POST /faces/clusters/{id}/restore`.
    pub async fn restore_cluster(
        &self,
        cluster: FaceClusterId,
        now: Timestamp,
    ) -> Result<ClusterDismissResponse> {
        self.write(move |c| ops::restore_cluster(c, cluster, now))
            .await
    }

    /// `GET /people/{id}/faces`.
    pub async fn person_faces(
        &self,
        person: PersonId,
        state: Option<FaceState>,
        limit: u32,
        cursor: Option<Cursor>,
    ) -> Result<Page<FaceInfo>> {
        self.read(move |c| store::list_person_faces(c, person, state, limit, cursor.as_ref()))
            .await
    }

    /// `GET /faces/suggestions`.
    pub async fn suggestions(
        &self,
        person: Option<PersonId>,
        limit: u32,
        cursor: Option<Cursor>,
    ) -> Result<Page<FaceInfo>> {
        self.read(move |c| store::list_suggestions(c, person, limit, cursor.as_ref()))
            .await
    }

    /// One face (`NotFound` for a face of a hidden item unless `vis` sees it).
    pub async fn face(&self, id: FaceId, vis: Visibility) -> Result<FaceInfo> {
        self.read(move |c| {
            store::require_face_visible(c, id, vis)?;
            store::face(c, id)
        })
        .await
    }

    /// `POST /faces/{id}/confirm`.
    pub async fn confirm(
        &self,
        id: FaceId,
        person: Option<PersonId>,
        vis: Visibility,
        now: Timestamp,
    ) -> Result<FaceInfo> {
        self.write(move |c| ops::confirm_face(c, id, person, vis, now))
            .await
    }

    /// `POST /faces/{id}/reject`.
    pub async fn reject(&self, id: FaceId, vis: Visibility, now: Timestamp) -> Result<FaceInfo> {
        self.write(move |c| ops::reject_face(c, id, vis, now)).await
    }

    /// `POST /faces/{id}/assign`.
    pub async fn assign(
        &self,
        id: FaceId,
        person: PersonId,
        vis: Visibility,
        now: Timestamp,
    ) -> Result<FaceInfo> {
        self.write(move |c| ops::assign_face(c, id, person, vis, now))
            .await
    }

    /// `DELETE /faces/{id}`.
    pub async fn delete_face(&self, id: FaceId, vis: Visibility, now: Timestamp) -> Result<()> {
        self.write(move |c| ops::delete_face(c, id, vis, now)).await
    }

    /// `POST /media/{id}/faces`.
    pub async fn create_manual(
        &self,
        media: MediaId,
        bbox: FaceBox,
        person: Option<PersonId>,
        vis: Visibility,
        now: Timestamp,
    ) -> Result<FaceInfo> {
        self.write(move |c| ops::create_manual_face(c, media, &bbox, person, vis, now))
            .await
    }

    /// `GET /faces/{id}/crop`: a square crop around the face (1.6 × its box) from the
    /// derivative cache.
    pub async fn crop(&self, id: FaceId, vis: Visibility) -> Result<PathBuf> {
        let (media, bbox, aspect) = self
            .read(move |c| {
                store::require_face_visible(c, id, vis)?;
                let f = store::face(c, id)?;
                let dims: Option<DisplayDims> = c
                    .query_row(
                        "SELECT width, height, orientation, edits_json FROM media WHERE id = ?1",
                        [f.media_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()?;
                Ok((f.media_id, f.bbox, dims.map_or(1.0, display_aspect)))
            })
            .await?;
        let rect = crate::geometry::crop_box(&bbox, aspect, 1.6);
        self.pixels
            .face_crop(media, rect, self.settings.crop_size)
            .await
            .map_err(|e| match e {
                PixelError::NotFound => Error::NotFound("media"),
                PixelError::Offline => Error::Offline,
                other => Error::Unavailable(other.to_string()),
            })
    }

    /// Progress and counts for `/admin/status`.
    pub async fn status(&self) -> Result<gallery_types::api::admin::FacesStatus> {
        let (d, r) = (self.detector.clone(), self.recognizer.clone());
        let loaded = self.engine.loaded();
        self.read(move |c| status::status(c, &d, &r, loaded)).await
    }
}

/// Stored width and height, EXIF orientation and edit document of an item.
type DisplayDims = (Option<i64>, Option<i64>, i64, Option<String>);

/// Width / height of the displayed (oriented, uncropped) item from the stored
/// dimensions and the effective orientation.
fn display_aspect(
    (w, h, orientation, edits): (Option<i64>, Option<i64>, i64, Option<String>),
) -> f32 {
    let (Some(w), Some(h)) = (w, h) else {
        return 1.0;
    };
    if w <= 0 || h <= 0 {
        return 1.0;
    }
    let edited = edits
        .as_deref()
        .and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok())
        .and_then(|v| v.get("orientation").and_then(serde_json::Value::as_i64));
    let o = edited.unwrap_or(orientation);
    if (5..=8).contains(&o) {
        h as f32 / w as f32
    } else {
        w as f32 / h as f32
    }
}
