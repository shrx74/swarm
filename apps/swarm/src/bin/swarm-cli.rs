//! Bundled `swarm-cli` binary so dist ships app + CLI in one package.
#![forbid(unsafe_code)]

fn main() -> std::process::ExitCode {
    swarm_cli::entry::entry()
}
