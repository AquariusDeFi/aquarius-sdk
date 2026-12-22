//! Router withdrawals and atomic pool withdrawals with optional claims.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WithdrawResult {
    pub amounts: Vec<u128>,
}
impl WithdrawResult {
    pub fn decode(value: &ScVal, token_count: usize) -> Option<Self> {
        Some(Self {
            amounts: amounts_from(value, token_count)?,
        })
    }
    pub(super) fn checked(value: &ScVal, minimums: &[u128]) -> Option<Self> {
        Self::decode(value, minimums.len()).filter(|r| {
            r.amounts
                .iter()
                .zip(minimums)
                .all(|(received, min)| received >= min)
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WithdrawClaims {
    pub rewards: bool,
    pub incentives: bool,
}

impl WithdrawClaims {
    /// Extract the withdrawal result and check the number of bundled claims.
    pub fn withdrawal_result(self, value: &ScVal) -> Option<&ScVal> {
        let values = as_vec(value)?;
        let expected = 1 + usize::from(self.rewards) + usize::from(self.incentives);
        if values.len() != expected {
            return None;
        }
        values.first()
    }

    /// Shares burned by a confirmed imbalanced withdrawal.
    pub fn decode_imbalanced(self, value: &ScVal) -> Option<u128> {
        as_u128(self.withdrawal_result(value)?)
    }
}

fn positive_shares(shares: u128) -> Result<(), Error> {
    if shares == 0 || shares > i128::MAX as u128 {
        return Err(Error::Invalid("share amount must fit a positive i128"));
    }
    Ok(())
}

impl Pool<'_> {
    pub fn estimate_withdraw(&self, holder: &str, shares: u128) -> Result<Vec<u128>, Error> {
        positive_shares(shares)?;
        let mut args = self.user_args(user(holder)?);
        args.extend([u128_val(shares), amounts_val(&vec![0; self.tokens.len()])]);
        let result = self.client.read_contract(self.router(), "withdraw", args)?;
        amounts_from(&result, self.tokens.len())
            .ok_or(Error::Invalid("invalid withdrawal estimate"))
    }
    fn withdrawal_minimums(
        &self,
        shares: u128,
        bps: u32,
        options: &TxOptions,
    ) -> Result<Vec<u128>, Error> {
        let keep = retained(bps)?;
        let holder = address_strkey(&tx::account(&options.source));
        Ok(self
            .estimate_withdraw(&holder, shares)?
            .into_iter()
            .map(|n| allocation(n, keep))
            .collect())
    }

    fn burns(&self, user: ScVal, shares: u128) -> Result<Vec<SorobanAuthorizedInvocation>, Error> {
        if self.kind == PoolType::Concentrated {
            return Ok(vec![]);
        }
        positive_shares(shares)?;
        Ok(vec![invocation(
            &self.share_token()?.to_sc_address(),
            "burn",
            vec![user, i128_val(shares as i128)],
            vec![],
        )])
    }

    /// Withdraw through the router using one minimum per underlying token.
    pub fn prepare_withdraw(
        &self,
        shares: u128,
        slippage_bps: u32,
        options: &TxOptions,
    ) -> Result<Prepared<WithdrawResult>, Error> {
        let minimums = self.withdrawal_minimums(shares, slippage_bps, options)?;
        let user = owner(options);
        let mut args = self.user_args(user.clone());
        args.extend([u128_val(shares), amounts_val(&minimums)]);
        let pool_args = vec![user.clone(), u128_val(shares), amounts_val(&minimums)];
        let child = invocation(
            &self.address.to_sc_address(),
            "withdraw",
            pool_args,
            self.burns(user, shares)?,
        );
        let op = tx::source_invocation(self.router(), "withdraw", args, vec![child])?;
        self.client.prepare_operation(op, options, |value| {
            WithdrawResult::checked(value, &minimums)
        })
    }

    fn prepare_batched_withdraw<T>(
        &self,
        call: BatchCall,
        shares: u128,
        claims: WithdrawClaims,
        options: &TxOptions,
        decode: impl FnOnce(&ScVal) -> Option<T>,
    ) -> Result<Prepared<T>, Error> {
        let user = owner(options);
        let mut auth = vec![invocation(
            &self.address.to_sc_address(),
            &call.method,
            call.args.clone(),
            self.burns(user.clone(), shares)?,
        )];
        let mut calls = vec![call];
        for (requested, method) in [
            (claims.rewards, "claim"),
            (claims.incentives, "gauges_claim"),
        ] {
            if requested {
                let args = vec![user.clone()];
                auth.push(invocation(
                    &self.address.to_sc_address(),
                    method,
                    args.clone(),
                    vec![],
                ));
                calls.push(batch_call(self.address, method, args));
            }
        }
        let op = batch_operation(
            self.client.network.batch(),
            &options.source,
            &calls,
            auth,
            true,
        )?;
        self.client.prepare_operation(op, options, |value| {
            decode(claims.withdrawal_result(value)?)
        })
    }

    /// Amounts from a withdrawal followed by zero or more claims.
    pub fn decode_withdraw_and_claim(
        &self,
        value: &ScVal,
        claims: WithdrawClaims,
    ) -> Option<WithdrawResult> {
        WithdrawResult::decode(claims.withdrawal_result(value)?, self.tokens.len())
    }

    /// The payout in the selected token for a confirmed single-coin batch.
    pub fn decode_withdraw_one_coin(
        &self,
        value: &ScVal,
        token: Contract,
        claims: WithdrawClaims,
    ) -> Option<u128> {
        let i = self.tokens.binary_search(&token).ok()?;
        self.decode_withdraw_and_claim(value, claims)?
            .amounts
            .get(i)
            .copied()
    }

    pub fn prepare_withdraw_and_claim(
        &self,
        shares: u128,
        slippage_bps: u32,
        claims: WithdrawClaims,
        options: &TxOptions,
    ) -> Result<Prepared<WithdrawResult>, Error> {
        let minimums = self.withdrawal_minimums(shares, slippage_bps, options)?;
        let args = vec![owner(options), u128_val(shares), amounts_val(&minimums)];
        self.prepare_batched_withdraw(
            batch_call(self.address, "withdraw", args),
            shares,
            claims,
            options,
            |value| WithdrawResult::checked(value, &minimums),
        )
    }

    pub fn estimate_withdraw_one_coin(&self, shares: u128) -> Result<Vec<u128>, Error> {
        self.require(PoolType::Stable)?;
        positive_shares(shares)?;
        let calls = (0..self.tokens.len())
            .map(|i| {
                batch_call(
                    self.address,
                    "calc_withdraw_one_coin",
                    vec![u128_val(shares), ScVal::U32(i as u32)],
                )
            })
            .collect::<Vec<_>>();
        self.client
            .read_batch(&calls)?
            .iter()
            .map(|value| as_u128(value).ok_or(Error::Invalid("invalid single-token estimate")))
            .collect()
    }

    /// Return the selected token's amount from the first batch result.
    pub fn prepare_withdraw_one_coin(
        &self,
        shares: u128,
        token: Contract,
        slippage_bps: u32,
        minimum_amount: u128,
        claims: WithdrawClaims,
        options: &TxOptions,
    ) -> Result<Prepared<u128>, Error> {
        self.require(PoolType::Stable)?;
        positive_shares(shares)?;
        let keep = retained(slippage_bps)?;
        let i = self
            .tokens
            .binary_search(&token)
            .map_err(|_| Error::Invalid("token is not part of this pool"))?;
        let index = ScVal::U32(i as u32);
        let result = self.read(
            "calc_withdraw_one_coin",
            vec![u128_val(shares), index.clone()],
        )?;
        let estimate = as_u128(&result).ok_or(Error::Invalid("invalid single-token estimate"))?;
        let min = minimum_amount.max(allocation(estimate, keep));
        let args = vec![owner(options), u128_val(shares), index, u128_val(min)];
        self.prepare_batched_withdraw(
            batch_call(self.address, "withdraw_one_coin", args),
            shares,
            claims,
            options,
            |value| {
                amounts_from(value, self.tokens.len())
                    .map(|v| v[i])
                    .filter(|&n| n >= min)
            },
        )
    }
    fn imbalanced_quote(&self, holder: &str, desired: &[u128]) -> Result<(u128, u128), Error> {
        let balance = self.share_balance(holder)?;
        let result = self.read(
            "remove_liquidity_imbalance",
            vec![user(holder)?, amounts_val(desired), u128_val(balance)],
        )?;
        Ok((
            as_u128(&result)
                .filter(|&n| n > 0 && n <= balance)
                .ok_or(Error::Invalid("invalid imbalanced withdrawal estimate"))?,
            balance,
        ))
    }
    pub fn estimate_withdraw_imbalanced(
        &self,
        holder: &str,
        amounts: DepositAmounts<'_>,
    ) -> Result<u128, Error> {
        self.require(PoolType::Stable)?;
        Ok(self
            .imbalanced_quote(holder, &amounts.resolve(&self.tokens)?)?
            .0)
    }
    /// Withdraw specified amounts, limiting the share burn to the lowest
    /// of the reviewed cap, balance and rounded-up slippage bound.
    pub fn prepare_withdraw_imbalanced(
        &self,
        amounts: DepositAmounts<'_>,
        slippage_bps: u32,
        maximum_shares: Option<u128>,
        claims: WithdrawClaims,
        options: &TxOptions,
    ) -> Result<Prepared<u128>, Error> {
        self.require(PoolType::Stable)?;
        let keep = retained(slippage_bps)?;
        let desired = amounts.resolve(&self.tokens)?;
        let holder = address_strkey(&tx::account(&options.source));
        let (estimate, balance) = self.imbalanced_quote(&holder, &desired)?;
        let cap = (estimate * 2 - allocation(estimate, keep))
            .min(maximum_shares.unwrap_or(balance))
            .min(balance);
        let args = vec![owner(options), amounts_val(&desired), u128_val(cap)];
        self.prepare_batched_withdraw(
            batch_call(self.address, "remove_liquidity_imbalance", args),
            cap,
            claims,
            options,
            |value| as_u128(value).filter(|&n| n > 0 && n <= cap),
        )
    }
}
