//! The cloude_pool daemon with the built-in plugins only. A deployment with
//! hoster plugins has its own binary that adds them to the set (ADR 0012
//! section 8); the command line itself is `cloude_pool::cli`.

#![forbid(unsafe_code)]

fn main() -> std::process::ExitCode {
    cloude_pool::cli::run(cloude_pool::plugins::PluginSet::builtin())
}
