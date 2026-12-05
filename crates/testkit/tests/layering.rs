//! M0.9: enforce the crate layering from `CLAUDE.md` by reading every workspace manifest.
//!
//! Rules:
//! - A crate's `[dependencies]` / `[build-dependencies]` may name only workspace crates in a
//!   strictly lower layer.
//! - `swarm-testkit` may appear only in `[dev-dependencies]`.
//! - Only `swarm-ui` may depend on `egui` / `eframe` (any dependency table).
//! - Every workspace member must have a layer in `LAYERS`, so a new crate cannot dodge the check.

// Test-only file: panicking on a malformed manifest is the desired failure.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::path::{Path, PathBuf};

/// (package name, layer). `None` = test-only crate, never a normal dependency.
const LAYERS: &[(&str, Option<u8>)] = &[
    ("swarm-core", Some(0)),
    ("swarm-platform", Some(1)),
    ("swarm-git", Some(2)),
    ("swarm-providers", Some(2)),
    ("swarm-locks", Some(2)),
    ("swarm-store", Some(2)),
    ("swarm-studio", Some(2)),
    ("swarm-engine", Some(3)),
    ("swarm-ui", Some(4)),
    ("swarm", Some(5)),
    ("swarm-cli", Some(5)),
    ("swarm-testkit", None),
];

const GUI_CRATES: &[&str] = &["egui", "eframe"];
const GUI_ALLOWED: &str = "swarm-ui";

/// Same-layer edges allowed so dist can ship `swarm` + `swarm-cli` from one package (M7.8).
const SAME_LAYER_ALLOWED: &[(&str, &str)] = &[("swarm", "swarm-cli")];

fn layer_of(name: &str) -> Option<Option<u8>> {
    LAYERS.iter().find(|(n, _)| *n == name).map(|(_, l)| *l)
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn read_toml(path: &Path) -> toml::Table {
    let text = std::fs::read_to_string(path).unwrap();
    text.trim_start_matches('\u{feff}').parse().unwrap()
}

fn dep_names(manifest: &toml::Table, table: &str) -> Vec<String> {
    manifest
        .get(table)
        .and_then(|t| t.as_table())
        .map(|t| {
            t.iter()
                .map(|(key, val)| {
                    // `foo = { package = "bar" }` renames: the real crate is `bar`.
                    val.get("package")
                        .and_then(|p| p.as_str())
                        .unwrap_or(key)
                        .to_owned()
                })
                .collect()
        })
        .unwrap_or_default()
}

struct Member {
    name: String,
    manifest: toml::Table,
}

fn members() -> Vec<Member> {
    let root = workspace_root();
    let ws = read_toml(&root.join("Cargo.toml"));
    let paths = ws["workspace"]["members"].as_array().unwrap();
    paths
        .iter()
        .map(|p| {
            let manifest = read_toml(&root.join(p.as_str().unwrap()).join("Cargo.toml"));
            let name = manifest["package"]["name"].as_str().unwrap().to_owned();
            Member { name, manifest }
        })
        .collect()
}

fn violations() -> Vec<String> {
    let mut errors = Vec::new();
    for m in members() {
        let Some(my_layer) = layer_of(&m.name) else {
            errors.push(format!("{}: not in the LAYERS table", m.name));
            continue;
        };
        for table in ["dependencies", "build-dependencies", "dev-dependencies"] {
            for dep in dep_names(&m.manifest, table) {
                if GUI_CRATES.contains(&dep.as_str()) && m.name != GUI_ALLOWED {
                    errors.push(format!(
                        "{}: depends on {dep}; only {GUI_ALLOWED} may",
                        m.name
                    ));
                }
                if table == "dev-dependencies" {
                    continue;
                }
                match (layer_of(&dep), my_layer) {
                    (None, _) => {} // external crate
                    (Some(None), _) => errors.push(format!(
                        "{}: {dep} is test-only; use [dev-dependencies]",
                        m.name
                    )),
                    (Some(Some(_)), None) => {} // testkit may use any layer
                    (Some(Some(dl)), Some(ml)) if dl >= ml => {
                        if SAME_LAYER_ALLOWED
                            .iter()
                            .any(|(from, to)| *from == m.name && *to == dep)
                        {
                            continue;
                        }
                        errors.push(format!(
                            "{} (L{ml}) depends on {dep} (L{dl}); only lower layers allowed",
                            m.name
                        ));
                    }
                    _ => {}
                }
            }
        }
    }
    errors
}

#[test]
fn workspace_respects_layers() {
    let errors = violations();
    assert!(
        errors.is_empty(),
        "layering violations:\n{}",
        errors.join("\n")
    );
}

#[test]
fn every_layered_crate_is_a_member() {
    let names: Vec<String> = members().into_iter().map(|m| m.name).collect();
    for (name, _) in LAYERS {
        assert!(
            names.iter().any(|n| n == name),
            "{name} missing from workspace"
        );
    }
}
