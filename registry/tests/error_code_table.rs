// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! The error-code table in `src/lib.rs` matches the `RegistryError` enum (#447).
//!
//! Error codes cross the contract boundary as bare numbers, so the table is
//! the documentation a consumer has. Every variant needs exactly one row, and
//! a remedy must not send a reader to an entrypoint that does not exist.

const SOURCE: &str = include_str!("../src/lib.rs");

/// `(code, name, remedy)` for each row of the error-code table.
fn table_rows() -> Vec<(u32, &'static str, &'static str)> {
    let mut rows = Vec::new();
    for line in SOURCE.lines() {
        let Some(rest) = line.strip_prefix("/// | ") else {
            continue;
        };
        let cells: Vec<&str> = rest.split(" | ").collect();
        if cells.len() < 4 {
            continue;
        }
        let Ok(code) = cells[0].trim().parse::<u32>() else {
            continue;
        };
        let name = cells[1].trim().trim_matches('`');
        rows.push((code, name, cells[3].trim_end_matches(" |")));
    }
    rows
}

/// `(code, name)` for each variant of `RegistryError`.
fn enum_variants() -> Vec<(u32, &'static str)> {
    let body = SOURCE
        .split("pub enum RegistryError {")
        .nth(1)
        .expect("RegistryError is declared");
    let body = body.split("\n}").next().expect("the enum is closed");
    body.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("//"))
        .filter_map(|line| {
            let (name, code) = line.strip_suffix(',')?.split_once(" = ")?;
            Some((code.parse().ok()?, name))
        })
        .collect()
}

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

#[test]
fn every_variant_has_exactly_one_row() {
    let rows = table_rows();
    let variants = enum_variants();
    assert!(!variants.is_empty());

    for (code, name) in &variants {
        let matching = rows
            .iter()
            .filter(|(row_code, row_name, _)| row_code == code && row_name == name)
            .count();
        assert_eq!(matching, 1, "{name} = {code} needs exactly one table row");
    }
    assert_eq!(
        rows.len(),
        variants.len(),
        "the table has a row with no variant"
    );
}

#[test]
fn remedies_name_only_entrypoints_that_exist() {
    let functions = function_names();
    for (code, _, remedy) in table_rows() {
        for (index, part) in remedy.split('`').enumerate() {
            if index % 2 == 0 {
                continue;
            }
            let name = part.trim_end_matches("()");
            let is_entrypoint =
                name.starts_with("propose_") || name.starts_with("get_") || name.starts_with("is_");
            if is_entrypoint && name.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
                assert!(
                    functions.contains(&name),
                    "the remedy for code {code} names `{name}`, which does not exist",
                );
            }
        }
    }
}
