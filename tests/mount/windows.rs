//! Windows clients: rclone.exe with WinFsp, run from WSL2 against the
//! server in this process (M3-4, ADR 0011 section 4).
//!
//! WSL2 forwards Windows' `127.0.0.1` to listeners in WSL, so the Windows
//! client reaches the test server over loopback TLS as the Linux mounts do.
//! WSL cannot open a WinFsp mount point (it shows as an unreadable link), so
//! every file operation runs in Windows PowerShell, with Windows' own file
//! semantics: case-insensitive names, rename over an existing file,
//! `ReplaceFile`. The server's side is checked through its namespace.
//!
//! Needs WSL2 with the Windows drive at `/mnt/c`, WinFsp installed on
//! Windows, and `CLOUDE_POOL_RCLONE_WINDOWS` naming rclone.exe by its WSL
//! path. Each mount's files (cache, config, log, the server's certificate,
//! the mount point) live in `%LOCALAPPDATA%\cloude_pool-test\mounts`.
//! rclone is stopped through its remote control (`core/quit`, authenticated,
//! loopback); credentials reach it through `WSLENV`, not its command line.

use super::*;

const SYSTEM32: &str = "/mnt/c/Windows/System32";

/// The documented Windows setup (docs/access-and-mounting.md section 6):
/// Windows mounts are case-insensitive already. Write-back and directory
/// cache are shortened as in `recommended()`.
fn windows_recommended() -> Vec<&'static str> {
    vec![
        "--vfs-cache-mode",
        "full",
        "--webdav-encoding",
        ENCODING,
        "--vfs-write-back",
        "1s",
        "--dir-cache-time",
        "1s",
    ]
}

/// rclone.exe from `CLOUDE_POOL_RCLONE_WINDOWS` (a WSL path).
fn rclone_exe() -> PathBuf {
    let path = std::env::var_os("CLOUDE_POOL_RCLONE_WINDOWS").expect(
        "set CLOUDE_POOL_RCLONE_WINDOWS to rclone.exe (WSL path) to run the Windows mount tests",
    );
    let path = PathBuf::from(path);
    assert!(
        path.is_file(),
        "CLOUDE_POOL_RCLONE_WINDOWS: {} is not a file",
        path.display()
    );
    path
}

/// `%LOCALAPPDATA%\cloude_pool-test\mounts` as a WSL path.
fn windows_base() -> &'static Path {
    static BASE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BASE.get_or_init(|| {
        let out = Command::new(format!("{SYSTEM32}/cmd.exe"))
            .args(["/c", "echo %LOCALAPPDATA%"])
            .current_dir("/mnt/c")
            .output()
            .unwrap();
        let local = String::from_utf8(out.stdout).unwrap().trim().to_owned();
        assert!(local.contains(":\\"), "LOCALAPPDATA: {local:?}");
        let base = PathBuf::from(wslpath(&["-u", &local])).join("cloude_pool-test/mounts");
        std::fs::create_dir_all(&base).unwrap();
        base
    })
}

fn wslpath(args: &[&str]) -> String {
    let out = Command::new("wslpath").args(args).output().unwrap();
    assert!(out.status.success(), "wslpath {args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// A PowerShell single-quoted string.
fn q(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Runs `script` in Windows PowerShell 5.1; `Err` carries the message of
/// the first error (every error stops the script).
fn powershell(script: &str) -> Result<String, String> {
    let full = format!(
        "$ErrorActionPreference = 'Stop'; $ProgressPreference = 'SilentlyContinue'; \
         [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false); \
         try {{ {script} }} catch {{ [Console]::Out.Write('ERROR: ' + $_.Exception.Message); exit 1 }}"
    );
    let utf16: Vec<u8> = full.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
    let out = Command::new(format!("{SYSTEM32}/WindowsPowerShell/v1.0/powershell.exe"))
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
            &encoded,
        ])
        .current_dir("/mnt/c")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    if out.status.success() {
        Ok(stdout)
    } else {
        Err(format!(
            "{stdout}{}",
            String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n")
        ))
    }
}

/// A temporary folder on the Windows drive, known by both of its paths.
struct WinDir {
    dir: tempfile::TempDir,
    win: String,
}

impl WinDir {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("m-")
            .tempdir_in(windows_base())
            .unwrap();
        let win = wslpath(&["-w", dir.path().to_str().unwrap()]);
        Self { dir, win }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn win(&self, name: &str) -> String {
        format!("{}\\{name}", self.win)
    }

    /// Writes test content to a local Windows file; returns its Windows path.
    async fn stage(&self, name: &str, seed: u64, len: usize) -> String {
        let path = self.path().join(name);
        fs(move || {
            let mut file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
            std::io::copy(&mut Content::new(seed, len), &mut file).unwrap();
            file.flush().unwrap();
        })
        .await;
        self.win(name)
    }
}

/// One rclone.exe mount (WinFsp) of the server's `/dav/`.
struct WinMount {
    /// Holds the mount point `m`, which must not exist before the mount.
    dir: WinDir,
    _cache: Option<WinDir>,
    /// rclone's cache folder (WSL path).
    cache: PathBuf,
    log: PathBuf,
    rc_url: String,
    rc_pass: String,
    pid: u32,
    child: Option<Child>,
}

impl WinMount {
    async fn start(server: &Server, password: &str, args: &[&str]) -> Self {
        let cache = WinDir::new();
        let win = cache.win.clone();
        let path = cache.path().to_owned();
        Self::start_in(server, password, &path, &win, Some(cache), args).await
    }

    async fn start_with_cache(
        server: &Server,
        password: &str,
        cache: &WinDir,
        args: &[&str],
    ) -> Self {
        Self::start_in(server, password, cache.path(), &cache.win, None, args).await
    }

    async fn start_in(
        server: &Server,
        password: &str,
        cache: &Path,
        cache_win: &str,
        owned: Option<WinDir>,
        args: &[&str],
    ) -> Self {
        let rclone = rclone_exe();
        std::fs::copy(&server.ca, cache.join("ca.pem")).unwrap();
        std::fs::write(cache.join("rclone.conf"), "").unwrap();
        let log = cache.join("rclone.log");
        // A reused cache folder holds earlier mounts' log lines.
        let log_start = std::fs::metadata(&log).map_or(0, |m| m.len() as usize);
        let obscured = obscure(&rclone, password);
        let mut secret = [0u8; 18];
        std::fs::File::open("/dev/urandom")
            .unwrap()
            .read_exact(&mut secret)
            .unwrap();
        let rc_pass = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(secret);
        let dir = WinDir::new();
        let child = Command::new(&rclone)
            .arg("mount")
            .arg(":webdav:")
            .arg(dir.win("m"))
            .args(["--config", &format!("{cache_win}\\rclone.conf")])
            .args(["--ca-cert", &format!("{cache_win}\\ca.pem")])
            .args(["--cache-dir", cache_win])
            .args(["--log-file", &format!("{cache_win}\\rclone.log")])
            .args(if std::env::var_os("CLOUDE_POOL_MOUNT_DEBUG").is_some() {
                &["-vv", "--dump", "headers"][..]
            } else {
                &["-v"][..]
            })
            .args(["--rc", "--rc-addr", "127.0.0.1:0"])
            .args(args)
            .env("RCLONE_WEBDAV_URL", server.url())
            .env("RCLONE_WEBDAV_VENDOR", "other")
            .env("RCLONE_WEBDAV_USER", USER)
            .env("RCLONE_WEBDAV_PASS", obscured)
            .env("RCLONE_RC_USER", "test")
            .env("RCLONE_RC_PASS", &rc_pass)
            .env(
                "WSLENV",
                "RCLONE_WEBDAV_URL:RCLONE_WEBDAV_VENDOR:RCLONE_WEBDAV_USER:\
                 RCLONE_WEBDAV_PASS:RCLONE_RC_USER:RCLONE_RC_PASS",
            )
            .current_dir(cache)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(cache.join("rclone.stderr")).unwrap())
            .spawn()
            .unwrap();
        let mut mount = Self {
            dir,
            _cache: owned,
            cache: cache.to_owned(),
            log,
            rc_url: String::new(),
            rc_pass,
            pid: 0,
            child: Some(child),
        };
        let point = mount.dir.path().join("m");
        let deadline = Instant::now() + Duration::from_secs(20);
        while std::fs::symlink_metadata(&point).is_err() {
            if let Some(status) = mount.child.as_mut().unwrap().try_wait().unwrap() {
                panic!("rclone.exe exited with {status}:\n{}", mount.log_text());
            }
            assert!(
                Instant::now() < deadline,
                "no mount after 20 s:\n{}",
                mount.log_text()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let marker = "Serving remote control on ";
        let log = mount.log_text();
        let own = &log[log_start.min(log.len())..];
        let at = own
            .find(marker)
            .expect("rclone logs its remote control address")
            + marker.len();
        mount.rc_url = own[at..].split_whitespace().next().unwrap().to_owned();
        let pid = mount.rc("core/pid").expect("core/pid");
        mount.pid = pid
            .split(|c: char| !c.is_ascii_digit())
            .find(|s| !s.is_empty())
            .unwrap()
            .parse()
            .unwrap();
        mount
    }

    /// One remote-control command, authenticated, over Windows' loopback.
    fn rc(&self, command: &str) -> Result<String, String> {
        let out = Command::new(rclone_exe())
            .args(["rc", "--url", &self.rc_url, command])
            .env("RCLONE_USER", "test")
            .env("RCLONE_PASS", &self.rc_pass)
            .env("WSLENV", "RCLONE_USER:RCLONE_PASS")
            .current_dir("/mnt/c")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        if out.status.success() {
            Ok(text)
        } else {
            Err(text)
        }
    }

    /// The mount point, as Windows names it.
    fn win(&self) -> String {
        self.dir.win("m")
    }

    fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// Runs `script` in PowerShell with `$m` set to the mount point.
    async fn ps(&self, script: &str) -> Result<String, String> {
        let script = format!("$m = {}; {script}", q(&self.win()));
        fs(move || powershell(&script)).await
    }

    /// Writes `bytes` to `rel` (slashes) below the mount, as one
    /// `WriteAllBytes` (create or truncate, write, close).
    async fn write(&self, rel: &str, bytes: &[u8]) -> Result<(), String> {
        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        self.ps(&format!(
            "[IO.File]::WriteAllBytes((Join-Path $m {}), [Convert]::FromBase64String('{b64}'))",
            q(&rel.replace('/', "\\"))
        ))
        .await
        .map(drop)
    }

    async fn read(&self, rel: &str) -> Result<Vec<u8>, String> {
        let out = self
            .ps(&format!(
                "[Console]::Out.Write([Convert]::ToBase64String([IO.File]::ReadAllBytes((Join-Path $m {}))))",
                q(&rel.replace('/', "\\"))
            ))
            .await?;
        Ok(base64::engine::general_purpose::STANDARD
            .decode(out.trim())
            .unwrap())
    }

    /// Copies a local Windows file into the mount (`Copy-Item`).
    async fn copy_in(&self, from: &str, rel: &str) -> Result<(), String> {
        self.ps(&format!(
            "Copy-Item -LiteralPath {} -Destination (Join-Path $m {})",
            q(from),
            q(&rel.replace('/', "\\"))
        ))
        .await
        .map(drop)
    }

    /// Every path below the mount, directories with a trailing `/`.
    async fn tree(&self) -> BTreeSet<String> {
        let out = self
            .ps(
                "Get-ChildItem -LiteralPath $m -Recurse -Force | ForEach-Object { \
                 $r = $_.FullName.Substring($m.Length + 1).Replace('\\', '/'); \
                 if ($_.PSIsContainer) { $r += '/' }; [Console]::Out.WriteLine($r) }",
            )
            .await
            .unwrap();
        out.lines().map(str::to_owned).collect()
    }

    /// Stops rclone as its console's Ctrl+C would (`core/quit`): it
    /// unmounts and exits. Returns its log.
    async fn unmount(mut self) -> String {
        let quit = self.rc("core/quit");
        let mut child = self.child.take().unwrap();
        let point = self.dir.path().join("m");
        let exited = fs(move || {
            let deadline = Instant::now() + Duration::from_secs(30);
            while child.try_wait().unwrap().is_none() {
                if Instant::now() > deadline {
                    let _ = child.kill();
                    return false;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            true
        })
        .await;
        if !exited {
            self.taskkill();
            panic!(
                "rclone.exe did not exit within 30 s of core/quit ({quit:?}):\n{}",
                self.log_text()
            );
        }
        assert!(
            std::fs::symlink_metadata(&point).is_err(),
            "the mount point is gone"
        );
        self.log_text()
    }

    /// Kills rclone.exe (`taskkill /F`: no cleanup, no pending uploads
    /// finished); WinFsp removes the mount with the process.
    async fn kill(mut self) {
        self.taskkill();
        let mut child = self.child.take().unwrap();
        let point = self.dir.path().join("m");
        fs(move || {
            child.wait().unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while std::fs::symlink_metadata(&point).is_ok() {
                assert!(Instant::now() < deadline, "the mount point stays");
                std::thread::sleep(Duration::from_millis(100));
            }
        })
        .await;
    }

    fn taskkill(&self) {
        let _ = Command::new(format!("{SYSTEM32}/taskkill.exe"))
            .args(["/F", "/PID", &self.pid.to_string()])
            .current_dir("/mnt/c")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

impl Drop for WinMount {
    /// Test cleanup only: a failed test must not leave a mount behind.
    fn drop(&mut self) {
        if std::thread::panicking() {
            let log = self.log_text();
            let tail = &log[log.floor_char_boundary(log.len().saturating_sub(32 * 1024))..];
            eprintln!("---- rclone.exe log (last 32 KiB) ----\n{tail}");
        }
        if let Some(mut child) = self.child.take() {
            if self.pid != 0 {
                self.taskkill();
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// ------------------------------------------------------------ directories

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WinFsp and CLOUDE_POOL_RCLONE_WINDOWS"]
async fn windows_nested_and_empty_directories_survive_a_restart() {
    let server = Server::start().await;
    let (_, password) = server.device("pc", Capability::ReadWrite).await;
    let mount = WinMount::start(&server, &password, &windows_recommended()).await;
    mount
        .ps(
            "New-Item -ItemType Directory -Path (Join-Path $m 'a\\b\\c'), (Join-Path $m 'a\\empty'), \
             (Join-Path $m 'x\\y\\z'), (Join-Path $m 'gone') | Out-Null; \
             [IO.File]::WriteAllText((Join-Path $m 'a\\b\\c\\f.txt'), 'f')",
        )
        .await
        .unwrap();
    for dir in ["/a/empty", "/x/y/z", "/gone"] {
        assert_eq!(server.kind(dir).await, Some(NodeKind::Directory), "{dir}");
    }
    committed(&server, "/a/b/c/f.txt", 1, 30).await;
    mount
        .ps("Remove-Item -LiteralPath (Join-Path $m 'gone')")
        .await
        .unwrap();
    assert_eq!(server.kind("/gone").await, None);
    mount.unmount().await;

    let server = server.restart().await;
    let mount = WinMount::start(&server, &password, &windows_recommended()).await;
    let expected: BTreeSet<String> = [
        "a/",
        "a/b/",
        "a/b/c/",
        "a/b/c/f.txt",
        "a/empty/",
        "x/",
        "x/y/",
        "x/y/z/",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(mount.tree().await, expected);
    assert_eq!(mount.read("a/b/c/f.txt").await.unwrap(), b"f");
    mount.unmount().await;
}

// ------------------------------------------------------ cache and commit

/// As on Linux: close is acceptance into rclone's cache; a pending upload
/// survives a stop and is uploaded by the next mount with that cache.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WinFsp and CLOUDE_POOL_RCLONE_WINDOWS"]
async fn windows_close_is_not_a_commit_and_pending_writes_survive_a_remount() {
    let server = Server::start().await;
    let (_, password) = server.device("pc", Capability::ReadWrite).await;
    let cache = WinDir::new();
    let local = WinDir::new();
    // The documented write-back delay (rclone's default, 5 s).
    let args = ["--vfs-cache-mode", "full", "--webdav-encoding", ENCODING];
    let mount = WinMount::start_with_cache(&server, &password, &cache, &args).await;
    let source = local.stage("pending.bin", 1, 300_000).await;
    mount.copy_in(&source, "pending.bin").await.unwrap();
    assert_eq!(
        server.file_bytes("/pending.bin").await,
        None,
        "close is not a commit"
    );
    let log = mount.unmount().await;
    assert!(
        log.contains("pending.bin: vfs cache: queuing for upload"),
        "{log}"
    );
    assert_eq!(server.file_bytes("/pending.bin").await, None);
    assert_eq!(server.versions_in("staged").await, 0);

    let mount = WinMount::start_with_cache(&server, &password, &cache, &args).await;
    committed(&server, "/pending.bin", 300_000, 30).await;
    mount.unmount().await;
    let check = WinMount::start(&server, &password, &["--vfs-cache-mode", "off"]).await;
    assert_eq!(
        check.read("pending.bin").await.unwrap(),
        content(1, 300_000)
    );
    check.unmount().await;
}

/// Without a cache, rclone streams the PUT while the application writes,
/// but unlike on Linux, close returns before the commit: a refused commit
/// is not reported to the application. The server keeps the previous
/// version.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WinFsp and CLOUDE_POOL_RCLONE_WINDOWS"]
async fn windows_without_a_cache_a_refused_commit_is_not_reported_and_the_old_version_stays() {
    let server = Server::start().await;
    let (_, password) = server.device("pc", Capability::ReadWrite).await;
    let (_, other) = server.device("desktop", Capability::ReadWrite).await;
    let local = WinDir::new();
    let args = ["--vfs-cache-mode", "off", "--dir-cache-time", "1s"];
    let mount = WinMount::start(&server, &password, &args).await;
    let source = local.stage("direct.bin", 2, 3 * MIB).await;
    mount.copy_in(&source, "direct.bin").await.unwrap();
    let right_after = server.file_bytes("/direct.bin").await;
    println!("committed right after Copy-Item returned: {right_after:?}");
    committed(&server, "/direct.bin", 3 * MIB as u64, 30).await;

    let (status, _, _) = server
        .request(&other, "PUT", "/dav/held.txt", &[], "held")
        .await;
    assert_eq!(status, 201);
    let (status, _, _) = server
        .request(
            &other,
            "LOCK",
            "/dav/held.txt",
            &[("timeout", "Second-600")],
            LOCKINFO,
        )
        .await;
    assert_eq!(status, 200);
    let started = Instant::now();
    let result = mount.write("held.txt", b"replaced").await;
    println!(
        "write of a locked file returned after {:?}: {result:?}",
        started.elapsed()
    );
    // WinFsp's close cannot fail: unlike on Linux, the application is not
    // told that the commit was refused.
    assert_eq!(result, Ok(()));
    stays(&server, "/held.txt", Some(4), 15).await;
    eventually(30, "no staged version left", || async {
        server.versions_in("staged").await == 0
    })
    .await;
    mount.unmount().await;
}

// ------------------------------------------------------------- edit/save

/// Windows applications' save patterns: Word (new temporary file, original
/// renamed to a backup name, temporary renamed to the original, backup
/// deleted), `ReplaceFile` (`[IO.File]::Replace`), and rename over an
/// existing file. The server ends with the new versions under the original
/// names and no temporary names.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WinFsp and CLOUDE_POOL_RCLONE_WINDOWS"]
async fn windows_saving_through_temporary_files_and_replace_replaces_the_file() {
    let server = Server::start().await;
    let (_, password) = server.device("pc", Capability::ReadWrite).await;
    let mount = WinMount::start(&server, &password, &windows_recommended()).await;
    mount
        .ps(
            "[IO.File]::WriteAllText((Join-Path $m 'doc.docx'), 'version one'); \
             [IO.File]::WriteAllText((Join-Path $m 'notes.txt'), 'notes one'); \
             [IO.File]::WriteAllText((Join-Path $m 'plain.txt'), 'plain one')",
        )
        .await
        .unwrap();
    committed(&server, "/doc.docx", 11, 30).await;
    committed(&server, "/notes.txt", 9, 30).await;
    committed(&server, "/plain.txt", 9, 30).await;

    mount
        .ps(
            "[IO.File]::WriteAllText((Join-Path $m '~WRD0000.tmp'), 'version two!'); \
             [IO.File]::Move((Join-Path $m 'doc.docx'), (Join-Path $m '~WRL0001.tmp')); \
             [IO.File]::Move((Join-Path $m '~WRD0000.tmp'), (Join-Path $m 'doc.docx')); \
             [IO.File]::Delete((Join-Path $m '~WRL0001.tmp')); \
             [IO.File]::WriteAllText((Join-Path $m 'notes.tmp'), 'notes two, longer'); \
             [IO.File]::Replace((Join-Path $m 'notes.tmp'), (Join-Path $m 'notes.txt'), [NullString]::Value); \
             [IO.File]::WriteAllText((Join-Path $m 'plain.new'), 'plain two'); \
             Move-Item -Force -LiteralPath (Join-Path $m 'plain.new') -Destination (Join-Path $m 'plain.txt')",
        )
        .await
        .unwrap();
    committed(&server, "/doc.docx", 12, 30).await;
    committed(&server, "/notes.txt", 17, 30).await;
    eventually(30, "only the saved names remain", || async {
        server.names("/").await == ["doc.docx", "notes.txt", "plain.txt"]
    })
    .await;
    mount.unmount().await;
    let check = WinMount::start(&server, &password, &["--vfs-cache-mode", "off"]).await;
    assert_eq!(check.read("doc.docx").await.unwrap(), b"version two!");
    assert_eq!(check.read("notes.txt").await.unwrap(), b"notes two, longer");
    assert_eq!(check.read("plain.txt").await.unwrap(), b"plain two");
    check.unmount().await;
}

// ------------------------------------------------------------------ names

/// Windows names with the documented options: Unicode round-trips; the
/// full-width look-alikes Windows shows for characters it cannot use are
/// stored as such; a second spelling of a name is the same file, and the
/// stored spelling stays; a case-only rename renames.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WinFsp and CLOUDE_POOL_RCLONE_WINDOWS"]
async fn windows_names_follow_the_server_rules_with_the_documented_options() {
    let server = Server::start().await;
    let (_, password) = server.device("pc", Capability::ReadWrite).await;
    let mount = WinMount::start(&server, &password, &windows_recommended()).await;
    // (as written on Windows, as stored by the server)
    let files = [
        ("Grüße 100% #1.txt", "Grüße 100% #1.txt"),
        ("cafe\u{301}.txt", "cafe\u{301}.txt"),
        ("🦀 crab & co.txt", "🦀 crab & co.txt"),
        // rclone escapes a replacement character that was typed as such
        // with `‛`, so that its encoding stays reversible.
        ("a？b＊c.txt", "a‛？b‛＊c.txt"),
        ("it's.txt", "it's.txt"),
        ("README.md", "README.md"),
    ];
    for (name, _) in files {
        mount.write(name, name.as_bytes()).await.unwrap();
    }
    // Windows opens the existing file for another spelling.
    mount.write("readme.MD", b"second").await.unwrap();
    for (name, stored) in files {
        let size = if name == "README.md" {
            6
        } else {
            name.len() as u64
        };
        committed(&server, &format!("/{stored}"), size, 30).await;
    }
    let sorted = |mut v: Vec<String>| {
        v.sort_by_key(|s| s.to_lowercase());
        v
    };
    assert_eq!(
        sorted(server.names("/").await),
        sorted(files.iter().map(|(_, s)| (*s).to_owned()).collect())
    );

    // rclone's case-insensitive mount refuses a case-only rename as a
    // name that exists (`ren` calls MoveFile as Explorer does) ...
    let refused = mount
        .ps(
            "cmd.exe /c ('ren \"' + (Join-Path $m 'README.md') + '\" Readme.md 2>nul'); \
             [Console]::Out.Write($LASTEXITCODE)",
        )
        .await
        .unwrap();
    assert_eq!(refused, "1", "case-only rename refused by the mount");
    assert!(server.names("/").await.iter().any(|n| n == "README.md"));
    // ... so it takes two renames, which the server follows.
    mount
        .ps(
            "[IO.File]::Move((Join-Path $m 'README.md'), (Join-Path $m 'README.tmp')); \
             [IO.File]::Move((Join-Path $m 'README.tmp'), (Join-Path $m 'Readme.md'))",
        )
        .await
        .unwrap();
    eventually(30, "the server has the new spelling", || async {
        server.names("/").await.iter().any(|n| n == "Readme.md")
    })
    .await;
    assert!(!server.names("/").await.iter().any(|n| n == "README.md"));
    assert_eq!(server.file_bytes("/Readme.md").await, Some(6));
    mount.unmount().await;

    // What a Linux mount with the same encoding stores for `a?b*c.txt`.
    let (status, _, _) = server
        .request(
            &password,
            "PUT",
            "/dav/a%EF%BC%9Fb%EF%BC%8Ac.txt",
            &[],
            "from linux",
        )
        .await;
    assert_eq!(status, 201);
    let check = WinMount::start(&server, &password, &windows_recommended()).await;
    let mut expected: BTreeSet<String> = files
        .iter()
        .map(|(n, _)| if *n == "README.md" { "Readme.md" } else { n })
        .map(String::from)
        .collect();
    // Windows shows the Linux name `a?b*c.txt` with Private Use Area
    // characters (rclone's mapping of `?` and `*` for Windows), distinct
    // from the full-width name typed on Windows.
    expected.insert("a\u{f03f}b\u{f02a}c.txt".to_owned());
    assert_eq!(check.tree().await, expected);
    assert_eq!(
        check.read("a\u{f03f}b\u{f02a}c.txt").await,
        Ok(b"from linux".to_vec())
    );
    assert_eq!(
        check.read("a？b＊c.txt").await,
        Ok("a？b＊c.txt".as_bytes().to_vec())
    );
    check.unmount().await;
}

// ------------------------------------------------------------- large files

/// A file over several stripes round-trips byte for byte, and reads at
/// arbitrary offsets through a mount without a cache match.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WinFsp and CLOUDE_POOL_RCLONE_WINDOWS"]
async fn windows_large_files_round_trip_and_read_at_any_offset() {
    const LEN: usize = 200 * MIB + 12_345;
    let server = Server::start().await;
    let (_, password) = server.device("pc", Capability::ReadWrite).await;
    let local = WinDir::new();
    let source = local.stage("big.bin", 4, LEN).await;
    let mount = WinMount::start(&server, &password, &windows_recommended()).await;
    let started = Instant::now();
    mount.copy_in(&source, "big.bin").await.unwrap();
    committed(&server, "/big.bin", LEN as u64, 300).await;
    println!("200 MiB copied in and committed in {:?}", started.elapsed());
    mount.unmount().await;

    let check = WinMount::start(&server, &password, &["--vfs-cache-mode", "off"]).await;
    let started = Instant::now();
    check
        .ps(&format!(
            "Copy-Item -LiteralPath (Join-Path $m 'big.bin') -Destination {}",
            q(&local.win("back.bin"))
        ))
        .await
        .unwrap();
    let back = local.path().join("back.bin");
    fs(move || {
        let mut file = std::io::BufReader::new(std::fs::File::open(back).unwrap());
        let mut expected = Content::new(4, LEN);
        let (mut got, mut want) = (vec![0u8; MIB], vec![0u8; MIB]);
        let mut offset = 0usize;
        loop {
            let n = file.read(&mut got).unwrap();
            if n == 0 {
                break;
            }
            expected.read_exact(&mut want[..n]).unwrap();
            assert!(got[..n] == want[..n], "mismatch in the MiB at {offset}");
            offset += n;
        }
        assert_eq!(offset, LEN);
    })
    .await;
    let ranges = [
        (0, 10),
        (MIB - 3, 64 * 1024),
        (64 * MIB - 1, 2),
        (96 * MIB - 7, 100_000),
        (150 * MIB + 1, 1),
        (LEN - 100, 100),
    ];
    let list: Vec<String> = ranges.iter().map(|(a, l)| format!("@({a},{l})")).collect();
    let out = check
        .ps(&format!(
            "$f = [IO.File]::OpenRead((Join-Path $m 'big.bin')); try {{ \
             foreach ($r in @({})) {{ $buf = New-Object byte[] $r[1]; \
             [void]$f.Seek($r[0], 'Begin'); $n = 0; \
             while ($n -lt $r[1]) {{ $k = $f.Read($buf, $n, $r[1] - $n); \
             if ($k -eq 0) {{ throw 'short read' }}; $n += $k }}; \
             [Console]::Out.WriteLine([Convert]::ToBase64String($buf)) }} }} finally {{ $f.Close() }}",
            list.join(",")
        ))
        .await
        .unwrap();
    let all = content(4, LEN);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), ranges.len());
    for ((at, len), line) in ranges.iter().zip(lines) {
        let got = base64::engine::general_purpose::STANDARD
            .decode(line)
            .unwrap();
        assert!(got == all[*at..at + len], "range {at}+{len}");
    }
    println!("read back and checked in {:?}", started.elapsed());
    check.unmount().await;
}

// ------------------------------------------------------ several clients

/// A Windows and a Linux client: each sees the other's files once its
/// directory cache expires, and concurrent writes of one file leave one
/// whole version. Needs FUSE and `CLOUDE_POOL_RCLONE` as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WinFsp and CLOUDE_POOL_RCLONE_WINDOWS"]
async fn windows_and_linux_clients_see_each_other_and_concurrent_writes_keep_one_version() {
    let server = Server::start().await;
    let (_, pc) = server.device("pc", Capability::ReadWrite).await;
    let (_, laptop) = server.device("laptop", Capability::ReadWrite).await;
    let local = WinDir::new();
    let w = WinMount::start(&server, &pc, &windows_recommended()).await;
    let l = Mount::start(&server, &laptop, &recommended()).await;
    w.write("from-windows.txt", b"hello from windows")
        .await
        .unwrap();
    committed(&server, "/from-windows.txt", 18, 30).await;
    let file = l.path().join("from-windows.txt");
    eventually(15, "linux sees the windows file", || {
        let path = file.clone();
        async move {
            fs(move || std::fs::read(path).ok()).await.as_deref() == Some(b"hello from windows")
        }
    })
    .await;
    fs(write(l.path().join("from-linux.txt"), b"hello from linux"))
        .await
        .unwrap();
    committed(&server, "/from-linux.txt", 16, 30).await;
    eventually(30, "windows sees the linux file", || async {
        w.read("from-linux.txt").await.ok().as_deref() == Some(b"hello from linux")
    })
    .await;

    let small = local.stage("small.bin", 7, MIB).await;
    let large = vec![0xBB; 2 * MIB];
    let (one, two) = tokio::join!(
        w.copy_in(&small, "same.bin"),
        fs(write(l.path().join("same.bin"), &large))
    );
    one.unwrap();
    two.unwrap();
    eventually(30, "both uploads done", || async {
        server.versions_in("committed").await >= 4 && server.versions_in("staged").await == 0
    })
    .await;
    let size = server.file_bytes("/same.bin").await.unwrap();
    assert!(size == MIB as u64 || size == 2 * MIB as u64, "{size}");
    let winner = if size == MIB as u64 {
        content(7, MIB)
    } else {
        large
    };
    w.unmount().await;
    l.unmount().await;
    let check = Mount::start(&server, &laptop, &["--vfs-cache-mode", "off"]).await;
    assert_eq!(
        fs(read(check.path().join("same.bin"))).await.unwrap(),
        winner
    );
    check.unmount().await;
}

/// Another credential's lock holds rclone.exe's upload back, also across a
/// server restart; once unlocked, a retry commits it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WinFsp and CLOUDE_POOL_RCLONE_WINDOWS"]
async fn windows_a_lock_from_another_client_holds_uploads_back_until_released() {
    let server = Server::start().await;
    let (_, pc) = server.device("pc", Capability::ReadWrite).await;
    let (_, editor) = server.device("editor", Capability::ReadWrite).await;
    let (status, _, _) = server
        .request(&editor, "PUT", "/dav/shared.txt", &[], "draft")
        .await;
    assert_eq!(status, 201);
    let (status, headers, _) = server
        .request(
            &editor,
            "LOCK",
            "/dav/shared.txt",
            &[("timeout", "Second-3600")],
            LOCKINFO,
        )
        .await;
    assert_eq!(status, 200);
    let token = headers["lock-token"].to_str().unwrap().to_owned();

    let mount = WinMount::start(&server, &pc, &windows_recommended()).await;
    mount.write("shared.txt", b"pc's new text").await.unwrap();
    stays(&server, "/shared.txt", Some(5), 4).await;
    let server = server.restart().await;
    stays(&server, "/shared.txt", Some(5), 4).await;
    let (status, _, _) = server
        .request(
            &editor,
            "UNLOCK",
            "/dav/shared.txt",
            &[("lock-token", &token)],
            "",
        )
        .await;
    assert_eq!(status, 204);
    committed(&server, "/shared.txt", 13, 90).await;
    mount.unmount().await;
}

// -------------------------------------------------- outages and failures

/// The server goes away and comes back on the same address. Writes in a
/// directory whose listing is still cached wait in rclone's cache and are
/// uploaded after the restart; with an expired listing, creating a file
/// fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WinFsp and CLOUDE_POOL_RCLONE_WINDOWS"]
async fn windows_writes_during_a_server_outage_are_uploaded_after_it() {
    let server = Server::start().await;
    let (_, password) = server.device("pc", Capability::ReadWrite).await;
    let mut args = windows_recommended();
    let at = args.iter().position(|a| *a == "--dir-cache-time").unwrap();
    args[at + 1] = "5m";
    let mount = WinMount::start(&server, &password, &args).await;
    let short = WinMount::start(&server, &password, &windows_recommended()).await;
    mount.write("before.txt", b"before").await.unwrap();
    committed(&server, "/before.txt", 6, 30).await;
    assert!(mount.tree().await.contains("before.txt"));

    let down = server.down().await;
    mount
        .write("during.txt", b"during the outage")
        .await
        .unwrap();
    mount.write("before.txt", b"changed during").await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let refused = short.write("short.txt", b"x").await;
    println!("write with an expired listing during the outage: {refused:?}");
    assert!(refused.is_err(), "creating a file needs the server");
    let server = down.up().await;
    assert_eq!(server.file_bytes("/during.txt").await, None);
    committed(&server, "/during.txt", 17, 90).await;
    committed(&server, "/before.txt", 14, 90).await;
    assert_eq!(server.file_bytes("/short.txt").await, None);
    mount.unmount().await;
    short.unmount().await;
}

/// An overwrite the server refuses (507) keeps the previous version through
/// rclone's cleanup DELETEs (owner decision M3-4).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WinFsp and CLOUDE_POOL_RCLONE_WINDOWS"]
async fn windows_a_refused_overwrite_keeps_the_previous_version() {
    let server = Server::start_with_quota(8 << 20).await;
    let (_, password) = server.device("pc", Capability::ReadWrite).await;
    let local = WinDir::new();
    let big = local.stage("big.bin", 6, 40 * MIB).await;
    let mount = WinMount::start(&server, &password, &windows_recommended()).await;
    mount.write("doc.bin", b"version one").await.unwrap();
    committed(&server, "/doc.bin", 11, 30).await;
    mount
        .ps(&format!(
            "Copy-Item -Force -LiteralPath {} -Destination (Join-Path $m 'doc.bin')",
            q(&big)
        ))
        .await
        .unwrap();
    stays(&server, "/doc.bin", Some(11), 8).await;
    eventually(120, "rclone gives up its first try", || async {
        mount
            .log_text()
            .contains("doc.bin: vfs cache: failed to upload try #1")
    })
    .await;
    assert_eq!(server.file_bytes("/doc.bin").await, Some(11));
    mount.unmount().await;
    let check = WinMount::start(&server, &password, &["--vfs-cache-mode", "off"]).await;
    assert_eq!(check.read("doc.bin").await.unwrap(), b"version one");
    check.unmount().await;
}

/// rclone.exe killed mid-upload: the server keeps the old version and
/// abandons the partial one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WinFsp and CLOUDE_POOL_RCLONE_WINDOWS"]
async fn windows_a_client_killed_mid_upload_leaves_the_old_version() {
    let server = Server::start().await;
    let (_, password) = server.device("pc", Capability::ReadWrite).await;
    let local = WinDir::new();
    let big = local.stage("big.bin", 5, 96 * MIB).await;
    let mount = WinMount::start(&server, &password, &windows_recommended()).await;
    mount.write("doc.bin", b"version one").await.unwrap();
    committed(&server, "/doc.bin", 11, 30).await;
    mount
        .ps(&format!(
            "Copy-Item -Force -LiteralPath {} -Destination (Join-Path $m 'doc.bin')",
            q(&big)
        ))
        .await
        .unwrap();
    eventually(30, "the upload has started", || async {
        server.versions_in("staged").await > 0
    })
    .await;
    mount.kill().await;
    eventually(15, "the partial upload is abandoned", || async {
        server.versions_in("staged").await == 0
    })
    .await;
    assert_eq!(server.file_bytes("/doc.bin").await, Some(11));
    assert_eq!(server.versions_in("abandoned").await, 1);
}

// ------------------------------------------------------------- credentials

/// A revoked device can neither read new content nor change anything; what
/// rclone already cached stays readable on that machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WinFsp and CLOUDE_POOL_RCLONE_WINDOWS"]
async fn windows_a_revoked_device_stops_but_its_cache_remains() {
    let server = Server::start().await;
    let (pc_id, pc) = server.device("pc", Capability::ReadWrite).await;
    let (_, desktop) = server.device("desktop", Capability::ReadWrite).await;
    let a = WinMount::start(&server, &pc, &windows_recommended()).await;
    a.write("cached.txt", b"seen by the pc").await.unwrap();
    committed(&server, "/cached.txt", 14, 30).await;
    // rclone reads the file's metadata after its PUT; revoking before that
    // makes it count the committed upload as failed and retry it.
    eventually(30, "rclone has finished the upload", || async {
        a.log_text()
            .contains("cached.txt: vfs cache: upload succeeded")
    })
    .await;
    let (status, _, _) = server
        .request(&desktop, "PUT", "/dav/new.txt", &[], "never seen by the pc")
        .await;
    assert_eq!(status, 201);

    server.auth.revoke_device(pc_id).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let new = a.read("new.txt").await;
    assert!(new.is_err(), "no new content after revocation: {new:?}");
    let mkdir = a
        .ps("New-Item -ItemType Directory -Path (Join-Path $m 'dir') | Out-Null")
        .await;
    assert!(mkdir.is_err(), "no directory after revocation");
    let _ = a.write("late.txt", b"late").await;
    stays(&server, "/late.txt", None, 4).await;
    assert_eq!(server.kind("/dir").await, None);
    // Unlike on Linux, rclone.exe asks the server before serving the
    // cached file, so the mount refuses it ...
    let cached = a.read("cached.txt").await;
    assert!(cached.is_err(), "{cached:?}");
    // ... but the plaintext stays in its cache folder on this machine.
    let cache = a.cache.clone();
    let on_disk = fs(move || {
        let mut found = Vec::new();
        let mut dirs = vec![cache];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.file_name().is_some_and(|n| n == "cached.txt") {
                    found.push(std::fs::read(path).unwrap());
                }
            }
        }
        found
    })
    .await;
    assert!(
        on_disk.iter().any(|b| b == b"seen by the pc"),
        "{on_disk:?}"
    );
    a.unmount().await;
}

/// A read-only device reads, and the server refuses each of its changes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WinFsp and CLOUDE_POOL_RCLONE_WINDOWS"]
async fn windows_a_read_only_device_changes_nothing_on_the_server() {
    let server = Server::start().await;
    let (_, writer) = server.device("pc", Capability::ReadWrite).await;
    let (_, reader) = server.device("viewer", Capability::ReadOnly).await;
    let (status, _, _) = server.request(&writer, "MKCOL", "/dav/dir", &[], "").await;
    assert_eq!(status, 201);
    let (status, _, _) = server
        .request(&writer, "PUT", "/dav/dir/x.txt", &[], "keep me")
        .await;
    assert_eq!(status, 201);

    let r = WinMount::start(&server, &reader, &windows_recommended()).await;
    assert_eq!(r.read("dir/x.txt").await.unwrap(), b"keep me");
    let refused = r
        .ps(
            "$r = foreach ($op in { New-Item -ItemType Directory -Path (Join-Path $m 'new-dir') }, \
             { [IO.File]::Move((Join-Path $m 'dir\\x.txt'), (Join-Path $m 'dir\\y.txt')) }, \
             { Remove-Item -LiteralPath (Join-Path $m 'dir\\x.txt') }) { \
             try { & $op | Out-Null; 'done' } catch { 'refused' } }; \
             [Console]::Out.Write($r -join ',')",
        )
        .await
        .unwrap();
    // WinFsp deletes a file when its last handle closes, which cannot
    // report an error: Windows shows the delete as done although the server
    // refused it, and the file comes back with the next listing.
    assert_eq!(refused, "refused,refused,done", "mkdir, rename, delete");
    eventually(30, "the refused delete is undone in the mount", || async {
        r.read("dir/x.txt").await.ok().as_deref() == Some(b"keep me")
    })
    .await;
    let _ = r.write("dir/x.txt", b"changed").await;
    let _ = r.write("new.txt", b"new").await;
    stays(&server, "/dir/x.txt", Some(7), 4).await;
    assert_eq!(server.file_bytes("/new.txt").await, None);
    assert_eq!(server.names("/").await, ["dir"]);
    assert_eq!(server.names("/dir").await, ["x.txt"]);
    let log = r.unmount().await;
    assert!(log.contains("403"), "{log}");
}
