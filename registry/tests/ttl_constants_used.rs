// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Guards against unused TTL constants (#460).
//!
//! A `*_TTL_*` constant that nothing reads reads as a control that does not
//! exist. Every such constant in the production sources must be used at least
//! once outside its own definition and outside comments.

/// The production sources, concatenated. Constants are declared in `lib.rs`
/// and read by the modules the entrypoints delegate to.
fn source() -> String {
    [
        include_str!("../src/lib.rs"),
        include_str!("../src/governance.rs"),
        include_str!("../src/staking.rs"),
    ]
    .concat()
}

fn declared_ttl_constants(source: &str) -> Vec<&str> {
    let mut names = Vec::new();
    for line in source.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("pub const ") {
            if let Some((name, _)) = rest.split_once(':') {
                if name.contains("_TTL_") {
                    names.push(name.trim());
                }
            }
        }
    }
    names
}

#[test]
fn every_ttl_constant_is_used() {
    let source = source();
    let names = declared_ttl_constants(&source);
    assert!(!names.is_empty());

    for name in names {
        // Another constant defined in terms of this one counts as a use (the
        // per-key policies alias `LONG_LIVED_TTL_*`); its own definition does not.
        let own_definition = format!("pub const {name}:");
        let used = source.lines().any(|line| {
            let line = line.trim();
            !line.starts_with("//") && !line.starts_with(&own_definition) && line.contains(name)
        });
        assert!(used, "{name} is defined but never used");
    }
}

#[test]
fn removed_persistent_ttl_constants_stay_removed() {
    assert!(!source().contains("PERSISTENT_TTL_THRESHOLD"));
    assert!(!source().contains("PERSISTENT_TTL_BUMP"));
}
