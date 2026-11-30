//! Target names: the directory pattern (`%Y/%m/%d`) and file-name sanitising.

use gallery_types::{LocalDate, MediaFormat};

use super::error::{IngestError, IngestResult};

/// Longest stored file name in bytes (most file systems allow 255; suffixes need room).
const MAX_NAME_BYTES: usize = 200;

/// Checks a directory pattern: `/`-separated segments built from literal text and the
/// directives `%Y`, `%m`, `%d`, `%%`; no empty, `.` or `..` segments, not absolute.
pub fn validate_pattern(pattern: &str) -> IngestResult<()> {
    let sample = LocalDate(
        time::Date::from_calendar_date(2024, time::Month::May, 17)
            .map_err(|e| IngestError::invalid("library.directory_pattern", e.to_string()))?,
    );
    expand_pattern(pattern, sample).map(drop)
}

/// Expands the directory pattern for a capture date into a relative directory path
/// (possibly empty: files then go into the root itself).
pub fn expand_pattern(pattern: &str, date: LocalDate) -> IngestResult<String> {
    let bad = |m: &str| IngestError::invalid("library.directory_pattern", m.to_owned());
    let d = date.0;
    let mut out = String::with_capacity(pattern.len() + 8);
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('Y') => out.push_str(&format!("{:04}", d.year())),
            Some('m') => out.push_str(&format!("{:02}", u8::from(d.month()))),
            Some('d') => out.push_str(&format!("{:02}", d.day())),
            Some('%') => out.push('%'),
            _ => return Err(bad("only %Y, %m, %d and %% are supported")),
        }
    }
    let trimmed = out.trim_matches('/');
    if out.starts_with('/') {
        return Err(bad("must be relative"));
    }
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed
        .split('/')
        .any(|s| s.is_empty() || s == "." || s == ".." || s.contains('\0'))
    {
        return Err(bad("empty, '.' or '..' segment"));
    }
    if trimmed.split('/').any(|s| s.starts_with(".gallery")) {
        return Err(bad("segments must not start with .gallery"));
    }
    Ok(trimmed.to_owned())
}

/// Default extension for a format (used when a client sends a name without one).
pub fn default_extension(format: MediaFormat) -> &'static str {
    match format {
        MediaFormat::Jpeg => "jpg",
        MediaFormat::Raw => "raw",
        MediaFormat::Png => "png",
        MediaFormat::Tiff => "tif",
        MediaFormat::Bmp => "bmp",
        MediaFormat::Gif => "gif",
        MediaFormat::Webp => "webp",
        MediaFormat::Heif => "heic",
        MediaFormat::Avif => "avif",
        MediaFormat::Mp4 => "mp4",
        MediaFormat::Mov => "mov",
        MediaFormat::Avi => "avi",
        MediaFormat::Mts => "mts",
        MediaFormat::Mkv => "mkv",
        MediaFormat::Webm => "webm",
        MediaFormat::ThreeGp => "3gp",
        MediaFormat::Xmp => "xmp",
        MediaFormat::Aae => "aae",
        _ => "bin",
    }
}

/// Validates a client-supplied file name (`POST /uploads` `file_name`): non-empty, at
/// most 255 bytes, no path separators or control characters, not `.`/`..`.
pub fn check_client_name(name: &str) -> IngestResult<()> {
    let bad = |m: &str| IngestError::invalid("file_name", m.to_owned());
    if name.is_empty() || name.len() > 255 {
        return Err(bad("must be 1..=255 bytes"));
    }
    if name == "." || name == ".." {
        return Err(bad("not a file name"));
    }
    if name
        .chars()
        .any(|c| c == '/' || c == '\\' || c.is_control())
    {
        return Err(bad(
            "must not contain path separators or control characters",
        ));
    }
    Ok(())
}

/// The stored name for a file: path components, control characters and a leading dot
/// are removed, the length is capped (keeping the extension), and an empty result
/// becomes `import.<ext>`.
pub fn sanitize_name(name: &str, format: MediaFormat) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let mut clean: String = base
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .trim_start_matches('.')
        .to_owned();
    if clean.is_empty() || clean == "." || clean == ".." {
        clean = format!("import.{}", default_extension(format));
    }
    if clean.len() > MAX_NAME_BYTES {
        let (stem, ext) = crate::files::split_name(&clean);
        let ext = if ext.len() <= 16 { ext } else { "" };
        let mut cut = MAX_NAME_BYTES.saturating_sub(ext.len());
        while cut > 0 && !stem.is_char_boundary(cut.min(stem.len())) {
            cut -= 1;
        }
        clean = format!("{}{ext}", &stem[..cut.min(stem.len())]);
    }
    clean
}

/// Joins a relative directory and a name.
pub fn join_rel(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(y: i32, m: u8, d: u8) -> LocalDate {
        LocalDate(time::Date::from_calendar_date(y, time::Month::try_from(m).unwrap(), d).unwrap())
    }

    #[test]
    fn pattern_expansion() {
        assert_eq!(
            expand_pattern("%Y/%m/%d", date(2024, 5, 7)).unwrap(),
            "2024/05/07"
        );
        assert_eq!(
            expand_pattern("Фото/%Y-%m", date(2024, 5, 7)).unwrap(),
            "Фото/2024-05"
        );
        assert_eq!(expand_pattern("", date(2024, 5, 7)).unwrap(), "");
        assert_eq!(expand_pattern("100%%", date(2024, 5, 7)).unwrap(), "100%");
        for bad in ["/abs/%Y", "%Y/../x", "%H", "a//b", ".gallery-x/%Y"] {
            assert!(validate_pattern(bad).is_err(), "{bad}");
        }
        validate_pattern("%Y/%m/%d").unwrap();
    }

    #[test]
    fn names() {
        assert_eq!(
            sanitize_name("../../etc/IMG_1.JPG", MediaFormat::Jpeg),
            "IMG_1.JPG"
        );
        assert_eq!(
            sanitize_name(".hidden.jpg", MediaFormat::Jpeg),
            "hidden.jpg"
        );
        assert_eq!(sanitize_name("", MediaFormat::Png), "import.png");
        assert_eq!(sanitize_name("a\u{0}b.jpg", MediaFormat::Jpeg), "ab.jpg");
        let long = format!("{}.jpeg", "я".repeat(300));
        let s = sanitize_name(&long, MediaFormat::Jpeg);
        assert!(s.len() <= MAX_NAME_BYTES && s.ends_with(".jpeg"), "{s}");
        check_client_name("IMG.HEIC").unwrap();
        assert!(check_client_name("a/b").is_err());
        assert!(check_client_name("..").is_err());
        assert!(check_client_name("").is_err());
    }
}
