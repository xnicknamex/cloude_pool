//! What an operator writes is `plugins()` and the last line of `main`. The
//! `fill` and `show` commands are the test's: they use the library to store
//! a file on accounts of both plugins, and to print what is there.

use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use cloude_pool::config::{Config, ReadConnections};
use cloude_pool::hosts::Registry;
use cloude_pool::keys::Keyring;
use cloude_pool::metadata::MetadataStore;
use cloude_pool::mirrors::Mirrors;
use cloude_pool::namespace::{Actor, CommitPrecondition, MirrorChoice, Namespace, NamespacePath};
use cloude_pool::plugins::{AccountConfig, BackendPlugin, PluginSet};
use cloude_pool::state::StateLock;
use cloude_pool::storage::placement::CapacityLedger;
use cloude_pool::storage::pool::{BackendSet, Pool, PoolOptions};

fn plugins() -> PluginSet {
    let mut plugins = PluginSet::builtin();
    plugins.add(&example_a::PLUGIN);
    plugins.add(&example_b::PLUGIN); // plugin-b
    plugins
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["fill", state, roots] => block_on(fill(state, Path::new(roots))),
        ["show", state] => block_on(show(state)),
        _ => cloude_pool::cli::run(plugins()),
    }
}

fn block_on(work: impl Future<Output = ()>) -> ExitCode {
    tokio::runtime::Runtime::new().unwrap().block_on(work);
    ExitCode::SUCCESS
}

const PATH: &str = "/kept.txt";

async fn open(state: &str) -> MetadataStore {
    let lock = StateLock::acquire(&Config::new(state).unwrap()).unwrap();
    MetadataStore::open(lock, ReadConnections::default())
        .await
        .unwrap()
}

async fn pool(store: &MetadataStore) -> Pool {
    let backends = BackendSet::open(&Registry::new(store), &plugins())
        .await
        .unwrap();
    let keys = Keyring::new(store).load().await.unwrap();
    let (pool, _) = Pool::open(store, keys, backends, PoolOptions::default())
        .await
        .unwrap();
    pool
}

async fn fill(state: &str, roots: &Path) {
    let store = open(state).await;
    let registry = Registry::new(&store);
    let namespace = Namespace::new(&store);
    let root = NamespacePath::parse("/").unwrap();
    let all: Vec<&dyn BackendPlugin> = vec![
        &example_a::PLUGIN,
        &example_b::PLUGIN, // plugin-b
    ];
    let mut hosts = Vec::new();
    for plugin in all {
        let id = plugin.info().id;
        let host = registry.create_host(id, id).await.unwrap().id;
        for i in 0..5 {
            let folder = roots.join(format!("{id}-{i}"));
            std::fs::create_dir(&folder).unwrap();
            let config = AccountConfig::new().with("root", folder.to_str().unwrap());
            registry
                .add_plugin_account(host, &format!("{id}-{i}"), plugin, &config)
                .await
                .unwrap();
        }
        namespace
            .set_mirror_choice(&root, host, Some(MirrorChoice::Include), &Actor::system())
            .await
            .unwrap();
        hosts.push(host);
    }
    // More than one stripe's worth of small file: 3+2 on five accounts.
    let bytes = content();
    let pool = pool(&store).await;
    // "Check account" on the host's page does this.
    let ledger = CapacityLedger::new(&store);
    for &host in &hosts {
        for account in registry.accounts(host).await.unwrap() {
            let backend = pool.backends().get(account.id).unwrap();
            let quota = backend.quota().await.unwrap();
            ledger
                .record(account.id, &quota, &backend.capabilities())
                .await
                .unwrap();
        }
    }
    let staged = pool
        .write(&hosts, bytes.len() as u64, &mut bytes.as_slice())
        .await
        .unwrap();
    let path = NamespacePath::parse(PATH).unwrap();
    pool.commit(staged.version, &path, CommitPrecondition::Any)
        .await
        .unwrap();
    store.close().await;
}

fn content() -> Vec<u8> {
    (0..3_000_000u32).map(|i| (i % 251) as u8).collect()
}

/// Works like `serve` for one round of mirror jobs, verification, and
/// reclaiming, then prints every account and its shards, and the jobs.
async fn show(state: &str) {
    let store = open(state).await;
    let registry = Registry::new(&store);
    let pool = Arc::new(pool(&store).await);
    let mirrors = Mirrors::open(&store, Arc::clone(&pool)).await.unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let now = i64::try_from(now.as_millis()).unwrap();
    mirrors.step(now).await.unwrap();
    mirrors.scrub(now).await.unwrap();
    mirrors.reclaim(now).await.unwrap();

    let away = pool.backends().unavailable();
    let figures = mirrors.figures().await.unwrap().accounts;
    for host in registry.hosts().await.unwrap() {
        for account in registry.accounts(host.id).await.unwrap() {
            let f = figures.iter().find(|f| f.account == account.id).unwrap();
            println!(
                "account {} {} {:?}: {} objects, {} bytes, {} damaged; {}",
                account.id.get(),
                account.label,
                account.lifecycle,
                f.objects,
                f.bytes,
                f.damaged,
                away.get(&account.id)
                    .map_or("open".to_owned(), ToString::to_string)
            );
        }
    }
    println!("jobs: {}", mirrors.jobs(100).await.unwrap().len());
    let mut out = Vec::new();
    let path = NamespacePath::parse(PATH).unwrap();
    let len = content().len() as u64;
    match pool.read_path(&path, 0..len, &mut out).await {
        Ok(_) => println!("content: {}", if out == content() { "same" } else { "WRONG" }),
        Err(e) => println!("content: {e}"),
    }
    drop((mirrors, pool));
    store.close().await;
}
