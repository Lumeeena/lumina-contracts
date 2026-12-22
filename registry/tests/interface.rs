// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Locks the contract's exported interface against accidental change.
//!
//! Every public method on [`crate::LuminaRegistry`] is an on-chain interface
//! that external consumers, off-chain indexers and the examples/registry-
//! registrant bind to. A renamed parameter or a new argument is a breaking
//! change for all of them, and without this test it only surfaces when
//! something downstream fails.
//!
//! The test reads the contract spec out of the *built* wasm (the same
//! `contractspecv0` section `stellar contract bindings` and `contractimport!`
//! consume), renders it as plain text, and compares it with the checked-in
//! `registry/interface.snap`. Doc comments are left out: rewording one is not
//! an interface change.
//!
//! To accept an intended change, rebuild the wasm and regenerate the snapshot:
//!
//! ```bash
//! stellar contract build && UPDATE_INTERFACE_SNAPSHOT=1 cargo test --test interface
//! ```
//! then commit `registry/interface.snap` alongside the change so the diff is
//! reviewed with it.

use soroban_sdk::xdr::{ScSpecEntry, ScSpecTypeDef, ScSpecUdtUnionCaseV0};
use std::path::PathBuf;

const UPDATE_ENV: &str = "UPDATE_INTERFACE_SNAPSHOT";

fn manifest_path(parts: &[&str]) -> PathBuf {
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.extend(parts);
    path
}

fn render_type(ty: &ScSpecTypeDef) -> String {
    match ty {
        ScSpecTypeDef::Option(o) => format!("Option<{}>", render_type(&o.value_type)),
        ScSpecTypeDef::Result(r) => format!(
            "Result<{}, {}>",
            render_type(&r.ok_type),
            render_type(&r.error_type)
        ),
        ScSpecTypeDef::Vec(v) => format!("Vec<{}>", render_type(&v.element_type)),
        ScSpecTypeDef::Map(m) => format!(
            "Map<{}, {}>",
            render_type(&m.key_type),
            render_type(&m.value_type)
        ),
        ScSpecTypeDef::Tuple(t) => format!(
            "({})",
            t.value_types
                .iter()
                .map(render_type)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        ScSpecTypeDef::BytesN(b) => format!("BytesN<{}>", b.n),
        ScSpecTypeDef::Udt(u) => u.name.to_utf8_string_lossy(),
        leaf => leaf.name().to_string(),
    }
}

/// One line per exported item, sorted so that moving code around in `lib.r`
/// does not register as a change. Order *inside* an item (argument order,
/// field order, enum values) is kept, since that is part of the contract.
fn render_interface(entries: &[ScSpecEntry]) -> String {
    let mut lines: Vec<String> = entries
        .iter()
        .map(|entry| match entry {
            ScSpecEntry::FunctionV0(f) => {
                let args = f
                    .inputs
                    .iter()
                    .map(|i| {
                        format!(
                            "{}: {}",
                            i.name.to_utf8_string_lossy(),
                            render_type(&i.type_)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let ret = match f.outputs.first() {
                    Some(out) => format!(" -> {}", render_type(out)),
                    None => String::new(),
                };
                format!("fn {}({}){}", f.name.0.to_utf8_string_lossy(), args, ret)
            }
            ScSpecEntry::UdtStructV0(s) => {
                let fields = s
                    .fields
                    .iter()
                    .map(|f| {
                        format!(
                            "{}: {}",
                            f.name.to_utf8_string_lossy(),
                            render_type(&f.type_)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("struct {} {{ {} }}", s.name.to_utf8_string_lossy(), fields)
            }
            ScSpecEntry::UdtUnionV0(u) => {
                let cases = u
                    .cases
                    .iter()
                    .map(|c| match c {
                        ScSpecUdtUnionCaseV0::VoidV0(v) => v.name.to_utf8_string_lossy(),
                        ScSpecUdtUnionCaseV0::TupleV0(t) => format!(
                            "{}({})",
                            t.name.to_utf8_string_lossy(),
                            t.type_
                                .iter()
                                .map(render_type)
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("union {} {{ {} }}", u.name.to_utf8_string_lossy(), cases)
            }
            ScSpecEntry::UdtEnumV0(e) => {
                let cases = e
                    .cases
                    .iter()
                    .map(|c| format!("{} = {}", c.name.to_utf8_string_lossy(), c.value))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("enum {} {{ {} }}", e.name.to_utf8_string_lossy(), cases)
            }
            ScSpecEntry::UdtErrorEnumV0(e) => {
                let cases = e
                    .cases
                    .iter()
                    .map(|c| format!("{} = {}", c.name.to_utf8_string_lossy(), c.value))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("error {} {{ {} }}", e.name.to_utf8_string_lossy(), cases)
            }
            ScSpecEntry::EventV0(e) => {
                let topics = e
                    .prefix_topics
                    .iter()
                    .map(|t| t.0.to_utf8_string_lossy())
                    .collect::<Vec<_>>()
                    .join(", ");
                let params = e
                    .params
                    .iter()
                    .map(|p| {
                        let location = match p.location {
                            soroban_sdk::xdr::ScSpecEventParamLocationV0::Data => "data",
                            soroban_sdk::xdr::ScSpecEventParamLocationV0::TopicList => "topic",
                        };
                        format!(
                            "{}: {} {}",
                            p.name.to_utf8_string_lossy(),
                            render_type(&p.type_),
                            location
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "event {} topics[{}] {:?}({})",
                    e.name.to_utf8_string_lossy(),
                    topics,
                    e.data_format,
                    params
                )
            }
        })
        .collect();
    lines.sort();
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

#[test]
fn exported_interface_matches_snapshot() {
    let wasm_path = manifest_path(&[
        "..",
        "target",
        "wasm32v1-none",
        "release",
        "lumina_registry.wasm",
    ]);
    let wasm = std::fs::read(&wasm_path).unwrap_or_else(|e| {
        panic!(
            "cannot read {} ({e}). Run `stellar contract build` first.",
            wasm_path.display()
        )
    });
    let entries = soroban_spec::read::from_wasm(&wasm).expect("wasm has no readable contract spec");
    let actual = render_interface(&entries);

    let snap_path = manifest_path(&["interface.snap"]);
    if std::env::var_os(UPDATE_ENV).is_some() {
        std::fs::write(&snap_path, &actual).expect("write interface snapshot");
        return;
    }

    let expected = std::fs::read_to_string(&snap_path).unwrap_or_default();
    if actual == expected {
        return;
    }

    let expected_lines: Vec<&str> = expected.lines().collect();
    let actual_lines: Vec<&str> = actual.lines().collect();
    let mut diff = String::new();
    for line in &expected_lines {
        if !actual_lines.contains(line) {
            diff.push_str(&format!("- {line}\n"));
        }
    }
    for line in &actual_lines {
        if !expected_lines.contains(line) {
            diff.push_str(&format!("+ {line}\n"));
        }
    }
    panic!(
        "\nThe registry's exported interface changed. Every consumer binds to it, so this \
         is a breaking change unless it is purely additive.\n\n{diff}\n\
         If the change is intended, accept it with:\n\n    \
         {UPDATE_ENV}=1 cargo test --test interface\n\n\
         and commit registry/interface.snap with it.\n"
    );
}
