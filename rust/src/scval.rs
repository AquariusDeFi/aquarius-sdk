//! Builders of the contract values the settlement takes, encoded as the Aquarius SDK
//! encodes them: struct fields as maps sorted by field name, enum variants as vectors
//! headed by their symbol.

use stellar_xdr::{
    Int128Parts, Limits, ReadXdr, ScAddress, ScBytes, ScMap, ScMapEntry, ScSymbol, ScVal, ScVec,
    UInt128Parts, WriteXdr,
};

pub fn symbol(name: &str) -> ScVal {
    ScVal::Symbol(ScSymbol(
        name.try_into().expect("a symbol has at most 32 characters"),
    ))
}

pub fn vec(items: Vec<ScVal>) -> ScVal {
    ScVal::Vec(Some(ScVec(
        items.try_into().expect("a vector fits its length bound"),
    )))
}

pub fn address(address: &ScAddress) -> ScVal {
    ScVal::Address(address.clone())
}

pub fn bytes(value: &[u8]) -> ScVal {
    ScVal::Bytes(ScBytes(
        value
            .to_vec()
            .try_into()
            .expect("bytes fit their length bound"),
    ))
}

pub fn u128_val(value: u128) -> ScVal {
    ScVal::U128(UInt128Parts {
        hi: (value >> 64) as u64,
        lo: value as u64,
    })
}

pub fn i128_val(value: i128) -> ScVal {
    ScVal::I128(Int128Parts {
        hi: (value >> 64) as i64,
        lo: value as u64,
    })
}

/// A struct: a map of its fields sorted by name, as `scval.to_struct` sorts them.
pub fn structure(mut fields: Vec<(&str, ScVal)>) -> ScVal {
    fields.sort_by(|left, right| left.0.cmp(right.0));
    let entries: Vec<ScMapEntry> = fields
        .into_iter()
        .map(|(name, val)| ScMapEntry {
            key: symbol(name),
            val,
        })
        .collect();
    ScVal::Map(Some(ScMap(
        entries.try_into().expect("a map fits its length bound"),
    )))
}

/// The XDR of a value; every value built here encodes.
pub fn to_xdr<T: WriteXdr>(value: &T) -> Vec<u8> {
    value.to_xdr(Limits::none()).expect("a built value encodes")
}

pub fn to_base64<T: WriteXdr>(value: &T) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(to_xdr(value))
}

/// How deep untrusted XDR may nest, the SDK's decoding depth limit.
pub const MAX_XDR_DEPTH: u32 = 512;

/// A value from XDR that must be consumed exactly, nested at most [`MAX_XDR_DEPTH`] deep.
pub fn from_xdr<T: ReadXdr>(bytes: &[u8]) -> Option<T> {
    T::from_xdr(
        bytes,
        Limits {
            depth: MAX_XDR_DEPTH,
            len: bytes.len(),
        },
    )
    .ok()
}

/// Decode standard base64 and consume the full XDR object.
pub fn from_base64<T: ReadXdr>(text: &str) -> Option<T> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(text)
        .ok()?;
    from_xdr(&bytes)
}

pub fn as_u128(value: &ScVal) -> Option<u128> {
    let ScVal::U128(n) = value else { return None };
    Some((u128::from(n.hi) << 64) | u128::from(n.lo))
}
pub fn as_i128(value: &ScVal) -> Option<i128> {
    let ScVal::I128(n) = value else { return None };
    Some((i128::from(n.hi) << 64) | i128::from(n.lo))
}
pub fn as_vec(value: &ScVal) -> Option<&[ScVal]> {
    let ScVal::Vec(Some(values)) = value else {
        return None;
    };
    Some(values.as_slice())
}
/// Get a symbol-keyed field, rejecting ambiguous duplicates.
pub fn field<'a>(value: &'a ScVal, name: &str) -> Option<&'a ScVal> {
    let ScVal::Map(Some(entries)) = value else {
        return None;
    };
    let mut matching = entries
        .iter()
        .filter(|e| matches!(&e.key,ScVal::Symbol(key) if key.0.as_slice()==name.as_bytes()));
    let first = matching.next()?;
    matching.next().is_none().then_some(&first.val)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structures_sort_their_fields_by_name() {
        let value = structure(vec![("b", symbol("x")), ("a", u128_val(1))]);
        let ScVal::Map(Some(map)) = value else {
            panic!("a struct is a map")
        };
        let keys: Vec<&ScVal> = map.iter().map(|entry| &entry.key).collect();
        assert_eq!(keys, [&symbol("a"), &symbol("b")]);
    }

    #[test]
    fn i128_round_trips_negative_values() {
        let ScVal::I128(parts) = i128_val(-2) else {
            unreachable!()
        };
        assert_eq!(parts.hi, -1);
        assert_eq!(parts.lo, u64::MAX - 1);
    }
}
