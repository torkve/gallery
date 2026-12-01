//! Shared fixtures: a real SQLite database with every migration, media rows, a
//! synthetic pixel source and a helper that runs one job through its handler.

#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gallery_db::jobs::{self, Clock, JobContext, JobHandler};
use gallery_db::{Db, DbOptions};
use gallery_faces::engine::FaceEngine;
use gallery_faces::engine::fake::{FakeEngine, paint_face};
use gallery_faces::pipeline::{Pipeline, PixelError, PixelFuture, PixelSource};
use gallery_faces::{Faces, FacesSettings};
use gallery_library::roots::{RootKind, ensure_root};
use gallery_library::testing::MediaFixture;
use gallery_types::{FaceBox, MediaId, MediaKind, PersonId, RootId, Timestamp};
use image::RgbImage;

pub const NOW: Timestamp = Timestamp::from_unix_secs(1_750_000_000);

/// Synthetic images per media item; missing items are `Undecodable`.
#[derive(Default)]
pub struct FakePixels {
    pub images: Mutex<HashMap<MediaId, RgbImage>>,
}

impl PixelSource for FakePixels {
    fn oriented(&self, media: MediaId, _max_edge: u32) -> PixelFuture<'_, RgbImage> {
        let img = self.images.lock().unwrap().get(&media).cloned();
        Box::pin(async move { img.ok_or_else(|| PixelError::Undecodable("no fixture".into())) })
    }

    fn face_crop(&self, media: MediaId, _rect: FaceBox, _size: u32) -> PixelFuture<'_, PathBuf> {
        let known = self.images.lock().unwrap().contains_key(&media);
        Box::pin(async move {
            if known {
                Ok(PathBuf::from(format!("/crops/{media}.jpg")))
            } else {
                Err(PixelError::NotFound)
            }
        })
    }
}

pub struct Env {
    pub _dir: tempfile::TempDir,
    pub db: Db,
    pub root: RootId,
    pub pixels: Arc<FakePixels>,
    pub engine: Arc<dyn FaceEngine>,
    pub settings: FacesSettings,
    pub clock: Clock,
    pub n: Mutex<u32>,
}

impl Env {
    pub async fn new() -> Env {
        Self::with(FacesSettings::default(), Arc::new(FakeEngine::new())).await
    }

    pub async fn with(settings: FacesSettings, engine: Arc<dyn FaceEngine>) -> Env {
        let dir = tempfile::tempdir().unwrap();
        let mut o = DbOptions::new(dir.path().join("gallery.db"));
        o.readers = 2;
        let db = Db::open(
            &o,
            &[
                gallery_db::CORE_MIGRATIONS,
                gallery_auth::MIGRATIONS,
                gallery_library::MIGRATIONS,
                gallery_faces::MIGRATIONS,
            ],
            NOW,
        )
        .unwrap();
        let root_path = dir.path().join("lib");
        std::fs::create_dir_all(&root_path).unwrap();
        let root = db
            .write(move |tx| ensure_root(tx, &root_path, RootKind::Library, NOW))
            .await
            .unwrap();
        Env {
            _dir: dir,
            db,
            root,
            pixels: Arc::new(FakePixels::default()),
            engine,
            settings,
            clock: Arc::new(|| NOW),
            n: Mutex::new(0),
        }
    }

    pub fn faces(&self) -> Faces {
        Faces::new(
            self.db.clone(),
            self.settings.clone(),
            Some(self.engine.clone()),
            self.pixels.clone(),
            "",
            "",
        )
    }

    pub fn pipeline(&self) -> Pipeline {
        self.faces().pipeline().unwrap()
    }

    /// A photo row (no file on disk) showing `img`.
    pub async fn photo(&self, img: RgbImage) -> MediaId {
        let id = self.media(MediaKind::Photo).await;
        self.pixels.images.lock().unwrap().insert(id, img);
        id
    }

    pub async fn media(&self, kind: MediaKind) -> MediaId {
        let n = {
            let mut n = self.n.lock().unwrap();
            *n += 1;
            *n
        };
        let mut f = MediaFixture::new(self.root, format!("IMG_{n}.JPG"));
        f.kind = kind;
        self.db.write(move |tx| f.insert(tx, NOW)).await.unwrap()
    }

    /// Runs the job `(kind, key)` (must be queued) through `handler` once.
    pub async fn run<H: JobHandler>(&self, handler: &H, key: &str) -> Result<(), jobs::JobError> {
        let key = key.to_owned();
        let kind = H::KIND;
        // Make the job due now regardless of its delay.
        let k2 = key.clone();
        self.db
            .write(move |tx| {
                tx.execute(
                    "UPDATE jobs SET run_after = ?3 WHERE kind = ?1 AND key = ?2",
                    rusqlite::params![kind, k2, NOW],
                )
                .map_err(gallery_db::Error::from)
            })
            .await
            .unwrap();
        let job = self
            .db
            .write(move |tx| jobs::claim(tx, kind, "test", Duration::from_secs(600), NOW))
            .await
            .unwrap()
            .expect("job queued");
        assert_eq!(job.key, key);
        let payload: H::Payload = serde_json::from_value(job.payload.clone()).unwrap();
        let ctx = JobContext::new(self.db.clone(), job.clone(), self.clock.clone());
        let r = handler.run(ctx.clone(), payload).await;
        if r.is_ok() && !ctx.is_completed() {
            self.db
                .write(move |tx| jobs::complete(tx, &job, NOW))
                .await
                .unwrap();
        }
        r
    }

    pub async fn scan(&self, media: MediaId) {
        let p = gallery_faces::jobs::FacesJob::new(self.pipeline());
        self.enqueue_scan(media).await;
        self.run(&p, &format!("media:{media}")).await.unwrap();
    }

    pub async fn enqueue_scan(&self, media: MediaId) {
        let job = gallery_faces::jobs::media_job::<gallery_faces::jobs::FacesJob>(media);
        self.db.enqueue(job, NOW).await.unwrap();
    }

    pub async fn index(&self) {
        let h = gallery_faces::jobs::IndexJob::new(
            Arc::new(self.settings.clone()),
            self.engine.recognizer().id.clone(),
        );
        self.db
            .write(|tx| gallery_faces::ops::schedule_index(tx, NOW, 0))
            .await
            .unwrap();
        self.run(&h, "all").await.unwrap();
    }

    pub async fn query<T: Send + 'static>(
        &self,
        f: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> T {
        self.db
            .read(move |tx| f(tx).map_err(gallery_db::Error::from))
            .await
            .unwrap()
    }

    pub async fn exec(&self, sql: &'static str) {
        self.db
            .write(move |tx| tx.execute_batch(sql).map_err(gallery_db::Error::from))
            .await
            .unwrap();
    }

    /// `(id, state, person, source, cluster, has_embedding)` of a media item's faces.
    pub async fn faces_of(&self, media: MediaId) -> Vec<FaceRow> {
        self.query(move |c| {
            let mut s = c.prepare(
                "SELECT f.id, f.state, f.person_id, f.source, f.cluster_id,
                        (SELECT count(*) FROM face_embeddings e WHERE e.face_id = f.id),
                        f.box_x, f.box_y, f.box_w, f.box_h, f.landmarks_json IS NOT NULL
                   FROM faces f WHERE f.media_id = ?1 ORDER BY f.id",
            )?;
            s.query_map([media], |r| {
                Ok(FaceRow {
                    id: r.get(0)?,
                    state: r.get(1)?,
                    person: r.get(2)?,
                    source: r.get(3)?,
                    cluster: r.get(4)?,
                    embeddings: r.get(5)?,
                    bbox: FaceBox {
                        x: r.get::<_, f64>(6)? as f32,
                        y: r.get::<_, f64>(7)? as f32,
                        w: r.get::<_, f64>(8)? as f32,
                        h: r.get::<_, f64>(9)? as f32,
                    },
                    landmarks: r.get(10)?,
                })
            })?
            .collect()
        })
        .await
    }

    /// A person row (no faces).
    pub async fn person(&self, name: &str) -> PersonId {
        let faces = self.faces();
        faces
            .create_person(
                gallery_types::api::people::CreatePersonRequest {
                    name: name.into(),
                    cluster_id: None,
                    faces: vec![],
                },
                gallery_types::Visibility::All,
                NOW,
            )
            .await
            .unwrap()
            .summary
            .id
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FaceRow {
    pub id: gallery_types::FaceId,
    pub state: String,
    pub person: Option<PersonId>,
    pub source: String,
    pub cluster: Option<i64>,
    pub embeddings: i64,
    pub bbox: FaceBox,
    pub landmarks: bool,
}

pub const RED: [u8; 3] = [240, 20, 20];
pub const GREEN: [u8; 3] = [20, 240, 20];
pub const BLUE: [u8; 3] = [20, 20, 240];
pub const YELLOW: [u8; 3] = [240, 240, 20];

/// An 800×600 image with one face per `(x, y, colour)` (side 120).
pub fn picture(faces: &[(u32, u32, [u8; 3])]) -> RgbImage {
    let mut img = RgbImage::new(800, 600);
    for (x, y, c) in faces {
        paint_face(&mut img, *x, *y, 120, *c);
    }
    img
}
