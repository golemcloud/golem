/**
 * Host interface for enumerating and searching for agent oplogs
 */
declare module 'golem:api/oplog@1.5.0' {
  import * as golemApi150Context from 'golem:api/context@1.5.0';
  import * as golemApi150Host from 'golem:api/host@1.5.0';
  import * as golemApi150Retry from 'golem:api/retry@1.5.0';
  import * as golemCore200Types from 'golem:core/types@2.0.0';
  import * as wasiClocks030SystemClock from 'wasi:clocks/system-clock@0.3.0';
  import * as wasiClocks030Types from 'wasi:clocks/types@0.3.0';
  /**
   * Enriches raw oplog entries into public oplog entries by resolving oplog payloads
   * and augmenting entries with component metadata and attribution. The attribution can read
   * the `start` entries of the entity invocations that own an entry, also when they are not
   * in `entries`, so the oplog grant of the caller must cover them. The call fails with the
   * error `the agent of the oplog read was not found` when the agent was deleted, or deleted
   * and created again under the same ID, after the grant check of the call.
   * @throws string
   */
  export function enrichOplogEntries(environmentId: EnvironmentId, agentId: AgentId, entries: [OplogIndex, OplogEntry][], componentRevision: ComponentRevision): Promise<AttributedPublicOplogEntry[]>;
  export class GetOplog {
    constructor(agentId: AgentId, start: OplogIndex);
    /**
     * A batch is refused with `permission-denied` when the oplog grant of the caller does
     * not cover an entry that the batch reads, also a `start` entry outside the batch that
     * the attribution of an entry reads. A batch fails with `agent-not-found` when the
     * agent does not exist, or when it is another incarnation than the one that the first
     * batch read.
     * @throws OplogReadError
     */
    getNext(): Promise<AttributedPublicOplogEntry[] | undefined>;
  }
  export class SearchOplog {
    constructor(agentId: AgentId, text: string);
    /**
     * A batch is refused with `permission-denied`, and fails with `agent-not-found`, like a
     * batch of `get-oplog`.
     * @throws OplogReadError
     */
    getNext(): Promise<[OplogIndex, AttributedPublicOplogEntry][] | undefined>;
  }
  export type Datetime = wasiClocks030SystemClock.Instant;
  export type AccountId = golemCore200Types.AccountId;
  export type CardId = golemCore200Types.CardId;
  export type SchemaGraph = golemCore200Types.SchemaGraph;
  export type SchemaValueTree = golemCore200Types.SchemaValueTree;
  export type TypedSchemaValue = golemCore200Types.TypedSchemaValue;
  export type RpcError = golemCore200Types.RpcError;
  export type ComponentRevision = golemApi150Host.ComponentRevision;
  export type OplogIndex = golemApi150Host.OplogIndex;
  export type EnvironmentId = golemApi150Host.EnvironmentId;
  export type Uuid = golemApi150Host.Uuid;
  export type AgentId = golemApi150Host.AgentId;
  export type Duration = wasiClocks030Types.Duration;
  export type Attribute = golemApi150Context.Attribute;
  export type AttributeValue = golemApi150Context.AttributeValue;
  export type SpanId = golemApi150Context.SpanId;
  export type TraceId = golemApi150Context.TraceId;
  export type RetryPredicate = golemApi150Retry.RetryPredicate;
  export type RetryPolicy = golemApi150Retry.RetryPolicy;
  export type NamedRetryPolicy = golemApi150Retry.NamedRetryPolicy;
  /**
   * Whether an agent is durable (persistent oplog) or ephemeral.
   * This mirrors the agent-mode enum in golem:agent/common@1.5.0; it is duplicated here to avoid
   * a circular WIT package dependency between golem:api and golem:agent.
   */
  export type AgentMode = "durable" | "ephemeral";
  /**
   * Index into a retry-policy-state's node list
   */
  export type StateNodeIndex = number;
  export type CountBoxState = {
    attempts: number;
    inner: StateNodeIndex;
  };
  export type AndThenState = {
    left: StateNodeIndex;
    right: StateNodeIndex;
    onRight: boolean;
  };
  export type PairState = {
    left: StateNodeIndex;
    right: StateNodeIndex;
  };
  export type StateNode =
  /** Counter-based state (e.g. periodic, exponential, fibonacci). */
  {
    tag: 'counter'
    val: number
  } |
  /** Terminal state — policy has given up. */
  {
    tag: 'terminal'
  } |
  /** Wrapper state delegating to an inner policy state. */
  {
    tag: 'wrapper'
    val: StateNodeIndex
  } |
  /** Count-box state with attempt tracking. */
  {
    tag: 'count-box'
    val: CountBoxState
  } |
  /** And-then sequential composition state. */
  {
    tag: 'and-then'
    val: AndThenState
  } |
  /** Pair state for union/intersect composition. */
  {
    tag: 'pair'
    val: PairState
  };
  /**
   * Persistent state of a retry policy across retry attempts.
   * Root is nodes[0]. Children referenced by state-node-index.
   */
  export type RetryPolicyState = {
    nodes: StateNode[];
  };
  export type PluginInstallationId = {
    uuid: Uuid;
  };
  export type WrappedFunctionType =
  /**
   * The side-effect reads from the agent's local state (for example local file system,
   * random generator, etc.)
   */
  {
    tag: 'read-local'
  } |
  /** The side-effect writes to the agent's local state (for example local file system) */
  {
    tag: 'write-local'
  } |
  /** The side-effect reads from external state (for example a key-value store) */
  {
    tag: 'read-remote'
  } |
  /** The side-effect manipulates external state (for example an RPC call) */
  {
    tag: 'write-remote'
  };
  export type PluginInstallationDescription = {
    installationId: PluginInstallationId;
    installationName: string;
    pluginPriority: number;
    pluginName: string;
    pluginVersion: string;
    parameters: [string, string][];
  };
  export type RawLocalAgentConfigEntry = {
    path: string[];
    value: SchemaValueTree;
  };
  export type LocalAgentConfigEntry = {
    path: string[];
    value: TypedSchemaValue;
  };
  export type OwnerKind = "component-agent" | "oplog-processor" | "standalone-tool";
  /**
   * Identifies a durable call by its place in a call order.
   * `anchor` is the oplog index of the record that numbers the call: the agent invocation, the
   * entity invocation or the parent custom durable invocation that made it. `ordinal` is the
   * place of the call among the calls numbered under `anchor`, starting at 0.
   */
  export type DurableInvocationId = {
    anchor: OplogIndex;
    ordinal: bigint;
  };
  export type SpanKind = "internal" | "client" | "server";
  export type SpanOutcome = "completed" | "failed" | "cancelled" | "abandoned" | "denied";
  export type SpanLink = {
    traceId: TraceId;
    spanId: SpanId;
    traceStates: string[];
  };
  /**
   * The span name remains in the `name` attribute. An embedded opening must
   * be explicitly closed; invocation boundaries do not close it automatically.
   */
  export type SpanStarted = {
    spanId: SpanId;
    traceId: TraceId;
    traceStates: string[];
    parentSpanId?: SpanId;
    links: SpanLink[];
    startedAt: Datetime;
    attributes: Attribute[];
    kind: SpanKind;
  };
  /**
   * Parameters of an enriched durable host-call `start` entry.
   * The recorded `request` payload of every durable host call — including
   * durable P3 async calls such as HTTP send/consume-body, sockets, keyvalue,
   * and blobstore operations — surfaces as a generic `typed-schema-value`
   * tree, identified by `function-name`; there are no per-interface named WIT
   * variants for the payload shapes.
   * For HTTP send, WebSocket connect and durable stream read and append, the
   * public request's `substitutions` field is a `list<string>` in recorded
   * order. Each item is a label of the form `‹secret <path> r<revision>›`.
   * The raw request carries the structured metadata in its opaque payload.
   * `denial` is the reason the host denied the call before it ran. A denied
   * call never runs its operation, and its `end` holds the denied response.
   */
  export type StartParameters = {
    timestamp: Datetime;
    parentStartIndex?: OplogIndex;
    functionName: string;
    invocationId?: DurableInvocationId;
    observationalOwner?: OplogIndex;
    request?: TypedSchemaValue;
    durableFunctionType: WrappedFunctionType;
    spanStarted?: SpanStarted;
    denial?: string;
  };
  /**
   * A compact close records the outcome but no error-message payload. Consumers
   * must not decode the opaque host request to manufacture one.
   */
  export type SpanFinished = {
    spanId: SpanId;
    finishedAt: Datetime;
    outcome: SpanOutcome;
  };
  /**
   * Parameters of an enriched durable host-call `cancelled` entry. Like the
   * `start` `request`, the optional recorded `partial` result surfaces as a
   * generic `typed-schema-value` tree (no per-interface named WIT variants).
   */
  export type CancelledParameters = {
    timestamp: Datetime;
    startIndex: OplogIndex;
    partial?: TypedSchemaValue;
    spanFinished?: SpanFinished;
  };
  /**
   * Attributes applied by `end` before the span is closed.
   */
  export type SpanAttributes = {
    spanId: SpanId;
    attributes: Attribute[];
  };
  /**
   * Parameters of an enriched durable host-call `end` entry. Like the
   * `start` `request`, the recorded `response` payload surfaces as a generic
   * `typed-schema-value` tree (no per-interface named WIT variants).
   */
  export type EndParameters = {
    timestamp: Datetime;
    startIndex: OplogIndex;
    response?: TypedSchemaValue;
    forcedCommit: boolean;
    spanFinished?: SpanFinished;
    spanAttributes?: SpanAttributes;
  };
  /**
   * Parameters of a `completion-discarded` entry: the durable host call started at
   * `start-index` completed successfully (its `end` entry was persisted) but the response
   * was never delivered to the agent, because the agent dropped the call's completion
   * future after the `end` was already recorded.
   */
  export type CompletionDiscardedParameters = {
    timestamp: Datetime;
    startIndex: OplogIndex;
  };
  /**
   * Parameters of a `completion-delivered` entry: the successful result of the durable host
   * call started at `start-index` was handed to the agent at this point in the recorded
   * execution. Replay may prepare the recorded host result earlier, but does not hand it to the
   * agent until this marker and prevents later oplog entries from advancing until that handoff.
   */
  export type CompletionDeliveredParameters = {
    timestamp: Datetime;
    startIndex: OplogIndex;
  };
  /**
   * Parameters of a `filesystem-ordering-point` entry: the ordering point `point` of the
   * filesystem operation anchored at the `start` at `anchor` (its effect on the agent's
   * shared filesystem, or the delivery of its result) took place here. No file data is
   * recorded; replay runs the ordering point at this position, so effects on the shared
   * filesystem keep their recorded order across overlapping invocations.
   */
  export type FilesystemOrderingPointParameters = {
    timestamp: Datetime;
    anchor: OplogIndex;
    point: bigint;
  };
  /**
   * Parameters of an `invocation-cancel-requested` entry: a request to cancel the running
   * invocation `invocation-id` cooperatively was recorded. The request is a flag on the
   * invocation; the invocation keeps running until its code ends it.
   */
  export type InvocationCancelRequestedParameters = {
    timestamp: Datetime;
    invocationId: Uuid;
    entityParentStartIndex?: OplogIndex;
  };
  export type AwaitedRpcParameters = {
    timestamp: Datetime;
    invocationId: Uuid;
    recordKind: string;
  };
  /**
   * Parameters of an `invocation-cancel-delivered` entry: the cancel request of the
   * invocation `invocation-id` was delivered to the agent at this point in the recorded
   * execution.
   */
  export type InvocationCancelDeliveredParameters = {
    timestamp: Datetime;
    invocationId: Uuid;
  };
  export type LocalSpanData = {
    spanId: SpanId;
    start: Datetime;
    parent?: SpanId;
    /** Optionally an index of the invocation-context field within agent-invocation */
    linkedContext?: bigint;
    attributes: Attribute[];
    inherited: boolean;
  };
  export type ExternalSpanData = {
    spanId: SpanId;
  };
  export type SpanData =
  {
    tag: 'local-span'
    val: LocalSpanData
  } |
  {
    tag: 'external-span'
    val: ExternalSpanData
  };
  export type WalletVersionToken = {
    walletIdHash: Uint8Array;
    generation: bigint;
  };
  export type PublicInvocationWalletPin = {
    walletToken: WalletVersionToken;
    scopeCardId?: CardId;
  };
  export type RawInvocationWalletPin = {
    walletToken: WalletVersionToken;
    pinnedCardIds: CardId[];
    scopeCardId?: CardId;
  };
  export type AgentInvocationReturnedParameters = {
    timestamp: Datetime;
    invocationId: Uuid;
    result: TypedSchemaValue;
    methodName?: string;
    componentRevision: bigint;
  };
  export type AgentInvocationFailedParameters = {
    timestamp: Datetime;
    invocationId: Uuid;
    error: string;
    startIndex: OplogIndex;
    /**
     * The error was recorded at the export's return: the invocation's background work
     * drains after this entry, and an `agent-invocation-settled` entry closes the invocation.
     * When false, this entry closes the invocation, unless an entity body recorded it: such
     * an entry ends only that entity body.
     */
    awaitsSettlement: boolean;
  };
  export type AgentInvocationSettledParameters = {
    timestamp: Datetime;
    invocationId: Uuid;
    consumedFuel: bigint;
  };
  export type OplogErrorKind = "invocation" | "recovery";
  export type ErrorParameters = {
    timestamp: Datetime;
    kind: OplogErrorKind;
    /** The invocation whose work failed; absent for a `recovery` error, and for an `invocation` error recorded while no invocation runs. */
    invocationId?: Uuid;
    error: string;
    retryFrom: OplogIndex;
    /** Persistent retry policy state, if a semantic retry policy is active. */
    retryPolicyState?: RetryPolicyState;
    /** When the failed host call retries, for an in-function retry. */
    retryAt?: Datetime;
    /** The start of the host call that waits until `retry-at`. */
    retryingStartIndex?: OplogIndex;
  };
  export type OplogRegion = {
    start: OplogIndex;
    end: OplogIndex;
  };
  /**
   * Parameters for a set-retry-policy oplog entry.
   */
  export type SetRetryPolicyParameters = {
    timestamp: Datetime;
    /** The durable invocation id of the guest import that made the change */
    invocationId?: DurableInvocationId;
    policy: NamedRetryPolicy;
  };
  /**
   * Parameters for a remove-retry-policy oplog entry.
   */
  export type RemoveRetryPolicyParameters = {
    timestamp: Datetime;
    /** The durable invocation id of the guest import that made the change */
    invocationId?: DurableInvocationId;
    name: string;
  };
  export type QueuedCardEventInstall = {
    cardId: CardId;
  };
  export type QueuedCardEventRevoke = {
    cardId: CardId;
  };
  export type QueuedCardEvent =
  {
    tag: 'install'
    val: QueuedCardEventInstall
  } |
  {
    tag: 'revoke'
    val: QueuedCardEventRevoke
  };
  /**
   * Parameters for a card-event-queued oplog entry.
   */
  export type CardEventQueuedParameters = {
    timestamp: Datetime;
    event: QueuedCardEvent;
  };
  /**
   * Parameters for a card-installed oplog entry.
   */
  export type CardInstalledParameters = {
    timestamp: Datetime;
    queuedEventIndex?: OplogIndex;
    cardId: CardId;
    walletGeneration: bigint;
  };
  /**
   * Raw parameters for a card-installed oplog entry.
   */
  export type RawCardInstalledParameters = {
    timestamp: Datetime;
    queuedEventIndex?: OplogIndex;
    card: Uint8Array;
    walletGeneration: bigint;
  };
  export type CardInstallFailure = "card-revoked" | "not-found" | "recipient-mismatch" | "not-permitted";
  /**
   * Parameters for a card-install-failed oplog entry.
   */
  export type CardInstallFailedParameters = {
    timestamp: Datetime;
    queuedEventIndex: OplogIndex;
    cardId: CardId;
    reason: CardInstallFailure;
  };
  /**
   * Parameters for a card-revoked oplog entry.
   */
  export type CardRevokedParameters = {
    timestamp: Datetime;
    queuedEventIndex: OplogIndex;
    cardId: CardId;
    walletGeneration: bigint;
  };
  /**
   * Parameters for a card-expired oplog entry.
   */
  export type CardExpiredParameters = {
    timestamp: Datetime;
    cardId: CardId;
    walletGeneration: bigint;
  };
  /**
   * Identifies which host-owned stream a host-stream-frame oplog entry belongs to.
   * The kind determines how the entry's payload is interpreted.
   */
  export type HostStreamKind = "p3-http-request-body";
  /**
   * Parameters for a host-stream-frame oplog entry: a durably recorded frame of a
   * host-owned stream (e.g. the outgoing request body of a P3 HTTP client send),
   * attached to the durable host call identified by its start entry's index.
   */
  export type HostStreamFrameParameters = {
    timestamp: Datetime;
    parentStartIndex: OplogIndex;
    kind: HostStreamKind;
    payload: TypedSchemaValue;
  };
  /**
   * A consumed attachment read with inline observation metadata.
   */
  export type ToolAttachmentReadParameters = {
    timestamp: Datetime;
    observation: TypedSchemaValue;
    payload?: Uint8Array;
  };
  /**
   * An effective attachment control transition without a byte payload.
   */
  export type ToolAttachmentControlParameters = {
    timestamp: Datetime;
    attachment: TypedSchemaValue;
    transition: TypedSchemaValue;
  };
  /**
   * A public durable-stream producer record rendered as a typed schema value.
   */
  export type DurableStreamRecordParameters = {
    timestamp: Datetime;
    record: TypedSchemaValue;
  };
  /**
   * The (issuer, subject) pair of a principal. golem:agent imports golem:api, so this
   * interface cannot use golem:agent/common.principal-ref; this record has the same fields.
   */
  export type PublicPrincipalRef = {
    issuer: string;
    subject: string;
  };
  export type PublicAccountAuthentication = "api-token" | "bootstrap-token" | "sign-in";
  /**
   * A user, authenticated by a sign-in provider: the provider's pair. The oplog never gives
   * a user's claims to a guest.
   */
  export type PublicUserPrincipal = {
    pair: PublicPrincipalRef;
    authenticatedAt: Datetime;
  };
  /**
   * An account: (Golem issuer, "account:<account-id>").
   */
  export type PublicAccountPrincipal = {
    pair: PublicPrincipalRef;
    accountId: AccountId;
    authentication: PublicAccountAuthentication;
  };
  /**
   * An agent: (Golem issuer, "agent:<agent-id>/<fingerprint>").
   */
  export type PublicAgentPrincipal = {
    pair: PublicPrincipalRef;
    agentId: AgentId;
    agentType: string;
    environmentId: EnvironmentId;
  };
  /**
   * A tool: (Golem issuer, "tool:<environment-id>/<tool-name>").
   */
  export type PublicToolPrincipal = {
    pair: PublicPrincipalRef;
    environmentId: EnvironmentId;
    toolName: string;
  };
  /**
   * One principal, as Golem verified it. Every kind except anonymous has a pair.
   */
  export type PublicPrincipal =
  {
    tag: 'user'
    val: PublicUserPrincipal
  } |
  {
    tag: 'account'
    val: PublicAccountPrincipal
  } |
  {
    tag: 'agent'
    val: PublicAgentPrincipal
  } |
  {
    tag: 'tool'
    val: PublicToolPrincipal
  } |
  {
    tag: 'anonymous'
  };
  /**
   * A token that the request presented, and the pair of its maker. It never holds the
   * token's value.
   */
  export type PublicTokenProvenance = {
    id: Uuid;
    maker?: PublicPrincipalRef;
  };
  /**
   * Who started the chain, who made this call, and the tokens presented at the entry point.
   * Both roles are always present, also when they are the same principal.
   */
  export type PublicCaller = {
    original: PublicPrincipal;
    immediate: PublicPrincipal;
    tokens: PublicTokenProvenance[];
  };
  export type StandaloneToolInvocation = {
    toolName: string;
    commandPath: string[];
    invocationId: Uuid;
    caller: PublicCaller;
  };
  export type CreateParameters = {
    timestamp: Datetime;
    agentId: AgentId;
    /** The name of the agent's type. Owners without an agent type have none. */
    agentTypeName?: string;
    ownerKind: OwnerKind;
    agentMode: AgentMode;
    componentRevision: ComponentRevision;
    env: [string, string][];
    createdBy: AccountId;
    environmentId: EnvironmentId;
    parent?: AgentId;
    componentSize: bigint;
    initialTotalLinearMemorySize: bigint;
    initialActivePlugins: PluginInstallationDescription[];
    localAgentConfig: LocalAgentConfigEntry[];
    instanceId: Uuid;
    /**
     * Whether the agent is a never-live sandbox. A marked agent reports the
     * `sandboxed` status.
     */
    neverLive: boolean;
    standaloneTool?: StandaloneToolInvocation;
  };
  export type AgentInitializationParameters = {
    invocationId: Uuid;
    constructorParameters: TypedSchemaValue;
    traceId: string;
    traceStates: string[];
    invocationContext: SpanData[][];
    caller: PublicCaller;
  };
  export type AgentMethodInvocationParameters = {
    invocationId: Uuid;
    methodName: string;
    /**
     * Component-independent original-method-input diagnostic envelope, not the
     * executed method's input schema. Includes rejected captured JSON fields;
     * native values are typed and host capabilities are redacted before encoding.
     */
    functionInput: TypedSchemaValue;
    traceId: string;
    traceStates: string[];
    invocationContext: SpanData[][];
    caller: PublicCaller;
  };
  export type SaveSnapshotParameters = {
    caller: PublicCaller;
  };
  export type ProcessOplogEntriesParameters = {
    invocationId: Uuid;
    caller: PublicCaller;
  };
  export type ManualUpdateParameters = {
    targetRevision: ComponentRevision;
    /** Who requested the update. It is not the caller of the update's snapshot save. */
    requester: PublicCaller;
  };
  export type ExternalToolInvocationParameters = {
    invocationId: Uuid;
    toolName: string;
    commandPath: string[];
    input: TypedSchemaValue;
    traceId: string;
    traceStates: string[];
    invocationContext: SpanData[][];
    caller: PublicCaller;
  };
  /**
   * A header of a request that a webhook accepted
   */
  export type WebhookHeader = {
    name: string;
    value: Uint8Array;
  };
  /**
   * A request that a webhook accepted
   */
  export type WebhookRequest = {
    method: string;
    headers: WebhookHeader[];
    body: Uint8Array;
  };
  /**
   * The delivery of a request that a webhook accepted
   */
  export type WebhookDeliveryParameters = {
    invocationId: Uuid;
    webhookNumber: bigint;
    acceptedAt: Datetime;
    request: WebhookRequest;
    /** The provenance of the sender */
    caller: PublicCaller;
  };
  export type ToolInvocationResult = {
    result?: TypedSchemaValue;
  };
  export type ExternalToolResultParameters = {
    result: Result<ToolInvocationResult, RpcError>;
  };
  export type AgentInvocationOutputParameters = {
    output: TypedSchemaValue;
  };
  export type FallibleResultParameters = {
    error?: string;
  };
  export type SnapshotBasedUpdateParameters = {
    payload: Uint8Array;
    mimeType: string;
    /** The filesystem snapshot taken with the application snapshot, if any */
    filesystemSnapshot?: string;
  };
  export type UpdateDescription =
  /** Automatic update by replaying the oplog on the new version */
  {
    tag: 'auto-update'
  } |
  /** Automatic update assisted by the latest eligible periodic snapshot */
  {
    tag: 'snapshot-assisted-automatic'
  } |
  /** Custom update by loading a given snapshot on the new version */
  {
    tag: 'snapshot-based'
    val: SnapshotBasedUpdateParameters
  };
  export type PendingUpdateParameters = {
    timestamp: Datetime;
    targetRevision: ComponentRevision;
    description: UpdateDescription;
    updateAttemptIndex: OplogIndex;
    /** Who requested the update. It is never the caller of the update's snapshot save or load. */
    requester: PublicCaller;
  };
  export type SnapshotAssistedUpdateDetails = {
    pendingUpdateIndex: OplogIndex;
    sourceComponentRevision: ComponentRevision;
    sourceRevisionStartIndex: OplogIndex;
    snapshotIndex: OplogIndex;
  };
  export type SuccessfulUpdateParameters = {
    timestamp: Datetime;
    targetRevision: ComponentRevision;
    newComponentSize: bigint;
    newActivePlugins: PluginInstallationDescription[];
    snapshotAssistedDetails?: SnapshotAssistedUpdateDetails;
    /** The entries of the durable calls that the target revision's initializer made, if any */
    bootstrap?: OplogRegion;
  };
  /**
   * Why an update failed
   */
  export type UpdateFailureClass = "divergence" | "target-trap" | "not-replayable" | "target-rejected" | "interrupted" | "operational" | "drain-timeout" | "other";
  /**
   * A recovery replay from a loaded snapshot
   */
  export type ReplaySnapshotStart = {
    /** The oplog index of the loaded snapshot */
    snapshotIndex: OplogIndex;
    /**
     * The oplog indexes of the automatic snapshots that the recovery rejected before it, in
     * ascending order
     */
    rejectedSnapshots: OplogIndex[];
    /** The invocations whose tasks waited only on in-guest state when the snapshot was taken */
    parkedInvocations: number;
  };
  /**
   * Where a recovery replay started
   */
  export type ReplayStart =
  /** From a loaded snapshot */
  {
    tag: 'snapshot'
    val: ReplaySnapshotStart
  } |
  /**
   * Without a snapshot, after the recovery rejected the automatic snapshots at these oplog
   * indexes, in ascending order; empty when no snapshot was involved
   */
  {
    tag: 'full-replay'
    val: OplogIndex[]
  };
  /**
   * The identity of a recorded `Start`, or of the call that a replay made in its place
   */
  export type ReplayHostCall = {
    functionName: string;
    durableFunctionType: WrappedFunctionType;
    parentStartIndex?: OplogIndex;
    invocationId?: DurableInvocationId;
    observationalOwner?: OplogIndex;
    /** Whether the call carries a request: true for a durable call, false for a durable scope */
    carriesRequest: boolean;
    /** The request of the call, when it is known */
    request?: TypedSchemaValue;
  };
  /**
   * One step of a replay
   */
  export type ReplayStep =
  /** A host call */
  {
    tag: 'host-call'
    val: ReplayHostCall
  } |
  /** The end of an invocation */
  {
    tag: 'invocation-end'
  } |
  /** The end of the recorded history */
  {
    tag: 'end-of-history'
  } |
  /** Another step, which the text describes */
  {
    tag: 'other'
    val: string
  };
  /**
   * An identity field of a recorded `Start`, which a replayed host call must match
   */
  export type StartIdentityField = "function-name" | "function-type" | "invocation-id" | "observational-owner" | "request-presence" | "parent";
  /**
   * The first entry at which a replay did not reproduce the recorded execution
   */
  export type ReplayDivergence = {
    /** The oplog index of the first divergence */
    oplogIndex: OplogIndex;
    /** What the oplog holds at the index */
    expected: ReplayStep;
    /** What the replay did at the index */
    actual: ReplayStep;
    /** The identity fields on which the two steps differ; empty when the steps differ in kind */
    mismatched: StartIdentityField[];
    /** Where the replay that diverged started; none for a divergence outside a recovery replay */
    replayStart?: ReplayStart;
  };
  export type FailedSnapshotAssistedUpdateDetails = {
    pendingUpdateIndex: OplogIndex;
    sourceComponentRevision: ComponentRevision;
    sourceRevisionStartIndex: OplogIndex;
    snapshotIndex: OplogIndex;
  };
  export type FailedUpdateParameters = {
    timestamp: Datetime;
    targetRevision: ComponentRevision;
    details?: string;
    snapshotAssistedDetails?: FailedSnapshotAssistedUpdateDetails;
    updateAttemptIndex?: OplogIndex;
    /** Why the update failed */
    failureClass: UpdateFailureClass;
    /**
     * The first divergence from the recorded history, when the replay of the target diverged
     * at a recorded entry
     */
    divergence?: ReplayDivergence;
  };
  export type GrowMemoryParameters = {
    timestamp: Datetime;
    delta: bigint;
  };
  export type MemorySizeReconciledParameters = {
    timestamp: Datetime;
    bytes: bigint;
  };
  export type AgentResourceId = bigint;
  export type CreateResourceParameters = {
    timestamp: Datetime;
    id: AgentResourceId;
    name: string;
    owner: string;
  };
  export type DropResourceParameters = {
    timestamp: Datetime;
    id: AgentResourceId;
    name: string;
    owner: string;
  };
  export type LogLevel = "stdout" | "stderr" | "trace" | "debug" | "info" | "warn" | "error" | "critical";
  export type LogTraceContext = {
    traceId: TraceId;
    spanId: SpanId;
  };
  export type LogParameters = {
    timestamp: Datetime;
    /** The invocation that wrote the line; absent for a line written outside any invocation, such as in a snapshot save or load hook or in oplog processing. */
    invocationId?: Uuid;
    level: LogLevel;
    context: string;
    message: string;
    traceContext?: LogTraceContext;
  };
  export type ActivatePluginParameters = {
    timestamp: Datetime;
    plugin: PluginInstallationDescription;
    /** Who requested the activation */
    requester: PublicCaller;
  };
  export type DeactivatePluginParameters = {
    timestamp: Datetime;
    plugin: PluginInstallationDescription;
    /** Who requested the deactivation */
    requester: PublicCaller;
  };
  export type RevertParameters = {
    timestamp: Datetime;
    droppedRegion: OplogRegion;
    /**
     * The component revision that the agent runs the entries after the revert with: the
     * revision in effect at the end of the retained history.
     */
    restoredRevision: ComponentRevision;
    /** Who requested the revert */
    requester: PublicCaller;
  };
  export type ResumedParameters = {
    timestamp: Datetime;
    /**
     * Who asked for the start with a management resume; none for a start that no resume
     * asked for
     */
    requester?: PublicCaller;
  };
  /**
   * An accepted simulated crash and who requested it
   */
  export type SimulatedCrashParameters = {
    timestamp: Datetime;
    requester: PublicCaller;
  };
  /**
   * An accepted management resume that continues no interrupted invocation, and who requested it
   */
  export type ResumeRequestedParameters = {
    timestamp: Datetime;
    requester: PublicCaller;
  };
  /**
   * Why the owner removed a pending invocation without running it
   */
  export type PendingInvocationRemovalReason = "age" | "failed";
  export type CancelPendingInvocationParameters = {
    timestamp: Datetime;
    invocationId: Uuid;
    /** Who asked for the cancel; none for internal cleanup */
    requester?: PublicCaller;
    /** None for an ordinary cancellation or rejection */
    removalReason?: PendingInvocationRemovalReason;
  };
  export type BeginRemoteTransactionParameters = {
    timestamp: Datetime;
    transactionId: string;
  };
  export type RemoteTransactionParameters = {
    timestamp: Datetime;
    beginIndex: OplogIndex;
  };
  export type SnapshotData = {
    data: Uint8Array;
    mimeType: string;
  };
  export type LoadSnapshotParameters = {
    snapshot: SnapshotData;
    caller: PublicCaller;
  };
  export type AgentInvocation =
  {
    tag: 'agent-initialization'
    val: AgentInitializationParameters
  } |
  {
    tag: 'agent-method-invocation'
    val: AgentMethodInvocationParameters
  } |
  {
    tag: 'external-tool'
    val: ExternalToolInvocationParameters
  } |
  {
    tag: 'save-snapshot'
    val: SaveSnapshotParameters
  } |
  {
    tag: 'load-snapshot'
    val: LoadSnapshotParameters
  } |
  {
    tag: 'process-oplog-entries'
    val: ProcessOplogEntriesParameters
  } |
  {
    tag: 'manual-update'
    val: ManualUpdateParameters
  } |
  {
    tag: 'webhook-delivery'
    val: WebhookDeliveryParameters
  };
  export type SaveSnapshotResultParameters = {
    snapshot: SnapshotData;
  };
  export type AgentInvocationResult =
  {
    tag: 'agent-initialization'
    val: AgentInvocationOutputParameters
  } |
  {
    tag: 'agent-method'
    val: AgentInvocationOutputParameters
  } |
  {
    tag: 'external-tool'
    val: ExternalToolResultParameters
  } |
  {
    tag: 'manual-update'
  } |
  {
    tag: 'load-snapshot'
    val: FallibleResultParameters
  } |
  {
    tag: 'save-snapshot'
    val: SaveSnapshotResultParameters
  } |
  {
    tag: 'process-oplog-entries'
    val: FallibleResultParameters
  };
  export type AgentInvocationFinishedParameters = {
    timestamp: Datetime;
    invocationId: Uuid;
    result: AgentInvocationResult;
    methodName?: string;
    consumedFuel: bigint;
    componentRevision: bigint;
    /**
     * The result was recorded at the export's return: the invocation's background work
     * drains after this entry, and an `agent-invocation-settled` entry closes the invocation.
     * When false, this entry closes the invocation.
     */
    awaitsSettlement: boolean;
  };
  export type SnapshotParameters = {
    timestamp: Datetime;
    data: SnapshotData;
    /** The filesystem snapshot taken with the application snapshot, if any */
    filesystemSnapshot?: string;
    /** The entries of the durable calls that the running revision's initializer made, if any */
    bootstrap?: OplogRegion;
    /**
     * The invocations whose tasks waited only on in-guest state when the snapshot was taken.
     * The snapshot does not hold them.
     */
    parkedInvocations: number;
  };
  /**
   * The store holds the named filesystem snapshot from this point
   */
  export type SnapshotConfirmedParameters = {
    timestamp: Datetime;
    filesystemSnapshot: string;
  };
  /**
   * Replaces the rejected periodic snapshot indexes of this agent incarnation.
   */
  export type RawPeriodicSnapshotRejectionsParameters = {
    timestamp: Datetime;
    fingerprint: Uuid;
    indexes: OplogIndex[];
  };
  /**
   * The replacement list of rejected periodic snapshot indexes.
   */
  export type PeriodicSnapshotRejectionsParameters = {
    timestamp: Datetime;
    indexes: OplogIndex[];
  };
  /**
   * The agent released a host resource whose only durable content is its span, and the
   * span closed. `resource-start-index` is the `start` that opened the span.
   */
  export type SpanClosedParameters = {
    timestamp: Datetime;
    resourceStartIndex?: OplogIndex;
    spanFinished: SpanFinished;
  };
  /**
   * An agent waiting on the result of `invocation-id` asked to be woken when it is committed.
   * `waiter-fingerprint` names the waiter's incarnation.
   */
  export type RpcWaiterRegisteredParameters = {
    timestamp: Datetime;
    invocationId: Uuid;
    waiterAgentId: AgentId;
    waiterEnvironmentId: EnvironmentId;
    waiterFingerprint: Uuid;
  };
  /**
   * The waiters registered on `invocation-id` before this entry are no longer registered: they
   * were woken after its result was committed, or the entry replaces a registration that a fork
   * copied.
   */
  export type RpcWaitersWokenParameters = {
    timestamp: Datetime;
    invocationId: Uuid;
  };
  export type OplogProcessorCheckpointParameters = {
    timestamp: Datetime;
    plugin: PluginInstallationDescription;
    sourceComponentRevision: ComponentRevision;
    targetAgentId: AgentId;
    confirmedUpTo: OplogIndex;
    sendingUpTo: OplogIndex;
    lastBatchStart: OplogIndex;
  };
  export type Timestamp = {
    timestamp: Datetime;
  };
  export type OplogExternalPayload = {
    payloadId: Uuid;
    md5Hash: Uint8Array;
  };
  /**
   * Opaque oplog payload, which can either be serialized inline or stored externally
   */
  export type OplogPayload =
  {
    tag: 'inline'
    val: Uint8Array
  } |
  {
    tag: 'external'
    val: OplogExternalPayload
  };
  export type AgentTerminatedByQuotaError = {
    environmentId: EnvironmentId;
    resourceName: string;
  };
  export type EphemeralSleepTooLong = {
    requestedNanos: bigint;
    maxNanos: bigint;
  };
  export type EphemeralFuelExhausted = {
    overdraftLimit: bigint;
  };
  export type EphemeralCannotSuspend = {
    reason: string;
  };
  export type ReadOnlyViolation = {
    method: string;
    hostFunction: string;
  };
  /**
   * Describes the error that occurred in the agent
   */
  export type WorkerError =
  {
    tag: 'unknown'
    val: string
  } |
  {
    tag: 'invalid-request'
    val: string
  } |
  {
    tag: 'stack-overflow'
  } |
  {
    tag: 'out-of-memory'
  } |
  {
    tag: 'exceeded-memory-limit'
  } |
  {
    tag: 'internal-error'
    val: string
  } |
  {
    tag: 'deterministic-trap'
    val: string
  } |
  {
    tag: 'transient-error'
    val: string
  } |
  {
    tag: 'permanent-error'
    val: string
  } |
  {
    tag: 'exceeded-table-limit'
  } |
  {
    tag: 'exceeded-http-call-limit'
  } |
  {
    tag: 'exceeded-rpc-call-limit'
  } |
  {
    tag: 'agent-terminated-by-quota'
    val: AgentTerminatedByQuotaError
  } |
  {
    tag: 'ephemeral-sleep-too-long'
    val: EphemeralSleepTooLong
  } |
  {
    tag: 'ephemeral-fuel-exhausted'
    val: EphemeralFuelExhausted
  } |
  {
    tag: 'ephemeral-cannot-suspend'
    val: EphemeralCannotSuspend
  } |
  {
    tag: 'read-only-violation'
    val: ReadOnlyViolation
  };
  export type RawStandaloneToolInvocation = {
    toolName: string;
    commandPath: string[];
    invocationId: Uuid;
    caller: Uint8Array;
  };
  export type RawCreateParameters = {
    timestamp: Datetime;
    agentId: AgentId;
    /** The name of the agent's type. Owners without an agent type have none. */
    agentTypeName?: string;
    ownerKind: OwnerKind;
    agentMode: AgentMode;
    componentRevision: ComponentRevision;
    env: [string, string][];
    environmentId: EnvironmentId;
    createdBy: AccountId;
    parent?: AgentId;
    componentSize: bigint;
    initialTotalLinearMemorySize: bigint;
    initialActivePlugins: PluginInstallationId[];
    localAgentConfig: RawLocalAgentConfigEntry[];
    instanceId: Uuid;
    /**
     * Whether the agent is a never-live sandbox. A marked agent reports the
     * `sandboxed` status.
     */
    neverLive: boolean;
    standaloneTool?: RawStandaloneToolInvocation;
  };
  export type RawStartParameters = {
    timestamp: Datetime;
    parentStartIndex?: OplogIndex;
    functionName: string;
    invocationId?: DurableInvocationId;
    observationalOwner?: OplogIndex;
    request?: OplogPayload;
    durableFunctionType: WrappedFunctionType;
    spanStarted?: SpanStarted;
    denial?: string;
    /** The creation record of a tool invocation, in the encoding of the host. */
    creationRecord?: Uint8Array;
    /** The `tool-result-contract` entry with the schema of the tool result in this entry */
    toolContract?: OplogIndex;
  };
  export type RawEndParameters = {
    timestamp: Datetime;
    startIndex: OplogIndex;
    response?: OplogPayload;
    forcedCommit: boolean;
    spanFinished?: SpanFinished;
    spanAttributes?: SpanAttributes;
    /** The `tool-result-contract` entry with the schema of the tool result in this entry */
    toolContract?: OplogIndex;
  };
  export type RawCancelledParameters = {
    timestamp: Datetime;
    startIndex: OplogIndex;
    partial?: OplogPayload;
    spanFinished?: SpanFinished;
    awaitedRpcBinding?: OplogIndex;
  };
  export type RawCompletionDiscardedParameters = {
    timestamp: Datetime;
    startIndex: OplogIndex;
  };
  export type RawCompletionDeliveredParameters = {
    timestamp: Datetime;
    startIndex: OplogIndex;
  };
  export type RawFilesystemOrderingPointParameters = {
    timestamp: Datetime;
    anchor: OplogIndex;
    point: bigint;
  };
  export type RawInvocationCancelDeliveredParameters = {
    timestamp: Datetime;
    invocationId: Uuid;
    entityParentStartIndex?: OplogIndex;
  };
  export type RawAwaitedRpcParameters = {
    timestamp: Datetime;
    record: OplogPayload;
  };
  /**
   * Parameters for a host-stream-frame oplog entry, with the frame payload in raw
   * (possibly externally stored) form.
   */
  export type RawHostStreamFrameParameters = {
    timestamp: Datetime;
    parentStartIndex: OplogIndex;
    kind: HostStreamKind;
    payload: OplogPayload;
  };
  /**
   * A consumed attachment read; only original data observations own payloads.
   */
  export type RawToolAttachmentReadParameters = {
    timestamp: Datetime;
    entityParentStartIndex?: OplogIndex;
    observation: TypedSchemaValue;
    payload?: OplogPayload;
  };
  /**
   * A released host resource whose span closed, attributed to the entity scope it ran in.
   */
  export type RawSpanClosedParameters = {
    timestamp: Datetime;
    entityParentStartIndex?: OplogIndex;
    resourceStartIndex?: OplogIndex;
    spanFinished: SpanFinished;
  };
  /**
   * An effective attachment control transition without a byte payload.
   */
  export type RawToolAttachmentControlParameters = {
    timestamp: Datetime;
    entityParentStartIndex?: OplogIndex;
    attachment: TypedSchemaValue;
    transition: TypedSchemaValue;
  };
  export type DurableStreamOutcome = "success" | "error";
  export type DurableStreamTerminalOutcome = "finished" | "failed" | "consumer-cancelled";
  export type StreamTerminalOrigin = "source" | "control";
  export type DurableStreamTerminalSummary = {
    outcome: DurableStreamTerminalOutcome;
    origin: StreamTerminalOrigin;
  };
  export type DurableStreamEventSummary =
  {
    tag: 'registered'
  } |
  {
    tag: 'items'
    val: bigint
  } |
  {
    tag: 'terminal'
    val: DurableStreamTerminalSummary
  } |
  {
    tag: 'session-result'
  } |
  {
    tag: 'session-finished'
    val: DurableStreamOutcome
  } |
  {
    tag: 'session-cancellation'
  } |
  {
    tag: 'session-expired'
  };
  /**
   * A raw durable-stream producer record, stored inline or in external payload storage.
   */
  export type RawDurableStreamRecordParameters = {
    timestamp: Datetime;
    record: OplogPayload;
    summary?: DurableStreamEventSummary;
  };
  /**
   * A raw durable stream session record, stored inline or in external payload storage.
   */
  export type RawStreamSessionParameters = {
    timestamp: Datetime;
    record: OplogPayload;
    summary?: DurableStreamEventSummary;
    /** The `tool-result-contract` entry with the schema of the tool result in this entry */
    toolContract?: OplogIndex;
  };
  /**
   * The command of an external tool that a request runs
   */
  export type RawExternalToolOperation = {
    toolName: string;
    commandPath: string[];
  };
  /**
   * The webhook delivery that a request runs
   */
  export type RawWebhookDeliveryOperation = {
    webhookNumber: bigint;
    /** The size of the request, for the pending accounting of the webhook */
    requestBytes: bigint;
  };
  /**
   * What an accepted request runs. The request entries store it next to the payload, which
   * does not repeat it.
   */
  export type RawInvocationRequestOperation =
  {
    tag: 'manual-update'
    val: ComponentRevision
  } |
  {
    tag: 'agent-initialization'
  } |
  {
    tag: 'agent-method'
    val: string
  } |
  {
    tag: 'external-tool'
    val: RawExternalToolOperation
  } |
  {
    tag: 'load-snapshot'
  } |
  {
    tag: 'save-snapshot'
  } |
  {
    tag: 'process-oplog-entries'
  } |
  {
    tag: 'webhook-delivery'
    val: RawWebhookDeliveryOperation
  };
  /**
   * One invocation that a call descends from, on the agent it runs on.
   */
  export type AncestorInvocation =
  /** An agent or constructor invocation. */
  {
    tag: 'invocation'
    val: Uuid
  } |
  /** A snapshot save, a snapshot load or one of their hooks. */
  {
    tag: 'agent-work'
  };
  /**
   * The invocations on one agent that an invocation descends from.
   */
  export type AgentAncestors = {
    agentId: AgentId;
    invocations: AncestorInvocation[];
  };
  export type AgentInvocationStartedParameters = {
    timestamp: Datetime;
    invocationId: Uuid;
    invocation: AgentInvocation;
    walletPin: PublicInvocationWalletPin;
    /** The call-tree ancestry of the invocation, by agent. */
    ancestors: AgentAncestors[];
  };
  export type PendingAgentInvocationParameters = {
    timestamp: Datetime;
    invocation: AgentInvocation;
    notBefore?: Datetime;
    /** The call-tree ancestry of the invocation, by agent. */
    ancestors: AgentAncestors[];
  };
  export type RawAgentInvocationStartedParameters = {
    timestamp: Datetime;
    invocationId: Uuid;
    operation: RawInvocationRequestOperation;
    payload: OplogPayload;
    traceId: string;
    traceStates: string[];
    invocationContext: SpanData[];
    walletPin: RawInvocationWalletPin;
    /** The call-tree ancestry of the invocation, by agent. */
    ancestors: AgentAncestors[];
  };
  export type FinishedResult =
  {
    tag: 'payload'
    val: OplogPayload
  } |
  {
    tag: 'returned'
    val: OplogIndex
  };
  export type RawAgentInvocationReturnedParameters = {
    timestamp: Datetime;
    invocationId: Uuid;
    result: OplogPayload;
    methodName?: string;
    componentRevision: bigint;
  };
  export type RawAgentInvocationFinishedParameters = {
    timestamp: Datetime;
    invocationId: Uuid;
    result: FinishedResult;
    methodName?: string;
    consumedFuel: bigint;
    componentRevision: bigint;
    /**
     * The result was recorded at the export's return: the invocation's background work
     * drains after this entry, and an `agent-invocation-settled` entry closes the invocation.
     * When false, this entry closes the invocation.
     */
    awaitsSettlement: boolean;
    /** The `tool-result-contract` entry with the schema of the tool result in this entry */
    toolContract?: OplogIndex;
  };
  export type RawAgentInvocationFailedParameters = {
    timestamp: Datetime;
    invocationId: Uuid;
    error: WorkerError;
    startIndex: OplogIndex;
    /**
     * The error was recorded at the export's return: the invocation's background work
     * drains after this entry, and an `agent-invocation-settled` entry closes the invocation.
     * When false, this entry closes the invocation, unless an entity body recorded it: such
     * an entry ends only that entity body.
     */
    awaitsSettlement: boolean;
  };
  export type RawAgentInvocationSettledParameters = {
    timestamp: Datetime;
    invocationId: Uuid;
    consumedFuel: bigint;
  };
  export type RawErrorParameters = {
    timestamp: Datetime;
    kind: OplogErrorKind;
    /** The invocation whose work failed; absent for a `recovery` error, and for an `invocation` error recorded while no invocation runs. */
    invocationId?: Uuid;
    error: WorkerError;
    retryFrom: OplogIndex;
    /** Persistent retry policy state, if a semantic retry policy is active. */
    retryPolicyState?: RetryPolicyState;
    /** When the failed host call retries, for an in-function retry. */
    retryAt?: Datetime;
    /** The start of the host call that waits until `retry-at`. */
    retryingStartIndex?: OplogIndex;
  };
  export type RawPendingAgentInvocationParameters = {
    timestamp: Datetime;
    notBefore?: Datetime;
    invocationId: Uuid;
    operation: RawInvocationRequestOperation;
    payload: OplogPayload;
    traceId: string;
    traceStates: string[];
    invocationContext: SpanData[];
    /** The call-tree ancestry of the invocation, by agent. */
    ancestors: AgentAncestors[];
    /** Whether the caller waits for the result. A trigger does not. */
    callerWaits: boolean;
    /** The creation record of the invocation, in the encoding of the host. */
    creationRecord?: Uint8Array;
  };
  export type RawSnapshotAssistedAutomaticUpdate = {
    targetRevision: ComponentRevision;
    sourceComponentRevision: ComponentRevision;
    sourceRevisionStartIndex: OplogIndex;
    snapshotIndex: OplogIndex;
    snapshotRevision: ComponentRevision;
    /** The filesystem snapshot of the selected record, if it has one */
    filesystemSnapshot?: string;
    /** The bootstrap range of the selected record, if it has one */
    snapshotBootstrap?: OplogRegion;
  };
  export type RawSnapshotBasedUpdate = {
    targetRevision: ComponentRevision;
    payload: OplogPayload;
    mimeType: string;
    filesystemSnapshot?: string;
  };
  /**
   * Raw update description used in oplog entries
   */
  export type RawUpdateDescription =
  /** Automatic update by replaying the oplog on the new version */
  {
    tag: 'automatic'
    val: ComponentRevision
  } |
  /** Automatic update assisted by the latest eligible periodic snapshot */
  {
    tag: 'snapshot-assisted-automatic'
    val: RawSnapshotAssistedAutomaticUpdate
  } |
  /** Custom update by loading a given snapshot on the new version */
  {
    tag: 'snapshot-based'
    val: RawSnapshotBasedUpdate
  };
  export type RawPendingUpdateParameters = {
    timestamp: Datetime;
    description: RawUpdateDescription;
    updateAttemptIndex?: OplogIndex;
    /**
     * Who requested the update, in the oplog's binary encoding, as an `oplog-payload` holds the
     * caller of an invocation, without a user's verified claims. `enrich-oplog-entries` gives
     * it as a `public-caller`.
     */
    requester: Uint8Array;
  };
  export type RawSuccessfulUpdateParameters = {
    timestamp: Datetime;
    targetRevision: ComponentRevision;
    newComponentSize: bigint;
    newActivePlugins: PluginInstallationId[];
    snapshotAssistedDetails?: SnapshotAssistedUpdateDetails;
    /** The entries of the durable calls that the target revision's initializer made, if any */
    bootstrap?: OplogRegion;
  };
  export type ResourceTypeId = {
    name: string;
    owner: string;
  };
  export type RawCreateResourceParameters = {
    timestamp: Datetime;
    id: AgentResourceId;
    resourceTypeId: ResourceTypeId;
  };
  export type RawDropResourceParameters = {
    timestamp: Datetime;
    id: AgentResourceId;
    resourceTypeId: ResourceTypeId;
  };
  export type RawLogParameters = {
    timestamp: Datetime;
    /** The entity `start` that encloses the writer. */
    parentStartIndex?: OplogIndex;
    /** The `agent-invocation-started` of the agent invocation that wrote the line with no enclosing entity `start`. */
    invocation?: OplogIndex;
    level: LogLevel;
    context: string;
    message: string;
    traceContext?: LogTraceContext;
  };
  export type RawActivatePluginParameters = {
    timestamp: Datetime;
    installationId: PluginInstallationId;
    /** Who requested the activation, in the oplog's binary encoding of a caller */
    requester: Uint8Array;
  };
  export type RawDeactivatePluginParameters = {
    timestamp: Datetime;
    installationId: PluginInstallationId;
    /** Who requested the deactivation, in the oplog's binary encoding of a caller */
    requester: Uint8Array;
  };
  export type RawRevertParameters = {
    timestamp: Datetime;
    droppedRegion: OplogRegion;
    /**
     * The component revision that the agent runs the entries after the revert with: the
     * revision in effect at the end of the retained history.
     */
    restoredRevision: ComponentRevision;
    /** Who requested the revert, in the oplog's binary encoding of a caller */
    requester: Uint8Array;
  };
  export type RawResumedParameters = {
    timestamp: Datetime;
    /**
     * Who asked for the start with a management resume, in the oplog's binary encoding of a
     * caller; none for a start that no resume asked for
     */
    requester?: Uint8Array;
  };
  export type RawSimulatedCrashParameters = {
    timestamp: Datetime;
    /** Who requested the simulated crash, in the oplog's binary encoding of a caller */
    requester: Uint8Array;
  };
  export type RawResumeRequestedParameters = {
    timestamp: Datetime;
    /** Who requested the resume, in the oplog's binary encoding of a caller */
    requester: Uint8Array;
  };
  export type RawCancelPendingInvocationParameters = {
    timestamp: Datetime;
    invocationId: Uuid;
    /**
     * Who asked for the cancel, in the oplog's binary encoding of a caller; none for internal
     * cleanup
     */
    requester?: Uint8Array;
    /** None for an ordinary cancellation or rejection */
    removalReason?: PendingInvocationRemovalReason;
  };
  export type RawBeginRemoteTransactionParameters = {
    timestamp: Datetime;
    transactionId: string;
    originalBeginIndex: OplogIndex;
  };
  export type RawSnapshotParameters = {
    timestamp: Datetime;
    data: OplogPayload;
    mimeType: string;
    activeCards: Uint8Array[];
    walletGeneration: bigint;
    filesystemSnapshot?: string;
    /** The entries of the durable calls that the running revision's initializer made, if any */
    bootstrap?: OplogRegion;
    /** The invocations whose tasks waited only on in-guest state when the snapshot was taken */
    parkedInvocations: number;
  };
  export type RawOplogProcessorCheckpointParameters = {
    timestamp: Datetime;
    installationId: PluginInstallationId;
    sourceComponentRevision: ComponentRevision;
    targetAgentId: AgentId;
    confirmedUpTo: OplogIndex;
    sendingUpTo: OplogIndex;
    lastBatchStart: OplogIndex;
    delivery?: Uint8Array;
  };
  export type RawSecretStandInCreatedParameters = {
    timestamp: Datetime;
    mapping: Uint8Array;
  };
  export type SecretStandInCreatedParameters = {
    timestamp: Datetime;
    secret: string;
  };
  export type WebhookKind = "one-shot" | "multishot";
  export type WebhookOptions = {
    /** The HTTP methods that the webhook accepts */
    methods: string[];
    maxBodyBytes: bigint;
    /** How many accepted requests the webhook keeps pending */
    bufferedCount: bigint;
  };
  export type RawWebhookCreatedParameters = {
    timestamp: Datetime;
    number: bigint;
    kind: WebhookKind;
    options: WebhookOptions;
    /** The serialized card that gives the creator `send` on the webhook */
    creationCard?: Uint8Array;
  };
  export type WebhookCreatedParameters = {
    timestamp: Datetime;
    number: bigint;
    kind: WebhookKind;
    options: WebhookOptions;
    creationCardId?: CardId;
  };
  export type RawPromiseCreatedParameters = {
    timestamp: Datetime;
    number: bigint;
    schema: OplogPayload;
    creatingInvocationId: Uuid;
    /** The serialized card that gives the creator `send` on the promise */
    creationCard?: Uint8Array;
  };
  export type PromiseCreatedParameters = {
    timestamp: Datetime;
    number: bigint;
    schema: SchemaGraph;
    creatingInvocationId: Uuid;
    creationCardId?: CardId;
  };
  export type RawToolResultContractParameters = {
    timestamp: Datetime;
    /** The SHA-256 of the serialized contract */
    digest: Uint8Array;
    contract: OplogPayload;
  };
  export type ToolResultContractParameters = {
    timestamp: Datetime;
    /** `none` when the tool declares no result */
    result?: SchemaGraph;
  };
  export type WebhookClosedParameters = {
    timestamp: Datetime;
    number: bigint;
  };
  export type RawPromiseCompletedParameters = {
    timestamp: Datetime;
    number: bigint;
    value: OplogPayload;
  };
  export type PromiseCompletedParameters = {
    timestamp: Datetime;
    number: bigint;
    value: TypedSchemaValue;
  };
  export type WebhookGateParameters = {
    timestamp: Datetime;
    number: bigint;
    open: boolean;
  };
  /**
   * The drain of a manual update that was requested without waking the agent: it started when the
   * agent woke
   */
  export type UpdateDrainStartedParameters = {
    timestamp: Datetime;
    /** The request of the update */
    updateAttemptIndex: OplogIndex;
    /** The update fails when the agent is not idle by then */
    deadline: Datetime;
  };
  export type OplogEntry =
  /** The initial agent oplog entry */
  {
    tag: 'create'
    val: RawCreateParameters
  } |
  /** Marks the start of a durable host call (or scope such as a batched-write). */
  {
    tag: 'start'
    val: RawStartParameters
  } |
  /** Marks the successful completion of a durable host call (or scope) started by a matching `Start`. */
  {
    tag: 'end'
    val: RawEndParameters
  } |
  /**
   * Marks that a durable host call started by a matching `Start` was cancelled
   * (e.g. dropped from a `select!`) before producing a final response.
   */
  {
    tag: 'cancelled'
    val: RawCancelledParameters
  } |
  /** The agent has been invoked */
  {
    tag: 'agent-invocation-started'
    val: RawAgentInvocationStartedParameters
  } |
  /** The agent has completed an invocation */
  {
    tag: 'agent-invocation-finished'
    val: RawAgentInvocationFinishedParameters
  } |
  {
    tag: 'agent-invocation-returned'
    val: RawAgentInvocationReturnedParameters
  } |
  {
    tag: 'agent-invocation-failed'
    val: RawAgentInvocationFailedParameters
  } |
  /** The background work of an agent invocation ended after its result was recorded */
  {
    tag: 'agent-invocation-settled'
    val: RawAgentInvocationSettledParameters
  } |
  /** Agent suspended */
  {
    tag: 'suspend'
    val: Timestamp
  } |
  /** Agent failed */
  {
    tag: 'error'
    val: RawErrorParameters
  } |
  /** A previously failed startup or replay completed successfully. */
  {
    tag: 'recovery-succeeded'
    val: Timestamp
  } |
  /**
   * Indicates that the agent has been interrupted at this point.
   * Only used to recompute the agent's (cached) status, has no effect on execution.
   */
  {
    tag: 'interrupted'
    val: Timestamp
  } |
  /** Indicates that the agent has been exited using WASI's exit function. */
  {
    tag: 'exited'
    val: Timestamp
  } |
  /** An invocation request arrived while the agent was busy */
  {
    tag: 'pending-agent-invocation'
    val: RawPendingAgentInvocationParameters
  } |
  /** An update request arrived and will be applied as soon the agent restarts */
  {
    tag: 'pending-update'
    val: RawPendingUpdateParameters
  } |
  /** An update was successfully applied */
  {
    tag: 'successful-update'
    val: RawSuccessfulUpdateParameters
  } |
  /** An update failed to be applied */
  {
    tag: 'failed-update'
    val: FailedUpdateParameters
  } |
  /** Increased total linear memory size */
  {
    tag: 'grow-memory'
    val: GrowMemoryParameters
  } |
  {
    tag: 'memory-size-reconciled'
    val: MemorySizeReconciledParameters
  } |
  /** Created a resource instance */
  {
    tag: 'create-resource'
    val: RawCreateResourceParameters
  } |
  /** Dropped a resource instance */
  {
    tag: 'drop-resource'
    val: RawDropResourceParameters
  } |
  /** The agent emitted a log message */
  {
    tag: 'log'
    val: RawLogParameters
  } |
  /** The agent has been restarted, forgetting all its history */
  {
    tag: 'restart'
    val: Timestamp
  } |
  /** An unfinished durable invocation was admitted to resume */
  {
    tag: 'resumed'
    val: RawResumedParameters
  } |
  /** Activates a plugin */
  {
    tag: 'activate-plugin'
    val: RawActivatePluginParameters
  } |
  /** Deactivates a plugin */
  {
    tag: 'deactivate-plugin'
    val: RawDeactivatePluginParameters
  } |
  /** Revert an agent to a previous state */
  {
    tag: 'revert'
    val: RawRevertParameters
  } |
  /** Cancel a pending invocation */
  {
    tag: 'cancel-pending-invocation'
    val: RawCancelPendingInvocationParameters
  } |
  /** Begins a transaction operation */
  {
    tag: 'begin-remote-transaction'
    val: RawBeginRemoteTransactionParameters
  } |
  /** Pre-Commit of the transaction, indicating that the transaction will be committed */
  {
    tag: 'pre-commit-remote-transaction'
    val: RemoteTransactionParameters
  } |
  /** Pre-Rollback of the transaction, indicating that the transaction will be rolled back */
  {
    tag: 'pre-rollback-remote-transaction'
    val: RemoteTransactionParameters
  } |
  /** Committed transaction operation, indicating that the transaction was committed */
  {
    tag: 'committed-remote-transaction'
    val: RemoteTransactionParameters
  } |
  /** Rolled back transaction operation, indicating that the transaction was rolled back */
  {
    tag: 'rolled-back-remote-transaction'
    val: RemoteTransactionParameters
  } |
  /** A snapshot of the agent's state */
  {
    tag: 'snapshot'
    val: RawSnapshotParameters
  } |
  /** Checkpoint for oplog processor plugin delivery tracking */
  {
    tag: 'oplog-processor-checkpoint'
    val: RawOplogProcessorCheckpointParameters
  } |
  /** Sets or overwrites a named retry policy */
  {
    tag: 'set-retry-policy'
    val: SetRetryPolicyParameters
  } |
  /** Removes a named retry policy by name */
  {
    tag: 'remove-retry-policy'
    val: RemoveRetryPolicyParameters
  } |
  /** Durable queue entry for pending permission-card work */
  {
    tag: 'card-event-queued'
    val: CardEventQueuedParameters
  } |
  /** Records successful installation of a permission card into the agent wallet */
  {
    tag: 'card-installed'
    val: RawCardInstalledParameters
  } |
  /** Records failed installation of a permission card into the agent wallet */
  {
    tag: 'card-install-failed'
    val: CardInstallFailedParameters
  } |
  /** Records that a permission card used by the agent has been revoked */
  {
    tag: 'card-revoked'
    val: CardRevokedParameters
  } |
  /** Records that a permission card used by the agent has expired */
  {
    tag: 'card-expired'
    val: CardExpiredParameters
  } |
  /**
   * A durably recorded frame of a host-owned stream (e.g. an outgoing HTTP request body),
   * attached to the durable host call identified by its start entry's index
   */
  {
    tag: 'host-stream-frame'
    val: RawHostStreamFrameParameters
  } |
  {
    tag: 'tool-attachment-read'
    val: RawToolAttachmentReadParameters
  } |
  {
    tag: 'tool-attachment-control'
    val: RawToolAttachmentControlParameters
  } |
  /** Registers a durable stream before exposing its handle */
  {
    tag: 'stream-registered'
    val: RawDurableStreamRecordParameters
  } |
  /** Records committed durable stream values or a packed-u8 batch */
  {
    tag: 'stream-items'
    val: RawDurableStreamRecordParameters
  } |
  /** Records the unique outcome or consumer cancellation of a durable stream */
  {
    tag: 'stream-terminal'
    val: RawDurableStreamRecordParameters
  } |
  /** Records durable Stream Session state and consumer-journal facts */
  {
    tag: 'stream-session'
    val: RawStreamSessionParameters
  } |
  /**
   * The successful completion of the durable host call started by the matching `start`
   * was persisted, but its response was never delivered to the agent (the agent dropped
   * the completion future after the `end` was recorded)
   */
  {
    tag: 'completion-discarded'
    val: RawCompletionDiscardedParameters
  } |
  /**
   * The successful completion of the durable host call started by the matching `start`
   * was delivered to the agent at this point in the recorded execution
   */
  {
    tag: 'completion-delivered'
    val: RawCompletionDeliveredParameters
  } |
  /** The store holds the named filesystem snapshot; the `snapshot` entry with the same name is usable */
  {
    tag: 'snapshot-confirmed'
    val: SnapshotConfirmedParameters
  } |
  /** The agent released a host resource and its span closed; the release is not a durable call */
  {
    tag: 'span-closed'
    val: RawSpanClosedParameters
  } |
  /** An ordering point of a filesystem operation took place at this point in the recorded execution */
  {
    tag: 'filesystem-ordering-point'
    val: RawFilesystemOrderingPointParameters
  } |
  {
    tag: 'secret-stand-in-created'
    val: RawSecretStandInCreatedParameters
  } |
  /** An agent waiting on one of this agent's invocations asked to be woken when its result is committed */
  {
    tag: 'rpc-waiter-registered'
    val: RpcWaiterRegisteredParameters
  } |
  /** The waiters of an invocation are no longer registered: they were woken, or a fork dropped them */
  {
    tag: 'rpc-waiters-woken'
    val: RpcWaitersWokenParameters
  } |
  {
    tag: 'periodic-snapshot-rejections'
    val: RawPeriodicSnapshotRejectionsParameters
  } |
  /** An accepted simulated crash and who requested it */
  {
    tag: 'simulated-crash'
    val: RawSimulatedCrashParameters
  } |
  /** An accepted management resume that continues no interrupted invocation, and who requested it */
  {
    tag: 'resume-requested'
    val: RawResumeRequestedParameters
  } |
  /** The owner created a webhook */
  {
    tag: 'webhook-created'
    val: RawWebhookCreatedParameters
  } |
  /** The owner created a promise */
  {
    tag: 'promise-created'
    val: RawPromiseCreatedParameters
  } |
  /** The owner closed a webhook */
  {
    tag: 'webhook-closed'
    val: WebhookClosedParameters
  } |
  /** A sender completed a promise of the owner */
  {
    tag: 'promise-completed'
    val: RawPromiseCompletedParameters
  } |
  /** The owner opened or closed the gate of a webhook */
  {
    tag: 'webhook-gate'
    val: WebhookGateParameters
  } |
  /** A request to cancel a running invocation was recorded */
  {
    tag: 'invocation-cancel-requested'
    val: InvocationCancelRequestedParameters
  } |
  /** The cancel request of an invocation was delivered to the agent at this point in the recorded execution */
  {
    tag: 'invocation-cancel-delivered'
    val: RawInvocationCancelDeliveredParameters
  } |
  {
    tag: 'awaited-rpc'
    val: RawAwaitedRpcParameters
  } |
  /** The declared result schema of a tool, which later entries name instead of repeating it */
  {
    tag: 'tool-result-contract'
    val: RawToolResultContractParameters
  } |
  /** The drain of a manual update that was requested without waking the agent started */
  {
    tag: 'update-drain-started'
    val: UpdateDrainStartedParameters
  };
  export type PublicOplogEntry =
  /** The initial agent oplog entry */
  {
    tag: 'create'
    val: CreateParameters
  } |
  /** Marks the start of a durable host call (or scope such as a batched-write). */
  {
    tag: 'start'
    val: StartParameters
  } |
  /** Marks the successful completion of a durable host call (or scope) started by a matching `Start`. */
  {
    tag: 'end'
    val: EndParameters
  } |
  /**
   * Marks that a durable host call started by a matching `Start` was cancelled
   * (e.g. dropped from a `select!`) before producing a final response.
   */
  {
    tag: 'cancelled'
    val: CancelledParameters
  } |
  /** The agent has been invoked */
  {
    tag: 'agent-invocation-started'
    val: AgentInvocationStartedParameters
  } |
  /** The agent has completed an invocation */
  {
    tag: 'agent-invocation-finished'
    val: AgentInvocationFinishedParameters
  } |
  {
    tag: 'agent-invocation-returned'
    val: AgentInvocationReturnedParameters
  } |
  {
    tag: 'agent-invocation-failed'
    val: AgentInvocationFailedParameters
  } |
  /** The background work of an agent invocation ended after its result was recorded */
  {
    tag: 'agent-invocation-settled'
    val: AgentInvocationSettledParameters
  } |
  /** Agent suspended */
  {
    tag: 'suspend'
    val: Timestamp
  } |
  /** Agent failed */
  {
    tag: 'error'
    val: ErrorParameters
  } |
  /** A previously failed startup or replay completed successfully. */
  {
    tag: 'recovery-succeeded'
    val: Timestamp
  } |
  /**
   * Indicates that the agent has been interrupted at this point.
   * Only used to recompute the agent's (cached) status, has no effect on execution.
   */
  {
    tag: 'interrupted'
    val: Timestamp
  } |
  /** Indicates that the agent has been exited using WASI's exit function. */
  {
    tag: 'exited'
    val: Timestamp
  } |
  /** An invocation request arrived while the agent was busy */
  {
    tag: 'pending-agent-invocation'
    val: PendingAgentInvocationParameters
  } |
  /** An update request arrived and will be applied as soon the agent restarts */
  {
    tag: 'pending-update'
    val: PendingUpdateParameters
  } |
  /** An update was successfully applied */
  {
    tag: 'successful-update'
    val: SuccessfulUpdateParameters
  } |
  /** An update failed to be applied */
  {
    tag: 'failed-update'
    val: FailedUpdateParameters
  } |
  /** Increased total linear memory size */
  {
    tag: 'grow-memory'
    val: GrowMemoryParameters
  } |
  {
    tag: 'memory-size-reconciled'
    val: MemorySizeReconciledParameters
  } |
  /** Created a resource instance */
  {
    tag: 'create-resource'
    val: CreateResourceParameters
  } |
  /** Dropped a resource instance */
  {
    tag: 'drop-resource'
    val: DropResourceParameters
  } |
  /** The agent emitted a log message */
  {
    tag: 'log'
    val: LogParameters
  } |
  /** The agent's has been restarted, forgetting all its history */
  {
    tag: 'restart'
    val: Timestamp
  } |
  /** An unfinished durable invocation was admitted to resume */
  {
    tag: 'resumed'
    val: ResumedParameters
  } |
  /** Activates a plugin */
  {
    tag: 'activate-plugin'
    val: ActivatePluginParameters
  } |
  /** Deactivates a plugin */
  {
    tag: 'deactivate-plugin'
    val: DeactivatePluginParameters
  } |
  /** Revert an agent to a previous state */
  {
    tag: 'revert'
    val: RevertParameters
  } |
  /** Cancel a pending invocation */
  {
    tag: 'cancel-pending-invocation'
    val: CancelPendingInvocationParameters
  } |
  /** Begins a transaction operation */
  {
    tag: 'begin-remote-transaction'
    val: BeginRemoteTransactionParameters
  } |
  /** Pre-Commit of the transaction, indicating that the transaction will be committed */
  {
    tag: 'pre-commit-remote-transaction'
    val: RemoteTransactionParameters
  } |
  /** Pre-Rollback of the transaction, indicating that the transaction will be rolled back */
  {
    tag: 'pre-rollback-remote-transaction'
    val: RemoteTransactionParameters
  } |
  /** Committed transaction operation, indicating that the transaction was committed */
  {
    tag: 'committed-remote-transaction'
    val: RemoteTransactionParameters
  } |
  /** Rolled back transaction operation, indicating that the transaction was rolled back */
  {
    tag: 'rolled-back-remote-transaction'
    val: RemoteTransactionParameters
  } |
  /** A snapshot of the worker's state */
  {
    tag: 'snapshot'
    val: SnapshotParameters
  } |
  /** Checkpoint for oplog processor plugin delivery tracking */
  {
    tag: 'oplog-processor-checkpoint'
    val: OplogProcessorCheckpointParameters
  } |
  /** Sets or overwrites a named retry policy */
  {
    tag: 'set-retry-policy'
    val: SetRetryPolicyParameters
  } |
  /** Removes a named retry policy by name */
  {
    tag: 'remove-retry-policy'
    val: RemoveRetryPolicyParameters
  } |
  /** Durable queue entry for pending permission-card work */
  {
    tag: 'card-event-queued'
    val: CardEventQueuedParameters
  } |
  /** Records successful installation of a permission card into the agent wallet */
  {
    tag: 'card-installed'
    val: CardInstalledParameters
  } |
  /** Records failed installation of a permission card into the agent wallet */
  {
    tag: 'card-install-failed'
    val: CardInstallFailedParameters
  } |
  /** Records that a permission card used by the agent has been revoked */
  {
    tag: 'card-revoked'
    val: CardRevokedParameters
  } |
  /** Records that a permission card used by the agent has expired */
  {
    tag: 'card-expired'
    val: CardExpiredParameters
  } |
  /**
   * A durably recorded frame of a host-owned stream (e.g. an outgoing HTTP request body),
   * attached to the durable host call identified by its start entry's index
   */
  {
    tag: 'host-stream-frame'
    val: HostStreamFrameParameters
  } |
  {
    tag: 'tool-attachment-read'
    val: ToolAttachmentReadParameters
  } |
  {
    tag: 'tool-attachment-control'
    val: ToolAttachmentControlParameters
  } |
  /** Registers a durable stream before exposing its handle */
  {
    tag: 'stream-registered'
    val: DurableStreamRecordParameters
  } |
  /** Records committed durable stream values or a packed-u8 batch */
  {
    tag: 'stream-items'
    val: DurableStreamRecordParameters
  } |
  /** Records the unique outcome or consumer cancellation of a durable stream */
  {
    tag: 'stream-terminal'
    val: DurableStreamRecordParameters
  } |
  /** Records durable Stream Session state and consumer-journal facts */
  {
    tag: 'stream-session'
    val: DurableStreamRecordParameters
  } |
  /**
   * The successful completion of the durable host call started by the matching `start`
   * was persisted, but its response was never delivered to the agent (the agent dropped
   * the completion future after the `end` was recorded)
   */
  {
    tag: 'completion-discarded'
    val: CompletionDiscardedParameters
  } |
  /**
   * The successful completion of the durable host call started by the matching `start`
   * was delivered to the agent at this point in the recorded execution
   */
  {
    tag: 'completion-delivered'
    val: CompletionDeliveredParameters
  } |
  /** The store holds the named filesystem snapshot; the `snapshot` entry with the same name is usable */
  {
    tag: 'snapshot-confirmed'
    val: SnapshotConfirmedParameters
  } |
  /** The agent released a host resource and its span closed; the release is not a durable call */
  {
    tag: 'span-closed'
    val: SpanClosedParameters
  } |
  /** An ordering point of a filesystem operation took place at this point in the recorded execution */
  {
    tag: 'filesystem-ordering-point'
    val: FilesystemOrderingPointParameters
  } |
  {
    tag: 'secret-stand-in-created'
    val: SecretStandInCreatedParameters
  } |
  /** An agent waiting on one of this agent's invocations asked to be woken when its result is committed */
  {
    tag: 'rpc-waiter-registered'
    val: RpcWaiterRegisteredParameters
  } |
  /** The waiters of an invocation are no longer registered: they were woken, or a fork dropped them */
  {
    tag: 'rpc-waiters-woken'
    val: RpcWaitersWokenParameters
  } |
  {
    tag: 'periodic-snapshot-rejections'
    val: PeriodicSnapshotRejectionsParameters
  } |
  /** An accepted simulated crash and who requested it */
  {
    tag: 'simulated-crash'
    val: SimulatedCrashParameters
  } |
  /** An accepted management resume that continues no interrupted invocation, and who requested it */
  {
    tag: 'resume-requested'
    val: ResumeRequestedParameters
  } |
  /** The owner created a webhook */
  {
    tag: 'webhook-created'
    val: WebhookCreatedParameters
  } |
  /** The owner created a promise */
  {
    tag: 'promise-created'
    val: PromiseCreatedParameters
  } |
  /** The owner closed a webhook */
  {
    tag: 'webhook-closed'
    val: WebhookClosedParameters
  } |
  /** A sender completed a promise of the owner */
  {
    tag: 'promise-completed'
    val: PromiseCompletedParameters
  } |
  /** The owner opened or closed the gate of a webhook */
  {
    tag: 'webhook-gate'
    val: WebhookGateParameters
  } |
  /** A request to cancel a running invocation was recorded */
  {
    tag: 'invocation-cancel-requested'
    val: InvocationCancelRequestedParameters
  } |
  /** The cancel request of an invocation was delivered to the agent at this point in the recorded execution */
  {
    tag: 'invocation-cancel-delivered'
    val: InvocationCancelDeliveredParameters
  } |
  {
    tag: 'awaited-rpc'
    val: AwaitedRpcParameters
  } |
  /** The declared result schema of a tool */
  {
    tag: 'tool-result-contract'
    val: ToolResultContractParameters
  } |
  /** The drain of a manual update that was requested without waking the agent started */
  {
    tag: 'update-drain-started'
    val: UpdateDrainStartedParameters
  };
  /**
   * The kind of an entity that runs inside an agent
   */
  export type PublicAgentEntityKind = "tool" | "tool-middleware";
  /**
   * An entity that runs inside an agent
   */
  export type PublicAgentEntity = {
    kind: PublicAgentEntityKind;
    name: string;
  };
  /**
   * How the agent called an entity
   */
  export type PublicEntityCallMode = "synchronous" | "asynchronous" | "fire-and-forget";
  /**
   * The tool command that an entity invocation ran
   */
  export type PublicToolInvocationOperation = {
    commandPath: string[];
    /** Whether a live stdin attachment was requested */
    hasStdin: boolean;
    /** Whether a live stdout attachment was requested. Stdout bytes are not recorded in the oplog. */
    hasStdout: boolean;
    /** Whether the tool declares stdout support. Stdout bytes are not recorded in the oplog. */
    declaresStdout: boolean;
    /** Whether a live stderr attachment was requested. Stderr bytes are not recorded in the oplog. */
    hasStderr: boolean;
    /** Whether the tool declares stderr support. Stderr bytes are not recorded in the oplog. */
    declaresStderr: boolean;
  };
  /**
   * The operation that an entity invocation ran
   */
  export type PublicEntityInvocationOperation =
  {
    tag: 'tool'
    val: PublicToolInvocationOperation
  };
  /**
   * One entity invocation in an owner-oplog execution chain
   */
  export type PublicEntityInvocation = {
    entity: PublicAgentEntity;
    /** The index of the `start` entry of the invocation */
    startIndex: OplogIndex;
    callMode: PublicEntityCallMode;
    operation?: PublicEntityInvocationOperation;
  };
  /**
   * The entity invocation that executed an entry, and its ancestors, ordered from the root
   * entity invocation to the immediate parent of `invocation`
   */
  export type PublicEntityInvocationContext = {
    invocation: PublicEntityInvocation;
    ancestors: PublicEntityInvocation[];
  };
  /**
   * What executed an oplog entry: the agent itself, or an entity that runs inside it
   */
  export type PublicOplogEntryAttribution =
  {
    tag: 'agent'
  } |
  {
    tag: 'entity'
    val: PublicEntityInvocationContext
  };
  /**
   * A public oplog entry with what executed it
   */
  export type AttributedPublicOplogEntry = {
    attribution: PublicOplogEntryAttribution;
    entry: PublicOplogEntry;
  };
  export type OplogReadError =
  {
    tag: 'permission-denied'
  } |
  /**
   * The agent does not exist, or it is another incarnation than the one that the first
   * batch of the read read: the agent was deleted and created again under the same ID.
   */
  {
    tag: 'agent-not-found'
  } |
  {
    tag: 'internal-error'
    val: string
  };
  export type Result<T, E> = { tag: 'ok', val: T } | { tag: 'err', val: E };
}
