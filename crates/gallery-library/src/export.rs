//! `POST /export`: a ZIP archive streamed while it is written.
//!
//! Entries are STORED (photos and videos are already compressed), with the general
//! purpose flags "data descriptor follows" (the CRC is known only after streaming the
//! file) and "UTF-8 names". Entries of 4 GiB or more, offsets beyond 4 GiB and more
//! than 65 534 entries use the ZIP64 extensions. Files are opened one at a time, so an
//! export holds one descriptor regardless of its size. Rendered entries
//! ([`EntrySource::Render`]) are produced when the stream reaches them and opened at
//! once, so a render is never left waiting in the derivative cache (whose eviction
//! spares files only briefly) while earlier entries stream.

use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use bytes::{BufMut, Bytes, BytesMut};
use futures_util::Stream;
use tokio::io::AsyncReadExt;

use gallery_types::LocalDateTime;
use gallery_types::tags::name_key;

use crate::derivatives::ExportRender;
use crate::files::{FileLocation, LibraryFiles, split_name};

/// Size of the chunks the stream yields while copying file content.
pub const CHUNK: usize = 64 * 1024;

const U32_LIMIT: u64 = 0xFFFF_FFFF;
const U16_LIMIT: u64 = 0xFFFF;

/// Where the bytes of an entry come from.
#[derive(Debug, Clone)]
pub enum EntrySource {
    /// A library file, opened beneath its root.
    Library(FileLocation),
    /// A server-owned file (derivative cache).
    Path(PathBuf),
    /// A render of an item, produced by the stream's [`RenderEntry`] when the entry
    /// is reached, from the rendition (source file, edits, revision) resolved when the
    /// export was prepared.
    Render(Box<ExportRender>),
}

/// Future of a [`RenderEntry`] call: the path of the produced file.
pub type RenderFuture = Pin<Box<dyn Future<Output = io::Result<PathBuf>> + Send>>;

/// Produces the file of an [`EntrySource::Render`] entry; the stream opens it right
/// after the future resolves.
pub type RenderEntry = Arc<dyn Fn(ExportRender) -> RenderFuture + Send + Sync>;

/// One archive member.
#[derive(Debug, Clone)]
pub struct ZipEntry {
    /// Name inside the archive (see [`unique_names`]).
    pub name: String,
    /// Modification time stored in the entry.
    pub modified: Option<LocalDateTime>,
    /// Content.
    pub source: EntrySource,
}

/// Makes archive names safe and unique: path separators and control characters become
/// `_`, and case-insensitive repeats get ` (2)`, ` (3)`, … before the extension.
pub fn unique_names(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in names {
        let mut clean: String = raw
            .chars()
            .map(|c| {
                if c == '/' || c == '\\' || c.is_control() {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        if clean.trim_matches('.').is_empty() {
            clean = format!("file{clean}");
        }
        let mut candidate = clean.clone();
        let mut n = 1u32;
        while !seen.insert(name_key(&candidate)) {
            n += 1;
            let (stem, ext) = split_name(&clean);
            candidate = format!("{stem} ({n}){ext}");
        }
        out.push(candidate);
    }
    out
}

fn dos_datetime(t: Option<LocalDateTime>) -> (u16, u16) {
    let Some(t) = t else {
        return (0, (1 << 5) | 1);
    };
    let dt = t.0;
    if dt.year() < 1980 {
        return (0, (1 << 5) | 1);
    }
    let year = u16::try_from((dt.year() - 1980).min(127)).unwrap_or(127);
    let date = (year << 9) | (u16::from(u8::from(dt.month())) << 5) | u16::from(dt.day());
    let time =
        (u16::from(dt.hour()) << 11) | (u16::from(dt.minute()) << 5) | (u16::from(dt.second()) / 2);
    (time, date)
}

#[derive(Debug)]
struct Central {
    name: Vec<u8>,
    time: u16,
    date: u16,
    crc: u32,
    size: u64,
    offset: u64,
}

struct Current {
    file: tokio::fs::File,
    crc: crc32fast::Hasher,
    written: u64,
    expected: u64,
    zip64: bool,
    record: Central,
}

struct State {
    entries: VecDeque<ZipEntry>,
    files: Arc<dyn LibraryFiles>,
    render: Option<RenderEntry>,
    offset: u64,
    central: Vec<Central>,
    current: Option<Current>,
    finished: bool,
    zip64_at: u64,
}

const FLAGS: u16 = (1 << 3) | (1 << 11);

fn local_header(rec: &Central, zip64: bool) -> Bytes {
    let mut b = BytesMut::with_capacity(30 + rec.name.len() + 20);
    b.put_u32_le(0x0403_4b50);
    b.put_u16_le(if zip64 { 45 } else { 20 });
    b.put_u16_le(FLAGS);
    b.put_u16_le(0); // stored
    b.put_u16_le(rec.time);
    b.put_u16_le(rec.date);
    b.put_u32_le(0); // crc: in the data descriptor
    let placeholder = if zip64 { u32::MAX } else { 0 };
    b.put_u32_le(placeholder);
    b.put_u32_le(placeholder);
    b.put_u16_le(u16::try_from(rec.name.len()).unwrap_or(u16::MAX));
    b.put_u16_le(if zip64 { 20 } else { 0 });
    b.put_slice(&rec.name);
    if zip64 {
        b.put_u16_le(0x0001);
        b.put_u16_le(16);
        b.put_u64_le(0);
        b.put_u64_le(0);
    }
    b.freeze()
}

fn data_descriptor(crc: u32, size: u64, zip64: bool) -> Bytes {
    let mut b = BytesMut::with_capacity(24);
    b.put_u32_le(0x0807_4b50);
    b.put_u32_le(crc);
    if zip64 {
        b.put_u64_le(size);
        b.put_u64_le(size);
    } else {
        b.put_u32_le(u32::try_from(size).unwrap_or(u32::MAX));
        b.put_u32_le(u32::try_from(size).unwrap_or(u32::MAX));
    }
    b.freeze()
}

fn central_directory(central: &[Central], cd_offset: u64, zip64_at: u64) -> Bytes {
    let mut b = BytesMut::new();
    for rec in central {
        let big_size = rec.size >= zip64_at;
        let big_offset = rec.offset >= zip64_at;
        let mut extra = BytesMut::new();
        if big_size || big_offset {
            let mut fields = BytesMut::new();
            if big_size {
                fields.put_u64_le(rec.size);
                fields.put_u64_le(rec.size);
            }
            if big_offset {
                fields.put_u64_le(rec.offset);
            }
            extra.put_u16_le(0x0001);
            extra.put_u16_le(u16::try_from(fields.len()).unwrap_or(0));
            extra.put_slice(&fields);
        }
        let zip64 = !extra.is_empty();
        b.put_u32_le(0x0201_4b50);
        b.put_u16_le((3 << 8) | if zip64 { 45 } else { 20 }); // made by: Unix
        b.put_u16_le(if zip64 { 45 } else { 20 });
        b.put_u16_le(FLAGS);
        b.put_u16_le(0);
        b.put_u16_le(rec.time);
        b.put_u16_le(rec.date);
        b.put_u32_le(rec.crc);
        let size32 = if big_size {
            u32::MAX
        } else {
            u32::try_from(rec.size).unwrap_or(u32::MAX)
        };
        b.put_u32_le(size32);
        b.put_u32_le(size32);
        b.put_u16_le(u16::try_from(rec.name.len()).unwrap_or(u16::MAX));
        b.put_u16_le(u16::try_from(extra.len()).unwrap_or(0));
        b.put_u16_le(0); // comment
        b.put_u16_le(0); // disk
        b.put_u16_le(0); // internal attributes
        b.put_u32_le(0o100_644 << 16); // regular file, rw-r--r--
        b.put_u32_le(if big_offset {
            u32::MAX
        } else {
            u32::try_from(rec.offset).unwrap_or(u32::MAX)
        });
        b.put_slice(&rec.name);
        b.put_slice(&extra);
    }
    let cd_size = b.len() as u64;
    let entries = central.len() as u64;
    let zip64_end = entries >= U16_LIMIT || cd_size >= zip64_at || cd_offset >= zip64_at;
    if zip64_end {
        let end64_offset = cd_offset + cd_size;
        b.put_u32_le(0x0606_4b50);
        b.put_u64_le(44);
        b.put_u16_le((3 << 8) | 45);
        b.put_u16_le(45);
        b.put_u32_le(0);
        b.put_u32_le(0);
        b.put_u64_le(entries);
        b.put_u64_le(entries);
        b.put_u64_le(cd_size);
        b.put_u64_le(cd_offset);
        b.put_u32_le(0x0706_4b50);
        b.put_u32_le(0);
        b.put_u64_le(end64_offset);
        b.put_u32_le(1);
    }
    let entries16 = if zip64_end {
        u16::MAX
    } else {
        u16::try_from(entries).unwrap_or(u16::MAX)
    };
    b.put_u32_le(0x0605_4b50);
    b.put_u16_le(0);
    b.put_u16_le(0);
    b.put_u16_le(entries16);
    b.put_u16_le(entries16);
    b.put_u32_le(if zip64_end {
        u32::MAX
    } else {
        u32::try_from(cd_size).unwrap_or(u32::MAX)
    });
    b.put_u32_le(if zip64_end {
        u32::MAX
    } else {
        u32::try_from(cd_offset).unwrap_or(u32::MAX)
    });
    b.put_u16_le(0);
    b.freeze()
}

async fn open_entry(
    files: &Arc<dyn LibraryFiles>,
    render: Option<&RenderEntry>,
    source: EntrySource,
) -> io::Result<std::fs::File> {
    let source = match source {
        EntrySource::Render(req) => {
            let render =
                render.ok_or_else(|| io::Error::other("this export cannot render entries"))?;
            EntrySource::Path(render(*req).await?)
        }
        s => s,
    };
    let files = files.clone();
    tokio::task::spawn_blocking(move || match source {
        EntrySource::Library(loc) => files.open(&loc),
        EntrySource::Path(p) => std::fs::File::open(p),
        EntrySource::Render(_) => Err(io::Error::other("unresolved render")),
    })
    .await
    .map_err(io::Error::other)?
}

impl State {
    async fn step(mut self) -> io::Result<Option<(Bytes, State)>> {
        if let Some(mut cur) = self.current.take() {
            let mut buf = vec![0u8; CHUNK];
            let n = cur.file.read(&mut buf).await?;
            if n > 0 {
                buf.truncate(n);
                cur.crc.update(&buf);
                cur.written += n as u64;
                self.offset += n as u64;
                if cur.written > cur.expected {
                    return Err(io::Error::other("file grew while it was exported"));
                }
                self.current = Some(cur);
                return Ok(Some((Bytes::from(buf), self)));
            }
            if cur.written != cur.expected {
                return Err(io::Error::other("file shrank while it was exported"));
            }
            let mut rec = cur.record;
            rec.crc = cur.crc.finalize();
            rec.size = cur.written;
            let dd = data_descriptor(rec.crc, rec.size, cur.zip64);
            self.offset += dd.len() as u64;
            self.central.push(rec);
            return Ok(Some((dd, self)));
        }
        if let Some(entry) = self.entries.pop_front() {
            let file = open_entry(&self.files, self.render.as_ref(), entry.source).await?;
            let expected = file.metadata()?.len();
            let (time, date) = dos_datetime(entry.modified);
            let zip64 = expected >= self.zip64_at;
            let record = Central {
                name: entry.name.into_bytes(),
                time,
                date,
                crc: 0,
                size: 0,
                offset: self.offset,
            };
            let header = local_header(&record, zip64);
            self.offset += header.len() as u64;
            self.current = Some(Current {
                file: tokio::fs::File::from_std(file),
                crc: crc32fast::Hasher::new(),
                written: 0,
                expected,
                zip64,
                record,
            });
            return Ok(Some((header, self)));
        }
        if !self.finished {
            self.finished = true;
            let cd = central_directory(&self.central, self.offset, self.zip64_at);
            self.offset += cd.len() as u64;
            return Ok(Some((cd, self)));
        }
        Ok(None)
    }
}

fn stream_with_threshold(
    entries: Vec<ZipEntry>,
    files: Arc<dyn LibraryFiles>,
    render: Option<RenderEntry>,
    zip64_at: u64,
) -> impl Stream<Item = io::Result<Bytes>> + Send + 'static {
    let state = State {
        entries: entries.into(),
        files,
        render,
        offset: 0,
        central: Vec::new(),
        current: None,
        finished: false,
        zip64_at,
    };
    futures_util::stream::try_unfold(state, State::step)
}

/// The archive of `entries` as a byte stream; `render` produces the
/// [`EntrySource::Render`] entries (without it they fail). An error opening or
/// rendering an entry, or reading it, ends the stream with that error after the
/// entries before it (the client sees a truncated download).
pub fn zip_stream(
    entries: Vec<ZipEntry>,
    files: Arc<dyn LibraryFiles>,
    render: Option<RenderEntry>,
) -> impl Stream<Item = io::Result<Bytes>> + Send + 'static {
    stream_with_threshold(entries, files, render, U32_LIMIT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::LocalFiles;
    use futures_util::TryStreamExt;
    use std::io::{Cursor, Read};

    #[test]
    fn names_are_sanitised_and_unique() {
        let names = unique_names(
            [
                "IMG.JPG",
                "img.jpg",
                "a/b.png",
                "IMG.JPG",
                "..",
                "Дача.jpg",
                "дача.JPG",
            ]
            .map(String::from),
        );
        assert_eq!(
            names,
            [
                "IMG.JPG",
                "img (2).jpg",
                "a_b.png",
                "IMG (3).JPG",
                "file..",
                "Дача.jpg",
                "дача (2).JPG"
            ]
        );
    }

    async fn build(threshold: u64) -> (tempfile::TempDir, Vec<u8>, Vec<(String, Vec<u8>)>) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("lib");
        std::fs::create_dir_all(&root).unwrap();
        let contents: Vec<(String, Vec<u8>)> = vec![
            ("a.jpg".into(), b"first file".to_vec()),
            (
                "Лето.mp4".into(),
                (0..200_000u32).map(|i| (i % 251) as u8).collect(),
            ),
            ("empty.txt".into(), Vec::new()),
        ];
        let mut entries = Vec::new();
        for (name, data) in &contents {
            std::fs::write(root.join(name), data).unwrap();
            entries.push(ZipEntry {
                name: name.clone(),
                modified: Some("2024-05-17T12:30:04".parse().unwrap()),
                source: EntrySource::Library(FileLocation {
                    root: root.clone(),
                    rel_path: name.clone(),
                }),
            });
        }
        let files: Arc<dyn LibraryFiles> = Arc::new(LocalFiles::new(dir.path().join("trash")));
        let chunks: Vec<Bytes> = stream_with_threshold(entries, files, None, threshold)
            .try_collect()
            .await
            .unwrap();
        (dir, chunks.concat(), contents)
    }

    fn check(bytes: Vec<u8>, contents: &[(String, Vec<u8>)]) {
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        assert_eq!(archive.len(), contents.len());
        for (name, data) in contents {
            let mut f = archive.by_name(name).unwrap();
            let mut got = Vec::new();
            f.read_to_end(&mut got).unwrap();
            assert_eq!(&got, data, "{name}");
        }
    }

    #[tokio::test]
    async fn archive_reads_back() {
        let (_dir, bytes, contents) = build(U32_LIMIT).await;
        check(bytes, &contents);
    }

    #[tokio::test]
    async fn zip64_records_read_back() {
        // Every size and offset above 8 bytes uses the ZIP64 fields.
        let (_dir, bytes, contents) = build(8).await;
        check(bytes, &contents);
    }

    #[tokio::test]
    async fn missing_file_fails_the_stream() {
        let dir = tempfile::tempdir().unwrap();
        let files: Arc<dyn LibraryFiles> = Arc::new(LocalFiles::new(dir.path().join("t")));
        let entries = vec![ZipEntry {
            name: "x".into(),
            modified: None,
            source: EntrySource::Library(FileLocation {
                root: dir.path().to_path_buf(),
                rel_path: "missing.jpg".into(),
            }),
        }];
        let r: io::Result<Vec<Bytes>> = zip_stream(entries, files, None).try_collect().await;
        assert!(r.is_err());
    }

    #[tokio::test]
    async fn renders_are_produced_in_order_and_a_failure_ends_the_stream() {
        use crate::derivatives::DerivativeKind;
        use crate::media::StoredFile;
        use futures_util::StreamExt;
        use gallery_types::MediaId;
        use std::sync::Mutex;

        let dir = tempfile::tempdir().unwrap();
        let files: Arc<dyn LibraryFiles> = Arc::new(LocalFiles::new(dir.path().join("t")));
        let out = dir.path().to_path_buf();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let log = calls.clone();
        // Item 3 fails to render; the others render to `<id>.jpg`.
        let render: RenderEntry = Arc::new(move |req: ExportRender| {
            let (out, log, id) = (out.clone(), log.clone(), req.media_id);
            Box::pin(async move {
                log.lock().unwrap().push(id.0);
                if id.0 == 3 {
                    return Err(io::Error::other("corrupt"));
                }
                let p = out.join(format!("{}.jpg", id.0));
                std::fs::write(&p, format!("render {}", id.0)).unwrap();
                Ok(p)
            }) as RenderFuture
        });
        let entry = |id: i64| ZipEntry {
            name: format!("{id}.jpg"),
            modified: None,
            source: EntrySource::Render(Box::new(ExportRender {
                media_id: MediaId(id),
                kind: DerivativeKind::FULL,
                master: StoredFile {
                    location: FileLocation {
                        root: PathBuf::from("/lib"),
                        rel_path: format!("{id}.jpg"),
                    },
                    file_name: format!("{id}.jpg"),
                    format: gallery_types::MediaFormat::Jpeg,
                    size: 1,
                    sha256: None,
                    offline: false,
                },
                source: FileLocation {
                    root: PathBuf::from("/lib"),
                    rel_path: format!("{id}.jpg"),
                },
                edits: None,
                edits_rev: 0,
                taken: None,
                location: None,
            })),
        };
        let entries = vec![entry(1), entry(2)];
        let chunks: Vec<Bytes> = zip_stream(entries, files.clone(), Some(render.clone()))
            .try_collect()
            .await
            .unwrap();
        check(
            chunks.concat(),
            &[
                ("1.jpg".into(), b"render 1".to_vec()),
                ("2.jpg".into(), b"render 2".to_vec()),
            ],
        );
        // Lazily: nothing is rendered before the stream is polled, and the second
        // entry only after the first one's header went out.
        calls.lock().unwrap().clear();
        let mut s = Box::pin(zip_stream(
            vec![entry(1), entry(3), entry(4)],
            files.clone(),
            Some(render),
        ));
        assert!(calls.lock().unwrap().is_empty());
        let first = s.next().await.unwrap().unwrap();
        assert!(first.starts_with(b"PK\x03\x04"));
        assert_eq!(*calls.lock().unwrap(), [1]);
        let mut rest = Vec::new();
        let err = loop {
            match s.next().await {
                Some(Ok(b)) => rest.push(b),
                Some(Err(e)) => break e,
                None => panic!("the stream ended without the render error"),
            }
        };
        assert_eq!(err.to_string(), "corrupt");
        assert!(s.next().await.is_none());
        // Entry 1 was written completely (data and descriptor); entry 4 was never
        // rendered.
        let mut sent = first.to_vec();
        for b in &rest {
            sent.extend_from_slice(b);
        }
        let has = |needle: &[u8]| sent.windows(needle.len()).any(|w| w == needle);
        assert!(has(b"render 1"));
        assert!(has(b"PK\x07\x08"));
        assert!(!has(b"PK\x01\x02"), "no central directory");
        assert_eq!(*calls.lock().unwrap(), [1, 3]);
        // Without a renderer a render entry fails the stream.
        let r: io::Result<Vec<Bytes>> = zip_stream(vec![entry(1)], files, None).try_collect().await;
        assert!(r.is_err());
    }
}
