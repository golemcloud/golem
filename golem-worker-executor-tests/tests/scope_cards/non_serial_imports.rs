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

//! The permission-card imports of a `serial = false` agent. The `SharedTally` agent of the
//! `agent_sdk_rust` component runs one import beside a sibling task while the test holds the
//! `End` of the import's terminal durable call. A sibling invocation must progress meanwhile,
//! and the call must keep exactly one `Start`, one `End` and one guest completion marker
//! across a restart, a lost `End` and a dropped guest future.

use super::*;
use golem_api_grpc::proto::golem::worker::AgentInvocationMode;
use golem_common::model::oplog::public_oplog_entry::StartParams;
use golem_worker_executor_test_utils::{
    EmulatedWorkerService, ReplayAdmissionGateHandle, ReplayAdmissionStage, WorkerServiceOptions,
};
use test_r::{test, timeout};

const SELF_WALLET: &str = "golem::permissions::wallet::self-wallet";
const SELF_VERSION: &str = "golem::permissions::wallet::self-version";
const INSPECT_DECISION: &str = "golem::permissions::inspect::inspect-card-decision";
const DERIVE_DECISION: &str = "golem::permissions::derive::derive-decision";
const DERIVE_FROM_WALLET_DECISION: &str = "golem::permissions::derive::derive-from-wallet-decision";
const DERIVE_SCOPE_DECISION: &str = "golem::permissions::derive::derive-scope-decision";
const DERIVE_PERSIST: &str = "golem::permissions::derive::persist-derived-card";
const REVOKE_PERSIST: &str = "golem::permissions::revoke::persist-revoked-cards";
const INSTALL_DECISION: &str = "golem::permissions::wallet::install-card-decision";
const INSTALL_TRANSFER: &str = "golem::permissions::wallet::install-card-transfer";
const WALL_CLOCK_NOW: &str = "wall_clock::now";
const INVOKE_AND_AWAIT: &str = "golem::rpc::wasm-rpc::invoke_and_await";

const AGENT_TYPE: &str = "SharedTally";
/// Runs one permission import beside a sibling task; its arguments are an optional release
/// promise that drops the import, and the import's name.
const METHOD: &str = "permission_import_with_progress";
/// Derives a scope card from the wallet card, lends it in an `invoke-and-await` call and then
/// uses it as a `derive-scope` parent.
const DERIVE_SCOPE_REVOKED: &str = "derive-scope-revoked";
const SIBLING_TASK_PROGRESSED: &str = "permission import sibling task progressed\n";
const IMPORT_FUTURE_DROPPED: &str = "permission import future dropped\n";
/// What the sibling invocation adds to the tally, and so the total after it.
const SIBLING_ADDITION: u64 = 17;
const NO_CHECK_AT_RELEASE: &str =
    "the call checked its cards before its End; releasing the End checks nothing";

macro_rules! permission_import_test {
    ($name:ident, $scenario:ident, $import:ident) => {
        #[test]
        #[timeout("180s")]
        async fn $name(
            last_unique_id: &LastUniqueId,
            deps: &WorkerExecutorTestDependencies,
            #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
            _tracing: &Tracing,
        ) -> anyhow::Result<()> {
            let deps = Deps {
                last_unique_id,
                deps,
                guest,
            };
            $scenario(Import::$import, &deps).await
        }
    };
}

permission_import_test!(card_id_import_live, live, CardId);
permission_import_test!(card_id_import_pending_restart, pending_restart, CardId);
permission_import_test!(card_id_import_completed_restart, completed_restart, CardId);
permission_import_test!(card_id_import_dropped, dropped, CardId);
permission_import_test!(card_id_import_lost_end, lost_end, CardId);

permission_import_test!(inspect_allowed_import_live, live, InspectAllowed);
permission_import_test!(
    inspect_allowed_import_pending_restart,
    pending_restart,
    InspectAllowed
);
permission_import_test!(
    inspect_allowed_import_completed_restart,
    completed_restart,
    InspectAllowed
);
permission_import_test!(inspect_allowed_import_dropped, dropped, InspectAllowed);
permission_import_test!(
    inspect_allowed_import_lost_liveness_end,
    lost_end,
    InspectAllowed
);

permission_import_test!(
    inspect_allowed_decision_pending_restart,
    pending_restart,
    InspectAllowedDecision
);
permission_import_test!(
    inspect_allowed_decision_lost_end,
    lost_end,
    InspectAllowedDecision
);

permission_import_test!(inspect_denied_import_live, live, InspectDenied);
permission_import_test!(
    inspect_denied_import_pending_restart,
    pending_restart,
    InspectDenied
);
permission_import_test!(
    inspect_denied_import_completed_restart,
    completed_restart,
    InspectDenied
);
permission_import_test!(inspect_denied_import_dropped, dropped, InspectDenied);
permission_import_test!(inspect_denied_import_lost_end, lost_end, InspectDenied);

permission_import_test!(self_wallet_import_live, live, SelfWallet);
permission_import_test!(
    self_wallet_import_pending_restart,
    pending_restart,
    SelfWallet
);
permission_import_test!(
    self_wallet_import_completed_restart,
    completed_restart,
    SelfWallet
);
permission_import_test!(self_wallet_import_dropped, dropped, SelfWallet);
permission_import_test!(self_wallet_import_lost_end, lost_end, SelfWallet);

permission_import_test!(self_version_import_live, live, SelfVersion);
permission_import_test!(
    self_version_import_pending_restart,
    pending_restart,
    SelfVersion
);
permission_import_test!(
    self_version_import_completed_restart,
    completed_restart,
    SelfVersion
);
permission_import_test!(self_version_import_dropped, dropped, SelfVersion);
permission_import_test!(self_version_import_lost_end, lost_end, SelfVersion);

permission_import_test!(derive_import_live, live, Derive);
permission_import_test!(derive_import_pending_restart, pending_restart, Derive);
permission_import_test!(derive_import_completed_restart, completed_restart, Derive);
permission_import_test!(derive_import_dropped, dropped, Derive);
permission_import_test!(derive_import_lost_end, lost_end, Derive);

permission_import_test!(
    derive_decision_pending_restart,
    pending_restart,
    DeriveDecision
);
permission_import_test!(derive_decision_lost_end, lost_end, DeriveDecision);

permission_import_test!(derive_from_wallet_import_live, live, DeriveFromWallet);
permission_import_test!(
    derive_from_wallet_import_pending_restart,
    pending_restart,
    DeriveFromWallet
);
permission_import_test!(
    derive_from_wallet_import_completed_restart,
    completed_restart,
    DeriveFromWallet
);
permission_import_test!(derive_from_wallet_import_dropped, dropped, DeriveFromWallet);
permission_import_test!(
    derive_from_wallet_import_lost_end,
    lost_end,
    DeriveFromWallet
);

permission_import_test!(derive_scope_import_live, live, DeriveScope);
permission_import_test!(
    derive_scope_import_pending_restart,
    pending_restart,
    DeriveScope
);
permission_import_test!(
    derive_scope_import_completed_restart,
    completed_restart,
    DeriveScope
);
permission_import_test!(derive_scope_import_dropped, dropped, DeriveScope);
permission_import_test!(derive_scope_import_lost_end, lost_end, DeriveScope);

permission_import_test!(revoke_import_live, live, Revoke);
permission_import_test!(revoke_import_pending_restart, pending_restart, Revoke);
permission_import_test!(revoke_import_completed_restart, completed_restart, Revoke);
permission_import_test!(revoke_import_dropped, dropped, Revoke);
permission_import_test!(revoke_import_lost_end, lost_end, Revoke);

permission_import_test!(install_import_live, live, Install);
permission_import_test!(install_import_pending_restart, pending_restart, Install);
permission_import_test!(install_import_completed_restart, completed_restart, Install);
permission_import_test!(install_import_dropped, dropped, Install);
permission_import_test!(install_import_lost_end, lost_end, Install);

permission_import_test!(
    install_decision_pending_restart,
    pending_restart,
    InstallDecision
);
permission_import_test!(install_decision_lost_end, lost_end, InstallDecision);

permission_import_test!(install_wallet_card_import_live, live, InstallWallet);
permission_import_test!(install_wallet_card_import_lost_end, lost_end, InstallWallet);

permission_import_test!(scope_card_lend_allowed_live, live, Lend);
permission_import_test!(
    scope_card_lend_allowed_pending_restart,
    pending_restart,
    Lend
);
permission_import_test!(
    scope_card_lend_allowed_completed_restart,
    completed_restart,
    Lend
);
permission_import_test!(scope_card_lend_allowed_dropped, dropped, Lend);
permission_import_test!(scope_card_lend_allowed_lost_end, lost_end, Lend);

permission_import_test!(scope_card_lend_denied_live, live, LendDenied);
permission_import_test!(
    scope_card_lend_denied_pending_restart,
    pending_restart,
    LendDenied
);
permission_import_test!(
    scope_card_lend_denied_completed_restart,
    completed_restart,
    LendDenied
);
permission_import_test!(scope_card_lend_denied_dropped, dropped, LendDenied);
permission_import_test!(scope_card_lend_denied_lost_end, lost_end, LendDenied);

/// The test dependencies of every test of this file.
struct Deps<'a> {
    last_unique_id: &'a LastUniqueId,
    deps: &'a WorkerExecutorTestDependencies,
    guest: &'a PrecompiledComponent,
}

/// When the test restarts the executor, and what happens to the held `End`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    /// The test releases the `End` without a restart.
    Live,
    /// The test restarts while the `End` is held, then releases it.
    PendingRestart,
    /// The import completes, and a restart replays it.
    CompletedRestart,
    /// The guest drops the import's future while the `End` is held, and a restart replays it.
    Dropped,
    /// The held `End` is lost, and the restart repairs the call.
    LostEnd,
}

impl Scenario {
    fn loses_the_end(self) -> bool {
        self == Self::LostEnd
    }

    fn drops_the_import(self) -> bool {
        self == Self::Dropped
    }
}

/// A permission import that [`METHOD`] runs, with the `End` that the test holds.
#[derive(Clone, Copy)]
enum Import {
    /// `card-id` of a wallet card, holding its liveness check.
    CardId,
    /// `inspect` of a card the agent may inspect, holding the liveness check.
    InspectAllowed,
    /// `inspect` of a card the agent may inspect, holding the decision.
    InspectAllowedDecision,
    /// `inspect` without an inspect grant, holding the decision that refuses it.
    InspectDenied,
    SelfWallet,
    SelfVersion,
    /// `derive` from a wallet card, holding the persistence of the derived card.
    Derive,
    /// `derive` from a wallet card, holding the decision.
    DeriveDecision,
    /// `derive-from-wallet`, holding the persistence of the derived card.
    DeriveFromWallet,
    /// `derive-scope`, holding the liveness check of its parent.
    DeriveScope,
    /// `revoke` of a derived card, holding the persistence of the revocation.
    Revoke,
    /// `install` of a derived card on the agent itself, holding the transfer.
    Install,
    /// `install` of a derived card on the agent itself, holding the decision.
    InstallDecision,
    /// `install` of a concrete wallet card on the agent itself, holding the transfer.
    InstallWallet,
    /// An `invoke-and-await` call that lends a scope card, holding the call.
    Lend,
    /// An `invoke-and-await` call whose lend is refused because the scope card's root was
    /// revoked, holding the call.
    LendDenied,
}

/// What a test of one [`Import`] sets up, holds and expects.
struct ImportSpec {
    /// The import argument of [`METHOD`].
    guest_import: &'static str,
    setup: TallySetup,
    /// The host function whose `End` the test holds.
    held: HostFunctionName,
    held_name: &'static str,
    /// The calls recorded when the held `End` is reached.
    admitted: &'static [Calls],
    /// The calls of the settled history.
    calls: &'static [Calls],
    /// Functions of which each single call ends before the call of the next one starts.
    in_order: &'static [&'static str],
    /// The decision that the `Start` of a lending `invoke-and-await` call records.
    lend: Option<LendDecision>,
    result: ImportResult,
    /// The cards that the import derives, and so persists and audits.
    derivations: usize,
    /// The revocations that the import makes at the card service.
    revocations: usize,
    /// The import revokes cards with a `CardRevokedCascade`.
    cascades: bool,
}

impl Import {
    fn spec(self) -> ImportSpec {
        match self {
            Self::CardId => ImportSpec {
                guest_import: "card-id",
                setup: TallySetup::NO_GRANTS,
                held: HostFunctionName::GolemPermissionsCardLiveness,
                held_name: CARD_LIVENESS_FUNCTION,
                admitted: const { &[delivered(SELF_WALLET)] },
                calls: const {
                    &[
                        delivered(SELF_WALLET),
                        completes_the_import(CARD_LIVENESS_FUNCTION),
                        absent(INSPECT_DECISION),
                    ]
                },
                in_order: &[],
                lend: None,
                result: ImportResult::Exact("id"),
                derivations: 0,
                revocations: 0,
                cascades: false,
            },
            Self::InspectAllowed => ImportSpec {
                held: HostFunctionName::GolemPermissionsCardLiveness,
                held_name: CARD_LIVENESS_FUNCTION,
                admitted: const { &[delivered(SELF_WALLET), unmarked(INSPECT_DECISION)] },
                ..Self::InspectAllowedDecision.spec()
            },
            Self::InspectAllowedDecision => ImportSpec {
                guest_import: "inspect",
                setup: TallySetup::granting(&["inspect"]),
                held: HostFunctionName::GolemPermissionsInspectDecision,
                held_name: INSPECT_DECISION,
                admitted: const { &[] },
                calls: const {
                    &[
                        delivered(SELF_WALLET),
                        unmarked(INSPECT_DECISION),
                        completes_the_import(CARD_LIVENESS_FUNCTION),
                    ]
                },
                in_order: &[INSPECT_DECISION, CARD_LIVENESS_FUNCTION],
                lend: None,
                result: ImportResult::Granted,
                derivations: 0,
                revocations: 0,
                cascades: false,
            },
            Self::InspectDenied => ImportSpec {
                guest_import: "inspect",
                setup: TallySetup::NO_GRANTS,
                held: HostFunctionName::GolemPermissionsInspectDecision,
                held_name: INSPECT_DECISION,
                admitted: const { &[] },
                calls: const {
                    &[
                        delivered(SELF_WALLET),
                        completes_the_import(INSPECT_DECISION),
                        absent(CARD_LIVENESS_FUNCTION),
                    ]
                },
                in_order: &[],
                lend: None,
                result: ImportResult::Exact("not-permitted"),
                derivations: 0,
                revocations: 0,
                cascades: false,
            },
            Self::SelfWallet => ImportSpec {
                guest_import: "self-wallet",
                setup: TallySetup::NO_GRANTS,
                held: HostFunctionName::GolemPermissionsSelfWallet,
                held_name: SELF_WALLET,
                admitted: const { &[] },
                calls: const {
                    &[
                        completes_the_import(SELF_WALLET),
                        absent(CARD_LIVENESS_FUNCTION),
                    ]
                },
                in_order: &[],
                lend: None,
                result: ImportResult::Exact("template"),
                derivations: 0,
                revocations: 0,
                cascades: false,
            },
            Self::SelfVersion => ImportSpec {
                guest_import: "self-version",
                setup: TallySetup::NO_GRANTS,
                held: HostFunctionName::GolemPermissionsSelfVersion,
                held_name: SELF_VERSION,
                admitted: const { &[] },
                calls: const { &[completes_the_import(SELF_VERSION), absent(SELF_WALLET)] },
                in_order: &[],
                lend: None,
                result: ImportResult::Version,
                derivations: 0,
                revocations: 0,
                cascades: false,
            },
            Self::Derive => ImportSpec {
                held: HostFunctionName::GolemPermissionsDerivePersist,
                held_name: DERIVE_PERSIST,
                admitted: const {
                    &[
                        delivered(SELF_WALLET),
                        unmarked(DERIVE_DECISION),
                        unmarked(CARD_LIVENESS_FUNCTION),
                    ]
                },
                ..Self::DeriveDecision.spec()
            },
            Self::DeriveDecision => ImportSpec {
                guest_import: "derive",
                setup: TallySetup::granting(&["derive"]),
                held: HostFunctionName::GolemPermissionsDeriveDecision,
                held_name: DERIVE_DECISION,
                admitted: const { &[delivered(SELF_WALLET)] },
                calls: const {
                    &[
                        delivered(SELF_WALLET),
                        unmarked(DERIVE_DECISION),
                        unmarked(CARD_LIVENESS_FUNCTION),
                        completes_the_import(DERIVE_PERSIST),
                    ]
                },
                in_order: &[DERIVE_DECISION, CARD_LIVENESS_FUNCTION, DERIVE_PERSIST],
                lend: None,
                result: ImportResult::Exact("derived concrete"),
                derivations: 1,
                revocations: 0,
                cascades: false,
            },
            Self::DeriveFromWallet => ImportSpec {
                guest_import: "derive-from-wallet",
                setup: TallySetup::granting(&["derive"]),
                held: HostFunctionName::GolemPermissionsDerivePersist,
                held_name: DERIVE_PERSIST,
                admitted: const { &[] },
                calls: const {
                    &[
                        unmarked(DERIVE_FROM_WALLET_DECISION),
                        completes_the_import(DERIVE_PERSIST),
                    ]
                },
                in_order: &[DERIVE_FROM_WALLET_DECISION, DERIVE_PERSIST],
                lend: None,
                result: ImportResult::Exact("derived concrete"),
                derivations: 1,
                revocations: 0,
                cascades: false,
            },
            Self::DeriveScope => ImportSpec {
                guest_import: "derive-scope",
                setup: TallySetup::granting(&["derive"]),
                held: HostFunctionName::GolemPermissionsCardLiveness,
                held_name: CARD_LIVENESS_FUNCTION,
                admitted: const { &[delivered(SELF_WALLET), unmarked(DERIVE_SCOPE_DECISION)] },
                calls: const {
                    &[
                        delivered(SELF_WALLET),
                        unmarked(DERIVE_SCOPE_DECISION),
                        completes_the_import(CARD_LIVENESS_FUNCTION),
                        absent(DERIVE_PERSIST),
                    ]
                },
                in_order: &[DERIVE_SCOPE_DECISION, CARD_LIVENESS_FUNCTION],
                lend: None,
                result: ImportResult::Exact("scope"),
                derivations: 0,
                revocations: 0,
                cascades: false,
            },
            Self::Revoke => ImportSpec {
                guest_import: "revoke",
                setup: TallySetup::granting(&["derive", "revoke"]),
                held: HostFunctionName::GolemPermissionsRevokePersist,
                held_name: REVOKE_PERSIST,
                admitted: const {
                    &[
                        unmarked(DERIVE_FROM_WALLET_DECISION),
                        delivered(DERIVE_PERSIST),
                    ]
                },
                calls: const {
                    &[
                        unmarked(DERIVE_FROM_WALLET_DECISION),
                        delivered(DERIVE_PERSIST),
                        completes_the_import(REVOKE_PERSIST),
                    ]
                },
                in_order: &[DERIVE_PERSIST, REVOKE_PERSIST],
                lend: None,
                result: ImportResult::Revoked,
                derivations: 1,
                revocations: 1,
                cascades: true,
            },
            Self::Install => ImportSpec {
                held: HostFunctionName::GolemPermissionsInstallTransfer,
                held_name: INSTALL_TRANSFER,
                admitted: const {
                    &[
                        unmarked(DERIVE_FROM_WALLET_DECISION),
                        delivered(DERIVE_PERSIST),
                        unmarked(CARD_LIVENESS_FUNCTION),
                        unmarked(INSTALL_DECISION),
                    ]
                },
                ..Self::InstallDecision.spec()
            },
            Self::InstallDecision => ImportSpec {
                guest_import: "install",
                setup: TallySetup::granting(&["derive", "install"]).installing(),
                held: HostFunctionName::GolemPermissionsInstallDecision,
                held_name: INSTALL_DECISION,
                admitted: const {
                    &[
                        unmarked(DERIVE_FROM_WALLET_DECISION),
                        delivered(DERIVE_PERSIST),
                        unmarked(CARD_LIVENESS_FUNCTION),
                    ]
                },
                calls: const {
                    &[
                        unmarked(DERIVE_FROM_WALLET_DECISION),
                        delivered(DERIVE_PERSIST),
                        unmarked(CARD_LIVENESS_FUNCTION),
                        unmarked(INSTALL_DECISION),
                        completes_the_import(INSTALL_TRANSFER),
                    ]
                },
                in_order: &[
                    DERIVE_PERSIST,
                    CARD_LIVENESS_FUNCTION,
                    INSTALL_DECISION,
                    INSTALL_TRANSFER,
                ],
                lend: None,
                result: ImportResult::Exact("installed"),
                derivations: 1,
                revocations: 0,
                cascades: false,
            },
            Self::InstallWallet => ImportSpec {
                guest_import: "install-wallet",
                setup: TallySetup::granting(&["install"])
                    .with_wallet_card()
                    .installing(),
                held: HostFunctionName::GolemPermissionsInstallTransfer,
                held_name: INSTALL_TRANSFER,
                admitted: const {
                    &[
                        delivered(SELF_WALLET),
                        unmarked(CARD_LIVENESS_FUNCTION),
                        unmarked(INSTALL_DECISION),
                    ]
                },
                calls: const {
                    &[
                        delivered(SELF_WALLET),
                        unmarked(CARD_LIVENESS_FUNCTION),
                        unmarked(INSTALL_DECISION),
                        completes_the_import(INSTALL_TRANSFER),
                        absent(DERIVE_PERSIST),
                    ]
                },
                in_order: &[
                    SELF_WALLET,
                    CARD_LIVENESS_FUNCTION,
                    INSTALL_DECISION,
                    INSTALL_TRANSFER,
                ],
                lend: None,
                result: ImportResult::Exact("installed"),
                derivations: 0,
                revocations: 0,
                cascades: false,
            },
            Self::Lend => ImportSpec {
                guest_import: "lend",
                setup: TallySetup::granting(&["derive"]),
                held: HostFunctionName::GolemRpcWasmRpcInvokeAndAwaitResult,
                held_name: INVOKE_AND_AWAIT,
                admitted: const { &[unmarked(DERIVE_SCOPE_DECISION)] },
                calls: const {
                    &[
                        delivered(SELF_WALLET),
                        unmarked(DERIVE_SCOPE_DECISION),
                        delivered(CARD_LIVENESS_FUNCTION),
                        completes_the_import(INVOKE_AND_AWAIT),
                    ]
                },
                in_order: &[DERIVE_SCOPE_DECISION, INVOKE_AND_AWAIT],
                lend: Some(LendDecision::Allowed),
                result: ImportResult::Exact("lent"),
                derivations: 0,
                revocations: 0,
                cascades: false,
            },
            Self::LendDenied => ImportSpec {
                guest_import: "lend-denied",
                setup: TallySetup::granting(&["derive", "revoke"]).with_wallet_card(),
                calls: const {
                    &[
                        delivered(SELF_WALLET),
                        unmarked(DERIVE_SCOPE_DECISION),
                        delivered(CARD_LIVENESS_FUNCTION),
                        delivered(REVOKE_PERSIST),
                        completes_the_import(INVOKE_AND_AWAIT),
                    ]
                },
                lend: Some(LendDecision::Denied),
                result: ImportResult::Exact("denied"),
                revocations: 1,
                ..Self::Lend.spec()
            },
        }
    }
}

/// The result that the import returns when the guest does not drop it.
#[derive(Clone, Copy)]
enum ImportResult {
    Exact(&'static str),
    /// `granted <n>`, where `n` is the number of grants of the agent's initial card.
    Granted,
    /// `<hash length> <generation>` of the agent's component version.
    Version,
    /// `revoked 1`, or, after the repair of a lost `End`, the guest's rendering of
    /// `CardRevoked`: the repair finds the card already revoked.
    Revoked,
}

impl ImportResult {
    fn assert_matches(
        self,
        result: &str,
        scenario: Scenario,
        initial_grants: usize,
    ) -> anyhow::Result<()> {
        match self {
            Self::Exact(expected) => assert_eq!(result, expected),
            Self::Granted => assert_eq!(result, format!("granted {initial_grants}")),
            Self::Version => {
                let (hash_len, generation) = result
                    .split_once(' ')
                    .expect("the version result has two fields");
                assert_eq!(hash_len, "32");
                generation.parse::<u64>()?;
            }
            Self::Revoked if scenario.loses_the_end() => {
                assert!(result.starts_with("CardRevoked("), "{result}")
            }
            Self::Revoked => assert_eq!(result, "revoked 1"),
        }
        Ok(())
    }
}

/// The decision that the `Start` of a lending `invoke-and-await` call records.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LendDecision {
    Allowed,
    Denied,
}

/// The calls of one host function in a history: how many there are, and the completion marker
/// that the last one carries. Each call has one `End` and no cancellation.
#[derive(Clone, Copy)]
struct Calls {
    function: &'static str,
    count: usize,
    marker: Marker,
}

/// The completion marker of the last call of a [`Calls`]. Earlier calls carry none.
#[derive(Clone, Copy)]
enum Marker {
    /// The call settles inside its import without a marker.
    None,
    /// The guest receives the call's completion.
    Delivered,
    /// The call completes the import: its completion is delivered, or discarded when the guest
    /// dropped the import.
    OfTheImport,
}

const fn absent(function: &'static str) -> Calls {
    Calls {
        function,
        count: 0,
        marker: Marker::None,
    }
}

const fn unmarked(function: &'static str) -> Calls {
    Calls {
        function,
        count: 1,
        marker: Marker::None,
    }
}

const fn delivered(function: &'static str) -> Calls {
    Calls {
        function,
        count: 1,
        marker: Marker::Delivered,
    }
}

const fn completes_the_import(function: &'static str) -> Calls {
    Calls {
        function,
        count: 1,
        marker: Marker::OfTheImport,
    }
}

/// The card grants and services of the `SharedTally` agent of one test.
#[derive(Clone, Copy)]
struct TallySetup {
    /// The card verbs that the agent's initial card grants on every card.
    card_verbs: &'static [&'static str],
    /// Queues a concrete wallet card that grants a config read.
    wallet_card: bool,
    /// Starts an [`EmulatedWorkerService`] that delivers the card transfers of an install.
    installs: bool,
}

impl TallySetup {
    const NO_GRANTS: Self = Self::granting(&[]);

    const fn granting(card_verbs: &'static [&'static str]) -> Self {
        Self {
            card_verbs,
            wallet_card: false,
            installs: false,
        }
    }

    const fn with_wallet_card(self) -> Self {
        Self {
            wallet_card: true,
            ..self
        }
    }

    const fn installing(self) -> Self {
        Self {
            installs: true,
            ..self
        }
    }
}

/// The setup of the tests that derive a scope card from a wallet card and revoke its root.
const DERIVING_FROM_WALLET: TallySetup = TallySetup::granting(&["derive"]).with_wallet_card();

/// The card-service writes that a test counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CardWrites {
    created: usize,
    revoked: usize,
    stored: usize,
}

/// A `SharedTally` agent, its executor, and the card service that the test observes.
struct SharedTally {
    authority: Arc<ScopeCardAuthority>,
    executor: TestWorkerExecutor,
    component: ComponentDto,
    agent: ParsedAgentKey,
    worker: OwnedAgentId,
    /// The number of grants of the agent's initial card.
    initial_grants: usize,
    /// The concrete card queued in the agent's wallet.
    wallet_card: Option<CardId>,
    /// The executor holds the overrides it started with, so the service stays reachable across
    /// restarts while this field keeps it alive.
    _worker_service: Option<EmulatedWorkerService>,
}

/// A [`METHOD`] invocation scheduled with a fixed idempotency key.
struct ScheduledCall {
    key: IdempotencyKey,
    args: TypedSchemaValue,
}

/// A matrix import whose held `End` the test has not released yet.
struct HeldImport {
    call: ScheduledCall,
    release: Option<oneshot::Sender<()>>,
    writes_before: CardWrites,
}

/// The held call as the oplog recorded it when its `End` was reached.
struct AdmittedCall {
    method_start: OplogIndex,
    held_start: PublicOplogEntryWithIndex,
}

/// The settled history of a completed import, and the calls whose replay must repeat nothing.
struct CompletedImport {
    history: Vec<PublicOplogEntryWithIndex>,
    recorded: Vec<PublicOplogEntryWithIndex>,
}

impl SharedTally {
    async fn start(deps: &Deps<'_>, setup: TallySetup) -> anyhow::Result<Self> {
        let worker_service = if setup.installs {
            Some(EmulatedWorkerService::start(WorkerServiceOptions::default()).await?)
        } else {
            None
        };
        let ScopeCardTest {
            context,
            authority,
            executor,
        } = ScopeCardTest::start_with(
            deps.deps,
            TestContext::new(deps.last_unique_id),
            |overrides| {
                let overrides = overrides.with_agent_sockets();
                match &worker_service {
                    Some(worker_service) => overrides.with_worker_service(worker_service),
                    None => overrides,
                }
            },
        )
        .await?;
        let component = executor
            .component_dep(&context.default_environment_id, deps.guest)
            .unique();
        let component = if setup.card_verbs.is_empty() {
            component
        } else {
            component.grant(AGENT_TYPE, card_grants(setup.card_verbs))
        }
        .store()
        .await?;
        let initial_grants = component
            .metadata
            .agent_type_provision_configs
            .get(&AgentTypeName(AGENT_TYPE.to_string()))
            .expect("SharedTally has a provision config")
            .initial_permissions
            .lower_positive
            .len();
        let agent = agent_key!(AGENT_TYPE, context.redis_prefix());
        let (_, worker) = start_card_agent(&executor, &authority, &component, &agent).await?;
        let wallet_card = if setup.wallet_card {
            let card = config_read_card();
            let card_id = card.card_id();
            authority.add_card(card.clone());
            executor.queue_card_install(&worker.agent_id, card).await?;
            Some(card_id)
        } else {
            None
        };
        Ok(Self {
            authority,
            executor,
            component,
            agent,
            worker,
            initial_grants,
            wallet_card,
            _worker_service: worker_service,
        })
    }

    fn wallet_card(&self) -> CardId {
        self.wallet_card.expect("the setup queues a wallet card")
    }

    fn card_writes(&self) -> CardWrites {
        CardWrites {
            created: self.authority.create_card_count(),
            revoked: self.authority.revoke_card_count(),
            stored: self.authority.stored_card_count(),
        }
    }

    async fn restart(mut self) -> anyhow::Result<Self> {
        self.executor = self.executor.restart(Teardown::Drop).await?;
        Ok(self)
    }

    async fn wait_until_idle(&self) -> anyhow::Result<()> {
        self.executor
            .wait_for_status(&self.worker, AgentStatus::Idle, SETTLE_TIMEOUT)
            .await?;
        Ok(())
    }

    async fn history(&self) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        self.executor
            .get_oplog(&self.worker, OplogIndex::INITIAL)
            .await
    }

    /// The history once the agent is idle; every call in it is settled.
    async fn settled_history(&self) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        self.wait_until_idle().await?;
        let history = self.history().await?;
        OplogShape::of(&history).assert_settled();
        Ok(history)
    }

    async fn read_total(&self) -> anyhow::Result<u64> {
        self.executor
            .invoke_and_await_agent_by_id(
                &self.component,
                &self.worker,
                None,
                "read_total",
                data_value!(),
            )
            .await?
            .into_typed::<u64>()
    }

    /// The stdout of the agent from now on.
    async fn output(&self) -> anyhow::Result<impl WorkerLogEventStream> {
        self.executor
            .make_worker_log_event_stream(&self.worker)
            .await
    }

    /// Schedules [`METHOD`] with the import `import`, which `cancel` drops when it completes.
    async fn schedule(
        &self,
        cancel: Option<PromiseId>,
        import: &str,
    ) -> anyhow::Result<ScheduledCall> {
        let key = IdempotencyKey::fresh();
        let args = data_value!(cancel, import.to_string());
        let invocation = self
            .executor
            .invocation(&self.component, METHOD)
            .on_agent(&self.worker)
            .with_component_id()
            .input(args.clone())?
            .idempotency_key(&key)
            .with_request_key()
            .mode(AgentInvocationMode::Schedule)
            .build()?;
        self.executor.invoke_agent_session(invocation).await?;
        Ok(ScheduledCall { key, args })
    }

    /// The result of `call`, which a dropped import gives as `None`.
    async fn result_of(&self, call: &ScheduledCall, what: &str) -> anyhow::Result<Option<String>> {
        within(
            GATE_TIMEOUT,
            what,
            self.executor.invoke_and_await_agent_by_id(
                &self.component,
                &self.worker,
                Some(&call.key),
                METHOD,
                call.args.clone(),
            ),
        )
        .await??
        .into_typed()
    }

    /// A sibling invocation runs to its result while the held call waits.
    async fn assert_sibling_progresses(&self, what: &str) -> anyhow::Result<()> {
        let total = within(
            GATE_TIMEOUT,
            what,
            self.executor.invoke_and_await_agent_by_id(
                &self.component,
                &self.worker,
                None,
                "add_when_released",
                data_value!(Option::<PromiseId>::None, SIBLING_ADDITION),
            ),
        )
        .await??
        .into_typed::<u64>()?;
        assert_eq!(total, SIBLING_ADDITION);
        Ok(())
    }

    /// Queues the revocation of `root`, which the card-event boundary of a sibling invocation
    /// applies while the call is held. Returns the history with the revocation.
    async fn revoke_at_sibling_boundary(
        &self,
        root: CardId,
        what: &str,
    ) -> anyhow::Result<Vec<PublicOplogEntryWithIndex>> {
        self.executor
            .queue_card_revocation(&self.worker.agent_id, root)
            .await?;
        self.assert_sibling_progresses(what).await?;
        self.executor.commit_oplog(&self.worker.agent_id).await?;
        let revoked = self.history().await?;
        assert!(
            cascade_index(&revoked, root).is_some(),
            "the sibling boundary must apply the revocation:\n{}",
            revoked.describe()
        );
        Ok(revoked)
    }

    /// Restarts the executor and replays `call`, which must return `live_result` again.
    /// Returns the restarted agent and its settled history.
    async fn restart_and_replay(
        self,
        call: &ScheduledCall,
        live_result: &Option<String>,
        what: &str,
    ) -> anyhow::Result<(Self, Vec<PublicOplogEntryWithIndex>)> {
        let tally = self.restart().await?;
        let total = within(SETTLE_TIMEOUT, "the agent recovers", tally.read_total()).await??;
        assert_eq!(total, SIBLING_ADDITION, "{what}");
        let replayed = tally.result_of(call, "the replayed result").await?;
        assert_eq!(&replayed, live_result);
        let history = tally.settled_history().await?;
        Ok((tally, history))
    }

    /// Restarts the executor before the import runs. The replay-to-live boundary of a recovery
    /// may check the agent's cards: the returned count of those checks lets the restart after
    /// the import show that replay of the completed import adds no check of its own.
    async fn measure_recovery_checks(self) -> anyhow::Result<(Self, usize)> {
        if self.wallet_card.is_some() {
            // The queued wallet card arrives at the next card-event boundary, which checks it at
            // the card service. It must arrive before the measured restart, so that the
            // measurement holds only the recovery's own checks.
            self.read_total().await?;
        }
        self.wait_until_idle().await?;
        let before = self.authority.check_cards_count();
        let tally = self.restart().await?;
        assert_eq!(tally.read_total().await?, 0);
        let checks = tally.authority.check_cards_count() - before;
        Ok((tally, checks))
    }

    /// Runs the import and holds the `End` of its held call, which is lost when the scenario
    /// loses it, while the sibling task of [`METHOD`] progresses.
    async fn hold_import(
        &self,
        spec: &ImportSpec,
        scenario: Scenario,
        cancel: Option<PromiseId>,
        output: &mut impl WorkerLogEventStream,
    ) -> anyhow::Result<HeldImport> {
        let writes_before = self.card_writes();
        let (entered, release) = self.executor.gate_next_oplog_function_end(
            &self.worker.agent_id,
            spec.held.clone(),
            scenario.loses_the_end(),
        );
        let call = self.schedule(cancel, spec.guest_import).await?;
        within(
            GATE_TIMEOUT,
            "the permission import reaches its End",
            entered,
        )
        .await??;
        wait_for_sibling_task(output).await?;
        Ok(HeldImport {
            call,
            release: Some(release),
            writes_before,
        })
    }

    /// Checks the calls that the oplog holds when the held `End` is reached.
    async fn assert_admitted(
        &self,
        spec: &ImportSpec,
        scenario: Scenario,
    ) -> anyhow::Result<AdmittedCall> {
        self.executor.commit_oplog(&self.worker.agent_id).await?;
        let admitted = self.history().await?;
        let method_start = admitted.method_starts(METHOD)[0].oplog_index;

        // The held call belongs to the import's invocation and is not completed yet.
        let starts = admitted.starts_of(spec.held_name);
        assert_eq!(starts.len(), 1, "{}", admitted.describe());
        let held_start = starts[0].clone();
        assert_eq!(
            start_params(&held_start).invocation_id.map(|id| id.anchor),
            Some(method_start)
        );
        let held_call = admitted.call(held_start.oplog_index);
        assert_eq!(
            held_call.ends.len(),
            usize::from(!scenario.loses_the_end()),
            "the End gate holds the receipt of a written End, and refuses a lost End"
        );
        assert!(held_call.deliveries.is_empty() && held_call.discards.is_empty());

        // The calls before the held one are complete.
        for calls in spec.admitted {
            assert_calls(&admitted, *calls, false);
        }
        if let Some(decision) = spec.lend {
            // The lend is decided when the call starts: its `Start` holds the outcome before the
            // call's `End` exists.
            assert_lend_start(&admitted, decision);
        }
        Ok(AdmittedCall {
            method_start,
            held_start,
        })
    }

    /// Completes the release promise that makes the guest drop the import's future while the
    /// `End` is held. The dropped import returns no result.
    async fn drop_the_import(
        &self,
        spec: &ImportSpec,
        held: &mut HeldImport,
        cancel: &PromiseId,
        output: &mut impl WorkerLogEventStream,
    ) -> anyhow::Result<()> {
        self.executor
            .complete_promise(&self.component.environment_id, cancel, vec![])
            .await?;
        output
            .wait_for_stdout(IMPORT_FUTURE_DROPPED, GATE_TIMEOUT)
            .await?;
        if spec.lend.is_some() {
            // `invoke-and-await` runs in the import's own subtask, not in a retained task. The
            // guest dropped it while its `End` append was in flight, so the invocation settles
            // only after that append: release it first.
            held.release_end();
        }
        let result = self
            .result_of(
                &held.call,
                "a dropped import returns before its retained call ends",
            )
            .await?;
        assert_eq!(result, None);
        Ok(())
    }

    /// Checks the settled history of the completed import: its calls, its effects at the card
    /// service and its audit entries.
    async fn assert_completed(
        &self,
        spec: &ImportSpec,
        scenario: Scenario,
        held: &HeldImport,
        admitted: &AdmittedCall,
    ) -> anyhow::Result<CompletedImport> {
        if spec.setup.installs {
            // The transfer delivers the card to this agent as a queued card event. The next card
            // event boundary of the agent, at the start of an invocation, records its arrival.
            self.read_total().await?;
            self.wait_until_idle().await?;
        }
        let history = self.history().await?;
        OplogShape::of(&history).assert_settled();

        // The held call keeps its single `Start`; every call has one `End` and its marker.
        assert_eq!(
            history.starts_of(spec.held_name),
            vec![&admitted.held_start],
            "{}",
            history.describe()
        );
        let mut recorded: Vec<_> = spec
            .calls
            .iter()
            .flat_map(|calls| assert_calls(&history, *calls, scenario.drops_the_import()))
            .collect();
        assert_in_order(&history, spec.in_order);
        if let Some(decision) = spec.lend {
            assert_lend_start(&history, decision);
        }
        if spec.cascades {
            assert_eq!(
                history.count_of(|entry| matches!(
                    entry,
                    PublicOplogEntry::CardRevokedCascade(params)
                        if !params.revoked_card_ids.is_empty()
                )),
                // The repair of a revoke whose `End` was lost finds the card already revoked
                // at the card service and applies its local revocation again.
                1 + usize::from(scenario.loses_the_end()),
                "the revoke applies its cascade once per attempt:\n{}",
                history.describe()
            );
        }
        if spec.setup.installs {
            assert_eq!(
                (
                    history.count_of(|entry| matches!(
                        entry,
                        PublicOplogEntry::CardTransferStarted(_)
                    )),
                    history.count_of(|entry| matches!(entry, PublicOplogEntry::CardTransferred(_))),
                ),
                (1, 1),
                "the install transfers its card once:\n{}",
                history.describe()
            );
        }

        // Every derivation persists one card, also when its `End` is lost.
        let writes = self.card_writes();
        assert_eq!(
            writes.stored - held.writes_before.stored,
            spec.derivations,
            "every derivation persists exactly one card, also when its End is lost"
        );
        // A derivation reads the wall clock once in a recorded call of the import's invocation,
        // and records its card's `CardDerived` audit once, also when the repair of a lost `End`
        // derives.
        let clock_reads = history
            .starts_of(WALL_CLOCK_NOW)
            .into_iter()
            .filter(|start| {
                start_params(start).invocation_id.map(|id| id.anchor) == Some(admitted.method_start)
            })
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(
            clock_reads.len(),
            spec.derivations,
            "{WALL_CLOCK_NOW} calls of the import:\n{}",
            history.describe()
        );
        for read in &clock_reads {
            let call = history.call(read.oplog_index);
            assert_eq!(
                (call.ends.len(), call.deliveries.len(), call.discards.len()),
                (1, 0, 0),
                "{WALL_CLOCK_NOW} settles without a marker:\n{}",
                history.describe()
            );
        }
        recorded.extend(clock_reads);
        assert_eq!(
            history.count_of(|entry| matches!(entry, PublicOplogEntry::CardDerived(_))),
            spec.derivations,
            "every derivation records exactly one CardDerived audit:\n{}",
            history.describe()
        );
        if !scenario.loses_the_end() {
            assert_eq!(
                (
                    writes.created - held.writes_before.created,
                    writes.revoked - held.writes_before.revoked,
                ),
                (spec.derivations, spec.revocations),
                "the card service sees each write once"
            );
        }
        Ok(CompletedImport { history, recorded })
    }

    /// Restarts the executor and replays the completed import: replay must neither record its
    /// calls again nor reach the card service beyond the recovery boundary.
    async fn assert_replay_repeats_nothing(
        self,
        held: &HeldImport,
        completed: CompletedImport,
        live_result: Option<String>,
        recovery_checks: usize,
    ) -> anyhow::Result<()> {
        let checks_before_restart = self.authority.check_cards_count();
        let writes_before_restart = self.card_writes();
        let (tally, replayed_history) = self
            .restart_and_replay(
                &held.call,
                &live_result,
                "the agent recovers with the sibling's addition",
            )
            .await?;

        for start in &completed.recorded {
            let function = &start_params(start).function_name;
            assert_eq!(
                replayed_history.starts_of(function),
                completed.history.starts_of(function),
                "replay must not start {function} again"
            );
            let before = completed.history.call(start.oplog_index);
            let after = replayed_history.call(start.oplog_index);
            assert_eq!(
                (after.ends, after.deliveries, after.discards),
                (before.ends, before.deliveries, before.discards),
                "replay must not add an End or a marker to {function}"
            );
        }
        assert_eq!(
            tally.authority.check_cards_count(),
            checks_before_restart + recovery_checks,
            "replay of a completed import must not check cards beyond the recovery boundary"
        );
        assert_eq!(
            tally.card_writes(),
            writes_before_restart,
            "replay of a completed import must not write to the card service"
        );
        Ok(())
    }
}

/// Waits until the sibling task of [`METHOD`] or of `derive-scope-revoked` progressed.
async fn wait_for_sibling_task(output: &mut impl WorkerLogEventStream) -> anyhow::Result<()> {
    output
        .wait_for_stdout(SIBLING_TASK_PROGRESSED, GATE_TIMEOUT)
        .await?;
    Ok(())
}

impl HeldImport {
    fn release_end(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
    }
}

/// The import completes while its `End` is held and released without a restart.
async fn live(import: Import, deps: &Deps<'_>) -> anyhow::Result<()> {
    let scenario = Scenario::Live;
    let spec = import.spec();
    let tally = SharedTally::start(deps, spec.setup).await?;

    let mut output = tally.output().await?;
    let mut held = tally
        .hold_import(&spec, scenario, None, &mut output)
        .await?;
    let admitted = tally.assert_admitted(&spec, scenario).await?;
    tally
        .assert_sibling_progresses("a sibling invocation progresses while the import's End is held")
        .await?;
    let checks_at_end = tally.authority.check_cards_count();
    held.release_end();
    let result = tally
        .result_of(&held.call, "the permission import result")
        .await?
        .expect("only a dropped import returns no result");

    spec.result
        .assert_matches(&result, scenario, tally.initial_grants)?;
    tally.wait_until_idle().await?;
    assert_eq!(
        tally.authority.check_cards_count(),
        checks_at_end,
        "{NO_CHECK_AT_RELEASE}"
    );
    tally
        .assert_completed(&spec, scenario, &held, &admitted)
        .await?;
    Ok(())
}

/// The executor restarts while the `End` is held; the recovery completes the call once.
async fn pending_restart(import: Import, deps: &Deps<'_>) -> anyhow::Result<()> {
    restart_while_held(Scenario::PendingRestart, import, deps).await
}

/// The held `End` is lost, and the recovery after the restart repairs the call.
async fn lost_end(import: Import, deps: &Deps<'_>) -> anyhow::Result<()> {
    restart_while_held(Scenario::LostEnd, import, deps).await
}

async fn restart_while_held(
    scenario: Scenario,
    import: Import,
    deps: &Deps<'_>,
) -> anyhow::Result<()> {
    let spec = import.spec();
    let tally = SharedTally::start(deps, spec.setup).await?;

    let mut output = tally.output().await?;
    let mut held = tally
        .hold_import(&spec, scenario, None, &mut output)
        .await?;
    let admitted = tally.assert_admitted(&spec, scenario).await?;
    tally
        .assert_sibling_progresses("a sibling invocation progresses while the import's End is held")
        .await?;
    let tally = tally.restart().await?;
    held.release_end();
    let result = tally
        .result_of(&held.call, "the permission import result")
        .await?
        .expect("only a dropped import returns no result");

    spec.result
        .assert_matches(&result, scenario, tally.initial_grants)?;
    tally.wait_until_idle().await?;
    tally
        .assert_completed(&spec, scenario, &held, &admitted)
        .await?;
    Ok(())
}

/// The import completes, and a restart replays it without repeating its calls.
async fn completed_restart(import: Import, deps: &Deps<'_>) -> anyhow::Result<()> {
    let scenario = Scenario::CompletedRestart;
    let spec = import.spec();
    let tally = SharedTally::start(deps, spec.setup).await?;
    let (tally, recovery_checks) = tally.measure_recovery_checks().await?;

    let mut output = tally.output().await?;
    let mut held = tally
        .hold_import(&spec, scenario, None, &mut output)
        .await?;
    let admitted = tally.assert_admitted(&spec, scenario).await?;
    tally
        .assert_sibling_progresses("a sibling invocation progresses while the import's End is held")
        .await?;
    let checks_at_end = tally.authority.check_cards_count();
    held.release_end();
    let result = tally
        .result_of(&held.call, "the permission import result")
        .await?;

    spec.result.assert_matches(
        result
            .as_deref()
            .expect("only a dropped import returns no result"),
        scenario,
        tally.initial_grants,
    )?;
    tally.wait_until_idle().await?;
    assert_eq!(
        tally.authority.check_cards_count(),
        checks_at_end,
        "{NO_CHECK_AT_RELEASE}"
    );
    let completed = tally
        .assert_completed(&spec, scenario, &held, &admitted)
        .await?;
    tally
        .assert_replay_repeats_nothing(&held, completed, result, recovery_checks)
        .await
}

/// The guest drops the import's future while its `End` is held. The retained call completes
/// once, its completion is discarded, and a restart replays it without repeating its calls.
async fn dropped(import: Import, deps: &Deps<'_>) -> anyhow::Result<()> {
    let scenario = Scenario::Dropped;
    let spec = import.spec();
    let tally = SharedTally::start(deps, spec.setup).await?;
    let (tally, recovery_checks) = tally.measure_recovery_checks().await?;
    let cancel: PromiseId = tally
        .executor
        .invoke_and_await_typed(
            &tally.component,
            &tally.agent,
            "create_release",
            data_value!(),
        )
        .await?;

    let mut output = tally.output().await?;
    let mut held = tally
        .hold_import(&spec, scenario, Some(cancel.clone()), &mut output)
        .await?;
    let admitted = tally.assert_admitted(&spec, scenario).await?;
    tally
        .assert_sibling_progresses("a sibling invocation progresses while the import's End is held")
        .await?;
    tally
        .drop_the_import(&spec, &mut held, &cancel, &mut output)
        .await?;
    let checks_at_end = tally.authority.check_cards_count();
    held.release_end();
    let result = tally
        .result_of(&held.call, "the permission import result")
        .await?;

    assert_eq!(result, None, "a dropped import returns no result");
    tally.wait_until_idle().await?;
    assert_eq!(
        tally.authority.check_cards_count(),
        checks_at_end,
        "{NO_CHECK_AT_RELEASE}"
    );
    let completed = tally
        .assert_completed(&spec, scenario, &held, &admitted)
        .await?;
    tally
        .assert_replay_repeats_nothing(&held, completed, result, recovery_checks)
        .await
}

/// A sibling invocation's card-event boundary revokes the root of a `derive-scope` call while the
/// `End` of the call's liveness check is held. The scope card was derived for a scope that lost
/// its root before the delivery, so its handle reaches the guest retired: it is refused as a
/// `derive-scope` parent and for RPC lending, live and when replay reproduces the call after a
/// restart.
#[test]
#[timeout("180s")]
async fn derive_scope_root_revoked_before_delivery(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let deps = Deps {
        last_unique_id,
        deps,
        guest,
    };
    let tally = SharedTally::start(&deps, DERIVING_FROM_WALLET).await?;
    let root = tally.wallet_card();

    let (entered, release) = tally.executor.gate_next_oplog_function_end(
        &tally.worker.agent_id,
        HostFunctionName::GolemPermissionsCardLiveness,
        false,
    );
    let mut output = tally.output().await?;
    let call = tally.schedule(None, DERIVE_SCOPE_REVOKED).await?;
    within(
        GATE_TIMEOUT,
        "the derive-scope liveness check reaches its End",
        entered,
    )
    .await??;
    wait_for_sibling_task(&mut output).await?;
    // The revocation is applied at the card-event boundary of a sibling invocation, before the
    // derive-scope result is delivered.
    let revoked = tally
        .revoke_at_sibling_boundary(
            root,
            "a sibling invocation applies the revocation while the End is held",
        )
        .await?;
    let liveness = revoked.starts_of(CARD_LIVENESS_FUNCTION);
    assert_eq!(liveness.len(), 1, "{}", revoked.describe());
    assert!(
        revoked.call(liveness[0].oplog_index).deliveries.is_empty(),
        "the derive-scope result is not delivered yet:\n{}",
        revoked.describe()
    );
    let _ = release.send(());
    let result = tally.result_of(&call, "the derive-scope result").await?;

    assert_eq!(
        result.as_deref(),
        Some("not-permitted denied"),
        "the retired scope handle must be refused as a parent and for lending"
    );
    let history = tally.settled_history().await?;
    let decisions = history.starts_of(DERIVE_SCOPE_DECISION);
    assert_eq!(decisions.len(), 2, "{}", history.describe());
    // The handle reached the guest retired, so the lend is refused because the invocation does
    // not hold the handle, before the revoked root of its card is considered.
    assert_lend_start(&history, LendDecision::Denied);
    assert_eq!(
        lend_denial(history.starts_of(INVOKE_AND_AWAIT)[0]),
        Some("the scope-card handle is not valid in this invocation"),
        "the lend of the retired handle records its refusal:\n{}",
        history.describe()
    );

    let (_tally, replayed_history) = tally
        .restart_and_replay(
            &call,
            &result,
            "replay of the derive-scope call and of its refused uses must not diverge",
        )
        .await?;
    assert_eq!(
        replayed_history.starts_of(DERIVE_SCOPE_DECISION),
        decisions,
        "replay must not decide again"
    );
    Ok(())
}

/// Where [`lend_after_root_revocation`] holds the `derive-scope-revoked` call while a sibling
/// invocation's card-event boundary revokes the wallet root of the lent scope card.
#[derive(Clone, Copy)]
enum LendHold {
    /// The `End` of the `upsert` call that binds the lending target. The scope handle was
    /// delivered held, and replay retires it before the lend.
    UpsertEnd,
    /// The `End` of the `get-by-id` call right before the lend. Replay retires the handle only
    /// at the lend's own `Start`.
    GetByIdEnd,
    /// The lend itself, after it was decided and before its `Start` is appended.
    LendBeforeStart,
}

/// The armed gate of a [`LendHold`].
enum LendGate {
    End {
        entered: oneshot::Receiver<()>,
        release: oneshot::Sender<()>,
    },
    BeforeStart(ReplayAdmissionGateHandle),
}

impl LendHold {
    fn arm(self, tally: &SharedTally) -> LendGate {
        let agent_id = &tally.worker.agent_id;
        let end_of = |function| {
            let (entered, release) = tally
                .executor
                .gate_next_oplog_function_end(agent_id, function, false);
            LendGate::End { entered, release }
        };
        match self {
            Self::UpsertEnd => end_of(HostFunctionName::GolemRpcWasmRpcUpsert),
            Self::GetByIdEnd => end_of(HostFunctionName::GolemRpcWasmRpcGetById),
            Self::LendBeforeStart => {
                LendGate::BeforeStart(tally.executor.gate_next_replay_access_admission(
                    agent_id,
                    "invoke_and_await",
                    ReplayAdmissionStage::BeforeLiveStart,
                ))
            }
        }
    }
}

impl LendGate {
    async fn wait_until_held(&mut self) -> anyhow::Result<()> {
        match self {
            Self::End { entered, .. } => {
                within(GATE_TIMEOUT, "the held call reaches its End", entered).await??
            }
            Self::BeforeStart(gate) => {
                within(
                    GATE_TIMEOUT,
                    "the lend is decided and waits before its Start",
                    gate.entered(),
                )
                .await?
            }
        }
        Ok(())
    }

    fn release(self) {
        match self {
            Self::End { release, .. } => {
                let _ = release.send(());
            }
            Self::BeforeStart(gate) => gate.release(),
        }
    }
}

/// What [`lend_after_root_revocation`] observed live: the call's result and the `Start` of its
/// lend.
struct LendOutcome {
    result: String,
    lend_start: PublicOplogEntryWithIndex,
}

/// Runs `derive-scope-revoked`: the call derives a scope card from a wallet card, lends it in an
/// `invoke-and-await` call and then uses it as a `derive-scope` parent. A sibling invocation's
/// card-event boundary revokes the wallet card at the hold point. Returns the live result and
/// the `invoke-and-await` `Start`, after it checked that a restart replays the call to the same
/// result without a new `Start`, a new decision or a stall.
async fn lend_after_root_revocation(
    hold: LendHold,
    deps: &Deps<'_>,
) -> anyhow::Result<LendOutcome> {
    let tally = SharedTally::start(deps, DERIVING_FROM_WALLET).await?;
    let root = tally.wallet_card();

    let mut gate = hold.arm(&tally);
    let mut output = tally.output().await?;
    let call = tally.schedule(None, DERIVE_SCOPE_REVOKED).await?;
    gate.wait_until_held().await?;
    wait_for_sibling_task(&mut output).await?;
    let revoked = tally
        .revoke_at_sibling_boundary(
            root,
            "a sibling invocation applies the revocation while the call is held",
        )
        .await?;
    assert!(
        revoked.starts_of(INVOKE_AND_AWAIT).is_empty(),
        "the lend has no Start yet:\n{}",
        revoked.describe()
    );
    gate.release();
    let result = tally
        .result_of(&call, "the derive-scope-revoked result")
        .await?;

    assert!(result.is_some(), "the call is not dropped");
    let history = tally.settled_history().await?;
    let lend = assert_calls(&history, delivered(INVOKE_AND_AWAIT), false);
    let decisions = history.starts_of(DERIVE_SCOPE_DECISION);
    assert_eq!(decisions.len(), 2, "{}", history.describe());

    let (_tally, replayed_history) = tally
        .restart_and_replay(
            &call,
            &result,
            "replay of the lend and of its recorded outcome must not diverge",
        )
        .await?;
    assert_eq!(
        replayed_history.starts_of(INVOKE_AND_AWAIT),
        history.starts_of(INVOKE_AND_AWAIT),
        "replay must not start the lend again"
    );
    assert_eq!(
        replayed_history.starts_of(DERIVE_SCOPE_DECISION),
        decisions,
        "replay must not decide again"
    );
    let before = history.call(lend[0].oplog_index);
    let after = replayed_history.call(lend[0].oplog_index);
    assert_eq!(
        (after.ends, after.deliveries, after.discards),
        (before.ends, before.deliveries, before.discards),
        "replay must not add an End or a marker to the lend"
    );
    Ok(LendOutcome {
        result: result.expect("the call is not dropped"),
        lend_start: lend[0].clone(),
    })
}

/// A sibling invocation's boundary revokes the wallet root of a scope card after the card's
/// handle was delivered held. The lend that follows is decided at its own synchronized boundary:
/// it is refused, and its `Start` records the refusal as its denial, so replay returns the
/// recorded denial instead of deciding from the replayed handle.
#[test]
#[timeout("180s")]
async fn scope_card_lend_after_a_sibling_revoked_its_root_is_recorded_denied(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let deps = Deps {
        last_unique_id,
        deps,
        guest,
    };
    let LendOutcome { result, lend_start } =
        lend_after_root_revocation(LendHold::UpsertEnd, &deps).await?;
    assert_eq!(result, "not-permitted denied");
    assert_eq!(lend_denial(&lend_start), Some(ROOT_REVOKED_DENIAL));
    Ok(())
}

/// The revocation lands right before the lend. Replay retires the scope handle only at the
/// lend's own `Start`, so the replayed handle would still allow the lend when the call reads it;
/// the recorded denial is what replay returns.
#[test]
#[timeout("180s")]
async fn scope_card_lend_denial_replays_while_the_replayed_handle_is_held(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let deps = Deps {
        last_unique_id,
        deps,
        guest,
    };
    let LendOutcome { result, lend_start } =
        lend_after_root_revocation(LendHold::GetByIdEnd, &deps).await?;
    assert_eq!(result, "not-permitted denied");
    assert_eq!(lend_denial(&lend_start), Some(ROOT_REVOKED_DENIAL));
    Ok(())
}

/// The lend is decided while its scope card's root is live, and the root is revoked before the
/// lend's `Start`. The `Start` records the allowed lend with its scope card. Replay retires the
/// scope handle before it reaches the lend, and still replays the recorded allowed lend.
#[test]
#[timeout("180s")]
async fn scope_card_lend_allowed_replays_while_the_replayed_handle_is_retired(
    last_unique_id: &LastUniqueId,
    deps: &WorkerExecutorTestDependencies,
    #[tagged_as("agent_sdk_rust")] guest: &PrecompiledComponent,
    _tracing: &Tracing,
) -> anyhow::Result<()> {
    let deps = Deps {
        last_unique_id,
        deps,
        guest,
    };
    let LendOutcome { result, lend_start } =
        lend_after_root_revocation(LendHold::LendBeforeStart, &deps).await?;
    // The handle is retired once the revocation is applied, so the later `derive-scope` refuses
    // it as a parent; what the callee answers is the recorded result of the allowed lend.
    assert!(result.starts_with("not-permitted "), "{result}");
    assert_eq!(
        lend_denial(&lend_start),
        None,
        "the lend was allowed when it was decided"
    );
    Ok(())
}

/// The denial that a lend records when a root card of its scope card was revoked.
const ROOT_REVOKED_DENIAL: &str = "a root card of the scope card was revoked";

/// The card verbs `verbs`, each granted on every card.
fn card_grants(verbs: &[&str]) -> Vec<PolymorphicPermissionPattern> {
    verbs
        .iter()
        .map(|verb| {
            parse_polymorphic_permission(&format!("card(*) @ * : {verb} : *"))
                .expect("valid card grant")
        })
        .collect()
}

/// A concrete card that grants a read of every config value.
fn config_read_card() -> StoredCard {
    StoredCard::Concrete(Card {
        card_id: CardId::new(),
        parent_ids: Vec::new(),
        lower_positive: vec![
            parse_permission_fields("config", "*/*/*/*/*", "*", "read", "*")
                .expect("valid card grant"),
        ],
        lower_negative: Vec::new(),
        upper_positive: Vec::new(),
        upper_negative: Vec::new(),
        created_at: jiff::Timestamp::now(),
        expires_at: None,
        system_card: false,
        managed_by: None,
    })
}

/// The parameters of a `Start` entry that [`OplogView::starts_of`] selected.
fn start_params(start: &PublicOplogEntryWithIndex) -> &StartParams {
    let PublicOplogEntry::Start(params) = &start.entry else {
        unreachable!("starts_of selects Start entries")
    };
    params
}

/// The denial that the `Start` of a lending `invoke-and-await` call records.
fn lend_denial(start: &PublicOplogEntryWithIndex) -> Option<&str> {
    start_params(start).denial.as_deref()
}

/// Asserts that the single `invoke-and-await` call lends a scope card, and that its `Start`
/// records the lend's decision: a denial for a refused lend, none for an allowed one.
#[track_caller]
fn assert_lend_start(history: &[PublicOplogEntryWithIndex], decision: LendDecision) {
    let starts = history.starts_of(INVOKE_AND_AWAIT);
    assert_eq!(starts.len(), 1, "{}", history.describe());
    let denial = lend_denial(starts[0]);
    assert_eq!(
        denial.is_some(),
        decision == LendDecision::Denied,
        "the lend's outcome recorded in its Start ({denial:?}):\n{}",
        history.describe()
    );
}

/// Asserts `calls` in `history` and returns their `Start` entries. When `import_dropped`, the
/// call that completes the import carries a discard instead of a delivery.
#[track_caller]
fn assert_calls(
    history: &[PublicOplogEntryWithIndex],
    calls: Calls,
    import_dropped: bool,
) -> Vec<PublicOplogEntryWithIndex> {
    let Calls {
        function,
        count,
        marker,
    } = calls;
    let starts = history.starts_of(function);
    assert_eq!(
        starts.len(),
        count,
        "{function} starts:\n{}",
        history.describe()
    );
    let last_markers = match marker {
        Marker::None => (0, 0),
        Marker::Delivered => (1, 0),
        Marker::OfTheImport if import_dropped => (0, 1),
        Marker::OfTheImport => (1, 0),
    };
    for (position, start) in starts.iter().enumerate() {
        let call = history.call(start.oplog_index);
        assert_eq!(
            call.ends.len(),
            1,
            "{function} ends:\n{}",
            history.describe()
        );
        assert!(call.cancellations.is_empty());
        let markers = if position + 1 == starts.len() {
            last_markers
        } else {
            (0, 0)
        };
        assert_eq!(
            (call.deliveries.len(), call.discards.len()),
            markers,
            "{function} completion markers (deliveries, discards):\n{}",
            history.describe()
        );
    }
    starts.into_iter().cloned().collect()
}

/// Asserts that the single call of each function ends before the call of the next one starts.
#[track_caller]
fn assert_in_order(history: &[PublicOplogEntryWithIndex], functions: &[&str]) {
    for pair in functions.windows(2) {
        let earlier = history.starts_of(pair[0])[0].oplog_index;
        let later = history.starts_of(pair[1])[0].oplog_index;
        assert!(
            history.call(earlier).ends[0].oplog_index < later,
            "{} ends before {} starts:\n{}",
            pair[0],
            pair[1],
            history.describe()
        );
    }
}
