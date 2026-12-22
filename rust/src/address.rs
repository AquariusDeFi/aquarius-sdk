//! Contract addresses.

use std::{fmt, str::FromStr};

use stellar_xdr::{ContractId, Hash, ScAddress, ScVal};

/// A contract address: the 32-byte contract id behind a `C…` strkey.
///
/// Tokens, pools, the router and the settlement are all contracts, so callers can key them
/// by their id; `Display` and `FromStr` use the strkey.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Contract(pub [u8; 32]);

impl Contract {
    pub fn to_sc_address(&self) -> ScAddress {
        ScAddress::Contract(ContractId(Hash(self.0)))
    }

    pub fn to_sc_val(&self) -> ScVal {
        ScVal::Address(self.to_sc_address())
    }

    /// The contract an `ScAddress` names, or `None` for any other kind of address.
    pub fn from_sc_address(address: &ScAddress) -> Option<Self> {
        match address {
            ScAddress::Contract(ContractId(Hash(id))) => Some(Self(*id)),
            _ => None,
        }
    }

    /// The strkey, as an owned string.
    pub fn strkey(&self) -> String {
        stellar_strkey::Contract(self.0)
            .to_string()
            .as_str()
            .to_owned()
    }
}

/// The text is not a contract strkey.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressError(pub String);

impl fmt::Display for AddressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AddressError {}

impl FromStr for Contract {
    type Err = AddressError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        stellar_strkey::Contract::from_string(text)
            .map(|contract| Self(contract.0))
            .map_err(|_| AddressError("invalid contract address".into()))
    }
}

impl fmt::Display for Contract {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(stellar_strkey::Contract(self.0).to_string().as_str())
    }
}

impl fmt::Debug for Contract {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Lower-case hex of `bytes`.
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(DIGITS[usize::from(byte >> 4)] as char);
        text.push(DIGITS[usize::from(byte & 0xf)] as char);
    }
    text
}

/// The 32 bytes of a 64-digit lower-case hex string, such as a WASM hash.
pub fn parse_hash(text: &str) -> Option<[u8; 32]> {
    let digits = text.as_bytes();
    if digits.len() != 64 {
        return None;
    }
    let value = |digit: u8| match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        _ => None,
    };
    let mut hash = [0_u8; 32];
    for (index, byte) in hash.iter_mut().enumerate() {
        *byte = (value(digits[2 * index])? << 4) | value(digits[2 * index + 1])?;
    }
    Some(hash)
}

/// Resolve a Stellar account or contract strkey for a contract argument.
pub fn parse_address(text: &str) -> Result<ScAddress, AddressError> {
    match text.as_bytes().first() {
        Some(b'C') => Ok(text.parse::<Contract>()?.to_sc_address()),
        Some(b'G') => stellar_strkey::ed25519::PublicKey::from_string(text)
            .map(|key| crate::tx::account(&key.0))
            .map_err(|_| AddressError("invalid account address".into())),
        _ => Err(AddressError(
            "expected a Stellar account or contract".into(),
        )),
    }
}

/// A known classic asset can authorize opening a trustline. A bare contract cannot.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Asset {
    Native,
    Classic { code: String, issuer: String },
    Contract(Contract),
}
pub const XLM: Asset = Asset::Native;

impl fmt::Display for Asset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Native => f.write_str("XLM"),
            Self::Classic { code, .. } => f.write_str(code),
            Self::Contract(id) => fmt::Display::fmt(id, f),
        }
    }
}

impl Asset {
    pub fn is_native(&self) -> bool {
        matches!(self, Self::Native)
    }

    pub fn classic(code: impl Into<String>, issuer: impl Into<String>) -> Self {
        Self::Classic {
            code: code.into(),
            issuer: issuer.into(),
        }
    }
    pub fn contract_id(&self, network: crate::Network) -> Result<Contract, crate::Error> {
        match self {
            Self::Native => Ok(network.native()),
            Self::Classic { code, issuer } => Ok(network.classic(code, issuer)?),
            Self::Contract(id) => Ok(*id),
        }
    }
    pub fn to_classic(&self) -> Result<stellar_xdr::Asset, AddressError> {
        match self {
            Self::Native => Ok(stellar_xdr::Asset::Native),
            Self::Classic { code, issuer } => crate::network::classic_asset(code, issuer),
            Self::Contract(_) => Err(AddressError(
                "contract ID alone cannot identify a classic asset".into(),
            )),
        }
    }
}

impl From<Contract> for Asset {
    fn from(value: Contract) -> Self {
        Self::Contract(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const XLM: &str = "CAS3J7GYLGXMF6TDJBBYYSE3HQ6BBSMLNUQ34T6TZMYMW2EVH34XOWMA";

    #[test]
    fn a_contract_round_trips_through_its_strkey() {
        let contract: Contract = XLM.parse().unwrap();
        assert_eq!(contract.to_string(), XLM);
        assert_eq!(contract.strkey(), XLM);
        assert_eq!(
            Contract::from_sc_address(&contract.to_sc_address()),
            Some(contract)
        );
        let account = stellar_strkey::ed25519::PublicKey([7; 32]).to_string();
        assert!(account.as_str().parse::<Contract>().is_err());
        assert!("not a strkey".parse::<Contract>().is_err());
    }

    #[test]
    fn hashes_round_trip_through_hex() {
        let text = &"a1".repeat(32);
        assert_eq!(hex(&parse_hash(text).unwrap()), *text);
        assert_eq!(parse_hash(&text.to_uppercase()), None);
        assert_eq!(parse_hash(&text[1..]), None);
    }
}
