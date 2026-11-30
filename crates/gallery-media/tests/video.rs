//! Video: ffprobe metadata, playability, poster frames, transcoding. Skipped (with a
//! message) when ffmpeg/ffprobe are not installed.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use gallery_media::fixtures::{self, VideoKind};
use gallery_media::sniff;
use gallery_media::video::{self, Playability};
use gallery_types::media::{MediaFormat, MediaKind};

#[test]
fn probe_containers_and_codecs() {
    if skip_without_ffmpeg("probe_containers_and_codecs") {
        return;
    }
    let d = Dirs::new();
    let ff = ffmpeg_config();
    for (kind, name, format, codec, audio, direct) in [
        (
            VideoKind::Mov,
            "a.mov",
            MediaFormat::Mov,
            "h264",
            "aac",
            true,
        ),
        (
            VideoKind::Mp4,
            "a.mp4",
            MediaFormat::Mp4,
            "h264",
            "aac",
            true,
        ),
        (
            VideoKind::Mp4Hevc,
            "h.mp4",
            MediaFormat::Mp4,
            "hevc",
            "aac",
            false,
        ),
        (
            VideoKind::Avi,
            "a.avi",
            MediaFormat::Avi,
            "mpeg4",
            "pcm_s16le",
            false,
        ),
        (
            VideoKind::Mts,
            "a.mts",
            MediaFormat::Mts,
            "mpeg2video",
            "ac3",
            false,
        ),
    ] {
        let p = d.input.join(name);
        fixtures::video_file(kind, 96, 64, &p);
        let s = sniff::sniff_path(&p).unwrap().unwrap();
        assert_eq!((s.format, s.kind), (format, MediaKind::Video), "{name}");
        let md = video::probe(&p, &ff).unwrap();
        assert_eq!(md.kind, Some(MediaKind::Video), "{name}");
        assert_eq!((md.width, md.height), (Some(96), Some(64)), "{name}");
        let v = md.video.as_ref().unwrap();
        assert_eq!(v.video_codec.as_deref(), Some(codec), "{name}");
        assert_eq!(v.audio_codec.as_deref(), Some(audio), "{name}");
        let dur = v.duration_s.unwrap();
        assert!((0.8..1.5).contains(&dur), "{name}: duration {dur}");
        assert_eq!(
            matches!(video::playability(v), Playability::Direct),
            direct,
            "{name}: {:?}",
            video::playability(v)
        );
        if kind == VideoKind::Mts {
            assert!(v.interlaced, "{name}");
        }
    }
}

#[test]
fn quicktime_and_mp4_tags() {
    if skip_without_ffmpeg("quicktime_and_mp4_tags") {
        return;
    }
    let d = Dirs::new();
    let ff = ffmpeg_config();
    let mov = d.input.join("IMG_0001.MOV");
    fixtures::video_file(VideoKind::Mov, 96, 64, &mov);
    let md = video::probe(&mov, &ff).unwrap();
    let t = md.taken.unwrap();
    assert_eq!(
        t.local.map(|l| l.to_string()).as_deref(),
        Some("2021-07-04T13:45:10")
    );
    assert_eq!(t.offset_min, Some(180));
    let gps = md.gps.unwrap();
    assert!(
        (gps.lat - 59.94).abs() < 1e-6 && (gps.lon - 30.31).abs() < 1e-6,
        "{gps:?}"
    );
    assert_eq!(md.camera_make.as_deref(), Some("Apple"));
    assert_eq!(md.camera_model.as_deref(), Some("iPhone 12"));
    // The Live Photo content identifier.
    assert_eq!(md.content_id.as_deref(), Some(fixtures::MOV_CONTENT_ID));

    let mp4 = d.input.join("a.mp4");
    fixtures::video_file(VideoKind::Mp4, 96, 64, &mp4);
    let md = video::probe(&mp4, &ff).unwrap();
    assert_eq!(md.content_id, None);
    let t = md.taken.unwrap();
    // `creation_time` is an instant: no wall clock, no offset.
    assert_eq!((t.local, t.offset_min), (None, None));
    assert_eq!(
        t.utc.map(|u| u.as_unix_ms()),
        Some(
            "2021-07-04T10:45:10Z"
                .parse::<gallery_types::time::Timestamp>()
                .unwrap()
                .as_unix_ms()
        )
    );

    // Rotation metadata → orientation; the poster frame is display-oriented.
    let rot = d.input.join("rot.mp4");
    fixtures::video_with_rotation(&mp4, &rot, 90);
    let md = video::probe(&rot, &ff).unwrap();
    let o = md.orientation.unwrap();
    assert!(o.swaps_dimensions(), "{o:?}");
    let frame = video::poster_frame(&rot, 0.2, &ff, &gallery_media::Limits::default()).unwrap();
    assert_eq!(frame.dimensions(), (64, 96));
}

#[test]
fn poster_frames_and_transcode() {
    if skip_without_ffmpeg("poster_frames_and_transcode") {
        return;
    }
    let d = Dirs::new();
    let ff = ffmpeg_config();
    let limits = gallery_media::Limits::default();
    let avi = d.input.join("a.avi");
    fixtures::video_file(VideoKind::Avi, 320, 240, &avi);
    let f = video::poster_frame(&avi, 0.1, &ff, &limits).unwrap();
    assert_eq!(f.dimensions(), (320, 240));
    // Seeking past the end falls back to the first frame.
    let f = video::poster_frame(&avi, 3600.0, &ff, &limits).unwrap();
    assert_eq!(f.dimensions(), (320, 240));
    assert_eq!(video::default_poster_time(Some(1.0)), 0.1);
    assert_eq!(video::default_poster_time(Some(100.0)), 3.0);

    let mts = d.input.join("a.mts");
    fixtures::video_file(VideoKind::Mts, 320, 240, &mts);
    let out = d.out("a.mp4");
    let r = video::transcode(&mts, &out, 160, &ff).unwrap();
    assert_eq!(r.bytes, std::fs::metadata(&out).unwrap().len());
    let md = video::probe(&out, &ff).unwrap();
    let v = md.video.as_ref().unwrap();
    assert_eq!(v.video_codec.as_deref(), Some("h264"));
    assert_eq!(v.audio_codec.as_deref(), Some("aac"));
    assert_eq!(v.pix_fmt.as_deref(), Some("yuv420p"));
    assert_eq!((md.width, md.height), (Some(160), Some(120)));
    assert_eq!(video::playability(v), Playability::Direct);
    // faststart: `moov` precedes `mdat`.
    let bytes = std::fs::read(&out).unwrap();
    let pos = |t: &[u8]| bytes.windows(4).position(|w| w == t).unwrap();
    assert!(pos(b"moov") < pos(b"mdat"));
    // The output is never overwritten, and a failed call leaves the existing file alone.
    assert!(video::transcode(&mts, &out, 160, &ff).is_err());
    assert_eq!(std::fs::read(&out).unwrap(), bytes);
    let unrelated = d.out("unrelated.mp4");
    std::fs::write(&unrelated, b"keep me").unwrap();
    let junk = d.put("junk.mts", &[0x5a; 4096]);
    assert!(video::transcode(&junk, &unrelated, 160, &ff).is_err());
    assert_eq!(std::fs::read(&unrelated).unwrap(), b"keep me");
    // Small sources are not upscaled.
    let out2 = d.out("b.mp4");
    video::transcode(&mts, &out2, 4096, &ff).unwrap();
    let md = video::probe(&out2, &ff).unwrap();
    assert_eq!((md.width, md.height), (Some(320), Some(240)));
}

#[test]
fn ffmpeg_never_sees_a_bare_path_or_url() {
    let ff = ffmpeg_config();
    let args = ff.ffmpeg_args();
    for a in [
        "-nostdin",
        "-hide_banner",
        "-protocol_whitelist",
        "file,pipe",
        "-threads",
    ] {
        assert!(args.iter().any(|x| x == a), "{a} missing from {args:?}");
    }
    assert!(ff.ffprobe_args().iter().any(|x| x == "file,pipe"));
    let url = gallery_media::ffmpeg::file_url(std::path::Path::new("/x/-i http:evil")).unwrap();
    assert_eq!(url, "file:/x/-i http:evil");
    assert!(gallery_media::ffmpeg::file_url(std::path::Path::new("relative.mp4")).is_err());
}

#[test]
fn garbage_video_is_an_error_not_a_panic() {
    if skip_without_ffmpeg("garbage_video_is_an_error_not_a_panic") {
        return;
    }
    let d = Dirs::new();
    let ff = ffmpeg_config();
    let mut junk = b"\0\0\0\x18ftypisom\0\0\0\0isommp42".to_vec();
    junk.extend_from_slice(&[0x5a; 4096]);
    let p = d.put("junk.mp4", &junk);
    assert!(video::probe(&p, &ff).is_err());
    assert!(video::poster_frame(&p, 0.0, &ff, &gallery_media::Limits::default()).is_err());
    assert!(video::transcode(&p, &d.out("j.mp4"), 640, &ff).is_err());
    // A truncated real file probes or fails cleanly.
    let mp4 = d.input.join("t.mp4");
    fixtures::video_file(VideoKind::Mp4, 96, 64, &mp4);
    let full = std::fs::read(&mp4).unwrap();
    for n in [16, full.len() / 3, full.len() / 2, full.len() - 10] {
        let p = d.put(&format!("t{n}.mp4"), &full[..n]);
        let _ = video::probe(&p, &ff);
        let _ = video::poster_frame(&p, 0.0, &ff, &gallery_media::Limits::default());
    }
}
