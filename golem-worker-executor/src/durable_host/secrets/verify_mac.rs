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

use super::resolver::{
    SecretEgressOperation, SecretEgressResolution, SecretEgressSource, SecretMaterial,
    resolve_secret,
};
use super::secret_entry;
use crate::durable_host::DurableWorkerCtx;
use crate::durable_host::concurrent::{Cancellable, DurableCallSession};
use crate::preview2::golem::secrets::types::SecretError;
use crate::preview2::golem::secrets::verify_mac::{
    Host, HostWithStore, MacAlgorithm, SignatureEncoding,
};
use crate::workerctx::WorkerCtx;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use golem_common::base_model::oplog::secret::SecretStandInIdentity;
use golem_common::model::oplog::DurableFunctionType;
use golem_common::model::oplog::host_functions::GolemSecretsVerifyMac;
use golem_common::model::oplog::payload::types::{
    SecretMacAlgorithm, SecretMacVerdict, SecretSignatureEncoding, SecretVerifyMacError,
};
use golem_common::model::oplog::payload::{
    HostRequestSecretVerifyMac, HostResponseSecretMacVerified,
};
use golem_common::schema::schema_value::SchemaValue;
use golem_schema::schema::wit::SecretHandleRep;
use hmac::digest::KeyInit;
use hmac::{Hmac, Mac};
use sha1::Sha1;
use sha2::Sha256;
use std::borrow::Cow;
use wasmtime::component::{Accessor, HasSelf, Resource};

impl<Ctx: WorkerCtx> Host for DurableWorkerCtx<Ctx> {}

impl<U: Send + 'static, Ctx: WorkerCtx> HostWithStore<U> for HasSelf<DurableWorkerCtx<Ctx>> {
    async fn verify_mac(
        accessor: &Accessor<U, Self>,
        key: Resource<SecretHandleRep>,
        algorithm: MacAlgorithm,
        message: Vec<u8>,
        signature: Vec<u8>,
        encoding: Option<SignatureEncoding>,
    ) -> anyhow::Result<Result<bool, SecretError>> {
        let snapshot = accessor.with(|mut access| {
            Ok::<_, anyhow::Error>(secret_entry(access.get(), &key)?.to_snapshot())
        })?;
        let algorithm = SecretMacAlgorithm::from(algorithm);
        let encoding = encoding.map(SecretSignatureEncoding::from);
        let response = DurableCallSession::<GolemSecretsVerifyMac, Cancellable>::invoke_access(
            accessor,
            accessor.getter(),
            HostRequestSecretVerifyMac {
                identity: SecretStandInIdentity {
                    environment_id: snapshot.environment_id.uuid.into(),
                    owner: snapshot.owner.clone(),
                    secret_id: snapshot.secret_id,
                },
                config_key: snapshot.config_key.clone(),
                algorithm,
                encoding,
            },
            DurableFunctionType::ReadRemote,
            async || {
                let result = match resolve_secret(
                    accessor,
                    SecretEgressSource::Handle(&snapshot),
                    SecretEgressOperation::<()>::MacKey,
                )
                .await?
                {
                    Err(error) => Err(SecretVerifyMacError::Refused(error)),
                    Ok(SecretEgressResolution::MacKey { revision, material }) => {
                        verify(&material, algorithm, &message, &signature, encoding).map(|valid| {
                            SecretMacVerdict {
                                path: snapshot
                                    .config_key
                                    .clone()
                                    .expect("authorized canonical secret path"),
                                revision,
                                valid,
                            }
                        })
                    }
                    Ok(_) => unreachable!("a MAC key resolution"),
                };
                Ok::<_, anyhow::Error>(HostResponseSecretMacVerified { result })
            },
        )
        .await?;
        Ok(response
            .result
            .map(|verdict| verdict.valid)
            .map_err(SecretError::from))
    }
}

impl From<MacAlgorithm> for SecretMacAlgorithm {
    fn from(algorithm: MacAlgorithm) -> Self {
        match algorithm {
            MacAlgorithm::HmacSha1 => Self::HmacSha1,
            MacAlgorithm::HmacSha256 => Self::HmacSha256,
        }
    }
}

impl From<SignatureEncoding> for SecretSignatureEncoding {
    fn from(encoding: SignatureEncoding) -> Self {
        match encoding {
            SignatureEncoding::Hex => Self::Hex,
            SignatureEncoding::Base64 => Self::Base64,
        }
    }
}

impl From<SecretVerifyMacError> for SecretError {
    fn from(error: SecretVerifyMacError) -> Self {
        match error {
            SecretVerifyMacError::Refused(error) => Self::EgressAuth(error.into()),
            SecretVerifyMacError::UnsupportedKey => Self::Unavailable(error.to_string()),
        }
    }
}

/// Compares `signature` with the MAC of `message` in constant time. A signature that does not
/// decode, or that is not exactly as long as the MAC, is invalid. Without an encoding the
/// signature is the raw MAC bytes.
fn verify(
    key: &SecretMaterial,
    algorithm: SecretMacAlgorithm,
    message: &[u8],
    signature: &[u8],
    encoding: Option<SecretSignatureEncoding>,
) -> Result<bool, SecretVerifyMacError> {
    let key = key_bytes(&key.0)?;
    let signature = match encoding {
        None => Cow::Borrowed(signature),
        Some(encoding) => {
            let decoded = match encoding {
                SecretSignatureEncoding::Hex => hex::decode(signature).ok(),
                SecretSignatureEncoding::Base64 => BASE64_STANDARD.decode(signature).ok(),
            };
            match decoded {
                Some(decoded) => Cow::Owned(decoded),
                None => return Ok(false),
            }
        }
    };
    Ok(match algorithm {
        SecretMacAlgorithm::HmacSha1 => matches::<Hmac<Sha1>>(&key, message, &signature),
        SecretMacAlgorithm::HmacSha256 => matches::<Hmac<Sha256>>(&key, message, &signature),
    })
}

fn matches<M: Mac + KeyInit>(key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    <M as Mac>::new_from_slice(key)
        .expect("HMAC accepts a key of any length")
        .chain_update(message)
        .verify_slice(signature)
        .is_ok()
}

/// An empty key is refused, because anyone can compute a MAC with it.
fn key_bytes(value: &SchemaValue) -> Result<Cow<'_, [u8]>, SecretVerifyMacError> {
    let bytes = match value {
        SchemaValue::String(text) => Cow::Borrowed(text.as_bytes()),
        SchemaValue::Binary(binary) => Cow::Borrowed(binary.bytes.as_slice()),
        SchemaValue::List { elements } => elements
            .iter()
            .map(|element| match element {
                SchemaValue::U8(byte) => Ok(*byte),
                _ => Err(SecretVerifyMacError::UnsupportedKey),
            })
            .collect::<Result<Vec<_>, _>>()?
            .into(),
        _ => return Err(SecretVerifyMacError::UnsupportedKey),
    };
    if bytes.is_empty() {
        return Err(SecretVerifyMacError::UnsupportedKey);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::SecretMacAlgorithm::{HmacSha1, HmacSha256};
    use super::SecretSignatureEncoding::{Base64, Hex};
    use super::*;
    use golem_common::schema::schema_value::BinaryValuePayload;
    use test_r::test;

    struct Vector {
        provider: &'static str,
        key: &'static str,
        algorithm: SecretMacAlgorithm,
        message: &'static str,
        signature: &'static str,
        encoding: SecretSignatureEncoding,
    }

    impl Vector {
        fn verify(&self, message: &[u8], signature: &[u8]) -> bool {
            verify(
                &string_key(self.key),
                self.algorithm,
                message,
                signature,
                Some(self.encoding),
            )
            .unwrap()
        }

        fn raw_signature(&self) -> Vec<u8> {
            match self.encoding {
                Hex => hex::decode(self.signature).unwrap(),
                Base64 => BASE64_STANDARD.decode(self.signature).unwrap(),
            }
        }

        fn encode(&self, raw: &[u8]) -> String {
            match self.encoding {
                Hex => hex::encode(raw),
                Base64 => BASE64_STANDARD.encode(raw),
            }
        }
    }

    /// GitHub, Slack and Twilio publish their vectors. The Stripe signature was computed with
    /// Python's `hmac` over the message layout that Stripe documents.
    const VECTORS: [Vector; 4] = [
        Vector {
            provider: "Stripe",
            key: "whsec_test_secret",
            algorithm: HmacSha256,
            message: r#"1614556800.{"id":"evt_1","object":"event"}"#,
            signature: "7a0685c65fcda9f1dd585b6eaa74ead6d954e5895ecc08263afbd424c5661b46",
            encoding: Hex,
        },
        Vector {
            provider: "GitHub",
            key: "It's a Secret to Everybody",
            algorithm: HmacSha256,
            message: "Hello, World!",
            signature: "757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17",
            encoding: Hex,
        },
        Vector {
            provider: "Slack",
            key: "8f742231b10e8888abcd99yyyzzz85a5",
            algorithm: HmacSha256,
            message: "v0:1531420618:token=xyzz0WbapA4vBCDEFasx0q6G&team_id=T1DC2JH3J&team_domain=testteamnow&channel_id=G8PSS9T3V&channel_name=foobar&user_id=U2CERLKJA&user_name=roadrunner&command=%2Fwebhook-collect&text=&response_url=https%3A%2F%2Fhooks.slack.com%2Fcommands%2FT1DC2JH3J%2F397700885554%2F96rGlfmibIGlgcZRskXaIFfN&trigger_id=398738663015.47445629121.803a0bc887a14d10d2c447fce8b6703c",
            signature: "a2114d57b48eac39b9ad189dd8316235a7b4a8d21a10bd27519666489c69b503",
            encoding: Hex,
        },
        Vector {
            provider: "Twilio",
            key: "12345",
            algorithm: HmacSha1,
            message: "https://mycompany.com/myapp.php?foo=1&bar=2CallSidCA1234567890ABCDECaller+14158675309Digits1234From+14158675309To+18005551212",
            signature: "RSOYDt4T1cUTdK1PDd93/VVr8B8=",
            encoding: Base64,
        },
    ];

    fn string_key(key: &str) -> SecretMaterial {
        material(SchemaValue::String(key.to_string()))
    }

    fn material(value: SchemaValue) -> SecretMaterial {
        SecretMaterial(Box::new(value))
    }

    #[test]
    fn provider_signatures_are_valid() {
        for vector in &VECTORS {
            assert!(
                vector.verify(vector.message.as_bytes(), vector.signature.as_bytes()),
                "{}",
                vector.provider
            );
        }
    }

    #[test]
    fn a_changed_message_or_signature_byte_is_invalid() {
        for vector in &VECTORS {
            let mut message = vector.message.as_bytes().to_vec();
            *message.last_mut().unwrap() ^= 1;
            assert!(
                !vector.verify(&message, vector.signature.as_bytes()),
                "{} message",
                vector.provider
            );

            let valid = vector.raw_signature();
            for index in [0, valid.len() - 1] {
                let mut signature = valid.clone();
                signature[index] ^= 1;
                assert!(
                    !vector.verify(
                        vector.message.as_bytes(),
                        vector.encode(&signature).as_bytes()
                    ),
                    "{} signature byte {index}",
                    vector.provider
                );
            }
        }
    }

    #[test]
    fn a_signature_of_another_length_is_invalid() {
        for vector in &VECTORS {
            let full = vector.raw_signature();
            let truncated = full[..full.len() / 2].to_vec();
            let over_long = [full.as_slice(), &[0]].concat();
            for signature in [Vec::new(), truncated, over_long] {
                assert!(
                    !vector.verify(
                        vector.message.as_bytes(),
                        vector.encode(&signature).as_bytes()
                    ),
                    "{} with {} bytes",
                    vector.provider,
                    signature.len()
                );
            }
        }
    }

    #[test]
    fn signature_decoding_is_strict() {
        let key = string_key("whsec_test_secret");
        let check = |message: &[u8], signature: &[u8], encoding| {
            verify(&key, HmacSha256, message, signature, encoding).unwrap()
        };

        let message = VECTORS[0].message.as_bytes();
        let hex = VECTORS[0].signature;
        assert!(check(message, hex.to_uppercase().as_bytes(), Some(Hex)));
        assert!(check(message, &hex::decode(hex).unwrap(), None));
        assert!(!check(message, hex.as_bytes(), None));
        for malformed in [
            hex[..63].to_string(),
            format!("{hex}\n"),
            format!(" {hex}"),
            format!("sha256={hex}"),
        ] {
            assert!(
                !check(message, malformed.as_bytes(), Some(Hex)),
                "{malformed:?}"
            );
        }

        let message = b"message-0";
        let base64 = "aXrnHtrabcZHaMrIIPzR2h+BB87OUXkR+iTxS/qBBY0=";
        let base64url = base64.replace('+', "-").replace('/', "_");
        assert!(check(message, base64.as_bytes(), Some(Base64)));
        for malformed in [
            base64.replace('+', "-"),
            base64.replace('/', "_"),
            base64url.clone(),
            base64url.trim_end_matches('=').to_string(),
            base64.trim_end_matches('=').to_string(),
            format!("{base64}\n"),
            format!(" {base64}"),
        ] {
            assert!(
                !check(message, malformed.as_bytes(), Some(Base64)),
                "{malformed:?}"
            );
        }
    }

    #[test]
    fn the_message_is_verified_as_bytes() {
        let key = string_key("whsec_test_secret");
        for (message, signature) in [
            (
                "{\"name\":\"Zoë 🚀\"}".as_bytes(),
                "dfd69e0b1db38b2e76196f861092f2712e0aee7b066d24c0ea6292d2b0a7f8fa",
            ),
            (
                b"\xff\x00\xfe\x80body",
                "c5ebd3ee34c94696ea9e24b91d1cd3f36f68a99ca518ade0b05408f98d154e32",
            ),
        ] {
            assert_eq!(
                verify(&key, HmacSha256, message, signature.as_bytes(), Some(Hex)),
                Ok(true)
            );
        }
    }

    #[test]
    fn binary_and_byte_list_keys_are_raw_bytes() {
        let key = [0, 0xff, 0x80, 0x0a, 0xc3, 0x28];
        let signature = b"4dc3b18288c80bfce8857488e6b4cd9d634795c5ce208edd3a3893b93df8ccaa";
        for value in [
            SchemaValue::Binary(BinaryValuePayload {
                bytes: key.to_vec(),
                mime_type: None,
            }),
            SchemaValue::List {
                elements: key.map(SchemaValue::U8).to_vec(),
            },
        ] {
            assert_eq!(
                verify(
                    &material(value),
                    HmacSha256,
                    b"payload",
                    signature,
                    Some(Hex)
                ),
                Ok(true)
            );
        }
    }

    #[test]
    fn an_unsupported_key_reaches_the_guest_as_fixed_text() {
        let SecretError::Unavailable(message) = SecretVerifyMacError::UnsupportedKey.into() else {
            panic!("expected an unavailable error");
        };
        assert_eq!(
            message,
            "the MAC key is empty, or is not a string, binary or list<u8> secret"
        );
    }

    #[test]
    fn empty_and_other_typed_secrets_are_refused() {
        for value in [
            SchemaValue::String(String::new()),
            SchemaValue::List { elements: vec![] },
            SchemaValue::List {
                elements: vec![SchemaValue::U8(1), SchemaValue::U16(2)],
            },
            SchemaValue::U64(8675309),
            SchemaValue::Record {
                fields: vec![SchemaValue::String("private-key".to_string())],
            },
        ] {
            assert_eq!(
                verify(&material(value), HmacSha256, b"payload", b"", None),
                Err(SecretVerifyMacError::UnsupportedKey)
            );
        }
    }
}
