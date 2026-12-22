//! Network and native asset identifiers.

use crate::Contract;
use sha2::{Digest, Sha256};
use stellar_xdr::{
    Asset, ContractIdPreimage, Hash, HashIdPreimage, HashIdPreimageContractId, Limits, ScAddress,
    WriteXdr,
};

pub const MAINNET_PASSPHRASE: &str = "Public Global Stellar Network ; September 2015";
pub const TESTNET_PASSPHRASE: &str = "Test SDF Network ; September 2015";

/// The SHA-256 of a network passphrase, which every signature commits to.
pub fn network_id(passphrase: &str) -> [u8; 32] {
    Sha256::digest(passphrase.as_bytes()).into()
}

/// The Stellar Asset Contract of the native asset on a network.
pub fn native_token(passphrase: &str) -> Contract {
    asset_contract(passphrase, Asset::Native)
}

/// Resolve a classic credit asset to its network-specific token contract.
pub fn classic_token(
    passphrase: &str,
    code: &str,
    issuer: &str,
) -> Result<Contract, crate::address::AddressError> {
    Ok(asset_contract(passphrase, classic_asset(code, issuer)?))
}

pub(crate) fn classic_asset(
    code: &str,
    issuer: &str,
) -> Result<Asset, crate::address::AddressError> {
    use crate::address::AddressError;
    use stellar_xdr::{
        AccountId, AlphaNum4, AlphaNum12, AssetCode4, AssetCode12, PublicKey, Uint256,
    };
    if !(1..=12).contains(&code.len()) || !code.bytes().all(|c| c.is_ascii_alphanumeric()) {
        return Err(AddressError("invalid asset code".into()));
    }
    let public = stellar_strkey::ed25519::PublicKey::from_string(issuer)
        .map_err(|_| AddressError("invalid asset issuer".into()))?;
    let issuer = AccountId(PublicKey::PublicKeyTypeEd25519(Uint256(public.0)));
    let asset = if code.len() <= 4 {
        let mut bytes = [0; 4];
        bytes[..code.len()].copy_from_slice(code.as_bytes());
        Asset::CreditAlphanum4(AlphaNum4 {
            asset_code: AssetCode4(bytes),
            issuer,
        })
    } else {
        let mut bytes = [0; 12];
        bytes[..code.len()].copy_from_slice(code.as_bytes());
        Asset::CreditAlphanum12(AlphaNum12 {
            asset_code: AssetCode12(bytes),
            issuer,
        })
    };
    Ok(asset)
}

fn asset_contract(passphrase: &str, asset: Asset) -> Contract {
    let preimage = HashIdPreimage::ContractId(HashIdPreimageContractId {
        network_id: Hash(network_id(passphrase)),
        contract_id_preimage: ContractIdPreimage::Asset(asset),
    });
    let xdr = preimage
        .to_xdr(Limits::none())
        .expect("a contract id preimage encodes");
    Contract(Sha256::digest(xdr).into())
}

/// An address as its strkey: `G…` accounts, `C…` contracts, `M…` muxed accounts, `B…`
/// claimable balances and `L…` liquidity pools.
pub fn address_strkey(address: &ScAddress) -> String {
    use stellar_strkey::{Contract as StrContract, ed25519};
    match address {
        ScAddress::Account(account) => {
            let stellar_xdr::PublicKey::PublicKeyTypeEd25519(key) = &account.0;
            ed25519::PublicKey(key.0).to_string().as_str().to_owned()
        }
        ScAddress::Contract(contract) => StrContract(contract.0.0).to_string().as_str().to_owned(),
        ScAddress::MuxedAccount(muxed) => ed25519::MuxedAccount {
            ed25519: muxed.ed25519.0,
            id: muxed.id,
        }
        .to_string()
        .as_str()
        .to_owned(),
        ScAddress::ClaimableBalance(stellar_xdr::ClaimableBalanceId::ClaimableBalanceIdTypeV0(
            hash,
        )) => stellar_strkey::ClaimableBalance::V0(hash.0)
            .to_string()
            .as_str()
            .to_owned(),
        ScAddress::LiquidityPool(pool) => stellar_strkey::LiquidityPool(pool.0.0)
            .to_string()
            .as_str()
            .to_owned(),
        ScAddress::MuxedContract(muxed) => stellar_strkey::MuxedContract {
            contract_id: muxed.contract_id.0.0,
            id: muxed.id,
        }
        .to_string()
        .as_str()
        .to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_native_token_is_derived_from_the_passphrase() {
        assert_eq!(
            native_token(MAINNET_PASSPHRASE).to_string(),
            "CAS3J7GYLGXMF6TDJBBYYSE3HQ6BBSMLNUQ34T6TZMYMW2EVH34XOWMA"
        );
        assert_eq!(
            native_token(TESTNET_PASSPHRASE).to_string(),
            "CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC"
        );
    }
}

/// Built-in production and test network settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Network {
    Mainnet,
    Testnet,
}

impl Network {
    pub fn passphrase(self) -> &'static str {
        match self {
            Self::Mainnet => MAINNET_PASSPHRASE,
            Self::Testnet => TESTNET_PASSPHRASE,
        }
    }
    pub fn native(self) -> Contract {
        native_token(self.passphrase())
    }
    pub fn classic(
        self,
        code: &str,
        issuer: &str,
    ) -> Result<Contract, crate::address::AddressError> {
        classic_token(self.passphrase(), code, issuer)
    }
    pub fn router(self) -> Contract {
        match self {
            Self::Mainnet => "CBQDHNBFBZYE4MKPWBSJOPIYLW4SFSXAXUTSXJN76GNKYVYPCKWC6QUK",
            Self::Testnet => "CBCFTQSPDBAIZ6R6PJQKSQWKNKWH2QIV3I4J72SHWBIK3ADRRAM5A6GD",
        }
        .parse()
        .expect("valid router preset")
    }
    pub fn batch(self) -> Contract {
        match self {
            Self::Mainnet => "CBZX5A64HWVYXGGXSSWGYZZTUYFNGVKLAESK3XOZDJXYKLOY7MTCFAEV",
            Self::Testnet => "CCNMIX72UQIM44MB4T3LIKIMADPFBNIBVHTX27QTFLB6IACJLRWM6PA4",
        }
        .parse()
        .expect("valid batch contract preset")
    }
    pub fn reward_token(self) -> Contract {
        self.classic("AQUA", self.reward_issuer())
            .expect("valid reward token preset")
    }
    pub fn reward_issuer(self) -> &'static str {
        match self {
            Self::Mainnet => "GBNZILSTVQZ4R7IKQDGHYGY2QXL5QOFJYQMXPKWRRM5PAV7Y4M67AQUA",
            Self::Testnet => "GAHPYWLK6YRN7CVYZOO4H3VDRZ7PVF5UJGLZCSPAEIKJE2XSWF5LAGER",
        }
    }
    pub(crate) fn read_source(self) -> [u8; 32] {
        stellar_strkey::ed25519::PublicKey::from_string(self.reward_issuer())
            .expect("valid read source")
            .0
    }

    pub fn endpoints(self) -> Endpoints {
        let (api, rpc) = match self {
            Self::Mainnet => (
                "https://amm-api.aqua.network",
                "https://soroban-rpc.aqua.network",
            ),
            Self::Testnet => (
                "https://amm-api-testnet.aqua.network",
                "https://soroban-testnet.stellar.org:443",
            ),
        };
        Endpoints {
            api: format!("{api}/api/external/v2"),
            registry: format!("{api}/api/external/v1/limit-orders"),
            rpc: rpc.to_owned(),
            horizon: match self {
                Self::Mainnet => "https://horizon.stellar.org",
                Self::Testnet => "https://horizon-testnet.stellar.org",
            }
            .to_owned(),
        }
    }
}

/// Trusted endpoint overrides. Use the same network for all services.
#[derive(Clone)]
pub struct Endpoints {
    pub api: String,
    pub registry: String,
    pub rpc: String,
    pub horizon: String,
}

impl std::fmt::Debug for Endpoints {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoints").finish_non_exhaustive()
    }
}
