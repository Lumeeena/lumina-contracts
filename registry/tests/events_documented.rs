// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Every event the contract publishes is documented in `EVENTS.md` (#450).
//!
//! The indexer cannot rely on an event it cannot read about. A published topic
//! is the first element of a one-element tuple, `(Symbol::new(&env, "name"),)`,
//! in the contract code (everything before the unit-test module).

const SOURCE: &str = include_str!("../src/lib.rs");
const EVENTS: &str = include_str!("../../EVENTS.md");

fn published_topics() -> Vec<String> {
    let production = SOURCE
        .split("#[cfg(test)]\nmod ")
        .next()
        .expect("the source has a production part");
    let compact: String = production.chars().filter(|c| !c.is_whitespace()).collect();

    let mut topics = Vec::new();
    for prefix in ["(Symbol::new(&env,\"", "(Symbol::new(env,\""] {
        let mut rest = compact.as_str();
        while let Some(at) = rest.find(prefix) {
            rest = &rest[at + prefix.len()..];
            let end = rest.find('"').expect("a topic name is closed");
            if rest[end + 1..].starts_with("),)") {
                topics.push(rest[..end].to_string());
            }
        }
    }
    topics
}

fn documented_topics() -> Vec<String> {
    EVENTS
        .lines()
        .filter_map(|line| line.strip_prefix("| `"))
        .filter_map(|rest| rest.split('`').next())
        .map(str::to_string)
        .collect()
}

#[test]
fn every_published_topic_is_documented() {
    let topics = published_topics();
    assert!(topics.len() > 20, "the topic scan found too few events");

    let documented = documented_topics();
    for topic in topics {
        assert!(
            documented.contains(&topic),
            "`{topic}` is published by the contract but missing from EVENTS.md",
        );
    }
}
