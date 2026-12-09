//! Validated entry names and absolute namespace paths.
//!
//! Naming profile (M1a decision, portable across the Linux and Windows mount
//! clients planned for M3):
//!
//! * Names are stored exactly as supplied; nothing is silently rewritten.
//! * Sibling uniqueness and lookup use a comparison key: Unicode NFC, then
//!   lowercase, then NFC again. `Report.txt`, `report.TXT`, and an NFD-encoded
//!   spelling of the same name therefore collide (case-preserving,
//!   case-insensitive, normalization-insensitive).
//! * Rejected: empty names, `.` and `..`, names longer than
//!   [`MAX_NAME_BYTES`] UTF-8 bytes, control characters, the characters
//!   `/ \ < > : " | ? *`, a trailing space or dot, and Windows device names
//!   (`CON`, `PRN`, `AUX`, `NUL`, `COM1`-`COM9`, `LPT1`-`LPT9`, also with an
//!   extension such as `nul.txt`).
//! * Paths are absolute, `/`-separated, and at most [`MAX_PATH_BYTES`] bytes.
//!   Repeated and trailing separators are collapsed; `.` and `..` components
//!   are rejected instead of being resolved.
//!
//! The rules are deliberately strict: relaxing them later is compatible with
//! stored data, tightening them is not.

use std::fmt;
use std::str::FromStr;

use unicode_normalization::UnicodeNormalization;

/// Maximum length of one name in UTF-8 bytes (Linux `NAME_MAX`; never more
/// than 255 UTF-16 code units, the Windows limit).
pub const MAX_NAME_BYTES: usize = 255;

/// Maximum length of a path accepted as input, in UTF-8 bytes.
pub const MAX_PATH_BYTES: usize = 4096;

const FORBIDDEN_CHARACTERS: [char; 9] = ['/', '\\', '<', '>', ':', '"', '|', '?', '*'];

const RESERVED_DEVICE_NAMES: [&str; 4] = ["CON", "PRN", "AUX", "NUL"];

/// Why a path or name was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    #[error("path must be absolute (start with '/')")]
    NotAbsolute,
    #[error("path is longer than {MAX_PATH_BYTES} bytes")]
    PathTooLong,
    #[error("invalid name {name:?}: {rule}")]
    InvalidName { name: String, rule: NameRule },
}

/// The naming rule a rejected name violated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameRule {
    Empty,
    DotOrDotDot,
    TooLong,
    ForbiddenCharacter(char),
    ControlCharacter,
    TrailingSpaceOrDot,
    ReservedDeviceName,
}

impl fmt::Display for NameRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("name is empty"),
            Self::DotOrDotDot => f.write_str("'.' and '..' are not valid names"),
            Self::TooLong => write!(f, "name is longer than {MAX_NAME_BYTES} bytes"),
            Self::ForbiddenCharacter(c) => write!(f, "character {c:?} is not allowed"),
            Self::ControlCharacter => f.write_str("control characters are not allowed"),
            Self::TrailingSpaceOrDot => f.write_str("name must not end with a space or '.'"),
            Self::ReservedDeviceName => f.write_str("name is a reserved Windows device name"),
        }
    }
}

/// One validated directory entry name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Name(String);

impl Name {
    /// Validates `name` against the naming profile.
    pub fn new(name: impl Into<String>) -> Result<Self, PathError> {
        let name = name.into();
        match check_name(&name) {
            Ok(()) => Ok(Self(name)),
            Err(rule) => Err(PathError::InvalidName { name, rule }),
        }
    }

    /// The name exactly as supplied.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether `stored`, an existing entry's name with the same key, is
    /// spelled like this name: equal up to Unicode normalization, but not
    /// up to case. Changes (writes, deletes, moves) must name existing
    /// entries this way (ADR 0011, M3-4), so a client that tells
    /// `Readme.md` and `README.md` apart cannot replace or delete one by
    /// naming the other.
    pub fn spelled_as(&self, stored: &str) -> bool {
        self.0.nfc().eq(stored.nfc())
    }

    /// The comparison key used for sibling uniqueness and lookup.
    pub fn key(&self) -> String {
        let lowered = self.0.nfc().collect::<String>().to_lowercase();
        lowered.nfc().collect()
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn check_name(name: &str) -> Result<(), NameRule> {
    if name.is_empty() {
        return Err(NameRule::Empty);
    }
    if name == "." || name == ".." {
        return Err(NameRule::DotOrDotDot);
    }
    if name.len() > MAX_NAME_BYTES {
        return Err(NameRule::TooLong);
    }
    for c in name.chars() {
        if c.is_control() {
            return Err(NameRule::ControlCharacter);
        }
        if FORBIDDEN_CHARACTERS.contains(&c) {
            return Err(NameRule::ForbiddenCharacter(c));
        }
    }
    if name.ends_with(' ') || name.ends_with('.') {
        return Err(NameRule::TrailingSpaceOrDot);
    }
    if is_reserved_device_name(name) {
        return Err(NameRule::ReservedDeviceName);
    }
    Ok(())
}

/// Windows treats `NUL`, `nul.txt`, and `COM1.tar.gz` as device names.
fn is_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    if RESERVED_DEVICE_NAMES
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
    {
        return true;
    }
    let mut chars = stem.chars();
    let prefix: String = chars.by_ref().take(3).collect();
    let digit = chars.next();
    let rest = chars.next();
    let is_port = prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT");
    let is_port_digit = matches!(digit, Some('1'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'));
    is_port && is_port_digit && rest.is_none()
}

/// A normalized absolute path in the pool namespace.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NamespacePath {
    components: Vec<Name>,
}

impl NamespacePath {
    /// The root directory `/`.
    pub fn root() -> Self {
        Self {
            components: Vec::new(),
        }
    }

    /// Parses and normalizes an absolute path such as `/Photos//2024/`.
    pub fn parse(path: &str) -> Result<Self, PathError> {
        if path.len() > MAX_PATH_BYTES {
            return Err(PathError::PathTooLong);
        }
        let Some(relative) = path.strip_prefix('/') else {
            return Err(PathError::NotAbsolute);
        };
        let components = relative
            .split('/')
            .filter(|segment| !segment.is_empty())
            .map(Name::new)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { components })
    }

    pub fn is_root(&self) -> bool {
        self.components.is_empty()
    }

    pub fn components(&self) -> &[Name] {
        &self.components
    }

    /// Splits into the parent directory path and the final name; `None` for
    /// the root.
    pub fn split_last(&self) -> Option<(NamespacePath, &Name)> {
        let (last, parent) = self.components.split_last()?;
        Some((
            NamespacePath {
                components: parent.to_vec(),
            },
            last,
        ))
    }

    /// The path consisting of the first `len` components.
    pub fn prefix(&self, len: usize) -> NamespacePath {
        NamespacePath {
            components: self.components.iter().take(len).cloned().collect(),
        }
    }

    /// Appends one validated name.
    pub fn join(&self, name: Name) -> NamespacePath {
        let mut components = self.components.clone();
        components.push(name);
        NamespacePath { components }
    }
}

impl fmt::Display for NamespacePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.components.is_empty() {
            return f.write_str("/");
        }
        for name in &self.components {
            write!(f, "/{name}")?;
        }
        Ok(())
    }
}

impl FromStr for NamespacePath {
    type Err = PathError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule_of(name: &str) -> Option<NameRule> {
        match Name::new(name) {
            Ok(_) => None,
            Err(PathError::InvalidName { rule, .. }) => Some(rule),
            Err(other) => panic!("unexpected error {other:?}"),
        }
    }

    #[test]
    fn accepts_ordinary_and_unicode_names() {
        for name in [
            "a",
            "Report 2024.pdf",
            ".hidden",
            "..x",
            "Grüße",
            "日本語",
            "emoji 😀",
            " leading space",
            "CONSOLE",
            "COM10",
            "LPT0",
            "nul_file",
        ] {
            assert_eq!(rule_of(name), None, "{name:?} should be valid");
        }
    }

    #[test]
    fn rejects_invalid_names() {
        let cases = [
            ("", NameRule::Empty),
            (".", NameRule::DotOrDotDot),
            ("..", NameRule::DotOrDotDot),
            ("a/b", NameRule::ForbiddenCharacter('/')),
            ("a\\b", NameRule::ForbiddenCharacter('\\')),
            ("a:b", NameRule::ForbiddenCharacter(':')),
            ("a*", NameRule::ForbiddenCharacter('*')),
            ("q?", NameRule::ForbiddenCharacter('?')),
            ("a\"b", NameRule::ForbiddenCharacter('"')),
            ("<x>", NameRule::ForbiddenCharacter('<')),
            ("a|b", NameRule::ForbiddenCharacter('|')),
            ("nul\0byte", NameRule::ControlCharacter),
            ("line\nbreak", NameRule::ControlCharacter),
            ("del\u{7f}", NameRule::ControlCharacter),
            ("trailing ", NameRule::TrailingSpaceOrDot),
            ("trailing.", NameRule::TrailingSpaceOrDot),
            ("CON", NameRule::ReservedDeviceName),
            ("nul", NameRule::ReservedDeviceName),
            ("Aux.txt", NameRule::ReservedDeviceName),
            ("com1", NameRule::ReservedDeviceName),
            ("LPT9.tar.gz", NameRule::ReservedDeviceName),
            ("COM\u{b9}", NameRule::ReservedDeviceName),
        ];
        for (name, expected) in cases {
            assert_eq!(rule_of(name), Some(expected), "{name:?}");
        }
    }

    #[test]
    fn enforces_name_byte_limit() {
        assert_eq!(rule_of(&"a".repeat(MAX_NAME_BYTES)), None);
        assert_eq!(
            rule_of(&"a".repeat(MAX_NAME_BYTES + 1)),
            Some(NameRule::TooLong)
        );
        // 64 four-byte characters = 256 bytes.
        assert_eq!(rule_of(&"😀".repeat(64)), Some(NameRule::TooLong));
    }

    #[test]
    fn key_is_case_and_normalization_insensitive() -> Result<(), PathError> {
        let composed = Name::new("Caf\u{e9}")?;
        let decomposed = Name::new("cafe\u{301}")?;
        let upper = Name::new("CAFÉ")?;
        assert_eq!(composed.key(), decomposed.key());
        assert_eq!(composed.key(), upper.key());
        assert_ne!(composed.as_str(), decomposed.as_str(), "stored as supplied");
        assert_ne!(Name::new("a")?.key(), Name::new("b")?.key());
        Ok(())
    }

    #[test]
    fn parses_and_normalizes_paths() -> Result<(), PathError> {
        assert!(NamespacePath::parse("/")?.is_root());
        assert!(NamespacePath::parse("///")?.is_root());
        let path = NamespacePath::parse("//Photos///2024/")?;
        assert_eq!(path.to_string(), "/Photos/2024");
        assert_eq!(path.components().len(), 2);
        assert_eq!(NamespacePath::root().to_string(), "/");
        Ok(())
    }

    #[test]
    fn rejects_invalid_paths() {
        assert_eq!(
            NamespacePath::parse("relative/path"),
            Err(PathError::NotAbsolute)
        );
        assert_eq!(NamespacePath::parse(""), Err(PathError::NotAbsolute));
        assert!(matches!(
            NamespacePath::parse("/a/../b"),
            Err(PathError::InvalidName {
                rule: NameRule::DotOrDotDot,
                ..
            })
        ));
        assert!(matches!(
            NamespacePath::parse("/a/./b"),
            Err(PathError::InvalidName {
                rule: NameRule::DotOrDotDot,
                ..
            })
        ));
        assert!(matches!(
            NamespacePath::parse("/a\\..\\b"),
            Err(PathError::InvalidName {
                rule: NameRule::ForbiddenCharacter('\\'),
                ..
            })
        ));
        let long = format!("/{}", "a/".repeat(MAX_PATH_BYTES / 2));
        assert_eq!(NamespacePath::parse(&long), Err(PathError::PathTooLong));
    }

    #[test]
    fn split_prefix_and_join() -> Result<(), PathError> {
        let path = NamespacePath::parse("/a/b/c")?;
        let (parent, last) = path.split_last().ok_or(PathError::NotAbsolute)?;
        assert_eq!(parent.to_string(), "/a/b");
        assert_eq!(last.as_str(), "c");
        assert_eq!(path.prefix(1).to_string(), "/a");
        assert_eq!(parent.join(Name::new("d")?).to_string(), "/a/b/d");
        assert!(NamespacePath::root().split_last().is_none());
        Ok(())
    }
}
