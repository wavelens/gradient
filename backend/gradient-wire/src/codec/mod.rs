/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod agreement;
mod primitives;

pub use bytes;
use bytes::{Buf, BufMut, Bytes, BytesMut};
pub use gradient_derive::Proto;

pub const MAX_DECODED_LIST_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EncodeError {
    #[error("{variant} exists since protocol {since}, the peer speaks {version}")]
    NewerThanPeer {
        variant: &'static str,
        since: u16,
        version: u16,
    },
    #[error("{variant} was removed in protocol {until}, the peer speaks {version}")]
    RemovedForPeer {
        variant: &'static str,
        until: u16,
        version: u16,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    #[error("frame ended early")]
    Truncated,
    #[error("{0} bytes left after the message")]
    TrailingBytes(usize),
    #[error("the lists of the message need more than {MAX_DECODED_LIST_BYTES} bytes of memory")]
    TooLarge,
    #[error("varint longer than 64 bits")]
    VarintOverflow,
    #[error("value out of range for {0}")]
    OutOfRange(&'static str),
    #[error("invalid bool byte {0}")]
    InvalidBool(u8),
    #[error("invalid UTF-8")]
    InvalidUtf8,
    #[error("unknown variant {tag} of {ty} at protocol {version}")]
    UnknownVariant {
        ty: &'static str,
        tag: u64,
        version: u16,
    },
}

pub struct MessageInput {
    unread: Bytes,
    remaining_decoded_list_bytes: usize,
}

impl From<Bytes> for MessageInput {
    fn from(unread: Bytes) -> Self {
        Self {
            unread,
            remaining_decoded_list_bytes: MAX_DECODED_LIST_BYTES,
        }
    }
}

impl MessageInput {
    fn reserve_vec_memory<T>(&mut self, count: u64) -> Result<Vec<T>, DecodeError> {
        const { assert!(size_of::<T>() > 0) };
        let count = usize::try_from(count).map_err(|_| DecodeError::TooLarge)?;
        self.remaining_decoded_list_bytes = count
            .checked_mul(size_of::<T>())
            .and_then(|needed| self.remaining_decoded_list_bytes.checked_sub(needed))
            .ok_or(DecodeError::TooLarge)?;
        let mut list = Vec::new();
        list.try_reserve_exact(count)
            .map_err(|_| DecodeError::TooLarge)?;
        Ok(list)
    }
}

pub trait Proto: Sized {
    const OLDEST: u16 = 0;
    const NEWEST: u16 = 0;

    fn encode(&self, version: u16, out: &mut BytesMut) -> Result<(), EncodeError>;
    fn decode(input: &mut MessageInput, version: u16) -> Result<Self, DecodeError>;
    fn describe(version: u16, out: &mut String);

    fn encoded_size(&self, version: u16) -> Result<usize, EncodeError> {
        let mut out = BytesMut::new();
        self.encode(version, &mut out)?;
        Ok(out.len())
    }

    fn encode_slice(items: &[Self], version: u16, out: &mut BytesMut) -> Result<(), EncodeError> {
        items.iter().try_for_each(|item| item.encode(version, out))
    }

    fn decode_vec(
        input: &mut MessageInput,
        count: u64,
        version: u16,
    ) -> Result<Vec<Self>, DecodeError> {
        let mut items = input.reserve_vec_memory(count)?;
        for _ in 0..count {
            items.push(Self::decode(input, version)?);
        }
        Ok(items)
    }

    fn encoded_size_slice(items: &[Self], version: u16) -> Result<usize, EncodeError> {
        items.iter().map(|item| item.encoded_size(version)).sum()
    }
}

pub fn to_bytes<T: Proto>(value: &T, version: u16) -> Result<Bytes, EncodeError> {
    let mut out = BytesMut::new();
    value.encode(version, &mut out)?;
    Ok(out.freeze())
}

pub fn from_bytes<T: Proto>(input: Bytes, version: u16) -> Result<T, DecodeError> {
    let mut input = MessageInput::from(input);
    let value = T::decode(&mut input, version)?;
    if !input.unread.is_empty() {
        return Err(DecodeError::TrailingBytes(input.unread.len()));
    }

    Ok(value)
}

pub const fn max(a: u16, b: u16) -> u16 {
    if a > b { a } else { b }
}

pub const fn max_of(values: &[u16]) -> u16 {
    let mut highest = 0;
    let mut i = 0;
    while i < values.len() {
        highest = max(highest, values[i]);
        i += 1;
    }

    highest
}

pub const fn floor(needed: u16, present_since: u16) -> u16 {
    if needed > present_since { needed } else { 0 }
}

pub fn push_separator(out: &mut String, first: &mut bool) {
    if !*first {
        out.push(',');
    }

    *first = false;
}

pub fn put_varint(out: &mut BytesMut, mut value: u64) {
    while value >= 0x80 {
        out.put_u8(((value & 0x7f) as u8) | 0x80);
        value >>= 7;
    }

    out.put_u8((value & 0x7f) as u8);
}

pub const fn varint_len(value: u64) -> usize {
    (64 - (value | 1).leading_zeros() as usize).div_ceil(7)
}

pub fn variant_wire_tag<T: PartialEq>(variants: &[T], value: &T) -> u64 {
    variants
        .iter()
        .position(|variant| variant == value)
        .map_or(u64::MAX, |index| index as u64)
}

pub fn get_u8(input: &mut MessageInput) -> Result<u8, DecodeError> {
    if !input.unread.has_remaining() {
        return Err(DecodeError::Truncated);
    }

    Ok(input.unread.get_u8())
}

pub fn get_varint(input: &mut MessageInput) -> Result<u64, DecodeError> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = get_u8(input)?;
        if shift == 63 && byte > 1 {
            return Err(DecodeError::VarintOverflow);
        }

        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }

    Err(DecodeError::VarintOverflow)
}

pub fn take(input: &mut MessageInput, len: u64) -> Result<Bytes, DecodeError> {
    let len = usize::try_from(len).map_err(|_| DecodeError::Truncated)?;
    if input.unread.len() < len {
        return Err(DecodeError::Truncated);
    }

    Ok(input.unread.split_to(len))
}

macro_rules! impl_proto_for_shared_struct {
    ($ty:ty { $($field:ident: $field_ty:ty),+ $(,)? }) => {
        impl $crate::codec::Proto for $ty {
            const OLDEST: u16 =
                $crate::codec::max_of(&[$(<$field_ty as $crate::codec::Proto>::OLDEST),+]);
            const NEWEST: u16 =
                $crate::codec::max_of(&[$(<$field_ty as $crate::codec::Proto>::NEWEST),+]);

            fn encode(
                &self,
                version: u16,
                out: &mut $crate::codec::bytes::BytesMut,
            ) -> Result<(), $crate::codec::EncodeError> {
                $($crate::codec::Proto::encode(&self.$field, version, out)?;)+
                Ok(())
            }

            fn encoded_size(&self, version: u16) -> Result<usize, $crate::codec::EncodeError> {
                Ok(0 $(+ $crate::codec::Proto::encoded_size(&self.$field, version)?)+)
            }

            fn decode(
                input: &mut $crate::codec::MessageInput,
                version: u16,
            ) -> Result<Self, $crate::codec::DecodeError> {
                Ok(Self {
                    $($field: <$field_ty as $crate::codec::Proto>::decode(input, version)?),+
                })
            }

            fn describe(version: u16, out: &mut String) {
                out.push('{');
                let mut first = true;
                $(
                    $crate::codec::push_separator(out, &mut first);
                    out.push_str(concat!(stringify!($field), ":"));
                    <$field_ty as $crate::codec::Proto>::describe(version, out);
                )+
                out.push('}');
            }
        }
    };
}

pub(crate) use impl_proto_for_shared_struct;

macro_rules! impl_proto_for_shared_enum {
    ($ty:ident { $($variant:ident),+ $(,)? }) => {
        impl $crate::codec::Proto for $ty {
            const OLDEST: u16 = 0;
            const NEWEST: u16 = 0;

            fn encode(
                &self,
                _version: u16,
                out: &mut $crate::codec::bytes::BytesMut,
            ) -> Result<(), $crate::codec::EncodeError> {
                let tag = $crate::codec::variant_wire_tag(&[$($ty::$variant),+], self);
                $crate::codec::put_varint(out, tag);
                Ok(())
            }

            fn encoded_size(&self, _version: u16) -> Result<usize, $crate::codec::EncodeError> {
                let tag = $crate::codec::variant_wire_tag(&[$($ty::$variant),+], self);
                Ok($crate::codec::varint_len(tag))
            }

            fn decode(
                input: &mut $crate::codec::MessageInput,
                version: u16,
            ) -> Result<Self, $crate::codec::DecodeError> {
                let tag = $crate::codec::get_varint(input)?;
                usize::try_from(tag)
                    .ok()
                    .and_then(|index| [$($ty::$variant),+].get(index).copied())
                    .ok_or($crate::codec::DecodeError::UnknownVariant {
                        ty: stringify!($ty),
                        tag,
                        version,
                    })
            }

            fn describe(_version: u16, out: &mut String) {
                out.push('[');
                let mut first = true;
                for (index, variant) in [$(stringify!($variant)),+].iter().enumerate() {
                    $crate::codec::push_separator(out, &mut first);
                    out.push_str(&format!("{index}:{variant}{{}}"));
                }
                out.push(']');
            }
        }
    };
}

pub(crate) use impl_proto_for_shared_enum;
