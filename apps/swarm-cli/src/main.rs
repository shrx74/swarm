//! Project Swarm headless CLI.
#![forbid(unsafe_code)]

fn main() -> std::process::ExitCode {
    swarm_cli::entry::entry()
}
