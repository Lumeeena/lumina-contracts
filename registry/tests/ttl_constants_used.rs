// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Guards against unused TTL constants (#460).
//!
//! A `*_TTL_*` constant that nothing reads reads as a control that does not
//! exist. Every such constant in `src/lib.rs` must be used at least once
//! outside its own definition and outside comments.

const SOURCE: &str = include_str!("../src/lib.rs");

fn declared_ttl_constants() -> Vec<&'static str> {
    let mut names = Vec::new();
    for line in SOURCE.lines() {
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
    let names = declared_ttl_constants();
    assert!(!names.is_empty());

    for name in names {
        // Another constant defined in terms of this one counts as a use (the
        // per-key policies alias `LONG_LIVED_TTL_*`); its own definition does not.
        let own_definition = format!("pub const {name}:");
        let used = SOURCE.lines().any(|line| {
            let line = line.trim();
            !line.starts_with("//") && !line.starts_with(&own_definition) && line.contains(name)
        });
        assert!(used, "{name} is defined but never used");
    }
}

#[test]
fn removed_persistent_ttl_constants_stay_removed() {
    assert!(!SOURCE.contains("PERSISTENT_TTL_THRESHOLD"));
    assert!(!SOURCE.contains("PERSISTENT_TTL_BUMP"));
}
