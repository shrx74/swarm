//! Process runner, profile dirs, atomic writes, Windows job objects.
//!
//! Layer: L1. May depend only on lower layers (see `CLAUDE.md`).
#![forbid(unsafe_code)]

pub mod fs;
pub mod open_url;
pub mod process;
pub mod profiles;
pub mod program;
pub mod prompt_file;
pub mod pty;

/// Architectural layer of this crate (used by layering tests).
pub const LAYER: u8 = 1;

#[cfg(test)]
mod tests {
    #[test]
    fn layer_is_set() {
        assert_eq!(super::LAYER, 1);
    }
}
