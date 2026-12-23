//! A deployment of the core with plugins from other projects (M7-5; ADR 0012
//! sections 9 and 19): built by Cargo from `tests/composition/`, one plugin
//! used by path and one from a `file://` git repository. Only the fetch of that
//! repository runs without `--offline`. Builds the core again, so it is
//! run on its own:
//! `cargo test --locked --test composition -- --ignored --nocapture`

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const CORE: &str = env!("CARGO_MANIFEST_DIR");

/// A path as TOML and URLs take it on Windows too.
fn slashes(path: &Path) -> String {
    path.to_str().unwrap().replace('\\', "/")
}

/// Every file of the core with its content, without build output.
fn core_files() -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut folders = vec![PathBuf::from(CORE)];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            let name = entry.file_name();
            if kind.is_dir() && name != "target" && name != ".git" {
                folders.push(entry.path());
            } else if kind.is_file() {
                files.insert(entry.path(), std::fs::read(entry.path()).unwrap());
            }
        }
    }
    files
}

struct Projects {
    dir: tempfile::TempDir,
    git_url: String,
    git_rev: String,
}

fn text(out: &Output) -> String {
    let both = [out.stdout.as_slice(), out.stderr.as_slice()].concat();
    String::from_utf8_lossy(&both).into_owned()
}

fn ok(out: Output) -> String {
    let text = text(&out);
    assert!(out.status.success(), "{text}");
    text
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=test", "-c", "user.email=test@invalid"])
        .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .args(args)
        .output()
        .unwrap();
    ok(out)
}

/// Copies `tests/composition/<from>` to `to`, filling in the `@...@` words
/// and dropping lines that end in `without`.
fn instantiate(from: &str, to: &Path, words: &[(&str, &str)], without: Option<&str>) {
    let from = Path::new(CORE).join("tests/composition").join(from);
    std::fs::create_dir_all(to.join("src")).unwrap();
    for entry in ["Cargo.toml.in", "deny.toml.in", "src/lib.rs", "src/main.rs"] {
        let Ok(mut text) = std::fs::read_to_string(from.join(entry)) else {
            continue;
        };
        for (word, value) in words {
            text = text.replace(word, value);
        }
        if let Some(without) = without {
            text = text
                .lines()
                .filter(|line| !line.ends_with(without))
                .flat_map(|line| [line, "\n"])
                .collect();
        }
        std::fs::write(to.join(entry.trim_end_matches(".in")), text).unwrap();
    }
    let toolchain = "rust-toolchain.toml";
    std::fs::copy(Path::new(CORE).join(toolchain), to.join(toolchain)).unwrap();
    // The versions the core was tested with.
    std::fs::copy(Path::new(CORE).join("Cargo.lock"), to.join("Cargo.lock")).unwrap();
}

/// Makes `dir` a git repository; returns its URL and commit.
fn publish(dir: &Path) -> (String, String) {
    git(dir, &["init", "-q"]);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "all"]);
    let rev = git(dir, &["rev-parse", "HEAD"]).trim().to_owned();
    let path = slashes(dir);
    (format!("file:///{}", path.trim_start_matches('/')), rev)
}

impl Projects {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let core = slashes(Path::new(CORE));
        for (x, id) in [("a", "example.a"), ("b", "example.b")] {
            let words = [("@X@", x), ("@ID@", id), ("@CORE@", &core)];
            let to = dir.path().join(format!("plugin_{x}"));
            instantiate("plugin", &to, &words, None);
        }
        let repository = dir.path().join("plugin_b");
        std::fs::remove_file(repository.join("Cargo.lock")).unwrap();
        let (git_url, git_rev) = publish(&repository);
        Self {
            dir,
            git_url,
            git_rev,
        }
    }

    fn deployment(&self, name: &str, without: Option<&str>) -> PathBuf {
        let to = self.dir.path().join(name);
        let core = slashes(Path::new(CORE));
        let words = [
            ("@CORE@", core.as_str()),
            ("@GIT_URL@", &self.git_url),
            ("@GIT_REV@", &self.git_rev),
        ];
        instantiate("deployment", &to, &words, without);
        to
    }

    fn cargo(&self, project: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO"))
            .current_dir(project)
            // Shared by all of them and kept: the core is built once.
            .env("CARGO_TARGET_DIR", target())
            .args(args)
            .output()
            .unwrap()
    }

    /// Resolves, then builds from the resulting lockfile alone, and keeps
    /// the program under the name of the project.
    fn build(&self, project: &Path) -> PathBuf {
        ok(self.cargo(project, &["fetch"]));
        ok(self.cargo(project, &["build", "--locked", "--offline"]));
        let exe = std::env::consts::EXE_SUFFIX;
        let built = target().join(format!("debug/deployment{exe}"));
        let kept = project.join(format!("deployment{exe}"));
        std::fs::copy(built, &kept).unwrap();
        kept
    }
}

fn target() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("composition")
}

fn edit(file: &Path, from: &str, to: &str) {
    let text = std::fs::read_to_string(file).unwrap();
    assert_eq!(text.matches(from).count(), 1, "{from}");
    std::fs::write(file, text.replace(from, to)).unwrap();
}

fn run(program: &Path, args: &[&str]) -> Output {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdin.take());
    child.wait_with_output().unwrap()
}

/// What `show` prints about the accounts whose line has `part`.
fn accounts<'a>(shown: &'a str, part: &str) -> Vec<&'a str> {
    shown
        .lines()
        .filter(|l| l.starts_with("account ") && l.contains(part))
        .collect()
}

#[test]
#[ignore = "builds the core again; see the file comment"]
fn plugins_from_two_sources_make_one_server() {
    let core_before = core_files();
    let projects = Projects::new();

    // Each plugin keeps the contract, tested in its own project.
    let plugin = projects.dir.path().join("plugin_a");
    let tested = ok(projects.cargo(&plugin, &["test", "--offline"]));
    assert!(tested.contains("keeps_the_contract ... ok"), "{tested}");
    println!("the plugin's own contract test: ok");

    let project = projects.deployment("deployment", None);
    let full = projects.build(&project);
    let listed = ok(run(&full, &["plugins"]));
    for id in ["localdisk", "example.a", "example.b"] {
        assert!(listed.contains(id), "{listed}");
    }
    let lock = std::fs::read_to_string(project.join("Cargo.lock")).unwrap();
    assert!(lock.contains(&format!("#{}", projects.git_rev)), "{lock}");
    assert_eq!(lock.matches("name = \"cloude_pool_backend\"").count(), 1);
    println!("path and git plugin in one server: ok");

    // Another checkout of the deployment resolves to the same from its lockfile.
    let again = projects.deployment("again", None);
    std::fs::copy(project.join("Cargo.lock"), again.join("Cargo.lock")).unwrap();
    projects.build(&again);
    assert_eq!(
        std::fs::read_to_string(again.join("Cargo.lock")).unwrap(),
        lock
    );
    println!("same resolution from the lockfile: ok");

    a_plugin_can_leave_the_build_and_come_back(&projects, &full);
    unsuitable_plugins_are_refused(&projects);

    assert!(core_files() == core_before, "the core was changed");
    println!("the core is unchanged: ok");
}

fn a_plugin_can_leave_the_build_and_come_back(projects: &Projects, full: &Path) {
    let state = tempfile::tempdir().unwrap();
    let roots = tempfile::tempdir().unwrap();
    let dir = state.path().to_str().unwrap();
    ok(run(full, &["init-keys", "--state-dir", dir]));
    ok(run(full, &["fill", dir, roots.path().to_str().unwrap()]));
    let before = ok(run(full, &["show", dir]));
    assert_eq!(accounts(&before, "; open").len(), 10, "{before}");
    assert!(before.contains("content: same"), "{before}");

    // Without plugin B its accounts stay, with their shards, and the file is
    // read from the others. Nothing is repaired, deleted, or queued.
    let project = projects.deployment("without_b", Some("plugin-b"));
    let reduced = projects.build(&project);
    assert!(!ok(run(&reduced, &["plugins"])).contains("example.b"));
    let without = ok(run(&reduced, &["show", dir]));
    let missing = "; plugin \"example.b\" is not in this build";
    assert_eq!(accounts(&without, missing).len(), 5, "{without}");
    assert_eq!(without.replace(missing, "; open"), before);
    let used = ok(run(&reduced, &["plugins", "--state-dir", dir]));
    assert!(
        used.contains("accounts of example.b: 5 (not in this build)"),
        "{used}"
    );

    // Back again, B alone can serve the file.
    assert_eq!(ok(run(full, &["show", dir])), before);
    for i in 0..5 {
        let folder = |suffix| roots.path().join(format!("example.a-{i}{suffix}"));
        std::fs::rename(folder(""), folder("-away")).unwrap();
    }
    let only_b = ok(run(full, &["show", dir]));
    assert_eq!(accounts(&only_b, "; open").len(), 5, "{only_b}");
    assert!(only_b.contains("content: same"), "{only_b}");
    println!("a plugin left the build and came back: ok");
}

fn unsuitable_plugins_are_refused(projects: &Projects) {
    let core = slashes(Path::new(CORE));
    let plugin = |name: &str, id: &str| {
        let to = projects.dir.path().join(name);
        let words = [("@X@", "a"), ("@ID@", id), ("@CORE@", &core)];
        instantiate("plugin", &to, &words, None);
        to
    };
    let deployment = |name: &str, plugin: &str| {
        let project = projects.deployment(name, None);
        let path = format!("\"../{plugin}\"");
        edit(&project.join("Cargo.toml"), "\"../plugin_a\"", &path);
        project
    };

    // Two projects that chose the same id: the server does not start.
    plugin("same_id", "example.b");
    let program = projects.build(&deployment("duplicate", "same_id"));
    let state = tempfile::tempdir().unwrap();
    let dir = state.path().to_str().unwrap();
    let refused = run(&program, &["serve", "--state-dir", dir]);
    let said = text(&refused);
    assert!(
        !refused.status.success() && said.contains("example.b"),
        "{said}"
    );
    assert_eq!(state.path().read_dir().unwrap().count(), 0);
    println!("duplicate id: refused");

    // A plugin for another version of the SDK does not resolve.
    let old = plugin("other_sdk", "example.a");
    let old = old.join("Cargo.toml");
    let manifest = std::fs::read_to_string(&old).unwrap();
    std::fs::write(&old, manifest.replace("\"0.1\"", "\"9.0\"")).unwrap();
    let project = deployment("incompatible", "other_sdk");
    let refused = projects.cargo(&project, &["check", "--offline"]);
    let said = text(&refused);
    assert!(
        !refused.status.success() && said.contains("cloude_pool_backend") && said.contains("9.0"),
        "{said}"
    );
    println!("other SDK version: refused:\n{said}");

    // A plugin that takes the SDK from another repository does not compile.
    let copy = projects.dir.path().join("sdk_copy");
    copy_dir(&Path::new(CORE).join("backend"), &copy);
    let (url, _) = publish(&copy);
    let source = format!("git = \"{url}\"");
    let own = plugin("own_sdk", "example.a").join("Cargo.toml");
    let manifest = std::fs::read_to_string(&own).unwrap();
    let manifest = manifest
        .replace("backend = \"0.1\"", &format!("backend = {{ {source} }}"))
        .replace("{ version = \"0.1\"", &format!("{{ {source}"));
    std::fs::write(&own, manifest).unwrap();
    let project = deployment("second_copy", "own_sdk");
    ok(projects.cargo(&project, &["fetch"]));
    let refused = projects.cargo(&project, &["check", "--offline"]);
    let said = text(&refused);
    assert!(
        !refused.status.success() && said.contains("BackendPlugin") && said.contains("E0277"),
        "{said}"
    );
    println!("second copy of the SDK: refused");
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), to).unwrap();
        }
    }
}

/// `cargo deny` accepts the plugin's repository only from the deployment's
/// list. It cannot list a `file://` URL, which has no host, so here git maps an
/// address that does not exist to the folder. On its own, as only one CI job
/// has the tool.
#[test]
#[ignore = "needs cargo-deny; see the file comment"]
fn cargo_deny_allows_only_listed_sources() {
    let mut projects = Projects::new();
    let folder = std::mem::replace(
        &mut projects.git_url,
        "https://plugins.invalid/plugin_b".to_owned(),
    );
    let project = projects.deployment("deployment", None);
    let fetched = Command::new(env!("CARGO"))
        .current_dir(&project)
        .arg("fetch")
        .env("CARGO_NET_GIT_FETCH_WITH_CLI", "true")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", format!("url.{folder}.insteadOf"))
        .env("GIT_CONFIG_VALUE_0", &projects.git_url)
        .output();
    ok(fetched.unwrap());
    let deny = || {
        let args = ["deny", "--offline", "--locked", "check", "sources"];
        projects.cargo(&project, &args)
    };
    ok(deny());
    let listed = format!("allow-git = [\"{}\"]", projects.git_url);
    edit(&project.join("deny.toml"), &listed, "allow-git = []");
    let refused = deny();
    let said = text(&refused);
    assert!(
        !refused.status.success() && said.contains("source-not-allowed"),
        "{said}"
    );
}
