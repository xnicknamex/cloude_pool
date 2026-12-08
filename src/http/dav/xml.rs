//! XML request bodies and multistatus replies for the WebDAV handler.
//!
//! Request bodies (PROPFIND, PROPPATCH, LOCK) are small: they are read whole
//! under [`super::XML_BODY_LIMIT`] and parsed with quick-xml into a bounded
//! element tree. A document type declaration is refused, so no entity can be
//! defined or expanded; only the predefined entities and character
//! references are resolved. Namespaces are resolved; prefixes are not kept.
//!
//! Replies are written as text with every value escaped. Elements copied
//! from a request (unknown property names, a lock's owner) are written back
//! from the parsed tree, never from the client's bytes.

use std::fmt::Write as _;

use quick_xml::escape::{escape, resolve_predefined_entity};
use quick_xml::events::Event;
use quick_xml::name::ResolveResult;
use quick_xml::reader::NsReader;

/// The WebDAV namespace.
pub const DAV: &str = "DAV:";
/// Deepest element nesting accepted in a request body.
const MAX_DEPTH: usize = 32;
/// Most elements accepted in a request body.
const MAX_ELEMENTS: usize = 2000;

/// Why a request body is not acceptable XML.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum XmlError {
    #[error("the body is not well-formed XML: {0}")]
    Malformed(String),
    #[error("document type declarations are not accepted")]
    DocType,
    #[error("the body nests or repeats elements beyond the limits")]
    TooLarge,
    #[error("unexpected document: {0}")]
    Unexpected(&'static str),
}

/// One parsed element: its namespace, local name, text, and children.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    /// `None` for an element in no namespace.
    pub ns: Option<String>,
    pub local: String,
    pub text: String,
    pub children: Vec<Element>,
}

impl Element {
    pub fn is(&self, ns: &str, local: &str) -> bool {
        self.ns.as_deref() == Some(ns) && self.local == local
    }

    fn is_dav(&self, local: &str) -> bool {
        self.is(DAV, local)
    }

    fn child_dav(&self, local: &str) -> Option<&Element> {
        self.children.iter().find(|c| c.is_dav(local))
    }

    fn write_xml(&self, out: &mut String) {
        let ns = self.ns.as_deref().unwrap_or("");
        let _ = write!(out, "<{} xmlns=\"{}\"", self.local, escape(ns));
        if self.text.is_empty() && self.children.is_empty() {
            out.push_str("/>");
            return;
        }
        out.push('>');
        out.push_str(&escape(self.text.as_str()));
        for child in &self.children {
            child.write_xml(out);
        }
        let _ = write!(out, "</{}>", self.local);
    }
}

/// Parses a whole request body.
pub fn parse(body: &str) -> Result<Element, XmlError> {
    let mut reader = NsReader::from_str(body);
    let config = reader.config_mut();
    config.trim_text(true);
    config.check_end_names = true;
    let mut stack: Vec<Element> = Vec::new();
    let mut root = None;
    let mut elements = 0usize;
    loop {
        let (resolved, event) = reader
            .read_resolved_event()
            .map_err(|e| XmlError::Malformed(e.to_string()))?;
        let ns = match resolved {
            ResolveResult::Bound(ns) => Some(ns.as_ref().to_owned()),
            ResolveResult::Unbound => None,
            ResolveResult::Unknown(prefix) => {
                return Err(XmlError::Malformed(format!("unknown prefix {prefix:?}")));
            }
        };
        match event {
            Event::Start(_) | Event::Empty(_) if root.is_some() => {
                return Err(XmlError::Malformed("content after the root element".into()));
            }
            Event::Start(start) => {
                elements += 1;
                if elements > MAX_ELEMENTS || stack.len() >= MAX_DEPTH {
                    return Err(XmlError::TooLarge);
                }
                stack.push(Element {
                    ns,
                    local: start.local_name().as_ref().to_owned(),
                    text: String::new(),
                    children: Vec::new(),
                });
            }
            Event::Empty(start) => {
                elements += 1;
                if elements > MAX_ELEMENTS || stack.len() >= MAX_DEPTH {
                    return Err(XmlError::TooLarge);
                }
                let element = Element {
                    ns,
                    local: start.local_name().as_ref().to_owned(),
                    text: String::new(),
                    children: Vec::new(),
                };
                match stack.last_mut() {
                    Some(parent) => parent.children.push(element),
                    None => root = Some(element),
                }
            }
            Event::End(_) => {
                let element = stack
                    .pop()
                    .ok_or_else(|| XmlError::Malformed("unbalanced end tag".into()))?;
                match stack.last_mut() {
                    Some(parent) => parent.children.push(element),
                    None => root = Some(element),
                }
            }
            Event::Text(text) => {
                let content = text.xml10_content();
                append_text(&mut stack, &content)?;
            }
            Event::CData(data) => {
                let content = data.into_inner();
                append_text(&mut stack, &content)?;
            }
            Event::GeneralRef(reference) => {
                let resolved = if reference.is_char_ref() {
                    reference
                        .resolve_char_ref()
                        .map_err(|e| XmlError::Malformed(e.to_string()))?
                        .map(String::from)
                } else {
                    resolve_predefined_entity(&reference.into_inner()).map(str::to_owned)
                };
                let text = resolved
                    .ok_or_else(|| XmlError::Malformed("undefined entity reference".into()))?;
                append_text(&mut stack, &text)?;
            }
            Event::DocType(_) => return Err(XmlError::DocType),
            Event::Decl(_) | Event::PI(_) | Event::Comment(_) => {}
            Event::Eof => break,
        }
    }
    if !stack.is_empty() {
        return Err(XmlError::Malformed("unclosed element".into()));
    }
    root.ok_or(XmlError::Malformed("no root element".into()))
}

fn append_text(stack: &mut [Element], text: &str) -> Result<(), XmlError> {
    match stack.last_mut() {
        Some(element) => {
            element.text.push_str(text);
            Ok(())
        }
        None if text.trim().is_empty() => Ok(()),
        None => Err(XmlError::Malformed("text outside the root element".into())),
    }
}

/// A property name: namespace and local name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropName {
    pub ns: Option<String>,
    pub local: String,
}

impl PropName {
    #[cfg(test)]
    fn dav(local: &str) -> Self {
        Self {
            ns: Some(DAV.to_owned()),
            local: local.to_owned(),
        }
    }

    /// An empty element naming this property.
    pub fn empty_element(&self) -> String {
        if self.ns.as_deref() == Some(DAV) {
            return format!("<D:{}/>", self.local);
        }
        let ns = self.ns.as_deref().unwrap_or("");
        format!("<{} xmlns=\"{}\"/>", self.local, escape(ns))
    }
}

/// What a PROPFIND asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PropFind {
    AllProp,
    PropName,
    Prop(Vec<PropName>),
}

/// Parses a PROPFIND body; an empty body means `allprop`.
pub fn propfind(body: &str) -> Result<PropFind, XmlError> {
    if body.trim().is_empty() {
        return Ok(PropFind::AllProp);
    }
    let root = parse(body)?;
    if !root.is_dav("propfind") {
        return Err(XmlError::Unexpected(
            "the root element must be DAV:propfind",
        ));
    }
    if root.child_dav("allprop").is_some() {
        // A DAV:include of extra properties adds nothing: allprop already
        // returns every property this server has.
        return Ok(PropFind::AllProp);
    }
    if root.child_dav("propname").is_some() {
        return Ok(PropFind::PropName);
    }
    match root.child_dav("prop") {
        Some(prop) => Ok(PropFind::Prop(names_of(prop))),
        None => Err(XmlError::Unexpected(
            "DAV:propfind needs allprop, propname, or prop",
        )),
    }
}

fn names_of(prop: &Element) -> Vec<PropName> {
    prop.children
        .iter()
        .map(|c| PropName {
            ns: c.ns.clone(),
            local: c.local.clone(),
        })
        .collect()
}

/// The properties a PROPPATCH would set or remove, in order.
pub fn proppatch(body: &str) -> Result<Vec<PropName>, XmlError> {
    let root = parse(body)?;
    if !root.is_dav("propertyupdate") {
        return Err(XmlError::Unexpected(
            "the root element must be DAV:propertyupdate",
        ));
    }
    let mut names = Vec::new();
    for action in &root.children {
        if action.is_dav("set") || action.is_dav("remove") {
            for prop in action.children.iter().filter(|c| c.is_dav("prop")) {
                names.extend(names_of(prop));
            }
        }
    }
    if names.is_empty() {
        return Err(XmlError::Unexpected("DAV:propertyupdate names no property"));
    }
    Ok(names)
}

/// A LOCK request body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockInfo {
    pub exclusive: bool,
    /// The owner element's content as namespace-explicit XML, if any.
    pub owner: Option<String>,
}

pub fn lockinfo(body: &str) -> Result<LockInfo, XmlError> {
    let root = parse(body)?;
    if !root.is_dav("lockinfo") {
        return Err(XmlError::Unexpected(
            "the root element must be DAV:lockinfo",
        ));
    }
    let scope = root
        .child_dav("lockscope")
        .ok_or(XmlError::Unexpected("DAV:lockinfo needs DAV:lockscope"))?;
    let exclusive = scope.child_dav("exclusive").is_some();
    if !exclusive && scope.child_dav("shared").is_none() {
        return Err(XmlError::Unexpected("unknown lock scope"));
    }
    let kind = root
        .child_dav("locktype")
        .ok_or(XmlError::Unexpected("DAV:lockinfo needs DAV:locktype"))?;
    if kind.child_dav("write").is_none() {
        return Err(XmlError::Unexpected("only write locks exist"));
    }
    let owner = root.child_dav("owner").map(owner_content);
    Ok(LockInfo { exclusive, owner })
}

/// The content of an owner element, re-serialized from the parsed tree.
fn owner_content(owner: &Element) -> String {
    let mut out = escape(owner.text.as_str()).into_owned();
    for child in &owner.children {
        child.write_xml(&mut out);
    }
    out
}

/// Stored owner content made safe to embed: it is parsed again (wrapped in
/// an element) and re-serialized; anything that does not parse is written
/// as escaped text.
pub fn safe_owner(stored: &str) -> String {
    match parse(&format!("<o xmlns=\"urn:x-owner\">{stored}</o>")) {
        Ok(wrapper) => owner_content(&wrapper),
        Err(_) => escape(stored).into_owned(),
    }
}

/// Writes a multistatus document response by response.
pub struct Multistatus {
    out: String,
}

impl Default for Multistatus {
    fn default() -> Self {
        Self::new()
    }
}

impl Multistatus {
    pub fn new() -> Self {
        Self {
            out: String::from(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:multistatus xmlns:D=\"DAV:\">",
            ),
        }
    }

    /// A continuation without the document head, for streamed pages.
    pub fn fragment() -> Self {
        Self { out: String::new() }
    }

    /// Opens a response for `href` (already percent-encoded).
    pub fn begin(&mut self, href: &str) {
        let _ = write!(self.out, "<D:response><D:href>{}</D:href>", escape(href));
    }

    /// Adds a propstat of `status` holding `props` (written XML).
    pub fn propstat(&mut self, status: &str, props: &[String]) {
        if props.is_empty() {
            return;
        }
        self.out.push_str("<D:propstat><D:prop>");
        for prop in props {
            self.out.push_str(prop);
        }
        let _ = write!(
            self.out,
            "</D:prop><D:status>HTTP/1.1 {status}</D:status></D:propstat>"
        );
    }

    pub fn end(&mut self) {
        self.out.push_str("</D:response>");
    }

    /// Takes what has been written so far (for streaming).
    pub fn take(&mut self) -> String {
        std::mem::take(&mut self.out)
    }

    pub fn finish(mut self) -> String {
        self.out.push_str("</D:multistatus>");
        self.out
    }
}

/// The closing tag of a streamed multistatus.
pub const MULTISTATUS_END: &str = "</D:multistatus>";

/// An error body naming a precondition, with optional hrefs (RFC 4918
/// section 16).
pub fn error_body(condition: &str, hrefs: &[String]) -> String {
    let mut out = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:error xmlns:D=\"DAV:\"><D:{condition}>"
    );
    for href in hrefs {
        let _ = write!(out, "<D:href>{}</D:href>", escape(href.as_str()));
    }
    let _ = write!(out, "</D:{condition}></D:error>");
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn propfind_bodies_parse_with_any_prefix() {
        assert_eq!(propfind("").unwrap(), PropFind::AllProp);
        assert_eq!(
            propfind(
                r#"<?xml version="1.0"?><a:propfind xmlns:a="DAV:"><a:allprop/></a:propfind>"#
            )
            .unwrap(),
            PropFind::AllProp
        );
        assert_eq!(
            propfind(r#"<propfind xmlns="DAV:"><propname/></propfind>"#).unwrap(),
            PropFind::PropName
        );
        let props = propfind(
            r#"<D:propfind xmlns:D="DAV:" xmlns:Z="urn:z"><D:prop>
                 <D:getetag/><Z:Win32LastModifiedTime/><D:resourcetype></D:resourcetype>
               </D:prop></D:propfind>"#,
        )
        .unwrap();
        assert_eq!(
            props,
            PropFind::Prop(vec![
                PropName::dav("getetag"),
                PropName {
                    ns: Some("urn:z".into()),
                    local: "Win32LastModifiedTime".into()
                },
                PropName::dav("resourcetype"),
            ])
        );
    }

    #[test]
    fn hostile_or_broken_documents_are_refused() {
        let doctype = r#"<?xml version="1.0"?><!DOCTYPE d [<!ENTITY x "boom">]><D:propfind xmlns:D="DAV:"><D:prop>&x;</D:prop></D:propfind>"#;
        assert_eq!(propfind(doctype), Err(XmlError::DocType));
        assert!(matches!(
            propfind(r#"<D:propfind xmlns:D="DAV:"><D:prop>&x;</D:prop></D:propfind>"#),
            Err(XmlError::Malformed(_))
        ));
        for broken in [
            "<a>",
            "<a></b>",
            "<x:a/>",
            "text",
            "<a/><b/>",
            r#"<D:propfind xmlns:D="DAV:"><D:prop></D:propfind>"#,
        ] {
            assert!(propfind(broken).is_err(), "{broken}");
        }
        let deep = format!("{}{}", "<a>".repeat(40), "</a>".repeat(40));
        assert_eq!(parse(&deep), Err(XmlError::TooLarge));
        let wide = format!("<a>{}</a>", "<b/>".repeat(MAX_ELEMENTS + 1));
        assert_eq!(parse(&wide), Err(XmlError::TooLarge));
        assert!(matches!(
            propfind(r#"<propfind xmlns="urn:other"><allprop/></propfind>"#),
            Err(XmlError::Unexpected(_))
        ));
    }

    #[test]
    fn lockinfo_keeps_a_safe_owner() {
        let info = lockinfo(
            r#"<?xml version="1.0" encoding="utf-8"?>
            <D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope>
            <D:locktype><D:write/></D:locktype>
            <D:owner><D:href>mailto:a&amp;b@x</D:href></D:owner></D:lockinfo>"#,
        )
        .unwrap();
        assert!(info.exclusive);
        let owner = info.owner.unwrap();
        assert_eq!(owner, r#"<href xmlns="DAV:">mailto:a&amp;b@x</href>"#);
        assert_eq!(safe_owner(&owner), owner);
        assert_eq!(
            safe_owner("</D:owner><evil>"),
            "&lt;/D:owner&gt;&lt;evil&gt;"
        );
        let shared = lockinfo(
            r#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:shared/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockinfo>"#,
        )
        .unwrap();
        assert!(!shared.exclusive);
        assert_eq!(shared.owner, None);
    }

    #[test]
    fn proppatch_lists_every_property() {
        let names = proppatch(
            r#"<D:propertyupdate xmlns:D="DAV:" xmlns:Z="urn:schemas-microsoft-com:">
               <D:set><D:prop><Z:Win32CreationTime>x</Z:Win32CreationTime></D:prop></D:set>
               <D:remove><D:prop><D:displayname/></D:prop></D:remove></D:propertyupdate>"#,
        )
        .unwrap();
        assert_eq!(names.len(), 2);
        assert_eq!(
            names[0].empty_element(),
            r#"<Win32CreationTime xmlns="urn:schemas-microsoft-com:"/>"#
        );
        assert_eq!(names[1].empty_element(), "<D:displayname/>");
    }

    #[test]
    fn multistatus_escapes_hrefs() {
        let mut ms = Multistatus::new();
        ms.begin("/dav/a&b");
        ms.propstat("200 OK", &["<D:getetag>\"1.2\"</D:getetag>".into()]);
        ms.end();
        let xml = ms.finish();
        assert!(xml.contains("<D:href>/dav/a&amp;b</D:href>"));
        assert!(parse(&xml).is_ok());
    }
}
