/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::net::Ipv4Addr;

use bytes::{BufMut, Bytes, BytesMut};
use gradient_secret::{SecretBytes, SecretString};

use super::{
    DecodeError, EncodeError, MessageInput, Proto, get_u8, get_varint, max, put_varint, take,
    varint_len,
};

macro_rules! unsigned {
    ($($ty:ty),*) => {$(
        impl Proto for $ty {
            fn encode(&self, _: u16, out: &mut BytesMut) -> Result<(), EncodeError> {
                put_varint(out, u64::from(*self));
                Ok(())
            }

            fn decode(input: &mut MessageInput, _: u16) -> Result<Self, DecodeError> {
                <$ty>::try_from(get_varint(input)?)
                    .map_err(|_| DecodeError::OutOfRange(stringify!($ty)))
            }

            fn describe(_: u16, out: &mut String) {
                out.push_str(stringify!($ty));
            }

            fn encoded_size(&self, _: u16) -> Result<usize, EncodeError> {
                Ok(varint_len(u64::from(*self)))
            }
        }
    )*};
}

unsigned!(u16, u32, u64);

impl Proto for u8 {
    fn encode(&self, _: u16, out: &mut BytesMut) -> Result<(), EncodeError> {
        out.put_u8(*self);
        Ok(())
    }

    fn decode(input: &mut MessageInput, _: u16) -> Result<Self, DecodeError> {
        get_u8(input)
    }

    fn describe(_: u16, out: &mut String) {
        out.push_str("u8");
    }

    fn encoded_size(&self, _: u16) -> Result<usize, EncodeError> {
        Ok(1)
    }

    fn encode_slice(items: &[Self], _: u16, out: &mut BytesMut) -> Result<(), EncodeError> {
        out.put_slice(items);
        Ok(())
    }

    fn decode_vec(input: &mut MessageInput, count: u64, _: u16) -> Result<Vec<Self>, DecodeError> {
        Ok(take(input, count)?.to_vec())
    }

    fn encoded_size_slice(items: &[Self], _: u16) -> Result<usize, EncodeError> {
        Ok(items.len())
    }
}

impl Proto for i64 {
    fn encode(&self, _: u16, out: &mut BytesMut) -> Result<(), EncodeError> {
        put_varint(out, ((*self << 1) ^ (*self >> 63)) as u64);
        Ok(())
    }

    fn decode(input: &mut MessageInput, _: u16) -> Result<Self, DecodeError> {
        let raw = get_varint(input)?;
        Ok((raw >> 1) as i64 ^ -((raw & 1) as i64))
    }

    fn describe(_: u16, out: &mut String) {
        out.push_str("i64");
    }
}

impl Proto for i32 {
    fn encode(&self, version: u16, out: &mut BytesMut) -> Result<(), EncodeError> {
        i64::from(*self).encode(version, out)
    }

    fn decode(input: &mut MessageInput, version: u16) -> Result<Self, DecodeError> {
        i32::try_from(i64::decode(input, version)?).map_err(|_| DecodeError::OutOfRange("i32"))
    }

    fn describe(_: u16, out: &mut String) {
        out.push_str("i32");
    }
}

impl Proto for f32 {
    fn encode(&self, _: u16, out: &mut BytesMut) -> Result<(), EncodeError> {
        out.put_f32_le(*self);
        Ok(())
    }

    fn decode(input: &mut MessageInput, _: u16) -> Result<Self, DecodeError> {
        let raw = take(input, 4)?;
        Ok(f32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
    }

    fn describe(_: u16, out: &mut String) {
        out.push_str("f32");
    }
}

impl Proto for bool {
    fn encode(&self, _: u16, out: &mut BytesMut) -> Result<(), EncodeError> {
        out.put_u8(u8::from(*self));
        Ok(())
    }

    fn decode(input: &mut MessageInput, _: u16) -> Result<Self, DecodeError> {
        match get_u8(input)? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(DecodeError::InvalidBool(other)),
        }
    }

    fn describe(_: u16, out: &mut String) {
        out.push_str("bool");
    }

    fn encoded_size(&self, _: u16) -> Result<usize, EncodeError> {
        Ok(1)
    }
}

impl Proto for String {
    fn encode(&self, _: u16, out: &mut BytesMut) -> Result<(), EncodeError> {
        put_varint(out, self.len() as u64);
        out.put_slice(self.as_bytes());
        Ok(())
    }

    fn decode(input: &mut MessageInput, _: u16) -> Result<Self, DecodeError> {
        let len = get_varint(input)?;
        String::from_utf8(take(input, len)?.to_vec()).map_err(|_| DecodeError::InvalidUtf8)
    }

    fn describe(_: u16, out: &mut String) {
        out.push_str("str");
    }

    fn encoded_size(&self, _: u16) -> Result<usize, EncodeError> {
        Ok(varint_len(self.len() as u64) + self.len())
    }
}

impl Proto for Bytes {
    fn encode(&self, _: u16, out: &mut BytesMut) -> Result<(), EncodeError> {
        put_varint(out, self.len() as u64);
        out.put_slice(self);
        Ok(())
    }

    fn decode(input: &mut MessageInput, _: u16) -> Result<Self, DecodeError> {
        let len = get_varint(input)?;
        take(input, len)
    }

    fn describe(_: u16, out: &mut String) {
        out.push_str("bytes");
    }
}

impl Proto for SecretBytes {
    fn encode(&self, _: u16, out: &mut BytesMut) -> Result<(), EncodeError> {
        put_varint(out, self.expose().len() as u64);
        out.put_slice(self.expose());
        Ok(())
    }

    fn decode(input: &mut MessageInput, _: u16) -> Result<Self, DecodeError> {
        let len = get_varint(input)?;
        Ok(SecretBytes::from(take(input, len)?.as_ref()))
    }

    fn describe(_: u16, out: &mut String) {
        out.push_str("bytes");
    }
}

impl Proto for SecretString {
    fn encode(&self, _: u16, out: &mut BytesMut) -> Result<(), EncodeError> {
        put_varint(out, self.expose().len() as u64);
        out.put_slice(self.expose().as_bytes());
        Ok(())
    }

    fn decode(input: &mut MessageInput, version: u16) -> Result<Self, DecodeError> {
        SecretString::from_utf8(SecretBytes::decode(input, version)?)
            .ok_or(DecodeError::InvalidUtf8)
    }

    fn describe(_: u16, out: &mut String) {
        out.push_str("str");
    }
}

impl Proto for Ipv4Addr {
    fn encode(&self, version: u16, out: &mut BytesMut) -> Result<(), EncodeError> {
        u32::from(*self).encode(version, out)
    }

    fn decode(input: &mut MessageInput, version: u16) -> Result<Self, DecodeError> {
        u32::decode(input, version).map(Ipv4Addr::from)
    }

    fn describe(_: u16, out: &mut String) {
        out.push_str("ipv4");
    }
}

impl Proto for uuid::Uuid {
    fn encode(&self, _: u16, out: &mut BytesMut) -> Result<(), EncodeError> {
        out.put_slice(self.as_bytes());
        Ok(())
    }

    fn decode(input: &mut MessageInput, _: u16) -> Result<Self, DecodeError> {
        uuid::Uuid::from_slice(&take(input, 16)?).map_err(|_| DecodeError::OutOfRange("uuid"))
    }

    fn describe(_: u16, out: &mut String) {
        out.push_str("uuid");
    }
}

impl<T: Proto> Proto for Option<T> {
    const OLDEST: u16 = T::OLDEST;
    const NEWEST: u16 = T::NEWEST;

    fn encode(&self, version: u16, out: &mut BytesMut) -> Result<(), EncodeError> {
        match self {
            None => out.put_u8(0),
            Some(value) => {
                out.put_u8(1);
                value.encode(version, out)?;
            }
        }

        Ok(())
    }

    fn decode(input: &mut MessageInput, version: u16) -> Result<Self, DecodeError> {
        match get_u8(input)? {
            0 => Ok(None),
            1 => T::decode(input, version).map(Some),
            other => Err(DecodeError::InvalidBool(other)),
        }
    }

    fn describe(version: u16, out: &mut String) {
        out.push_str("opt<");
        T::describe(version, out);
        out.push('>');
    }

    fn encoded_size(&self, version: u16) -> Result<usize, EncodeError> {
        match self {
            None => Ok(1),
            Some(value) => Ok(1 + value.encoded_size(version)?),
        }
    }
}

fn put_length_prefixed_slice<T: Proto>(
    items: &[T],
    version: u16,
    out: &mut BytesMut,
) -> Result<(), EncodeError> {
    put_varint(out, items.len() as u64);
    T::encode_slice(items, version, out)
}

fn encoded_slice_size<T: Proto>(items: &[T], version: u16) -> Result<usize, EncodeError> {
    Ok(varint_len(items.len() as u64) + T::encoded_size_slice(items, version)?)
}

impl<T: Proto> Proto for Vec<T> {
    const OLDEST: u16 = T::OLDEST;
    const NEWEST: u16 = T::NEWEST;

    fn encode(&self, version: u16, out: &mut BytesMut) -> Result<(), EncodeError> {
        put_length_prefixed_slice(self, version, out)
    }

    fn decode(input: &mut MessageInput, version: u16) -> Result<Self, DecodeError> {
        let count = get_varint(input)?;
        if count > input.unread.len() as u64 {
            return Err(DecodeError::Truncated);
        }

        T::decode_vec(input, count, version)
    }

    fn encoded_size(&self, version: u16) -> Result<usize, EncodeError> {
        encoded_slice_size(self, version)
    }

    fn describe(version: u16, out: &mut String) {
        let mut item = String::new();
        T::describe(version, &mut item);
        if item == "u8" {
            out.push_str("bytes");
        } else {
            out.push_str("seq<");
            out.push_str(&item);
            out.push('>');
        }
    }
}

impl<T: Proto + Clone> Proto for Cow<'static, [T]> {
    const OLDEST: u16 = T::OLDEST;
    const NEWEST: u16 = T::NEWEST;

    fn encode(&self, version: u16, out: &mut BytesMut) -> Result<(), EncodeError> {
        put_length_prefixed_slice(self, version, out)
    }

    fn decode(input: &mut MessageInput, version: u16) -> Result<Self, DecodeError> {
        Vec::<T>::decode(input, version).map(Cow::Owned)
    }

    fn encoded_size(&self, version: u16) -> Result<usize, EncodeError> {
        encoded_slice_size(self, version)
    }

    fn describe(version: u16, out: &mut String) {
        Vec::<T>::describe(version, out);
    }
}

impl<T: Proto> Proto for Box<T> {
    const OLDEST: u16 = T::OLDEST;
    const NEWEST: u16 = T::NEWEST;

    fn encode(&self, version: u16, out: &mut BytesMut) -> Result<(), EncodeError> {
        (**self).encode(version, out)
    }

    fn decode(input: &mut MessageInput, version: u16) -> Result<Self, DecodeError> {
        T::decode(input, version).map(Box::new)
    }

    fn encoded_size(&self, version: u16) -> Result<usize, EncodeError> {
        (**self).encoded_size(version)
    }

    fn describe(version: u16, out: &mut String) {
        T::describe(version, out);
    }
}

impl<A: Proto, B: Proto> Proto for (A, B) {
    const OLDEST: u16 = max(A::OLDEST, B::OLDEST);
    const NEWEST: u16 = max(A::NEWEST, B::NEWEST);

    fn encode(&self, version: u16, out: &mut BytesMut) -> Result<(), EncodeError> {
        self.0.encode(version, out)?;
        self.1.encode(version, out)
    }

    fn decode(input: &mut MessageInput, version: u16) -> Result<Self, DecodeError> {
        Ok((A::decode(input, version)?, B::decode(input, version)?))
    }

    fn describe(version: u16, out: &mut String) {
        out.push('(');
        A::describe(version, out);
        out.push(',');
        B::describe(version, out);
        out.push(')');
    }
}

impl<K: Proto + Ord, V: Proto> Proto for BTreeMap<K, V> {
    const OLDEST: u16 = max(K::OLDEST, V::OLDEST);
    const NEWEST: u16 = max(K::NEWEST, V::NEWEST);

    fn encode(&self, version: u16, out: &mut BytesMut) -> Result<(), EncodeError> {
        put_varint(out, self.len() as u64);
        self.iter().try_for_each(|(key, value)| {
            key.encode(version, out)?;
            value.encode(version, out)
        })
    }

    fn decode(input: &mut MessageInput, version: u16) -> Result<Self, DecodeError> {
        Vec::<(K, V)>::decode(input, version).map(BTreeMap::from_iter)
    }

    fn describe(version: u16, out: &mut String) {
        Vec::<(K, V)>::describe(version, out);
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use crate::codec::{DecodeError, MAX_DECODED_LIST_BYTES, from_bytes, to_bytes};

    #[test]
    fn a_decoded_byte_field_points_into_the_frame() {
        let frame = to_bytes(&Bytes::from(vec![7u8; 64]), 27).expect("encodes");
        let start = frame.as_ptr() as usize;
        let decoded: Bytes = from_bytes(frame.clone(), 27).expect("decodes");
        assert!((start..start + frame.len()).contains(&(decoded.as_ptr() as usize)));
    }

    #[test]
    fn a_large_byte_vector_is_its_length_then_its_bytes_and_round_trips() {
        let value: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let mut expected = bytes::BytesMut::new();
        crate::codec::put_varint(&mut expected, value.len() as u64);
        expected.extend_from_slice(&value);

        let frame = to_bytes(&value, 27).expect("encodes");

        assert_eq!(frame, expected.freeze());
        assert_eq!(from_bytes::<Vec<u8>>(frame.clone(), 27), Ok(value));
        assert_eq!(
            from_bytes::<Vec<u8>>(frame.slice(..frame.len() - 1), 27),
            Err(DecodeError::Truncated)
        );
    }

    #[test]
    fn lists_that_need_too_much_memory_together_are_refused() {
        let largest_count = MAX_DECODED_LIST_BYTES / size_of::<String>();
        let largest = vec![String::new(); largest_count];
        let frame = to_bytes(&largest, 27).expect("encodes");
        assert_eq!(from_bytes::<Vec<String>>(frame, 27), Ok(largest));

        let above = vec![String::new(); largest_count + 1];
        let frame = to_bytes(&above, 27).expect("encodes");
        assert_eq!(
            from_bytes::<Vec<String>>(frame, 27),
            Err(DecodeError::TooLarge)
        );

        let nested = vec![vec![String::new(); largest_count / 4]; 4];
        let frame = to_bytes(&nested, 27).expect("encodes");
        assert_eq!(
            from_bytes::<Vec<Vec<String>>>(frame, 27),
            Err(DecodeError::TooLarge)
        );
    }

    #[test]
    fn decoding_rejects_malformed_frames() {
        assert_eq!(
            from_bytes::<bool>(Bytes::from_static(&[1, 0]), 27),
            Err(DecodeError::TrailingBytes(1))
        );
        assert_eq!(
            from_bytes::<bool>(Bytes::from_static(&[2]), 27),
            Err(DecodeError::InvalidBool(2))
        );

        let mut frame = bytes::BytesMut::new();
        crate::codec::put_varint(&mut frame, u64::from(u32::MAX));
        assert_eq!(
            from_bytes::<Vec<u64>>(frame.freeze(), 27),
            Err(DecodeError::Truncated)
        );

        let frame = to_bytes(&70_000u32, 27).expect("encodes");
        assert_eq!(
            from_bytes::<u16>(frame, 27),
            Err(DecodeError::OutOfRange("u16"))
        );

        assert_eq!(
            from_bytes::<String>(Bytes::from_static(&[1, 0xff]), 27),
            Err(DecodeError::InvalidUtf8)
        );
    }
}
