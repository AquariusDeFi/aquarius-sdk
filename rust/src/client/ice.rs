//! ICE Locker and voting proxies. The source owns each lock and delegation.
//! Multiple positions or proxies use one batch with explicit child calls.

use crate::{
    AquariusClient, Contract, Error, Network, TxOptions,
    address::parse_address,
    batch::{BatchCall, batch_operation},
    network::address_strkey,
    order::invocation,
    prepare::Prepared,
    scval::{as_i128, as_vec, i128_val},
    tx,
};
use std::collections::HashSet;
use stellar_xdr::{ScAddress, ScVal};

/// The fraction representing 100% of an account's voting power.
pub const DELEGATION_FRACTION_DENOMINATOR: u32 = 10_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IceContracts {
    pub locker: Contract,
    pub aqua_token: Contract,
    pub ice: Contract,
    pub upvote: Contract,
    pub govern: Contract,
    pub batch: Contract,
}

impl Network {
    pub fn ice_contracts(self) -> IceContracts {
        let [locker, ice, upvote, govern] = match self {
            Self::Mainnet => [
                "CCF3BZBCEMCOXJITDPF73QAUFYMXD5DSGWIUFZW4U7Q3DLKD3K3CLZ7N",
                "CCVNQAKX6JTJVQKOMSEYPW5RAZRWDKSFWEAWCCV5IFPOUQ4VVL2GPDZS",
                "CCRSZNKO4F3H45B6NPZE2ILXTUP3UAM7PSCNAKLAJO63OYGE2U557UCU",
                "CDSOORDHX7T4O7MN2OYUFH2ISZC2QJF7WM3KPG7VYVXUD4A5V2STV6ST",
            ],
            Self::Testnet => [
                "CAU5JTZ5D3TUK53WOTT5UO75U6IYAFXSGCEWJJYVIAEJJ4N5AVM72DZV",
                "CASSMR4PXHFA6JLEUCULKLOY4BXGPMTGEYSLLDGF6EQCZOGVNRLF5YTY",
                "CAACTYVX4DRXV7HDZ4XGIVMBUQV5VVAWEFNL5YBH7QRUAVGIG4SDOB3K",
                "CAV4FLWRQ4I4Q2LBY4QIPL6HNJFFNLLQNBYSKA5FAILZYG4K3FDFNN7D",
            ],
        }
        .map(|s| s.parse().expect("valid ICE preset"));
        IceContracts {
            locker,
            ice,
            upvote,
            govern,
            aqua_token: self.reward_token(),
            batch: self.batch(),
        }
    }
}

/// Only the voting proxies accept delegations. When changing both proxies,
/// the govern call precedes the upvote call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum IceProxy {
    Govern,
    Upvote,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BalanceProxy {
    Ice,
    Upvote,
    Govern,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BalancePart {
    #[default]
    Total,
    Retained,
    Incoming,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delegation {
    pub delegate: String,
    pub fraction: u32,
    pub mature_credit: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct IceClient<'a> {
    client: &'a AquariusClient,
    contracts: IceContracts,
}

impl AquariusClient {
    pub fn ice(&self) -> IceClient<'_> {
        self.ice_with_contracts(self.network.ice_contracts())
    }

    /// Use a trusted custom deployment on the selected network.
    pub fn ice_with_contracts(&self, contracts: IceContracts) -> IceClient<'_> {
        IceClient {
            client: self,
            contracts,
        }
    }
}

impl IceClient<'_> {
    pub fn contracts(&self) -> IceContracts {
        self.contracts
    }

    fn proxy(&self, proxy: IceProxy) -> Contract {
        match proxy {
            IceProxy::Upvote => self.contracts.upvote,
            IceProxy::Govern => self.contracts.govern,
        }
    }

    pub fn balance(
        &self,
        owner: &str,
        proxy: BalanceProxy,
        part: BalancePart,
    ) -> Result<i128, Error> {
        let target = match proxy {
            BalanceProxy::Ice => self.contracts.ice,
            BalanceProxy::Upvote => self.contracts.upvote,
            BalanceProxy::Govern => self.contracts.govern,
        };
        let method = match part {
            BalancePart::Total => "balance",
            BalancePart::Retained => "get_retained_balance",
            BalancePart::Incoming => "get_incoming_balance",
        };
        let value = self.client.read_contract(
            target,
            method,
            vec![ScVal::Address(parse_address(owner)?)],
        )?;
        as_i128(&value).ok_or(Error::Invalid("invalid ICE balance"))
    }

    pub fn delegations(&self, owner: &str, proxy: IceProxy) -> Result<Vec<Delegation>, Error> {
        let value = self.client.read_contract(
            self.proxy(proxy),
            "delegations",
            vec![ScVal::Address(parse_address(owner)?)],
        )?;
        as_vec(&value)
            .ok_or(Error::Invalid("invalid delegation list"))?
            .iter()
            .map(|row| {
                let Some(
                    [
                        ScVal::Address(delegate),
                        ScVal::U32(fraction),
                        ScVal::U64(credit),
                    ],
                ) = as_vec(row)
                else {
                    return Err(Error::Invalid("invalid delegation tuple"));
                };
                Ok(Delegation {
                    delegate: address_strkey(delegate),
                    fraction: *fraction,
                    mature_credit: *credit,
                })
            })
            .collect()
    }

    /// Lock a positive amount of AQUA in base units until a Unix timestamp.
    pub fn prepare_create_lock(
        &self,
        amount: u64,
        unlock_time: u64,
        options: &TxOptions,
    ) -> Result<Prepared<ScVal>, Error> {
        self.lock("create_lock", amount, unlock_time, options)
    }

    /// Open an active position with an unlock notice period in seconds.
    pub fn prepare_active_lock(
        &self,
        amount: u64,
        notice_seconds: u64,
        options: &TxOptions,
    ) -> Result<Prepared<ScVal>, Error> {
        self.lock("create_shelf", amount, notice_seconds, options)
    }

    fn lock(
        &self,
        method: &str,
        amount: u64,
        time: u64,
        options: &TxOptions,
    ) -> Result<Prepared<ScVal>, Error> {
        if amount == 0 {
            return Err(Error::Invalid("lock amount must be positive"));
        }
        let owner = ScVal::Address(tx::account(&options.source));
        let transfer = invocation(
            &self.contracts.aqua_token.to_sc_address(),
            "transfer",
            vec![
                owner.clone(),
                self.contracts.locker.to_sc_val(),
                i128_val(i128::from(amount)),
            ],
            vec![],
        );
        let args = vec![owner, ScVal::U64(amount), ScVal::U64(time)];
        let op = tx::source_invocation(self.contracts.locker, method, args, vec![transfer])?;
        self.client
            .prepare_operation(op, options, |value| Some(value.clone()))
    }

    pub fn prepare_start_unlock(
        &self,
        position_id: u32,
        options: &TxOptions,
    ) -> Result<Prepared<ScVal>, Error> {
        self.positions("commit_shelf", &[position_id], options)
    }

    pub fn prepare_stop_unlock(
        &self,
        position_id: u32,
        options: &TxOptions,
    ) -> Result<Prepared<ScVal>, Error> {
        self.positions("rearm_shelf", &[position_id], options)
    }

    /// Withdraw one or more positions, preserving their order.
    pub fn prepare_withdraw(
        &self,
        position_ids: &[u32],
        options: &TxOptions,
    ) -> Result<Prepared<ScVal>, Error> {
        self.positions("withdraw", position_ids, options)
    }

    fn positions(
        &self,
        method: &str,
        position_ids: &[u32],
        options: &TxOptions,
    ) -> Result<Prepared<ScVal>, Error> {
        let mut seen = HashSet::new();
        if position_ids.is_empty() || position_ids.iter().any(|id| !seen.insert(*id)) {
            return Err(Error::Invalid("expected one or more distinct position IDs"));
        }
        let owner = ScVal::Address(tx::account(&options.source));
        let calls = position_ids
            .iter()
            .map(|&id| BatchCall {
                contract: self.contracts.locker,
                method: method.into(),
                args: vec![owner.clone(), ScVal::U32(id)],
            })
            .collect();
        self.prepare_calls(calls, options)
    }

    /// Set a delegate's total share on one or both voting proxies. Each
    /// fraction must be in 1..=10_000_000. The proxy checks aggregate shares.
    pub fn prepare_delegate(
        &self,
        target: &str,
        fractions: &[(IceProxy, u32)],
        options: &TxOptions,
    ) -> Result<Prepared<ScVal>, Error> {
        if fractions
            .iter()
            .any(|(_, f)| !(1..=DELEGATION_FRACTION_DENOMINATOR).contains(f))
        {
            return Err(Error::Invalid(
                "delegation fraction must be between 1 and 10000000",
            ));
        }
        self.delegation_calls(
            target,
            fractions.iter().map(|&(p, f)| (p, Some(f))).collect(),
            options,
        )
    }

    /// Remove delegations, including previous delegations to contract addresses.
    pub fn prepare_undelegate(
        &self,
        target: &str,
        proxies: &[IceProxy],
        options: &TxOptions,
    ) -> Result<Prepared<ScVal>, Error> {
        self.delegation_calls(
            target,
            proxies.iter().map(|&p| (p, None)).collect(),
            options,
        )
    }

    fn delegation_calls(
        &self,
        target: &str,
        mut proxies: Vec<(IceProxy, Option<u32>)>,
        options: &TxOptions,
    ) -> Result<Prepared<ScVal>, Error> {
        if !(1..=2).contains(&proxies.len()) || (proxies.len() == 2 && proxies[0].0 == proxies[1].0)
        {
            return Err(Error::Invalid("select one or two distinct voting proxies"));
        }
        proxies.sort_by_key(|(p, _)| *p);
        let owner = tx::account(&options.source);
        let delegate = parse_address(target)?;
        if delegate == owner
            || (proxies[0].1.is_some() && !matches!(delegate, ScAddress::Account(_)))
        {
            return Err(Error::Invalid(
                "select a different Stellar account as delegate",
            ));
        }
        let calls = proxies
            .into_iter()
            .map(|(proxy, fraction)| {
                let mut args = vec![
                    ScVal::Address(owner.clone()),
                    ScVal::Address(delegate.clone()),
                ];
                let method = if let Some(value) = fraction {
                    args.push(ScVal::U32(value));
                    "delegate"
                } else {
                    "undelegate"
                };
                BatchCall {
                    contract: self.proxy(proxy),
                    method: method.into(),
                    args,
                }
            })
            .collect();
        self.prepare_calls(calls, options)
    }

    fn prepare_calls(
        &self,
        mut calls: Vec<BatchCall>,
        options: &TxOptions,
    ) -> Result<Prepared<ScVal>, Error> {
        let op = if calls.len() == 1 {
            let call = calls.remove(0);
            tx::source_invocation(call.contract, &call.method, call.args, vec![])?
        } else {
            let children = calls
                .iter()
                .map(|call| {
                    invocation(
                        &call.contract.to_sc_address(),
                        &call.method,
                        call.args.clone(),
                        vec![],
                    )
                })
                .collect();
            batch_operation(
                self.contracts.batch,
                &options.source,
                &calls,
                children,
                false,
            )?
        };
        self.client
            .prepare_operation(op, options, |value| Some(value.clone()))
    }
}
