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

//! Signature checks with a secret key: the guest needs `hold` and gets only the verdict, and the
//! oplog records the verdict and the key revision, but not the key, the message or the MAC.

use super::*;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use golem_common::model::AgentFingerprint;
use golem_common::model::card::parse_permission;
use golem_common::model::oplog::payload::types::{
    PublicSecretMacVerdict, PublicSecretMacVerified, SecretVerifyMacError,
};
use golem_common::serialization::serialize;
use test_r::{test, timeout};

/// The first key, its rotated successor, and the HMAC-SHA256 of [`MESSAGE`] with each, computed
/// with Python's `hmac`.
const FIRST_KEY: &str = "webhook-signing-key-one";
const SECOND_KEY: &str = "webhook-signing-key-two";
const MESSAGE: &str = r#"{"event":"payment-received","customer":"Zoë"}"#;
const FIRST_MAC: &str = "d52bfc038cdc78dbc2e126eceb21eb708ab931280f9d6567440c4130454eff67";
const SECOND_MAC: &str = "46108d7e333ddd38ed21f53135a4c1bb72bbd2a611ecc32a33395cf74ff812f5";

/// The durable function of a signature check, as the public oplog names it.
const SECRETS_VERIFY_MAC: &str = "golem::secrets::verify-mac::verify-mac";

/// The mask that `SecretHandleAgent::verify_masked_mac` removes from its arguments.
const MASK: u8 = 0x5a;

fn masked(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().map(|byte| byte ^ MASK).collect()
}

/// A `SecretHandleAgent` that holds the secret at `secretPath`, with [`FIRST_KEY`] as its first
/// value and no destinations. The agent may hold every secret, and has neither `reveal` nor
/// network permission.
struct HeldKeyFixture {
    authority: Arc<ScopeCardAuthority>,
    environments: Arc<TestEnvironmentStateService>,
    executor: TestWorkerExecutor,
    component: ComponentDto,
    agent: ParsedAgentKey,
    worker: OwnedAgentId,
    secret: AgentSecret,
}

impl HeldKeyFixture {
    async fn start(
        deps: &WorkerExecutorTestDependencies,
        last_unique_id: &LastUniqueId,
        wasm: &PrecompiledComponent,
        owner: AgentSecretOwner,
    ) -> anyhow::Result<Self> {
        let context = TestContext::new(last_unique_id);
        let authority = Arc::new(ScopeCardAuthority::default());
        let environments = Arc::new(TestEnvironmentStateService::default());
        let secret = AgentSecret {
            owner,
            destinations: vec![],
            ..string_secret(context.default_environment_id, FIRST_KEY)
        };
        environments.set_agent_secret(secret.clone());
        // Recovery replays the oplog instead of loading a snapshot, so the replay of completed
        // checks runs.
        let overrides = TestExecutorOverrides {
            configure: Some(Arc::new(|config| {
                config.oplog.default_snapshotting = SnapshotPolicy::Disabled;
            })),
            ..scope_card_overrides(&authority)
        }
        .with_environment_state(&environments);
        let executor = start_with_overrides(deps, &context, overrides).await?;
        let component = executor
            .component_dep(&context.default_environment_id, wasm)
            .unique()
            .without_default_host_permissions("SecretHandleAgent")
            .grant(
                "SecretHandleAgent",
                [config_permission("*"), secret_permission("hold", "*")],
            )
            .store()
            .await?;
        let agent = agent_key!("SecretHandleAgent", "verify-mac");
        let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
        Ok(Self {
            authority,
            environments,
            executor,
            component,
            agent,
            worker,
            secret,
        })
    }

    async fn restart(self) -> anyhow::Result<Self> {
        let executor = self.executor.restart(Teardown::Drop).await?;
        Ok(Self { executor, ..self })
    }

    /// Makes `value` the key's next revision, as a rotation does.
    fn rotate(&mut self, value: &str) -> anyhow::Result<()> {
        self.secret = AgentSecret {
            revision: self.secret.revision.next()?,
            secret_value: Some(SchemaValue::String(value.to_string())),
            ..self.secret.clone()
        };
        self.environments.set_agent_secret(self.secret.clone());
        Ok(())
    }

    /// Checks the hexadecimal `mac` as the signature of [`MESSAGE`]. The guest's error is the
    /// debug text of the host's error.
    async fn verify(&self, mac: &str) -> anyhow::Result<Result<bool, String>> {
        self.executor
            .invoke_and_await_typed(
                &self.component,
                &self.agent,
                "verify_masked_mac",
                data_value!(
                    masked(MESSAGE.as_bytes()),
                    masked(&hex::decode(mac).unwrap())
                ),
            )
            .await
    }

    /// The results that the guest kept from its checks.
    async fn saved_results(&self) -> anyhow::Result<Vec<Result<bool, String>>> {
        self.executor
            .invoke_and_await_typed(
                &self.component,
                &self.agent,
                "saved_mac_results",
                data_value!(),
            )
            .await
    }

    async fn reveal(&self) -> anyhow::Result<Result<String, String>> {
        self.executor
            .invoke_and_await_typed(
                &self.component,
                &self.agent,
                "reveal_secret_result",
                data_value!(),
            )
            .await
    }

    /// Installs a card of its own that grants only `reveal` on the environment's secrets.
    async fn install_reveal_card(&self) -> anyhow::Result<()> {
        let card = StoredCard::Concrete(Card {
            card_id: CardId::new(),
            parent_ids: Default::default(),
            lower_positive: vec![parse_permission(&format!(
                "secret({TEST_ENVIRONMENT_OWNER}) @ * : reveal : *"
            ))?],
            lower_negative: Vec::new(),
            upper_positive: Vec::new(),
            upper_negative: Vec::new(),
            created_at: jiff::Timestamp::now(),
            expires_at: None,
            system_card: false,
            managed_by: None,
        });
        self.authority.add_card(card.clone());
        self.executor
            .queue_card_install(&self.worker.agent_id, card)
            .await
    }

    /// Revokes the agent's root card, which grants `hold`.
    async fn revoke_hold(&self) -> anyhow::Result<()> {
        let root = self
            .authority
            .root_card_id()
            .expect("the agent has a root card");
        self.authority.revoke();
        self.executor
            .queue_card_revocation(&self.worker.agent_id, root)
            .await
    }

    /// The recorded results of the agent's signature checks, as the public oplog shows them.
    async fn recorded_results(
        &self,
    ) -> anyhow::Result<Vec<Result<PublicSecretMacVerdict, SecretVerifyMacError>>> {
        Ok(self
            .executor
            .get_oplog(&self.worker, OplogIndex::INITIAL)
            .await?
            .iter()
            .filter_map(|entry| match &entry.entry {
                PublicOplogEntry::End(end) => end.response.as_ref(),
                _ => None,
            })
            .filter_map(|response| PublicSecretMacVerified::from_value(response.value()).ok())
            .map(|response| response.result)
            .collect())
    }
}

/// The public rendering of a verdict with `revision` of the key at `secretPath`.
fn verdict(revision: AgentSecretRevision, valid: bool) -> PublicSecretMacVerdict {
    PublicSecretMacVerdict {
        key: format!("‹secret secretPath r{}›", revision.get()),
        valid,
    }
}

fn refusal(kind: &str) -> Result<bool, String> {
    Err(format!("SecretError::EgressAuth(EgressAuthError::{kind})"))
}

/// Checks a valid and a tampered signature through the SDK of `wasm`, whose `MacVerifierAgent`
/// may hold, but not reveal, its key.
async fn assert_sdk_checks_signatures(
    deps: &WorkerExecutorTestDependencies,
    last_unique_id: &LastUniqueId,
    wasm: &PrecompiledComponent,
) -> anyhow::Result<()> {
    let context = TestContext::new(last_unique_id);
    let authority = Arc::new(ScopeCardAuthority::default());
    let environments = Arc::new(TestEnvironmentStateService::default());
    environments.set_agent_secret(AgentSecret {
        path: CanonicalAgentSecretPath(vec!["secret".to_string()]),
        ..string_secret(context.default_environment_id, FIRST_KEY)
    });
    let overrides = scope_card_overrides(&authority).with_environment_state(&environments);
    let executor = start_with_overrides(deps, &context, overrides).await?;
    let component = executor
        .component_dep(&context.default_environment_id, wasm)
        .unique()
        .without_default_host_permissions("MacVerifierAgent")
        .grant(
            "MacVerifierAgent",
            [config_permission("*"), secret_permission("hold", "*")],
        )
        .store()
        .await?;
    let agent = agent_key!("MacVerifierAgent", "verify-mac");
    start_card_agent(&executor, &authority, &component, &agent).await?;

    let tampered = format!("{}8", &FIRST_MAC[..FIRST_MAC.len() - 1]);
    for (signature, expected) in [(FIRST_MAC, true), (tampered.as_str(), false)] {
        let valid = executor
            .invoke_and_await_typed::<bool>(
                &component,
                &agent,
                "verify",
                data_value!(MESSAGE, signature),
            )
            .await?;
        assert_eq!(valid, expected, "signature {signature}");
    }
    Ok(())
}

#[test]
#[timeout("3m")]
async fn the_rust_sdk_checks_signatures(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_sdk_checks_signatures(deps, last_unique_id, wasm).await
}

#[test]
#[timeout("3m")]
async fn the_ts_sdk_checks_signatures(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_ts")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_sdk_checks_signatures(deps, last_unique_id, wasm).await
}

#[test]
#[timeout("3m")]
async fn the_effect_sdk_checks_signatures(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_effect")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_sdk_checks_signatures(deps, last_unique_id, wasm).await
}

#[test]
#[timeout("3m")]
async fn the_go_sdk_checks_signatures(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_go")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_sdk_checks_signatures(deps, last_unique_id, wasm).await
}

#[test]
#[timeout("3m")]
async fn the_scala_sdk_checks_signatures(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_scala")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_sdk_checks_signatures(deps, last_unique_id, wasm).await
}

#[test]
#[timeout("3m")]
async fn the_moonbit_sdk_checks_signatures(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_moonbit")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_sdk_checks_signatures(deps, last_unique_id, wasm).await
}

#[test]
#[timeout("3m")]
async fn the_moonbit_sdk_checks_signatures_on_the_gc_backend(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_moonbit_gc")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    assert_sdk_checks_signatures(deps, last_unique_id, wasm).await
}

/// `verify-mac` needs `hold`, and does not accept `reveal` in its place. The two grants sit on
/// cards of their own, so the test can revoke `hold` alone while the guest keeps the handle.
#[test]
#[timeout("3m")]
async fn verify_mac_needs_hold_and_not_reveal(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture =
        HeldKeyFixture::start(deps, last_unique_id, wasm, AgentSecretOwner::Environment).await?;
    assert!(
        fixture.reveal().await?.is_err(),
        "the agent has no reveal permission"
    );
    assert_eq!(fixture.verify(FIRST_MAC).await?, Ok(true));

    fixture.install_reveal_card().await?;
    assert_eq!(
        fixture.reveal().await?,
        Ok(FIRST_KEY.to_string()),
        "the second card grants reveal"
    );
    fixture.revoke_hold().await?;

    assert_eq!(fixture.verify(FIRST_MAC).await?, refusal("HoldDenied"));
    assert_eq!(
        fixture.reveal().await?,
        Ok(FIRST_KEY.to_string()),
        "the agent still has reveal"
    );
    assert_eq!(
        fixture.recorded_results().await?,
        vec![
            Ok(verdict(AgentSecretRevision::INITIAL, true)),
            Err(SecretVerifyMacError::Refused(SecretEgressError::HoldDenied)),
        ]
    );
    Ok(())
}

/// A held handle checks with the current revision of the key.
#[test]
#[timeout("3m")]
async fn verify_mac_uses_the_current_key_after_a_rotation(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut fixture =
        HeldKeyFixture::start(deps, last_unique_id, wasm, AgentSecretOwner::Environment).await?;
    assert_eq!(fixture.verify(FIRST_MAC).await?, Ok(true));
    assert_eq!(fixture.verify(SECOND_MAC).await?, Ok(false));

    fixture.rotate(SECOND_KEY)?;

    assert_eq!(fixture.verify(SECOND_MAC).await?, Ok(true));
    assert_eq!(fixture.verify(FIRST_MAC).await?, Ok(false));
    let rotated = AgentSecretRevision::INITIAL.next()?;
    assert_eq!(
        fixture.recorded_results().await?,
        vec![
            Ok(verdict(AgentSecretRevision::INITIAL, true)),
            Ok(verdict(AgentSecretRevision::INITIAL, false)),
            Ok(verdict(rotated, true)),
            Ok(verdict(rotated, false)),
        ]
    );
    Ok(())
}

/// Replay returns the recorded verdict. A second check would give another one, because the key
/// rotated after the first.
#[test]
#[timeout("3m")]
async fn replay_returns_the_recorded_verdict_without_reading_the_key(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let mut fixture =
        HeldKeyFixture::start(deps, last_unique_id, wasm, AgentSecretOwner::Environment).await?;
    assert_eq!(fixture.verify(FIRST_MAC).await?, Ok(true));
    fixture.rotate(SECOND_KEY)?;
    let fixture = fixture.restart().await?;
    let owner_lookups = fixture.environments.environment_owner_calls();
    let revision_lookups = fixture.environments.agent_secret_revision_calls();

    assert_eq!(
        fixture.saved_results().await?,
        vec![Ok(true)],
        "replay restores the verdict of the first key"
    );
    let history = fixture
        .executor
        .get_oplog(&fixture.worker, OplogIndex::INITIAL)
        .await?;
    OplogShape::of(&history).assert_settled();
    assert_eq!(
        fixture.recorded_results().await?,
        vec![Ok(verdict(AgentSecretRevision::INITIAL, true))],
        "replay records no other check"
    );
    assert_eq!(
        fixture.environments.environment_owner_calls(),
        owner_lookups,
        "replay must not authorize the check again"
    );
    assert_eq!(
        fixture.environments.agent_secret_revision_calls(),
        revision_lookups,
        "replay must not ask the registry for the key"
    );

    assert_eq!(
        fixture.verify(FIRST_MAC).await?,
        Ok(false),
        "a live check after the restart uses the rotated key"
    );
    assert!(
        fixture.environments.environment_owner_calls() > owner_lookups,
        "a live check authorizes the key"
    );
    Ok(())
}

/// A key that an agent owns belongs to the `principal-secret` class, so `hold` on every
/// environment secret does not cover it.
#[test]
#[timeout("3m")]
async fn verify_mac_refuses_an_agent_owned_key(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let owner = AgentSecretOwner::Agent {
        agent_id: AgentId::from_parts(7, 1),
        fingerprint: AgentFingerprint(Uuid::new_v4()),
    };
    let fixture = HeldKeyFixture::start(deps, last_unique_id, wasm, owner).await?;

    assert_eq!(
        fixture.verify(FIRST_MAC).await?,
        refusal("UnsupportedOwner")
    );
    assert_eq!(
        fixture.recorded_results().await?,
        vec![Err(SecretVerifyMacError::Refused(
            SecretEgressError::UnsupportedOwner
        ))]
    );
    Ok(())
}

/// Tool and middleware guests of an agent that may hold the key are refused, and the refusal does
/// not resolve the agent's authority.
#[test]
#[timeout("3m")]
async fn verify_mac_refuses_tool_and_middleware_guests(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture =
        HeldKeyFixture::start(deps, last_unique_id, wasm, AgentSecretOwner::Environment).await?;
    assert_eq!(fixture.verify(FIRST_MAC).await?, Ok(true));

    let active = fixture
        .executor
        .active_agent(&fixture.worker)
        .await
        .expect("the verifying agent is active");
    let metadata =
        owner_component_metadata(&active, fixture.component.id, fixture.component.revision).await?;
    let executable = ExecutableTarget::new(fixture.component.id, fixture.component.revision);
    let tool = ToolName::try_from("verify-mac-probe").unwrap();
    let middleware = ToolMiddlewareName::try_from("verify-mac-probe").unwrap();
    let occurrences = [
        (
            AgentEntity::Tool(tool.clone()),
            ToolActivation::new(
                executable.clone(),
                "test:verify-mac-probe",
                fixture.agent.agent_type.clone(),
                tool,
                fixture.executor.context.account_id,
            )
            .filesystem(FilesystemCapability::Incapable)
            .build(),
        ),
        (
            AgentEntity::ToolMiddleware(middleware.clone()),
            middleware_activation(executable, middleware),
        ),
    ];
    for (entity, activation) in occurrences {
        let environments = fixture.environments.clone();
        let result = run_synchronous_entity_invocation(
            &active,
            metadata.clone(),
            &fixture.worker,
            &entity,
            Arc::new(activation),
            move |instance, store, caller| {
                Box::pin(async move {
                    let agent = store.data().parsed_agent_id().unwrap();
                    initialize_entity(instance, store, &agent, caller.clone()).await?;
                    let lookups = environments.environment_owner_calls();
                    let result = invoke_entity_method(
                        instance,
                        store,
                        &agent,
                        caller,
                        "verify_masked_mac",
                        data_value!(
                            masked(MESSAGE.as_bytes()),
                            masked(&hex::decode(FIRST_MAC).unwrap())
                        )
                        .value()
                        .clone(),
                    )
                    .await?;
                    assert_eq!(
                        environments.environment_owner_calls(),
                        lookups,
                        "an entity guest's check must not resolve the owner's authority"
                    );
                    Ok(result)
                })
            },
        )
        .await?;
        let AgentInvocationResult::AgentMethod { output } = result else {
            panic!("entity guest did not return a method result: {result:?}");
        };
        assert_eq!(
            Result::<bool, String>::from_value(&output)?,
            refusal("UnsupportedInvocation"),
            "{entity:?}"
        );
    }

    // An entity invocation leaves its last entries buffered.
    fixture
        .executor
        .commit_oplog(&fixture.worker.agent_id)
        .await?;
    let refused = || {
        Err(SecretVerifyMacError::Refused(
            SecretEgressError::UnsupportedInvocation,
        ))
    };
    assert_eq!(
        fixture.recorded_results().await?,
        vec![
            Ok(verdict(AgentSecretRevision::INITIAL, true)),
            refused(),
            refused(),
        ]
    );
    Ok(())
}

/// The oplog names the key by path and revision, and holds neither the key, the message nor the
/// MAC. The guest gets the message and the MAC masked, so the recorded arguments do not hold them
/// either.
#[test]
#[timeout("3m")]
async fn the_oplog_of_a_check_holds_only_the_verdict(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] wasm: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let fixture =
        HeldKeyFixture::start(deps, last_unique_id, wasm, AgentSecretOwner::Environment).await?;
    assert_eq!(fixture.verify(FIRST_MAC).await?, Ok(true));

    let public = fixture
        .executor
        .get_oplog(&fixture.worker, OplogIndex::INITIAL)
        .await?;
    assert_eq!(public.starts_of(SECRETS_VERIFY_MAC).len(), 1);
    assert_eq!(
        fixture.recorded_results().await?,
        vec![Ok(verdict(AgentSecretRevision::INITIAL, true))]
    );

    let mut records = vec![serde_json::to_vec(&public)?];
    for entry in fixture
        .executor
        .stored_oplog(&fixture.worker.agent_id)
        .await
    {
        records.push(serialize(&entry).map_err(anyhow::Error::msg)?);
        records.push(format!("{entry:?}").into_bytes());
    }
    for (what, value) in [
        ("key", FIRST_KEY.as_bytes().to_vec()),
        ("message", MESSAGE.as_bytes().to_vec()),
        ("MAC", hex::decode(FIRST_MAC).unwrap()),
    ] {
        for form in [
            value.clone(),
            hex::encode(&value).into_bytes(),
            BASE64_STANDARD.encode(&value).into_bytes(),
            format!("{value:?}").into_bytes(),
            serde_json::to_vec(&value)?,
        ] {
            assert!(
                !records
                    .iter()
                    .any(|record| record.windows(form.len()).any(|window| window == form)),
                "no oplog entry may hold the {what} as {:?}",
                String::from_utf8_lossy(&form)
            );
        }
    }
    Ok(())
}
