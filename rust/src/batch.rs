//! Atomic calls and read-only batches with bounded simulation cost.
use crate::{AquariusClient, Contract, Error, TxOptions, prepare::Prepared, scval, tx};
use stellar_xdr::{Operation, ScVal, SorobanAuthorizedInvocation};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchCall {
    pub contract: Contract,
    pub method: String,
    pub args: Vec<ScVal>,
}

impl BatchCall {
    pub fn to_scval(&self) -> Result<ScVal, Error> {
        tx::check_symbol(&self.method)?;
        Ok(scval::vec(vec![
            self.contract.to_sc_val(),
            scval::symbol(&self.method),
            scval::vec(self.args.clone()),
        ]))
    }
}

pub fn batch_args(
    source: &[u8; 32],
    calls: &[BatchCall],
    return_results: bool,
) -> Result<Vec<ScVal>, Error> {
    if calls.is_empty() {
        return Err(Error::Invalid("empty batch"));
    }
    Ok(vec![
        scval::vec(vec![ScVal::Address(tx::account(source))]),
        scval::vec(
            calls
                .iter()
                .map(BatchCall::to_scval)
                .collect::<Result<_, _>>()?,
        ),
        ScVal::Bool(return_results),
    ])
}

pub fn batch_operation(
    batch: Contract,
    source: &[u8; 32],
    calls: &[BatchCall],
    children: Vec<SorobanAuthorizedInvocation>,
    return_results: bool,
) -> Result<Operation, Error> {
    tx::source_invocation(
        batch,
        "batch",
        batch_args(source, calls, return_results)?,
        children,
    )
}

impl AquariusClient {
    pub fn prepare_batch(
        &self,
        calls: &[BatchCall],
        children: Vec<SorobanAuthorizedInvocation>,
        options: &TxOptions,
    ) -> Result<Prepared<Vec<ScVal>>, Error> {
        let op = batch_operation(
            self.network().batch(),
            &options.source,
            calls,
            children,
            true,
        )?;
        self.prepare_operation(op, options, |val| {
            scval::as_vec(val)
                .filter(|v| v.len() == calls.len())
                .map(<[_]>::to_vec)
        })
    }

    pub fn read_batch(&self, calls: &[BatchCall]) -> Result<Vec<ScVal>, Error> {
        self.read_batch_with(self.network().batch(), calls)
    }
    pub fn read_batch_with(
        &self,
        batch: Contract,
        calls: &[BatchCall],
    ) -> Result<Vec<ScVal>, Error> {
        if calls.is_empty() {
            return Ok(vec![]);
        }
        let args = batch_args(&self.network().read_source(), calls, true)?;
        match self.read_contract(batch, "batch", args) {
            Ok(value) => scval::as_vec(&value)
                .filter(|v| v.len() == calls.len())
                .map(<[_]>::to_vec)
                .ok_or(Error::Invalid("batch result count mismatch")),
            Err(Error::Prepare(error)) if error.is_resource_limit() && calls.len() > 1 => {
                let (left, right) = calls.split_at(calls.len().div_ceil(2));
                let mut values = self.read_batch_with(batch, left)?;
                values.extend(self.read_batch_with(batch, right)?);
                Ok(values)
            }
            Err(error) => Err(error),
        }
    }
}
