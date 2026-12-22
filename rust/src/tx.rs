//! Unsigned Soroban transactions and network-bound signature payloads.

use sha2::{Digest, Sha256};
use stellar_xdr::{
    Hash, HostFunction, InvokeContractArgs, InvokeHostFunctionOp, Memo, MuxedAccount, Operation,
    OperationBody, Preconditions, ScVal, SequenceNumber, SorobanAuthorizationEntry, TimeBounds,
    TimePoint, Transaction, TransactionEnvelope, TransactionExt, TransactionSignaturePayload,
    TransactionSignaturePayloadTaggedTransaction, TransactionV1Envelope, Uint256,
};

use crate::{Contract, scval};

/// Construct one contract invocation with a fixed authorization tree.
pub(crate) fn invocation(
    contract: Contract,
    name: &str,
    args: Vec<ScVal>,
    auth: Vec<SorobanAuthorizationEntry>,
) -> Operation {
    Operation {
        source_account: None,
        body: OperationBody::InvokeHostFunction(InvokeHostFunctionOp {
            host_function: HostFunction::InvokeContract(InvokeContractArgs {
                contract_address: contract.to_sc_address(),
                function_name: name.try_into().expect("known function"),
                args: args.try_into().expect("fixed argument list"),
            }),
            auth: auth.try_into().expect("fixed authorization list"),
        }),
    }
}

/// Caller-controlled transaction bounds. Sequence is the number for this transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxOptions {
    pub source: [u8; 32],
    pub sequence: i64,
    pub base_fee: u32,
    pub max_time: u64,
}

impl TxOptions {
    /// Build an unsigned, single-operation transaction with these exact bounds.
    /// Contract calls still require simulation and resource assembly before signing.
    pub fn build(&self, operation: Operation) -> Transaction {
        Transaction {
            source_account: MuxedAccount::Ed25519(Uint256(self.source)),
            fee: self.base_fee,
            seq_num: SequenceNumber(self.sequence),
            cond: Preconditions::Time(TimeBounds {
                min_time: TimePoint(0),
                max_time: TimePoint(self.max_time),
            }),
            memo: Memo::None,
            operations: vec![operation].try_into().expect("one operation fits"),
            ext: TransactionExt::V0,
        }
    }
}

pub(crate) fn envelope(transaction: &Transaction) -> TransactionEnvelope {
    TransactionEnvelope::Tx(TransactionV1Envelope {
        tx: transaction.clone(),
        signatures: Default::default(),
    })
}

/// The hash a signature commits to: SHA-256 of the signature payload on `network_id`.
pub fn transaction_hash(transaction: &Transaction, network_id: &[u8; 32]) -> [u8; 32] {
    let payload = TransactionSignaturePayload {
        network_id: Hash(*network_id),
        tagged_transaction: TransactionSignaturePayloadTaggedTransaction::Tx(transaction.clone()),
    };
    Sha256::digest(scval::to_xdr(&payload)).into()
}

pub fn account(key: &[u8; 32]) -> stellar_xdr::ScAddress {
    use stellar_xdr::{AccountId, PublicKey, ScAddress};
    ScAddress::Account(AccountId(PublicKey::PublicKeyTypeEd25519(Uint256(*key))))
}

pub(crate) fn check_symbol(name: &str) -> Result<(), crate::Error> {
    if name.is_empty()
        || name.len() > 32
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(crate::Error::Invalid("invalid contract method"));
    }
    Ok(())
}

pub fn authorized_invocation(
    contract: Contract,
    name: &str,
    args: Vec<ScVal>,
    children: Vec<stellar_xdr::SorobanAuthorizedInvocation>,
) -> Result<stellar_xdr::SorobanAuthorizedInvocation, crate::Error> {
    check_symbol(name)?;
    Ok(crate::order::invocation(
        &contract.to_sc_address(),
        name,
        args,
        children,
    ))
}

pub fn source_account_entry(
    root: stellar_xdr::SorobanAuthorizedInvocation,
) -> SorobanAuthorizationEntry {
    SorobanAuthorizationEntry {
        credentials: stellar_xdr::SorobanCredentials::SourceAccount,
        root_invocation: root,
    }
}

pub fn source_invocation(
    contract: Contract,
    name: &str,
    args: Vec<ScVal>,
    children: Vec<stellar_xdr::SorobanAuthorizedInvocation>,
) -> Result<Operation, crate::Error> {
    let root = authorized_invocation(contract, name, args.clone(), children)?;
    Ok(invocation(
        contract,
        name,
        args,
        vec![source_account_entry(root)],
    ))
}

pub fn contract_operation(
    contract: Contract,
    name: &str,
    args: Vec<ScVal>,
    auth: Option<Vec<SorobanAuthorizationEntry>>,
) -> Result<Operation, crate::Error> {
    match auth {
        None => source_invocation(contract, name, args, vec![]),
        Some(auth) => {
            check_symbol(name)?;
            Ok(invocation(contract, name, args, auth))
        }
    }
}
