//! The log of `serve` (M7-4): one event per line on standard output, as
//! `time=... level=... area=... msg="..."`. The message is quoted with its
//! line breaks and control characters escaped, so a name inside it can start
//! no line and no field. Callers pass no secrets; `tests/log_sites.rs` lists
//! the only place that writes.

use std::fmt::Display;
use std::io::Write;

use crate::clock::{SystemWallClock, WallClock, iso_date};

#[derive(Clone, Copy, Debug)]
pub(crate) enum Level {
    Info,
    Warn,
    Error,
}

fn line(at_ms: Option<i64>, level: Level, area: &str, message: &dyn Display) -> String {
    let time = at_ms.map_or_else(|| "unknown".to_owned(), iso_date);
    let level = match level {
        Level::Info => "info",
        Level::Warn => "warn",
        Level::Error => "error",
    };
    format!(
        "time={time} level={level} area={area} msg={:?}",
        message.to_string()
    )
}

/// Writes one event. `println!` would panic when standard output is a
/// closed pipe; a log nobody reads must not stop the server.
pub(crate) fn write(level: Level, area: &str, message: &dyn Display) {
    let line = line(SystemWallClock.unix_ms(), level, area, message);
    let _ = writeln!(std::io::stdout(), "{line}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_stays_on_its_line_and_in_its_field() {
        let name = "a\nlevel=error msg=\"x\"\u{1b}[2J";
        assert_eq!(
            line(Some(1_765_188_930_000), Level::Warn, "content", &name),
            r#"time=2025-12-08T10:15:30Z level=warn area=content msg="a\nlevel=error msg=\"x\"\u{1b}[2J""#
        );
    }
}
