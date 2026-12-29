// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

pub use crate::bindings::golem::secrets::verify_mac::MacAlgorithm;
pub use crate::schema::schema_value::SecretVariantValue;
pub use crate::schema::wit::GuestSecretHandle;

use crate::bindings::golem::secrets::types::SecretError;
use crate::bindings::golem::secrets::verify_mac::{self as host, SignatureEncoding};

/// A signature as the sender encoded it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MacSignature<'a> {
    /// Hexadecimal text, in upper or lower case.
    Hex(&'a str),
    /// Standard base64 text with padding.
    Base64(&'a str),
    /// The raw MAC bytes.
    Raw(&'a [u8]),
}

impl MacSignature<'_> {
    fn to_host(self) -> (Vec<u8>, Option<SignatureEncoding>) {
        match self {
            Self::Hex(text) => (text.as_bytes().to_vec(), Some(SignatureEncoding::Hex)),
            Self::Base64(text) => (text.as_bytes().to_vec(), Some(SignatureEncoding::Base64)),
            Self::Raw(bytes) => (bytes.to_vec(), None),
        }
    }
}

/// Checks the signature of `message` with the current value of a received secret, without
/// exposing the key to the agent.
///
/// Returns `false` for a signature that does not match, does not decode, or has another length.
/// The agent needs `hold` on the secret, and does not need `reveal`.
///
/// # Panics
///
/// Panics when the handle was already transferred.
pub async fn verify_mac(
    key: &GuestSecretHandle,
    algorithm: MacAlgorithm,
    message: impl Into<Vec<u8>>,
    signature: MacSignature<'_>,
) -> Result<bool, SecretError> {
    let key = key
        .borrow_handle()
        .expect("secret handle has already been transferred");
    let (signature, encoding) = signature.to_host();
    host::verify_mac(&key, algorithm, message.into(), signature, encoding).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_r::test;

    #[test]
    fn each_signature_form_names_its_encoding() {
        for (signature, expected) in [
            (
                MacSignature::Hex("0aFF"),
                (b"0aFF".to_vec(), Some(SignatureEncoding::Hex)),
            ),
            (
                MacSignature::Base64("Cv8="),
                (b"Cv8=".to_vec(), Some(SignatureEncoding::Base64)),
            ),
            (MacSignature::Raw(&[10, 255]), (vec![10, 255], None)),
        ] {
            assert_eq!(signature.to_host(), expected);
        }
    }
}
