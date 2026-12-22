// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Governance: proposals, approvals, timelocks and the admin set.
//!
//! The exported entrypoints (`propose_*`, `approve_proposal`, `execute_proposal`,
//! `forfeit_stale_proposal_deposit`) keep their signatures and docs in `lib.rs`
//! and call the functions here.

use super::*;

impl LuminaRegistry {
    /// Return the current admin set (may be empty before initialization).
    pub(crate) fn admin_index(env: &Env) -> Vec<Address> {
        env.storage()
            .instance()
            .get(&DataKey::Admins)
            .unwrap_or(Vec::new(env))
    }

    /// Voting weight for one admin (#247). Any admin missing from the
    /// `AdminWeight` map votes with weight 1, so a legacy equal-weight
    /// deployment migrates to the weighted model without a storage write.
    pub(crate) fn admin_weight(env: &Env, admin: &Address) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::AdminWeight(admin.clone()))
            .unwrap_or(1)
    }

    /// Sum of voting weights across every admin in the set (#247). Equals
    /// `admin_index(env).len()` for a legacy equal-weight deployment.
    pub(crate) fn total_admin_weight(env: &Env) -> u32 {
        let admins = Self::admin_index(env);
        let mut total: u32 = 0;
        for admin in admins.iter() {
            total = total.saturating_add(Self::admin_weight(env, &admin));
        }
        total
    }

    /// Sum of voting weights for the approvals already recorded on a proposal
    /// (#247). Used in place of `approvals.len()` by `approve_proposal` and
    /// `execute_proposal`.
    pub(crate) fn approval_weight(env: &Env, approvals: &Vec<Address>) -> u32 {
        let mut total: u32 = 0;
        for admin in approvals.iter() {
            total = total.saturating_add(Self::admin_weight(env, &admin));
        }
        total
    }

    /// Allocate a new proposal ID, store the proposal, and return the ID.
    pub(crate) fn create_proposal(
        env: &Env,
        proposer: Address,
        action: ProposalAction,
    ) -> Result<u32, RegistryError> {
        // A configured proposal deposit invokes the token contract. Guard the
        // helper so every proposal entrypoint inherits the same protection.
        let _reentrancy_guard = ReentrancyGuard::enter(env)?;
        let id: u32 = env
            .storage()
            .instance()
            .get(&DataKey::ProposalCount)
            .unwrap_or(0);
        // #245: if governance has configured a proposal deposit, collect it
        // from the proposer before the proposal lands in storage. The paid
        // amount is remembered against this proposal id so the refund amount
        // on execute is decoupled from any later config changes.
        let deposit: i128 = env
            .storage()
            .instance()
            .get(&DataKey::ProposalDeposit)
            .unwrap_or(0);
        if deposit > 0 {
            let (token_id, _) = Self::staking_config(env)?;
            token::Client::new(env, &token_id).transfer(
                &proposer,
                env.current_contract_address(),
                &deposit,
            );
            env.storage().instance().set(
                &DataKey::ProposalDepositPaid(id),
                &ProposalDepositRecord {
                    amount: deposit,
                    paid_at: env.ledger().sequence(),
                },
            );
        }
        let proposal = Proposal {
            id,
            proposer,
            action,
            approvals: Vec::new(env),
            ready_at: u32::MAX,
            executed: false,
            executor: None,
        };
        Self::save_proposal(env, &proposal);
        env.storage()
            .instance()
            .set(&DataKey::ProposalCount, &(id + 1));
        Ok(id)
    }

    /// Read a proposal, including one written before `Proposal::executor`
    /// existed (version 7 and earlier).
    ///
    /// Structs decode strictly: an entry that lacks a field traps instead of
    /// defaulting it. The missing field is therefore filled in with `None`
    /// before decoding. `save_proposal` writes the full shape back the next
    /// time the proposal changes. Pinned by `tests/upgrade_from_v7.rs`.
    pub(crate) fn load_proposal(env: &Env, proposal_id: u32) -> Result<Proposal, RegistryError> {
        let mut stored: Map<Symbol, Val> = env
            .storage()
            .instance()
            .get(&DataKey::ProposalData(proposal_id))
            .ok_or(RegistryError::ProposalNotFound)?;

        let executor = Symbol::new(env, "executor");
        if !stored.contains_key(executor.clone()) {
            stored.set(executor, Val::VOID.into());
        }

        Proposal::try_from_val(env, stored.as_val()).map_err(|_| RegistryError::ProposalNotFound)
    }

    pub(crate) fn save_proposal(env: &Env, proposal: &Proposal) {
        env.storage()
            .instance()
            .set(&DataKey::ProposalData(proposal.id), proposal);
    }

    /// #245: refund the escrowed proposal deposit to `proposer` if one was
    /// taken for `proposal_id`. Silent no-op when no deposit sits against
    /// this id, so callers that do not know whether a deposit was configured
    /// at propose time can call this unconditionally.
    pub(crate) fn refund_proposal_deposit(env: &Env, proposal_id: u32, proposer: &Address) {
        let Some(record): Option<ProposalDepositRecord> = env
            .storage()
            .instance()
            .get(&DataKey::ProposalDepositPaid(proposal_id))
        else {
            return;
        };
        // Staking must be configured for a deposit to have been taken; if the
        // token has since been reconfigured, `staking_config` returns the
        // current token, which is the one that actually holds the escrowed
        // funds (the escrow is on-contract, not on an external vault).
        if let Ok((token_id, _)) = Self::staking_config(env) {
            token::Client::new(env, &token_id).transfer(
                &env.current_contract_address(),
                proposer,
                &record.amount,
            );
        }
        env.storage()
            .instance()
            .remove(&DataKey::ProposalDepositPaid(proposal_id));
        ProposalDepositRefunded {
            proposal_id,
            proposer: proposer.clone(),
            amount: record.amount,
        }
        .publish(env);
    }

    pub(crate) fn validate_batch(actions: &Vec<ProposalAction>) -> Result<(), RegistryError> {
        if actions.is_empty() || actions.len() > MAX_BATCH_ACTIONS {
            return Err(RegistryError::InvalidBatchSize);
        }
        for action in actions.iter() {
            if matches!(action, ProposalAction::Batch(_)) {
                return Err(RegistryError::NestedBatch);
            }
        }
        Ok(())
    }

    /// Execute the side-effect of a passed proposal.
    pub(crate) fn apply_action(env: &Env, action: &ProposalAction) -> Result<(), RegistryError> {
        match action {
            ProposalAction::Batch(actions) => {
                Self::validate_batch(actions)?;
                for a in actions.iter() {
                    Self::apply_action(env, &a)?;
                }
            }
            ProposalAction::Deactivate(contract_id) => {
                let mut entry: ContractEntry = env
                    .storage()
                    .persistent()
                    .get(&DataKey::Contract(contract_id.clone()))
                    .ok_or(RegistryError::ContractNotFound)?;
                entry.active = false;
                env.storage()
                    .persistent()
                    .set(&DataKey::Contract(contract_id.clone()), &entry);
                ContractDeactivatedByGovernance {
                    contract_id: contract_id.clone(),
                    caller: Symbol::new(env, "governance"),
                }
                .publish(env);
            }
            ProposalAction::AdminTransfer(contract_id, new_owner) => {
                let entry: ContractEntry = env
                    .storage()
                    .persistent()
                    .get(&DataKey::Contract(contract_id.clone()))
                    .ok_or(RegistryError::ContractNotFound)?;
                Self::move_ownership(env, entry, new_owner.clone());
            }
            ProposalAction::Upgrade(new_wasm_hash) => {
                env.deployer()
                    .update_current_contract(soroban_sdk::ContractExecutable::Wasm(
                        new_wasm_hash.clone(),
                    ));
                // The version being replaced, deliberately — see `upgrade`.
                RegistryUpgraded {
                    new_wasm_hash: new_wasm_hash.clone(),
                    version: CONTRACT_VERSION,
                }
                .publish(env);
            }
            ProposalAction::AddAdmin(new_admin) => {
                let mut admins = Self::admin_index(env);
                if !admins.contains(new_admin) {
                    admins.push_back(new_admin.clone());
                    env.storage().instance().set(&DataKey::Admins, &admins);
                }
                AdminAdded {
                    admin: new_admin.clone(),
                }
                .publish(env);
            }
            ProposalAction::RemoveAdmin(admin_to_remove) => {
                let mut admins = Self::admin_index(env);
                let threshold: u32 = env
                    .storage()
                    .instance()
                    .get(&DataKey::Threshold)
                    .unwrap_or(1);

                // After removal the set must still be large enough for the
                // threshold to be satisfiable.
                let new_len = admins.len().saturating_sub(1);
                if new_len < MIN_ADMINS {
                    return Err(RegistryError::AdminSetTooSmall);
                }
                // Under weighted voting (#247) the threshold is compared
                // against remaining **summed weight**, not remaining count,
                // so removing a heavily-weighted admin can leave the
                // remaining set unable to satisfy the threshold even when
                // the count is otherwise sufficient.
                let removed_weight = Self::admin_weight(env, admin_to_remove);
                let total_weight = Self::total_admin_weight(env);
                if total_weight.saturating_sub(removed_weight) < threshold {
                    return Err(RegistryError::InvalidThreshold);
                }

                if let Some(i) = admins.first_index_of(admin_to_remove) {
                    admins.remove(i);
                    env.storage().instance().set(&DataKey::Admins, &admins);
                }
                // Clear the removed admin's weight so a future re-add starts
                // from the default weight of 1.
                env.storage()
                    .instance()
                    .remove(&DataKey::AdminWeight(admin_to_remove.clone()));
                AdminRemoved {
                    admin: admin_to_remove.clone(),
                }
                .publish(env);
            }
            ProposalAction::ChangeThreshold(new_threshold) => {
                // Under weighted voting (#247) the threshold is a minimum
                // summed weight, so it cannot exceed `total_admin_weight`.
                let total_weight = Self::total_admin_weight(env);
                if *new_threshold == 0 || *new_threshold > total_weight {
                    return Err(RegistryError::InvalidThreshold);
                }
                env.storage()
                    .instance()
                    .set(&DataKey::Threshold, new_threshold);
                ThresholdChanged {
                    threshold: *new_threshold,
                }
                .publish(env);
            }
            ProposalAction::ConfigureStaking(token_id, treasury) => {
                let prev_token: Option<Address> =
                    env.storage().instance().get(&DataKey::StakeToken);
                let prev_treasury: Option<Address> =
                    env.storage().instance().get(&DataKey::Treasury);

                if *treasury == env.current_contract_address() {
                    return Err(RegistryError::InvalidMetadata);
                }
                let _ = token::Client::new(env, token_id).decimals();
                // Guard at execution time as well as proposal time: the
                // registration state may have changed between the two, and an
                // overlap that slipped through (e.g. a pre-existing proposal
                // created before the contract was registered) must still be
                // caught before the config is written.
                if env
                    .storage()
                    .persistent()
                    .has(&DataKey::Contract(token_id.clone()))
                {
                    return Err(RegistryError::OverlappingAddress);
                }
                if env
                    .storage()
                    .persistent()
                    .has(&DataKey::Contract(treasury.clone()))
                {
                    return Err(RegistryError::OverlappingAddress);
                }
                env.storage().instance().set(&DataKey::StakeToken, token_id);
                env.storage().instance().set(&DataKey::Treasury, treasury);
                StakingConfigured {
                    prev_token,
                    prev_treasury,
                    token: token_id.clone(),
                    treasury: treasury.clone(),
                }
                .publish(env);
            }
            ProposalAction::SetVerified(contract_id, verified) => {
                if !env
                    .storage()
                    .persistent()
                    .has(&DataKey::Contract(contract_id.clone()))
                {
                    return Err(RegistryError::ContractNotFound);
                }
                let was_verified = env
                    .storage()
                    .persistent()
                    .get::<DataKey, bool>(&DataKey::Verified(contract_id.clone()))
                    .unwrap_or(false);
                Self::set_verified(env, contract_id, *verified);

                if *verified && !was_verified {
                    let count: u32 = env
                        .storage()
                        .instance()
                        .get(&DataKey::VerifiedCount)
                        .unwrap_or(0);
                    env.storage()
                        .instance()
                        .set(&DataKey::VerifiedCount, &(count + 1));
                } else if !*verified && was_verified {
                    let count: u32 = env
                        .storage()
                        .instance()
                        .get(&DataKey::VerifiedCount)
                        .unwrap_or(1);
                    env.storage()
                        .instance()
                        .set(&DataKey::VerifiedCount, &count.saturating_sub(1));
                }

                VerificationSet {
                    contract_id: contract_id.clone(),
                    verified: *verified,
                }
                .publish(env);
            }
            ProposalAction::Slash(contract_id, amount, reason) => {
                Self::validate_positive_amount(*amount)?;

                let staked = Self::stake_of(env, contract_id);
                if staked < *amount {
                    return Err(RegistryError::InsufficientStake);
                }

                let (token_id, treasury) = Self::staking_config(env)?;

                // Invariant guard: the contract's real token balance must be at
                // least as large as the sum of all tracked stakes before we
                // attempt to move any tokens.  If the two figures disagree the
                // transfer would fail deep inside the token contract with an
                // opaque panic; this check surfaces the discrepancy as a
                // named, diagnosable error instead.
                //
                // Note: fee-on-transfer tokens are **not supported**.  Every
                // `stake()` call credits the full `amount` to the per-
                // registration counter while the contract receives only
                // `amount - fee`, so the tracked total immediately exceeds
                // the real balance, and this guard fires on the first slash.
                {
                    let contract_balance =
                        token::Client::new(env, &token_id).balance(&env.current_contract_address());
                    let tracked_total: i128 = env
                        .storage()
                        .instance()
                        .get(&DataKey::TotalStaked)
                        .unwrap_or(0);
                    if contract_balance < tracked_total {
                        return Err(RegistryError::ContractBalanceInsufficient);
                    }
                }

                token::Client::new(env, &token_id).transfer(
                    &env.current_contract_address(),
                    &treasury,
                    amount,
                );

                let new_stake = staked - *amount;
                Self::set_stake(env, contract_id, new_stake);

                let stakers = Self::stakers_of(env, contract_id);
                if !stakers.is_empty() {
                    let mut remaining_slash = *amount;
                    let stakers_len = stakers.len();
                    for (i, s) in stakers.iter().enumerate() {
                        let prev_s = Self::stake_of_staker(env, contract_id, &s);
                        let slash_for_s = if i == (stakers_len - 1) as usize {
                            remaining_slash
                        } else if staked > 0 {
                            let share = (prev_s * *amount) / staked;
                            share.min(remaining_slash)
                        } else {
                            0
                        };
                        remaining_slash -= slash_for_s;
                        let new_s = prev_s.saturating_sub(slash_for_s);
                        Self::set_stake_of_staker(env, contract_id, &s, new_s);
                    }
                }

                let total_staked: i128 = env
                    .storage()
                    .instance()
                    .get(&DataKey::TotalStaked)
                    .unwrap_or(0);
                env.storage()
                    .instance()
                    .set(&DataKey::TotalStaked, &(total_staked - *amount));

                let minimum: i128 = env
                    .storage()
                    .instance()
                    .get(&DataKey::MinimumStake)
                    .unwrap_or(0);
                if minimum > 0 && staked >= minimum && new_stake < minimum {
                    StakeCrossedMinimum {
                        contract_id: contract_id.clone(),
                        staked: new_stake,
                        minimum,
                        direction: Symbol::new(env, "below"),
                    }
                    .publish(env);
                }

                let slashed_at = env.ledger().sequence();
                let mut history = Self::slash_history(env, contract_id);
                history.push_back(SlashRecord {
                    amount: *amount,
                    reason: reason.clone(),
                    slashed_at,
                    response: None,
                });
                env.storage()
                    .persistent()
                    .set(&DataKey::Slashes(contract_id.clone()), &history);

                // Freeze what is left, so the owner cannot empty the stake
                // before a second slash can clear the timelock.
                Self::set_withdraw_locked_until(env, contract_id, slashed_at + SLASH_LOCK_LEDGERS);

                StakeSlashed {
                    contract_id: contract_id.clone(),
                    amount: *amount,
                    reason: reason.clone(),
                    treasury,
                }
                .publish(env);
            }
            ProposalAction::SetAllowlistEnabled(enabled) => {
                env.storage()
                    .instance()
                    .set(&DataKey::AllowlistEnabled, enabled);
                AllowlistModeChanged { enabled: *enabled }.publish(env);
            }
            ProposalAction::SetAllowlisted(owner, allowed) => {
                Self::set_allowlisted(env, owner, *allowed);
                OwnerAllowlisted {
                    owner: owner.clone(),
                    allowed: *allowed,
                }
                .publish(env);
            }
            ProposalAction::ConfigureRegistrationRateLimit(limit, window) => {
                if *limit > 0 && (*window == 0 || *window > env.storage().max_ttl()) {
                    return Err(RegistryError::InvalidRateLimit);
                }
                env.storage()
                    .instance()
                    .set(&DataKey::RegistrationRateLimit, limit);
                env.storage()
                    .instance()
                    .set(&DataKey::RegistrationRateWindow, window);
                RegistrationRateLimitChanged {
                    limit: *limit,
                    window: *window,
                }
                .publish(env);
            }
            ProposalAction::SetRegistrationFee(fee) => {
                if *fee < 0 {
                    return Err(RegistryError::InvalidAmount);
                }
                env.storage().instance().set(&DataKey::RegistrationFee, fee);
                RegistrationFeeSet { fee: *fee }.publish(env);
            }
            // #245
            ProposalAction::SetProposalDeposit(amount) => {
                if *amount < 0 {
                    return Err(RegistryError::InvalidProposalDeposit);
                }
                // A non-zero deposit is only useful if staking is configured —
                // otherwise the next `propose_*` call would fail with
                // `StakingNotConfigured`. Guard here so execution does not
                // land the registry in a broken proposal-closed state.
                if *amount > 0 {
                    let _ = Self::staking_config(env)?;
                }
                env.storage()
                    .instance()
                    .set(&DataKey::ProposalDeposit, amount);
                ProposalDepositSet { amount: *amount }.publish(env);
            }
            ProposalAction::ConfigureMinimumStake(minimum) => {
                if *minimum < 0 {
                    return Err(RegistryError::InvalidAmount);
                }
                env.storage()
                    .instance()
                    .set(&DataKey::MinimumStake, minimum);
                MinimumStakeSet { minimum: *minimum }.publish(env);
            }
            ProposalAction::WithdrawFromTreasury(amount) => {
                if *amount <= 0 {
                    return Err(RegistryError::InvalidAmount);
                }
                let (token_id, treasury) = Self::staking_config(env)?;
                token::Client::new(env, &token_id).transfer(
                    &treasury,
                    env.current_contract_address(),
                    amount,
                );
                TreasuryWithdrawn { amount: *amount }.publish(env);
            }
            ProposalAction::MigrateCategory(from, to) => {
                let index = Self::category_index(env, from);
                for contract_id in index.iter() {
                    let mut cats = Self::categories_of(env, &contract_id);
                    if let Some(pos) = cats.first_index_of(from) {
                        cats.set(pos, *to);
                        Self::index_categories(env, &contract_id, &cats);
                    }
                }
                CategoryMigrated {
                    from: *from,
                    to: *to,
                }
                .publish(env);
            }
            ProposalAction::SetPaused(paused) => {
                env.storage().instance().set(&DataKey::Paused, paused);
                PausedSet { paused: *paused }.publish(env);
            }
            ProposalAction::SetAdminWeight(admin, weight) => {
                if *weight == 0 {
                    return Err(RegistryError::InvalidAdminWeight);
                }
                let admins = Self::admin_index(env);
                if !admins.contains(admin) {
                    return Err(RegistryError::AdminNotFound);
                }
                env.storage()
                    .instance()
                    .set(&DataKey::AdminWeight(admin.clone()), weight);
                AdminWeightSet {
                    admin: admin.clone(),
                    weight: *weight,
                }
                .publish(env);
            }
        }
        Ok(())
    }
}

pub(crate) fn propose_batch(
    env: Env,
    proposer: Address,
    actions: Vec<ProposalAction>,
) -> Result<u32, RegistryError> {
    access_control::require_auth(&proposer);
    access_control::assert_admin(&LuminaRegistry::admin_index(&env), &proposer)?;
    LuminaRegistry::validate_batch(&actions)?;

    let action_count = actions.len();
    let proposal_id =
        LuminaRegistry::create_proposal(&env, proposer.clone(), ProposalAction::Batch(actions))?;
    ProposalBatch {
        proposal_id,
        proposer,
        kind: Symbol::new(&env, "batch"),
        action_count,
    }
    .publish(&env);
    Ok(proposal_id)
}

pub(crate) fn propose_deactivate(
    env: Env,
    proposer: Address,
    contract_id: Address,
) -> Result<u32, RegistryError> {
    access_control::require_auth(&proposer);
    let admins = LuminaRegistry::admin_index(&env);
    access_control::assert_admin(&admins, &proposer)?;

    // Make sure the target actually exists.
    if !env
        .storage()
        .persistent()
        .has(&DataKey::Contract(contract_id.clone()))
    {
        return Err(RegistryError::ContractNotFound);
    }

    let proposal_id = LuminaRegistry::create_proposal(
        &env,
        proposer.clone(),
        ProposalAction::Deactivate(contract_id.clone()),
    )?;

    ProposalDeactivate {
        proposal_id,
        proposer,
        kind: Symbol::new(&env, "deactivate"),
        contract_id,
    }
    .publish(&env);

    Ok(proposal_id)
}

pub(crate) fn propose_admin_transfer(
    env: Env,
    proposer: Address,
    contract_id: Address,
    new_owner: Address,
) -> Result<u32, RegistryError> {
    access_control::require_auth(&proposer);
    let admins = LuminaRegistry::admin_index(&env);
    access_control::assert_admin(&admins, &proposer)?;

    if !env
        .storage()
        .persistent()
        .has(&DataKey::Contract(contract_id.clone()))
    {
        return Err(RegistryError::ContractNotFound);
    }

    let proposal_id = LuminaRegistry::create_proposal(
        &env,
        proposer.clone(),
        ProposalAction::AdminTransfer(contract_id.clone(), new_owner.clone()),
    )?;

    ProposalAdminTransfer {
        proposal_id,
        proposer,
        kind: Symbol::new(&env, "admin_transfer"),
        transfer: (contract_id, new_owner),
    }
    .publish(&env);

    Ok(proposal_id)
}

pub(crate) fn propose_add_admin(
    env: Env,
    proposer: Address,
    new_admin: Address,
) -> Result<u32, RegistryError> {
    access_control::require_auth(&proposer);
    let admins = LuminaRegistry::admin_index(&env);
    access_control::assert_admin(&admins, &proposer)?;

    if admins.contains(&new_admin) {
        return Err(RegistryError::AlreadyAdmin);
    }

    let proposal_id = LuminaRegistry::create_proposal(
        &env,
        proposer.clone(),
        ProposalAction::AddAdmin(new_admin.clone()),
    )?;

    ProposalAddAdmin {
        proposal_id,
        proposer,
        kind: Symbol::new(&env, "add_admin"),
        admin: new_admin,
    }
    .publish(&env);

    Ok(proposal_id)
}

pub(crate) fn propose_remove_admin(
    env: Env,
    proposer: Address,
    admin_to_remove: Address,
) -> Result<u32, RegistryError> {
    access_control::require_auth(&proposer);
    let admins = LuminaRegistry::admin_index(&env);
    access_control::assert_admin(&admins, &proposer)?;

    if !admins.contains(&admin_to_remove) {
        return Err(RegistryError::AdminNotFound);
    }

    let proposal_id = LuminaRegistry::create_proposal(
        &env,
        proposer.clone(),
        ProposalAction::RemoveAdmin(admin_to_remove.clone()),
    )?;

    ProposalRemoveAdmin {
        proposal_id,
        proposer,
        kind: Symbol::new(&env, "remove_admin"),
        admin: admin_to_remove,
    }
    .publish(&env);

    Ok(proposal_id)
}

pub(crate) fn propose_change_threshold(
    env: Env,
    proposer: Address,
    new_threshold: u32,
) -> Result<u32, RegistryError> {
    access_control::require_auth(&proposer);
    let admins = LuminaRegistry::admin_index(&env);
    access_control::assert_admin(&admins, &proposer)?;

    if new_threshold == 0 || new_threshold > LuminaRegistry::total_admin_weight(&env) {
        return Err(RegistryError::InvalidThreshold);
    }

    let current_threshold: u32 = env
        .storage()
        .instance()
        .get(&DataKey::Threshold)
        .unwrap_or(1);
    if new_threshold == current_threshold {
        return Err(RegistryError::ThresholdAlreadySet);
    }

    let proposal_id = LuminaRegistry::create_proposal(
        &env,
        proposer.clone(),
        ProposalAction::ChangeThreshold(new_threshold),
    )?;

    ProposalChangeThreshold {
        proposal_id,
        proposer,
        kind: Symbol::new(&env, "change_threshold"),
        threshold: new_threshold,
    }
    .publish(&env);

    Ok(proposal_id)
}

pub(crate) fn propose_upgrade(
    env: Env,
    proposer: Address,
    new_wasm_hash: BytesN<32>,
) -> Result<u32, RegistryError> {
    access_control::require_auth(&proposer);
    let admins = LuminaRegistry::admin_index(&env);
    access_control::assert_admin(&admins, &proposer)?;

    let proposal_id = LuminaRegistry::create_proposal(
        &env,
        proposer.clone(),
        ProposalAction::Upgrade(new_wasm_hash.clone()),
    )?;

    ProposalUpgrade {
        proposal_id,
        proposer,
        kind: Symbol::new(&env, "upgrade"),
        wasm_hash: new_wasm_hash,
    }
    .publish(&env);

    Ok(proposal_id)
}

pub(crate) fn propose_configure_staking(
    env: Env,
    proposer: Address,
    token: Address,
    treasury: Address,
) -> Result<u32, RegistryError> {
    access_control::require_auth(&proposer);
    let admins = LuminaRegistry::admin_index(&env);
    access_control::assert_admin(&admins, &proposer)?;

    // Reject if either address is already a registered contract.
    // See `RegistryError::OverlappingAddress` for the full rationale.
    if env
        .storage()
        .persistent()
        .has(&DataKey::Contract(token.clone()))
    {
        return Err(RegistryError::OverlappingAddress);
    }
    if env
        .storage()
        .persistent()
        .has(&DataKey::Contract(treasury.clone()))
    {
        return Err(RegistryError::OverlappingAddress);
    }

    if let (Some(cur_token), Some(cur_treasury)) = (
        env.storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::StakeToken),
        env.storage()
            .instance()
            .get::<DataKey, Address>(&DataKey::Treasury),
    ) {
        if cur_token == token && cur_treasury == treasury {
            return Err(RegistryError::StakingAlreadyConfigured);
        }
    }

    let proposal_id = LuminaRegistry::create_proposal(
        &env,
        proposer.clone(),
        ProposalAction::ConfigureStaking(token.clone(), treasury.clone()),
    )?;

    ProposalConfigureStaking {
        proposal_id,
        proposer,
        kind: Symbol::new(&env, "configure_staking"),
        token,
    }
    .publish(&env);

    Ok(proposal_id)
}

pub(crate) fn propose_set_verified(
    env: Env,
    proposer: Address,
    contract_id: Address,
    verified: bool,
) -> Result<u32, RegistryError> {
    access_control::require_auth(&proposer);
    let admins = LuminaRegistry::admin_index(&env);
    access_control::assert_admin(&admins, &proposer)?;

    if !env
        .storage()
        .persistent()
        .has(&DataKey::Contract(contract_id.clone()))
    {
        return Err(RegistryError::ContractNotFound);
    }

    let current_verified = LuminaRegistry::verified_of(&env, &contract_id);
    if current_verified == verified {
        return Err(RegistryError::AlreadyVerified);
    }

    let proposal_id = LuminaRegistry::create_proposal(
        &env,
        proposer.clone(),
        ProposalAction::SetVerified(contract_id.clone(), verified),
    )?;

    ProposalSetVerified {
        proposal_id,
        proposer,
        kind: Symbol::new(&env, "set_verified"),
        contract_id,
    }
    .publish(&env);

    Ok(proposal_id)
}

pub(crate) fn propose_migrate_category(
    env: Env,
    proposer: Address,
    from: Category,
    to: Category,
) -> Result<u32, RegistryError> {
    access_control::require_auth(&proposer);
    let admins = LuminaRegistry::admin_index(&env);
    access_control::assert_admin(&admins, &proposer)?;

    let proposal_id = LuminaRegistry::create_proposal(
        &env,
        proposer.clone(),
        ProposalAction::MigrateCategory(from, to),
    )?;

    ProposalMigrateCategory {
        proposal_id,
        proposer,
        kind: Symbol::new(&env, "migrate_category"),
        categories: (from, to),
    }
    .publish(&env);

    Ok(proposal_id)
}

pub(crate) fn propose_slash(
    env: Env,
    proposer: Address,
    contract_id: Address,
    amount: i128,
    reason: String,
) -> Result<u32, RegistryError> {
    access_control::require_auth(&proposer);
    let admins = LuminaRegistry::admin_index(&env);
    access_control::assert_admin(&admins, &proposer)?;

    if !env
        .storage()
        .persistent()
        .has(&DataKey::Contract(contract_id.clone()))
    {
        return Err(RegistryError::ContractNotFound);
    }
    LuminaRegistry::validate_positive_amount(amount)?;

    let proposal_id = LuminaRegistry::create_proposal(
        &env,
        proposer.clone(),
        ProposalAction::Slash(contract_id.clone(), amount, reason.clone()),
    )?;

    ProposalSlash {
        proposal_id,
        proposer,
        kind: Symbol::new(&env, "slash"),
        slash: (contract_id, amount, reason),
    }
    .publish(&env);

    Ok(proposal_id)
}

pub(crate) fn propose_set_allowlist_enabled(
    env: Env,
    proposer: Address,
    enabled: bool,
) -> Result<u32, RegistryError> {
    access_control::require_auth(&proposer);
    let admins = LuminaRegistry::admin_index(&env);
    access_control::assert_admin(&admins, &proposer)?;
    let proposal_id = LuminaRegistry::create_proposal(
        &env,
        proposer.clone(),
        ProposalAction::SetAllowlistEnabled(enabled),
    )?;
    ProposalSetAllowlist {
        proposal_id,
        proposer,
        kind: Symbol::new(&env, "set_allowlist"),
        enabled,
    }
    .publish(&env);
    Ok(proposal_id)
}

pub(crate) fn propose_set_allowlisted(
    env: Env,
    proposer: Address,
    owner: Address,
    allowed: bool,
) -> Result<u32, RegistryError> {
    access_control::require_auth(&proposer);
    let admins = LuminaRegistry::admin_index(&env);
    access_control::assert_admin(&admins, &proposer)?;
    let proposal_id = LuminaRegistry::create_proposal(
        &env,
        proposer.clone(),
        ProposalAction::SetAllowlisted(owner.clone(), allowed),
    )?;
    ProposalSetAllowlisted {
        proposal_id,
        proposer,
        kind: Symbol::new(&env, "set_allowlisted"),
        allowlisted: (owner, allowed),
    }
    .publish(&env);
    Ok(proposal_id)
}

pub(crate) fn propose_set_rate_limit(
    env: Env,
    proposer: Address,
    limit: u32,
    window_ledgers: u32,
) -> Result<u32, RegistryError> {
    access_control::require_auth(&proposer);
    let admins = LuminaRegistry::admin_index(&env);
    access_control::assert_admin(&admins, &proposer)?;
    if limit > 0 && (window_ledgers == 0 || window_ledgers > env.storage().max_ttl()) {
        return Err(RegistryError::InvalidRateLimit);
    }
    let proposal_id = LuminaRegistry::create_proposal(
        &env,
        proposer.clone(),
        ProposalAction::ConfigureRegistrationRateLimit(limit, window_ledgers),
    )?;
    ProposalConfigureRateLimit {
        proposal_id,
        proposer,
        kind: Symbol::new(&env, "configure_rate_limit"),
        rate_limit: (limit, window_ledgers),
    }
    .publish(&env);
    Ok(proposal_id)
}

pub(crate) fn propose_set_registration_fee(
    env: Env,
    proposer: Address,
    fee: i128,
) -> Result<u32, RegistryError> {
    access_control::require_auth(&proposer);
    let admins = LuminaRegistry::admin_index(&env);
    access_control::assert_admin(&admins, &proposer)?;
    if fee < 0 {
        return Err(RegistryError::InvalidAmount);
    }
    let proposal_id = LuminaRegistry::create_proposal(
        &env,
        proposer.clone(),
        ProposalAction::SetRegistrationFee(fee),
    )?;
    ProposalSetRegistrationFee {
        proposal_id,
        proposer,
        kind: Symbol::new(&env, "set_registration_fee"),
        fee,
    }
    .publish(&env);
    Ok(proposal_id)
}

pub(crate) fn propose_set_proposal_deposit(
    env: Env,
    proposer: Address,
    amount: i128,
) -> Result<u32, RegistryError> {
    proposer.require_auth();
    let admins = LuminaRegistry::admin_index(&env);
    access_control::assert_admin(&admins, &proposer)?;
    if amount < 0 {
        return Err(RegistryError::InvalidProposalDeposit);
    }
    let proposal_id = LuminaRegistry::create_proposal(
        &env,
        proposer.clone(),
        ProposalAction::SetProposalDeposit(amount),
    )?;
    ProposalSetProposalDeposit {
        proposal_id,
        proposer,
        kind: Symbol::new(&env, "set_proposal_deposit"),
        amount,
    }
    .publish(&env);
    Ok(proposal_id)
}

pub(crate) fn forfeit_stale_proposal_deposit(
    env: Env,
    proposal_id: u32,
) -> Result<(), RegistryError> {
    let _reentrancy_guard = ReentrancyGuard::enter(&env)?;
    let proposal = LuminaRegistry::load_proposal(&env, proposal_id)?;
    if proposal.executed {
        return Err(RegistryError::ProposalDepositNotForfeitable);
    }
    let record: ProposalDepositRecord = env
        .storage()
        .instance()
        .get(&DataKey::ProposalDepositPaid(proposal_id))
        .ok_or(RegistryError::ProposalDepositNotForfeitable)?;
    if env.ledger().sequence() < record.paid_at + PROPOSAL_EXPIRY_LEDGERS {
        return Err(RegistryError::ProposalDepositNotForfeitable);
    }
    let (token_id, treasury) = LuminaRegistry::staking_config(&env)?;
    token::Client::new(&env, &token_id).transfer(
        &env.current_contract_address(),
        &treasury,
        &record.amount,
    );
    env.storage()
        .instance()
        .remove(&DataKey::ProposalDepositPaid(proposal_id));
    ProposalDepositForfeited {
        proposal_id,
        treasury,
        amount: record.amount,
    }
    .publish(&env);
    Ok(())
}

pub(crate) fn propose_configure_minimum_stake(
    env: Env,
    proposer: Address,
    minimum: i128,
) -> Result<u32, RegistryError> {
    access_control::require_auth(&proposer);
    let admins = LuminaRegistry::admin_index(&env);
    access_control::assert_admin(&admins, &proposer)?;
    if minimum < 0 {
        return Err(RegistryError::InvalidAmount);
    }
    let proposal_id = LuminaRegistry::create_proposal(
        &env,
        proposer.clone(),
        ProposalAction::ConfigureMinimumStake(minimum),
    )?;
    ProposalConfigureMinimumStake {
        proposal_id,
        proposer,
        kind: Symbol::new(&env, "configure_minimum_stake"),
        minimum,
    }
    .publish(&env);
    Ok(proposal_id)
}

pub(crate) fn propose_withdraw_from_treasury(
    env: Env,
    proposer: Address,
    amount: i128,
) -> Result<u32, RegistryError> {
    access_control::require_auth(&proposer);
    let admins = LuminaRegistry::admin_index(&env);
    access_control::assert_admin(&admins, &proposer)?;
    if amount <= 0 {
        return Err(RegistryError::InvalidAmount);
    }
    let proposal_id = LuminaRegistry::create_proposal(
        &env,
        proposer.clone(),
        ProposalAction::WithdrawFromTreasury(amount),
    )?;
    ProposalWithdrawFromTreasury {
        proposal_id,
        proposer,
        kind: Symbol::new(&env, "withdraw_from_treasury"),
        amount,
    }
    .publish(&env);
    Ok(proposal_id)
}

pub(crate) fn propose_set_paused(
    env: Env,
    proposer: Address,
    paused: bool,
) -> Result<u32, RegistryError> {
    access_control::require_auth(&proposer);
    let admins = LuminaRegistry::admin_index(&env);
    access_control::assert_admin(&admins, &proposer)?;
    let proposal_id =
        LuminaRegistry::create_proposal(&env, proposer.clone(), ProposalAction::SetPaused(paused))?;
    ProposalSetPaused {
        proposal_id,
        proposer,
        kind: Symbol::new(&env, "set_paused"),
        paused,
    }
    .publish(&env);
    Ok(proposal_id)
}

pub(crate) fn propose_set_admin_weight(
    env: Env,
    proposer: Address,
    admin: Address,
    weight: u32,
) -> Result<u32, RegistryError> {
    access_control::require_auth(&proposer);
    let admins = LuminaRegistry::admin_index(&env);
    access_control::assert_admin(&admins, &proposer)?;
    if weight == 0 {
        return Err(RegistryError::InvalidAdminWeight);
    }
    if !admins.contains(&admin) {
        return Err(RegistryError::AdminNotFound);
    }
    let proposal_id = LuminaRegistry::create_proposal(
        &env,
        proposer.clone(),
        ProposalAction::SetAdminWeight(admin.clone(), weight),
    )?;
    ProposalSetAdminWeight {
        proposal_id,
        proposer,
        kind: Symbol::new(&env, "set_admin_weight"),
        admin,
        weight,
    }
    .publish(&env);
    Ok(proposal_id)
}

pub(crate) fn approve_proposal(
    env: Env,
    admin: Address,
    proposal_id: u32,
) -> Result<(), RegistryError> {
    access_control::require_auth(&admin);
    let admins = LuminaRegistry::admin_index(&env);
    access_control::assert_admin(&admins, &admin)?;

    let mut proposal = LuminaRegistry::load_proposal(&env, proposal_id)?;

    if proposal.executed {
        return Err(RegistryError::AlreadyExecuted);
    }

    // Reject duplicate approvals.
    if proposal.approvals.contains(&admin) {
        return Err(RegistryError::AlreadyApproved);
    }

    proposal.approvals.push_back(admin.clone());

    let threshold: u32 = env
        .storage()
        .instance()
        .get(&DataKey::Threshold)
        .unwrap_or(1);
    // Weighted approval total (#247). Legacy equal-weight admins each
    // contribute 1, so pre-weighting deployments behave as before.
    let weight = LuminaRegistry::approval_weight(&env, &proposal.approvals);

    ProposalApproved {
        proposal_id,
        admin: admin.clone(),
        weight,
        threshold,
    }
    .publish(&env);

    // Transition to ready when threshold is first reached.
    if proposal.ready_at == u32::MAX && weight >= threshold {
        proposal.ready_at = env.ledger().sequence();
        let executable_from = proposal.ready_at + TIMELOCK_LEDGERS;
        ProposalReady {
            proposal_id,
            ready_at: proposal.ready_at,
            executable_from,
        }
        .publish(&env);
    }

    LuminaRegistry::save_proposal(&env, &proposal);
    Ok(())
}

pub(crate) fn execute_proposal(
    env: Env,
    executor: Address,
    proposal_id: u32,
) -> Result<(), RegistryError> {
    let _reentrancy_guard = ReentrancyGuard::enter(&env)?;
    executor.require_auth();

    let mut proposal = LuminaRegistry::load_proposal(&env, proposal_id)?;

    if proposal.executed {
        return Err(RegistryError::AlreadyExecuted);
    }

    let threshold: u32 = env
        .storage()
        .instance()
        .get(&DataKey::Threshold)
        .unwrap_or(1);
    // Weighted approval total (#247); matches `approve_proposal`.
    if LuminaRegistry::approval_weight(&env, &proposal.approvals) < threshold {
        return Err(RegistryError::ThresholdNotMet);
    }

    if proposal.ready_at == u32::MAX {
        return Err(RegistryError::ThresholdNotMet);
    }

    let current = env.ledger().sequence();
    if current < proposal.ready_at + TIMELOCK_LEDGERS {
        return Err(RegistryError::TimelockNotElapsed);
    }

    // Mark executed and record executor before side effects (prevents re-entrance).
    proposal.executed = true;
    proposal.executor = Some(executor.clone());
    LuminaRegistry::save_proposal(&env, &proposal);

    LuminaRegistry::apply_action(&env, &proposal.action)?;

    // #245: refund the deposit the proposer paid, if any. Done after
    // `apply_action` so a failing execution rolls the refund back along
    // with every other side effect.
    LuminaRegistry::refund_proposal_deposit(&env, proposal_id, &proposal.proposer);

    ProposalExecuted {
        proposal_id,
        current,
        executor,
    }
    .publish(&env);

    Ok(())
}
