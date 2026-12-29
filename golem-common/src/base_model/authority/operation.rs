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

use super::{
    AccountDomainRegistrationVerb, AccountPermissionShareVerb, AccountUsageVerb, AccountVerb,
    AgentTarget, AgentVerb, ApplicationVerb, ArtifactVerb, BlobVerb, CardVerb, Class,
    ComponentVerb, DomainVerb, EnvironmentDomainRegistrationVerb, EnvironmentVerb, FilesystemVerb,
    InvocationOwner, InvocationTarget, InvocationVerb, KvVerb, NetworkVerb, OplogVerb, OwnerKind,
    PackageVerb, PrincipalSecretVerb, PromiseVerb, ProtocolVerb, QuotaVerb, RdbmsVerb, Resource,
    ResourceKind, SecretVerb, Target, TargetKind, ToolTarget, ToolVerb, Verb, WebhookVerb,
};
use serde::{Deserialize, Serialize};
use std::fmt::{Display, Formatter};

/// The shape of one part of a catalog operation: its verb, the kind of its resource, the kinds of
/// target that it may name, and, for an entity target, the kinds of owner that the entity may
/// have. No owner kinds means any owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartShape {
    pub verb: Verb,
    pub resource: ResourceKind,
    pub targets: &'static [TargetKind],
    pub owners: &'static [OwnerKind],
}

/// What two parts of one operation must have in common. The numbers are part positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartLink {
    /// The invocation of the first part is owned by the agent or the tool of the second part.
    OwnedBy(usize, usize),
    /// The agent of the first part and the tool of the second part are in one environment.
    SameEnvironment(usize, usize),
    /// Both parts name one target.
    SameTarget(usize, usize),
}

impl PartLink {
    /// Whether `parts` have what this link asks for. A part that is missing, or whose target has
    /// another kind than the link compares, does not have it.
    pub fn holds(self, parts: &[OperationPart]) -> bool {
        let target = |index: usize| parts.get(index).map(|part| &part.target);
        match self {
            PartLink::OwnedBy(invocation, owner) => match (target(invocation), target(owner)) {
                (
                    Some(Target::Invocation(InvocationTarget {
                        owner: InvocationOwner::Agent(owner),
                        ..
                    })),
                    Some(Target::Agent(agent)),
                ) => owner == agent,
                (
                    Some(Target::Invocation(InvocationTarget {
                        owner: InvocationOwner::Tool(owner),
                        ..
                    })),
                    Some(Target::Tool(tool)),
                ) => owner == tool,
                _ => false,
            },
            PartLink::SameEnvironment(agent, tool) => match (target(agent), target(tool)) {
                (Some(Target::Agent(agent)), Some(Target::Tool(tool))) => {
                    agent.environment_id == tool.environment_id
                }
                _ => false,
            },
            PartLink::SameTarget(first, second) => match (target(first), target(second)) {
                (Some(first), Some(second)) => first == second,
                _ => false,
            },
        }
    }
}

impl Display for PartLink {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            PartLink::OwnedBy(invocation, owner) => write!(
                f,
                "the invocation of part {invocation} to be owned by the target of part {owner}"
            ),
            PartLink::SameEnvironment(agent, tool) => write!(
                f,
                "the agent of part {agent} and the tool of part {tool} to be in one environment"
            ),
            PartLink::SameTarget(first, second) => {
                write!(f, "parts {first} and {second} to name one target")
            }
        }
    }
}

/// Defines [`CatalogOperation`] and the parts of each operation.
///
/// The binary encoding of an operation is its position in this list. Add new operations at the
/// end of the list, never in the middle, and then at the end of the operations in
/// `encoding.order.txt`. A test fails when a recorded operation moves, goes or changes its name,
/// and the catalog's golden file shows every change in review.
///
/// `linked by` names what the parts of one operation must have in common (see [`PartLink`]).
/// `rows` names the operation that decides each row of a listing (see [`Operation::row`]).
macro_rules! catalog {
    (@row) => {
        None
    };
    (@row $row:ident) => {
        Some(CatalogOperation::$row)
    };
    ($(
        $(#[$doc:meta])*
        $op:ident ($name:literal) => [
            $((
                $verb:expr,
                $resource:ident,
                [$($target:ident),+]
                $(owned by [$($owner:ident),+])?
            )),* $(,)?
        ]
        $(linked by [$($link:ident($first:literal, $second:literal)),+])?
        $(rows $row:ident)?
    ),+ $(,)?) => {
        /// An operation of the catalog. Each operation has one or more parts, in the order in which
        /// `decide` checks them: parts whose targets are designated kinds first.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
        #[cfg_attr(feature = "full", desert(evolution()))]
        pub enum CatalogOperation {
            $(
                $(#[$doc])*
                #[serde(rename = $name)]
                $op,
            )+
        }

        impl CatalogOperation {
            pub const ALL: &'static [CatalogOperation] = &[$(CatalogOperation::$op,)+];

            pub fn name(self) -> &'static str {
                match self {
                    $(CatalogOperation::$op => $name,)+
                }
            }

            /// The parts of the operation, in the order in which `decide` checks them.
            pub fn parts(self) -> &'static [PartShape] {
                match self {
                    $(CatalogOperation::$op => &[$(PartShape {
                        verb: $verb,
                        resource: ResourceKind::$resource,
                        targets: &[$(TargetKind::$target),+],
                        owners: &[$($(OwnerKind::$owner),+)?],
                    }),*],)+
                }
            }

            /// What the parts of the operation must have in common.
            pub fn links(self) -> &'static [PartLink] {
                match self {
                    $(CatalogOperation::$op => &[$($(PartLink::$link($first, $second)),+)?],)+
                }
            }

            /// For a listing, the operation that decides each row. Other operations have none.
            pub fn row_operation(self) -> Option<CatalogOperation> {
                match self {
                    $(CatalogOperation::$op => catalog!(@row $($row)?),)+
                }
            }
        }
    };
}

catalog! {
    // Invocation: request authority.

    /// Fresh-agent creation. It is decided before the agent exists, so its agent target has no
    /// fingerprint.
    CreateAgent("create-agent") => [(Verb::Agent(AgentVerb::Create), None, [Agent])],
    InvokeAgent("invoke-agent") => [(Verb::Agent(AgentVerb::Invoke), Method, [Agent])],
    /// A standalone tool invocation.
    InvokeTool("invoke-tool") => [(Verb::Tool(ToolVerb::Invoke), Command, [Tool])],
    /// Hosted-exec admission: `agent : exec` on the hosting agent, then tool admission on a tool of
    /// the agent's environment.
    HostedExec("hosted-exec") => [
        (Verb::Agent(AgentVerb::Exec), None, [Agent]),
        (Verb::Tool(ToolVerb::Invoke), Command, [Tool]),
    ] linked by [SameEnvironment(0, 1)],
    /// Retry: invocation `read` on the original, then request authority for the new request, on the
    /// agent that owns the original. The deciding service takes the method from the original's
    /// recorded request, which no target holds.
    RetryAgentInvocation("retry-agent-invocation") => [
        (Verb::Invocation(InvocationVerb::Read), None, [Invocation] owned by [Agent]),
        (Verb::Agent(AgentVerb::Invoke), Method, [Agent]),
    ] linked by [OwnedBy(0, 1)],
    /// Retry of a standalone tool invocation, on the tool that owns the original. The deciding
    /// service takes the command from the original's recorded request, which no target holds.
    RetryToolInvocation("retry-tool-invocation") => [
        (Verb::Invocation(InvocationVerb::Read), None, [Invocation] owned by [Tool]),
        (Verb::Tool(ToolVerb::Invoke), Command, [Tool]),
    ] linked by [OwnedBy(0, 1)],
    /// Invocation status, result and attach.
    ReadInvocation("read-invocation") => [
        (Verb::Invocation(InvocationVerb::Read), None, [Invocation]),
    ],
    CancelInvocation("cancel-invocation") => [
        (Verb::Invocation(InvocationVerb::Cancel), None, [Invocation]),
    ],
    /// Input to an invocation. Input to a tool invocation uses `send-tool-input` or
    /// `send-hosted-exec-input`, which repeat the invocation's admission.
    SendInvocationInput("send-invocation-input") => [
        (Verb::Invocation(InvocationVerb::Send), None, [Invocation]),
    ],
    /// Invocation listing: `scope`, then `filter`, which decides each invocation of the owner as
    /// `read-invocation`.
    ListInvocations("list-invocations") => [
        (Verb::Invocation(InvocationVerb::Read), None, [Agent, Tool, Environment]),
    ] rows ReadInvocation,
    /// A2A task access and cancellation, on invocation grants.
    ReadTask("read-task") => [(Verb::Invocation(InvocationVerb::Read), None, [Task])],
    CancelTask("cancel-task") => [(Verb::Invocation(InvocationVerb::Cancel), None, [Task])],
    /// Input that continues an A2A task: invocation `read` on the task, then `send` on the task's
    /// pending input promise. No invocation grant implies the promise `send`. No target holds the
    /// task's pending input promise, so the deciding service takes the promise from the task's
    /// state.
    SendTaskInput("send-task-input") => [
        (Verb::Invocation(InvocationVerb::Read), None, [Task]),
        (Verb::Promise(PromiseVerb::Send), None, [Promise]),
    ],
    /// Durable Streams reads and appends, on invocation grants.
    ReadStream("read-stream") => [(Verb::Invocation(InvocationVerb::Read), None, [Stream])],
    AppendStream("append-stream") => [(Verb::Invocation(InvocationVerb::Send), None, [Stream])],
    SendToPromise("send-to-promise") => [(Verb::Promise(PromiseVerb::Send), None, [Promise])],
    SendToWebhook("send-to-webhook") => [(Verb::Webhook(WebhookVerb::Send), None, [Webhook])],
    ReadArtifact("read-artifact") => [(Verb::Artifact(ArtifactVerb::Read), None, [Artifact])],
    /// A static read of a tool's `File` config fields: tool-wide `invoke : *`.
    ReadToolFiles("read-tool-files") => [(Verb::Tool(ToolVerb::Invoke), All, [Tool])],

    // Management reads and controls.

    ViewAgent("view-agent") => [(Verb::Agent(AgentVerb::View), None, [Agent])],
    ReadAgentOplog("read-agent-oplog") => [(Verb::Oplog(OplogVerb::Read), None, [Agent])],
    /// The oplog of a standalone tool invocation, whose owner is the tool.
    ReadToolInvocationOplog("read-tool-invocation-oplog") => [
        (Verb::Oplog(OplogVerb::Read), None, [Invocation] owned by [Tool]),
    ],
    /// Agent listing: `scope`, then `filter`, which decides each agent as `view-agent`.
    ListAgents("list-agents") => [(Verb::Agent(AgentVerb::View), None, [Environment])]
        rows ViewAgent,
    DeleteAgent("delete-agent") => [(Verb::Agent(AgentVerb::Delete), None, [Agent])],
    ResumeAgent("resume-agent") => [(Verb::Agent(AgentVerb::Resume), None, [Agent])],
    UpdateAgentRevision("update-agent-revision") => [
        (Verb::Agent(AgentVerb::UpdateRevision), None, [Agent]),
    ],
    ForkAgent("fork-agent") => [(Verb::Agent(AgentVerb::Fork), None, [Agent])],
    RevertAgent("revert-agent") => [(Verb::Agent(AgentVerb::Revert), None, [Agent])],
    ActivateProcessor("activate-processor") => [
        (Verb::Agent(AgentVerb::ActivateProcessor), None, [Agent]),
    ],
    DeactivateProcessor("deactivate-processor") => [
        (Verb::Agent(AgentVerb::DeactivateProcessor), None, [Agent]),
    ],
    SimulateCrash("simulate-crash") => [(Verb::Agent(AgentVerb::SimulateCrash), None, [Agent])],
    /// Replay against new code.
    ReplayAgent("replay-agent") => [(Verb::Agent(AgentVerb::Replay), None, [Agent])],
    /// A control on a standalone tool invocation targets the invocation, owned by the tool.
    InterruptToolInvocation("interrupt-tool-invocation") => [
        (Verb::Tool(ToolVerb::Interrupt), None, [Invocation] owned by [Tool]),
    ],
    ResumeToolInvocation("resume-tool-invocation") => [
        (Verb::Tool(ToolVerb::Resume), None, [Invocation] owned by [Tool]),
    ],
    /// Webhook listing: `view` on the owner.
    ListAgentWebhooks("list-agent-webhooks") => [(Verb::Agent(AgentVerb::View), None, [Agent])],
    ListToolWebhooks("list-tool-webhooks") => [(Verb::Tool(ToolVerb::View), None, [Tool])],
    /// Webhook closing targets the webhook, together with its owner.
    CloseAgentWebhook("close-agent-webhook") => [
        (Verb::Agent(AgentVerb::CloseWebhook), None, [Webhook] owned by [Agent]),
    ],
    CloseToolWebhook("close-tool-webhook") => [
        (Verb::Tool(ToolVerb::CloseWebhook), None, [Webhook] owned by [Tool]),
    ],
    LimitAgent("limit-agent") => [(Verb::Agent(AgentVerb::Limit), None, [Agent])],
    LimitTool("limit-tool") => [(Verb::Tool(ToolVerb::Limit), None, [Tool])],
    LimitAccount("limit-account") => [(Verb::Account(AccountVerb::Limit), None, [Account])],
    /// Adding or removing a volume.
    AddVolume("add-volume") => [(Verb::Filesystem(FilesystemVerb::Mount), Path, [Agent, Tool])],
    RemoveVolume("remove-volume") => [
        (Verb::Filesystem(FilesystemVerb::Mount), Path, [Agent, Tool]),
    ],
    /// Management file reads.
    ListFiles("list-files") => [(Verb::Filesystem(FilesystemVerb::List), Path, [Agent, Tool])],
    ReadFile("read-file") => [(Verb::Filesystem(FilesystemVerb::Read), Path, [Agent, Tool])],
    /// A live-file read through a file route.
    ReadLiveFile("read-live-file") => [
        (Verb::Filesystem(FilesystemVerb::Read), Path, [Agent, Tool]),
    ],
    UnpublishArtifact("unpublish-artifact") => [
        (Verb::Artifact(ArtifactVerb::Unpublish), None, [Artifact]),
    ],
    /// Artifact listing by publisher.
    ListArtifacts("list-artifacts") => [(Verb::Artifact(ArtifactVerb::View), None, [Environment])],

    // Host functions. Filesystem, principal-secret and volume parts target the agent or tool
    // that owns them.

    FilesystemRead("filesystem-read") => [
        (Verb::Filesystem(FilesystemVerb::Read), Path, [Agent, Tool]),
    ],
    FilesystemWrite("filesystem-write") => [
        (Verb::Filesystem(FilesystemVerb::Write), Path, [Agent, Tool]),
    ],
    FilesystemList("filesystem-list") => [
        (Verb::Filesystem(FilesystemVerb::List), Path, [Agent, Tool]),
    ],
    FilesystemStat("filesystem-stat") => [
        (Verb::Filesystem(FilesystemVerb::Stat), Path, [Agent, Tool]),
    ],
    FilesystemDelete("filesystem-delete") => [
        (Verb::Filesystem(FilesystemVerb::Delete), Path, [Agent, Tool]),
    ],
    /// An outgoing connection. The owner is the account of the connecting workload.
    NetworkConnect("network-connect") => [
        (Verb::Network(NetworkVerb::Connect), Destination, [Account]),
    ],
    /// An identity proof attached at egress.
    ProveIdentity("prove-identity") => [
        (Verb::Network(NetworkVerb::ProveIdentity), Destination, [Account]),
    ],
    HoldSecret("hold-secret") => [(Verb::Secret(SecretVerb::Hold), Path, [Environment])],
    RevealSecret("reveal-secret") => [(Verb::Secret(SecretVerb::Reveal), Path, [Environment])],
    HoldPrincipalSecret("hold-principal-secret") => [
        (Verb::PrincipalSecret(PrincipalSecretVerb::Hold), Path, [Agent, Tool]),
    ],
    RevealPrincipalSecret("reveal-principal-secret") => [
        (Verb::PrincipalSecret(PrincipalSecretVerb::Reveal), Path, [Agent, Tool]),
    ],
    /// Reserving from a quota resource.
    ReserveQuota("reserve-quota") => [(Verb::Quota(QuotaVerb::Reserve), Name, [Environment])],
    KvRead("kv-read") => [(Verb::Kv(KvVerb::Read), Store, [Environment])],
    KvWrite("kv-write") => [(Verb::Kv(KvVerb::Write), Store, [Environment])],
    KvDelete("kv-delete") => [(Verb::Kv(KvVerb::Delete), Store, [Environment])],
    KvList("kv-list") => [(Verb::Kv(KvVerb::List), Store, [Environment])],
    BlobRead("blob-read") => [(Verb::Blob(BlobVerb::Read), Store, [Environment])],
    BlobWrite("blob-write") => [(Verb::Blob(BlobVerb::Write), Store, [Environment])],
    BlobDelete("blob-delete") => [(Verb::Blob(BlobVerb::Delete), Store, [Environment])],
    BlobList("blob-list") => [(Verb::Blob(BlobVerb::List), Store, [Environment])],
    RdbmsQuery("rdbms-query") => [(Verb::Rdbms(RdbmsVerb::Query), Database, [Environment])],
    RdbmsMutate("rdbms-mutate") => [(Verb::Rdbms(RdbmsVerb::Mutate), Database, [Environment])],
    RdbmsUnanalyzed("rdbms-unanalyzed") => [
        (Verb::Rdbms(RdbmsVerb::Unanalyzed), Database, [Environment]),
    ],

    // Secret management.

    ViewSecret("view-secret") => [(Verb::Secret(SecretVerb::View), Path, [Environment])],
    CreateSecret("create-secret") => [(Verb::Secret(SecretVerb::Create), Path, [Environment])],
    UpdateSecret("update-secret") => [(Verb::Secret(SecretVerb::Update), Path, [Environment])],
    DeleteSecret("delete-secret") => [(Verb::Secret(SecretVerb::Delete), Path, [Environment])],
    /// Changes only the declared destinations of promoted secrets.
    UpdatePrincipalSecret("update-principal-secret") => [
        (Verb::PrincipalSecret(PrincipalSecretVerb::Update), Path, [Agent, Tool]),
    ],

    // Accounts, applications, environments and deployment.

    /// Account creation under a parent account.
    CreateAccount("create-account") => [(Verb::Account(AccountVerb::Create), None, [Account])],
    /// Changing an account's display name.
    UpdateAccount("update-account") => [(Verb::Account(AccountVerb::Update), None, [Account])],
    ConfigureSignIn("configure-sign-in") => [
        (Verb::Account(AccountVerb::ConfigureSignIn), None, [Account]),
    ],
    ViewAccountCountsReport("view-account-counts-report") => [
        (Verb::Account(AccountVerb::ViewAccountCountsReport), None, [Account]),
    ],
    ViewAccountSummariesReport("view-account-summaries-report") => [
        (Verb::Account(AccountVerb::ViewAccountSummariesReport), None, [Account]),
    ],
    /// Creating an account's API tokens.
    CreateApiTokens("create-api-tokens") => [
        (Verb::Account(AccountVerb::CreateApiTokens), None, [Account]),
    ],
    ListApiTokens("list-api-tokens") => [
        (Verb::Account(AccountVerb::ViewApiTokens), All, [Account]),
    ],
    ViewApiToken("view-api-token") => [
        (Verb::Account(AccountVerb::ViewApiTokens), ApiToken, [Account]),
    ],
    RevokeApiToken("revoke-api-token") => [
        (Verb::Account(AccountVerb::RevokeApiTokens), ApiToken, [Account]),
    ],
    /// Setting or changing a resource override's expiry. Both parts name the account of the
    /// override.
    SetOverrideExpiry("set-override-expiry") => [
        (Verb::Account(AccountVerb::SetOverrideExpiry), None, [Account]),
        (Verb::AccountUsage(AccountUsageVerb::Update), None, [Account]),
    ] linked by [SameTarget(0, 1)],
    /// Switching an account's spend mode; the resource is the mode.
    SetSpendMode("set-spend-mode") => [(Verb::Account(AccountVerb::SetSpendMode), Name, [Account])],
    /// `golem server status`.
    ViewInstallation("view-installation") => [
        (Verb::Account(AccountVerb::ViewInstallation), None, [Account]),
    ],
    CreateApplication("create-application") => [
        (Verb::Application(ApplicationVerb::Create), None, [Account]),
    ],
    CreateEnvironment("create-environment") => [
        (Verb::Environment(EnvironmentVerb::Create), None, [Application]),
    ],
    DeployEnvironment("deploy-environment") => [
        (Verb::Environment(EnvironmentVerb::Deploy), None, [Environment]),
    ],
    /// Host registration; the resource is the host.
    RegisterHost("register-host") => [
        (
            Verb::EnvironmentDomainRegistration(EnvironmentDomainRegistrationVerb::Create),
            Name,
            [Environment]
        ),
    ],
    /// A wildcard registration that an account holds; the resource is the domain.
    RegisterWildcardDomain("register-wildcard-domain") => [
        (Verb::AccountDomainRegistration(AccountDomainRegistrationVerb::Create), Name, [Account]),
    ],
    ListWildcardDomains("list-wildcard-domains") => [
        (Verb::AccountDomainRegistration(AccountDomainRegistrationVerb::View), All, [Account]),
    ],
    DeleteWildcardDomain("delete-wildcard-domain") => [
        (Verb::AccountDomainRegistration(AccountDomainRegistrationVerb::Delete), Name, [Account]),
    ],
    /// Publishing a domain for an environment; the resource is the host.
    PublishDomain("publish-domain") => [(Verb::Domain(DomainVerb::Publish), Name, [Environment])],
    /// Publishing a protocol for an environment; the resource is the protocol.
    PublishProtocol("publish-protocol") => [
        (Verb::Protocol(ProtocolVerb::Publish), Name, [Environment]),
    ],

    // Packages.

    PublishPackage("publish-package") => [(Verb::Package(PackageVerb::Publish), None, [Account])],
    ReadPackage("read-package") => [(Verb::Package(PackageVerb::Read), None, [Package])],
    DePublishPackage("de-publish-package") => [
        (Verb::Package(PackageVerb::DePublish), None, [Package]),
    ],
    RestorePackage("restore-package") => [(Verb::Package(PackageVerb::Restore), None, [Package])],
    DeprecatePackage("deprecate-package") => [
        (Verb::Package(PackageVerb::Deprecate), None, [Package]),
    ],
    AttachPackageCard("attach-package-card") => [
        (Verb::Package(PackageVerb::AttachCard), None, [Package]),
    ],

    // Cards. A `card` grant's owner is an environment, an account subtree, or one
    // entity.

    /// Installing a card into another pair; the resource is the destination pair.
    InstallCard("install-card") => [
        (
            Verb::Card(CardVerb::Install),
            Pair,
            [Environment, Account, Invocation, Promise, Webhook, Artifact]
        ),
    ],
    RevokeCard("revoke-card") => [
        (
            Verb::Card(CardVerb::Revoke),
            Card,
            [Environment, Account, Invocation, Promise, Webhook, Artifact]
        ),
    ],
    InspectCard("inspect-card") => [
        (
            Verb::Card(CardVerb::Inspect),
            Card,
            [Environment, Account, Invocation, Promise, Webhook, Artifact]
        ),
    ],
    /// Listing a card's tokens needs the right to revoke them.
    ListCardTokens("list-card-tokens") => [
        (
            Verb::Card(CardVerb::Revoke),
            Card,
            [Environment, Account, Invocation, Promise, Webhook, Artifact]
        ),
    ],

    // Invocation: request authority, appended (the binary encoding is the position).

    /// A methodless upsert, including the client ID accessor: `invoke` on any one method of the
    /// selected agent, or of the keyed agent if it does not exist yet. An upsert that calls a
    /// method uses `invoke-agent`.
    UpsertAgent("upsert-agent") => [(Verb::Agent(AgentVerb::Invoke), AnyOneMethod, [Agent])],
    /// Input to a standalone tool invocation, on the starting connection and every later one:
    /// invocation `send` on the invocation, then tool admission again, against the input
    /// sender's current authority, on the tool that owns the invocation. The deciding service
    /// takes the command from the invocation's recorded request, which no target holds.
    SendToolInput("send-tool-input") => [
        (Verb::Invocation(InvocationVerb::Send), None, [Invocation] owned by [Tool]),
        (Verb::Tool(ToolVerb::Invoke), Command, [Tool]),
    ] linked by [OwnedBy(0, 1)],
    /// Input to a hosted tool invocation, on the starting connection and every later one:
    /// invocation `send` on the invocation, then hosted-exec admission again, against the input
    /// sender's current authority: `agent : exec` on the agent that owns the invocation, then
    /// `tool : invoke` on a tool of its environment. The deciding service takes the tool and the
    /// command from the invocation's recorded request, which no target holds.
    SendHostedExecInput("send-hosted-exec-input") => [
        (Verb::Invocation(InvocationVerb::Send), None, [Invocation] owned by [Agent]),
        (Verb::Agent(AgentVerb::Exec), None, [Agent]),
        (Verb::Tool(ToolVerb::Invoke), Command, [Tool]),
    ] linked by [OwnedBy(0, 1), SameEnvironment(1, 2)],

    // Management: inspection, appended (the binary encoding is the position).

    /// Reading another agent's config is management inspection: `view` on that agent. An agent
    /// reads its own config with no decision.
    InspectAgentConfig("inspect-agent-config") => [(Verb::Agent(AgentVerb::View), None, [Agent])],
    /// Reading another agent's environment variables is management inspection: `view` on that
    /// agent. An agent reads its own environment variables with no decision.
    InspectAgentEnvVars("inspect-agent-env-vars") => [
        (Verb::Agent(AgentVerb::View), None, [Agent]),
    ],
    /// Reading another tool's config is management inspection: `view` on that tool. A tool reads
    /// its own config with no decision.
    InspectToolConfig("inspect-tool-config") => [(Verb::Tool(ToolVerb::View), None, [Tool])],
    /// Reading another tool's environment variables is management inspection: `view` on that
    /// tool. A tool reads its own environment variables with no decision.
    InspectToolEnvVars("inspect-tool-env-vars") => [(Verb::Tool(ToolVerb::View), None, [Tool])],

    // Management: descriptions and live output, appended (the binary encoding is the position).

    /// The description of a tool by name. A tool is not a 5.3 Rule 21 kind, so a denial is a
    /// `403`.
    ViewTool("view-tool") => [(Verb::Tool(ToolVerb::View), None, [Tool])],
    /// The description of a tool bound to an agent: `view` on the agent, then `view` on a tool of
    /// the agent's environment. The agent part comes first, so that an agent the caller may not
    /// see looks unknown before the tool is named.
    ViewHostedTool("view-hosted-tool") => [
        (Verb::Agent(AgentVerb::View), None, [Agent]),
        (Verb::Tool(ToolVerb::View), None, [Tool]),
    ] linked by [SameEnvironment(0, 1)],
    /// A live output connection to an agent. It names no invocation and can carry the output of
    /// every invocation of the agent, so it is invocation `read` on the agent, decided once, when
    /// the connection opens. Without the grant the connection does not open; it never opens and
    /// holds back the output of some invocations.
    ReadAgentOutput("read-agent-output") => [
        (Verb::Invocation(InvocationVerb::Read), None, [Agent]),
    ],
    LimitAgentType("limit-agent-type") => [(Verb::Agent(AgentVerb::Limit), None, [AgentType])],

    // Registry management, appended (the binary encoding is the position).

    ViewAccount("view-account") => [(Verb::Account(AccountVerb::View), None, [Account])],
    DeleteAccount("delete-account") => [(Verb::Account(AccountVerb::Delete), None, [Account])],
    SetAccountPlan("set-account-plan") => [(Verb::Account(AccountVerb::SetPlan), None, [Account])],
    ViewAccountPlan("view-account-plan") => [
        (Verb::Account(AccountVerb::ViewPlan), None, [Account]),
    ],
    ViewAccountUsage("view-account-usage") => [
        (Verb::AccountUsage(AccountUsageVerb::View), None, [Account]),
    ],
    /// Switching an account's monthly usage mode.
    UpdateAccountUsage("update-account-usage") => [
        (Verb::AccountUsage(AccountUsageVerb::Update), None, [Account]),
    ],
    ViewStorageOverride("view-storage-override") => [
        (Verb::AccountUsage(AccountUsageVerb::View), None, [Account]),
    ],
    SetStorageOverride("set-storage-override") => [
        (Verb::AccountUsage(AccountUsageVerb::Update), None, [Account]),
    ],
    ClearStorageOverride("clear-storage-override") => [
        (Verb::AccountUsage(AccountUsageVerb::Update), None, [Account]),
    ],
    ViewMemoryOverride("view-memory-override") => [
        (Verb::AccountUsage(AccountUsageVerb::View), None, [Account]),
    ],
    SetMemoryOverride("set-memory-override") => [
        (Verb::AccountUsage(AccountUsageVerb::Update), None, [Account]),
    ],
    ClearMemoryOverride("clear-memory-override") => [
        (Verb::AccountUsage(AccountUsageVerb::Update), None, [Account]),
    ],
    ViewApplication("view-application") => [
        (Verb::Application(ApplicationVerb::View), None, [Application]),
    ],
    UpdateApplication("update-application") => [
        (Verb::Application(ApplicationVerb::Update), None, [Application]),
    ],
    DeleteApplication("delete-application") => [
        (Verb::Application(ApplicationVerb::Delete), None, [Application]),
    ],
    /// The applications of an account, each decided as `view-application`.
    ListApplications("list-applications") => [
        (Verb::Application(ApplicationVerb::View), None, [Account]),
    ]
        rows ViewApplication,
    ViewEnvironment("view-environment") => [
        (Verb::Environment(EnvironmentVerb::View), None, [Environment]),
    ],
    UpdateEnvironment("update-environment") => [
        (Verb::Environment(EnvironmentVerb::Update), None, [Environment]),
    ],
    DeleteEnvironment("delete-environment") => [
        (Verb::Environment(EnvironmentVerb::Delete), None, [Environment]),
    ],
    /// The environments of an application, each decided as `view-environment`.
    ListEnvironments("list-environments") => [
        (Verb::Environment(EnvironmentVerb::View), None, [Application]),
    ]
        rows ViewEnvironment,
    /// The environments that the caller's account may see, in every account, each decided as
    /// `view-environment`.
    ListVisibleEnvironments("list-visible-environments") => [
        (Verb::Environment(EnvironmentVerb::View), None, [Account]),
    ]
        rows ViewEnvironment,
    RollbackEnvironment("rollback-environment") => [
        (Verb::Environment(EnvironmentVerb::Rollback), None, [Environment]),
    ],
    ListEnvironmentDeployments("list-environment-deployments") => [
        (Verb::Environment(EnvironmentVerb::ViewDeployment), None, [Environment]),
    ],
    /// One deployment of an environment; the resource is its revision.
    ViewEnvironmentDeployment("view-environment-deployment") => [
        (Verb::Environment(EnvironmentVerb::ViewDeployment), Revision, [Environment]),
    ],
    /// The plan of the staged deployment.
    ViewEnvironmentDeploymentPlan("view-environment-deployment-plan") => [
        (Verb::Environment(EnvironmentVerb::ViewDeploymentPlan), None, [Environment]),
    ],
    /// The summary of one deployment; the resource is its revision.
    ViewDeploymentSummary("view-deployment-summary") => [
        (Verb::Environment(EnvironmentVerb::ViewDeploymentPlan), Revision, [Environment]),
    ],
    /// A deployed agent type; the resource is its name.
    ViewDeployedAgentType("view-deployed-agent-type") => [
        (Verb::Environment(EnvironmentVerb::ViewAgentTypes), Name, [Environment]),
    ],
    ListDeployedAgentTypes("list-deployed-agent-types") => [
        (Verb::Environment(EnvironmentVerb::ViewAgentTypes), None, [Environment]),
    ],
    /// A deployed tool; the resource is its name.
    ViewDeployedTool("view-deployed-tool") => [
        (Verb::Environment(EnvironmentVerb::ViewTools), Name, [Environment]),
    ],
    ListDeployedTools("list-deployed-tools") => [
        (Verb::Environment(EnvironmentVerb::ViewTools), None, [Environment]),
    ],
    ListDeployedToolMiddlewares("list-deployed-tool-middlewares") => [
        (Verb::Environment(EnvironmentVerb::ViewTools), None, [Environment]),
    ],
    ViewComponent("view-component") => [(Verb::Component(ComponentVerb::View), None, [Component])],
    /// One revision of a component; the resource is the revision.
    ViewComponentRevision("view-component-revision") => [
        (Verb::Component(ComponentVerb::View), Revision, [Component]),
    ],
    CreateComponent("create-component") => [
        (Verb::Component(ComponentVerb::Create), None, [Component]),
    ],
    UpdateComponent("update-component") => [
        (Verb::Component(ComponentVerb::Update), None, [Component]),
    ],
    DeleteComponent("delete-component") => [
        (Verb::Component(ComponentVerb::Delete), None, [Component]),
    ],
    /// The components of an environment, each decided as `view-component`.
    ListComponents("list-components") => [
        (Verb::Component(ComponentVerb::View), None, [Environment]),
    ]
        rows ViewComponent,
    /// Staging an initial agent file for a later deployment of the environment.
    UploadInitialAgentFile("upload-initial-agent-file") => [
        (Verb::Environment(EnvironmentVerb::Deploy), None, [Environment]),
    ],
    /// A host registration; the resource is the host.
    ViewHostRegistration("view-host-registration") => [
        (Verb::EnvironmentDomainRegistration(EnvironmentDomainRegistrationVerb::View), Name, [Environment]),
    ],
    DeleteHostRegistration("delete-host-registration") => [
        (Verb::EnvironmentDomainRegistration(EnvironmentDomainRegistrationVerb::Delete), Name, [Environment]),
    ],
    /// The host registrations of an environment, each decided as `view-host-registration` on its
    /// host.
    ListHostRegistrations("list-host-registrations") => [
        (Verb::EnvironmentDomainRegistration(EnvironmentDomainRegistrationVerb::View), All, [Environment]),
    ]
        rows ViewHostRegistration,
    /// An HTTP API deployment; the resource is its domain.
    ViewHttpApiDeployment("view-http-api-deployment") => [
        (Verb::Environment(EnvironmentVerb::ViewDeployment), Name, [Environment]),
    ],
    /// One revision of an HTTP API deployment; the resource is the revision.
    ViewHttpApiDeploymentRevision("view-http-api-deployment-revision") => [
        (Verb::Environment(EnvironmentVerb::ViewDeployment), Revision, [HttpApiDeployment]),
    ],
    /// Each row decided as `view-http-api-deployment`.
    ListHttpApiDeployments("list-http-api-deployments") => [
        (Verb::Environment(EnvironmentVerb::ViewDeployment), All, [Environment]),
    ]
        rows ViewHttpApiDeployment,
    CreateHttpApiDeployment("create-http-api-deployment") => [
        (Verb::Environment(EnvironmentVerb::Deploy), Name, [Environment]),
    ],
    UpdateHttpApiDeployment("update-http-api-deployment") => [
        (Verb::Environment(EnvironmentVerb::Deploy), Name, [Environment]),
    ],
    DeleteHttpApiDeployment("delete-http-api-deployment") => [
        (Verb::Environment(EnvironmentVerb::Deploy), Name, [Environment]),
    ],
    /// An MCP deployment; the resource is its domain.
    ViewMcpDeployment("view-mcp-deployment") => [
        (Verb::Environment(EnvironmentVerb::ViewDeployment), Name, [Environment]),
    ],
    /// One revision of an MCP deployment; the resource is the revision.
    ViewMcpDeploymentRevision("view-mcp-deployment-revision") => [
        (Verb::Environment(EnvironmentVerb::ViewDeployment), Revision, [McpDeployment]),
    ],
    /// Each row decided as `view-mcp-deployment`.
    ListMcpDeployments("list-mcp-deployments") => [
        (Verb::Environment(EnvironmentVerb::ViewDeployment), All, [Environment]),
    ]
        rows ViewMcpDeployment,
    CreateMcpDeployment("create-mcp-deployment") => [
        (Verb::Environment(EnvironmentVerb::Deploy), Name, [Environment]),
    ],
    UpdateMcpDeployment("update-mcp-deployment") => [
        (Verb::Environment(EnvironmentVerb::Deploy), Name, [Environment]),
    ],
    DeleteMcpDeployment("delete-mcp-deployment") => [
        (Verb::Environment(EnvironmentVerb::Deploy), Name, [Environment]),
    ],
    /// A permission share of its owner account; the resource is its name.
    ViewPermissionShare("view-permission-share") => [
        (Verb::AccountPermissionShare(AccountPermissionShareVerb::View), Name, [Account]),
    ],
    CreatePermissionShare("create-permission-share") => [
        (Verb::AccountPermissionShare(AccountPermissionShareVerb::Create), Name, [Account]),
    ],
    UpdatePermissionShare("update-permission-share") => [
        (Verb::AccountPermissionShare(AccountPermissionShareVerb::Update), Name, [Account]),
    ],
    DeletePermissionShare("delete-permission-share") => [
        (Verb::AccountPermissionShare(AccountPermissionShareVerb::Delete), Name, [Account]),
    ],
    /// The shares that an account owns or receives, each decided as `view-permission-share`.
    ListPermissionShares("list-permission-shares") => [
        (Verb::AccountPermissionShare(AccountPermissionShareVerb::View), All, [Account]),
    ]
        rows ViewPermissionShare,
    /// A resource definition; the resource is its name.
    ViewResourceDefinition("view-resource-definition") => [
        (Verb::Quota(QuotaVerb::View), Name, [Environment]),
    ],
    /// One revision of a resource definition; the resource is the revision.
    ViewResourceDefinitionRevision("view-resource-definition-revision") => [
        (Verb::Quota(QuotaVerb::View), Revision, [ResourceDefinition]),
    ],
    /// Each row decided as `view-resource-definition`.
    ListResourceDefinitions("list-resource-definitions") => [
        (Verb::Quota(QuotaVerb::View), All, [Environment]),
    ]
        rows ViewResourceDefinition,
    CreateResourceDefinition("create-resource-definition") => [
        (Verb::Quota(QuotaVerb::Create), Name, [Environment]),
    ],
    UpdateResourceDefinition("update-resource-definition") => [
        (Verb::Quota(QuotaVerb::Update), Name, [Environment]),
    ],
    DeleteResourceDefinition("delete-resource-definition") => [
        (Verb::Quota(QuotaVerb::Delete), Name, [Environment]),
    ],
    /// A retry policy; the resource is its name.
    ViewRetryPolicy("view-retry-policy") => [
        (Verb::Environment(EnvironmentVerb::ViewDeployment), Name, [Environment]),
    ],
    /// Each row decided as `view-retry-policy`.
    ListRetryPolicies("list-retry-policies") => [
        (Verb::Environment(EnvironmentVerb::ViewDeployment), All, [Environment]),
    ]
        rows ViewRetryPolicy,
    CreateRetryPolicy("create-retry-policy") => [
        (Verb::Environment(EnvironmentVerb::Deploy), Name, [Environment]),
    ],
    UpdateRetryPolicy("update-retry-policy") => [
        (Verb::Environment(EnvironmentVerb::Deploy), Name, [Environment]),
    ],
    DeleteRetryPolicy("delete-retry-policy") => [
        (Verb::Environment(EnvironmentVerb::Deploy), Name, [Environment]),
    ],
    /// A security scheme; the resource is its name.
    ViewSecurityScheme("view-security-scheme") => [
        (Verb::Environment(EnvironmentVerb::ViewDeployment), Name, [Environment]),
    ],
    /// Each row decided as `view-security-scheme`.
    ListSecuritySchemes("list-security-schemes") => [
        (Verb::Environment(EnvironmentVerb::ViewDeployment), All, [Environment]),
    ]
        rows ViewSecurityScheme,
    CreateSecurityScheme("create-security-scheme") => [
        (Verb::Environment(EnvironmentVerb::Deploy), Name, [Environment]),
    ],
    UpdateSecurityScheme("update-security-scheme") => [
        (Verb::Environment(EnvironmentVerb::Deploy), Name, [Environment]),
    ],
    DeleteSecurityScheme("delete-security-scheme") => [
        (Verb::Environment(EnvironmentVerb::Deploy), Name, [Environment]),
    ],
    /// Consent and other MCP OAuth administration under a security scheme; the resource is the
    /// scheme.
    ManageMcpOauth("manage-mcp-oauth") => [
        (Verb::Environment(EnvironmentVerb::Deploy), Name, [Environment]),
    ],
    /// Inspecting an MCP import of the current deployment.
    InspectMcpImport("inspect-mcp-import") => [
        (Verb::Environment(EnvironmentVerb::View), None, [Environment]),
        (Verb::Environment(EnvironmentVerb::ViewDeployment), None, [Environment]),
        (Verb::Environment(EnvironmentVerb::ViewTools), None, [Environment]),
    ] linked by [SameTarget(0, 1), SameTarget(1, 2)],
    /// Previewing an MCP import before a deployment.
    PreviewMcpImport("preview-mcp-import") => [
        (Verb::Environment(EnvironmentVerb::View), None, [Environment]),
        (Verb::Environment(EnvironmentVerb::Deploy), None, [Environment]),
        (Verb::Environment(EnvironmentVerb::ViewTools), None, [Environment]),
    ] linked by [SameTarget(0, 1), SameTarget(1, 2)],
    /// Listing the cards of an account takes the account-wide card inspection.
    ListAccountCards("list-account-cards") => [
        (Verb::Card(CardVerb::Inspect), All, [Account]),
    ],
    /// Listing the deletion holds of an account takes the account's view.
    ListAccountDeletionHolds("list-account-deletion-holds") => [
        (Verb::Account(AccountVerb::View), None, [Account]),
    ],
}

/// One part of an operation: a verb, the resource it asks for, and the target it names. The class
/// comes from the verb.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(rename_all = "camelCase")]
pub struct OperationPart {
    pub verb: Verb,
    pub resource: Resource,
    pub target: Target,
}

impl OperationPart {
    pub fn new(verb: impl Into<Verb>, resource: Resource, target: Target) -> Self {
        Self {
            verb: verb.into(),
            resource,
            target,
        }
    }

    pub fn class(&self) -> Class {
        self.verb.class()
    }
}

/// One operation of the catalog with its parts. Every constructor, and every decoder, checks the
/// parts against the catalog, so an operation never misses a part, adds one, names a target or a
/// resource of another kind, or has parts that name different entities where the catalog links
/// them.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "OperationRecord", into = "OperationRecord")]
pub struct Operation {
    name: CatalogOperation,
    parts: Vec<OperationPart>,
}

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum OperationShapeError {
    #[error("{operation} has {expected} parts, not {actual}")]
    PartCount {
        operation: &'static str,
        expected: usize,
        actual: usize,
    },
    #[error("part {index} of {operation} must be {expected}, not {actual}")]
    Verb {
        operation: &'static str,
        index: usize,
        expected: Verb,
        actual: Verb,
    },
    #[error("part {index} of {operation} takes a resource of kind {expected:?}, not {actual:?}")]
    Resource {
        operation: &'static str,
        index: usize,
        expected: ResourceKind,
        actual: ResourceKind,
    },
    #[error("part {index} of {operation} cannot target {actual:?}")]
    Target {
        operation: &'static str,
        index: usize,
        actual: TargetKind,
    },
    #[error("part {index} of {operation} cannot target an entity whose owner is {actual:?}")]
    Owner {
        operation: &'static str,
        index: usize,
        actual: Option<OwnerKind>,
    },
    #[error("{operation} needs {link}")]
    Link {
        operation: &'static str,
        link: PartLink,
    },
    #[error("{operation} is not a listing, so it has no rows")]
    NoRows { operation: &'static str },
}

impl Operation {
    /// An operation whose parts match the catalog, in the catalog's order, and have what the
    /// catalog's links ask for.
    pub fn new(
        name: CatalogOperation,
        parts: Vec<OperationPart>,
    ) -> Result<Self, OperationShapeError> {
        let shapes = name.parts();
        if shapes.len() != parts.len() {
            return Err(OperationShapeError::PartCount {
                operation: name.name(),
                expected: shapes.len(),
                actual: parts.len(),
            });
        }
        for (index, (shape, part)) in shapes.iter().zip(&parts).enumerate() {
            if shape.verb != part.verb {
                return Err(OperationShapeError::Verb {
                    operation: name.name(),
                    index,
                    expected: shape.verb,
                    actual: part.verb,
                });
            }
            if shape.resource != part.resource.kind() {
                return Err(OperationShapeError::Resource {
                    operation: name.name(),
                    index,
                    expected: shape.resource,
                    actual: part.resource.kind(),
                });
            }
            if !shape.targets.contains(&part.target.kind()) {
                return Err(OperationShapeError::Target {
                    operation: name.name(),
                    index,
                    actual: part.target.kind(),
                });
            }
            if !shape.owners.is_empty() {
                let owner = part.target.owner_kind();
                if !owner.is_some_and(|owner| shape.owners.contains(&owner)) {
                    return Err(OperationShapeError::Owner {
                        operation: name.name(),
                        index,
                        actual: owner,
                    });
                }
            }
        }
        for link in name.links() {
            if !link.holds(&parts) {
                return Err(OperationShapeError::Link {
                    operation: name.name(),
                    link: *link,
                });
            }
        }
        Ok(Self { name, parts })
    }

    /// An operation of one part, with the verb that the catalog gives it.
    pub fn single(
        name: CatalogOperation,
        resource: Resource,
        target: Target,
    ) -> Result<Self, OperationShapeError> {
        let verb = match name.parts() {
            [shape] => shape.verb,
            shapes => {
                return Err(OperationShapeError::PartCount {
                    operation: name.name(),
                    expected: shapes.len(),
                    actual: 1,
                });
            }
        };
        Self::new(name, vec![OperationPart::new(verb, resource, target)])
    }

    /// Hosted exec: `agent : exec` on the hosting agent, then `tool : invoke` on the tool.
    pub fn hosted_exec(
        agent: AgentTarget,
        tool: ToolTarget,
        command: String,
    ) -> Result<Self, OperationShapeError> {
        Self::new(
            CatalogOperation::HostedExec,
            vec![
                OperationPart::new(AgentVerb::Exec, Resource::None, Target::Agent(agent)),
                OperationPart::new(
                    ToolVerb::Invoke,
                    Resource::Command(command),
                    Target::Tool(tool),
                ),
            ],
        )
    }

    /// The decision of one row of this listing: the listing's row operation on `target`, with the
    /// listing's resource. A row of another kind than the row operation targets is refused, and so
    /// is every row of an operation that is not a listing.
    pub fn row(&self, target: Target) -> Result<Operation, OperationShapeError> {
        let row = self
            .name
            .row_operation()
            .ok_or(OperationShapeError::NoRows {
                operation: self.name.name(),
            })?;
        let resource = self
            .parts
            .first()
            .map_or(Resource::None, |part| part.resource.clone());
        Self::single(row, resource, target)
    }

    /// The decision of one row of this listing on `target`, with the row's own `resource`: a
    /// listing of every resource (`All`) decides each row on the one resource that the row is, as
    /// a listing of hosts decides each host. The row operation's shape checks the resource.
    pub fn row_with_resource(
        &self,
        target: Target,
        resource: Resource,
    ) -> Result<Operation, OperationShapeError> {
        let row = self
            .name
            .row_operation()
            .ok_or(OperationShapeError::NoRows {
                operation: self.name.name(),
            })?;
        Self::single(row, resource, target)
    }

    pub fn name(&self) -> CatalogOperation {
        self.name
    }

    pub fn parts(&self) -> &[OperationPart] {
        &self.parts
    }
}

impl Display for CatalogOperation {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// The stored form of an [`Operation`], before its parts are checked against the catalog.
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "full", derive(desert_rust::BinaryCodec))]
#[cfg_attr(feature = "full", desert(evolution()))]
#[serde(rename_all = "camelCase")]
pub(super) struct OperationRecord {
    pub(super) name: CatalogOperation,
    pub(super) parts: Vec<OperationPart>,
}

impl TryFrom<OperationRecord> for Operation {
    type Error = OperationShapeError;

    fn try_from(record: OperationRecord) -> Result<Self, Self::Error> {
        Operation::new(record.name, record.parts)
    }
}

impl From<Operation> for OperationRecord {
    fn from(operation: Operation) -> Self {
        OperationRecord {
            name: operation.name,
            parts: operation.parts,
        }
    }
}

#[cfg(feature = "full")]
impl desert_rust::BinarySerializer for Operation {
    fn serialize<Output: desert_rust::BinaryOutput>(
        &self,
        context: &mut desert_rust::SerializationContext<Output>,
    ) -> desert_rust::Result<()> {
        desert_rust::BinarySerializer::serialize(&OperationRecord::from(self.clone()), context)
    }
}

#[cfg(feature = "full")]
impl desert_rust::BinaryDeserializer for Operation {
    fn deserialize(
        context: &mut desert_rust::DeserializationContext<'_>,
    ) -> desert_rust::Result<Self> {
        let record: OperationRecord = desert_rust::BinaryDeserializer::deserialize(context)?;
        Operation::try_from(record)
            .map_err(|error| desert_rust::Error::DeserializationFailure(error.to_string()))
    }
}
