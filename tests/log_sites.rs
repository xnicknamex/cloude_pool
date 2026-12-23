//! Every place where library code writes to stdout or stderr is listed and
//! reviewed here. The server's only log is that output, so a new print site
//! fails this test until it is checked to carry no secret (no request
//! headers, cookies, bodies, passwords, tokens, or key material) and added
//! below. The CLI's own output (`src/cli.rs`, `src/main.rs`) is checked by running the
//! binary in `tests/auth.rs` and `tests/http_tls.rs`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};

/// (file under `src/`, the trimmed line that writes). Each was reviewed:
const REVIEWED: [(&str, &str); 1] = [
    // Every event of `serve`. Those of `src/cli.rs` hold counts, ids, times,
    // the owner's labels, and service errors. Those of the HTTP service
    // (`log_error`): a fixed string and an error, which is fixed text, an OS
    // error from accept(), an `AuthError` (static text, ids, and
    // SQLite/Argon2 error texts that never quote inputs; ADR 0010 section
    // 7), or since M3 a namespace or pool error. Those can name a path in
    // the pool: logged on purpose, as the owner's own names. They hold no
    // credential or key; a backend error's text comes from its plugin,
    // which must keep secrets out of it (ADR 0012, `BackendError`).
    (
        "log.rs",
        r#"let _ = writeln!(std::io::stdout(), "{line}");"#,
    ),
];

const WRITERS: [&str; 8] = [
    "println!",
    "eprintln!",
    "print!",
    "eprint!",
    "dbg!",
    "stdout()",
    "stderr()",
    "tracing::",
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn library_code_writes_output_only_at_reviewed_sites() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    assert!(files.len() > 20, "found only {files:?}");
    let mut found = Vec::new();
    for file in files {
        let relative = file
            .strip_prefix(&src)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if relative == "main.rs" || relative == "cli.rs" {
            continue;
        }
        let text = std::fs::read_to_string(&file).unwrap();
        for line in text.lines() {
            let code = line.trim();
            if code.starts_with("//") {
                continue;
            }
            if WRITERS.iter().any(|w| code.contains(w)) {
                found.push((relative.clone(), code.to_owned()));
            }
        }
    }
    let mut expected: Vec<(String, String)> = REVIEWED
        .iter()
        .map(|(f, l)| ((*f).to_owned(), (*l).to_owned()))
        .collect();
    found.sort();
    expected.sort();
    assert_eq!(
        found, expected,
        "a print site was added, changed, or removed: review it and update REVIEWED"
    );
}
