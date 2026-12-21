// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Documentation in `src/lib.rs` names only things that exist (#448).
//!
//! Checks the two kinds of reference that rot: a backticked entrypoint name
//! (`get_*`, `propose_*`, `register_*`, `is_*`) must be a function in the
//! source, and a backticked `tests/*.rs` path must be a file in the repository.

use std::path::PathBuf;

const SOURCE: &str = include_str!("../src/lib.rs");

fn function_names() -> Vec<&'static str> {
    let mut names = Vec::new();
    for line in SOURCE.lines() {
        let line = line.trim();
        if line.starts_with("//") {
            continue;
        }
        if let Some(at) = line.find("fn ") {
            let rest = &line[at + 3..];
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            names.push(&rest[..end]);
        }
    }
    names
}

/// Every backticked token on a documentation line.
fn documented_tokens() -> Vec<(usize, &'static str)> {
    let mut tokens = Vec::new();
    for (number, line) in SOURCE.lines().enumerate() {
        let line = line.trim();
        if !(line.starts_with("//!") || line.starts_with("///")) {
            continue;
        }
        for (index, part) in line.split('`').enumerate() {
            if index % 2 == 1 {
                tokens.push((number + 1, part));
            }
        }
    }
    tokens
}

#[test]
fn documented_entrypoints_exist() {
    let functions = function_names();
    for (line, token) in documented_tokens() {
        let name = token.trim_end_matches("()");
        let is_entrypoint = ["get_", "propose_", "register_", "is_"]
            .iter()
            .any(|prefix| name.starts_with(prefix));
        if is_entrypoint
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            assert!(
                functions.contains(&name),
                "line {line} documents `{name}`, which is not a function in the source",
            );
        }
    }
}

#[test]
fn documented_test_files_exist() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for (line, token) in documented_tokens() {
        let relative = token.strip_prefix("registry/").unwrap_or(token);
        if relative.starts_with("tests/") && relative.ends_with(".rs") {
            assert!(
                root.join(relative).is_file(),
                "line {line} documents `{token}`, which does not exist",
            );
        }
    }
}
