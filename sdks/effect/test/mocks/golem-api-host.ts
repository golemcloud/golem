/**
 * Runtime mock for `golem:api/host@1.5.0`. Implements the slice of the
 * host API actually exercised by the SDK and its tests:
 *
 * - idempotency-key generator (used by `src/client.ts`)
 * - persistence-level accessors and oplog commit
 * - self / agent metadata + lifecycle controls (used by
 *   `src/agents.ts`)
 * - promise rendezvous (used by `src/agents.ts`)
 *
 * State is in-memory and reset via `__resetAll()` (also exported as
 * `__reset` for parity with the other mocks). Per-feature seeders are
 * exposed so unit tests can drive deterministic behaviour.
 */

import {
  type AgentId,
  type ComponentId,
  type OplogIndex,
  type Uuid,
  uuidToString,
} from "./golem-core-types.js"

// ---------------------------------------------------------------------------
// Re-exported WIT-shape types
// ---------------------------------------------------------------------------

export type ComponentRevision = bigint
export type EnvironmentId = { uuid: Uuid }
export type AgentStatus =
  | "running"
  | "idle"
  | "suspended"
  | "interrupted"
  | "retrying"
  | "failed"
  | "exited"
  | "sandboxed"
export type FilterComparator =
  | "equal"
  | "not-equal"
  | "greater-equal"
  | "greater"
  | "less-equal"
  | "less"
export type StringFilterComparator = "equal" | "not-equal" | "like" | "not-like" | "starts-with"
export type AgentMetadata = {
  agentId: AgentId
  agentTypeName?: string
  fingerprint: Uuid
  args: string[]
  env: [string, string][]
  config: [string, string][]
  status: AgentStatus
  componentRevision: bigint
  retryCount: bigint
  environmentId: EnvironmentId
}
export type PersistenceLevel =
  | { tag: "persist-nothing" }
  | { tag: "persist-remote-side-effects" }
  | { tag: "smart" }
export type UpdateMode = "automatic" | "snapshot-based"
export type RevertAgentTarget =
  | { tag: "revert-to-oplog-index"; val: OplogIndex }
  | { tag: "revert-last-invocations"; val: bigint }
export type ForkDetails = { forkedAgentId: AgentId }
export type ForkResult = { tag: "original"; val: ForkDetails } | { tag: "forked"; val: ForkDetails }
export type AgentKeyFilter = { comparator: StringFilterComparator; value: string }
export type AgentStatusFilter = { comparator: FilterComparator; value: AgentStatus }
export type AgentVersionFilter = { comparator: FilterComparator; value: bigint }
export type AgentCreatedAtFilter = { comparator: FilterComparator; value: bigint }
export type AgentEnvFilter = {
  name: string
  comparator: StringFilterComparator
  value: string
}
export type AgentConfigVarsFilter = {
  name: string
  comparator: StringFilterComparator
  value: string
}
export type AgentPropertyFilter =
  | { tag: "key"; val: AgentKeyFilter }
  | { tag: "status"; val: AgentStatusFilter }
  | { tag: "version"; val: AgentVersionFilter }
  | { tag: "created-at"; val: AgentCreatedAtFilter }
  | { tag: "env"; val: AgentEnvFilter }
  | { tag: "config"; val: AgentConfigVarsFilter }
export type AgentAllFilter = { filters: AgentPropertyFilter[] }
export type AgentAnyFilter = { filters: AgentAllFilter[] }
export type Snapshot = { payload: Uint8Array; mimeType: string }

// ---------------------------------------------------------------------------
// Idempotency key generator
// ---------------------------------------------------------------------------

let counter = 0n

export const __resetIdempotency = (): void => {
  counter = 0n
}

/** Returns a deterministic, unique UUID per call (counter-based). */
export const generateIdempotencyKey = (): Uuid => {
  counter += 1n
  return { highBits: 0n, lowBits: counter }
}

export const __nextIdempotencyKeyAsString = (): string => uuidToString(generateIdempotencyKey())

// ---------------------------------------------------------------------------
// Persistence level
// ---------------------------------------------------------------------------

let _persistenceLevel: PersistenceLevel = { tag: "smart" }

export const getOplogPersistenceLevel = (): PersistenceLevel => _persistenceLevel
export const setOplogPersistenceLevel = (next: PersistenceLevel): void => {
  _persistenceLevel = next
}

// ---------------------------------------------------------------------------
// Promise indices and oplog commit
// ---------------------------------------------------------------------------

let _oplogIndex: OplogIndex = 0n
const _oplogCommits: number[] = []

const nextPromiseIndex = (): OplogIndex => {
  _oplogIndex = _oplogIndex + 1n
  return _oplogIndex
}

export const oplogCommit = async (replicas: number): Promise<void> => {
  _oplogCommits.push(replicas)
}

export const __getOplogCommits = (): ReadonlyArray<number> => [..._oplogCommits]

// ---------------------------------------------------------------------------
// trap
// ---------------------------------------------------------------------------

const _trapReasons: Array<string> = []

/**
 * Mirror of `golem:api/host.trap`. Real host call is an uncatchable
 * wasm trap; the test mock instead records the reason and throws a
 * marker `Error` so unit tests can observe the call without taking
 * down the test process.
 */
export class TestTrapError extends Error {
  readonly _tag = "TestTrapError"
  constructor(public readonly reason: string) {
    super(`golem:api/host.trap: ${reason}`)
  }
}

export const trap = (reason: string): never => {
  _trapReasons.push(reason)
  throw new TestTrapError(reason)
}

export const __getTrapReasons = (): ReadonlyArray<string> => [..._trapReasons]
export const __resetTraps = (): void => {
  _trapReasons.length = 0
}

// ---------------------------------------------------------------------------
// Self metadata + agent lifecycle
// ---------------------------------------------------------------------------

const defaultAgentId: AgentId = { uuid: { highBits: 0x1n, lowBits: 0x8000000000000001n } }
const defaultFingerprint: Uuid = { highBits: 0n, lowBits: 2n }
const defaultEnvironmentId: EnvironmentId = { uuid: { highBits: 0n, lowBits: 1n } }

let _selfMetadata: AgentMetadata = {
  agentId: defaultAgentId,
  agentTypeName: "Test",
  fingerprint: defaultFingerprint,
  args: [],
  env: [],
  config: [],
  status: "running",
  componentRevision: 0n,
  retryCount: 0n,
  environmentId: defaultEnvironmentId,
}

const _otherMetadata = new Map<string, AgentMetadata>()

let _selfMetadataError: unknown = undefined

export const getSelfMetadata = async (): Promise<AgentMetadata> => {
  if (_selfMetadataError !== undefined) throw _selfMetadataError
  return _selfMetadata
}
export const __setSelfMetadata = (next: AgentMetadata): void => {
  _selfMetadata = next
}

/**
 * Makes `getSelfMetadata` fail with `error`, as the host does when the card does not let the
 * agent view itself. `undefined` makes it answer again.
 */
export const __setSelfMetadataError = (error: unknown): void => {
  _selfMetadataError = error
}

const agentIdKey = (id: AgentId): string => uuidToString(id.uuid)

export const getAgentMetadata = async (id: AgentId): Promise<AgentMetadata | undefined> =>
  _otherMetadata.get(agentIdKey(id))
export const __setAgentMetadata = (id: AgentId, meta: AgentMetadata | undefined): void => {
  if (meta === undefined) _otherMetadata.delete(agentIdKey(id))
  else _otherMetadata.set(agentIdKey(id), meta)
}

interface UpdateAgentCall {
  agentId: AgentId
  targetRevision: ComponentRevision
  mode: UpdateMode
}
const _updateCalls: UpdateAgentCall[] = []
export const updateAgent = async (
  agentId: AgentId,
  targetRevision: ComponentRevision,
  mode: UpdateMode,
): Promise<void> => {
  _updateCalls.push({ agentId, targetRevision, mode })
}
export const __getUpdateCalls = (): ReadonlyArray<UpdateAgentCall> => [..._updateCalls]

interface ForkAgentCall {
  source: AgentId
  oplogIdxCutOff: OplogIndex
}
const _forkCalls: ForkAgentCall[] = []
let _forkedAgentId: AgentId = { uuid: { highBits: 0x1n, lowBits: 0x80000000000000ffn } }
export const forkAgent = async (source: AgentId, oplogIdxCutOff: OplogIndex): Promise<AgentId> => {
  _forkCalls.push({ source, oplogIdxCutOff })
  return _forkedAgentId
}
export const __setForkedAgentId = (id: AgentId): void => {
  _forkedAgentId = id
}
export const __getForkCalls = (): ReadonlyArray<ForkAgentCall> => [..._forkCalls]

interface RevertAgentCall {
  agentId: AgentId
  target: RevertAgentTarget
}
const _revertCalls: RevertAgentCall[] = []
export const revertAgent = async (agentId: AgentId, target: RevertAgentTarget): Promise<void> => {
  _revertCalls.push({ agentId, target })
}
export const __getRevertCalls = (): ReadonlyArray<RevertAgentCall> => [..._revertCalls]

let _forkResult: ForkResult = {
  tag: "original",
  val: { forkedAgentId: { uuid: { highBits: 0n, lowBits: 0n } } },
}
export const fork = async (): Promise<ForkResult> => _forkResult
export const __setForkResult = (next: ForkResult): void => {
  _forkResult = next
}

const _componentIdsByRef = new Map<string, ComponentId>()

export const resolveComponentId = async (
  componentReference: string,
): Promise<ComponentId | undefined> => _componentIdsByRef.get(componentReference)

export const __seedComponentId = (ref: string, id: ComponentId): void => {
  _componentIdsByRef.set(ref, id)
}

// ---------------------------------------------------------------------------
// GetAgents pager
// ---------------------------------------------------------------------------

const _agentsByType = new Map<string, ReadonlyArray<ReadonlyArray<AgentMetadata>>>()

export class GetAgents {
  private cursor = 0
  private readonly chunks: ReadonlyArray<ReadonlyArray<AgentMetadata>>

  constructor(agentTypeName: string, _filter: AgentAnyFilter | undefined, _precise: boolean) {
    this.chunks = _agentsByType.get(agentTypeName) ?? []
  }

  async getNext(): Promise<AgentMetadata[] | undefined> {
    if (this.cursor >= this.chunks.length) return undefined
    const out = [...this.chunks[this.cursor]!]
    this.cursor += 1
    return out
  }

  [Symbol.dispose](): void {
    _getAgentsDisposeCount += 1
  }
}

let _getAgentsDisposeCount = 0

export const __getGetAgentsDisposeCount = (): number => _getAgentsDisposeCount

export const __seedAgentsForType = (
  agentTypeName: string,
  chunks: ReadonlyArray<ReadonlyArray<AgentMetadata>>,
): void => {
  _agentsByType.set(agentTypeName, chunks)
}

// ---------------------------------------------------------------------------
// Promise rendezvous
// ---------------------------------------------------------------------------

export type PromiseId = { agentId: AgentId; fingerprint: Uuid; oplogIdx: OplogIndex }

const _selfFingerprint: Uuid = { highBits: 0x0123456789abcdefn, lowBits: 0xfedcba9876543210n }

interface PendingPromise {
  payload?: Uint8Array
  subscribers: Array<() => void>
}

const _promises = new Map<string, PendingPromise>()
const promiseKey = (id: PromiseId): string =>
  `${agentIdKey(id.agentId)}::${uuidToString(id.fingerprint)}::${id.oplogIdx.toString()}`
let _promiseGetError: unknown | undefined

export const __setPromiseGetError = (error: unknown | undefined): void => {
  _promiseGetError = error
}

export const createPromise = async (): Promise<PromiseId> => {
  const id: PromiseId = {
    agentId: _selfMetadata.agentId,
    fingerprint: _selfFingerprint,
    oplogIdx: nextPromiseIndex(),
  }
  _promises.set(promiseKey(id), { subscribers: [] })
  return id
}

export const completePromise = async (id: PromiseId, payload: Uint8Array): Promise<boolean> => {
  const entry = _promises.get(promiseKey(id))
  if (entry === undefined) return false
  if (entry.payload !== undefined) return false
  entry.payload = payload
  for (const sub of entry.subscribers.splice(0)) sub()
  return true
}

export class GetPromiseResult {
  private readonly id: PromiseId
  constructor(id: PromiseId) {
    this.id = id
  }
  get(): Promise<Uint8Array> {
    if (_promiseGetError !== undefined) return Promise.reject(_promiseGetError)
    const entry = _promises.get(promiseKey(this.id))
    if (entry?.payload !== undefined) return Promise.resolve(entry.payload)
    return new Promise<Uint8Array>((resolve) => {
      entry?.subscribers.push(() => resolve(entry.payload!))
    })
  }

  [Symbol.dispose](): void {
    _getPromiseResultDisposeCount += 1
  }
}

let _getPromiseResultDisposeCount = 0

export const __getGetPromiseResultDisposeCount = (): number => _getPromiseResultDisposeCount

export const getPromise = (id: PromiseId): GetPromiseResult => new GetPromiseResult(id)

// ---------------------------------------------------------------------------
// Reset
// ---------------------------------------------------------------------------

export const __resetAll = (): void => {
  counter = 0n
  _persistenceLevel = { tag: "smart" }
  _oplogIndex = 0n
  _oplogCommits.length = 0
  _selfMetadata = {
    agentId: defaultAgentId,
    agentTypeName: "Test",
    fingerprint: defaultFingerprint,
    args: [],
    env: [],
    config: [],
    status: "running",
    componentRevision: 0n,
    retryCount: 0n,
    environmentId: defaultEnvironmentId,
  }
  _otherMetadata.clear()
  _updateCalls.length = 0
  _forkCalls.length = 0
  _revertCalls.length = 0
  _forkResult = {
    tag: "original",
    val: { forkedAgentId: { uuid: { highBits: 0n, lowBits: 0n } } },
  }
  _forkedAgentId = { uuid: { highBits: 0x1n, lowBits: 0x80000000000000ffn } }
  _componentIdsByRef.clear()
  _agentsByType.clear()
  _promises.clear()
  _promiseGetError = undefined
  _getAgentsDisposeCount = 0
  _getPromiseResultDisposeCount = 0
  _trapReasons.length = 0
}

export const __reset = __resetAll
