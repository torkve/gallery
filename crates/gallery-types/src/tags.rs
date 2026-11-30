//! Tag names and their comparison key.
//!
//! Tags form a tree (`tags.parent_id`). Uniqueness is `(parent_id, name_key)` where
//! `name_key` is computed here — NFC-normalised and Unicode-lowercased — because
//! SQLite's `NOCASE` only folds ASCII and the library has Cyrillic tags.

use unicode_normalization::UnicodeNormalization;

use crate::InvalidValue;

/// Separator of tag paths (`Albums/Summer`), as in Shotwell's `/A/B` names.
pub const PATH_SEPARATOR: char = '/';

/// Longest accepted tag name, in characters.
pub const MAX_NAME_CHARS: usize = 200;

/// Normalises a user-supplied tag name: NFC, surrounding whitespace trimmed. Rejects
/// empty names, names containing `/` or control characters, and overlong names.
pub fn normalize_name(raw: &str) -> Result<String, InvalidValue> {
    let name: String = raw.trim().nfc().collect();
    if name.is_empty() {
        return Err(InvalidValue::new("TagName", "empty"));
    }
    if name.contains(PATH_SEPARATOR) {
        return Err(InvalidValue::new("TagName", "contains '/'"));
    }
    if name.chars().any(char::is_control) {
        return Err(InvalidValue::new("TagName", "contains control characters"));
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(InvalidValue::new("TagName", "too long"));
    }
    Ok(name)
}

/// The uniqueness key of a name: NFC, then Unicode lowercase, then NFC again
/// (lowercasing may produce non-normalised sequences). Also used for person names,
/// saved-search names and usernames.
pub fn name_key(name: &str) -> String {
    let nfc: String = name.nfc().collect();
    nfc.to_lowercase().nfc().collect()
}

/// Splits a path such as `"Albums/Summer 2024"` into normalised segment names.
pub fn split_path(path: &str) -> Result<Vec<String>, InvalidValue> {
    path.trim_matches(PATH_SEPARATOR)
        .split(PATH_SEPARATOR)
        .map(normalize_name)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cyrillic_case_folds() {
        assert_eq!(name_key("Отпуск"), name_key("ОТПУСК"));
        assert_eq!(name_key("Ёлка"), "ёлка");
        assert_ne!(name_key("Ель"), name_key("Ёль"));
    }

    #[test]
    fn nfc_and_nfd_collide() {
        let nfd = "e\u{301}te\u{301}";
        let nfc = "\u{e9}t\u{e9}";
        assert_eq!(name_key(nfd), name_key(nfc));
        assert_eq!(normalize_name(nfd).unwrap(), nfc);
    }

    #[test]
    fn name_rules() {
        assert!(normalize_name("  ").is_err());
        assert!(normalize_name("a/b").is_err());
        assert!(normalize_name("a\nb").is_err());
        assert_eq!(normalize_name("  Дача ").unwrap(), "Дача");
        assert_eq!(split_path("/Albums/Лето/").unwrap(), vec!["Albums", "Лето"]);
        assert!(split_path("Albums//x").is_err());
    }
}
