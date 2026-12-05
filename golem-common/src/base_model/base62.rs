// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Fixed-width base62 for byte strings of a known length.
//!
//! A byte string is a big-endian number, written with the digits `0-9A-Za-z` and padded with
//! leading `0` digits to the width of the largest number of its length. So every byte string of
//! one length has a text of one width, each byte string has exactly one text, and no text holds
//! `-`, `_` or `/`.

const ALPHABET: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// The number of digits in the text of a byte string of `byte_len` bytes.
pub fn encoded_len(byte_len: usize) -> usize {
    digits(&vec![0xFF; byte_len]).len()
}

pub fn encode(bytes: &[u8]) -> String {
    let digits = digits(bytes);
    std::iter::repeat_n(b'0', encoded_len(bytes.len()) - digits.len())
        .chain(
            digits
                .iter()
                .rev()
                .map(|digit| ALPHABET[usize::from(*digit)]),
        )
        .map(char::from)
        .collect()
}

/// The byte string of `byte_len` bytes that `text` encodes, or `None` when `text` has another
/// width, a character outside the alphabet, or a number too large for `byte_len` bytes.
pub fn decode(text: &str, byte_len: usize) -> Option<Vec<u8>> {
    if text.len() != encoded_len(byte_len) {
        return None;
    }
    let mut bytes = vec![0u8; byte_len];
    for c in text.bytes() {
        let mut carry = ALPHABET.iter().position(|digit| *digit == c)? as u32;
        for byte in bytes.iter_mut().rev() {
            let value = u32::from(*byte) * 62 + carry;
            *byte = value as u8;
            carry = value >> 8;
        }
        if carry != 0 {
            return None;
        }
    }
    Some(bytes)
}

/// The base62 digits of the big-endian number `bytes`, least significant first, with no leading
/// zero digits.
fn digits(bytes: &[u8]) -> Vec<u8> {
    let mut number = bytes.to_vec();
    let mut start = 0;
    let mut digits = Vec::new();
    loop {
        while start < number.len() && number[start] == 0 {
            start += 1;
        }
        if start == number.len() {
            return digits;
        }
        let mut remainder = 0u32;
        for byte in &mut number[start..] {
            let value = (remainder << 8) | u32::from(*byte);
            *byte = (value / 62) as u8;
            remainder = value % 62;
        }
        digits.push(remainder as u8);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn encodes_known_values() {
        for (bytes, text) in [
            (&[][..], ""),
            (&[0x00][..], "00"),
            (&[0xFF][..], "47"),
            (&[0x01, 0x00][..], "048"),
            (&[0xFF, 0xFF][..], "H31"),
            (&[0x00, 0x00, 0x01][..], "00001"),
        ] {
            assert_eq!(encode(bytes), text, "{bytes:?}");
            assert_eq!(decode(text, bytes.len()).as_deref(), Some(bytes), "{text}");
        }
    }

    #[test]
    fn refuses_texts_that_encode_no_byte_string() {
        for (text, byte_len) in [
            ("48", 1),
            ("zz", 1),
            ("047", 1),
            ("7", 1),
            ("0-", 1),
            ("0_", 1),
            ("0/", 1),
            ("0é", 1),
            ("H32", 2),
        ] {
            assert_eq!(decode(text, byte_len), None, "{text}");
        }
    }

    #[test]
    fn round_trips_byte_strings_with_leading_zeros() {
        for len in 0..48 {
            for leading_zeros in [0, 1, len / 2, len] {
                let bytes: Vec<u8> = (0..len)
                    .map(|i| {
                        if i < leading_zeros {
                            0
                        } else {
                            (i * 37 + len * 11 + 5) as u8
                        }
                    })
                    .collect();
                let text = encode(&bytes);
                assert_eq!(text.len(), encoded_len(len));
                assert!(text.bytes().all(|c| c.is_ascii_alphanumeric()), "{text}");
                assert_eq!(decode(&text, len), Some(bytes));
            }
        }
    }
}
