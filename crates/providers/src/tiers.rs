//! Per-provider CLI arguments for each [`EffortTier`].
//!
//! Flags were verified from each CLI's `--help` on 2026-12-04 (see `docs/providers.md`,
//! "Effort tiers"):
//! - Claude Code 2.1.336: `--model <alias or full name>`, `--effort <low|medium|high|xhigh|max>`.
//! - Codex 0.174.0: `-m`/`--model`, `-c model_reasoning_effort=<low|medium|high|xhigh>`.
//! - Antigravity (`agy`) 1.5.24: `--model <id>`, `--effort <low|medium|high|xhigh|max>`.
//! - Cursor Agent 2026.12.02: `--model <id>` (no separate effort flag; effort is encoded in the
//!   model id; default model `"auto"`).

use swarm_core::{EffortTier, ProviderKind};

/// CLI arguments for running `provider` at `tier` when the agent has no explicit model configured.
pub fn tier_args(provider: ProviderKind, tier: EffortTier) -> Vec<String> {
    let raw: &[&str] = match (provider, tier) {
        (ProviderKind::Claude, EffortTier::Light) => &["--model", "sonnet", "--effort", "low"],
        (ProviderKind::Claude, EffortTier::Standard) => &["--effort", "medium"],
        (ProviderKind::Claude, EffortTier::Heavy) => &["--model", "opus", "--effort", "high"],

        (ProviderKind::Codex, EffortTier::Light) => &["-c", "model_reasoning_effort=low"],
        (ProviderKind::Codex, EffortTier::Standard) => &["-c", "model_reasoning_effort=medium"],
        (ProviderKind::Codex, EffortTier::Heavy) => &["-c", "model_reasoning_effort=high"],

        (ProviderKind::Antigravity, EffortTier::Light) => &["--effort", "low"],
        (ProviderKind::Antigravity, EffortTier::Standard) => &["--effort", "medium"],
        (ProviderKind::Antigravity, EffortTier::Heavy) => &["--effort", "high"],

        (ProviderKind::Cursor, EffortTier::Light) => &["--model", "gpt-5.3-codex-low"],
        (ProviderKind::Cursor, EffortTier::Standard) => &[],
        (ProviderKind::Cursor, EffortTier::Heavy) => &["--model", "gpt-5.3-codex-high"],
    };
    raw.iter().map(|s| (*s).to_owned()).collect()
}

/// CLI arguments for running `provider` at `tier`, preserving an agent's explicitly configured
/// model.
///
/// When `configured_model` is `Some` (and non-blank), any `--model <value>` or `-m <value>` pair
/// from the tier table is dropped while keeping effort flags.
pub fn tier_args_for(
    provider: ProviderKind,
    tier: EffortTier,
    configured_model: Option<&str>,
) -> Vec<String> {
    let args = tier_args(provider, tier);
    if configured_model.is_some_and(|m| !m.trim().is_empty()) {
        strip_model_args(args)
    } else {
        args
    }
}

fn strip_model_args(args: Vec<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        if arg == "--model" || arg == "-m" {
            let _ = iter.next();
            continue;
        }
        out.push(arg);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn claude_tier_args() {
        assert_eq!(
            tier_args(ProviderKind::Claude, EffortTier::Light),
            s(&["--model", "sonnet", "--effort", "low"])
        );
        assert_eq!(
            tier_args(ProviderKind::Claude, EffortTier::Standard),
            s(&["--effort", "medium"])
        );
        assert_eq!(
            tier_args(ProviderKind::Claude, EffortTier::Heavy),
            s(&["--model", "opus", "--effort", "high"])
        );
    }

    #[test]
    fn codex_tier_args() {
        assert_eq!(
            tier_args(ProviderKind::Codex, EffortTier::Light),
            s(&["-c", "model_reasoning_effort=low"])
        );
        assert_eq!(
            tier_args(ProviderKind::Codex, EffortTier::Standard),
            s(&["-c", "model_reasoning_effort=medium"])
        );
        assert_eq!(
            tier_args(ProviderKind::Codex, EffortTier::Heavy),
            s(&["-c", "model_reasoning_effort=high"])
        );
    }

    #[test]
    fn antigravity_tier_args() {
        assert_eq!(
            tier_args(ProviderKind::Antigravity, EffortTier::Light),
            s(&["--effort", "low"])
        );
        assert_eq!(
            tier_args(ProviderKind::Antigravity, EffortTier::Standard),
            s(&["--effort", "medium"])
        );
        assert_eq!(
            tier_args(ProviderKind::Antigravity, EffortTier::Heavy),
            s(&["--effort", "high"])
        );
    }

    #[test]
    fn cursor_tier_args() {
        assert_eq!(
            tier_args(ProviderKind::Cursor, EffortTier::Light),
            s(&["--model", "gpt-5.3-codex-low"])
        );
        assert_eq!(
            tier_args(ProviderKind::Cursor, EffortTier::Standard),
            s(&[])
        );
        assert_eq!(
            tier_args(ProviderKind::Cursor, EffortTier::Heavy),
            s(&["--model", "gpt-5.3-codex-high"])
        );
    }

    #[test]
    fn configured_model_drops_table_model_args_and_keeps_effort() {
        assert_eq!(
            tier_args_for(ProviderKind::Claude, EffortTier::Light, Some("fable")),
            s(&["--effort", "low"])
        );
        assert_eq!(
            tier_args_for(ProviderKind::Claude, EffortTier::Standard, Some("fable")),
            s(&["--effort", "medium"])
        );
        assert_eq!(
            tier_args_for(ProviderKind::Claude, EffortTier::Heavy, Some("fable")),
            s(&["--effort", "high"])
        );
        assert_eq!(
            tier_args_for(ProviderKind::Codex, EffortTier::Heavy, Some("o3")),
            s(&["-c", "model_reasoning_effort=high"])
        );
        assert_eq!(
            tier_args_for(ProviderKind::Antigravity, EffortTier::Light, Some("custom")),
            s(&["--effort", "low"])
        );
        assert_eq!(
            tier_args_for(ProviderKind::Cursor, EffortTier::Light, Some("claude-4")),
            s(&[])
        );
        assert_eq!(
            tier_args_for(ProviderKind::Cursor, EffortTier::Heavy, Some("claude-4")),
            s(&[])
        );
        // None and blank configured model keep the table's model args.
        assert_eq!(
            tier_args_for(ProviderKind::Claude, EffortTier::Heavy, None),
            s(&["--model", "opus", "--effort", "high"])
        );
        assert_eq!(
            tier_args_for(ProviderKind::Claude, EffortTier::Heavy, Some("   ")),
            s(&["--model", "opus", "--effort", "high"])
        );
    }

    #[test]
    fn strip_model_args_handles_both_long_and_short_flags() {
        assert_eq!(
            strip_model_args(s(&["-m", "o3", "-c", "model_reasoning_effort=high"])),
            s(&["-c", "model_reasoning_effort=high"])
        );
        assert_eq!(
            strip_model_args(s(&["--effort", "low", "--model", "sonnet"])),
            s(&["--effort", "low"])
        );
    }
}
