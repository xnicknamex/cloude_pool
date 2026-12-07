//! cloude_pool daemon entry point.
//!
//! M1a has no network service: the binary validates its configuration, takes
//! the exclusive state-directory lock, opens the metadata store (applying
//! migrations), reports its state, and exits.

#![forbid(unsafe_code)]

use std::process::ExitCode;

use cloude_pool::config::{Config, ReadConnections};
use cloude_pool::metadata::MetadataStore;
use cloude_pool::state::StateLock;

const USAGE: &str = "usage: cloude_pool --state-dir <ABSOLUTE_DIR> [--read-connections <1-64>]";

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Help,
    Version,
    Run { state_dir: String, read: u32 },
}

fn parse_args(args: &[String]) -> Result<Command, String> {
    if let [flag] = args {
        match flag.as_str() {
            "--help" | "-h" => return Ok(Command::Help),
            "--version" | "-V" => return Ok(Command::Version),
            _ => {}
        }
    }
    let mut state_dir = None;
    let mut read = ReadConnections::DEFAULT.get();
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        let value = rest
            .next()
            .ok_or_else(|| format!("missing value for {flag}"))?;
        match flag.as_str() {
            "--state-dir" if state_dir.is_none() => state_dir = Some(value.clone()),
            "--read-connections" => {
                read = value
                    .parse::<u32>()
                    .map_err(|_| format!("{flag} expects a number, got {value:?}"))?;
            }
            _ => return Err(format!("unexpected argument {flag:?}")),
        }
    }
    let state_dir = state_dir.ok_or("--state-dir is required")?;
    Ok(Command::Run { state_dir, read })
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (state_dir, read) = match parse_args(&args) {
        Ok(Command::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(Command::Version) => {
            println!("cloude_pool {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Ok(Command::Run { state_dir, read }) => (state_dir, read),
        Err(message) => {
            eprintln!("error: {message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(state_dir, read).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(state_dir: String, read: u32) -> Result<(), Box<dyn std::error::Error>> {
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
        Ok::<(), cloude_pool::metadata::MetadataError>(())
    }
    .await;
    store.close().await;
    Ok(report?)
}

#[cfg(test)]
mod tests {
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
        ] {
            assert!(parse_args(&args(bad)).is_err(), "{bad:?}");
        }
    }
}
