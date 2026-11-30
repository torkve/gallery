//! Video: probing (ffprobe JSON), poster frames, browser-playability decision and
//! transcoding to H.264/AAC MP4 with faststart (DESIGN.md §6). ffmpeg is invoked as
//! [`crate::ffmpeg`] prescribes.

use std::path::Path;

use gallery_types::GeoPoint;
use gallery_types::media::{MediaKind, Orientation};
use image::{ImageFormat, RgbImage};
use serde::{Deserialize, Serialize};

use crate::decode;
use crate::error::{MediaError, Result};
use crate::ffmpeg::{self, FfmpegConfig};
use crate::limits::Limits;
use crate::metadata::{CaptureTime, Metadata, VideoInfo};
use crate::os_args;

/// Largest ffprobe output accepted.
const MAX_PROBE_JSON: usize = 4 << 20;

type Obj = serde_json::Map<String, serde_json::Value>;

fn tag<'a>(tags: Option<&'a Obj>, key: &str) -> Option<&'a str> {
    tags?
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .and_then(|(_, v)| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn str_field<'a>(o: &'a Obj, key: &str) -> Option<&'a str> {
    o.get(key)?.as_str()
}

fn u32_field(o: &Obj, key: &str) -> Option<u32> {
    o.get(key)?
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .filter(|v| *v > 0)
}

fn obj_field<'a>(o: &'a Obj, key: &str) -> Option<&'a Obj> {
    o.get(key)?.as_object()
}

/// Runs ffprobe on `path` and maps the result to [`Metadata`].
pub fn probe(path: &Path, ff: &FfmpegConfig) -> Result<Metadata> {
    let mut args = ff.ffprobe_args();
    args.extend(os_args![
        "-print_format",
        "json",
        "-show_format",
        "-show_streams"
    ]);
    args.push(ffmpeg::file_url(path)?);
    let out = ffmpeg::run_ok(&ff.ffprobe, &args, MAX_PROBE_JSON, ff.timeout())?;
    parse_probe(&out)
}

/// Maps ffprobe JSON output to [`Metadata`]. Unknown fields are ignored; garbled
/// values become `None`. Only output that is not a JSON object, or that lacks a
/// container or a video stream, is an error.
pub fn parse_probe(json: &[u8]) -> Result<Metadata> {
    let root: serde_json::Value = serde_json::from_slice(json)
        .map_err(|e| MediaError::Ffmpeg(format!("unparsable ffprobe output: {e}")))?;
    let empty = Obj::new();
    let root = root.as_object().unwrap_or(&empty);
    let format = obj_field(root, "format").unwrap_or(&empty);
    let streams: Vec<&Obj> = root
        .get("streams")
        .and_then(serde_json::Value::as_array)
        .map(|a| a.iter().filter_map(serde_json::Value::as_object).collect())
        .unwrap_or_default();
    let is_pic = |s: &Obj| {
        obj_field(s, "disposition")
            .and_then(|d| d.get("attached_pic"))
            .and_then(serde_json::Value::as_i64)
            == Some(1)
    };
    let video = streams
        .iter()
        .copied()
        .find(|s| str_field(s, "codec_type") == Some("video") && !is_pic(s));
    let audio = streams
        .iter()
        .copied()
        .find(|s| str_field(s, "codec_type") == Some("audio"));
    let Some(container) = str_field(format, "format_name").map(str::to_string) else {
        return Err(MediaError::Unsupported("ffprobe found no container".into()));
    };
    let Some(video) = video else {
        return Err(MediaError::Unsupported("no video stream".into()));
    };
    let ftags = obj_field(format, "tags");
    let vtags = obj_field(video, "tags");
    let any_tag = |key: &str| tag(ftags, key).or_else(|| tag(vtags, key));
    let vstr = |key: &str| str_field(video, key).map(str::to_string);

    let info = VideoInfo {
        duration_s: str_field(format, "duration")
            .and_then(|d| d.parse::<f64>().ok())
            .filter(|d| d.is_finite() && *d >= 0.0),
        container,
        major_brand: tag(ftags, "major_brand").map(str::to_string),
        video_codec: vstr("codec_name"),
        pix_fmt: vstr("pix_fmt"),
        profile: vstr("profile"),
        audio_codec: audio
            .and_then(|a| str_field(a, "codec_name"))
            .map(str::to_string),
        frame_rate: str_field(video, "avg_frame_rate").and_then(parse_ratio),
        bit_rate: str_field(format, "bit_rate").and_then(|b| b.parse().ok()),
        interlaced: str_field(video, "field_order")
            .is_some_and(|f| !matches!(f, "progressive" | "unknown")),
    };

    let rotation = tag(vtags, "rotate")
        .and_then(|r| r.parse::<f64>().ok())
        .filter(|r| r.is_finite())
        .or_else(|| {
            video
                .get("side_data_list")
                .and_then(serde_json::Value::as_array)?
                .iter()
                .find_map(|sd| sd.get("rotation").and_then(serde_json::Value::as_f64))
                .map(|r| -r)
        });

    let taken = any_tag("com.apple.quicktime.creationdate")
        .and_then(parse_local_with_offset)
        .or_else(|| any_tag("creation_time").and_then(parse_instant));

    let gps = any_tag("com.apple.quicktime.location.ISO6709")
        .or_else(|| any_tag("location"))
        .and_then(parse_iso6709);

    Ok(Metadata {
        kind: Some(MediaKind::Video),
        width: u32_field(video, "width"),
        height: u32_field(video, "height"),
        orientation: rotation.map(rotation_to_orientation),
        taken,
        gps,
        camera_make: any_tag("com.apple.quicktime.make")
            .or_else(|| any_tag("com.android.manufacturer"))
            .or_else(|| any_tag("make"))
            .map(str::to_string),
        camera_model: any_tag("com.apple.quicktime.model")
            .or_else(|| any_tag("com.android.model"))
            .or_else(|| any_tag("model"))
            .map(str::to_string),
        title: any_tag("title").map(str::to_string),
        caption: any_tag("comment")
            .or_else(|| any_tag("description"))
            .map(str::to_string),
        video: Some(info),
        content_id: any_tag("com.apple.quicktime.content.identifier")
            .and_then(crate::metadata::content_id),
        ..Metadata::default()
    })
}

fn parse_ratio(s: &str) -> Option<f64> {
    let (n, d) = s.split_once('/')?;
    let (n, d): (f64, f64) = (n.parse().ok()?, d.parse().ok()?);
    (d != 0.0 && n > 0.0)
        .then(|| n / d)
        .filter(|v| v.is_finite())
}

/// Clockwise display rotation in degrees → orientation.
fn rotation_to_orientation(deg: f64) -> Orientation {
    let q = ((deg / 90.0).round() as i64).rem_euclid(4);
    Orientation::compose(false, q as u8)
}

/// `2021-07-04T13:45:10+0300` (Apple `creationdate`): wall clock and offset.
fn parse_local_with_offset(s: &str) -> Option<CaptureTime> {
    let local = crate::metadata::parse_exif_datetime(s)?;
    let time_part = s.split_once('T').map(|(_, t)| t)?;
    let off = time_part
        .find(['+', '-', 'Z'])
        .and_then(|i| crate::metadata::exif_parse_offset(&time_part[i..]));
    Some(crate::metadata::exif_capture_time(local, off))
}

/// `2021-07-04T10:45:10.000000Z` (QuickTime `creation_time`): an instant only.
fn parse_instant(s: &str) -> Option<CaptureTime> {
    let t = time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()?;
    // Cameras without a clock write the QuickTime epoch or the Unix epoch.
    if t.year() < 1980 {
        return None;
    }
    Some(CaptureTime {
        local: None,
        offset_min: None,
        utc: Some(gallery_types::time::Timestamp::from_offset_date_time(t)),
    })
}

/// ISO 6709 `±DD.DDDD±DDD.DDDD[±AAA.AAA][CRSxxx]/`.
fn parse_iso6709(s: &str) -> Option<GeoPoint> {
    let mut nums = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() && nums.len() < 3 {
        if b[i] == b'+' || b[i] == b'-' {
            let start = i;
            i += 1;
            while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
                i += 1;
            }
            nums.push(s.get(start..i)?.parse::<f64>().ok()?);
        } else if b[i] == b'/' || b[i].is_ascii_alphabetic() {
            break;
        } else {
            return None;
        }
    }
    let p = GeoPoint {
        lat: *nums.first()?,
        lon: *nums.get(1)?,
        alt: nums.get(2).copied(),
    };
    p.validate().ok()?;
    Some(p)
}

/// Whether browsers can play the original.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum Playability {
    /// Serve the original.
    Direct,
    /// Serve a cached H.264/AAC MP4 instead.
    Transcode {
        /// Why.
        reason: String,
    },
}

/// Decides from container and codecs whether a browser can play the file as is.
pub fn playability(v: &VideoInfo) -> Playability {
    let t = |r: String| Playability::Transcode { reason: r };
    let c = v.container.as_str();
    let mp4_family = c.split(',').any(|f| f == "mp4" || f == "mov");
    let webm_family = c.split(',').any(|f| f == "webm");
    if !(mp4_family || webm_family) {
        return t(format!("container {c}"));
    }
    if v.interlaced {
        return t("interlaced video".into());
    }
    let vc = v.video_codec.as_deref().unwrap_or("none");
    let pix_ok = v
        .pix_fmt
        .as_deref()
        .is_none_or(|p| matches!(p, "yuv420p" | "yuvj420p"));
    let video_ok = if mp4_family {
        matches!(vc, "h264" | "av1" | "vp9") && pix_ok
    } else {
        matches!(vc, "vp8" | "vp9" | "av1") && pix_ok
    };
    if !video_ok {
        let pf = v.pix_fmt.as_deref().unwrap_or("?");
        return t(format!("video codec {vc} ({pf})"));
    }
    let audio_ok = match v.audio_codec.as_deref() {
        None => true,
        Some(a) if mp4_family => matches!(a, "aac" | "mp3" | "opus"),
        Some(a) => matches!(a, "opus" | "vorbis"),
    };
    if !audio_ok {
        return t(format!(
            "audio codec {}",
            v.audio_codec.as_deref().unwrap_or("?")
        ));
    }
    Playability::Direct
}

/// Extracts one frame at `at_s` seconds (display-oriented: ffmpeg applies the
/// rotation metadata) as RGB.
pub fn poster_frame(
    path: &Path,
    at_s: f64,
    ff: &FfmpegConfig,
    limits: &Limits,
) -> Result<RgbImage> {
    let grab = |t: f64| -> Result<Vec<u8>> {
        let mut args = ff.ffmpeg_args();
        args.extend(os_args!["-ss", format!("{:.3}", t.max(0.0)), "-i"]);
        args.push(ffmpeg::file_url(path)?);
        args.extend(os_args![
            "-frames:v",
            "1",
            "-an",
            "-sn",
            "-f",
            "image2pipe",
            "-c:v",
            "png",
            "pipe:1"
        ]);
        let cap = usize::try_from(limits.max_pixels.saturating_mul(4)).unwrap_or(usize::MAX);
        ffmpeg::run_ok(&ff.ffmpeg, &args, cap, ff.timeout())
    };
    let mut png = grab(at_s)?;
    if png.is_empty() && at_s > 0.0 {
        // Seeking past the end yields no frame: fall back to the first one.
        png = grab(0.0)?;
    }
    if png.is_empty() {
        return Err(MediaError::Decode("ffmpeg returned no frame".into()));
    }
    decode::decode_raster(&png, Some(ImageFormat::Png), limits).map(|(img, _)| img)
}

/// Default poster position: 10 % into the clip, at most 3 s (skips fade-ins).
pub fn default_poster_time(duration_s: Option<f64>) -> f64 {
    duration_s.map_or(0.0, |d| (d * 0.1).min(3.0))
}

/// Result of [`transcode`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscodeReport {
    /// Output size in bytes.
    pub bytes: u64,
}

/// Transcodes to H.264 (High, yuv420p) + AAC in MP4 with `+faststart`, longest edge at
/// most `max_edge` (never upscaled), deinterlacing interlaced frames. `output` must not
/// exist: it is reserved with `create_new` before ffmpeg runs, so an existing file is
/// an error and is left untouched, and on failure only the file this call created is
/// removed.
pub fn transcode(
    input: &Path,
    output: &Path,
    max_edge: u32,
    ff: &FfmpegConfig,
) -> Result<TranscodeReport> {
    let input_url = ffmpeg::file_url(input)?;
    let output_url = ffmpeg::file_url(output)?;
    // Reserve the output exclusively; ffmpeg then overwrites (`-y`) only the empty file
    // this call owns.
    std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(output)
        .map_err(|e| MediaError::io(output, e))?;
    let r = run_transcode(input_url, output_url, max_edge, ff).and_then(|()| {
        std::fs::metadata(output)
            .map(|m| TranscodeReport { bytes: m.len() })
            .map_err(|e| MediaError::io(output, e))
    });
    if r.is_err() {
        let _ = std::fs::remove_file(output);
    }
    r
}

fn run_transcode(
    input_url: std::ffi::OsString,
    output_url: std::ffi::OsString,
    max_edge: u32,
    ff: &FfmpegConfig,
) -> Result<()> {
    let m = max_edge.clamp(16, 8192);
    let vf = format!(
        "yadif=deint=interlaced,scale=w=min(iw\\,{m}):h=min(ih\\,{m}):force_original_aspect_ratio=decrease:force_divisible_by=2,format=yuv420p"
    );
    let mut args = ff.ffmpeg_args();
    args.extend(os_args!["-y", "-i"]);
    args.push(input_url);
    args.extend(os_args![
        "-map",
        "0:v:0",
        "-map",
        "0:a:0?",
        "-sn",
        "-dn",
        "-vf",
        vf,
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "23",
        "-profile:v",
        "high",
        "-c:a",
        "aac",
        "-b:a",
        "160k",
        "-ac",
        "2",
        "-movflags",
        "+faststart",
        "-f",
        "mp4"
    ]);
    // `-threads` before `-i` caps the decoder; repeated here it caps filters/encoder.
    args.extend(os_args!["-threads", ff.threads.clamp(1, 16).to_string()]);
    args.push(output_url);
    ffmpeg::run_ok(&ff.ffmpeg, &args, 64 * 1024, ff.timeout())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso6709() {
        let p = parse_iso6709("+59.9400+030.3100+012.500/").unwrap();
        assert!((p.lat - 59.94).abs() < 1e-9 && (p.lon - 30.31).abs() < 1e-9);
        assert_eq!(p.alt, Some(12.5));
        let p = parse_iso6709("-33.8688+151.2093/").unwrap();
        assert!(p.lat < 0.0 && p.alt.is_none());
        assert!(parse_iso6709("garbage").is_none());
        assert!(parse_iso6709("+99.0+000.0/").is_none());
        assert!(parse_iso6709("").is_none());
    }

    #[test]
    fn rotation() {
        assert_eq!(rotation_to_orientation(90.0), Orientation::RightTop);
        assert_eq!(rotation_to_orientation(-90.0), Orientation::LeftBottom);
        assert_eq!(rotation_to_orientation(180.0), Orientation::BottomRight);
        assert_eq!(rotation_to_orientation(0.0), Orientation::TopLeft);
    }

    #[test]
    fn playability_rules() {
        let mut v = VideoInfo {
            container: "mov,mp4,m4a,3gp,3g2,mj2".into(),
            video_codec: Some("h264".into()),
            pix_fmt: Some("yuv420p".into()),
            audio_codec: Some("aac".into()),
            ..VideoInfo::default()
        };
        assert_eq!(playability(&v), Playability::Direct);
        v.video_codec = Some("hevc".into());
        assert!(matches!(playability(&v), Playability::Transcode { .. }));
        v.video_codec = Some("h264".into());
        v.pix_fmt = Some("yuv420p10le".into());
        assert!(matches!(playability(&v), Playability::Transcode { .. }));
        v.pix_fmt = Some("yuv420p".into());
        v.container = "avi".into();
        assert!(matches!(playability(&v), Playability::Transcode { .. }));
        v.container = "mpegts".into();
        assert!(matches!(playability(&v), Playability::Transcode { .. }));
    }

    #[test]
    fn garbled_probe_output() {
        assert!(parse_probe(b"not json").is_err());
        assert!(parse_probe(b"{}").is_err());
        let md = parse_probe(
            br#"{"streams":[{"codec_type":"video","codec_name":7,"width":"x","tags":{"rotate":"abc"}}],
                 "format":{"format_name":"mov,mp4","duration":"nan","tags":{"creation_time":"garbage","location":"???"}}}"#,
        )
        .unwrap();
        assert_eq!(md.width, None);
        assert_eq!(md.video.unwrap().video_codec, None);
        let md = parse_probe(
            br#"{"streams":[{"codec_type":"video","codec_name":"h264","width":64,"height":48,"tags":{"rotate":"abc"}}],
                 "format":{"format_name":"mov,mp4","duration":"nan","tags":{"creation_time":"garbage","location":"???"}}}"#,
        )
        .unwrap();
        assert_eq!(md.width, Some(64));
        assert!(md.taken.is_none() && md.gps.is_none() && md.orientation.is_none());
        assert_eq!(md.video.unwrap().duration_s, None);
    }
}
