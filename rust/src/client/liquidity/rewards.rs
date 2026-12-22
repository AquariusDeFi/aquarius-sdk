//! Pool rewards, gauge incentives and batched claims.

use super::*;
use crate::{Network, network::network_id};
use sha2::{Digest, Sha256};
use stellar_xdr::{
    ContractIdPreimage, ContractIdPreimageFromAddress, Hash, HashIdPreimage,
    HashIdPreimageContractId, Uint256,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewardsInfo {
    pub to_claim: i128,
    pub tps: i128,
    pub expires_at: i128,
    pub last_time: i128,
    pub working_balance: i128,
    pub working_supply: i128,
    pub new_working_balance: i128,
    pub new_working_supply: i128,
    pub supply: i128,
    pub boost_balance: i128,
    pub boost_supply: i128,
    pub raw: BTreeMap<String, i128>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkingBalance {
    pub working_balance: u128,
    pub working_supply: u128,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Incentive {
    pub token: Contract,
    pub tps: i128,
    pub expires_at: i128,
    pub user_reward: i128,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IncentivesConfig {
    pub min_duration_seconds: u64,
    pub min_daily_amount: u128,
}

#[derive(Debug, Clone, Copy)]
pub struct ScheduleIncentiveParams<'a> {
    pub token: Contract,
    pub tps: u128,
    pub start_at: u64,
    pub duration_seconds: u64,
    /// Optional swap-chain proof for the router's daily reward valuation.
    pub swap_chain_xdr: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimKind {
    Rewards,
    Incentives,
    PositionFees,
}

fn symbols(value: &ScVal) -> Result<BTreeMap<String, i128>, Error> {
    let invalid = || Error::Invalid("invalid rewards map");
    let ScVal::Map(Some(entries)) = value else {
        return Err(invalid());
    };
    let mut fields = BTreeMap::new();
    for entry in entries.iter() {
        let ScVal::Symbol(symbol) = &entry.key else {
            return Err(invalid());
        };
        let key = std::str::from_utf8(symbol.0.as_slice())
            .map_err(|_| invalid())?
            .to_owned();
        let n = as_i128(&entry.val).ok_or_else(invalid)?;
        if fields.insert(key, n).is_some() {
            return Err(invalid());
        }
    }
    Ok(fields)
}

fn token_map<T>(
    value: &ScVal,
    decode: impl Fn(&ScVal) -> Option<T>,
) -> Option<BTreeMap<Contract, T>> {
    let ScVal::Map(Some(entries)) = value else {
        return None;
    };
    let mut result = BTreeMap::new();
    for entry in entries.iter() {
        let token = contract(&entry.key)?;
        if result.insert(token, decode(&entry.val)?).is_some() {
            return None;
        }
    }
    Some(result)
}

fn working(value: &ScVal) -> Result<WorkingBalance, Error> {
    let invalid = || Error::Invalid("invalid working balance");
    let Some([balance, supply]) = as_vec(value) else {
        return Err(invalid());
    };
    Ok(WorkingBalance {
        working_balance: as_u128(balance).ok_or_else(invalid)?,
        working_supply: as_u128(supply).ok_or_else(invalid)?,
    })
}

// Gauge and vault addresses are deterministic. Bind the transfer's recipient
// before simulation, including when the same transaction creates the contract.
fn deployed(network: Network, deployer: Contract, addresses: &[Contract], tag: &[u8]) -> Contract {
    let mut salt = Sha256::new();
    for token in addresses {
        salt.update(scval::to_xdr(&token.to_sc_val()))
    }
    salt.update(tag);
    let preimage = HashIdPreimage::ContractId(HashIdPreimageContractId {
        network_id: Hash(network_id(network.passphrase())),
        contract_id_preimage: ContractIdPreimage::Address(ContractIdPreimageFromAddress {
            address: deployer.to_sc_address(),
            salt: Uint256(salt.finalize().into()),
        }),
    });
    Contract(Sha256::digest(scval::to_xdr(&preimage)).into())
}

impl AquariusClient {
    /// Claim AQUA, gauge rewards and concentrated position fees for multiple pools.
    pub fn prepare_claim(
        &self,
        items: &[(&Pool<'_>, ClaimKind)],
        options: &TxOptions,
    ) -> Result<Prepared<()>, Error> {
        let mut calls = Vec::new();
        let mut auth = Vec::new();
        for &(pool, kind) in items {
            if pool.client.network != self.network {
                return Err(Error::Invalid("pool belongs to another network"));
            }
            let method = match kind {
                ClaimKind::Rewards => "claim",
                ClaimKind::Incentives => "gauges_claim",
                ClaimKind::PositionFees => {
                    pool.require(PoolType::Concentrated)?;
                    "claim_all_position_fees"
                }
            };
            let args = vec![owner(options)];
            auth.push(invocation(
                &pool.address.to_sc_address(),
                method,
                args.clone(),
                vec![],
            ));
            calls.push(batch_call(pool.address, method, args));
        }
        let op = batch_operation(self.network.batch(), &options.source, &calls, auth, false)?;
        self.prepare_operation(op, options, |value| as_vec(value)?.is_empty().then_some(()))
    }

    pub fn incentives_config(&self) -> Result<IncentivesConfig, Error> {
        let calls = [
            "pool_gauge_get_min_duration",
            "pool_gauge_get_min_daily_amount",
        ]
        .map(|name| batch_call(self.network.router(), name, vec![]));
        let result = self.read_batch(&calls)?;
        let invalid = || Error::Invalid("invalid incentive thresholds");
        let [ScVal::U64(duration), daily] = result.as_slice() else {
            return Err(invalid());
        };
        Ok(IncentivesConfig {
            min_duration_seconds: *duration,
            min_daily_amount: as_u128(daily).ok_or_else(invalid)?,
        })
    }
}

impl Pool<'_> {
    pub fn pending_rewards(&self, holder: &str) -> Result<u128, Error> {
        let result = self.client.read_contract(
            self.router(),
            "get_user_reward",
            self.user_args(user(holder)?),
        )?;
        as_u128(&result).ok_or(Error::Invalid("invalid pending reward amount"))
    }
    pub fn rewards_info(&self, holder: &str) -> Result<RewardsInfo, Error> {
        let raw = symbols(&self.read("get_rewards_info", vec![user(holder)?])?)?;
        let get = |key: &str| raw.get(key).copied().unwrap_or_default();
        Ok(RewardsInfo {
            to_claim: get("to_claim"),
            tps: get("tps"),
            expires_at: get("exp_at"),
            last_time: get("last_time"),
            working_balance: get("working_balance"),
            working_supply: get("working_supply"),
            new_working_balance: get("new_working_balance"),
            new_working_supply: get("new_working_supply"),
            supply: get("supply"),
            boost_balance: get("boost_balance"),
            boost_supply: get("boost_supply"),
            raw,
        })
    }
    pub fn rewards_enabled(&self, holder: &str) -> Result<bool, Error> {
        match self.read("get_rewards_state", vec![user(holder)?])? {
            ScVal::Bool(enabled) => Ok(enabled),
            _ => Err(Error::Invalid("invalid rewards state")),
        }
    }
    pub fn prepare_set_rewards_enabled(
        &self,
        enabled: bool,
        options: &TxOptions,
    ) -> Result<Prepared<()>, Error> {
        self.prepare(
            "set_rewards_state",
            vec![owner(options), ScVal::Bool(enabled)],
            vec![],
            options,
            |value| matches!(value, ScVal::Void).then_some(()),
        )
    }
    pub fn estimate_working_balance(
        &self,
        holder: &str,
        shares: u128,
    ) -> Result<WorkingBalance, Error> {
        working(&self.read(
            "estimate_working_balance",
            vec![user(holder)?, u128_val(shares)],
        )?)
    }
    pub fn estimate_position_working_balance(
        &self,
        holder: &str,
        range: [i32; 2],
        liquidity: u128,
    ) -> Result<WorkingBalance, Error> {
        self.require(PoolType::Concentrated)?;
        let mut args = range_args(user(holder)?, range)?;
        args.push(u128_val(liquidity));
        working(&self.read("estimate_working_balance", args)?)
    }
    pub fn prepare_claim_rewards(&self, options: &TxOptions) -> Result<Prepared<u128>, Error> {
        let user = owner(options);
        let args = self.user_args(user.clone());
        let pool = invocation(&self.address.to_sc_address(), "claim", vec![user], vec![]);
        let op = tx::source_invocation(self.router(), "claim", args, vec![pool])?;
        self.client.prepare_operation(op, options, as_u128)
    }
    pub fn incentives(&self, holder: &str) -> Result<Vec<Incentive>, Error> {
        let raw = self.read("gauges_get_reward_info", vec![user(holder)?])?;
        let entries =
            token_map(&raw, |v| symbols(v).ok()).ok_or(Error::Invalid("invalid incentives"))?;
        Ok(entries
            .into_iter()
            .map(|(token, info)| {
                let get = |key: &str| info.get(key).copied().unwrap_or_default();
                Incentive {
                    token,
                    tps: get("tps"),
                    expires_at: get("expired_at"),
                    user_reward: get("user_reward"),
                }
            })
            .collect())
    }

    pub fn gauges(&self) -> Result<BTreeMap<Contract, Contract>, Error> {
        let result = self.read("get_gauges", vec![])?;
        if result == ScVal::Void {
            return Ok(BTreeMap::new());
        }
        token_map(&result, contract).ok_or(Error::Invalid("invalid gauge mapping"))
    }

    pub fn gauge_for(&self, token: Contract) -> Result<Contract, Error> {
        Ok(self.gauges()?.get(&token).copied().unwrap_or_else(|| {
            deployed(
                self.client.network,
                self.router(),
                &[self.address, token],
                b"",
            )
        }))
    }

    pub fn incentives_vault(&self) -> Result<Contract, Error> {
        self.require(PoolType::Concentrated)?;
        let existing = self.read("get_incentives_vault_addr", vec![])?;
        if existing == ScVal::Void {
            let network = self.client.network;
            return Ok(deployed(
                network,
                self.address,
                &[self.address, network.reward_token()],
                b"incentives",
            ));
        }
        contract(&existing).ok_or(Error::Invalid("invalid incentives vault"))
    }

    /// Reward amounts by token, as returned by a gauges_claim invocation.
    pub fn decode_incentive_claim(value: &ScVal) -> Option<BTreeMap<Contract, u128>> {
        token_map(value, as_u128)
    }

    pub fn prepare_claim_incentives(
        &self,
        options: &TxOptions,
    ) -> Result<Prepared<BTreeMap<Contract, u128>>, Error> {
        self.prepare(
            "gauges_claim",
            vec![owner(options)],
            vec![],
            options,
            Self::decode_incentive_claim,
        )
    }

    /// Fund the complete schedule upfront. The signed transfer names the
    /// gauge or concentrated incentives vault and the exact total payment.
    pub fn prepare_schedule_incentive(
        &self,
        params: ScheduleIncentiveParams<'_>,
        options: &TxOptions,
    ) -> Result<Prepared<Contract>, Error> {
        let ScheduleIncentiveParams {
            token,
            tps,
            start_at,
            duration_seconds,
            swap_chain_xdr,
        } = params;
        let total = tps
            .checked_mul(u128::from(duration_seconds))
            .filter(|n| (1..=i128::MAX as u128).contains(n))
            .ok_or(Error::Invalid("incentive total must fit a positive i128"))?;
        let proof = match swap_chain_xdr {
            None => scval::vec(vec![]),
            Some(raw) => scval::from_base64::<ScVal>(raw)
                .filter(|v| as_vec(v).is_some() && scval::to_base64(v) == raw)
                .ok_or(Error::Invalid("invalid swap-chain proof"))?,
        };
        let user = owner(options);
        let mut args = self.user_args(user.clone());
        let start = ScVal::U64(start_at);
        let duration = ScVal::U64(duration_seconds);
        let rate = u128_val(tps);
        args.extend([
            token.to_sc_val(),
            rate.clone(),
            start.clone(),
            duration.clone(),
            proof,
        ]);
        let schedule = [start, duration, rate];
        let pool_address = self.address.to_sc_address();
        let pool_call = |method: &str, recipient: Contract, child| {
            let mut args = vec![
                self.router().to_sc_val(),
                user.clone(),
                recipient.to_sc_val(),
            ];
            args.extend(schedule.clone());
            invocation(&pool_address, method, args, vec![child])
        };
        let (inner, expected) = if self.kind == PoolType::Concentrated {
            let vault = self.incentives_vault()?;
            let funding = transfer(token, &user, vault.to_sc_val(), total)?;
            (
                pool_call("tick_schedule_reward", token, funding),
                self.address,
            )
        } else {
            let gauge = self.gauge_for(token)?;
            let info = self.rewards_info(&address_strkey(&tx::account(&options.source)))?;
            let supply = u128::try_from(info.working_supply)
                .map_err(|_| Error::Invalid("negative working supply"))?;
            let mut gauge_args = vec![self.address.to_sc_val(), user.clone()];
            gauge_args.extend(schedule.clone());
            gauge_args.push(u128_val(supply));
            let funding = transfer(token, &user, gauge.to_sc_val(), total)?;
            let child = invocation(
                &gauge.to_sc_address(),
                "schedule_rewards_config",
                gauge_args,
                vec![funding],
            );
            (pool_call("gauge_schedule_reward", gauge, child), gauge)
        };
        let op = tx::source_invocation(
            self.router(),
            "pool_gauge_schedule_reward",
            args,
            vec![inner],
        )?;
        self.client.prepare_operation(op, options, |value| {
            contract(value).filter(|n| *n == expected)
        })
    }
}
