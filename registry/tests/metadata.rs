// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Categories, tags, metadata and superseded-by.

mod common;

use common::*;

#[test]
fn update_metadata_by_owner_succeeds() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let name = String::from_str(&env, "Renamed Protocol");
    let desc = String::from_str(&env, "A corrected description");
    client.update_metadata(&owner, &target, &name, &desc);
    assert_eq!(client.get_contract(&target).name, name);
}

#[test]
fn update_metadata_rejects_non_owner() {
    let (env, client, _admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    let stranger = Address::generate(&env);
    assert_eq!(
        client.try_update_metadata(
            &stranger,
            &target,
            &String::from_str(&env, "X"),
            &String::from_str(&env, "X"),
        ),
        Err(Ok(RegistryError::NotOwner))
    );
}

#[test]
fn metadata_uri_updated_event_payload_is_contract_then_owner() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);

    client.update_metadata_uri(
        &owner,
        &target,
        &Some(String::from_str(&env, "ipfs://example-metadata")),
    );

    // The published payload is `(contract_id, owner)`; the URI itself
    // is not part of the event.
    let expected = expected_event(
        &env,
        &client.address,
        "metadata_uri_updated",
        (target, owner),
    );
    assert_eq!(emitted_count(&env, &expected), 1);
}

#[test]
fn register_contract_populates_owner_index() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    assert_eq!(client.get_contracts_by_owner(&owner, &0, &10).len(), 0);
    let target = register_for(&env, &client, &owner);
    let entries = client.get_contracts_by_owner(&owner, &0, &10);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries.get(0).unwrap().contract_id, target);
}

#[test]
fn update_metadata_succeeds_with_real_owner_signature() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let name = String::from_str(&env, "Signed Rename");
    let desc = String::from_str(&env, "Signed Rename");

    env.mock_auths(&[MockAuth {
        address: &owner,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "update_metadata",
            args: (owner.clone(), target.clone(), name.clone(), desc.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.update_metadata(&owner, &target, &name, &desc);
    assert_single_auth(
        &env,
        &owner,
        &client.address,
        "update_metadata",
        (owner.clone(), target.clone(), name.clone(), desc.clone()).into_val(&env),
        std::vec![],
    );
    assert_eq!(client.get_contract(&target).name, name);
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn update_metadata_without_owner_signature_panics() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let stranger = Address::generate(&env);
    let name = String::from_str(&env, "Unsigned Rename");
    let desc = String::from_str(&env, "Unsigned Rename");

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "update_metadata",
            args: (owner.clone(), target.clone(), name.clone(), desc.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.update_metadata(&owner, &target, &name, &desc);
}

#[test]
fn registration_requires_at_least_one_category() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let target = Address::generate(&env);

    assert_eq!(
        client.try_register_contract(
            &owner,
            &target,
            &String::from_str(&env, "Uncategorized"),
            &String::from_str(&env, "Uncategorized"),
            &Vec::new(&env),
        ),
        Err(Ok(RegistryError::NoCategories)),
    );
    assert!(!client.is_registered(&target));
}

#[test]
fn registration_records_its_categories() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let target = register_in(&env, &client, &owner, &[Category::DeFi, Category::Payments]);

    let recorded = client.get_categories(&target);
    assert_eq!(recorded.len(), 2);
    assert!(recorded.contains(Category::DeFi));
    assert!(recorded.contains(Category::Payments));
}

#[test]
fn categories_survive_a_ledger_advance_past_the_default_ttl() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let target = register_in(&env, &client, &owner, &[Category::DeFi, Category::Payments]);
    let default_ttl = env.ledger().get().min_persistent_entry_ttl;

    keep_instance_live_for_categories(&env, &client);
    advance_ledger(&env, default_ttl + 1_000);

    let recorded = client.get_categories(&target);
    assert_eq!(recorded.len(), 2);
    assert!(recorded.contains(Category::DeFi));
    assert!(recorded.contains(Category::Payments));
}

#[test]
fn duplicate_categories_are_collapsed() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let target = register_in(
        &env,
        &client,
        &owner,
        &[Category::Gaming, Category::Gaming, Category::Gaming],
    );

    assert_eq!(client.get_categories(&target).len(), 1);
    // And the index lists it once, not three times.
    assert_eq!(
        client
            .get_active_contracts_by_category(&Category::Gaming, &0, &10)
            .len(),
        1
    );
}

#[test]
fn a_multi_category_registration_is_discoverable_under_each() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let target = register_in(&env, &client, &owner, &[Category::DeFi, Category::Oracle]);

    for category in [Category::DeFi, Category::Oracle] {
        let page = client.get_active_contracts_by_category(&category, &0, &10);
        assert_eq!(page.len(), 1);
        assert_eq!(page.get(0).unwrap().contract_id, target);
    }
}

#[test]
fn multi_category_query_deduplicates_and_paginates_the_combined_result() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let shared = register_in(&env, &client, &owner, &[Category::DeFi, Category::Payments]);
    let defi_only = register_in(&env, &client, &owner, &[Category::DeFi]);
    let payments_only = register_in(&env, &client, &owner, &[Category::Payments]);
    register_in(&env, &client, &owner, &[Category::Gaming]);

    // Repeating a category must not repeat any registration. The first
    // category determines the stable order, then unseen entries from each
    // later category are appended.
    let categories = cats(&env, &[Category::DeFi, Category::Payments, Category::DeFi]);
    let all = client.get_contracts_by_categories(&categories, &0, &10);
    assert_eq!(all.len(), 3);
    assert_eq!(all.get(0).unwrap().contract_id, shared);
    assert_eq!(all.get(1).unwrap().contract_id, defi_only);
    assert_eq!(all.get(2).unwrap().contract_id, payments_only);

    let page = client.get_contracts_by_categories(&categories, &1, &1);
    assert_eq!(page.len(), 1);
    assert_eq!(page.get(0).unwrap().contract_id, defi_only);
    assert_eq!(
        client
            .get_contracts_by_categories(&categories, &2, &10)
            .get(0)
            .unwrap()
            .contract_id,
        payments_only,
    );
    assert_eq!(
        client
            .get_contracts_by_categories(&categories, &3, &1)
            .len(),
        0,
    );
    assert_eq!(
        client.try_get_contracts_by_categories(&Vec::new(&env), &0, &10),
        Err(Ok(RegistryError::NoCategories)),
    );
}

#[test]
fn category_listing_excludes_other_categories() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let defi = register_in(&env, &client, &owner, &[Category::DeFi]);
    let gaming = register_in(&env, &client, &owner, &[Category::Gaming]);

    let defi_page = client.get_active_contracts_by_category(&Category::DeFi, &0, &10);
    assert!(page_contains(&defi_page, &defi));
    assert!(!page_contains(&defi_page, &gaming));

    let gaming_page = client.get_active_contracts_by_category(&Category::Gaming, &0, &10);
    assert!(page_contains(&gaming_page, &gaming));
    assert!(!page_contains(&gaming_page, &defi));
}

#[test]
fn an_unused_category_returns_an_empty_page() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    register_in(&env, &client, &owner, &[Category::DeFi]);

    assert_eq!(
        client
            .get_active_contracts_by_category(&Category::Dao, &0, &10)
            .len(),
        0
    );
    // Including on a completely empty registry.
    let (_env2, empty, _a) = setup();
    assert_eq!(
        empty
            .get_active_contracts_by_category(&Category::DeFi, &0, &10)
            .len(),
        0
    );
}

#[test]
fn deactivation_removes_a_contract_from_category_browsing() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let target = register_in(&env, &client, &owner, &[Category::Identity]);

    assert_eq!(
        client
            .get_active_contracts_by_category(&Category::Identity, &0, &10)
            .len(),
        1
    );

    client.deactivate(&owner, &target);

    // Filtered out of browsing, exactly like the global listing...
    assert_eq!(
        client
            .get_active_contracts_by_category(&Category::Identity, &0, &10)
            .len(),
        0
    );
    assert_eq!(client.get_active_contracts(&0, &10).len(), 0);
    // ...but still recorded against the registration, because `deactivate`
    // does not rewrite category indices.
    assert_eq!(client.get_categories(&target).len(), 1);
}

#[test]
fn category_pagination_matches_the_global_listing() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    for _ in 0..5 {
        register_in(&env, &client, &owner, &[Category::Nft]);
    }
    // A registration in another category must not leak into the pages.
    register_in(&env, &client, &owner, &[Category::Gaming]);

    assert_eq!(
        client
            .get_active_contracts_by_category(&Category::Nft, &0, &10)
            .len(),
        5
    );
    assert_eq!(
        client
            .get_active_contracts_by_category(&Category::Nft, &0, &2)
            .len(),
        2
    );
    assert_eq!(
        client
            .get_active_contracts_by_category(&Category::Nft, &2, &2)
            .len(),
        2
    );
    assert_eq!(
        client
            .get_active_contracts_by_category(&Category::Nft, &4, &2)
            .len(),
        1
    );
    assert_eq!(
        client
            .get_active_contracts_by_category(&Category::Nft, &5, &2)
            .len(),
        0
    );
    assert_eq!(
        client
            .get_active_contracts_by_category(&Category::Nft, &99, &2)
            .len(),
        0
    );
}

#[test]
fn category_pages_are_in_registration_order() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let first = register_in(&env, &client, &owner, &[Category::Dao]);
    let second = register_in(&env, &client, &owner, &[Category::Dao]);
    let third = register_in(&env, &client, &owner, &[Category::Dao]);

    let at = |offset: u32| {
        client
            .get_active_contracts_by_category(&Category::Dao, &offset, &1)
            .get(0)
            .unwrap()
            .contract_id
    };
    assert_eq!(at(0), first);
    assert_eq!(at(1), second);
    assert_eq!(at(2), third);
}

#[test]
fn category_paging_is_identical_to_the_global_listing_over_the_same_set() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);

    // Every registration goes in one category, so the category index and
    // the global index hold the same addresses in the same order. Any
    // divergence between the two queries is then a real difference in
    // paging semantics rather than a difference in the data.
    let mut registered = Vec::new(&env);
    for _ in 0..6 {
        registered.push_back(register_in(&env, &client, &owner, &[Category::Oracle]));
    }

    // A hole in the middle and one at the very end, so the comparison
    // covers pages that span skipped entries and pages that run off the
    // end of the index.
    client.deactivate(&owner, &registered.get(2).unwrap());
    client.deactivate(&owner, &registered.get(5).unwrap());

    for offset in 0..8u32 {
        for limit in 0..8u32 {
            assert_eq!(
                client.get_active_contracts_by_category(&Category::Oracle, &offset, &limit),
                client.get_active_contracts(&offset, &limit),
                "category paging diverged at offset {offset} limit {limit}",
            );
        }
    }

    // And the shared behaviour is the one worth naming: `offset` indexes
    // the raw index, while deactivated entries are stepped over without
    // consuming `limit`.
    let page = client.get_active_contracts_by_category(&Category::Oracle, &2, &2);
    assert_eq!(page.len(), 2);
    assert_eq!(page.get(0).unwrap().contract_id, registered.get(3).unwrap());
    assert_eq!(page.get(1).unwrap().contract_id, registered.get(4).unwrap());
}

#[test]
fn set_categories_moves_a_registration_between_categories() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let target = register_in(&env, &client, &owner, &[Category::DeFi]);

    client.set_categories(&owner, &target, &cats(&env, &[Category::Payments]));

    assert_eq!(
        client
            .get_active_contracts_by_category(&Category::DeFi, &0, &10)
            .len(),
        0
    );
    let page = client.get_active_contracts_by_category(&Category::Payments, &0, &10);
    assert_eq!(page.len(), 1);
    assert_eq!(page.get(0).unwrap().contract_id, target);
    assert_eq!(
        client.get_categories(&target),
        cats(&env, &[Category::Payments])
    );
}

#[test]
fn set_categories_keeps_the_ones_that_are_retained() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let target = register_in(&env, &client, &owner, &[Category::DeFi, Category::Oracle]);

    client.set_categories(
        &owner,
        &target,
        &cats(&env, &[Category::DeFi, Category::Dao]),
    );

    assert_eq!(
        client
            .get_active_contracts_by_category(&Category::DeFi, &0, &10)
            .len(),
        1
    );
    assert_eq!(
        client
            .get_active_contracts_by_category(&Category::Dao, &0, &10)
            .len(),
        1
    );
    assert_eq!(
        client
            .get_active_contracts_by_category(&Category::Oracle, &0, &10)
            .len(),
        0
    );
}

#[test]
fn set_categories_does_not_duplicate_an_unchanged_category() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let target = register_in(&env, &client, &owner, &[Category::Gaming]);

    client.set_categories(&owner, &target, &cats(&env, &[Category::Gaming]));

    assert_eq!(
        client
            .get_active_contracts_by_category(&Category::Gaming, &0, &10)
            .len(),
        1
    );
    assert_eq!(client.get_categories(&target).len(), 1);
}

#[test]
fn set_categories_is_owner_only() {
    let (env, client, admin) = setup();
    let owner = Address::generate(&env);
    let target = register_in(&env, &client, &owner, &[Category::DeFi]);
    let stranger = Address::generate(&env);

    assert_eq!(
        client.try_set_categories(&stranger, &target, &cats(&env, &[Category::Gaming])),
        Err(Ok(RegistryError::NotOwner)),
    );
    // Not even the admin — how a project files itself is its own business,
    // exactly as with `update_metadata`.
    assert_eq!(
        client.try_set_categories(&admin, &target, &cats(&env, &[Category::Gaming])),
        Err(Ok(RegistryError::NotOwner)),
    );
    assert_eq!(
        client.get_categories(&target),
        cats(&env, &[Category::DeFi])
    );
}

#[test]
fn set_categories_rejects_an_empty_selection() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let target = register_in(&env, &client, &owner, &[Category::DeFi]);

    assert_eq!(
        client.try_set_categories(&owner, &target, &Vec::new(&env)),
        Err(Ok(RegistryError::NoCategories)),
    );
    assert_eq!(client.get_categories(&target).len(), 1);
}

#[test]
fn set_categories_rejects_an_unregistered_contract() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let unregistered = Address::generate(&env);

    assert_eq!(
        client.try_set_categories(&owner, &unregistered, &cats(&env, &[Category::DeFi])),
        Err(Ok(RegistryError::ContractNotFound)),
    );
}

#[test]
fn set_categories_survives_a_transfer_of_ownership() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);
    let target = register_in(&env, &client, &owner, &[Category::DeFi]);
    let new_owner = Address::generate(&env);

    transfer_by_owner(&client, &owner, &target, &new_owner);

    // The old owner has lost the right to refile it; the new one has it.
    assert_eq!(
        client.try_set_categories(&owner, &target, &cats(&env, &[Category::Gaming])),
        Err(Ok(RegistryError::NotOwner)),
    );
    client.set_categories(&new_owner, &target, &cats(&env, &[Category::Gaming]));
    assert_eq!(
        client.get_categories(&target),
        cats(&env, &[Category::Gaming])
    );
}

#[test]
fn owner_can_set_superseded_by_and_profile_surfaces_it() {
    let (env, client, _admin) = setup();
    let (owner, old) = register_sample(&env, &client);
    let new_contract = register_for(&env, &client, &owner);

    client.set_superseded_by(&owner, &old, &new_contract);

    let profile = client.get_contract_profile(&old);
    assert_eq!(profile.superseded_by, Some(new_contract));
}

#[test]
fn set_superseded_by_rejects_unregistered_replacement() {
    let (env, client, _admin) = setup();
    let (owner, old) = register_sample(&env, &client);
    let ghost = Address::generate(&env);

    assert_eq!(
        client.try_set_superseded_by(&owner, &old, &ghost),
        Err(Ok(RegistryError::ContractNotFound))
    );
}

#[test]
fn set_superseded_by_is_owner_only() {
    let (env, client, _admin) = setup();
    let (owner, old) = register_sample(&env, &client);
    let new_contract = register_for(&env, &client, &owner);
    let stranger = Address::generate(&env);

    assert_eq!(
        client.try_set_superseded_by(&stranger, &old, &new_contract),
        Err(Ok(RegistryError::NotOwner))
    );
}

#[test]
fn superseded_by_is_none_by_default() {
    let (env, client, _admin) = setup();
    let (_owner, target) = register_sample(&env, &client);
    assert_eq!(client.get_contract_profile(&target).superseded_by, None);
}

#[test]
fn active_contract_count_and_category_count_match_pagination_walk() {
    let (env, client, _admin) = setup();
    let owner = Address::generate(&env);

    // Initially 0
    assert_eq!(client.get_active_contract_count(), 0);
    assert_eq!(client.get_active_category_count(&Category::DeFi), 0);
    assert_eq!(client.get_active_category_count(&Category::Gaming), 0);
    assert_eq!(client.get_active_category_count(&Category::Dao), 0);

    // Register 2 in DeFi, 1 in Gaming, 1 in both DeFi and Gaming
    let defi1 = register_in(&env, &client, &owner, &[Category::DeFi]);
    let defi2 = register_in(&env, &client, &owner, &[Category::DeFi]);
    let _game1 = register_in(&env, &client, &owner, &[Category::Gaming]);
    let both = register_in(&env, &client, &owner, &[Category::DeFi, Category::Gaming]);

    assert_eq!(client.get_active_contract_count(), 4);
    assert_eq!(client.get_active_category_count(&Category::DeFi), 3);
    assert_eq!(client.get_active_category_count(&Category::Gaming), 2);
    assert_eq!(client.get_active_category_count(&Category::Dao), 0);

    // Verify counts match full pagination walks
    let mut walked_active = 0u32;
    let mut offset = 0u32;
    let limit = 2u32;
    loop {
        let page = client.get_active_contracts(&offset, &limit);
        if page.is_empty() {
            break;
        }
        walked_active += page.len();
        offset += limit;
    }
    assert_eq!(client.get_active_contract_count(), walked_active);

    let mut walked_defi = 0u32;
    offset = 0;
    loop {
        let page = client.get_active_contracts_by_category(&Category::DeFi, &offset, &limit);
        if page.is_empty() {
            break;
        }
        walked_defi += page.len();
        offset += limit;
    }
    assert_eq!(
        client.get_active_category_count(&Category::DeFi),
        walked_defi
    );

    // Deactivate one DeFi contract (defi1)
    client.deactivate(&owner, &defi1);

    assert_eq!(client.get_active_contract_count(), 3);
    assert_eq!(client.get_active_category_count(&Category::DeFi), 2);
    assert_eq!(client.get_active_category_count(&Category::Gaming), 2);
    assert_eq!(client.get_active_category_count(&Category::Dao), 0);

    // Deactivate the contract in both (both)
    client.deactivate(&owner, &both);

    assert_eq!(client.get_active_contract_count(), 2);
    assert_eq!(client.get_active_category_count(&Category::DeFi), 1);
    assert_eq!(client.get_active_category_count(&Category::Gaming), 1);

    // Verify full pagination walks again
    let all_active = client.get_active_contracts(&0, &100);
    assert_eq!(client.get_active_contract_count(), all_active.len());

    let defi_active = client.get_active_contracts_by_category(&Category::DeFi, &0, &100);
    assert_eq!(
        client.get_active_category_count(&Category::DeFi),
        defi_active.len()
    );

    let gaming_active = client.get_active_contracts_by_category(&Category::Gaming, &0, &100);
    assert_eq!(
        client.get_active_category_count(&Category::Gaming),
        gaming_active.len()
    );

    // Deregister defi1
    client.deregister(&owner, &defi1);
    assert_eq!(client.get_active_contract_count(), 2);
    assert_eq!(client.get_active_category_count(&Category::DeFi), 1);
    assert!(client.is_registered(&defi2));
}

/// Regression: #330 — category updates require the registered owner or manager.
#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn set_categories_without_owner_signature_panics() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let categories = cats(&env, &[Category::Nft]);
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "set_categories",
            args: (owner.clone(), target.clone(), categories.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.set_categories(&owner, &target, &categories);
}

#[test]
fn set_tags_succeeds_with_real_owner_signature() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let mut tags = Vec::new(&env);
    tags.push_back(String::from_str(&env, "tag"));

    env.mock_auths(&[MockAuth {
        address: &owner,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "set_tags",
            args: (owner.clone(), target.clone(), tags.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.set_tags(&owner, &target, &tags);
    assert_single_auth(
        &env,
        &owner,
        &client.address,
        "set_tags",
        (owner.clone(), target.clone(), tags.clone()).into_val(&env),
        std::vec![],
    );
    assert_eq!(client.get_tags(&target), tags);
}

#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn set_tags_without_owner_signature_panics() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let mut tags = Vec::new(&env);
    tags.push_back(String::from_str(&env, "tag"));
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "set_tags",
            args: (owner.clone(), target.clone(), tags.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.set_tags(&owner, &target, &tags);
}

/// Regression: #331 — a replacement pointer may only be set by the owner.
#[test]
#[should_panic(expected = "Error(Auth, InvalidAction)")]
fn set_superseded_by_without_owner_signature_panics() {
    let (env, client, _admin) = setup();
    let (owner, target) = register_sample(&env, &client);
    let (_other_owner, replacement) = register_sample(&env, &client);
    let stranger = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &stranger,
        invoke: &MockAuthInvoke {
            contract: &client.address,
            fn_name: "set_superseded_by",
            args: (owner.clone(), target.clone(), replacement.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.set_superseded_by(&owner, &target, &replacement);
}

#[test]
fn superseded_by_event_emits_expected_payload() {
    let (env, client, _admin) = setup();
    let (owner, old) = register_sample(&env, &client);
    let new_contract = register_for(&env, &client, &owner);

    client.set_superseded_by(&owner, &old, &new_contract);

    let expected = expected_event(
        &env,
        &client.address,
        "superseded_by",
        (old.clone(), new_contract.clone()),
    );
    assert_eq!(emitted_count(&env, &expected), 1);
}
