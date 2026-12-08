//! The WebDAV `If` header (RFC 4918 section 10.4): lists of state tokens
//! and entity tags, optionally tagged with the resource they apply to.
//!
//! Parsing is strict: anything outside the grammar refuses the request with
//! 400 rather than being half-understood. Evaluation lives in the handler,
//! which knows the resources.

/// Longest `If` header accepted.
pub const MAX_IF_HEADER: usize = 8 * 1024;

/// One condition: a state token (`<urn:uuid:...>`) or an entity tag
/// (`["..."]`), possibly negated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Condition {
    pub not: bool,
    pub kind: ConditionKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConditionKind {
    /// A state token (Coded-URL content), e.g. a lock token.
    Token(String),
    /// An entity tag including its quotes (and `W/` if weak).
    ETag(String),
}

/// A parenthesized list; all its conditions must hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct List {
    /// The resource tag, if the list is tagged; else the request URI.
    pub resource: Option<String>,
    pub conditions: Vec<Condition>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("malformed If header")]
pub struct IfError;

/// Parses an `If` header value into its lists.
pub fn parse(value: &str) -> Result<Vec<List>, IfError> {
    if value.len() > MAX_IF_HEADER {
        return Err(IfError);
    }
    let mut p = Parser {
        rest: value.trim_start(),
    };
    let mut lists = Vec::new();
    let mut tagged = None;
    let mut resource = None;
    while !p.rest.is_empty() {
        if p.rest.starts_with('<') {
            // A resource tag: allowed only if every list is tagged.
            if tagged == Some(false) {
                return Err(IfError);
            }
            tagged = Some(true);
            resource = Some(p.angle()?);
            p.skip_ws();
            if !p.rest.starts_with('(') {
                return Err(IfError);
            }
            continue;
        }
        if !p.rest.starts_with('(') {
            return Err(IfError);
        }
        if tagged.is_none() {
            tagged = Some(false);
        }
        p.rest = &p.rest[1..];
        let mut conditions = Vec::new();
        loop {
            p.skip_ws();
            if let Some(rest) = p.rest.strip_prefix(')') {
                p.rest = rest;
                break;
            }
            let mut not = false;
            if p.rest.len() >= 3 && p.rest[..3].eq_ignore_ascii_case("not") {
                not = true;
                p.rest = &p.rest[3..];
                p.skip_ws();
            }
            let kind = if p.rest.starts_with('<') {
                ConditionKind::Token(p.angle()?)
            } else if let Some(rest) = p.rest.strip_prefix('[') {
                let end = rest.find(']').ok_or(IfError)?;
                let tag = rest[..end].trim();
                if !(tag.ends_with('"') && (tag.starts_with('"') || tag.starts_with("W/\"")))
                    || tag.len() < 2
                {
                    return Err(IfError);
                }
                p.rest = &rest[end + 1..];
                ConditionKind::ETag(tag.to_owned())
            } else {
                return Err(IfError);
            };
            conditions.push(Condition { not, kind });
        }
        if conditions.is_empty() {
            return Err(IfError);
        }
        lists.push(List {
            resource: resource.clone(),
            conditions,
        });
        p.skip_ws();
    }
    if lists.is_empty() {
        return Err(IfError);
    }
    Ok(lists)
}

/// The state tokens a header submits (those not under `Not`).
pub fn submitted_tokens(lists: &[List]) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    for list in lists {
        for condition in &list.conditions {
            if let ConditionKind::Token(token) = &condition.kind
                && !condition.not
                && !tokens.contains(token)
            {
                tokens.push(token.clone());
            }
        }
    }
    tokens
}

struct Parser<'a> {
    rest: &'a str,
}

impl Parser<'_> {
    fn skip_ws(&mut self) {
        self.rest = self.rest.trim_start();
    }

    /// `<...>`: returns the content.
    fn angle(&mut self) -> Result<String, IfError> {
        let rest = self.rest.strip_prefix('<').ok_or(IfError)?;
        let end = rest.find('>').ok_or(IfError)?;
        let content = &rest[..end];
        if content.is_empty() || content.contains(['<', ' ', '\t']) {
            return Err(IfError);
        }
        self.rest = &rest[end + 1..];
        Ok(content.to_owned())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn token(t: &str) -> Condition {
        Condition {
            not: false,
            kind: ConditionKind::Token(t.into()),
        }
    }

    #[test]
    fn untagged_and_tagged_lists_parse() {
        let lists = parse("(<urn:uuid:a>) (Not <DAV:no-lock> [\"1.2\"])").unwrap();
        assert_eq!(lists.len(), 2);
        assert_eq!(lists[0].conditions, [token("urn:uuid:a")]);
        assert_eq!(lists[1].resource, None);
        assert_eq!(
            lists[1].conditions,
            [
                Condition {
                    not: true,
                    kind: ConditionKind::Token("DAV:no-lock".into())
                },
                Condition {
                    not: false,
                    kind: ConditionKind::ETag("\"1.2\"".into())
                },
            ]
        );
        let tagged =
            parse("<https://h/dav/a> (<urn:uuid:a>) (<urn:uuid:b>) </dav/b> (NOT [W/\"x\"])")
                .unwrap();
        assert_eq!(tagged.len(), 3);
        assert_eq!(tagged[1].resource.as_deref(), Some("https://h/dav/a"));
        assert_eq!(tagged[2].resource.as_deref(), Some("/dav/b"));
        assert!(tagged[2].conditions[0].not);
        assert_eq!(
            submitted_tokens(&tagged),
            ["urn:uuid:a".to_owned(), "urn:uuid:b".to_owned()]
        );
        assert!(submitted_tokens(&lists).len() == 1);
    }

    #[test]
    fn malformed_headers_are_refused() {
        for bad in [
            "",
            "()",
            "(",
            "<urn:uuid:a>",
            "(<urn:uuid:a>",
            "(<>)",
            "([unquoted])",
            "([\"x\")",
            "(<urn:uuid:a>) <https://h/dav/a> (<urn:uuid:b>)",
            "<https://h/dav/a> x",
            "(maybe <urn:uuid:a>)",
        ] {
            assert_eq!(parse(bad), Err(IfError), "{bad:?}");
        }
        assert_eq!(
            parse(&format!("(<{}>)", "a".repeat(MAX_IF_HEADER))),
            Err(IfError)
        );
    }
}
