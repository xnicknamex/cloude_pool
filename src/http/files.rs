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

use super::dav::Dav;
use super::dav::href::{href_under, path_under};
use super::guard::OwnerSession;
use super::html::render;
use super::mirrors::{Card, card};
use super::{AppState, internal_error};
use crate::clock::utc_text;
use crate::metadata::FenceRejected;
use crate::mirrors::{Job, JobKind, JobState};
use crate::namespace::{
    FileVersionId, ListCursor, MoveMode, Name, NamespaceError, NamespacePath, Node, NodeId,
    NodeKind, NodePin,
};
use crate::storage::pool::AccountShards;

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
    /// For a directory: totals over its direct children.
    summary: Option<Summary>,
    entries: Vec<Entry>,
    mirrors: Card,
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
    /// The open mirror jobs of all its versions.
    backlog: String,
    backlog_problem: bool,
    /// `None` for an empty file, which has no content.
    version: Option<VersionView>,
}

struct Summary {
    folders: u64,
    files: u64,
    empty_files: u64,
    bytes: u64,
    /// No files with content: nothing is stored for its direct children.
    namespace_only: bool,
}

/// The current version of a file and where its shards are.
struct VersionView {
    id: i64,
    committed: String,
    profile: String,
    stripes: u64,
    protection: String,
    readable: bool,
    verified: String,
    verified_problem: bool,
    hosts: Vec<HostRow>,
    accounts: Vec<AccountRow>,
}

struct HostRow {
    label: String,
    target: bool,
    state: String,
    problem: bool,
    stored: String,
    unknown: u64,
    absent: u64,
    bytes: u64,
}

struct AccountRow {
    host: String,
    label: String,
    plugin: String,
    available: bool,
    shards: u64,
    indexes: String,
    bytes: u64,
    unknown: u64,
    absent: u64,
}

struct Entry {
    name: String,
    href: String,
    is_dir: bool,
    size: String,
    modified: String,
    /// For a file: how many of its target hosts hold a complete copy.
    copies: String,
    copies_problem: bool,
}

#[derive(Template)]
#[template(path = "message.html")]
struct Message<'a> {
    title: &'a str,
    message: &'a str,
}

pub(super) fn message(status: StatusCode, title: &str, message: &str) -> Response {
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
    let (Some(dav), Some(mirrors)) = (state.dav.as_ref(), state.mirrors.as_ref()) else {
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
        let mut listed: Vec<(&Node, Entry)> = page
            .entries
            .iter()
            .filter_map(|n| entry(&path, n).map(|e| (n, e)))
            .collect();
        if let Err(response) = add_copies(dav, &mut listed).await {
            return response;
        }
        let entries = listed.into_iter().map(|(_, e)| e).collect();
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
    let jobs = if is_dir {
        Vec::new()
    } else {
        match mirrors.open_jobs_of(node.id).await {
            Ok(jobs) => jobs,
            Err(e) => return internal_error("file browser", &e),
        }
    };
    let card = match card(&state, dav, mirrors, &path, &node, &jobs).await {
        Ok(card) => card,
        Err(response) => return response,
    };
    let file = if is_dir {
        None
    } else {
        let (backlog, backlog_problem) = backlog(&jobs);
        let version = match version_view(dav, &node, &jobs).await {
            Ok(version) => version,
            Err(response) => return response,
        };
        Some(FileInfo {
            size: node.size_bytes.unwrap_or(0),
            modified: utc_text(node.modified_at_ms),
            download: super::dav::href::href(&path, false),
            backlog,
            backlog_problem,
            version,
        })
    };
    let summary = if is_dir {
        match ns.dir_summary(&path).await {
            Ok(s) => Some(Summary {
                folders: s.folders,
                files: s.files,
                empty_files: s.empty_files,
                bytes: s.bytes,
                namespace_only: s.files == s.empty_files,
            }),
            Err(e) => return internal_error("file browser", &e),
        }
    } else {
        None
    };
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
            summary,
            entries,
            mirrors: card,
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
        copies: String::new(),
        copies_problem: false,
    })
}

/// Fills the copies column of the files on one page (at most [`PAGE`]).
// shortcut: one shard-count query per listed file, proportional to its
// size; a per-version coverage table (M5 jobs) would make it constant.
async fn add_copies(dav: &Dav, listed: &mut [(&Node, Entry)]) -> Result<(), Response> {
    for (node, entry) in listed.iter_mut() {
        let Some(version) = node.current_version else {
            continue;
        };
        if node.size_bytes == Some(0) {
            entry.copies = "no content".to_owned();
            continue;
        }
        let copies = match dav.pool().host_copies(version).await {
            Ok(copies) => copies,
            Err(e) => return Err(internal_error("file browser", &e)),
        };
        let targets = match dav.namespace().mirror_targets_of(node.id).await {
            Ok(targets) => targets,
            Err(e) => return Err(internal_error("file browser", &e)),
        };
        let complete = copies
            .iter()
            .filter(|c| c.is_complete() && targets.contains(&c.host))
            .count();
        entry.copies = format!("{complete} of {} target hosts complete", targets.len());
        entry.copies_problem = complete < targets.len() || targets.is_empty();
    }
    Ok(())
}

/// A host's copy of a version from its shard counts: `away` of the
/// `stored` shards are on accounts unavailable in this run. The flag marks
/// a copy that is not complete and readable here.
fn host_state(stored: u64, expected: u64, away: u64) -> (String, bool) {
    if stored == expected && away == 0 {
        ("complete".to_owned(), false)
    } else if stored == expected {
        (
            format!("complete, {away} shards on unavailable accounts"),
            true,
        )
    } else if stored > 0 {
        ("partial".to_owned(), true)
    } else {
        ("no copy yet".to_owned(), true)
    }
}

/// The same for a host the file does not target, with `held` shards that
/// may exist there.
fn excluded_state(held: u64, removing: bool) -> (String, bool) {
    match (held, removing) {
        (0, _) => ("not a target".to_owned(), false),
        (_, true) => ("excluded; cleanup pending".to_owned(), true),
        (_, false) => (
            "not a target, but a copy is still here: exclude the host to delete it".to_owned(),
            true,
        ),
    }
}

/// When the version's stored shards were last read and checked, in words,
/// and whether some were found damaged.
fn verification(accounts: &[AccountShards]) -> (String, bool) {
    let damaged: u64 = accounts.iter().map(|a| a.damaged).sum();
    let unverified: u64 = accounts.iter().map(|a| a.unverified).sum();
    let mut text = match accounts.iter().filter_map(|a| a.verified_at_ms).min() {
        Some(oldest) => format!("oldest check {}", utc_text(oldest)),
        None => "none yet since the upload".to_owned(),
    };
    if unverified > 0 && accounts.iter().any(|a| a.verified_at_ms.is_some()) {
        text.push_str(&format!("; {unverified} shards not checked yet"));
    }
    if damaged > 0 {
        text.push_str(&format!("; {damaged} shards are missing or damaged"));
    }
    (text, damaged > 0)
}

/// A file's open mirror jobs in words, and whether any is blocked.
fn backlog(jobs: &[Job]) -> (String, bool) {
    if jobs.is_empty() {
        return ("none".to_owned(), false);
    }
    let blocked = jobs.iter().filter(|j| j.state == JobState::Blocked).count();
    let text = format!(
        "{} open jobs, {blocked} of them blocked (all versions)",
        jobs.len()
    );
    (text, blocked > 0)
}

/// The current version of `file` and where its shards are; `None` for an
/// empty file. Shards on accounts unavailable in this run count as stored
/// but not readable now: unavailable is never missing.
async fn version_view(
    dav: &Dav,
    file: &Node,
    jobs: &[Job],
) -> Result<Option<VersionView>, Response> {
    let fail = |e: &dyn std::fmt::Display| internal_error("file browser", e);
    let Some(version) = file.current_version else {
        return Ok(None);
    };
    let Some(placement) = dav.pool().placement(version).await.map_err(|e| fail(&e))? else {
        return Ok(None);
    };
    let committed = match dav.namespace().file_version(version).await {
        Ok(v) => v.committed_at_ms.map(utc_text).unwrap_or_default(),
        Err(e) => return Err(fail(&e)),
    };
    let targets = dav
        .namespace()
        .mirror_targets_of(file.id)
        .await
        .map_err(|e| fail(&e))?;
    let registry = dav.registry();
    let hosts = registry.hosts().await.map_err(|e| fail(&e))?;
    let mut labels = std::collections::HashMap::new();
    for host in &hosts {
        for account in registry.accounts(host.id).await.map_err(|e| fail(&e))? {
            let plugin = account.backend.plugin_id().to_owned();
            labels.insert(account.id, (account.label, plugin));
        }
    }
    let k = placement.data_shards;
    let expected = placement.stripes * u64::from(placement.total_shards);
    let host_rows = hosts
        .iter()
        .map(|host| {
            let (mut stored, mut unknown, mut absent, mut bytes, mut away) = (0, 0, 0, 0, 0);
            for a in placement.accounts.iter().filter(|a| a.host == host.id) {
                stored += a.stored;
                unknown += a.unknown;
                absent += a.absent;
                bytes += a.stored_bytes;
                if !a.available {
                    away += a.stored;
                }
            }
            let target = targets.contains(&host.id);
            let (state, problem) = if target {
                host_state(stored, expected, away)
            } else {
                let removing = jobs.iter().any(|j| {
                    j.version == version && j.host == host.id && j.kind == JobKind::Remove
                });
                excluded_state(stored + unknown, removing)
            };
            HostRow {
                label: host.label.clone(),
                target,
                state,
                problem,
                stored: format!("{stored} of {expected}"),
                unknown,
                absent,
                bytes,
            }
        })
        .collect();
    let host_label = |id| {
        hosts
            .iter()
            .find(|h| h.id == id)
            .map_or_else(String::new, |h| h.label.clone())
    };
    let accounts = placement
        .accounts
        .iter()
        .map(|a| {
            let (label, plugin) = labels.get(&a.account).cloned().unwrap_or_default();
            let indexes: Vec<String> = (0..placement.total_shards)
                .filter(|i| a.indexes & (1 << i) != 0)
                .map(|i| i.to_string())
                .collect();
            AccountRow {
                host: host_label(a.host),
                label,
                plugin,
                available: a.available,
                shards: a.stored,
                indexes: indexes.join(", "),
                bytes: a.stored_bytes,
                unknown: a.unknown,
                absent: a.absent,
            }
        })
        .collect();
    let (verified, verified_problem) = verification(&placement.accounts);
    let min = placement.min_available_indexes;
    let readable = min >= k;
    let protection = if readable {
        format!(
            "Readable. The weakest stripe has {min} of {} shard indexes on available accounts; \
             {k} are needed, so it survives {} more lost shards.",
            placement.total_shards,
            min - k
        )
    } else {
        format!(
            "Not readable now: the weakest stripe has {min} shard indexes on available \
             accounts, and {k} are needed."
        )
    };
    Ok(Some(VersionView {
        id: version.get(),
        committed,
        profile: format!("{k} data + {} parity", placement.total_shards - k),
        stripes: placement.stripes,
        protection,
        readable,
        verified,
        verified_problem,
        hosts: host_rows,
        accounts,
    }))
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

pub(super) fn no_data_key() -> Response {
    message(
        StatusCode::NOT_IMPLEMENTED,
        "No data key",
        "Files are available once the pool's keys exist (cloude_pool init-keys).",
    )
}

/// A refused change as a page. Messages may name paths: the owner's own.
pub(super) fn refused(error: NamespaceError) -> Response {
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
        NamespaceError::NoMirrorTarget(_) => (
            StatusCode::CONFLICT,
            "No host would be a mirror target of it afterwards.".to_owned(),
        ),
        NamespaceError::HostNotFound(_) => (StatusCode::NOT_FOUND, format!("{error}.")),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_verification_names_its_gaps() {
        let account = |damaged, unverified, verified_at_ms| AccountShards {
            host: crate::hosts::HostId::new(1),
            account: crate::hosts::AccountId::new(1),
            stored: 3,
            unknown: 0,
            absent: 0,
            stored_bytes: 3,
            damaged,
            unverified,
            verified_at_ms,
            indexes: 1,
            available: true,
        };
        let (text, problem) = verification(&[account(0, 3, None)]);
        assert_eq!(
            (text.as_str(), problem),
            ("none yet since the upload", false)
        );
        let checked = [account(0, 0, Some(86_400_000)), account(0, 0, Some(0))];
        let (text, problem) = verification(&checked);
        assert_eq!(
            (text, problem),
            (format!("oldest check {}", utc_text(0)), false)
        );
        let (text, problem) = verification(&[account(2, 1, Some(0))]);
        assert!(text.contains("1 shards not checked yet"), "{text}");
        assert!(text.contains("2 shards are missing or damaged") && problem);
    }

    #[test]
    fn host_states_tell_complete_degraded_partial_and_missing_copies_apart() {
        assert_eq!(host_state(10, 10, 0), ("complete".to_owned(), false));
        assert_eq!(
            host_state(10, 10, 2),
            (
                "complete, 2 shards on unavailable accounts".to_owned(),
                true
            )
        );
        assert_eq!(host_state(7, 10, 0), ("partial".to_owned(), true));
        let (state, problem) = host_state(0, 10, 0);
        assert!(state.starts_with("no copy") && problem, "{state}");
        assert_eq!(excluded_state(0, true), ("not a target".to_owned(), false));
        assert!(excluded_state(3, true).0.contains("cleanup pending"));
        let (state, problem) = excluded_state(3, false);
        assert!(state.contains("still here") && problem, "{state}");
    }
}
