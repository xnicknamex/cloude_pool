//! The owner's file browser (M4-1): directory listings, and creating,
//! renaming, moving, and deleting entries. Every change goes through the
//! namespace services `/dav` uses, as the owner's session: its fence is
//! re-checked and mount clients' locks are honored in the change's own
//! transaction. A change also names the entry as its page showed it (a
//! pin), so a stale page cannot change an entry replaced since.
//!
//! Paths in URLs are decoded like `/dav` request paths; names are
//! rendered escaped by the templates.

use askama::Template;
use axum::Extension;
use axum::Form;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::IntoResponse;
use axum::response::Response;
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};

use super::dav::href::{href_under, path_under};
use super::guard::OwnerSession;
use super::html::render;
use super::{AppState, internal_error};
use crate::clock::utc_text;
use crate::metadata::FenceRejected;
use crate::namespace::{
    FileVersionId, ListCursor, MoveMode, Name, NamespaceError, NamespacePath, Node, NodeId,
    NodeKind, NodePin,
};

/// Where the browser is mounted.
pub(super) const PREFIX: &str = "/admin/files";
/// Entries per listing page.
const PAGE: u32 = 100;

#[derive(Template)]
#[template(path = "files.html")]
struct FilesPage {
    title: String,
    csrf: String,
    crumbs: Vec<Crumb>,
    /// The entry shown, as form fields name it.
    path: String,
    pin: PinFields,
    is_root: bool,
    is_dir: bool,
    /// For a file: its size, modification time, and download link.
    file: Option<FileInfo>,
    entries: Vec<Entry>,
    /// Links to the first page (when past it) and the next page.
    first: Option<String>,
    next: Option<String>,
}

struct Crumb {
    name: String,
    href: String,
}

struct PinFields {
    node: i64,
    /// Empty for a directory.
    version: String,
}

struct FileInfo {
    size: u64,
    modified: String,
    download: String,
}

struct Entry {
    name: String,
    href: String,
    is_dir: bool,
    size: String,
    modified: String,
}

#[derive(Template)]
#[template(path = "message.html")]
struct Message<'a> {
    title: &'a str,
    message: &'a str,
}

fn message(status: StatusCode, title: &str, message: &str) -> Response {
    render(status, &Message { title, message })
}

fn crumbs(path: &NamespacePath) -> Vec<Crumb> {
    (0..=path.components().len())
        .map(|len| {
            let prefix = path.prefix(len);
            Crumb {
                name: prefix
                    .components()
                    .last()
                    .map_or_else(|| "Files".to_owned(), |n| n.as_str().to_owned()),
                href: href_under(PREFIX, &prefix, true),
            }
        })
        .collect()
}

/// `GET /admin/files/<path>`: a directory's listing, page by page
/// (`?after=<cursor>`), or a file's details.
pub(super) async fn browse(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    uri: Uri,
) -> Response {
    let Some(dav) = state.dav.as_ref() else {
        return no_data_key();
    };
    let ns = dav.namespace();
    let path = match path_under(PREFIX, uri.path()) {
        Ok(path) => path,
        Err(e) => return message(StatusCode::BAD_REQUEST, "Not a valid path", &e.to_string()),
    };
    let node = match ns.stat(&path).await {
        Ok(node) => node,
        Err(NamespaceError::NotFound(_) | NamespaceError::NotADirectory(_)) => {
            return message(
                StatusCode::NOT_FOUND,
                "Not found",
                "Nothing is at this path.",
            );
        }
        Err(e) => return internal_error("file browser", &e),
    };
    let after = uri
        .query()
        .and_then(|q| q.strip_prefix("after="))
        .map(|c| ListCursor::from_string(percent_decode_str(c).decode_utf8_lossy().into_owned()));
    let is_dir = node.kind == NodeKind::Directory;
    let (entries, next) = if is_dir {
        let page = match ns.list_dir(&path, after.as_ref(), PAGE).await {
            Ok(page) => page,
            Err(e) => return internal_error("file browser", &e),
        };
        let entries = page
            .entries
            .iter()
            .filter_map(|n| entry(&path, n))
            .collect();
        let here = href_under(PREFIX, &path, true);
        let next = page.next.map(|c| {
            format!(
                "{here}?after={}",
                utf8_percent_encode(c.as_str(), NON_ALPHANUMERIC)
            )
        });
        (entries, next)
    } else {
        (Vec::new(), None)
    };
    let file = (!is_dir).then(|| FileInfo {
        size: node.size_bytes.unwrap_or(0),
        modified: utc_text(node.modified_at_ms),
        download: super::dav::href::href(&path, false),
    });
    let title = path
        .components()
        .last()
        .map_or_else(|| "Files".to_owned(), |n| n.as_str().to_owned());
    render(
        StatusCode::OK,
        &FilesPage {
            title,
            csrf: session.token.csrf_token().to_string(),
            crumbs: crumbs(&path),
            path: path.to_string(),
            pin: PinFields {
                node: node.id.get(),
                version: node
                    .current_version
                    .map(|v| v.get().to_string())
                    .unwrap_or_default(),
            },
            is_root: path.is_root(),
            is_dir,
            file,
            entries,
            first: after.map(|_| href_under(PREFIX, &path, true)),
            next,
        },
    )
}

fn entry(dir: &NamespacePath, node: &Node) -> Option<Entry> {
    let name = Name::new(node.name.clone()).ok()?;
    let is_dir = node.kind == NodeKind::Directory;
    Some(Entry {
        href: href_under(PREFIX, &dir.join(name), is_dir),
        name: node.name.clone(),
        is_dir,
        size: if is_dir {
            String::new()
        } else {
            node.size_bytes.unwrap_or(0).to_string()
        },
        modified: utc_text(node.modified_at_ms),
    })
}

/// The entry a form names, as its page showed it. All text: the forms
/// that embed it are flattened, which serde_urlencoded supports only for
/// strings.
#[derive(serde::Deserialize)]
pub(super) struct Target {
    path: String,
    node: String,
    #[serde(default)]
    version: String,
}

impl Target {
    fn parse(&self) -> Result<(NamespacePath, NodePin), Response> {
        let bad = |what: &str| message(StatusCode::BAD_REQUEST, "Not changed", what);
        let path = NamespacePath::parse(&self.path).map_err(|_| bad("The path is not valid."))?;
        let version = match self.version.as_str() {
            "" => None,
            v => Some(FileVersionId::new(
                v.parse().map_err(|_| bad("The version is not valid."))?,
            )),
        };
        let node = self
            .node
            .parse()
            .map_err(|_| bad("The entry id is not valid."))?;
        let pin = NodePin {
            node: NodeId::new(node),
            version,
        };
        Ok((path, pin))
    }
}

#[derive(serde::Deserialize)]
pub(super) struct NewFolder {
    parent: String,
    name: String,
}

/// `POST /admin/files-do/mkdir`.
pub(super) async fn mkdir(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Form(form): Form<NewFolder>,
) -> Response {
    let Some(dav) = state.dav.as_ref() else {
        return no_data_key();
    };
    let (parent, name) = match (NamespacePath::parse(&form.parent), Name::new(form.name)) {
        (Ok(parent), Ok(name)) => (parent, name),
        (_, Err(e)) => return refused(NamespaceError::InvalidPath(e)),
        (Err(e), _) => return refused(NamespaceError::InvalidPath(e)),
    };
    let actor = session.grant.actor(Vec::new());
    match dav
        .namespace()
        .create_dir_as(&parent.join(name), &actor)
        .await
    {
        Ok(_) => to_listing(&parent),
        Err(e) => refused(e),
    }
}

#[derive(serde::Deserialize)]
pub(super) struct Rename {
    #[serde(flatten)]
    target: Target,
    name: String,
}

/// `POST /admin/files-do/rename`: a new name in the same directory. It
/// never replaces an existing entry.
pub(super) async fn rename(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Form(form): Form<Rename>,
) -> Response {
    let (from, pin) = match form.target.parse() {
        Ok(target) => target,
        Err(response) => return response,
    };
    let Some((parent, _)) = from.split_last() else {
        return refused(NamespaceError::RootImmutable("renamed"));
    };
    let to = match Name::new(form.name) {
        Ok(name) => parent.join(name),
        Err(e) => return refused(NamespaceError::InvalidPath(e)),
    };
    move_to(&state, &session, &from, &to, pin).await
}

#[derive(serde::Deserialize)]
pub(super) struct Move {
    #[serde(flatten)]
    target: Target,
    /// The directory to move into.
    to: String,
}

/// `POST /admin/files-do/move`: into another directory, keeping the name.
/// It never replaces an existing entry.
pub(super) async fn move_entry(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Form(form): Form<Move>,
) -> Response {
    let (from, pin) = match form.target.parse() {
        Ok(target) => target,
        Err(response) => return response,
    };
    let Some((_, name)) = from.split_last() else {
        return refused(NamespaceError::RootImmutable("moved"));
    };
    let to = match NamespacePath::parse(form.to.trim()) {
        Ok(dir) => dir.join(name.clone()),
        Err(e) => return refused(NamespaceError::InvalidPath(e)),
    };
    move_to(&state, &session, &from, &to, pin).await
}

async fn move_to(
    state: &AppState,
    session: &OwnerSession,
    from: &NamespacePath,
    to: &NamespacePath,
    pin: NodePin,
) -> Response {
    let Some(dav) = state.dav.as_ref() else {
        return no_data_key();
    };
    let actor = session.grant.actor(Vec::new());
    match dav
        .namespace()
        .move_node_checked(from, to, MoveMode::NoReplace, Some(pin), &actor)
        .await
    {
        Ok(_) => {
            let parent = to.split_last().map_or_else(NamespacePath::root, |(p, _)| p);
            to_listing(&parent)
        }
        Err(e) => refused(e),
    }
}

/// `POST /admin/files-do/delete`: the entry, and for a directory
/// everything in it.
pub(super) async fn delete(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Form(form): Form<Target>,
) -> Response {
    let Some(dav) = state.dav.as_ref() else {
        return no_data_key();
    };
    let (path, pin) = match form.parse() {
        Ok(target) => target,
        Err(response) => return response,
    };
    let actor = session.grant.actor(Vec::new());
    match dav
        .namespace()
        .delete_checked(&path, Some(pin), &actor)
        .await
    {
        Ok(_) => {
            let parent = path
                .split_last()
                .map_or_else(NamespacePath::root, |(p, _)| p);
            to_listing(&parent)
        }
        Err(e) => refused(e),
    }
}

/// 303 to the listing of `dir`.
fn to_listing(dir: &NamespacePath) -> Response {
    // Percent-encoded ASCII, so always a valid header value.
    match HeaderValue::try_from(href_under(PREFIX, dir, true)) {
        Ok(location) => (StatusCode::SEE_OTHER, [(header::LOCATION, location)]).into_response(),
        Err(e) => internal_error("file browser redirect", &e),
    }
}

fn no_data_key() -> Response {
    message(
        StatusCode::NOT_IMPLEMENTED,
        "No data key",
        "Files are available once the pool's keys exist (cloude_pool init-keys).",
    )
}

/// A refused change as a page. Messages may name paths: the owner's own.
fn refused(error: NamespaceError) -> Response {
    let (status, text) = match &error {
        NamespaceError::InvalidPath(e) => (
            StatusCode::BAD_REQUEST,
            format!("Not a valid name or path: {e}."),
        ),
        NamespaceError::NotFound(_) | NamespaceError::NotADirectory(_) => (
            StatusCode::NOT_FOUND,
            "The entry or the destination folder does not exist.".to_owned(),
        ),
        NamespaceError::AlreadyExists(_) => (
            StatusCode::CONFLICT,
            "An entry with this name already exists; nothing was replaced.".to_owned(),
        ),
        NamespaceError::PreconditionFailed { .. } => (
            StatusCode::CONFLICT,
            "The entry changed since this page was shown. Reload it and try again.".to_owned(),
        ),
        NamespaceError::SpellingConflict { .. }
        | NamespaceError::RootImmutable(_)
        | NamespaceError::MoveIntoSelf { .. }
        | NamespaceError::DestinationContainsSource { .. }
        | NamespaceError::NotPermitted(_) => (StatusCode::CONFLICT, format!("{error}.")),
        NamespaceError::Locked { path } => (
            StatusCode::LOCKED,
            format!("{path} is locked by a mount client. Try again when it is unlocked."),
        ),
        NamespaceError::TooManyNodes { .. } => {
            (StatusCode::INSUFFICIENT_STORAGE, format!("{error}."))
        }
        NamespaceError::Fenced(FenceRejected::CredentialInvalid) => (
            StatusCode::UNAUTHORIZED,
            "This session has ended. Sign in again.".to_owned(),
        ),
        _ => return internal_error("file browser", &error),
    };
    message(status, "Not changed", &text)
}
