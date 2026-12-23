//! Host and account administration (M4-3, ADR 0012 section 15). Pages are
//! built from the descriptors of the compiled plugins: the core names no
//! provider. A plugin in the build creates no account and sends no
//! traffic. A new account is checked by its plugin's `validate` (no
//! network), stored in one transaction, and opened at once. Changed settings
//! are used only if the account opens with them.
//! "Check account" is the owner's explicit request and the only action
//! here that reaches an account's storage.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use askama::Template;
use axum::Extension;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use cloude_pool_backend::{AccountConfig, BackendPlugin, Field, FieldKind, FieldRole, Limit};

use super::guard::OwnerSession;
use super::html::render;
use super::{AppState, internal_error};
use crate::audit::AuditLog;
use crate::clock::utc_text;
use crate::hosts::{
    Account, AccountHealth, AccountId, HostId, Lifecycle, PluginConfig, Registry, RegistryError,
};
use crate::metadata::MetadataStore;
use crate::namespace::NamespacePath;
use crate::plugins::{PluginSet, Secret, check_settings, secret_field};
use crate::secrets::SecretVault;
use crate::storage::placement::{CapacityLedger, CapacityObservation};
use crate::storage::pool::{BackendSet, ReconfigureError};

/// What the host and account pages need: the registry, the capacity
/// ledger, and the plugins of this build.
#[derive(Clone)]
pub struct AccountAdmin {
    registry: Registry,
    ledger: CapacityLedger,
    plugins: Arc<PluginSet>,
    audit: AuditLog,
}

impl AccountAdmin {
    pub fn new(store: &MetadataStore, plugins: PluginSet) -> Self {
        Self {
            registry: Registry::new(store),
            ledger: CapacityLedger::new(store),
            plugins: Arc::new(plugins),
            audit: AuditLog::new(store),
        }
    }

    /// Lets the pages store credentials; needs the data key.
    pub fn with_secrets(mut self, vault: Arc<SecretVault>) -> Self {
        self.registry = self.registry.with_secrets(vault);
        self
    }

    pub(crate) fn registry(&self) -> &Registry {
        &self.registry
    }

    pub(super) fn plugins(&self) -> &PluginSet {
        &self.plugins
    }

    pub(super) fn audit(&self) -> &AuditLog {
        &self.audit
    }

    /// A compiled plugin enabled in this run.
    fn enabled(&self, id: &str) -> Option<&'static dyn BackendPlugin> {
        self.plugins.get(id).filter(|_| self.plugins.is_enabled(id))
    }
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

pub(super) fn see_host(host: HostId) -> Response {
    match HeaderValue::try_from(format!("/admin/hosts/{}", host.get())) {
        Ok(location) => (StatusCode::SEE_OTHER, [(header::LOCATION, location)]).into_response(),
        Err(e) => internal_error("account pages redirect", &e),
    }
}

/// Registry errors the owner can act on, as a page; others are internal.
pub(super) fn refused(error: &RegistryError) -> Response {
    let status = match error {
        RegistryError::HostNotFound(_) | RegistryError::AccountNotFound(_) => StatusCode::NOT_FOUND,
        RegistryError::InvalidLabel { .. }
        | RegistryError::InvalidRoot { .. }
        | RegistryError::InvalidLimit(_)
        | RegistryError::InvalidConfiguration(_)
        | RegistryError::InvalidPluginId { .. } => StatusCode::BAD_REQUEST,
        RegistryError::HostExists(_)
        | RegistryError::AccountExists(..)
        | RegistryError::RootOverlaps { .. }
        | RegistryError::StorageInUse { .. }
        | RegistryError::InvalidTransition { .. }
        | RegistryError::NoProviderAccount(_)
        | RegistryError::ProviderAccountChanged(_)
        | RegistryError::NoDataKey
        | RegistryError::ProviderAccountInUse { .. } => StatusCode::CONFLICT,
        _ => return internal_error("account pages", error),
    };
    message(status, "Not changed", &format!("{error}."))
}

struct PluginRow {
    id: &'static str,
    version: &'static str,
    name: &'static str,
    description: &'static str,
    hint: &'static str,
    enabled: bool,
}

struct HostLink {
    href: String,
    label: String,
    failure_domain: String,
    accounts: usize,
    created: String,
}

#[derive(Template)]
#[template(path = "hosts.html")]
struct HostsPage {
    title: &'static str,
    csrf: String,
    hosts: Vec<HostLink>,
    plugins: Vec<PluginRow>,
    /// The first enabled plugin's failure-domain hint.
    hint: &'static str,
}

/// `GET /admin/hosts`: every host, the plugins of this build, and the
/// form for a new host.
pub(super) async fn hosts(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
) -> Response {
    let admin = &state.accounts;
    let all = match admin.registry.hosts().await {
        Ok(hosts) => hosts,
        Err(e) => return internal_error("account pages", &e),
    };
    let mut hosts = Vec::with_capacity(all.len());
    for host in all {
        let accounts = match admin.registry.accounts(host.id).await {
            Ok(accounts) => accounts.len(),
            Err(e) => return internal_error("account pages", &e),
        };
        hosts.push(HostLink {
            href: format!("/admin/hosts/{}", host.id.get()),
            label: host.label,
            failure_domain: host.failure_domain,
            accounts,
            created: utc_text(host.created_at_ms),
        });
    }
    let plugins: Vec<PluginRow> = admin
        .plugins
        .iter()
        .map(|p| {
            let info = p.info();
            PluginRow {
                id: info.id,
                version: info.version,
                name: info.name,
                description: info.description,
                hint: info.failure_domain_hint,
                enabled: admin.plugins.is_enabled(info.id),
            }
        })
        .collect();
    let hint = plugins.iter().find(|p| p.enabled).map_or("", |p| p.hint);
    render(
        StatusCode::OK,
        &HostsPage {
            title: "Hosts",
            csrf: session.token.csrf_token().to_string(),
            hosts,
            plugins,
            hint,
        },
    )
}

#[derive(serde::Deserialize)]
pub(super) struct NewHost {
    label: String,
    failure_domain: String,
}

/// `POST /admin/hosts`. The host is no mirror target yet: its page offers
/// that (owner decision 3 of issue #21).
pub(super) async fn create_host(
    State(state): State<AppState>,
    Form(form): Form<NewHost>,
) -> Response {
    match state
        .accounts
        .registry
        .create_host(&form.label, &form.failure_domain)
        .await
    {
        Ok(host) => see_host(host.id),
        Err(e) => refused(&e),
    }
}

struct AccountRow {
    id: i64,
    label: String,
    plugin: String,
    plugin_problem: bool,
    storage: String,
    provider_account: String,
    layout: String,
    lifecycle: &'static str,
    availability: String,
    available: bool,
    capacity: String,
    settings_href: Option<String>,
    login_href: Option<String>,
    /// The pages for leaving the pool; nothing leaves without a data key.
    drain_href: Option<String>,
    lost_href: Option<String>,
    /// `Some(true)` offers "Disable", `Some(false)` "Enable".
    enabled: Option<bool>,
    can_check: bool,
}

struct AddLink {
    href: String,
    name: &'static str,
}

#[derive(Template)]
#[template(path = "host.html")]
struct HostPage {
    id: i64,
    title: String,
    csrf: String,
    failure_domain: String,
    created: String,
    accounts: Vec<AccountRow>,
    add: Vec<AddLink>,
    /// Whether the root targets the host; `None` without a data key.
    root_target: Option<bool>,
    /// No data key: no account is opened in this run.
    no_run: bool,
}

fn limit_text(limit: Limit) -> String {
    match limit {
        Limit::Finite(n) => n.to_string(),
        Limit::Unlimited => "unlimited".to_owned(),
        _ => "unknown".to_owned(),
    }
}

fn capacity_text(observation: Option<&CapacityObservation>) -> String {
    match observation {
        Some(c) => format!(
            "{} of {} bytes, {} of {} objects, largest object {}; checked {}",
            c.bytes.used,
            limit_text(c.bytes.limit),
            c.objects.used,
            limit_text(c.objects.limit),
            limit_text(c.max_object_bytes),
            utc_text(c.observed_at_ms),
        ),
        None => "not checked yet: no data until it is".to_owned(),
    }
}

/// Whether `account` is opened in this run and may get data, in words.
/// `run` is `None` while no data key exists and nothing is opened.
fn availability(account: &Account, run: Option<&BackendSet>, unconfirmed: bool) -> (String, bool) {
    if account.lifecycle == Lifecycle::Removed {
        return ("removed".to_owned(), false);
    }
    let Some(run) = run else {
        return (
            "not opened: no data key yet (cloude_pool init-keys)".to_owned(),
            false,
        );
    };
    if run.get(account.id).is_some() {
        if let Some(h) = run.health().and_then(|h| h.status(account.id))
            && !h.writable()
        {
            return (health_text(&h), false);
        }
        if unconfirmed {
            return (
                "opened; no data until its provider account is confirmed by a check".to_owned(),
                false,
            );
        }
        return ("opened in this run".to_owned(), true);
    }
    match run.unavailable().get(&account.id) {
        Some(reason) => (format!("unavailable: {reason}"), false),
        None => ("not opened yet; check the account".to_owned(), false),
    }
}

/// Why an opened account is not fully usable.
fn health_text(h: &AccountHealth) -> String {
    let mut parts: Vec<String> = h.problem().into_iter().collect();
    if let Some(since) = h.out_since_ms {
        parts.push(format!("since {}", utc_text(since)));
    }
    if let Some(next) = h.next_probe_at_ms {
        parts.push(format!("next try {}", utc_text(next)));
    }
    if h.full {
        parts.push("full: no new data".to_owned());
    }
    parts.join("; ")
}

fn account_row(
    admin: &AccountAdmin,
    account: Account,
    run: Option<&BackendSet>,
    capacity: Option<&CapacityObservation>,
) -> AccountRow {
    let plugin_id = account.backend.plugin_id().to_owned();
    let compiled = admin.plugins.get(&plugin_id);
    let (plugin, plugin_problem) = match compiled {
        Some(p) if admin.plugins.is_enabled(&plugin_id) => {
            (format!("{plugin_id} {}", p.info().version), false)
        }
        Some(_) => (format!("{plugin_id} (disabled in this run)"), true),
        None => (format!("{plugin_id} (not in this build)"), true),
    };
    let needs_confirmation = compiled.is_some_and(|p| p.info().provider_account);
    let (storage, provider_account, layout, unconfirmed) = match account.backend.config() {
        Ok(PluginConfig::Stored(c)) => {
            let provider = match (&c.provider_account, needs_confirmation) {
                (Some(confirmed), _) => confirmed.clone(),
                (None, true) => "not confirmed".to_owned(),
                (None, false) if compiled.is_some() => "not needed".to_owned(),
                (None, false) => "not confirmed".to_owned(),
            };
            let unconfirmed = needs_confirmation && c.provider_account.is_none();
            (
                c.storage_identity,
                provider,
                c.layout.to_string(),
                unconfirmed,
            )
        }
        Ok(PluginConfig::Missing) => (
            "configuration missing".to_owned(),
            String::new(),
            String::new(),
            false,
        ),
        Ok(PluginConfig::Invalid(reason)) => (
            format!("configuration invalid: {reason}"),
            String::new(),
            String::new(),
            false,
        ),
        Err(e) => (e.to_string(), String::new(), String::new(), false),
    };
    let (mut availability, mut available) = availability(&account, run, unconfirmed);
    let undurable = |vault: &Arc<SecretVault>| vault.is_undurable(account.id);
    if admin.registry.secrets().is_some_and(undurable) {
        available = false;
        availability
            .push_str("; its new credential could not be stored: log in again before a restart");
    }
    let enabled = match account.lifecycle {
        Lifecycle::Active => Some(true),
        Lifecycle::Disabled => Some(false),
        _ => None,
    };
    AccountRow {
        id: account.id.get(),
        label: account.label,
        plugin,
        plugin_problem,
        storage,
        provider_account,
        layout,
        lifecycle: account.lifecycle.as_str(),
        availability,
        available,
        capacity: capacity_text(capacity),
        enabled,
        settings_href: (admin.enabled(&plugin_id).is_some() && enabled.is_some())
            .then(|| format!("/admin/accounts/{}/settings", account.id.get())),
        login_href: (run.is_some()
            && enabled.is_some()
            && admin
                .enabled(&plugin_id)
                .is_some_and(|p| secret_field(p.info().fields).is_some()))
        .then(|| format!("/admin/accounts/{}/login", account.id.get())),
        drain_href: (run.is_some() && account.lifecycle != Lifecycle::Removed)
            .then(|| format!("/admin/accounts/{}/drain", account.id.get())),
        lost_href: (run.is_some()
            && !matches!(
                account.lifecycle,
                Lifecycle::Removed | Lifecycle::DeclaredLost
            ))
        .then(|| format!("/admin/accounts/{}/lost", account.id.get())),
        can_check: run.is_some() && admin.enabled(&plugin_id).is_some() && enabled.is_some(),
    }
}

/// `GET /admin/hosts/{id}`: a host's accounts and how to add one.
pub(super) async fn host(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Path(id): Path<i64>,
) -> Response {
    let admin = &state.accounts;
    let id = HostId::new(id);
    let host = match admin.registry.host(id).await {
        Ok(host) => host,
        Err(e) => return refused(&e),
    };
    let (accounts, candidates) = match (
        admin.registry.accounts(id).await,
        admin.ledger.candidates(id, &HashSet::new()).await,
    ) {
        (Ok(accounts), Ok(candidates)) => (accounts, candidates),
        (Err(e), _) => return internal_error("account pages", &e),
        (_, Err(e)) => return internal_error("account pages", &e),
    };
    let capacity: HashMap<AccountId, CapacityObservation> = candidates
        .into_iter()
        .filter_map(|c| Some((c.account, c.capacity?)))
        .collect();
    let run = state.dav.as_ref().map(|dav| dav.pool().backends().clone());
    let root_target = match state.dav.as_ref() {
        Some(dav) => match dav.namespace().mirror_targets(&NamespacePath::root()).await {
            Ok(targets) => Some(targets.contains(&id)),
            Err(e) => return internal_error("account pages", &e),
        },
        None => None,
    };
    let accounts = accounts
        .into_iter()
        .map(|a| {
            let observed = capacity.get(&a.id);
            account_row(admin, a, run.as_ref(), observed)
        })
        .collect();
    let add = admin
        .plugins
        .iter()
        .filter(|p| admin.plugins.is_enabled(p.info().id))
        .map(|p| AddLink {
            href: format!("/admin/hosts/{}/add/{}", id.get(), p.info().id),
            name: p.info().name,
        })
        .collect();
    render(
        StatusCode::OK,
        &HostPage {
            id: id.get(),
            root_target,
            title: host.label,
            csrf: session.token.csrf_token().to_string(),
            failure_domain: host.failure_domain,
            created: utc_text(host.created_at_ms),
            accounts,
            add,
            no_run: run.is_none(),
        },
    )
}

/// One descriptor field as a form input.
struct FieldView {
    /// Form name: the field key under `f.`, apart from the page's own.
    name: String,
    label: &'static str,
    help: &'static str,
    required: bool,
    location: bool,
    numeric: bool,
    /// A password input that never shows a value.
    secret: bool,
    /// A choice among these; a text input when empty.
    options: Vec<&'static str>,
    value: String,
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "account_form.html")]
struct AccountForm {
    title: String,
    csrf: String,
    action: String,
    host_href: String,
    description: &'static str,
    label: String,
    label_error: Option<String>,
    fields: Vec<FieldView>,
    /// Errors not tied to one field.
    errors: Vec<String>,
    /// An existing account, whose label stays.
    editing: bool,
    button: &'static str,
    note: &'static str,
}

const FIELD_PREFIX: &str = "f.";
const LABEL: &str = "account_label";

fn field_view(field: &Field, values: &AccountConfig, errors: &[(String, String)]) -> FieldView {
    let (numeric, options) = match field.kind {
        FieldKind::Integer { .. } => (true, Vec::new()),
        FieldKind::Bool => (false, vec!["true", "false"]),
        FieldKind::Choice(choices) => (false, choices.to_vec()),
        _ => (false, Vec::new()),
    };
    FieldView {
        name: format!("{FIELD_PREFIX}{}", field.key),
        label: field.label,
        help: field.help,
        required: field.required,
        location: field.role == FieldRole::Location,
        numeric,
        secret: field.kind == FieldKind::Secret,
        options,
        value: values.get(field.key).unwrap_or_default().to_owned(),
        error: errors
            .iter()
            .find(|(key, _)| key == field.key)
            .map(|(_, m)| m.clone()),
    }
}

struct FormState<'a> {
    host: HostId,
    plugin: &'static dyn BackendPlugin,
    label: &'a str,
    values: &'a AccountConfig,
    label_error: Option<String>,
    /// Field errors by key; an unknown key becomes a general error.
    errors: Vec<(String, String)>,
}

fn account_form(status: StatusCode, csrf: String, form: FormState<'_>) -> Response {
    let info = form.plugin.info();
    let fields: Vec<FieldView> = info
        .fields
        .iter()
        .map(|f| field_view(f, form.values, &form.errors))
        .collect();
    let errors = form
        .errors
        .iter()
        .filter(|(key, _)| !info.fields.iter().any(|f| f.key == key))
        .map(|(key, m)| format!("{key}: {m}"))
        .collect();
    render(
        status,
        &AccountForm {
            title: format!("New {} account", info.name),
            csrf,
            action: format!("/admin/hosts/{}/add/{}", form.host.get(), info.id),
            host_href: format!("/admin/hosts/{}", form.host.get()),
            description: info.description,
            label: form.label.to_owned(),
            label_error: form.label_error,
            fields,
            errors,
            editing: false,
            button: "Add account",
            note: "Checked without contacting the account, then stored and opened. Check \
                   the account afterwards: it gets no data before.",
        },
    )
}

/// Splits a submitted form into the label and the plugin's fields.
fn entered(
    plugin: &'static dyn BackendPlugin,
    form: Vec<(String, String)>,
) -> (String, AccountConfig) {
    let secret = secret_field(plugin.info().fields).map(|f| f.key);
    let mut label = String::new();
    let mut values = AccountConfig::new();
    for (key, value) in form {
        if key == LABEL {
            label = value;
        } else if let Some(key) = key.strip_prefix(FIELD_PREFIX) {
            values = if secret == Some(key) {
                values.with_secret(key, Secret::new(value))
            } else {
                values.with(key, value)
            };
        }
    }
    (label, values)
}

fn settings_form(
    status: StatusCode,
    csrf: String,
    account: &Account,
    plugin: &'static dyn BackendPlugin,
    values: &AccountConfig,
    errors: &[(String, String)],
) -> Response {
    let info = plugin.info();
    let settings = || {
        info.fields
            .iter()
            .filter(|f| f.role == FieldRole::Setting && f.kind != FieldKind::Secret)
    };
    render(
        status,
        &AccountForm {
            title: format!("Settings of {}", account.label),
            csrf,
            action: format!("/admin/accounts/{}/settings", account.id.get()),
            host_href: format!("/admin/hosts/{}", account.host_id.get()),
            description: "",
            label: account.label.clone(),
            label_error: None,
            fields: settings().map(|f| field_view(f, values, errors)).collect(),
            errors: errors
                .iter()
                .filter(|(key, _)| !settings().any(|f| f.key == key))
                .map(|(_, m)| m.clone())
                .collect(),
            editing: true,
            button: "Save settings",
            note: "Used at once, if the account opens with them; transfers that are running \
                   finish with the old ones. Check the account afterwards to record new limits.",
        },
    )
}

/// The account `id` and its enabled plugin, or the answer that says why not.
async fn editable(
    admin: &AccountAdmin,
    id: i64,
) -> Result<(Account, &'static dyn BackendPlugin), Response> {
    let account = admin
        .registry
        .account(AccountId::new(id))
        .await
        .map_err(|e| refused(&e))?;
    match admin.enabled(account.backend.plugin_id()) {
        Some(plugin) => Ok((account, plugin)),
        None => Err(no_plugin()),
    }
}

/// `GET /admin/accounts/{id}/settings`.
pub(super) async fn settings(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Path(id): Path<i64>,
) -> Response {
    let (account, plugin) = match editable(&state.accounts, id).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let values = match account.backend.config() {
        Ok(PluginConfig::Stored(c)) => c
            .settings
            .iter()
            .fold(AccountConfig::new(), |v, (key, value)| v.with(key, value)),
        // Damaged settings are entered anew.
        Ok(_) => AccountConfig::new(),
        Err(e) => return refused(&e),
    };
    let csrf = session.token.csrf_token().to_string();
    settings_form(StatusCode::OK, csrf, &account, plugin, &values, &[])
}

/// `POST /admin/accounts/{id}/settings`: opens the account with the new
/// settings, and stores and uses them only if that works. Running
/// operations finish on the backend they started with.
pub(super) async fn save_settings(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Path(id): Path<i64>,
    Form(form): Form<Vec<(String, String)>>,
) -> Response {
    let admin = &state.accounts;
    let (account, plugin) = match editable(admin, id).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let (_, values) = entered(plugin, form);
    let errors = match check_settings(plugin.info().fields, &values) {
        Ok(settings) => {
            let result = match &state.dav {
                Some(dav) => {
                    let set = dav.pool().backends();
                    set.reconfigure(&admin.registry, &admin.plugins, account.id, &settings)
                        .await
                }
                // Nothing is opened without a data key.
                None => admin
                    .registry
                    .update_settings(account.id, &settings)
                    .await
                    .map_err(ReconfigureError::Registry),
            };
            match result {
                Ok(()) => {
                    nudge(&state);
                    return see_host(account.host_id);
                }
                Err(ReconfigureError::Registry(e)) => return refused(&e),
                Err(e) => vec![(String::new(), format!("Not changed: {e}."))],
            }
        }
        Err(errors) => errors.into_iter().map(|e| (e.key, e.message)).collect(),
    };
    let csrf = session.token.csrf_token().to_string();
    let status = StatusCode::BAD_REQUEST;
    settings_form(status, csrf, &account, plugin, &values, &errors)
}

fn login_form(
    status: StatusCode,
    csrf: String,
    account: &Account,
    field: &Field,
    error: Option<String>,
) -> Response {
    render(
        status,
        &AccountForm {
            title: format!("Log in to {}", account.label),
            csrf,
            action: format!("/admin/accounts/{}/login", account.id.get()),
            host_href: format!("/admin/hosts/{}", account.host_id.get()),
            description: "",
            label: account.label.clone(),
            label_error: None,
            fields: vec![field_view(field, &AccountConfig::new(), &[])],
            errors: error.into_iter().collect(),
            editing: true,
            button: "Log in",
            note: "The credential is tried first. It is stored, encrypted, only if it works \
                   and belongs to the same provider account as before.",
        },
    )
}

/// `GET /admin/accounts/{id}/login`.
pub(super) async fn login(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Path(id): Path<i64>,
) -> Response {
    let (account, plugin) = match editable(&state.accounts, id).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let Some(field) = secret_field(plugin.info().fields) else {
        return no_login();
    };
    let csrf = session.token.csrf_token().to_string();
    login_form(StatusCode::OK, csrf, &account, field, None)
}

/// `POST /admin/accounts/{id}/login`: tries the credential against the
/// provider, and stores and uses it only if it reaches the same account.
pub(super) async fn save_login(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Path(id): Path<i64>,
    Form(form): Form<Vec<(String, String)>>,
) -> Response {
    let admin = &state.accounts;
    let (account, plugin) = match editable(admin, id).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let Some(field) = secret_field(plugin.info().fields) else {
        return no_login();
    };
    let Some(dav) = &state.dav else {
        return refused(&RegistryError::NoDataKey);
    };
    let (_, values) = entered(plugin, form);
    let error = match values.secret(field.key) {
        None => format!("{}: required", field.label),
        Some(secret) => {
            let set = dav.pool().backends();
            let result = set
                .reauthenticate(&admin.registry, &admin.plugins, account.id, secret.clone())
                .await;
            match result {
                Ok(()) => {
                    // Its answer shows on the host's page.
                    if let Some(health) = set.health() {
                        let _ = health.check(account.id).await;
                    }
                    nudge(&state);
                    return see_host(account.host_id);
                }
                Err(ReconfigureError::Registry(
                    e @ (RegistryError::Backend(_)
                    | RegistryError::NoProviderAccount(_)
                    | RegistryError::ProviderAccountChanged(_)
                    | RegistryError::ProviderAccountInUse { .. }),
                )) => format!("Not stored: {e}."),
                Err(ReconfigureError::Registry(e)) => return refused(&e),
                Err(e) => format!("{e}."),
            }
        }
    };
    let csrf = session.token.csrf_token().to_string();
    let status = StatusCode::BAD_REQUEST;
    login_form(status, csrf, &account, field, Some(error))
}

fn no_login() -> Response {
    message(
        StatusCode::NOT_FOUND,
        "No login",
        "Accounts of this plugin have no credential.",
    )
}

/// An account may take data now that jobs waited for.
pub(super) fn nudge(state: &AppState) {
    if let Some(mirrors) = &state.mirrors {
        mirrors.nudge();
    }
}

fn no_plugin() -> Response {
    message(
        StatusCode::NOT_FOUND,
        "No such plugin",
        "No plugin with this id is compiled in and enabled in this run.",
    )
}

/// `GET /admin/hosts/{id}/add/{plugin}`: the plugin's fields as a form.
pub(super) async fn new_account(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Path((host, plugin)): Path<(i64, String)>,
) -> Response {
    let admin = &state.accounts;
    let host = HostId::new(host);
    if let Err(e) = admin.registry.host(host).await {
        return refused(&e);
    }
    let Some(plugin) = admin.enabled(&plugin) else {
        return no_plugin();
    };
    let form = FormState {
        host,
        plugin,
        label: "",
        values: &AccountConfig::new(),
        label_error: None,
        errors: Vec::new(),
    };
    account_form(StatusCode::OK, session.token.csrf_token().to_string(), form)
}

/// `POST /admin/hosts/{id}/add/{plugin}`: validates and stores the
/// account, and opens it. A refused form comes back
/// with the values entered and an error at each field.
pub(super) async fn add_account(
    State(state): State<AppState>,
    Extension(session): Extension<OwnerSession>,
    Path((host, plugin)): Path<(i64, String)>,
    Form(form): Form<Vec<(String, String)>>,
) -> Response {
    let admin = &state.accounts;
    let host = HostId::new(host);
    let Some(plugin) = admin.enabled(&plugin) else {
        return no_plugin();
    };
    let (label, values) = entered(plugin, form);
    let result = admin
        .registry
        .add_account(host, &label, plugin, &values)
        .await;
    let error = match result {
        Ok(account) => {
            // The page says why if it does not open.
            if let Some(dav) = &state.dav
                && let Err(e) = dav
                    .pool()
                    .backends()
                    .activate(&admin.registry, &admin.plugins, account.id)
                    .await
            {
                return refused(&e);
            }
            return see_host(host);
        }
        Err(e) => e,
    };
    let mut form = FormState {
        host,
        plugin,
        label: &label,
        values: &values,
        label_error: None,
        errors: Vec::new(),
    };
    let status = match error {
        RegistryError::InvalidConfiguration(errors) => {
            form.errors = errors.into_iter().map(|e| (e.key, e.message)).collect();
            StatusCode::BAD_REQUEST
        }
        RegistryError::InvalidLabel { reason, .. } => {
            form.label_error = Some(reason.to_owned());
            StatusCode::BAD_REQUEST
        }
        RegistryError::AccountExists(..) => {
            form.label_error = Some("this host already has an account with this label".into());
            StatusCode::CONFLICT
        }
        e @ (RegistryError::InvalidRoot { .. }
        | RegistryError::RootOverlaps { .. }
        | RegistryError::StorageInUse { .. }
        | RegistryError::InvalidLimit(_)) => {
            form.errors = vec![(String::new(), e.to_string())];
            StatusCode::CONFLICT
        }
        e => return refused(&e),
    };
    account_form(status, session.token.csrf_token().to_string(), form)
}

/// `POST /admin/accounts/{id}/enable` and `.../disable`. Lifecycle is the
/// one thing editable for an account of a missing plugin.
pub(super) async fn set_enabled(
    State(state): State<AppState>,
    Path((id, action)): Path<(i64, String)>,
) -> Response {
    let enabled = match action.as_str() {
        "enable" => true,
        "disable" => false,
        _ => return message(StatusCode::NOT_FOUND, "Not found", "No such action."),
    };
    match state
        .accounts
        .registry
        .set_account_enabled(AccountId::new(id), enabled)
        .await
    {
        Ok(account) => see_host(account.host_id),
        Err(e) => refused(&e),
    }
}

/// `POST /admin/accounts/{id}/check`: asks the account's opened backend
/// for its quota and, where its plugin needs one, its provider account,
/// and records both. An account that did not open before is opened first.
pub(super) async fn check(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    let admin = &state.accounts;
    let account = match admin.registry.account(AccountId::new(id)).await {
        Ok(account) => account,
        Err(e) => return refused(&e),
    };
    let Some(dav) = &state.dav else {
        return message(
            StatusCode::CONFLICT,
            "Not checked",
            "No account is opened before the data key exists.",
        );
    };
    let set = dav.pool().backends();
    match set
        .activate(&admin.registry, &admin.plugins, account.id)
        .await
    {
        Ok(Ok(())) => {}
        Ok(Err(reason)) => {
            let text = format!("The account is unavailable: {reason}.");
            return message(StatusCode::CONFLICT, "Not checked", &text);
        }
        Err(e) => return refused(&e),
    }
    let Some(backend) = set.get(account.id) else {
        return internal_error("account check", &"the account was closed meanwhile");
    };
    // Asks the account even while its next probe is still to come.
    if let Some(health) = set.health()
        && let Some(Err(e)) = health.check(account.id).await
    {
        let text = format!("The account did not answer: {e}.");
        return message(StatusCode::BAD_GATEWAY, "Check failed", &text);
    }
    let quota = match backend.quota().await {
        Ok(quota) => quota,
        Err(e) => {
            let text = format!("The account did not answer: {e}.");
            return message(StatusCode::BAD_GATEWAY, "Check failed", &text);
        }
    };
    if let Err(e) = admin
        .ledger
        .record(account.id, &quota, &backend.capabilities())
        .await
    {
        return internal_error("account check", &e);
    }
    let plugin = admin.plugins.get(account.backend.plugin_id());
    if plugin.is_some_and(|p| p.info().provider_account)
        && let Err(e) = admin
            .registry
            .confirm_provider_account(account.id, backend.as_ref())
            .await
    {
        return refused(&e);
    }
    nudge(&state);
    see_host(account.host_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_are_never_shown_as_unlimited_when_unknown() {
        assert_eq!(limit_text(Limit::Unknown), "unknown");
        assert_eq!(limit_text(Limit::Finite(5)), "5");
        assert_eq!(limit_text(Limit::Unlimited), "unlimited");
        assert!(capacity_text(None).starts_with("not checked yet"));
    }
}
