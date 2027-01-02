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

use super::account::AccountId;
use super::caller::Caller;
use super::environment::EnvironmentId;
use super::tool::ToolName;
use super::{AgentFingerprint, AgentId, IdempotencyKey, InvocationId};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Display, Formatter};
use std::str::FromStr;
use uuid::Uuid;

impl InvocationId {
    /// The constructor belongs to the persisted agent incarnation, not a creating request.
    pub fn constructor(fingerprint: AgentFingerprint) -> Self {
        Self(Uuid::new_v5(&fingerprint.0, b"constructor"))
    }
}

/// The caller scope of an idempotency key: who sent the keyed request. It is a namespace for
/// the caller's keys, not an authorization grant. A request has a scope only when Golem knows
/// its original caller, see [`IdempotencyScope::of`].
///
/// [`IdempotencyScope::encoded`] is the only encoding of a scope. Every derivation that depends
/// on the caller hashes it: invocation IDs, the agent IDs of creates with an idempotency key,
/// ephemeral agent IDs and external-tool-owner agent IDs. Two scopes are equal when their
/// encodings are equal, so a token set is equal to the same tokens in another order or with
/// repeats, however the value was built or decoded.
#[derive(
    Clone,
    Debug,
    serde::Serialize,
    serde::Deserialize,
    golem_schema_derive::IntoSchema,
    golem_schema_derive::FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum IdempotencyScope {
    /// The pair of the original caller.
    Pair { issuer: String, subject: String },
    /// An admin that acts as another account. The request records the other account as its
    /// original caller, so the admin's account keeps the admin's keys apart from the keys that
    /// the account sends itself.
    AdminImpersonation {
        admin: AccountId,
        issuer: String,
        subject: String,
    },
    /// An anonymous caller: the IDs of the tokens that the request presented, in ascending
    /// order, each ID one time.
    Tokens(Vec<Uuid>),
}

impl IdempotencyScope {
    const PAIR_TAG: u8 = 1;
    const ADMIN_IMPERSONATION_TAG: u8 = 2;
    const TOKENS_TAG: u8 = 3;

    /// The scope of the keys that `caller` sends: the pair of its original principal. An
    /// anonymous caller has the set of its presented tokens as its scope, and without a token
    /// it has no scope, so its keys never deduplicate. The immediate principal, the kind of a
    /// principal and its claims are not part of the scope.
    pub fn of(caller: &Caller) -> Option<Self> {
        match caller.original.pair() {
            Some(pair) => Some(Self::Pair {
                issuer: pair.issuer,
                subject: pair.subject,
            }),
            None => Self::tokens(caller.tokens.iter().map(|token| token.id)),
        }
    }

    /// The scope of an admin with the account `admin` that acts as another account, where
    /// `caller` is the caller that the request records.
    pub fn admin_impersonation(admin: AccountId, caller: &Caller) -> Option<Self> {
        let pair = caller.original.pair()?;
        Some(Self::AdminImpersonation {
            admin,
            issuer: pair.issuer,
            subject: pair.subject,
        })
    }

    /// The scope of an anonymous caller that presented the tokens `ids`, or none when it
    /// presented no token.
    pub fn tokens(ids: impl IntoIterator<Item = Uuid>) -> Option<Self> {
        let ids: BTreeSet<Uuid> = ids.into_iter().collect();
        (!ids.is_empty()).then(|| Self::Tokens(ids.into_iter().collect()))
    }

    /// The bytes that stand for this scope in every derivation: a tag byte, then the fields.
    /// A string has a u64 big-endian byte length before its UTF-8 bytes, and an ID is its 16
    /// bytes. A token set has a u64 big-endian count before its IDs, which are in ascending
    /// order, each one time.
    ///
    /// The other request kinds have a text tag in the place of a scope (`internal`, `route:`
    /// and `unkeyed`). A scope starts with a control byte, so it is never equal to one of them.
    pub fn encoded(&self) -> Vec<u8> {
        fn string(bytes: &mut Vec<u8>, value: &str) {
            bytes.extend_from_slice(&(value.len() as u64).to_be_bytes());
            bytes.extend_from_slice(value.as_bytes());
        }

        let mut bytes = Vec::new();
        match self {
            Self::Pair { issuer, subject } => {
                bytes.push(Self::PAIR_TAG);
                string(&mut bytes, issuer);
                string(&mut bytes, subject);
            }
            Self::AdminImpersonation {
                admin,
                issuer,
                subject,
            } => {
                bytes.push(Self::ADMIN_IMPERSONATION_TAG);
                bytes.extend_from_slice(admin.0.as_bytes());
                string(&mut bytes, issuer);
                string(&mut bytes, subject);
            }
            Self::Tokens(ids) => {
                let ids: BTreeSet<&Uuid> = ids.iter().collect();
                bytes.push(Self::TOKENS_TAG);
                bytes.extend_from_slice(&(ids.len() as u64).to_be_bytes());
                for id in ids {
                    bytes.extend_from_slice(id.as_bytes());
                }
            }
        }
        bytes
    }
}

impl PartialEq for IdempotencyScope {
    fn eq(&self, other: &Self) -> bool {
        self.encoded() == other.encoded()
    }
}

impl Eq for IdempotencyScope {}

impl std::hash::Hash for IdempotencyScope {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.encoded().hash(state);
    }
}

/// A logical request's key provenance, prepared before its actual owner and
/// fingerprint are known. Clone or transport this value to retain retry identity.
#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    Hash,
    serde::Serialize,
    serde::Deserialize,
    golem_schema_derive::IntoSchema,
    golem_schema_derive::FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum InvocationRequestKey {
    External {
        scope: IdempotencyScope,
        key: IdempotencyKey,
    },
    Internal(IdempotencyKey),
    RouteSession {
        scope: String,
        key: IdempotencyKey,
    },
    Unkeyed(Uuid),
}

impl InvocationRequestKey {
    /// Ignore external keys without an authenticated scope. Allocate an unkeyed
    /// request's UUID exactly once, even when the caller supplies key text.
    pub fn external(scope: Option<IdempotencyScope>, key: Option<&IdempotencyKey>) -> Self {
        match (scope, key) {
            (Some(scope), Some(key)) => Self::External {
                scope,
                key: key.clone(),
            },
            _ => Self::Unkeyed(Uuid::new_v4()),
        }
    }

    pub fn finalize(
        &self,
        agent_id: AgentId,
        fingerprint: AgentFingerprint,
        operation: &str,
    ) -> OwnedInvocationId {
        match self {
            Self::External { scope, key } => OwnedInvocationId::external(
                agent_id,
                fingerprint,
                operation,
                Some(scope.clone()),
                Some(key),
            ),
            Self::Internal(key) => {
                OwnedInvocationId::internal(agent_id, fingerprint, operation, key)
            }
            Self::RouteSession { scope, key } => {
                OwnedInvocationId::route_session(agent_id, fingerprint, operation, scope, key)
            }
            Self::Unkeyed(uuid) => OwnedInvocationId::new(agent_id, InvocationId(*uuid)),
        }
    }

    /// Normalize an ephemeral or virtual owner's seed without a fingerprint.
    /// Provenance, caller scope, operation and key all participate. Unkeyed
    /// requests use their retained UUID as the seed, not a fresh random value.
    pub fn owner_key(&self, operation: &str) -> IdempotencyKey {
        let (scope, key) = match self {
            Self::External { scope, key } => (scope.encoded(), key.value.as_bytes()),
            Self::Internal(key) => (INTERNAL_SCOPE.to_vec(), key.value.as_bytes()),
            Self::RouteSession { scope, key } => {
                (route_scope(scope).into_bytes(), key.value.as_bytes())
            }
            Self::Unkeyed(uuid) => (b"unkeyed".to_vec(), uuid.as_bytes().as_slice()),
        };
        derive_key(
            "golem-invocation-owner-key",
            &[&scope, operation.as_bytes(), key],
        )
    }
}

const INTERNAL_SCOPE: &[u8] = b"internal";

fn route_scope(scope: &str) -> String {
    format!("route:{scope}")
}

// Each field has a u64 big-endian byte length followed by its bytes.
fn derive_key(domain: &str, fields: &[&[u8]]) -> IdempotencyKey {
    let mut bytes = Vec::new();
    for field in fields {
        bytes.extend_from_slice(&(field.len() as u64).to_be_bytes());
        bytes.extend_from_slice(field);
    }
    IdempotencyKey::derived_from_bytes(&IdempotencyKey::from(domain), &bytes)
}

/// The public owner of an invocation, not necessarily its executor address.
#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    Hash,
    serde::Serialize,
    serde::Deserialize,
    golem_schema_derive::IntoSchema,
    golem_schema_derive::FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum InvocationOwner {
    Agent(AgentId),
    Tool(ToolName),
}

impl From<AgentId> for InvocationOwner {
    fn from(value: AgentId) -> Self {
        Self::Agent(value)
    }
}

impl Display for InvocationOwner {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Agent(agent) => Display::fmt(agent, f),
            Self::Tool(tool) => Display::fmt(tool, f),
        }
    }
}

/// Derivation of the public unique part of a standalone tool invocation.
pub struct StandaloneToolInvocation;

impl StandaloneToolInvocation {
    /// The unique invocation seed is independent of the retained tool type ID.
    pub fn for_request(
        environment_id: EnvironmentId,
        tool_name: &ToolName,
        command_path: &[String],
        request_key: &InvocationRequestKey,
    ) -> InvocationId {
        match request_key {
            InvocationRequestKey::External { scope, key } => Self::unique_part(
                environment_id,
                tool_name,
                Some(scope.clone()),
                &command_path.join(" "),
                Some(key),
            ),
            InvocationRequestKey::Unkeyed(uuid) => InvocationId(*uuid),
            InvocationRequestKey::Internal(_) | InvocationRequestKey::RouteSession { .. } => {
                let operation = golem_schema::schema::tool::tool_operation(tool_name, command_path);
                InvocationId(Uuid::new_v5(
                    &environment_id.0,
                    request_key.owner_key(&operation).value.as_bytes(),
                ))
            }
        }
    }

    /// Keyed requests are scoped to the environment, tool, authenticated caller and
    /// command path. Without both a key and a caller scope, allocate a fresh UUID.
    /// Fields have u64 big-endian byte lengths; the environment is a raw UUID, the
    /// caller scope is [`IdempotencyScope::encoded`], and the other fields are UTF-8,
    /// in signature order.
    pub fn unique_part(
        environment_id: EnvironmentId,
        tool_name: &ToolName,
        scope: Option<IdempotencyScope>,
        command_path: &str,
        key: Option<&IdempotencyKey>,
    ) -> InvocationId {
        match (scope, key) {
            (Some(scope), Some(key)) => {
                let scope = scope.encoded();
                InvocationId(
                    derive_key(
                        "golem-standalone-tool-invocation-id",
                        &[
                            environment_id.0.as_bytes(),
                            tool_name.as_str().as_bytes(),
                            &scope,
                            command_path.as_bytes(),
                            key.value.as_bytes(),
                        ],
                    )
                    .to_uuid(),
                )
            }
            _ => InvocationId(Uuid::new_v4()),
        }
    }
}

/// An invocation, printed as `<owner>.<UUID>`.
#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    Hash,
    serde::Serialize,
    serde::Deserialize,
    golem_schema_derive::IntoSchema,
    golem_schema_derive::FromSchema,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub struct OwnedInvocationId {
    owner: InvocationOwner,
    id: InvocationId,
}

impl OwnedInvocationId {
    pub fn new(owner: impl Into<InvocationOwner>, id: InvocationId) -> Self {
        Self {
            owner: owner.into(),
            id,
        }
    }

    pub fn owner(&self) -> &InvocationOwner {
        &self.owner
    }

    pub fn agent_id(&self) -> Option<&AgentId> {
        match &self.owner {
            InvocationOwner::Agent(agent_id) => Some(agent_id),
            InvocationOwner::Tool(_) => None,
        }
    }

    pub fn id(&self) -> InvocationId {
        self.id
    }

    pub fn uuid(&self) -> Uuid {
        self.id.0
    }

    /// External keys are deterministic only with an authenticated caller scope.
    /// Key text never grants internal trust, even when it looks like a derived UUID.
    pub fn external(
        agent_id: AgentId,
        fingerprint: AgentFingerprint,
        operation: &str,
        scope: Option<IdempotencyScope>,
        key: Option<&IdempotencyKey>,
    ) -> Self {
        match (scope, key) {
            (Some(scope), Some(key)) => {
                Self::derive(agent_id, fingerprint, &scope.encoded(), operation, key)
            }
            _ => Self::new(agent_id, InvocationId(Uuid::new_v4())),
        }
    }

    /// For keys derived by trusted internal code, never for an external request key.
    pub fn internal(
        agent_id: AgentId,
        fingerprint: AgentFingerprint,
        operation: &str,
        key: &IdempotencyKey,
    ) -> Self {
        Self::derive(agent_id, fingerprint, INTERNAL_SCOPE, operation, key)
    }

    /// Durable route sessions require an explicit route namespace. This does not
    /// give route external callers an authenticated caller scope.
    pub fn route_session(
        agent_id: AgentId,
        fingerprint: AgentFingerprint,
        operation: &str,
        route_scope: &str,
        key: &IdempotencyKey,
    ) -> Self {
        Self::derive(
            agent_id,
            fingerprint,
            self::route_scope(route_scope).as_bytes(),
            operation,
            key,
        )
    }

    // Each field has a u64 big-endian byte length followed by its bytes. The
    // fingerprint is the raw 16-byte UUID. The scope is the encoding of a caller scope
    // (`IdempotencyScope::encoded`) or the text tag of another request kind. The operation
    // and the key are UTF-8. Field order is fingerprint, scope, operation, key. The fixed
    // base key supplies the UUIDv5 namespace through IdempotencyKey::derived_from_bytes.
    fn derive(
        agent_id: AgentId,
        fingerprint: AgentFingerprint,
        scope: &[u8],
        operation: &str,
        key: &IdempotencyKey,
    ) -> Self {
        let derived = derive_key(
            "golem-invocation-id",
            &[
                fingerprint.0.as_bytes().as_slice(),
                scope,
                operation.as_bytes(),
                key.value.as_bytes(),
            ],
        );
        Self::new(
            agent_id,
            InvocationId(
                Uuid::parse_str(&derived.value).expect("derived idempotency keys are UUIDs"),
            ),
        )
    }
}

impl Display for OwnedInvocationId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match &self.owner {
            InvocationOwner::Agent(agent) => write!(f, "{agent}.{}", self.id),
            InvocationOwner::Tool(tool) => write!(f, "tool:{tool}.{}", self.id),
        }
    }
}

impl FromStr for OwnedInvocationId {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid = || {
            "invalid invocation id: expected <agent ID>.<UUID> or tool:<tool name>.<UUID>"
                .to_string()
        };
        let suffix_start = value.len().checked_sub(37).ok_or_else(invalid)?;
        let owner = value.get(..suffix_start).ok_or_else(invalid)?;
        let suffix = value.get(suffix_start..).ok_or_else(invalid)?;
        let uuid_text = suffix.strip_prefix('.').ok_or_else(invalid)?;
        let uuid = uuid_text.parse::<InvocationId>().map_err(|_| invalid())?;
        let owner = if let Some(tool) = owner.strip_prefix("tool:") {
            InvocationOwner::Tool(tool.parse::<ToolName>().map_err(|_| invalid())?)
        } else {
            InvocationOwner::Agent(owner.parse::<AgentId>().map_err(|_| invalid())?)
        };
        Ok(Self::new(owner, uuid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base_model::Timestamp;
    use crate::base_model::caller::test_support::{
        account_principal, agent_principal, sample_caller, user_principal,
    };
    use crate::base_model::caller::{
        Claims, Pair, Principal, PrincipalRef, TokenProvenance, UserPrincipal,
    };
    use test_r::test;

    fn owner() -> AgentId {
        AgentId(uuid::uuid!("00000007-0cfd-8d08-825f-b29b4e7457ad"))
    }

    fn fingerprint() -> AgentFingerprint {
        AgentFingerprint(Uuid::from_u128(2))
    }

    fn pair(issuer: &str, subject: &str) -> IdempotencyScope {
        IdempotencyScope::Pair {
            issuer: issuer.to_string(),
            subject: subject.to_string(),
        }
    }

    fn alice() -> IdempotencyScope {
        pair("https://issuer.example", "alice")
    }

    fn admin_as_alice(admin: u128) -> IdempotencyScope {
        IdempotencyScope::AdminImpersonation {
            admin: AccountId(Uuid::from_u128(admin)),
            issuer: "https://issuer.example".to_string(),
            subject: "alice".to_string(),
        }
    }

    fn tokens(ids: &[u128]) -> IdempotencyScope {
        IdempotencyScope::tokens(ids.iter().copied().map(Uuid::from_u128))
            .expect("a caller with a token has a scope")
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn anonymous_with_tokens(ids: &[u128]) -> Caller {
        Caller {
            original: Principal::Anonymous,
            immediate: Principal::Anonymous,
            tokens: ids
                .iter()
                .map(|id| TokenProvenance {
                    id: Uuid::from_u128(*id),
                    maker: None,
                })
                .collect(),
        }
    }

    #[test]
    fn standalone_tool_unique_part_golden_and_input_separation() {
        let env = EnvironmentId(uuid::uuid!("6f1c2a3b-4d5e-4f60-8a7b-9c0d1e2f3a4b"));
        let scope = alice();
        let derive = |env, tool: &str, scope: &IdempotencyScope, command, key: &str| {
            StandaloneToolInvocation::unique_part(
                env,
                &tool.parse().unwrap(),
                Some(scope.clone()),
                command,
                Some(&IdempotencyKey::from(key)),
            )
        };
        // The expected ID comes from an independent model of the encoding.
        let id = derive(env, "a-b", &scope, "c", "key");
        assert_eq!(id.0, uuid::uuid!("74f05745-76f6-5485-9768-1fbdc7bc3f80"));
        assert_eq!(id, derive(env, "a-b", &scope, "c", "key"));
        for other in [
            derive(EnvironmentId(Uuid::from_u128(1)), "a-b", &scope, "c", "key"),
            derive(env, "a", &scope, "c", "key"),
            derive(
                env,
                "a-b",
                &pair("https://issuer.example", "bob"),
                "c",
                "key",
            ),
            derive(
                env,
                "a-b",
                &pair("https://other.example", "alice"),
                "c",
                "key",
            ),
            derive(env, "a-b", &admin_as_alice(10), "c", "key"),
            derive(env, "a-b", &tokens(&[5]), "c", "key"),
            derive(env, "a-b", &scope, "d", "key"),
            derive(env, "a-b", &scope, "c", "other"),
            derive(env, "a", &scope, "b-c", "key"),
        ] {
            assert_ne!(id, other);
        }
        for ((tool1, cmd1, key1), (tool2, cmd2, key2)) in [
            (("a-b", "c", "key"), ("a", "b-c", "key")),
            (("a", "b-c", "d"), ("a", "b", "c-d")),
            (("a", "雪", "🦀é"), ("a", "雪🦀", "é")),
            (("a", "", "雪"), ("a", "雪", "")),
        ] {
            assert_ne!(
                derive(env, tool1, &scope, cmd1, key1),
                derive(env, tool2, &scope, cmd2, key2)
            );
        }
    }

    #[test]
    fn standalone_tool_without_key_or_scope_is_random() {
        let env = EnvironmentId(Uuid::nil());
        let tool = "a".parse().unwrap();
        let key = IdempotencyKey::from("key");
        for (scope, key) in [(Some(alice()), None), (None, Some(&key)), (None, None)] {
            let first =
                StandaloneToolInvocation::unique_part(env, &tool, scope.clone(), "x y", key);
            let second = StandaloneToolInvocation::unique_part(env, &tool, scope, "x y", key);
            assert_ne!(first, second);
            assert_eq!(first.0.get_version_num(), 4);
            assert_eq!(second.0.get_version_num(), 4);
        }
    }

    #[test]
    fn tool_and_agent_invocation_owner_roundtrips() {
        use crate::schema::conversion::{FromSchema, IntoSchema};

        let unique = InvocationId(Uuid::from_u128(3));
        for tool in [
            "a",
            "a-1",
            "tool-with-many-parts",
            "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
        ] {
            let id = OwnedInvocationId::new(InvocationOwner::Tool(tool.parse().unwrap()), unique);
            let text = format!("tool:{tool}.00000000-0000-0000-0000-000000000003");
            assert_eq!(id.to_string(), text);
            assert_eq!(text.parse::<OwnedInvocationId>().unwrap(), id);
            assert_eq!(id.agent_id(), None);
            assert_eq!(id.id(), unique);
            assert_eq!(OwnedInvocationId::from_value(&id.to_value()).unwrap(), id);
            assert_eq!(
                serde_json::from_str::<OwnedInvocationId>(&serde_json::to_string(&id).unwrap())
                    .unwrap(),
                id
            );
            #[cfg(feature = "full")]
            assert_eq!(
                desert_rust::deserialize::<OwnedInvocationId>(
                    &desert_rust::serialize_to_byte_vec(&id).unwrap()
                )
                .unwrap(),
                id
            );
        }
        for uuid in [
            "00000007-0cfd-8d08-825f-b29b4e7457ad",
            "abcdef01-2345-6789-abcd-ef0123456789",
        ] {
            let text = format!("{uuid}.{unique}");
            let parsed = text.parse::<OwnedInvocationId>().unwrap();
            assert_eq!(
                parsed.owner(),
                &InvocationOwner::Agent(uuid.parse().unwrap())
            );
            assert_eq!(parsed.to_string(), text);
            assert_eq!(
                OwnedInvocationId::from_value(&parsed.to_value()).unwrap(),
                parsed
            );
        }
    }

    #[test]
    fn constructor_identity_is_incarnation_bound_and_separate_from_methods() {
        let constructor = InvocationId::constructor(fingerprint());
        assert_eq!(
            constructor.0,
            uuid::uuid!("f8d406b8-7838-5397-8385-e22008a2ddcf")
        );
        assert_eq!(constructor, InvocationId::constructor(fingerprint()));
        assert_eq!(
            InvocationId::constructor(AgentFingerprint(Uuid::from_u128(99))).0,
            uuid::uuid!("c1e4f2e6-4312-506e-b331-7f0e517fadbf")
        );
        for operation in ["constructor", "constructor/雪:internal"] {
            for key in ["constructor", "constructor/雪:internal"] {
                let key = IdempotencyKey::from(key);
                for method in [
                    OwnedInvocationId::external(
                        owner(),
                        fingerprint(),
                        operation,
                        Some(alice()),
                        Some(&key),
                    ),
                    OwnedInvocationId::internal(owner(), fingerprint(), operation, &key),
                    OwnedInvocationId::route_session(
                        owner(),
                        fingerprint(),
                        operation,
                        "constructor",
                        &key,
                    ),
                ] {
                    assert_ne!(constructor, method.id());
                }
            }
        }
        let unkeyed =
            OwnedInvocationId::external(owner(), fingerprint(), "constructor", None, None);
        assert_eq!(unkeyed.uuid().get_version_num(), 4);
        assert_eq!(constructor.0.get_version_num(), 5);
    }

    #[test]
    fn prepared_request_retains_unkeyed_uuid_and_ignores_unscoped_keys() {
        let key = IdempotencyKey::from("same supplied key");
        for (scope, supplied) in [(None, Some(&key)), (Some(alice()), None), (None, None)] {
            let prepared = InvocationRequestKey::external(scope.clone(), supplied);
            let InvocationRequestKey::Unkeyed(seed) = prepared else {
                panic!("missing scope or key must prepare an unkeyed request")
            };
            assert_eq!(seed.get_version_num(), 4);
            assert_ne!(
                prepared,
                InvocationRequestKey::external(scope.clone(), supplied)
            );
            let first = prepared.finalize(owner(), fingerprint(), "雪");
            assert_eq!(first.uuid(), seed);
            assert_eq!(first, prepared.finalize(owner(), fingerprint(), "雪"));
            assert_eq!(
                prepared
                    .finalize(owner(), AgentFingerprint(Uuid::from_u128(99)), "other")
                    .uuid(),
                seed
            );
            let normalized = prepared.owner_key("雪");
            assert_eq!(normalized, prepared.clone().owner_key("雪"));
            assert_ne!(normalized, prepared.owner_key("other"));
            assert_ne!(
                normalized,
                InvocationRequestKey::external(scope, supplied).owner_key("雪")
            );
            assert_ne!(
                normalized,
                InvocationRequestKey::Internal(IdempotencyKey::from_uuid(seed)).owner_key("雪")
            );
        }
    }

    #[test]
    fn prepared_request_finalizes_with_existing_factories_and_normalizes_without_fingerprint() {
        let key = IdempotencyKey::from("key/雪🦀");
        let scope = alice();
        let requests = [
            InvocationRequestKey::external(Some(scope.clone()), Some(&key)),
            InvocationRequestKey::Internal(key.clone()),
            InvocationRequestKey::RouteSession {
                scope: "internal".to_string(),
                key: key.clone(),
            },
            InvocationRequestKey::External {
                scope: pair("https://issuer.example", "bob"),
                key: key.clone(),
            },
            InvocationRequestKey::External {
                scope: pair("https://other.example", "alice"),
                key: key.clone(),
            },
            InvocationRequestKey::External {
                scope: admin_as_alice(10),
                key: key.clone(),
            },
            InvocationRequestKey::External {
                scope: tokens(&[5, 7]),
                key: key.clone(),
            },
        ];
        let expected = [
            OwnedInvocationId::external(
                owner(),
                fingerprint(),
                "method",
                Some(scope.clone()),
                Some(&key),
            ),
            OwnedInvocationId::internal(owner(), fingerprint(), "method", &key),
            OwnedInvocationId::route_session(owner(), fingerprint(), "method", "internal", &key),
        ];
        for (request, expected) in requests.iter().zip(expected) {
            assert_eq!(request.finalize(owner(), fingerprint(), "method"), expected);
        }
        for (index, request) in requests.iter().enumerate() {
            let id = request.finalize(owner(), fingerprint(), "method");
            let normalized = request.owner_key("method");
            assert_eq!(id, request.finalize(owner(), fingerprint(), "method"));
            assert_ne!(
                id.uuid(),
                request
                    .finalize(owner(), AgentFingerprint(Uuid::from_u128(99)), "method")
                    .uuid()
            );
            assert_eq!(normalized, request.owner_key("method"));
            assert_ne!(normalized.value, id.uuid().to_string());
            assert_ne!(normalized, request.owner_key("other"));
            for other in &requests[index + 1..] {
                assert_ne!(
                    id.uuid(),
                    other.finalize(owner(), fingerprint(), "method").uuid()
                );
                assert_ne!(normalized, other.owner_key("method"));
            }
        }
        assert_ne!(
            requests[0].owner_key("method"),
            InvocationRequestKey::External {
                scope,
                key: IdempotencyKey::from("other")
            }
            .owner_key("method")
        );
    }

    #[test]
    fn prepared_request_unicode_field_boundaries_are_unambiguous() {
        let route = |scope: &str, key: &str| InvocationRequestKey::RouteSession {
            scope: scope.to_string(),
            key: IdempotencyKey::from(key),
        };
        for ((first, first_op), (second, second_op)) in [
            ((route("雪🦀", "key"), "é"), (route("雪", "key"), "🦀é")),
            ((route("雪", "ékey"), "🦀"), (route("雪", "key"), "🦀é")),
            ((route("", "雪"), ""), (route("雪", ""), "")),
        ] {
            assert_ne!(first.owner_key(first_op), second.owner_key(second_op));
            assert_ne!(
                first.finalize(owner(), fingerprint(), first_op).uuid(),
                second.finalize(owner(), fingerprint(), second_op).uuid()
            );
        }
    }

    #[test]
    fn prepared_request_serde_roundtrip_preserves_identity() {
        let key = IdempotencyKey::from("雪");
        for request in [
            InvocationRequestKey::external(Some(pair("https://雪.example", "雪🦀")), Some(&key)),
            InvocationRequestKey::External {
                scope: admin_as_alice(10),
                key: key.clone(),
            },
            InvocationRequestKey::External {
                scope: tokens(&[5, 7]),
                key: key.clone(),
            },
            InvocationRequestKey::Internal(key.clone()),
            InvocationRequestKey::RouteSession {
                scope: "雪".to_string(),
                key,
            },
            InvocationRequestKey::external(None, None),
        ] {
            let json = serde_json::to_string(&request).unwrap();
            let decoded: InvocationRequestKey = serde_json::from_str(&json).unwrap();
            assert_eq!(request, decoded);
            #[cfg(feature = "full")]
            {
                let bytes = desert_rust::serialize_to_byte_vec(&request).unwrap();
                let decoded: InvocationRequestKey = desert_rust::deserialize(&bytes).unwrap();
                assert_eq!(request, decoded);
            }
            assert_eq!(request.owner_key("method"), decoded.owner_key("method"));
            assert_eq!(
                request.finalize(owner(), fingerprint(), "method"),
                decoded.finalize(owner(), fingerprint(), "method")
            );
        }
    }

    #[test]
    fn invocation_id_text_roundtrip_and_golden_vector() {
        let id = OwnedInvocationId::new(owner(), InvocationId(Uuid::from_u128(3)));
        let text = "00000007-0cfd-8d08-825f-b29b4e7457ad.00000000-0000-0000-0000-000000000003";
        assert_eq!(id.to_string(), text);
        assert_eq!(text.parse::<OwnedInvocationId>().unwrap(), id);
        assert_eq!(id.agent_id(), Some(&owner()));
        assert_eq!(id.uuid(), Uuid::from_u128(3));
        assert_eq!(id.id(), InvocationId(Uuid::from_u128(3)));
    }

    #[test]
    fn invocation_id_rejects_invalid_suffixes_without_unicode_panics() {
        for text in [
            "",
            ".",
            "雪",
            "é00000000-0000-0000-0000-000000000003",
            "雪.00000000-0000-0000-0000-000000000003",
            "00000000-0000-0000-0000-000000000001/name.00000000-0000-0000-0000-000000000003",
            "counter(\"a\").00000000-0000-0000-0000-000000000003",
        ] {
            assert!(text.parse::<OwnedInvocationId>().is_err(), "{text}");
        }
        let valid = OwnedInvocationId::new(owner(), InvocationId(Uuid::from_u128(3))).to_string();
        for invalid in [
            format!("{valid}x"),
            valid[..valid.len() - 1].to_string(),
            valid.replace(".00000000", "!00000000"),
        ] {
            assert!(invalid.parse::<OwnedInvocationId>().is_err());
        }
        // Every possible offset through a multi-byte codepoint at the suffix boundary.
        for count in 0..40 {
            let text = format!("🦀{}", "x".repeat(count));
            assert!(text.parse::<OwnedInvocationId>().is_err());
        }
    }

    /// The expected IDs were computed independently of this module, from the layout in the
    /// documentation of [`IdempotencyScope::encoded`] and of `OwnedInvocationId::derive`.
    #[test]
    fn invocation_id_external_derivation_separates_all_fields_and_scopes() {
        let scope = alice();
        let key = IdempotencyKey::from("c");
        let derive = |fingerprint, scope: &IdempotencyScope, operation, key: &IdempotencyKey| {
            OwnedInvocationId::external(
                owner(),
                fingerprint,
                operation,
                Some(scope.clone()),
                Some(key),
            )
        };
        let id = derive(fingerprint(), &scope, "ab", &key);
        assert_eq!(id, derive(fingerprint(), &scope, "ab", &key));
        assert_eq!(id.uuid().get_version_num(), 5);
        assert_eq!(
            id.uuid().to_string(),
            "8215ed03-b675-5fb0-8706-739c412f60b0"
        );
        assert_eq!(
            derive(fingerprint(), &admin_as_alice(10), "ab", &key)
                .uuid()
                .to_string(),
            "559b0013-1130-5f4d-9ad6-e7b8e9dcd24e"
        );
        assert_eq!(
            derive(fingerprint(), &tokens(&[7, 5]), "ab", &key)
                .uuid()
                .to_string(),
            "6a5dac75-59b5-5b5d-a55e-6642c39bdd22"
        );
        for other in [
            derive(AgentFingerprint(Uuid::from_u128(3)), &scope, "ab", &key),
            derive(fingerprint(), &scope, "a", &IdempotencyKey::from("bc")),
            derive(fingerprint(), &scope, "ab", &IdempotencyKey::from("d")),
            derive(
                fingerprint(),
                &pair("https://issuer.example", "bob"),
                "ab",
                &key,
            ),
            derive(
                fingerprint(),
                &pair("https://other.example", "alice"),
                "ab",
                &key,
            ),
            derive(fingerprint(), &admin_as_alice(10), "ab", &key),
            derive(fingerprint(), &tokens(&[5, 7]), "ab", &key),
            OwnedInvocationId::internal(owner(), fingerprint(), "ab", &key),
            OwnedInvocationId::route_session(
                owner(),
                fingerprint(),
                "ab",
                r#"("https://issuer.example","alice")"#,
                &key,
            ),
        ] {
            assert_ne!(id.uuid(), other.uuid());
        }
    }

    #[test]
    fn invocation_id_missing_external_key_or_scope_is_random() {
        let key = IdempotencyKey::from("internal");
        let derived = IdempotencyKey::derived_from_bytes(&key, b"trusted-looking");
        for (scope, key) in [
            (None, Some(&key)),
            (None, Some(&derived)),
            (Some(alice()), None),
            (None, None),
        ] {
            let first =
                OwnedInvocationId::external(owner(), fingerprint(), "method", scope.clone(), key);
            let second = OwnedInvocationId::external(owner(), fingerprint(), "method", scope, key);
            assert_ne!(first, second);
            assert_eq!(first.uuid().get_version_num(), 4);
        }
    }

    #[test]
    fn invocation_id_internal_and_route_derivation_are_explicit_and_deterministic() {
        let key = IdempotencyKey::from("a.long/key\"雪");
        let internal = OwnedInvocationId::internal(owner(), fingerprint(), "method", &key);
        assert_eq!(
            internal,
            OwnedInvocationId::internal(owner(), fingerprint(), "method", &key)
        );
        assert_eq!(
            internal.uuid().to_string(),
            "ae2bb760-5a90-5e2c-86ac-d4158cfc0ec8"
        );
        assert_ne!(
            internal,
            OwnedInvocationId::internal(owner(), fingerprint(), "other", &key)
        );
        assert_ne!(
            internal,
            OwnedInvocationId::internal(
                owner(),
                AgentFingerprint(Uuid::from_u128(3)),
                "method",
                &key
            )
        );
        assert_ne!(
            internal,
            OwnedInvocationId::internal(
                owner(),
                fingerprint(),
                "method",
                &IdempotencyKey::from("other")
            )
        );
        let route = OwnedInvocationId::route_session(owner(), fingerprint(), "method", "ab", &key);
        assert_eq!(
            route,
            OwnedInvocationId::route_session(owner(), fingerprint(), "method", "ab", &key)
        );
        assert_eq!(
            route.uuid().to_string(),
            "643850d7-cb1c-55f7-b1e5-833b08295140"
        );
        assert_ne!(internal, route);
        assert_ne!(
            route,
            OwnedInvocationId::route_session(owner(), fingerprint(), "method", "a", &key)
        );
        assert_ne!(
            OwnedInvocationId::route_session(owner(), fingerprint(), "c", "ab", &key),
            OwnedInvocationId::route_session(owner(), fingerprint(), "bc", "a", &key),
        );
        assert_eq!(
            internal.to_string().parse::<OwnedInvocationId>().unwrap(),
            internal
        );
    }

    /// The expected bytes were written by hand from the layout in the documentation of
    /// [`IdempotencyScope::encoded`].
    #[test]
    fn scope_encoding_has_a_tag_and_length_prefixed_fields() {
        assert_eq!(
            hex(&pair("ab", "c").encoded()),
            "0100000000000000026162000000000000000163"
        );
        assert_eq!(
            hex(&IdempotencyScope::AdminImpersonation {
                admin: AccountId(Uuid::from_u128(10)),
                issuer: "ab".to_string(),
                subject: "c".to_string(),
            }
            .encoded()),
            "020000000000000000000000000000000a00000000000000026162000000000000000163"
        );
        assert_eq!(
            hex(&tokens(&[7, 5]).encoded()),
            "0300000000000000020000000000000000000000000000000500000000000000000000000000000007"
        );
        assert_ne!(pair("ab", "c").encoded(), pair("a", "bc").encoded());
        assert_ne!(pair("", "ab").encoded(), pair("ab", "").encoded());
        // The other request kinds have a text tag (`internal`, `route:` and `unkeyed`). A scope
        // starts with a control byte, so it is never equal to a text tag.
        for scope in [alice(), admin_as_alice(10), tokens(&[5])] {
            assert!(scope.encoded()[0].is_ascii_control());
        }
    }

    #[test]
    fn admin_scope_depends_on_the_admin_and_on_the_target() {
        let derive = |scope| {
            OwnedInvocationId::external(
                owner(),
                fingerprint(),
                "method",
                Some(scope),
                Some(&IdempotencyKey::from("key")),
            )
        };
        let scope = admin_as_alice(10);
        assert_eq!(derive(scope.clone()), derive(admin_as_alice(10)));
        assert_ne!(derive(scope.clone()), derive(admin_as_alice(11)));
        assert_ne!(
            derive(scope.clone()),
            derive(IdempotencyScope::AdminImpersonation {
                admin: AccountId(Uuid::from_u128(10)),
                issuer: "https://issuer.example".to_string(),
                subject: "bob".to_string(),
            })
        );
        // The admin and the account that it acts as never share a key.
        assert_ne!(derive(scope), derive(alice()));
    }

    #[test]
    fn token_scope_ignores_the_order_and_the_repeats_of_the_tokens() {
        assert_eq!(tokens(&[7, 5, 7]), tokens(&[5, 7]));
        assert_ne!(tokens(&[5, 7]), tokens(&[5]));
        assert_eq!(IdempotencyScope::tokens(std::iter::empty()), None);
        // A value that some other code built has the same encoding as the normal form.
        let unordered = IdempotencyScope::Tokens(vec![
            Uuid::from_u128(7),
            Uuid::from_u128(5),
            Uuid::from_u128(7),
        ]);
        assert_eq!(unordered.encoded(), tokens(&[5, 7]).encoded());
        // Such a value is also equal to the normal form, and it hashes the same.
        assert_eq!(unordered, tokens(&[5, 7]));
        let hash = |scope: &IdempotencyScope| {
            use std::hash::{BuildHasher, BuildHasherDefault};
            BuildHasherDefault::<std::collections::hash_map::DefaultHasher>::default()
                .hash_one(scope)
        };
        assert_eq!(hash(&unordered), hash(&tokens(&[5, 7])));
        // A token set that serde decodes in another order is equal to the normal form.
        let decoded: IdempotencyScope = serde_json::from_value(serde_json::json!({
            "Tokens": [Uuid::from_u128(7), Uuid::from_u128(5), Uuid::from_u128(5)]
        }))
        .unwrap();
        assert_eq!(decoded, tokens(&[5, 7]));
    }

    #[test]
    fn the_scope_of_a_caller_is_the_pair_of_its_original_principal() {
        let user = Caller::entry(user_principal());
        let account = Caller::entry(account_principal());
        assert_eq!(
            IdempotencyScope::of(&user),
            Some(pair("https://idp.example/", "user-1"))
        );
        let key = IdempotencyKey::from("key");
        let id = |caller: &Caller| {
            OwnedInvocationId::external(
                owner(),
                fingerprint(),
                "method",
                IdempotencyScope::of(caller),
                Some(&key),
            )
        };
        // Two original callers never share a key.
        assert_ne!(id(&user), id(&account));
        // One original caller has one scope at every entry point and through every chain: the
        // immediate principal, the tokens, the claims and the sign-in time are not part of it.
        assert_eq!(id(&user), id(&user.propagate(agent_principal())));
        assert_eq!(id(&user), id(&sample_caller()));
        let signed_in_again = Caller::entry(Principal::User(UserPrincipal {
            pair: Pair::new("https://idp.example/", "user-1"),
            claims: Claims::from_json(r#"{"sub":"user-1","email":"other@b.example"}"#.to_string())
                .unwrap(),
            authenticated_at: "2027-01-02T03:04:05.678Z".parse::<Timestamp>().unwrap(),
        }));
        assert_eq!(id(&user), id(&signed_in_again));
        // The pair is compared byte for byte.
        let other_subject = Caller::entry(Principal::User(UserPrincipal {
            pair: Pair::new("https://idp.example/", "User-1"),
            claims: Claims::from_json(r#"{"sub":"User-1"}"#.to_string()).unwrap(),
            authenticated_at: "2026-01-02T03:04:05.678Z".parse::<Timestamp>().unwrap(),
        }));
        assert_ne!(id(&user), id(&other_subject));
    }

    #[test]
    fn an_anonymous_caller_has_the_scope_of_its_tokens() {
        let key = IdempotencyKey::from("key");
        // Without a token there is no scope: the key is ignored, and each request is new.
        assert_eq!(IdempotencyScope::of(&Caller::anonymous()), None);
        assert!(matches!(
            InvocationRequestKey::external(IdempotencyScope::of(&Caller::anonymous()), Some(&key)),
            InvocationRequestKey::Unkeyed(_)
        ));
        assert_eq!(
            IdempotencyScope::of(&anonymous_with_tokens(&[7, 5])),
            Some(tokens(&[5, 7]))
        );
        assert_eq!(
            IdempotencyScope::of(&anonymous_with_tokens(&[7, 5])),
            IdempotencyScope::of(&anonymous_with_tokens(&[5, 7, 5]))
        );
        assert_ne!(
            IdempotencyScope::of(&anonymous_with_tokens(&[5])),
            IdempotencyScope::of(&anonymous_with_tokens(&[5, 7]))
        );
        // The maker of a token is not part of the scope.
        let mut with_a_maker = anonymous_with_tokens(&[5]);
        with_a_maker.tokens[0].maker = Some(PrincipalRef::new(Pair::new("https://m", "maker")));
        assert_eq!(
            IdempotencyScope::of(&with_a_maker),
            IdempotencyScope::of(&anonymous_with_tokens(&[5]))
        );
        // A caller with a pair has the scope of the pair, whatever tokens the request presented.
        let mut user_with_a_token = Caller::entry(user_principal());
        user_with_a_token.tokens = anonymous_with_tokens(&[5]).tokens;
        assert_eq!(
            IdempotencyScope::of(&user_with_a_token),
            IdempotencyScope::of(&Caller::entry(user_principal()))
        );
    }

    #[test]
    fn an_admin_that_acts_as_an_account_has_a_scope_of_its_own() {
        let target = Caller::entry(account_principal());
        let admin = AccountId(Uuid::from_u128(10));
        let scope = IdempotencyScope::admin_impersonation(admin, &target)
            .expect("the target account has a pair");
        assert_ne!(Some(scope.clone()), IdempotencyScope::of(&target));
        assert_ne!(
            Some(scope),
            IdempotencyScope::admin_impersonation(AccountId(Uuid::from_u128(11)), &target)
        );
        assert_eq!(
            IdempotencyScope::admin_impersonation(admin, &Caller::anonymous()),
            None
        );
    }

    #[test]
    fn invocation_id_all_scope_roles_are_disjoint_even_for_derived_key_text() {
        let key = IdempotencyKey::derived_from_bytes(&IdempotencyKey::from("internal"), b"key");
        let mut ids = vec![
            OwnedInvocationId::internal(owner(), fingerprint(), "method", &key),
            OwnedInvocationId::route_session(owner(), fingerprint(), "method", "internal", &key),
        ];
        for scope in [alice(), admin_as_alice(10), tokens(&[5])] {
            ids.push(OwnedInvocationId::external(
                owner(),
                fingerprint(),
                "method",
                Some(scope),
                Some(&key),
            ));
        }
        for (index, id) in ids.iter().enumerate() {
            for other in &ids[index + 1..] {
                assert_ne!(id.uuid(), other.uuid());
            }
        }
    }
}

/// One invocation that a call descends from, on the agent it runs on.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum AncestorInvocation {
    /// An agent or constructor invocation.
    Invocation(InvocationId),
    /// Work of the agent that is no invocation with a durable ID of its own: a snapshot save, a
    /// snapshot load and their hooks.
    AgentWork,
}

/// The creation record of an invocation, which the acceptance hook of the worker context supplies.
///
/// It is stored in the acceptance entry of the invocation and in the invocation's status record,
/// as bytes that only the supplier of the record decodes.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(transparent))]
pub struct InvocationCreationRecord(pub Vec<u8>);

/// The call-tree ancestry of an invocation: for each agent, the invocations on that agent that
/// the invocation descends from through awaited calls, `trigger` and creation.
///
/// The host asserts it; the guest never writes it. A `schedule`, an outside request and a
/// webhook delivery start with an empty map.
///
/// Admission reads two things from the map: whether it lists an agent at all (a serial agent
/// refuses every awaited call its call tree lists), and which listed invocations still run on the
/// agent (an agent that is not serial refuses only a call that would wait for one of them). A
/// call therefore drops, from its own agent's entry, the invocations that ended there
/// ([`Self::outgoing`]): an ended invocation never runs again, and the calling invocation keeps
/// the agent listed. A chain of calls that returns to an agent, such as a `trigger` loop, so
/// lists for each agent only the invocations that had not ended when that agent last made a call
/// along the chain. The map has no cap: it lists every agent the chain passed through.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub struct InvocationAncestors {
    by_agent: BTreeMap<AgentId, LocalAncestors>,
}

/// The invocations of one agent that a call descends from: the entry of
/// [`InvocationAncestors`] that names that agent.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(transparent))]
pub struct LocalAncestors(BTreeSet<AncestorInvocation>);

impl LocalAncestors {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &AncestorInvocation> {
        self.0.iter()
    }

    pub fn contains(&self, ancestor: &AncestorInvocation) -> bool {
        self.0.contains(ancestor)
    }
}

impl FromIterator<AncestorInvocation> for LocalAncestors {
    fn from_iter<T: IntoIterator<Item = AncestorInvocation>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl InvocationAncestors {
    /// The map of a call that `own`, running on `agent`, makes, when this is its own map.
    ///
    /// The call drops from `agent`'s entry each listed invocation that `ended` reports: one that
    /// will never run or settle on `agent` again. Agent work stays listed: it has no invocation
    /// to look up. Other agents' entries are copied unchanged; each agent trims its own entry
    /// when a call leaves it.
    pub fn outgoing(
        &self,
        agent: AgentId,
        own: AncestorInvocation,
        ended: impl Fn(&InvocationId) -> bool,
    ) -> Self {
        let mut outgoing = self.clone();
        let entry = outgoing.by_agent.entry(agent).or_default();
        entry.0.retain(|ancestor| match ancestor {
            AncestorInvocation::Invocation(id) => !ended(id),
            AncestorInvocation::AgentWork => true,
        });
        entry.0.insert(own);
        outgoing
    }

    /// The listed invocations on `agent`, empty when the map does not list it.
    pub fn on(&self, agent: &AgentId) -> LocalAncestors {
        self.by_agent.get(agent).cloned().unwrap_or_default()
    }

    pub fn lists(&self, agent: &AgentId) -> bool {
        self.by_agent.contains_key(agent)
    }

    pub fn is_empty(&self) -> bool {
        self.by_agent.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&AgentId, &LocalAncestors)> {
        self.by_agent.iter()
    }
}

impl FromIterator<(AgentId, AncestorInvocation)> for InvocationAncestors {
    fn from_iter<T: IntoIterator<Item = (AgentId, AncestorInvocation)>>(iter: T) -> Self {
        let mut map: BTreeMap<AgentId, LocalAncestors> = BTreeMap::new();
        for (agent, invocation) in iter {
            map.entry(agent).or_default().0.insert(invocation);
        }
        Self { by_agent: map }
    }
}

/// The invocation whose code made the call that requested an invocation: an awaited call, a
/// `trigger`, a `schedule` or a create. The host asserts it; the guest never writes it. A call
/// from a tool body names the invocation that called the tool. A request from outside Golem,
/// and work that Golem starts itself, has none.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
pub enum ParentInvocation {
    /// An invocation of an agent, or of a standalone tool.
    Invocation(OwnedInvocationId),
    /// Work of the agent that has no invocation ID: a snapshot save or load and their hooks.
    AgentWork(AgentId),
}

#[cfg(feature = "full")]
mod ancestors_proto {
    use super::{AgentId, AncestorInvocation, InvocationAncestors};
    use golem_api_grpc::proto::golem::worker as proto;

    impl From<&InvocationAncestors> for proto::InvocationAncestors {
        fn from(value: &InvocationAncestors) -> Self {
            Self {
                agents: value
                    .iter()
                    .map(|(agent_id, invocations)| proto::AgentAncestors {
                        agent_id: Some((*agent_id).into()),
                        invocations: invocations
                            .iter()
                            .map(|invocation| proto::AncestorInvocation {
                                ancestor: Some(match invocation {
                                    AncestorInvocation::Invocation(id) => {
                                        proto::ancestor_invocation::Ancestor::InvocationId(
                                            id.0.into(),
                                        )
                                    }
                                    AncestorInvocation::AgentWork => {
                                        proto::ancestor_invocation::Ancestor::AgentWork(())
                                    }
                                }),
                            })
                            .collect(),
                    })
                    .collect(),
            }
        }
    }

    impl TryFrom<proto::InvocationAncestors> for InvocationAncestors {
        type Error = String;

        fn try_from(value: proto::InvocationAncestors) -> Result<Self, Self::Error> {
            let mut pairs = Vec::new();
            for agent in value.agents {
                let agent_id: AgentId = agent
                    .agent_id
                    .ok_or("Missing agent_id in invocation ancestors")?
                    .try_into()?;
                for invocation in agent.invocations {
                    let ancestor = match invocation
                        .ancestor
                        .ok_or("Missing ancestor in invocation ancestors")?
                    {
                        proto::ancestor_invocation::Ancestor::InvocationId(id) => {
                            AncestorInvocation::Invocation(super::InvocationId(id.into()))
                        }
                        proto::ancestor_invocation::Ancestor::AgentWork(()) => {
                            AncestorInvocation::AgentWork
                        }
                    };
                    pairs.push((agent_id, ancestor));
                }
            }
            Ok(pairs.into_iter().collect())
        }
    }
}

#[cfg(feature = "full")]
mod parent_invocation_proto {
    use super::{InvocationId, InvocationOwner, OwnedInvocationId, ParentInvocation};
    use golem_api_grpc::proto::golem::worker as proto;

    impl From<&OwnedInvocationId> for proto::OwnedInvocationId {
        fn from(value: &OwnedInvocationId) -> Self {
            Self {
                owner: Some(match value.owner() {
                    InvocationOwner::Agent(agent_id) => {
                        proto::owned_invocation_id::Owner::AgentId((*agent_id).into())
                    }
                    InvocationOwner::Tool(tool_name) => {
                        proto::owned_invocation_id::Owner::ToolName(tool_name.to_string())
                    }
                }),
                invocation_id: Some(value.id().0.into()),
            }
        }
    }

    impl TryFrom<proto::OwnedInvocationId> for OwnedInvocationId {
        type Error = String;

        fn try_from(value: proto::OwnedInvocationId) -> Result<Self, Self::Error> {
            let owner = match value.owner.ok_or("Missing owner in invocation id")? {
                proto::owned_invocation_id::Owner::AgentId(agent_id) => {
                    InvocationOwner::Agent(agent_id.try_into()?)
                }
                proto::owned_invocation_id::Owner::ToolName(tool_name) => {
                    InvocationOwner::Tool(tool_name.try_into()?)
                }
            };
            let id = value
                .invocation_id
                .ok_or("Missing invocation_id in invocation id")?;
            Ok(OwnedInvocationId::new(owner, InvocationId(id.into())))
        }
    }

    impl From<&ParentInvocation> for proto::ParentInvocation {
        fn from(value: &ParentInvocation) -> Self {
            Self {
                parent: Some(match value {
                    ParentInvocation::Invocation(id) => {
                        proto::parent_invocation::Parent::Invocation(id.into())
                    }
                    ParentInvocation::AgentWork(agent_id) => {
                        proto::parent_invocation::Parent::AgentWork((*agent_id).into())
                    }
                }),
            }
        }
    }

    impl TryFrom<proto::ParentInvocation> for ParentInvocation {
        type Error = String;

        fn try_from(value: proto::ParentInvocation) -> Result<Self, Self::Error> {
            match value.parent.ok_or("Missing parent in parent invocation")? {
                proto::parent_invocation::Parent::Invocation(id) => {
                    Ok(ParentInvocation::Invocation(id.try_into()?))
                }
                proto::parent_invocation::Parent::AgentWork(agent_id) => {
                    Ok(ParentInvocation::AgentWork(agent_id.try_into()?))
                }
            }
        }
    }
}
