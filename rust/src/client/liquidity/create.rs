//! Atomic pool creation and guarded first deposit.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolCreationFee {
    pub token: Contract,
    pub destination: ScAddress,
    pub volatile: u128,
    pub stable: u128,
    pub concentrated: u128,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreationPayment {
    pub token: Contract,
    pub destination: ScAddress,
    pub amount: u128,
}

impl PoolCreationFee {
    pub fn payment(&self, kind: PoolType) -> CreationPayment {
        let amount = match kind {
            PoolType::Volatile => self.volatile,
            PoolType::Stable => self.stable,
            PoolType::Concentrated => self.concentrated,
        };
        CreationPayment {
            token: self.token,
            destination: self.destination.clone(),
            amount,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CreatePoolParams<'a> {
    pub kind: PoolType,
    pub tokens: &'a [Contract],
    pub fee_bps: u32,
    /// Positional amounts refer to sorted token IDs.
    pub amounts: DepositAmounts<'a>,
    pub slippage_bps: u32,
    pub range: Option<DepositRange<'a>>,
    pub expected_payment: Option<CreationPayment>,
}

#[derive(Debug, Clone)]
pub struct CreatePoolResult<'a> {
    pub pool: Pool<'a>,
    pub payment: CreationPayment,
    pub amounts: Vec<u128>,
    /// Shares for fungible pools, liquidity for a concentrated position.
    pub minted: u128,
}

impl CreatePoolResult<'_> {
    /// Validate the pool identity in a confirmed batch and return the actual
    /// token amounts and minted shares or liquidity.
    pub fn decode_return(&self, value: &ScVal) -> Option<DepositResult> {
        creation_result(value, &self.pool)
    }
}

fn pool_key(value: &ScVal) -> Option<([u8; 32], Contract)> {
    let [ScVal::Bytes(hash), address] = as_vec(value)? else {
        return None;
    };
    Some((hash.as_slice().try_into().ok()?, contract(address)?))
}

fn creation_result(value: &ScVal, pool: &Pool<'_>) -> Option<DepositResult> {
    let [init, deposit] = as_vec(value)? else {
        return None;
    };
    if pool_key(init)? != (pool.index, pool.address) {
        return None;
    }
    DepositResult::decode(deposit, pool.tokens.len()).filter(|r| r.shares > 0)
}

impl AquariusClient {
    pub fn pool_creation_fee(&self) -> Result<PoolCreationFee, Error> {
        let calls = [
            "get_init_pool_payment_token",
            "get_standard_pool_payment_amount",
            "get_stable_pool_payment_amount",
            "get_conc_pool_payment_amount",
            "get_init_pool_payment_address",
        ]
        .map(|name| batch_call(self.network.router(), name, vec![]));
        let result = self.read_batch(&calls)?;
        let invalid = || Error::Invalid("invalid pool creation fees");
        let [
            token,
            volatile,
            stable,
            concentrated,
            ScVal::Address(destination),
        ] = result.as_slice()
        else {
            return Err(invalid());
        };
        Ok(PoolCreationFee {
            token: contract(token).ok_or_else(invalid)?,
            volatile: as_u128(volatile).ok_or_else(invalid)?,
            stable: as_u128(stable).ok_or_else(invalid)?,
            concentrated: as_u128(concentrated).ok_or_else(invalid)?,
            destination: destination.clone(),
        })
    }

    /// Simulate init to resolve the address. Then estimate both calls
    /// together and bind the final authorization to the guarded deposit.
    pub fn prepare_create_pool(
        &self,
        params: CreatePoolParams<'_>,
        options: &TxOptions,
    ) -> Result<Prepared<CreatePoolResult<'_>>, Error> {
        let keep = retained(params.slippage_bps)?;
        let tokens = sort_token_ids(params.tokens);
        valid_tokens(params.kind, &tokens)?;
        let desired = params.amounts.resolve(&tokens)?;
        if desired.iter().all(|n| *n == 0) {
            return Err(Error::Invalid("a pool requires an initial deposit"));
        }
        let (init_method, deposit_method, mut deposit_args) = match (params.kind, params.range) {
            (PoolType::Volatile, None) => ("init_standard_pool", "deposit", vec![owner(options)]),
            (PoolType::Stable, None) => ("init_stableswap_pool", "deposit", vec![owner(options)]),
            (PoolType::Concentrated, Some(range)) => {
                let range = range.resolve(tick_spacing_for_fee(params.fee_bps)?)?;
                (
                    "init_concentrated_pool",
                    "deposit_position",
                    range_args(owner(options), range)?,
                )
            }
            _ => {
                return Err(Error::Invalid(
                    "only a concentrated pool requires a deposit range",
                ));
            }
        };
        deposit_args.push(amounts_val(&desired));
        let payment = self.pool_creation_fee()?.payment(params.kind);
        if params.expected_payment.is_some_and(|p| p != payment) {
            return Err(Error::Invalid("pool creation fee has changed"));
        }
        let user = owner(options);
        let router = self.network.router();
        let init_args = vec![
            user.clone(),
            tokens_val(&tokens),
            ScVal::U32(params.fee_bps),
        ];
        let fee = transfer(
            payment.token,
            &user,
            scval::address(&payment.destination),
            payment.amount,
        )?;
        let init =
            tx::source_invocation(router, init_method, init_args.clone(), vec![fee.clone()])?;
        let (index, address) = pool_key(&self.simulate_operation(init, options)?)
            .ok_or(Error::Invalid("invalid init response"))?;
        let pool = Pool::new(self, address, index, params.kind, params.fee_bps, tokens)?;
        let transfers = pool.transfers(&user, &desired)?;
        let batch = |minimum| {
            let mut args = deposit_args.clone();
            args.push(u128_val(minimum));
            let calls = [
                batch_call(router, init_method, init_args.clone()),
                batch_call(address, deposit_method, args.clone()),
            ];
            let auth = vec![
                invocation(
                    &router.to_sc_address(),
                    init_method,
                    init_args.clone(),
                    vec![fee.clone()],
                ),
                invocation(
                    &address.to_sc_address(),
                    deposit_method,
                    args,
                    transfers.clone(),
                ),
            ];
            batch_operation(self.network.batch(), &options.source, &calls, auth, true)
        };
        let estimate = self.simulate_operation(batch(1)?, options)?;
        let minted = creation_result(&estimate, &pool)
            .ok_or(Error::Invalid("invalid initial deposit estimate"))?
            .shares;
        let minimum = allocation(minted, keep).max(1);
        self.prepare_operation(batch(minimum)?, options, |value| {
            let result = creation_result(value, &pool)?;
            if result.shares < minimum
                || result
                    .amounts
                    .iter()
                    .zip(&desired)
                    .any(|(used, cap)| used > cap)
            {
                return None;
            }
            Some(CreatePoolResult {
                pool,
                payment,
                amounts: result.amounts,
                minted: result.shares,
            })
        })
    }
}
