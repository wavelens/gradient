/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::ops::Range;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use super::settings_checks::SbomCheckError;

const MAX_KEY_BYTES: usize = 64 * 1024;
const BEGIN: &str = "-----BEGIN PGP PUBLIC KEY BLOCK-----\n";
const END: &str = "\n-----END PGP PUBLIC KEY BLOCK-----";
const PRIVATE_KEY_BLOCK: &str = "PRIVATE KEY BLOCK";
const SIGNATURE_PACKET: u8 = 2;
const PRIVATE_KEY_PACKET: u8 = 5;
const PUBLIC_KEY_PACKET: u8 = 6;
const PRIVATE_SUBKEY_PACKET: u8 = 7;
const MARKER_PACKET: u8 = 10;
const TRUST_PACKET: u8 = 12;
const USER_ID_PACKET: u8 = 13;
const PUBLIC_SUBKEY_PACKET: u8 = 14;
const USER_ATTRIBUTE_PACKET: u8 = 17;

pub fn check_public_key(text: &str) -> Result<String, SbomCheckError> {
    if text.contains(PRIVATE_KEY_BLOCK) {
        return Err(SbomCheckError::PrivateKeyInsteadOfPublicKey);
    }
    if text.len() > MAX_KEY_BYTES {
        return Err(SbomCheckError::KeyTooLarge);
    }
    let lines: Vec<&str> = text.trim().lines().map(str::trim_end).collect();
    let key = lines.join("\n");
    let packets = decode_armored_packets(&key).ok_or(SbomCheckError::NotOneValidPgpPublicKey)?;
    check_public_key_block_packets(&packets)?;
    Ok(key)
}

fn decode_armored_packets(key: &str) -> Option<Vec<u8>> {
    let block = key.strip_prefix(BEGIN)?.strip_suffix(END)?;
    let (headers, body) = match block.strip_prefix('\n') {
        Some(body) => ("", body),
        None => block.split_once("\n\n")?,
    };
    let is_header = |line: &str| {
        let parts = line.split_once(':');
        parts.is_some_and(|(name, value)| {
            !name.is_empty() && (value.is_empty() || value.starts_with(' '))
        }) && !line.contains(char::is_control)
    };
    if !headers.lines().all(is_header) {
        return None;
    }
    let body = body.trim_end();
    let (base64, checksum) = match body.rsplit_once("\n=") {
        Some((base64, checksum)) => (base64, Some(checksum)),
        None => (body, None),
    };
    let packets = STANDARD.decode(base64.replace('\n', "")).ok()?;
    if let Some(checksum) = checksum
        && STANDARD.decode(checksum).ok()? != crc24_checksum(&packets).to_be_bytes()[1..]
    {
        return None;
    }
    Some(packets)
}

fn crc24_checksum(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0xb7_04ce, |checksum, byte| {
        (0..8).fold(checksum ^ (u32::from(*byte) << 16), |checksum, _| {
            let shifted = checksum << 1;
            match shifted & 0x100_0000 {
                0 => shifted,
                _ => shifted ^ 0x186_4cfb,
            }
        })
    })
}

fn check_public_key_block_packets(packets: &[u8]) -> Result<(), SbomCheckError> {
    let mut rest = packets;
    loop {
        let kind = rest.first().and_then(|header| packet_type(*header));
        if let Some(PRIVATE_KEY_PACKET | PRIVATE_SUBKEY_PACKET) = kind {
            return Err(SbomCheckError::PrivateKeyInsteadOfPublicKey);
        }
        let (body, after) =
            split_first_packet(rest).ok_or(SbomCheckError::NotOneValidPgpPublicKey)?;
        let is_first = rest.len() == packets.len();
        let is_allowed = match kind {
            Some(PUBLIC_KEY_PACKET) => has_known_version_and_lengths_fit(body),
            Some(PUBLIC_SUBKEY_PACKET) => !is_first && has_known_version_and_lengths_fit(body),
            Some(MARKER_PACKET) => !is_first && body == b"PGP",
            Some(SIGNATURE_PACKET | TRUST_PACKET | USER_ID_PACKET | USER_ATTRIBUTE_PACKET) => {
                !is_first
            }
            _ => false,
        };
        if !is_allowed {
            return Err(SbomCheckError::NotOneValidPgpPublicKey);
        }
        if after.is_empty() {
            return Ok(());
        }
        rest = after;
    }
}

fn packet_type(header: u8) -> Option<u8> {
    match header >> 6 {
        0b11 => Some(header & 0b0011_1111),
        0b10 => Some((header & 0b0011_1100) >> 2),
        _ => None,
    }
}

fn split_first_packet(packets: &[u8]) -> Option<(&[u8], &[u8])> {
    let (header, rest) = packets.split_first()?;
    let number = |range: Range<usize>| {
        let bytes = rest.get(range)?.iter();
        Some(bytes.fold(0, |number, byte| (number << 8) | usize::from(*byte)))
    };
    let is_new_format = header & 0b0100_0000 != 0;
    let (length_bytes, length) = match (is_new_format, header & 0b11, *rest.first()?) {
        (true, _, length @ ..192) => (1, usize::from(length)),
        (true, _, 192..224) => (2, number(0..2)? - (192 << 8) + 192),
        (true, _, 255) => (5, number(1..5)?),
        (false, 0, length) => (1, usize::from(length)),
        (false, 1, _) => (2, number(0..2)?),
        (false, 2, _) => (4, number(0..4)?),
        _ => return None,
    };
    rest.get(length_bytes..)?.split_at_checked(length)
}

fn has_known_version_and_lengths_fit(key: &[u8]) -> bool {
    match key {
        [3, _, _, _, _, _, _, _, values @ ..] | [4, _, _, _, _, _, values @ ..] => {
            !values.is_empty()
        }
        [5 | 6, _, _, _, _, _, a, b, c, d, values @ ..] => {
            usize::try_from(u32::from_be_bytes([*a, *b, *c, *d])) == Ok(values.len())
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use gradient_fixtures::TEST_PGP_PUBLIC_KEY;

    use super::*;

    const V3_KEY: &[u8] = &[3, 0, 0, 0, 1, 0, 0, 1, 0, 1, 1];
    const V4_KEY: &[u8] = &[4, 0, 0, 0, 1, 1, 0, 1, 1];
    const V6_KEY: &[u8] = &[6, 0, 0, 0, 1, 27, 0, 0, 0, 2, 7, 7];

    fn armored(packets: &[u8]) -> String {
        format!("{BEGIN}\n{}{END}", STANDARD.encode(packets))
    }

    fn packet(kind: u8, body: &[u8]) -> Vec<u8> {
        [&[0xc0 | kind, u8::try_from(body.len()).unwrap()], body].concat()
    }

    fn test_key_packets() -> Vec<u8> {
        decode_armored_packets(TEST_PGP_PUBLIC_KEY).unwrap()
    }

    fn after_test_key(packets: &[u8]) -> String {
        armored(&[&test_key_packets(), packets].concat())
    }

    #[test]
    fn one_public_key_is_kept_without_the_text_edges_of_a_paste() {
        let pasted = format!("\n  {}\r\n", TEST_PGP_PUBLIC_KEY.replace('\n', " \r\n"));
        assert_eq!(check_public_key(&pasted).unwrap(), TEST_PGP_PUBLIC_KEY);
        for headers in ["Comment: Acme GmbH", "Comment: ", "Version: 1\nComment:"] {
            let headers = format!("\n{headers}\n\n");
            let with_headers = TEST_PGP_PUBLIC_KEY.replacen("\n\n", &headers, 1);
            check_public_key(&with_headers).unwrap();
        }
        for valid in [
            TEST_PGP_PUBLIC_KEY.replace("\n=bIRd", ""),
            TEST_PGP_PUBLIC_KEY.replace("\n=bIRd", "\n"),
            TEST_PGP_PUBLIC_KEY.replace("=bIRd", "=bIRd\n"),
        ] {
            assert_eq!(check_public_key(&valid).unwrap(), valid);
        }
    }

    #[test]
    fn every_packet_of_a_public_key_block_and_every_length_format_is_accepted() {
        let key = test_key_packets();
        for packets in [
            [&key[..], &key].concat(),
            [&key[..], &packet(2, &[4, 0x20])].concat(),
            [&key[..], &packet(17, &[0; 191])].concat(),
            [&key[..], &[0xb0, 2, 6, 0], &packet(10, b"PGP")].concat(),
            [&key[..], &[0xcd, 192, 8], &[b'a'; 200]].concat(),
            [&key[..], &[0xcd, 255, 0, 0, 1, 0], &[b'a'; 256]].concat(),
            [&[0x98, 9], V4_KEY].concat(),
            [&[0x99, 0, 9], V4_KEY].concat(),
            [&[0x9a, 0, 0, 0, 9], V4_KEY].concat(),
            [packet(6, V3_KEY), packet(13, b"")].concat(),
            [packet(6, V6_KEY), packet(14, V6_KEY)].concat(),
        ] {
            check_public_key(&armored(&packets)).unwrap();
        }
    }

    #[test]
    fn a_private_key_is_refused_wherever_it_is_in_the_block() {
        let labelled = TEST_PGP_PUBLIC_KEY.replace("PUBLIC", "PRIVATE");
        let headers_of_secret_packets: [&[u8]; 10] = [
            &[0x94, 9],
            &[0x95, 0, 9],
            &[0x96, 0, 0, 0, 9],
            &[0x97],
            &[0x9c, 9],
            &[0x9d, 0, 9],
            &[0xc5, 9],
            &[0xc5, 0xe3],
            &[0xc7, 9],
            &[0xc7, 255, 0, 0, 0, 9],
        ];
        let after_public_key =
            headers_of_secret_packets.map(|header| after_test_key(&[header, V4_KEY].concat()));
        let others = [
            format!("{TEST_PGP_PUBLIC_KEY}\n{labelled}"),
            format!("{labelled}{}", "x".repeat(MAX_KEY_BYTES)),
            labelled,
            armored(&[0x95, 1]),
            armored(&[0xc5]),
        ];
        for private in after_public_key.into_iter().chain(others) {
            let error = check_public_key(&private).unwrap_err();
            assert!(
                matches!(error, SbomCheckError::PrivateKeyInsteadOfPublicKey),
                "{error}: {private}"
            );
        }
    }

    #[test]
    fn anything_else_than_one_complete_public_key_is_refused() {
        let key = test_key_packets();
        let second_line = TEST_PGP_PUBLIC_KEY.lines().nth(3).unwrap();
        for wrong in [
            String::new(),
            "ssh-ed25519 AAAA".to_owned(),
            format!("{TEST_PGP_PUBLIC_KEY}\n{TEST_PGP_PUBLIC_KEY}"),
            format!("Our key:\n{TEST_PGP_PUBLIC_KEY}"),
            TEST_PGP_PUBLIC_KEY.replace(END, ""),
            TEST_PGP_PUBLIC_KEY.replacen("\n\n", "\n", 1),
            TEST_PGP_PUBLIC_KEY.replacen("\n\n", "\n: no name\n\n", 1),
            TEST_PGP_PUBLIC_KEY.replacen("\n\n", "\nhttps://acme.example\n\n", 1),
            TEST_PGP_PUBLIC_KEY.replace("mDME", "m\0ME"),
            TEST_PGP_PUBLIC_KEY.replace("mDME", "m!ME"),
            TEST_PGP_PUBLIC_KEY.replace("mDMEazRs", "mDMEazRt"),
            TEST_PGP_PUBLIC_KEY.replace("=bIRd", "=bIRe"),
            TEST_PGP_PUBLIC_KEY.replace("=bIRd", "=bIR"),
            TEST_PGP_PUBLIC_KEY.replace(second_line, ""),
            armored(&[]),
            armored(b"garbage"),
            armored(&[0x99, 1, 4]),
            armored(&[0xc6, 1, 4]),
            armored(&key[..key.len() - 1]),
            armored(&[&key[..], &[0]].concat()),
        ] {
            let error = check_public_key(&wrong).unwrap_err();
            assert!(
                matches!(error, SbomCheckError::NotOneValidPgpPublicKey),
                "{wrong}: {error}"
            );
        }
        let large = "x".repeat(MAX_KEY_BYTES + 1);
        let error = check_public_key(&large).unwrap_err();
        assert!(matches!(error, SbomCheckError::KeyTooLarge), "{error}");
    }

    #[test]
    fn packets_with_open_lengths_or_of_other_types_are_refused() {
        let subkey_with_wrong_size = [6, 0, 0, 0, 1, 27, 0, 0, 0, 1, 7, 7];
        let of_other_types =
            [1, 3, 8, 11, 18, 21, 40, 63].map(|kind| after_test_key(&packet(kind, V4_KEY)));
        let others = [
            after_test_key(&[&[0x9b], V4_KEY].concat()),
            after_test_key(&[&[0xce, 0xe3], V4_KEY].concat()),
            after_test_key(&[&[0xce, 10], V4_KEY].concat()),
            after_test_key(&[0xce, 192]),
            after_test_key(&[0xce, 255, 0, 0]),
            after_test_key(&packet(14, &subkey_with_wrong_size)),
            after_test_key(&packet(14, &[9; 9])),
            armored(&packet(14, V4_KEY)),
            armored(&[packet(13, b"Acme"), test_key_packets()].concat()),
        ];
        for wrong in of_other_types.into_iter().chain(others) {
            let error = check_public_key(&wrong).unwrap_err();
            assert!(
                matches!(error, SbomCheckError::NotOneValidPgpPublicKey),
                "{wrong}: {error}"
            );
        }
    }
}
