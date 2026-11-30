//! A small XMP reader for the handful of fields the gallery uses.
//!
//! Handles both RDF forms: properties as child elements and simple properties as
//! attributes of `rdf:Description`. Namespaces are resolved, so unusual prefixes work.

use gallery_types::media::Rating;
use quick_xml::NsReader;
use quick_xml::events::Event;
use quick_xml::name::ResolveResult;

use super::CaptureTime;
use super::exif::{capture_time, parse_exif_datetime, parse_offset};

const NS_DC: &str = "http://purl.org/dc/elements/1.1/";
const NS_XMP: &str = "http://ns.adobe.com/xap/1.0/";
const NS_PHOTOSHOP: &str = "http://ns.adobe.com/photoshop/1.0/";
const NS_EXIF: &str = "http://ns.adobe.com/exif/1.0/";
const NS_RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const NS_XML: &str = "http://www.w3.org/XML/1998/namespace";
const NS_LR: &str = "http://ns.adobe.com/lightroom/1.0/";
const NS_DIGIKAM: &str = "http://www.digikam.org/ns/1.0/";

/// Segment separator of [`Xmp::hierarchical_keywords`] (Lightroom's convention).
pub const HIERARCHY_SEPARATOR: char = '|';

/// Caps for hostile packets.
const MAX_KEYWORDS: usize = 1000;
const MAX_TEXT: usize = 64 * 1024;
const MAX_EVENTS: usize = 200_000;

/// Fields read from an XMP packet.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Xmp {
    /// `dc:title` (x-default or first alternative).
    pub title: Option<String>,
    /// `dc:description`.
    pub description: Option<String>,
    /// `dc:subject` bag.
    pub keywords: Vec<String>,
    /// Hierarchical keywords, segments separated by [`HIERARCHY_SEPARATOR`]:
    /// `lr:hierarchicalSubject` (`A|B|C`, Lightroom, Shotwell, darktable) and
    /// `digiKam:TagsList` (`A/B/C`, converted).
    pub hierarchical_keywords: Vec<String>,
    /// `xmp:Rating` (−1…5; fractional values are rounded).
    pub rating: Option<Rating>,
    /// `exif:DateTimeOriginal`, `photoshop:DateCreated` or `xmp:CreateDate`.
    pub created: Option<CaptureTime>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Prop {
    Title,
    Description,
    Subject,
    /// A hierarchical keyword with this segment separator.
    Hierarchical(char),
    Rating,
    Created(u8),
}

fn prop_of(ns: &str, local: &str) -> Option<Prop> {
    Some(match (ns, local) {
        (NS_DC, "title") => Prop::Title,
        (NS_DC, "description") => Prop::Description,
        (NS_DC, "subject") => Prop::Subject,
        (NS_LR, "hierarchicalSubject") => Prop::Hierarchical('|'),
        (NS_DIGIKAM, "TagsList") => Prop::Hierarchical('/'),
        (NS_XMP, "Rating") => Prop::Rating,
        // Lower number = higher priority.
        (NS_EXIF, "DateTimeOriginal") => Prop::Created(0),
        (NS_PHOTOSHOP, "DateCreated") => Prop::Created(1),
        (NS_XMP, "CreateDate") => Prop::Created(2),
        _ => return None,
    })
}

/// Language alternatives of one property: only the first and the `x-default` one
/// are kept (bounded memory whatever the packet holds).
#[derive(Default)]
struct Alt {
    first: Option<String>,
    default: Option<String>,
}

impl Alt {
    fn push(&mut self, default_lang: bool, text: String) {
        if default_lang && self.default.is_none() {
            self.default = Some(text);
        } else if self.first.is_none() {
            self.first = Some(text);
        }
    }

    fn pick(self) -> Option<String> {
        self.default.or(self.first)
    }
}

#[derive(Default)]
struct State {
    title: Alt,
    description: Alt,
    /// The highest-priority creation date that parsed (an unparseable value never
    /// shadows a valid lower-priority one).
    created: Option<(u8, CaptureTime)>,
    out: Xmp,
}

impl State {
    fn set(&mut self, prop: Prop, default_lang: bool, text: String) {
        let text = text.trim().to_string();
        if text.is_empty() || text.len() > MAX_TEXT {
            return;
        }
        match prop {
            Prop::Title => self.title.push(default_lang, text),
            Prop::Description => self.description.push(default_lang, text),
            Prop::Subject => {
                if self.out.keywords.len() < MAX_KEYWORDS && !self.out.keywords.contains(&text) {
                    self.out.keywords.push(text);
                }
            }
            Prop::Hierarchical(sep) => {
                let segments: Vec<&str> = text
                    .split(sep)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                // A segment holding the canonical separator cannot be represented.
                if segments.is_empty() || segments.iter().any(|s| s.contains(HIERARCHY_SEPARATOR)) {
                    return;
                }
                let joined = segments.join("|");
                if self.out.hierarchical_keywords.len() < MAX_KEYWORDS
                    && !self.out.hierarchical_keywords.contains(&joined)
                {
                    self.out.hierarchical_keywords.push(joined);
                }
            }
            Prop::Rating => {
                self.out.rating = text
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .and_then(|v| Rating::new(v.round().clamp(-1.0, 5.0) as i8).ok());
            }
            Prop::Created(prio) => {
                if self.created.as_ref().is_none_or(|(p, _)| prio < *p)
                    && let Some(t) = parse_xmp_date(&text)
                {
                    self.created = Some((prio, t));
                }
            }
        }
    }
}

/// Parses an ISO-8601 XMP date (`2021-07-04T13:45:10+03:00`, possibly without
/// seconds or zone).
fn parse_xmp_date(s: &str) -> Option<CaptureTime> {
    let s = s.trim();
    let local = parse_exif_datetime(s)?;
    // The zone designator follows the time part.
    let time_part = s.split_once('T').map(|(_, t)| t)?;
    let off = time_part
        .find(['+', '-', 'Z'])
        .and_then(|i| parse_offset(&time_part[i..]));
    Some(capture_time(local, off))
}

/// Parses an XMP packet. Malformed XML yields what was read before the error.
pub fn parse_xmp(text: &str) -> Xmp {
    let mut reader = NsReader::from_str(text);
    let mut st = State::default();
    // Current property (element form) and whether the current rdf:li is x-default.
    let mut current: Option<(Prop, usize)> = None;
    let mut li_default = false;
    let mut in_li = false;
    let mut buf = String::new();
    // The current value exceeded MAX_TEXT: it is dropped, and nothing more is copied.
    let mut too_long = false;
    let mut depth = 0usize;
    for _ in 0..MAX_EVENTS {
        let ev = match reader.read_resolved_event() {
            Ok(ev) => ev,
            Err(_) => break,
        };
        match ev {
            (ResolveResult::Bound(ns), Event::Start(e)) => {
                depth += 1;
                let ns = ns.into_inner().to_string();
                let local_name = e.local_name();
                let local = local_name.into_inner();
                if ns == NS_RDF && local == "Description" {
                    read_attribute_props(&reader, &e, &mut st);
                } else if ns == NS_RDF && local == "li" {
                    in_li = true;
                    buf.clear();
                    too_long = false;
                    li_default = e.attributes().flatten().any(|a| {
                        let (rns, l) = reader.resolver().resolve_attribute(a.key);
                        matches!(rns, ResolveResult::Bound(n) if n.into_inner() == NS_XML)
                            && l.into_inner() == "lang"
                            && a.value.eq_ignore_ascii_case("x-default")
                    });
                } else if let Some(p) = prop_of(&ns, local) {
                    current = Some((p, depth));
                    buf.clear();
                    too_long = false;
                }
            }
            (ResolveResult::Bound(ns), Event::Empty(e)) => {
                let ns = ns.into_inner();
                let local = e.local_name();
                if ns == NS_RDF && local.into_inner() == "Description" {
                    read_attribute_props(&reader, &e, &mut st);
                }
            }
            (_, Event::Start(_)) => depth += 1,
            (_, Event::Text(t)) => {
                if current.is_some() && !too_long {
                    // Checked on the raw length before anything is copied.
                    if buf.len().saturating_add(t.len()) > MAX_TEXT {
                        too_long = true;
                        buf.clear();
                    } else {
                        buf.push_str(&t.xml10_content());
                    }
                }
            }
            (_, Event::CData(t)) => {
                if current.is_some() && !too_long {
                    // Checked on the raw length before anything is copied.
                    if buf.len().saturating_add(t.len()) > MAX_TEXT {
                        too_long = true;
                        buf.clear();
                    } else {
                        buf.push_str(&t.xml10_content());
                    }
                }
            }
            (_, Event::GeneralRef(r)) => {
                if current.is_some() && !too_long && buf.len() < MAX_TEXT {
                    if let Ok(Some(c)) = r.resolve_char_ref() {
                        buf.push(c);
                    } else {
                        let name = r.xml10_content();
                        let c = match name.as_ref() {
                            "amp" => "&",
                            "lt" => "<",
                            "gt" => ">",
                            "quot" => "\"",
                            "apos" => "'",
                            _ => "",
                        };
                        buf.push_str(c);
                    }
                }
            }
            (ResolveResult::Bound(ns), Event::End(e)) => {
                let is_li = ns.into_inner() == NS_RDF && e.local_name().into_inner() == "li";
                if let Some((p, d)) = current {
                    if is_li && in_li {
                        if !too_long {
                            st.set(p, li_default, std::mem::take(&mut buf));
                        }
                        buf.clear();
                        too_long = false;
                        in_li = false;
                    } else if d == depth {
                        // Simple element form: <xmp:Rating>3</xmp:Rating>.
                        if !too_long && !buf.trim().is_empty() {
                            st.set(p, true, std::mem::take(&mut buf));
                        }
                        buf.clear();
                        too_long = false;
                        current = None;
                    }
                }
                depth = depth.saturating_sub(1);
            }
            (_, Event::End(_)) => depth = depth.saturating_sub(1),
            (_, Event::Eof) => break,
            _ => {}
        }
    }
    let mut out = std::mem::take(&mut st.out);
    out.title = st.title.pick();
    out.description = st.description.pick();
    out.created = st.created.map(|(_, t)| t);
    out
}

fn read_attribute_props(
    reader: &NsReader<&[u8]>,
    e: &quick_xml::events::BytesStart<'_>,
    st: &mut State,
) {
    for a in e.attributes().flatten() {
        let (rns, local) = reader.resolver().resolve_attribute(a.key);
        let ResolveResult::Bound(ns) = rns else {
            continue;
        };
        let (ns, local) = (ns.into_inner(), local.into_inner());
        if let Some(p) = prop_of(ns, local)
            && a.value.len() <= MAX_TEXT
            && let Ok(v) = a.normalized_value(quick_xml::XmlVersion::Implicit1_0)
        {
            st.set(p, true, v.into_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn element_and_attribute_forms() {
        let x = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
<rdf:Description rdf:about="" xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmlns:d="http://purl.org/dc/elements/1.1/"
  xmlns:photoshop="http://ns.adobe.com/photoshop/1.0/" photoshop:DateCreated="2020-01-02T03:04:05+01:00">
<xmp:Rating>3</xmp:Rating>
<d:title><rdf:Alt><rdf:li xml:lang="de">Titel</rdf:li><rdf:li xml:lang="X-Default">Title &amp; more</rdf:li></rdf:Alt></d:title>
<d:subject><rdf:Bag><rdf:li>a</rdf:li><rdf:li>b</rdf:li><rdf:li>a</rdf:li></rdf:Bag></d:subject>
</rdf:Description></rdf:RDF></x:xmpmeta>"#;
        let p = parse_xmp(x);
        assert_eq!(p.title.as_deref(), Some("Title & more"));
        assert_eq!(p.keywords, vec!["a", "b"]);
        assert_eq!(p.rating, Rating::new(3).ok());
        let c = p.created.unwrap();
        assert_eq!(c.offset_min, Some(60));
        assert!(c.utc.is_some());
    }

    #[test]
    fn malformed_preferred_date_falls_back_to_valid_one() {
        let x = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
<rdf:Description rdf:about="" xmlns:exif="http://ns.adobe.com/exif/1.0/" xmlns:xmp="http://ns.adobe.com/xap/1.0/"
  exif:DateTimeOriginal="garbage" xmp:CreateDate="2020-01-02T03:04:05+01:00"/>
</rdf:RDF></x:xmpmeta>"#;
        let c = parse_xmp(x).created.unwrap();
        assert_eq!(c.offset_min, Some(60));
        let l = c.local.unwrap().0;
        assert_eq!(
            (l.year(), l.hour(), l.minute(), l.second()),
            (2020, 3, 4, 5)
        );
    }

    #[test]
    fn date_without_seconds_keeps_zone_out_of_the_time() {
        let x = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
<rdf:Description rdf:about="" xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmp:CreateDate="2021-07-04T13:45+03:00"/>
</rdf:RDF></x:xmpmeta>"#;
        let c = parse_xmp(x).created.unwrap();
        assert_eq!(c.offset_min, Some(180));
        let l = c.local.unwrap().0;
        assert_eq!((l.hour(), l.minute(), l.second()), (13, 45, 0));
    }

    #[test]
    fn hierarchical_keywords() {
        let x = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
<rdf:Description xmlns:lr="http://ns.adobe.com/lightroom/1.0/" xmlns:digiKam="http://www.digikam.org/ns/1.0/">
<lr:hierarchicalSubject><rdf:Bag><rdf:li>Places|Россия| Питер </rdf:li><rdf:li>||</rdf:li><rdf:li>People|Anna</rdf:li></rdf:Bag></lr:hierarchicalSubject>
<digiKam:TagsList><rdf:Seq><rdf:li>People/Anna</rdf:li><rdf:li>Pets/Cat|Dog</rdf:li><rdf:li>Events/2024</rdf:li></rdf:Seq></digiKam:TagsList>
</rdf:Description></rdf:RDF></x:xmpmeta>"#;
        let p = parse_xmp(x);
        assert_eq!(
            p.hierarchical_keywords,
            vec!["Places|Россия|Питер", "People|Anna", "Events|2024"]
        );
        assert!(p.keywords.is_empty());
    }

    #[test]
    fn oversized_values_are_dropped() {
        let big = "k".repeat(MAX_TEXT + 10);
        let x = format!(
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
<rdf:Description xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmp:Rating="{big}">
<dc:subject><rdf:Bag><rdf:li>{big}</rdf:li><rdf:li>ok</rdf:li></rdf:Bag></dc:subject>
</rdf:Description></rdf:RDF></x:xmpmeta>"#
        );
        let p = parse_xmp(&x);
        assert_eq!(p.keywords, vec!["ok"]);
        assert_eq!(p.rating, None);
    }

    #[test]
    fn garbage_is_tolerated() {
        for s in ["", "<", "<x:xmpmeta>", "<a><b></a>", "\u{0}\u{1}<<<>>>&&&;"] {
            let _ = parse_xmp(s);
        }
    }
}
