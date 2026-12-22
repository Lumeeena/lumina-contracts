// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Helpers shared by the registry's integration tests.
//!
//! The SDK's event API hands back XDR events, not typed `(emitter, topics,
//! data)` tuples, so payload checks build the expected event from literal
//! values and compare it with what the host recorded.

#![allow(dead_code)]

use soroban_sdk::testutils::Events;
use soroban_sdk::{xdr, Address, Env, IntoVal, Symbol, TryFromVal, Val, Vec};

/// The XDR form of the event `topic` emitted by `emitter` with `data`, built
/// the way the host records it. The field order it pins is the order of the
/// tuple the caller passes in.
pub fn expected_event(
    env: &Env,
    emitter: &Address,
    topic: &str,
    data: impl IntoVal<Env, Val>,
) -> xdr::ContractEvent {
    let topics: Vec<Val> = Vec::from_array(env, [Symbol::new(env, topic).to_val()]);
    let data = xdr::ScVal::try_from_val(env, &data.into_val(env)).unwrap();
    let contract_id = match xdr::ScVal::try_from_val(env, &emitter.to_val()).unwrap() {
        xdr::ScVal::Address(xdr::ScAddress::Contract(id)) => id,
        other => panic!("expected a contract address, got {other:?}"),
    };
    xdr::ContractEvent {
        ext: xdr::ExtensionPoint::V0,
        type_: xdr::ContractEventType::Contract,
        contract_id: Some(contract_id),
        body: xdr::ContractEventBody::V0(xdr::ContractEventV0 {
            topics: topics.into(),
            data,
        }),
    }
}

/// Whether the last invocation emitted `expected`. `events().all()` only
/// covers the most recent invocation, so call this before any further call.
pub fn emitted(env: &Env, expected: &xdr::ContractEvent) -> bool {
    env.events().all().events().iter().any(|e| e == expected)
}

/// Whether the last invocation emitted an event from `emitter` whose first
/// topic is `topic`, whatever its payload.
pub fn emitted_topic(env: &Env, emitter: &Address, topic: &str) -> bool {
    let topic = xdr::ScVal::try_from_val(env, &Symbol::new(env, topic)).unwrap();
    env.events()
        .all()
        .filter_by_contract(emitter)
        .events()
        .iter()
        .any(|e| match &e.body {
            xdr::ContractEventBody::V0(body) => body.topics.first() == Some(&topic),
        })
}
