//! The cloude_pool command line, reusable by deployments (ADR 0012 section
//! 8): the core's own binary is `cli::run(PluginSet::builtin())`, and a
//! deployment with hoster plugins adds them to the set first.
//!
//! `serve` runs the HTTPS service (M2-2) until interrupted. The default
//! command validates its configuration, takes the exclusive state-directory
//! lock, opens the metadata store (applying migrations), reports its state,
//! and exits.
//! `plugins` lists what this build can open and what the accounts use.
//! `init-keys` creates the pool's data key and prints the recovery key once;
//! `add-local-account` adds a local folder as a simulated storage account;
//! `restore` rebuilds an empty state directory from backups, reading the
//! recovery key from standard input.
//!
//! This module writes to standard output and error; its output is checked
//! by running the binary (`tests/auth.rs`, `tests/http_tls.rs`).

use std::io::{BufRead, IsTerminal, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use crate::auth::{Auth, AuthError, AuthPolicy, Password};
use crate::backup::{open_local_backup_dir, restore};
use crate::clock::{SystemWallClock, WallClock};
use crate::config::{Config, ReadConnections};
use crate::hosts::Backend;
use crate::http::tls::{CertOrigin, TlsSource};
use crate::keys::{KeyError, Keyring, RecoveryKey};
use crate::metadata::MetadataStore;
use crate::plugins::PluginSet;
use crate::state::StateLock;
use zeroize::Zeroizing;

/// Prints a line of the running server. `println!` would panic when the
/// output is a closed pipe; that must not stop the server.
macro_rules! say {
    ($stream:ident, $($line:tt)*) => {{
        let _ = writeln!(std::io::$stream(), $($line)*);
    }};
}

/// One line of the server's log: level, area, and message.
macro_rules! event {
    ($level:ident, $area:literal, $($message:tt)*) => {
        crate::log::write(crate::log::Level::$level, $area, &format_args!($($message)*))
    };
}

const USAGE: &str = "\
usage: cloude_pool --state-dir <ABSOLUTE_DIR> [--read-connections <1-64>]
       cloude_pool serve --state-dir <ABSOLUTE_DIR> [--listen <IP:PORT>]
                 [--tls-cert <PEM> --tls-key <PEM>] [--tls-name <NAME>]...
                 [--plugins <ID>[,<ID>]...]
           (HTTPS only; default listen 127.0.0.1:8443. Without --tls-cert a
           self-signed certificate is generated in the state directory for
           localhost, 127.0.0.1, ::1, the listen address, and each --tls-name.
           --plugins enables only these plugins of this build; accounts of the
           others are unavailable. Without it all are enabled)
       cloude_pool plugins [--state-dir <ABSOLUTE_DIR>] [--plugins <ID>[,<ID>]...]
           (lists the plugins of this build; with --state-dir also the plugins
           its accounts use, and whether `serve` with the same --plugins could
           open them. Stop `serve` first)
       cloude_pool init-keys --state-dir <ABSOLUTE_DIR>
       cloude_pool init-owner --state-dir <ABSOLUTE_DIR> --username <NAME>
       cloude_pool reset-password --state-dir <ABSOLUTE_DIR>
           (passwords are read without echo from the terminal, or as two
           lines from standard input; reset ends every session and device)
       cloude_pool add-local-account --state-dir <ABSOLUTE_DIR> --host <LABEL>
                 --account <LABEL> --root <ABSOLUTE_DIR> --quota-bytes <N>
                 [--max-objects <N>] [--max-object-bytes <N>]
           (a local folder as a simulated account with these limits;
           defaults 1000000 objects of at most 1073741824 bytes. The host is
           created on first use; it stores files once it has 5 accounts,
           small files from 3. Stop `serve` first; it reads accounts at start)
       cloude_pool restore --state-dir <ABSOLUTE_DIR> --from <DIR> [--from <DIR>]...
           (each DIR is a backup directory or the root of a localdisk account
           that receives backups; the recovery key is read from standard input)";

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Help,
    Version,
    Run {
        state_dir: String,
        read: u32,
    },
    Serve(ServeArgs),
    InitKeys {
        state_dir: String,
    },
    InitOwner {
        state_dir: String,
        username: String,
    },
    ResetPassword {
        state_dir: String,
    },
    Restore {
        state_dir: String,
        sources: Vec<String>,
    },
    AddLocalAccount(AccountArgs),
    Plugins {
        state_dir: Option<String>,
        enabled: Option<Vec<String>>,
    },
}

#[derive(Debug, PartialEq, Eq)]
struct AccountArgs {
    state_dir: String,
    host: String,
    account: String,
    root: PathBuf,
    quota_bytes: u64,
    max_objects: u64,
    max_object_bytes: u64,
}

const DEFAULT_MAX_OBJECTS: u64 = 1_000_000;
const DEFAULT_MAX_OBJECT_BYTES: u64 = 1 << 30;

#[derive(Debug, PartialEq, Eq)]
struct ServeArgs {
    state_dir: String,
    read: u32,
    listen: SocketAddr,
    tls: TlsSource,
    /// `--plugins`; `None` enables every compiled plugin.
    enabled: Option<Vec<String>>,
}

const DEFAULT_LISTEN: &str = "127.0.0.1:8443";

fn number(flag: &str, value: &str) -> Result<u64, String> {
    value
        .parse::<u64>()
        .map_err(|_| format!("{flag} expects a number, got {value:?}"))
}

fn parse_args(args: &[String]) -> Result<Command, String> {
    if let [flag] = args {
        match flag.as_str() {
            "--help" | "-h" => return Ok(Command::Help),
            "--version" | "-V" => return Ok(Command::Version),
            _ => {}
        }
    }
    let (sub, args) = match args.split_first() {
        Some((first, rest)) if !first.starts_with('-') => (Some(first.as_str()), rest),
        _ => (None, args),
    };
    let mut state_dir = None;
    let mut read = None;
    let mut sources = Vec::new();
    let mut username = None;
    let mut listen = None;
    let mut tls_cert = None;
    let mut tls_key = None;
    let mut tls_names = Vec::new();
    let mut host = None;
    let mut account = None;
    let mut root = None;
    let mut quota_bytes = None;
    let mut max_objects = None;
    let mut max_object_bytes = None;
    let mut enabled = None;
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        let value = rest
            .next()
            .ok_or_else(|| format!("missing value for {flag}"))?;
        match (sub, flag.as_str()) {
            (_, "--state-dir") if state_dir.is_none() => state_dir = Some(value.clone()),
            (None | Some("serve"), "--read-connections") if read.is_none() => {
                read = Some(
                    value
                        .parse::<u32>()
                        .map_err(|_| format!("{flag} expects a number, got {value:?}"))?,
                );
            }
            (Some("restore"), "--from") => sources.push(value.clone()),
            (Some("serve"), "--listen") if listen.is_none() => {
                listen = Some(
                    value
                        .parse::<SocketAddr>()
                        .map_err(|_| format!("{flag} expects IP:PORT, got {value:?}"))?,
                );
            }
            (Some("serve"), "--tls-cert") if tls_cert.is_none() => {
                tls_cert = Some(PathBuf::from(value));
            }
            (Some("serve"), "--tls-key") if tls_key.is_none() => {
                tls_key = Some(PathBuf::from(value));
            }
            (Some("serve" | "plugins"), "--plugins") if enabled.is_none() => {
                enabled = Some(value.split(',').map(str::to_owned).collect());
            }
            (Some("serve"), "--tls-name") => tls_names.push(value.clone()),
            (Some("init-owner"), "--username") if username.is_none() => {
                username = Some(value.clone());
            }
            (Some("add-local-account"), "--host") if host.is_none() => host = Some(value.clone()),
            (Some("add-local-account"), "--account") if account.is_none() => {
                account = Some(value.clone());
            }
            (Some("add-local-account"), "--root") if root.is_none() => {
                root = Some(PathBuf::from(value));
            }
            (Some("add-local-account"), "--quota-bytes") if quota_bytes.is_none() => {
                quota_bytes = Some(number(flag, value)?);
            }
            (Some("add-local-account"), "--max-objects") if max_objects.is_none() => {
                max_objects = Some(number(flag, value)?);
            }
            (Some("add-local-account"), "--max-object-bytes") if max_object_bytes.is_none() => {
                max_object_bytes = Some(number(flag, value)?);
            }
            _ => return Err(format!("unexpected argument {flag:?}")),
        }
    }
    if sub == Some("plugins") {
        return Ok(Command::Plugins { state_dir, enabled });
    }
    let state_dir = state_dir.ok_or("--state-dir is required")?;
    match sub {
        None => Ok(Command::Run {
            state_dir,
            read: read.unwrap_or(ReadConnections::DEFAULT.get()),
        }),
        Some("serve") => {
            let listen = match listen {
                Some(listen) => listen,
                None => DEFAULT_LISTEN
                    .parse()
                    .map_err(|_| "invalid default listen address")?,
            };
            let tls = match (tls_cert, tls_key) {
                (Some(cert), Some(key)) if tls_names.is_empty() => TlsSource::Files { cert, key },
                (Some(_), Some(_)) => {
                    return Err("--tls-name applies only to a generated certificate".into());
                }
                (None, None) => {
                    let mut names = vec!["localhost".into(), "127.0.0.1".into(), "::1".into()];
                    if !listen.ip().is_unspecified() {
                        names.push(listen.ip().to_string());
                    }
                    names.extend(tls_names);
                    TlsSource::Generated { names }
                }
                _ => return Err("--tls-cert and --tls-key go together".into()),
            };
            Ok(Command::Serve(ServeArgs {
                state_dir,
                read: read.unwrap_or(ReadConnections::DEFAULT.get()),
                listen,
                tls,
                enabled,
            }))
        }
        Some("init-keys") => Ok(Command::InitKeys { state_dir }),
        Some("init-owner") => Ok(Command::InitOwner {
            state_dir,
            username: username.ok_or("init-owner needs --username")?,
        }),
        Some("reset-password") => Ok(Command::ResetPassword { state_dir }),
        Some("restore") if sources.is_empty() => Err("restore needs at least one --from".into()),
        Some("restore") => Ok(Command::Restore { state_dir, sources }),
        Some("add-local-account") => Ok(Command::AddLocalAccount(AccountArgs {
            state_dir,
            host: host.ok_or("add-local-account needs --host")?,
            account: account.ok_or("add-local-account needs --account")?,
            root: root.ok_or("add-local-account needs --root")?,
            quota_bytes: quota_bytes.ok_or("add-local-account needs --quota-bytes")?,
            max_objects: max_objects.unwrap_or(DEFAULT_MAX_OBJECTS),
            max_object_bytes: max_object_bytes.unwrap_or(DEFAULT_MAX_OBJECT_BYTES),
        })),
        Some(other) => Err(format!("unknown command {other:?}")),
    }
}

/// Runs the command line of this process with `plugins`.
pub fn run(plugins: PluginSet) -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    run_args(plugins, &args)
}

/// Runs one command line (without the program name) with `plugins`. A
/// plugin set with an invalid or duplicate id, and a `--plugins` id that is
/// not compiled, are refused before any state is touched, exit status 2.
pub fn run_args(mut plugins: PluginSet, args: &[String]) -> ExitCode {
    if let Err(errors) = plugins.check() {
        for error in errors {
            eprintln!("error: {error}");
        }
        eprintln!("error: this build's plugin set is invalid; nothing was started");
        return ExitCode::from(2);
    }
    let command = match parse_args(args) {
        Ok(Command::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(Command::Version) => {
            println!("cloude_pool {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Ok(command) => command,
        Err(message) => {
            eprintln!("error: {message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    if let Command::Serve(ServeArgs {
        enabled: Some(ids), ..
    })
    | Command::Plugins {
        enabled: Some(ids), ..
    } = &command
        && let Err(error) = plugins.enable_only(ids)
    {
        eprintln!("error: --plugins: {error}");
        return ExitCode::from(2);
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("error: starting the async runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(execute(command, &plugins));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn execute(command: Command, plugins: &PluginSet) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        Command::Run { state_dir, read } => report_state(state_dir, read).await,
        Command::Serve(args) => serve(args, plugins).await,
        Command::InitKeys { state_dir } => init_keys(state_dir).await,
        Command::InitOwner {
            state_dir,
            username,
        } => init_owner(state_dir, username).await,
        Command::ResetPassword { state_dir } => reset_password(state_dir).await,
        Command::Restore { state_dir, sources } => restore_from(state_dir, sources).await,
        Command::AddLocalAccount(args) => add_local_account(args).await,
        Command::Plugins { state_dir, .. } => list_plugins(state_dir, plugins).await,
        Command::Help | Command::Version => Ok(()),
    }
}

async fn report_state(state_dir: String, read: u32) -> Result<(), Box<dyn std::error::Error>> {
    let config = Config::new(state_dir)?.with_read_connections(ReadConnections::new(read)?);
    let lock = StateLock::acquire(&config)?;
    let store = MetadataStore::open(lock, config.read_connections()).await?;
    let report = async {
        println!("cloude_pool {}", env!("CARGO_PKG_VERSION"));
        println!("state directory: {}", store.state_dir().display());
        println!("metadata database: {}", store.path().display());
        println!(
            "connections: {} read, 1 write",
            store.read_connections().get()
        );
        println!("linked SQLite: {}", store.sqlite_version().await?);
        println!("schema version: {}", store.schema_version().await?);
        Ok::<(), crate::metadata::MetadataError>(())
    }
    .await;
    store.close().await;
    Ok(report?)
}

/// Adds a local folder as an account of a host, creating the host on first
/// use, and records its capacity for placement.
async fn add_local_account(args: AccountArgs) -> Result<(), Box<dyn std::error::Error>> {
    use crate::hosts::{LocalDiskConfig, Registry};
    use crate::storage::placement::CapacityLedger;
    let config = Config::new(args.state_dir)?;
    let lock = StateLock::acquire(&config)?;
    let store = MetadataStore::open(lock, config.read_connections()).await?;
    let result = async {
        let registry = Registry::new(&store);
        let existing = registry
            .hosts()
            .await?
            .into_iter()
            .find(|h| h.label == args.host);
        let (host, created) = match existing {
            Some(host) => (host, false),
            None => (registry.create_host(&args.host, &args.host).await?, true),
        };
        let mut disk_config = LocalDiskConfig::new(&args.root);
        disk_config.quota_bytes = Some(args.quota_bytes);
        disk_config.max_objects = Some(args.max_objects);
        disk_config.max_object_bytes = Some(args.max_object_bytes);
        let account = registry
            .add_localdisk_account(host.id, &args.account, disk_config)
            .await?;
        let disk = registry.open_localdisk(&account).await?;
        CapacityLedger::new(&store)
            .record(account.id, &disk.quota().await?, &disk.capabilities())
            .await?;
        let count = registry.accounts(host.id).await?.len();
        println!(
            "host {:?} ({}): added account {:?}; the host has {count} account{}",
            host.label,
            if created { "new" } else { "existing" },
            account.label,
            if count == 1 { "" } else { "s" },
        );
        if count < 5 {
            println!("a host stores files once it has 5 accounts, small files from 3");
        }
        if created {
            println!(
                "nothing is stored on a new host until it is a mirror target: \
                 confirm the offer on its page under /admin/hosts"
            );
        }
        Ok::<(), Box<dyn std::error::Error>>(())
    }
    .await;
    store.close().await;
    result
}

/// Lists the compiled plugins and, for a state directory, the plugins its
/// accounts use. Opens no account.
async fn list_plugins(
    state_dir: Option<String>,
    plugins: &PluginSet,
) -> Result<(), Box<dyn std::error::Error>> {
    let status = |id: &str| match (plugins.get(id).is_some(), plugins.is_enabled(id)) {
        (false, _) => "not in this build",
        (true, true) => "enabled",
        (true, false) => "disabled",
    };
    for plugin in plugins.iter() {
        let info = plugin.info();
        println!(
            "plugin {} version {} layout {} ({}): {}",
            info.id,
            info.version,
            info.layout,
            status(info.id),
            info.name
        );
        for field in info.fields {
            println!(
                "  {} ({:?}, {:?}{}): {}",
                field.key,
                field.role,
                field.kind,
                if field.required { ", required" } else { "" },
                field.label
            );
        }
    }
    let Some(state_dir) = state_dir else {
        return Ok(());
    };
    let config = Config::new(state_dir)?;
    let lock = StateLock::acquire(&config)?;
    let store = MetadataStore::open(lock, config.read_connections()).await?;
    let used = async {
        let registry = crate::hosts::Registry::new(&store);
        let mut used = std::collections::BTreeMap::<String, u64>::new();
        for host in registry.hosts().await? {
            for account in registry.accounts(host.id).await? {
                *used
                    .entry(account.backend.plugin_id().to_owned())
                    .or_default() += 1;
            }
        }
        Ok::<_, crate::hosts::RegistryError>(used)
    }
    .await;
    store.close().await;
    for (id, count) in used? {
        println!("accounts of {id}: {count} ({})", status(&id));
    }
    Ok(())
}

async fn serve(args: ServeArgs, plugins: &PluginSet) -> Result<(), Box<dyn std::error::Error>> {
    let config =
        Config::new(args.state_dir)?.with_read_connections(ReadConnections::new(args.read)?);
    let lock = StateLock::acquire(&config)?;
    let store = MetadataStore::open(lock, config.read_connections()).await?;
    let result = serve_store(&store, args.listen, &args.tls, plugins).await;
    store.close().await;
    result
}

async fn serve_store(
    store: &MetadataStore,
    listen: SocketAddr,
    tls: &TlsSource,
    plugins: &PluginSet,
) -> Result<(), Box<dyn std::error::Error>> {
    let clock = Arc::new(SystemWallClock);
    let auth = Auth::new(store, clock.clone(), AuthPolicy::default())?;
    if auth.owner().await?.is_none() {
        return Err("no owner exists yet; run `cloude_pool init-owner` first".into());
    }
    let mut accounts = crate::http::AccountAdmin::new(store, plugins.clone());
    let (content, backups) = match open_dav(store, clock.clone(), plugins).await? {
        Some((dav, backups, mirrors, vault)) => {
            accounts = accounts.with_secrets(vault);
            (Some((dav, Arc::new(mirrors))), Some(backups))
        }
        None => (None, None),
    };
    let now = clock.unix_ms().ok_or("the system clock is unavailable")?;
    let loaded = crate::http::tls::load(tls, store.state_dir(), now)?;
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let local = listener.local_addr()?;
    match &loaded.origin {
        CertOrigin::Files => say!(stdout, "certificate: owner-provided PEM files"),
        CertOrigin::Generated { cert_path, created } => say!(
            stdout,
            "certificate: {} self-signed {}",
            if *created { "new" } else { "existing" },
            cert_path.display()
        ),
    }
    say!(stdout, "certificate SHA-256: {}", loaded.fingerprint);
    say!(stdout, "listening on https://{local}/");
    let limiter = crate::http::LoginLimiter::new(
        crate::http::LoginLimits::default(),
        Arc::new(crate::clock::SystemClock::new()),
    );
    let cleanup = content.as_ref().map(|(dav, _)| dav.cleanup());
    let daemon = backups.clone().map(|b| backup_daemon(b, clock.clone()));
    let mirror = content
        .as_ref()
        .map(|(_, mirrors)| mirror_daemon(Arc::clone(mirrors), clock.clone()));
    let scrub = content
        .as_ref()
        .map(|(_, mirrors)| upkeep_daemon(Arc::clone(mirrors), clock.clone()));
    let health = content.as_ref().and_then(|(dav, mirrors)| {
        let health = dav.pool().backends().health()?;
        Some(health_daemon(
            health,
            dav.shared_pool(),
            Arc::clone(mirrors),
            accounts.registry().clone(),
            plugins.clone(),
            clock.clone(),
        ))
    });
    let app = crate::http::router(auth, clock, limiter, accounts, content, backups);
    let server = crate::http::server::serve(
        listener,
        loaded.config,
        app,
        crate::http::server::Limits::default(),
        shutdown_signal(),
    );
    // The cleanup, the backup daemon, and the mirror worker end with the
    // server; the next start finishes their work (an interrupted checkpoint
    // is marked failed and cleaned up by `Backups::open`; an interrupted
    // mirror job is queued again by `Mirrors::open`).
    let background = async move {
        tokio::join!(
            async {
                match cleanup {
                    Some(cleanup) => cleanup.await,
                    None => std::future::pending().await,
                }
            },
            async {
                match daemon {
                    Some(daemon) => daemon.await,
                    None => std::future::pending().await,
                }
            },
            async {
                match mirror {
                    Some(mirror) => mirror.await,
                    None => std::future::pending().await,
                }
            },
            async {
                match scrub {
                    Some(scrub) => scrub.await,
                    None => std::future::pending().await,
                }
            },
            async {
                match health {
                    Some(health) => health.await,
                    None => std::future::pending().await,
                }
            },
        );
    };
    tokio::select! {
        biased;
        () = server => {}
        () = background => {}
    }
    say!(stdout, "stopped");
    Ok(())
}

/// How often the backup daemon looks at its schedule.
const BACKUP_TICK: std::time::Duration = std::time::Duration::from_secs(60);

/// Runs backups when the schedule says so or the owner asks, one at a
/// time, and reports each run. Never ends.
async fn backup_daemon(backups: crate::backup::BackupHandle, clock: Arc<SystemWallClock>) {
    loop {
        backups.wait(BACKUP_TICK).await;
        let Some(now) = clock.unix_ms() else {
            event!(Error, "backup", "the system clock is unavailable");
            continue;
        };
        match backups.step(now).await {
            Ok(Some(run)) => {
                event!(
                    Info,
                    "backup",
                    "{:?}: {}",
                    run.trigger,
                    run.outcome.as_str()
                );
                for line in run.detail.lines() {
                    event!(Warn, "backup", "failed for {line}");
                }
            }
            Ok(None) => {}
            Err(e) => event!(Error, "backup", "{e}"),
        }
    }
}

/// How often the next shards are verified and space is reclaimed.
const UPKEEP_TICK: std::time::Duration = std::time::Duration::from_secs(60);

/// Verifies stored shards at the owner's pace, reclaims the space of deleted
/// files, and reports both. Never ends.
async fn upkeep_daemon(mirrors: Arc<crate::mirrors::Mirrors>, clock: Arc<SystemWallClock>) {
    let mut held = false;
    loop {
        tokio::time::sleep(UPKEEP_TICK).await;
        let Some(now) = clock.unix_ms() else {
            event!(Error, "verification", "the system clock is unavailable");
            continue;
        };
        match mirrors.scrub(now).await {
            Ok((found, repairs)) if found.missing + found.invalid + repairs > 0 => event!(
                Warn,
                "verification",
                "{} shards missing, {} invalid; {repairs} repairs queued",
                found.missing,
                found.invalid
            ),
            Ok(_) => {}
            Err(e) => event!(Error, "verification", "{e}"),
        }
        match mirrors.reclaim(now).await {
            Ok(done) if done.held => {
                if !held {
                    event!(
                        Warn,
                        "cleanup",
                        "waits for the owner's approval after the restore"
                    );
                }
                held = true;
            }
            Ok(done) => {
                held = false;
                if done.deleted + done.orphans_found + done.orphans_deleted > 0 {
                    event!(
                        Info,
                        "cleanup",
                        "{} objects deleted, {} orphans found, {} orphans deleted",
                        done.deleted,
                        done.orphans_found,
                        done.orphans_deleted
                    );
                }
            }
            Err(e) => event!(Error, "cleanup", "{e}"),
        }
    }
}

/// How often accounts that failed to open are tried again.
const REOPEN_TICK: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// Probes accounts that are out when their delay has passed. When some are
/// back, resumes the cleanup and the mirror jobs that waited for them.
/// Every [`REOPEN_TICK`] it also tries accounts that failed to open. After
/// each round it brings the incidents up to date and reports new alerts.
/// Never ends.
async fn health_daemon(
    health: Arc<crate::hosts::Health>,
    pool: Arc<crate::storage::pool::Pool>,
    mirrors: Arc<crate::mirrors::Mirrors>,
    registry: crate::hosts::Registry,
    plugins: PluginSet,
    clock: Arc<SystemWallClock>,
) {
    let mut reopened_at = tokio::time::Instant::now();
    loop {
        let mut back = health.probe_due().await.recovered;
        if reopened_at.elapsed() >= REOPEN_TICK {
            reopened_at = tokio::time::Instant::now();
            match pool.backends().reopen_failed(&registry, &plugins).await {
                Ok(opened) => back.extend(opened),
                Err(e) => event!(Error, "accounts", "{e}"),
            }
        }
        if !back.is_empty() {
            let ids: Vec<i64> = back.iter().map(|id| id.get()).collect();
            event!(Info, "accounts", "available again: {ids:?}");
            if let Err(e) = pool.cleanup_abandoned().await {
                event!(Error, "cleanup", "{e}");
            }
            mirrors.nudge();
        }
        if let Some(now) = clock.unix_ms() {
            match mirrors.update_incidents(now).await {
                Ok(alerts) => {
                    for i in alerts {
                        let account = i.account.map(|(_, label)| format!(" / {label}"));
                        event!(
                            Warn,
                            "outage",
                            "{}{} since {}: {}",
                            i.host_label,
                            account.unwrap_or_default(),
                            crate::clock::utc_text(i.since_ms),
                            i.problem
                        );
                    }
                }
                Err(e) => event!(Error, "incidents", "{e}"),
            }
        }
        health.wait().await;
    }
}

/// How often the mirror worker reconciles without being nudged.
const MIRROR_TICK: std::time::Duration = std::time::Duration::from_secs(60);

/// Reconciles mirror policy and runs mirror jobs, first at once and then
/// every [`MIRROR_TICK`], reporting what each step did. Never ends.
async fn mirror_daemon(mirrors: Arc<crate::mirrors::Mirrors>, clock: Arc<SystemWallClock>) {
    loop {
        match clock.unix_ms() {
            None => event!(Error, "mirrors", "the system clock is unavailable"),
            Some(now) => match mirrors.step(now).await {
                Ok(report) if report.is_empty() => {}
                Ok(report) => event!(
                    Info,
                    "mirrors",
                    "{} queued, {} done, {} blocked, {} stopped, {} obsolete",
                    report.queued,
                    report.done,
                    report.blocked,
                    report.stopped,
                    report.obsolete
                ),
                Err(e) => event!(Error, "mirrors", "{e}"),
            },
        }
        mirrors.wait(MIRROR_TICK).await;
    }
}

/// The WebDAV service over the content pool, the backup service, and the
/// mirror jobs, or
/// `None` (with a notice) while no data key exists. Recovery from the
/// previous run happens here.
async fn open_dav(
    store: &MetadataStore,
    clock: Arc<SystemWallClock>,
    plugins: &PluginSet,
) -> Result<
    Option<(
        crate::http::dav::Dav,
        crate::backup::BackupHandle,
        crate::mirrors::Mirrors,
        Arc<crate::secrets::SecretVault>,
    )>,
    Box<dyn std::error::Error>,
> {
    use crate::hosts::{Health, HealthOptions};
    use crate::storage::pool::{BackendSet, Pool, PoolOptions};
    let keys = match Keyring::new(store).load().await {
        Ok(keys) => keys,
        Err(KeyError::NotInitialized) => {
            event!(
                Warn,
                "webdav",
                "unavailable until `cloude_pool init-keys` has run"
            );
            return Ok(None);
        }
        Err(e) => return Err(e.into()),
    };
    let vault = Arc::new(crate::secrets::SecretVault::open(store, &keys).await?);
    let registry = crate::hosts::Registry::new(store).with_secrets(Arc::clone(&vault));
    let mut backends = BackendSet::open(&registry, plugins).await?;
    let health = Health::load(
        store,
        Arc::new(crate::clock::SystemClock::new()),
        clock.clone(),
        HealthOptions::default(),
    )
    .await?;
    backends.monitor(&registry, health).await?;
    for (id, reason) in backends.unavailable() {
        let account = registry.account(id).await?;
        let host = registry.host(account.host_id).await?;
        event!(
            Warn,
            "accounts",
            "account {:?} of host {:?} is unavailable: {reason}",
            account.label,
            host.label
        );
    }
    let unconfirmed = backends
        .unconfirmed(&mut *store.reader().acquire().await?)
        .await?;
    for id in unconfirmed {
        let account = registry.account(id).await?;
        let host = registry.host(account.host_id).await?;
        event!(
            Warn,
            "accounts",
            "account {:?} of host {:?} gets no data until its provider account is confirmed",
            account.label,
            host.label
        );
    }
    let (backups, cleanup) = crate::backup::Backups::open(
        store,
        keys.clone(),
        backends.clone(),
        crate::backup::BackupOptions::default(),
    )
    .await?;
    event!(Info, "backup", "opened; cleanup: {cleanup:?}");
    let (pool, report) =
        Pool::open_with_clock(store, keys, backends, PoolOptions::default(), clock.clone()).await?;
    event!(Info, "webdav", "pool opened; recovery: {report:?}");
    let dav =
        crate::http::dav::Dav::new(store, pool, clock, crate::http::dav::DavOptions::default());
    let mirrors = crate::mirrors::Mirrors::open(store, dav.shared_pool()).await?;
    event!(Info, "mirrors", "opened");
    Ok(Some((
        dav,
        crate::backup::BackupHandle::new(backups),
        mirrors,
        vault,
    )))
}

/// Completes on Ctrl-C, or on SIGTERM where it exists. A signal source
/// that cannot be installed is reported and never fires: the server does
/// not stop on its own account.
async fn shutdown_signal() {
    async fn ctrl_c() {
        if let Err(error) = tokio::signal::ctrl_c().await {
            event!(Warn, "server", "Ctrl-C handler unavailable: {error}");
            std::future::pending::<()>().await;
        }
    }
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    () = ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(error) => {
                event!(Warn, "server", "SIGTERM handler unavailable: {error}");
                ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    ctrl_c().await;
}

/// Reads a new password twice: hidden from the terminal, or as two lines of
/// standard input when it is not a terminal (scripts, tests).
fn read_new_password() -> Result<Password, Box<dyn std::error::Error>> {
    let (first, second) = if std::io::stdin().is_terminal() {
        (
            Zeroizing::new(rpassword::prompt_password("New owner password: ")?),
            Zeroizing::new(rpassword::prompt_password("Repeat password: ")?),
        )
    } else {
        let mut lines = std::io::stdin().lock();
        let mut read = || -> std::io::Result<Zeroizing<String>> {
            let mut line = Zeroizing::new(String::new());
            lines.read_line(&mut line)?;
            let trimmed = Zeroizing::new(line.trim_end_matches(['\r', '\n']).to_owned());
            Ok(trimmed)
        };
        (read()?, read()?)
    };
    if *first != *second {
        return Err("the passwords differ".into());
    }
    Ok(Password::new(&first)?)
}

async fn open_auth(state_dir: String) -> Result<(MetadataStore, Auth), Box<dyn std::error::Error>> {
    let config = Config::new(state_dir)?;
    let lock = StateLock::acquire(&config)?;
    let store = MetadataStore::open(lock, config.read_connections()).await?;
    let auth = Auth::new(&store, Arc::new(SystemWallClock), AuthPolicy::default())?;
    Ok((store, auth))
}

async fn init_owner(state_dir: String, username: String) -> Result<(), Box<dyn std::error::Error>> {
    let (store, auth) = open_auth(state_dir).await?;
    let result = async {
        if auth.owner().await?.is_some() {
            return Err(AuthError::AlreadyInitialized.into());
        }
        let password = read_new_password()?;
        auth.create_owner(&username, &password).await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    }
    .await;
    store.close().await;
    result?;
    println!("owner {username:?} created");
    Ok(())
}

async fn reset_password(state_dir: String) -> Result<(), Box<dyn std::error::Error>> {
    let (store, auth) = open_auth(state_dir).await?;
    let result = async {
        if auth.owner().await?.is_none() {
            return Err(AuthError::NotInitialized.into());
        }
        let password = read_new_password()?;
        Ok::<_, Box<dyn std::error::Error>>(auth.reset_password(&password).await?)
    }
    .await;
    store.close().await;
    let report = result?;
    println!(
        "password changed; ended {} sessions and {} device credentials",
        report.sessions_revoked, report.devices_revoked
    );
    Ok(())
}

async fn init_keys(state_dir: String) -> Result<(), Box<dyn std::error::Error>> {
    let config = Config::new(state_dir)?;
    let lock = StateLock::acquire(&config)?;
    let store = MetadataStore::open(lock, config.read_connections()).await?;
    let show = |recovery: &RecoveryKey| {
        say!(
            stderr,
            "Recovery key (shown once, stored nowhere). Write it down and keep it \
             offline; without it, backups cannot be restored:"
        );
        let mut out = std::io::stdout();
        writeln!(out, "{}", recovery.to_text().as_str())?;
        out.flush()
    };
    let result = Keyring::new(&store).initialize_showing(show).await;
    store.close().await;
    result?;
    Ok(())
}

async fn restore_from(
    state_dir: String,
    sources: Vec<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let config = Config::new(state_dir)?;
    let lock = StateLock::acquire(&config)?;
    let mut backends: Vec<Arc<dyn Backend>> = Vec::new();
    for source in &sources {
        backends.push(open_local_backup_dir(source.as_ref()).await?);
    }
    eprintln!("Recovery key:");
    let mut line = zeroize::Zeroizing::new(String::new());
    std::io::stdin().lock().read_line(&mut line)?;
    let recovery = RecoveryKey::parse(line.trim())?;
    let (store, report) = restore(lock, config.read_connections(), &recovery, &backends).await?;
    store.close().await;
    for (seq, reason) in &report.skipped {
        eprintln!("skipped checkpoint {seq}: {reason}");
    }
    for (i, reason) in &report.unreadable_sources {
        eprintln!("source {} unreadable: {reason}", i + 1);
    }
    println!(
        "restored checkpoint {} (newest seen: {})",
        report.checkpoint, report.highest_seen
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_flags_and_defaults() {
        assert_eq!(parse_args(&args(&["--help"])), Ok(Command::Help));
        assert_eq!(parse_args(&args(&["-V"])), Ok(Command::Version));
        assert_eq!(
            parse_args(&args(&["--state-dir", "/s"])),
            Ok(Command::Run {
                state_dir: "/s".into(),
                read: ReadConnections::DEFAULT.get(),
            })
        );
        assert_eq!(
            parse_args(&args(&["--read-connections", "8", "--state-dir", "/s"])),
            Ok(Command::Run {
                state_dir: "/s".into(),
                read: 8,
            })
        );
    }

    #[test]
    fn parses_key_and_restore_commands() {
        assert_eq!(
            parse_args(&args(&["init-keys", "--state-dir", "/s"])),
            Ok(Command::InitKeys {
                state_dir: "/s".into()
            })
        );
        assert_eq!(
            parse_args(&args(&[
                "restore",
                "--from",
                "/b",
                "--state-dir",
                "/s",
                "--from",
                "/r",
            ])),
            Ok(Command::Restore {
                state_dir: "/s".into(),
                sources: vec!["/b".into(), "/r".into()],
            })
        );
    }

    #[test]
    fn parses_add_local_account() {
        let base = [
            "add-local-account",
            "--state-dir",
            "/s",
            "--host",
            "home",
            "--account",
            "a1",
            "--root",
            "/r/a1",
            "--quota-bytes",
            "5000",
        ];
        let expected = |max_objects, max_object_bytes| {
            Ok(Command::AddLocalAccount(AccountArgs {
                state_dir: "/s".into(),
                host: "home".into(),
                account: "a1".into(),
                root: PathBuf::from("/r/a1"),
                quota_bytes: 5000,
                max_objects,
                max_object_bytes,
            }))
        };
        assert_eq!(parse_args(&args(&base)), expected(1_000_000, 1_073_741_824));
        let mut limited = base.to_vec();
        limited.extend(["--max-object-bytes", "64", "--max-objects", "7"]);
        assert_eq!(parse_args(&args(&limited)), expected(7, 64));
        for missing in ["--host", "--account", "--root", "--quota-bytes"] {
            let i = base.iter().position(|a| *a == missing).unwrap();
            let mut partial = base.to_vec();
            partial.drain(i..i + 2);
            assert!(parse_args(&args(&partial)).is_err(), "without {missing}");
        }
    }

    #[test]
    fn parses_owner_commands() {
        assert_eq!(
            parse_args(&args(&[
                "init-owner",
                "--username",
                "me",
                "--state-dir",
                "/s"
            ])),
            Ok(Command::InitOwner {
                state_dir: "/s".into(),
                username: "me".into()
            })
        );
        assert_eq!(
            parse_args(&args(&["reset-password", "--state-dir", "/s"])),
            Ok(Command::ResetPassword {
                state_dir: "/s".into()
            })
        );
    }

    #[test]
    fn parses_serve() {
        let generated = |names: &[&str]| TlsSource::Generated {
            names: names.iter().map(|s| s.to_string()).collect(),
        };
        assert_eq!(
            parse_args(&args(&["serve", "--state-dir", "/s"])),
            Ok(Command::Serve(ServeArgs {
                state_dir: "/s".into(),
                read: ReadConnections::DEFAULT.get(),
                listen: "127.0.0.1:8443".parse().unwrap(),
                tls: generated(&["localhost", "127.0.0.1", "::1", "127.0.0.1"]),
                enabled: None,
            }))
        );
        assert_eq!(
            parse_args(&args(&[
                "serve",
                "--state-dir",
                "/s",
                "--listen",
                "0.0.0.0:443",
                "--tls-name",
                "nas.home.arpa",
            ])),
            Ok(Command::Serve(ServeArgs {
                state_dir: "/s".into(),
                read: ReadConnections::DEFAULT.get(),
                listen: "0.0.0.0:443".parse().unwrap(),
                tls: generated(&["localhost", "127.0.0.1", "::1", "nas.home.arpa"]),
                enabled: None,
            }))
        );
        assert_eq!(
            parse_args(&args(&[
                "serve",
                "--state-dir",
                "/s",
                "--tls-key",
                "/k.pem",
                "--tls-cert",
                "/c.pem",
                "--read-connections",
                "2",
            ])),
            Ok(Command::Serve(ServeArgs {
                state_dir: "/s".into(),
                read: 2,
                listen: "127.0.0.1:8443".parse().unwrap(),
                tls: TlsSource::Files {
                    cert: "/c.pem".into(),
                    key: "/k.pem".into()
                },
                enabled: None,
            }))
        );
    }

    #[test]
    fn parses_plugin_lists() {
        let ids = || Some(vec!["localdisk".to_owned(), "a.b".to_owned()]);
        let parsed = parse_args(&args(&[
            "serve",
            "--state-dir",
            "/s",
            "--plugins",
            "localdisk,a.b",
        ]));
        assert!(matches!(parsed, Ok(Command::Serve(a)) if a.enabled == ids()));
        assert_eq!(
            parse_args(&args(&["plugins"])),
            Ok(Command::Plugins {
                state_dir: None,
                enabled: None
            })
        );
        assert_eq!(
            parse_args(&args(&[
                "plugins",
                "--plugins",
                "localdisk,a.b",
                "--state-dir",
                "/s"
            ])),
            Ok(Command::Plugins {
                state_dir: Some("/s".into()),
                enabled: ids()
            })
        );
    }

    #[test]
    fn rejects_bad_arguments() {
        for bad in [
            &[][..],
            &["--state-dir"][..],
            &["--read-connections", "4"][..],
            &["--state-dir", "/s", "--read-connections", "many"][..],
            &["--state-dir", "/s", "--state-dir", "/t"][..],
            &["--state-dir", "/s", "--bogus", "1"][..],
            // There is no writer setting: always exactly one writer.
            &["--state-dir", "/s", "--write-connections", "2"][..],
            &["init-keys"][..],
            &["init-keys", "--state-dir", "/s", "--read-connections", "2"][..],
            &["init-keys", "--state-dir", "/s", "--from", "/b"][..],
            &["init-keys", "--state-dir", "/s", "--host", "h"][..],
            &["serve", "--state-dir", "/s", "--root", "/r"][..],
            &[
                "add-local-account",
                "--state-dir",
                "/s",
                "--host",
                "h",
                "--account",
                "a",
                "--root",
                "/r",
                "--quota-bytes",
                "lots",
            ][..],
            &["restore", "--state-dir", "/s"][..],
            &["restore", "--from", "/b"][..],
            &["restore", "--state-dir", "/s", "--from"][..],
            &["restore", "--state-dir", "/s", "--from-dir", "/b"][..],
            &["--state-dir", "/s", "--from", "/b"][..],
            &[
                "--state-dir",
                "/s",
                "--read-connections",
                "2",
                "--read-connections",
                "3",
            ][..],
            &["frobnicate", "--state-dir", "/s"][..],
            &["--state-dir", "/s", "--plugins", "localdisk"][..],
            &["init-keys", "--state-dir", "/s", "--plugins", "localdisk"][..],
            &["plugins", "--plugins"][..],
            &["plugins", "--plugins", "a.b", "--plugins", "c.d"][..],
            &["plugins", "--listen", "127.0.0.1:1"][..],
            &["serve", "--state-dir", "/s", "--listen", "localhost:8443"][..],
            &["serve", "--state-dir", "/s", "--listen", "8443"][..],
            &["serve", "--state-dir", "/s", "--tls-cert", "/c.pem"][..],
            &["serve", "--state-dir", "/s", "--tls-key", "/k.pem"][..],
            &[
                "serve",
                "--state-dir",
                "/s",
                "--tls-cert",
                "/c.pem",
                "--tls-key",
                "/k.pem",
                "--tls-name",
                "x",
            ][..],
            &["--state-dir", "/s", "--listen", "127.0.0.1:1"][..],
            &["init-keys", "--state-dir", "/s", "--tls-name", "x"][..],
            &["init-owner", "--state-dir", "/s"][..],
            &[
                "init-owner",
                "--state-dir",
                "/s",
                "--username",
                "a",
                "--username",
                "b",
            ][..],
            &["reset-password", "--state-dir", "/s", "--username", "a"][..],
            // Passwords are never accepted as arguments.
            &[
                "init-owner",
                "--state-dir",
                "/s",
                "--username",
                "a",
                "--password",
                "x",
            ][..],
        ] {
            assert!(parse_args(&args(bad)).is_err(), "{bad:?}");
        }
    }
}
