//! A faithful subset of GLib's `GKeyFile` parser (`g_key_file_load_from_data` with
//! `G_KEY_FILE_NONE`, plus `g_key_file_get_string`), which is how Shotwell stores
//! `PhotoTable.transformations`.
//!
//! Every group and entry is preserved verbatim and in file order; the typed decoding in
//! [`crate::transform`] looks values up from here.

use std::fmt;

/// One `[group]` with its entries in file order. A group that appears twice in the file is
/// merged into its first occurrence, as GLib does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyFileGroup {
    /// Group name between the brackets.
    pub name: String,
    /// Entries in file order; a key that occurs twice keeps both entries, the later one
    /// wins on lookup (GLib's lookup map is replaced, its list keeps both).
    pub entries: Vec<KeyFileEntry>,
}

/// One `key=value` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyFileEntry {
    /// Key with trailing whitespace removed (may carry a `[locale]` suffix).
    pub key: String,
    /// Raw value: leading whitespace removed, trailing whitespace and escapes kept.
    pub raw_value: String,
}

/// A parsed key file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyFile {
    /// Groups in order of first appearance.
    pub groups: Vec<KeyFileGroup>,
}

/// Why a key file or a value could not be read; mirrors `GKeyFileError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyFileError {
    /// `G_KEY_FILE_ERROR_PARSE`: a line that is not a group, key/value pair or comment, an
    /// invalid group name or an invalid key name.
    Parse {
        /// 1-based line number.
        line: usize,
        /// Explanation.
        reason: String,
    },
    /// `G_KEY_FILE_ERROR_GROUP_NOT_FOUND`: a key/value pair before the first group.
    NoGroup {
        /// 1-based line number.
        line: usize,
    },
    /// `G_KEY_FILE_ERROR_UNKNOWN_ENCODING`: `Encoding=` in the first group is not UTF-8.
    UnknownEncoding(String),
    /// `G_KEY_FILE_ERROR_INVALID_VALUE`: an invalid escape sequence in a value.
    InvalidEscape(String),
}

impl fmt::Display for KeyFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse { line, reason } => write!(f, "line {line}: {reason}"),
            Self::NoGroup { line } => {
                write!(f, "line {line}: key file does not start with a group")
            }
            Self::UnknownEncoding(enc) => write!(f, "key file has unsupported encoding {enc:?}"),
            Self::InvalidEscape(seq) => write!(f, "value contains invalid escape sequence {seq:?}"),
        }
    }
}

impl std::error::Error for KeyFileError {}

use crate::cnum::is_glib_space_char as is_space;

impl KeyFile {
    /// Parses `data` the way `g_key_file_load_from_data(..., G_KEY_FILE_NONE)` does.
    pub fn parse(data: &str) -> Result<Self, KeyFileError> {
        let mut kf = KeyFile::default();
        let mut current: Option<usize> = None;
        let mut first_group: Option<usize> = None;
        let lines: Vec<&str> = data.split('\n').collect();
        let last = lines.len().saturating_sub(1);
        for (idx, raw_line) in lines.into_iter().enumerate() {
            let line_no = idx + 1;
            // GLib drops a '\r' only when it immediately precedes '\n'.
            let line = if idx < last {
                raw_line.strip_suffix('\r').unwrap_or(raw_line)
            } else {
                raw_line
            };
            let line = line.trim_start_matches(is_space);
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(name) = group_line(line) {
                if !is_group_name(name) {
                    return Err(KeyFileError::Parse {
                        line: line_no,
                        reason: format!("invalid group name {name:?}"),
                    });
                }
                let pos = match kf.groups.iter().position(|g| g.name == name) {
                    Some(pos) => pos,
                    None => {
                        kf.groups.push(KeyFileGroup {
                            name: name.to_owned(),
                            entries: Vec::new(),
                        });
                        kf.groups.len() - 1
                    }
                };
                current = Some(pos);
                first_group.get_or_insert(pos);
                continue;
            }
            let Some(eq) = line.find('=').filter(|&eq| eq > 0) else {
                return Err(KeyFileError::Parse {
                    line: line_no,
                    reason: format!("line {line:?} is not a key-value pair, group, or comment"),
                });
            };
            let Some(group_idx) = current else {
                return Err(KeyFileError::NoGroup { line: line_no });
            };
            let key = line
                .get(..eq)
                .unwrap_or_default()
                .trim_end_matches(is_space);
            if !is_key_name(key) {
                return Err(KeyFileError::Parse {
                    line: line_no,
                    reason: format!("invalid key name {key:?}"),
                });
            }
            let value = line
                .get(eq + 1..)
                .unwrap_or_default()
                .trim_start_matches(is_space);
            if first_group == Some(group_idx)
                && key == "Encoding"
                && !value.eq_ignore_ascii_case("UTF-8")
            {
                return Err(KeyFileError::UnknownEncoding(value.to_owned()));
            }
            if let Some(group) = kf.groups.get_mut(group_idx) {
                group.entries.push(KeyFileEntry {
                    key: key.to_owned(),
                    raw_value: value.to_owned(),
                });
            }
        }
        Ok(kf)
    }

    /// The group named `name`, if present.
    pub fn group(&self, name: &str) -> Option<&KeyFileGroup> {
        self.groups.iter().find(|g| g.name == name)
    }
}

impl KeyFileGroup {
    /// Raw value of `key` (the last occurrence wins), escapes not processed.
    pub fn raw(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find(|e| e.key == key)
            .map(|e| e.raw_value.as_str())
    }

    /// `g_key_file_get_string`: the value with escapes (`\s \n \t \r \\`) processed.
    pub fn get_string(&self, key: &str) -> Option<Result<String, KeyFileError>> {
        self.raw(key).map(unescape)
    }

    /// Distinct keys in order of first appearance (what Shotwell iterates over).
    pub fn keys(&self) -> Vec<&str> {
        let mut keys: Vec<&str> = Vec::new();
        for e in &self.entries {
            if !keys.contains(&e.key.as_str()) {
                keys.push(&e.key);
            }
        }
        keys
    }
}

/// `g_key_file_line_is_group` + the name extraction of `g_key_file_parse_group`.
fn group_line(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('[')?;
    let close = rest.find(']')?;
    let after = rest.get(close + 1..)?;
    if !after.chars().all(|c| c == ' ' || c == '\t') {
        return None;
    }
    rest.get(..close)
}

/// `g_key_file_is_group_name`.
fn is_group_name(name: &str) -> bool {
    !name.is_empty()
        && !name
            .chars()
            .any(|c| c == '[' || c == ']' || c.is_ascii_control())
}

/// `g_key_file_is_key_name`.
fn is_key_name(key: &str) -> bool {
    let base_end = key.find(['=', '[', ']']).unwrap_or(key.len());
    let base = key.get(..base_end).unwrap_or_default();
    if base.is_empty() || base.starts_with(' ') || base.ends_with(' ') {
        return false;
    }
    let rest = key.get(base_end..).unwrap_or_default();
    if rest.is_empty() {
        return true;
    }
    let Some(locale) = rest.strip_prefix('[') else {
        return false;
    };
    let Some(close) = locale.find(|c: char| !(c.is_alphanumeric() || "-_.@".contains(c))) else {
        return false;
    };
    locale.get(close..) == Some("]")
}

/// `g_key_file_parse_value_as_string`.
fn unescape(raw: &str) -> Result<String, KeyFileError> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            None => return Err(KeyFileError::InvalidEscape("\\".to_owned())),
            Some(other) => return Err(KeyFileError::InvalidEscape(format!("\\{other}"))),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_shotwell_transformations() {
        let text = "[crop]\nleft=10\ntop=20\nright=1000\nbottom=800\n\n[adjustments]\n\
                    expansion={ 0, 225 }\nshadows=4,77419\n";
        let kf = KeyFile::parse(text);
        assert!(kf.is_ok(), "{kf:?}");
        let kf = kf.unwrap_or_default();
        assert_eq!(kf.groups.len(), 2);
        let crop = kf.group("crop");
        assert_eq!(crop.and_then(|g| g.raw("left")), Some("10"));
        let adj = kf.group("adjustments");
        assert_eq!(adj.and_then(|g| g.raw("expansion")), Some("{ 0, 225 }"));
        assert_eq!(adj.and_then(|g| g.raw("shadows")), Some("4,77419"));
    }

    #[test]
    fn whitespace_comments_crlf_and_duplicates() {
        let text = "# comment\r\n  [g]  \r\n  key  =   value with trailing  \r\nkey=second\n\
                    [h]\nx=1\n[g]\nother=2";
        let kf = KeyFile::parse(text).unwrap_or_default();
        assert_eq!(kf.groups.len(), 2);
        let g = kf.group("g");
        assert_eq!(g.map(|g| g.entries.len()), Some(3));
        assert_eq!(g.and_then(|g| g.raw("key")), Some("second"));
        assert_eq!(
            g.map(|g| g.entries.first().map(|e| e.raw_value.clone())),
            Some(Some("value with trailing  ".to_owned()))
        );
        assert_eq!(g.map(KeyFileGroup::keys), Some(vec!["key", "other"]));
    }

    #[test]
    fn rejects_what_glib_rejects() {
        assert!(matches!(
            KeyFile::parse("x=1"),
            Err(KeyFileError::NoGroup { line: 1 })
        ));
        assert!(matches!(
            KeyFile::parse("[g]\njunk"),
            Err(KeyFileError::Parse { line: 2, .. })
        ));
        assert!(matches!(
            KeyFile::parse("[g]\n=1"),
            Err(KeyFileError::Parse { .. })
        ));
        assert!(matches!(
            KeyFile::parse("[]"),
            Err(KeyFileError::Parse { .. })
        ));
        assert!(matches!(
            KeyFile::parse("[g] x"),
            Err(KeyFileError::Parse { .. })
        ));
        assert!(matches!(
            KeyFile::parse("[g]\na[b=1"),
            Err(KeyFileError::Parse { .. })
        ));
        assert!(matches!(
            KeyFile::parse("[g]\nEncoding=latin1"),
            Err(KeyFileError::UnknownEncoding(_))
        ));
        assert!(KeyFile::parse("[g]\nname[de_DE.UTF-8@euro]=x").is_ok());
        assert!(KeyFile::parse("").is_ok());
        // g_ascii_isspace does not include \v; a trailing \r without \n is kept.
        assert!(matches!(
            KeyFile::parse("[g]\n\u{0b}\n"),
            Err(KeyFileError::Parse { .. })
        ));
        assert!(matches!(
            KeyFile::parse("[g]\r"),
            Err(KeyFileError::Parse { .. })
        ));
        let kf = KeyFile::parse("[g]\n\u{0b}k=v\nx=y\r").unwrap_or_default();
        let g = kf.group("g");
        assert_eq!(g.and_then(|g| g.raw("\u{0b}k")), Some("v"));
        assert_eq!(g.and_then(|g| g.raw("x")), Some("y\r"));
    }

    #[test]
    fn escapes() {
        let kf = KeyFile::parse("[g]\na=\\sx\\ty\\\\\nb=bad\\q\nc=end\\").unwrap_or_default();
        let g = kf.group("g");
        assert_eq!(
            g.and_then(|g| g.get_string("a")),
            Some(Ok(" x\ty\\".to_owned()))
        );
        assert!(matches!(g.and_then(|g| g.get_string("b")), Some(Err(_))));
        assert!(matches!(g.and_then(|g| g.get_string("c")), Some(Err(_))));
        assert_eq!(g.and_then(|g| g.get_string("zzz")), None);
    }
}
