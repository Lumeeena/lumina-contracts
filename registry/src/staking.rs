// Copyright (c) Lumina contributors
// SPDX-License-Identifier: MIT
//! Staking: stake deposits and withdrawals, slash responses, and the
//! reputation view assembled from stake, slashes and attestations.
//!
//! The exported entrypoints (`stake`, `withdraw_stake`, `respond_to_slash`)
//! keep their signatures and docs in `lib.rs` and call the functions here.

use super::*;

impl LuminaRegistry {
    /// `(stake_token, treasury)`, or `StakingNotConfigured` if the
    /// `ConfigureStaking` proposal has never been executed.
    pub(crate) fn staking_config(env: &Env) -> Result<(Address, Address), RegistryError> {
        let token_id: Address = env
            .storage()
            .instance()
            .get(&DataKey::StakeToken)
            .ok_or(RegistryError::StakingNotConfigured)?;
        let treasury: Address = env
            .storage()
            .instance()
            .get(&DataKey::Treasury)
            .ok_or(RegistryError::StakingNotConfigured)?;
        Ok((token_id, treasury))
    }

    pub(crate) fn validate_positive_amount(amount: i128) -> Result<(), RegistryError> {
        if amount <= 0 {
            return Err(RegistryError::InvalidAmount);
        }
        Ok(())
    }

    /// Read a registration's tracked stake, keeping the entry alive.
    ///
    /// Extending on read means a registration that is only ever queried (and
    /// never staked against again) still keeps its collateral record from
    /// being archived.
    pub(crate) fn stake_of(env: &Env, contract_id: &Address) -> i128 {
        let key = DataKey::Stake(contract_id.clone());
        match env.storage().persistent().get::<DataKey, i128>(&key) {
            Some(stake) => {
                Self::extend_stake_ttl(env, &key);
                stake
            }
            None => 0,
        }
    }

    /// Write a registration's tracked stake and extend its TTL.
    pub(crate) fn set_stake(env: &Env, contract_id: &Address, amount: i128) {
        let key = DataKey::Stake(contract_id.clone());
        env.storage().persistent().set(&key, &amount);
        Self::extend_stake_ttl(env, &key);
    }

    pub(crate) fn extend_stake_ttl(env: &Env, key: &DataKey) {
        env.storage()
            .persistent()
            .extend_ttl(key, STAKE_TTL_THRESHOLD, STAKE_TTL_EXTEND_TO);
    }

    pub(crate) fn stakers_of(env: &Env, contract_id: &Address) -> Vec<Address> {
        env.storage()
            .persistent()
            .get(&DataKey::Stakers(contract_id.clone()))
            .unwrap_or(Vec::new(env))
    }

    /// Credit stake deposited before stakers were tracked individually to the
    /// registration's owner, so that it can be withdrawn.
    ///
    /// Up to version 7 only the owner could stake, and only `Stake` recorded
    /// it. A positive `Stake` without any `Stakers` is therefore the owner's.
    /// Until this first runs the stake keeps following the registration when
    /// its ownership moves, as it did then. A no-op for any later stake.
    pub(crate) fn credit_owner_only_stake(env: &Env, contract_id: &Address, owner: &Address) {
        let staked = Self::stake_of(env, contract_id);
        if staked <= 0 || !Self::stakers_of(env, contract_id).is_empty() {
            return;
        }

        let mut stakers = Vec::new(env);
        stakers.push_back(owner.clone());
        env.storage()
            .persistent()
            .set(&DataKey::Stakers(contract_id.clone()), &stakers);
        Self::set_stake_of_staker(env, contract_id, owner, staked);

        // `StakedCount` is newer than this stake, so it was never counted.
        let count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::StakedCount)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&DataKey::StakedCount, &(count + 1));
    }

    pub(crate) fn stake_of_staker(env: &Env, contract_id: &Address, staker: &Address) -> i128 {
        let key = DataKey::StakeOf(contract_id.clone(), staker.clone());
        let stake = env.storage().persistent().get(&key);
        if stake.is_some() {
            Self::extend_persistent_ttl(env, &key);
        }
        stake.unwrap_or(0)
    }

    pub(crate) fn set_stake_of_staker(
        env: &Env,
        contract_id: &Address,
        staker: &Address,
        amount: i128,
    ) {
        let key = DataKey::StakeOf(contract_id.clone(), staker.clone());
        env.storage().persistent().set(&key, &amount);
        Self::extend_persistent_ttl(env, &key);
    }

    pub(crate) fn slash_history(env: &Env, contract_id: &Address) -> Vec<SlashRecord> {
        env.storage()
            .persistent()
            .get(&DataKey::Slashes(contract_id.clone()))
            .unwrap_or(Vec::new(env))
    }

    pub(crate) fn set_slash_history(env: &Env, contract_id: &Address, history: &Vec<SlashRecord>) {
        let key = DataKey::Slashes(contract_id.clone());
        env.storage().persistent().set(&key, history);
        env.storage()
            .persistent()
            .extend_ttl(&key, STAKE_TTL_THRESHOLD, STAKE_TTL_EXTEND_TO);
    }

    pub(crate) fn withdraw_locked_until(env: &Env, contract_id: &Address) -> u32 {
        let key = DataKey::WithdrawLockedUntil(contract_id.clone());
        let until = env.storage().persistent().get(&key);
        if until.is_some() {
            Self::extend_persistent_ttl(env, &key);
        }
        until.unwrap_or(0)
    }

    pub(crate) fn set_withdraw_locked_until(env: &Env, contract_id: &Address, until: u32) {
        let key = DataKey::WithdrawLockedUntil(contract_id.clone());
        env.storage().persistent().set(&key, &until);
        Self::extend_persistent_ttl(env, &key);
    }

    pub(crate) fn reputation_of(env: &Env, contract_id: &Address) -> Reputation {
        // #236: slashed_total is read on every reputation query, so an
        // overflow here would turn a read into a trap. The workspace enables
        // `overflow-checks` on release, which would otherwise `abort` the
        // call. `saturating_add` keeps the read infallible and pins the
        // reported total at `i128::MAX`; see `tests/reputation_boundaries.rs`.
        let mut slashed_total: i128 = 0;
        for record in Self::slash_history(env, contract_id).iter() {
            slashed_total = slashed_total.saturating_add(record.amount);
        }

        let withdraw_locked_until = Self::withdraw_locked_until(env, contract_id);
        Reputation {
            stake: Self::stake_of(env, contract_id),
            verified: env
                .storage()
                .persistent()
                .get(&DataKey::Verified(contract_id.clone()))
                .unwrap_or(false),
            slashed_total,
            withdraw_locked_until,
            withdraw_locked: env.ledger().sequence() < withdraw_locked_until,
        }
    }
}

pub(crate) fn stake(
    env: Env,
    staker: Address,
    contract_id: Address,
    amount: i128,
) -> Result<(), RegistryError> {
    let _reentrancy_guard = ReentrancyGuard::enter(&env)?;
    staker.require_auth();

    if env
        .storage()
        .instance()
        .get(&DataKey::Paused)
        .unwrap_or(false)
    {
        return Err(RegistryError::Paused);
    }

    LuminaRegistry::validate_positive_amount(amount)?;

    let entry: ContractEntry = env
        .storage()
        .persistent()
        .get(&DataKey::Contract(contract_id.clone()))
        .ok_or(RegistryError::ContractNotFound)?;

    let (token_id, _) = LuminaRegistry::staking_config(&env)?;

    token::Client::new(&env, &token_id).transfer(&staker, env.current_contract_address(), &amount);

    LuminaRegistry::credit_owner_only_stake(&env, &contract_id, &entry.owner);
    let old_stake = LuminaRegistry::stake_of(&env, &contract_id);
    let staked = old_stake + amount;
    LuminaRegistry::set_stake(&env, &contract_id, staked);

    let mut stakers = LuminaRegistry::stakers_of(&env, &contract_id);
    if !stakers.contains(&staker) {
        stakers.push_back(staker.clone());
        env.storage()
            .persistent()
            .set(&DataKey::Stakers(contract_id.clone()), &stakers);
    }
    let previous = LuminaRegistry::stake_of_staker(&env, &contract_id, &staker);
    LuminaRegistry::set_stake_of_staker(&env, &contract_id, &staker, previous + amount);

    if old_stake == 0 && staked > 0 {
        let count: u32 = env
            .storage()
            .instance()
            .get(&DataKey::StakedCount)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&DataKey::StakedCount, &(count + 1));
    }

    let total_staked: i128 = env
        .storage()
        .instance()
        .get(&DataKey::TotalStaked)
        .unwrap_or(0);
    env.storage()
        .instance()
        .set(&DataKey::TotalStaked, &(total_staked + amount));

    let minimum: i128 = env
        .storage()
        .instance()
        .get(&DataKey::MinimumStake)
        .unwrap_or(0);
    if minimum > 0 && old_stake < minimum && staked >= minimum {
        StakeCrossedMinimum {
            contract_id: contract_id.clone(),
            staked,
            minimum,
            direction: Symbol::new(&env, "above"),
        }
        .publish(&env);
    }

    StakeDeposited {
        contract_id,
        staker,
        amount,
        staked,
    }
    .publish(&env);

    Ok(())
}

pub(crate) fn withdraw_stake(
    env: Env,
    staker: Address,
    contract_id: Address,
) -> Result<i128, RegistryError> {
    let _reentrancy_guard = ReentrancyGuard::enter(&env)?;
    staker.require_auth();

    let entry: ContractEntry = env
        .storage()
        .persistent()
        .get(&DataKey::Contract(contract_id.clone()))
        .ok_or(RegistryError::ContractNotFound)?;

    if entry.active {
        return Err(RegistryError::RegistrationActive);
    }
    if env.ledger().sequence() < LuminaRegistry::withdraw_locked_until(&env, &contract_id) {
        return Err(RegistryError::StakeLocked);
    }

    LuminaRegistry::credit_owner_only_stake(&env, &contract_id, &entry.owner);
    let staked = LuminaRegistry::stake_of_staker(&env, &contract_id, &staker);
    if staked <= 0 {
        return Err(RegistryError::InsufficientStake);
    }

    let (token_id, _) = LuminaRegistry::staking_config(&env)?;

    token::Client::new(&env, &token_id).transfer(&env.current_contract_address(), &staker, &staked);

    LuminaRegistry::set_stake_of_staker(&env, &contract_id, &staker, 0);
    let total_before = LuminaRegistry::stake_of(&env, &contract_id);
    let remaining = total_before - staked;
    LuminaRegistry::set_stake(&env, &contract_id, remaining);
    if remaining == 0 {
        env.storage()
            .persistent()
            .remove(&DataKey::Stakers(contract_id.clone()));
    }

    // Decrement staked contract count
    let staked_count: u32 = env
        .storage()
        .instance()
        .get(&DataKey::StakedCount)
        .unwrap_or(0);
    if staked_count > 0 {
        env.storage()
            .instance()
            .set(&DataKey::StakedCount, &(staked_count - 1));
    }

    let total_staked: i128 = env
        .storage()
        .instance()
        .get(&DataKey::TotalStaked)
        .unwrap_or(0);
    env.storage()
        .instance()
        .set(&DataKey::TotalStaked, &(total_staked - staked));

    let minimum: i128 = env
        .storage()
        .instance()
        .get(&DataKey::MinimumStake)
        .unwrap_or(0);
    // Compare the registration's total, not this staker's share: other
    // stakers can keep it at or over the minimum (#429).
    if minimum > 0 && total_before >= minimum && remaining < minimum {
        StakeCrossedMinimum {
            contract_id: contract_id.clone(),
            staked: remaining,
            minimum,
            direction: Symbol::new(&env, "below"),
        }
        .publish(&env);
    }

    StakeWithdrawn {
        contract_id,
        staker,
        staked,
    }
    .publish(&env);

    Ok(staked)
}

pub(crate) fn respond_to_slash(
    env: Env,
    owner: Address,
    contract_id: Address,
    slash_index: u32,
    response: String,
) -> Result<(), RegistryError> {
    access_control::require_auth(&owner);

    // respond_to_slash is intentionally exempt from the global pause.
    // A slashed owner's on-chain right of reply must remain open even
    // while governance has halted new writes: blocking it during a pause
    // would mean governance acts and the owner cannot answer.

    if response.is_empty() {
        return Err(RegistryError::InvalidInput);
    }

    // Validate the contract exists and caller is the owner
    let entry: ContractEntry = env
        .storage()
        .persistent()
        .get(&DataKey::Contract(contract_id.clone()))
        .ok_or(RegistryError::ContractNotFound)?;

    access_control::assert_owner(&owner, &entry.owner)?;

    let mut history = LuminaRegistry::slash_history(&env, &contract_id);

    if slash_index >= history.len() {
        return Err(RegistryError::SlashNotFound);
    }

    let mut record = history.get(slash_index).unwrap();

    if record.response.is_some() {
        return Err(RegistryError::ResponseAlreadyExists);
    }

    record.response = Some(response.clone());
    history.set(slash_index, record);

    // Save updated history
    LuminaRegistry::set_slash_history(&env, &contract_id, &history);

    SlashResponseAdded {
        contract_id,
        slash_index,
        owner,
    }
    .publish(&env);

    Ok(())
}
