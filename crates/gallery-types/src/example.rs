//! Canonical example values.
//!
//! Every wire DTO implements [`Example`]; `docs/API.md` and `docs/api-examples/*.json`
//! are generated from these values, and the web client uses them as mock data.

use crate::auth::{DevicePrincipal, DeviceScope, Platform, Principal, Role};
use crate::client_meta::{ClientMeta, ResourceRole};
use crate::edits::{Adjustments, CropBox, Dimensions, EDITS_VERSION, Edits, RedEye, ToneExpansion};
use crate::faces::{FaceBox, FaceLandmarks, NormPoint};
use crate::geo::{BBox, GeoPoint};
use crate::hash::Sha256Digest;
use crate::ids::*;
use crate::media::{Orientation, Rating};
use crate::search::{Cmp, SearchQuery, TextField, TextMode};
use crate::time::{LocalDateTime, TakenAt, Timestamp};

/// A representative, valid value of a type.
pub trait Example {
    /// The example value.
    fn example() -> Self;
}

impl<T: Example> Example for Vec<T> {
    fn example() -> Self {
        vec![T::example()]
    }
}

/// Fixed instant used by every example (`"2024-05-17T09:30:00Z"`).
pub const EXAMPLE_TIME_MS: i64 = 1_715_938_200_000;

/// Example timestamp, `offset_s` seconds after [`EXAMPLE_TIME_MS`].
pub fn example_time(offset_s: i64) -> Timestamp {
    Timestamp::from_unix_ms(EXAMPLE_TIME_MS + offset_s * 1000)
}

/// Example SHA-256 (of the empty string).
pub fn example_sha256() -> Sha256Digest {
    Sha256Digest([
        0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f, 0xb9,
        0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b, 0x78, 0x52,
        0xb8, 0x55,
    ])
}

impl Example for Timestamp {
    fn example() -> Self {
        example_time(0)
    }
}

impl Example for LocalDateTime {
    fn example() -> Self {
        "2024-05-17T12:30:00".parse().expect("valid literal")
    }
}

impl Example for TakenAt {
    fn example() -> Self {
        TakenAt {
            utc: example_time(0),
            offset_min: Some(180),
            local: LocalDateTime::example(),
        }
    }
}

impl Example for Rating {
    fn example() -> Self {
        Rating::new(4).expect("valid literal")
    }
}

impl Example for GeoPoint {
    fn example() -> Self {
        GeoPoint {
            lat: 59.9398,
            lon: 30.3146,
            alt: Some(12.0),
        }
    }
}

impl Example for BBox {
    fn example() -> Self {
        "30.2,59.8,30.5,60.0".parse().expect("valid literal")
    }
}

impl Example for FaceBox {
    fn example() -> Self {
        FaceBox {
            x: 0.42,
            y: 0.18,
            w: 0.12,
            h: 0.16,
        }
    }
}

impl Example for FaceLandmarks {
    fn example() -> Self {
        let p = |x, y| NormPoint { x, y };
        FaceLandmarks([
            p(0.455, 0.24),
            p(0.505, 0.24),
            p(0.48, 0.27),
            p(0.46, 0.30),
            p(0.50, 0.30),
        ])
    }
}

impl Example for Edits {
    fn example() -> Self {
        Edits {
            version: EDITS_VERSION,
            basis: Some(Dimensions {
                width: 6000,
                height: 4000,
            }),
            redeye: vec![RedEye {
                x: 2100,
                y: 1300,
                radius: 18,
            }],
            straighten_deg: Some(-1.5),
            crop: Some(CropBox {
                left: 120,
                top: 80,
                right: 5879,
                bottom: 3919,
            }),
            orientation: Some(Orientation::RightTop),
            adjustments: Some(Adjustments::example()),
        }
    }
}

impl Example for Adjustments {
    fn example() -> Self {
        Adjustments {
            exposure: 1.5,
            contrast: 2.0,
            saturation: 1.0,
            tint: 0.0,
            temperature: -1.0,
            shadows: 6.0,
            highlights: -4.0,
            expansion: ToneExpansion {
                black: 4,
                white: 251,
            },
        }
    }
}

impl Example for ClientMeta {
    fn example() -> Self {
        ClientMeta {
            platform: Some(Platform::Ios),
            local_id: Some("9F983DBA-EC35-42B8-8773-B597CF782EDD/L0/001".into()),
            cloud_id: None,
            resource_role: Some(ResourceRole::Original),
            original_file_name: Some("IMG_4211.HEIC".into()),
            albums: vec!["Дача".into(), "Family".into()],
            album_ids: vec![
                "B84E1E5C-3E0A-4F1B-9D7E-2C1A3B4D5E6F/L0/040".into(),
                "0D4E3E5C-1A2B-4C3D-8E9F-102030405060/L0/040".into(),
            ],
            favorite: Some(true),
            hidden: None,
            screenshot: None,
            live_photo_id: Some("6A1F3C2B-0D4E-4F55-9A11-3E2B1C0D9F88".into()),
            burst_id: None,
            burst_picked: None,
            taken_at: Some(example_time(0)),
            time_zone: Some("Europe/Moscow".into()),
            utc_offset_min: Some(180),
            location: Some(GeoPoint::example()),
            attach_to: None,
        }
    }
}

impl Example for SearchQuery {
    fn example() -> Self {
        SearchQuery::All {
            of: vec![
                SearchQuery::Rating {
                    cmp: Cmp::Gte,
                    value: Rating::new(3).expect("valid literal"),
                },
                SearchQuery::Text {
                    field: TextField::Tag,
                    mode: TextMode::Contains,
                    value: "дача".into(),
                },
            ],
        }
    }
}

impl Example for Principal {
    fn example() -> Self {
        Principal {
            user_id: UserId(1),
            role: Role::Editor,
            device: Some(DevicePrincipal {
                id: DeviceId(3),
                scopes: [DeviceScope::Upload, DeviceScope::Sync]
                    .into_iter()
                    .collect(),
            }),
        }
    }
}
