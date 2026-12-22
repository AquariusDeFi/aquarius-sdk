#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Address(#[from] crate::address::AddressError),
    #[error("{0}")]
    Invalid(&'static str),
}
