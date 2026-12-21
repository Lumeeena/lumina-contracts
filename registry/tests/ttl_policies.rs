// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Every long-lived TTL constant follows the one shared policy (#461).
//!
//! The key families used to repeat `518_400` and `3_110_400`. They now name
//! `LONG_LIVED_TTL_*`, and this test pins that the values did not change.

use lumina_registry::{
    ALLOWLISTED_TTL_EXTEND_TO, ALLOWLISTED_TTL_THRESHOLD, CATEGORIES_TTL_EXTEND_TO,
    CATEGORIES_TTL_THRESHOLD, LONG_LIVED_TTL_EXTEND_TO, LONG_LIVED_TTL_THRESHOLD,
    REGISTRATION_WINDOW_TTL_EXTEND_TO, REGISTRATION_WINDOW_TTL_THRESHOLD, STAKE_TTL_EXTEND_TO,
    STAKE_TTL_THRESHOLD,
};

#[test]
fn the_shared_policy_keeps_its_original_values() {
    assert_eq!(LONG_LIVED_TTL_THRESHOLD, 518_400);
    assert_eq!(LONG_LIVED_TTL_EXTEND_TO, 3_110_400);
}

#[test]
fn every_key_family_follows_the_shared_policy() {
    for threshold in [
        CATEGORIES_TTL_THRESHOLD,
        STAKE_TTL_THRESHOLD,
        ALLOWLISTED_TTL_THRESHOLD,
        REGISTRATION_WINDOW_TTL_THRESHOLD,
    ] {
        assert_eq!(threshold, LONG_LIVED_TTL_THRESHOLD);
    }
    for extend_to in [
        CATEGORIES_TTL_EXTEND_TO,
        STAKE_TTL_EXTEND_TO,
        ALLOWLISTED_TTL_EXTEND_TO,
        REGISTRATION_WINDOW_TTL_EXTEND_TO,
    ] {
        assert_eq!(extend_to, LONG_LIVED_TTL_EXTEND_TO);
    }
}
