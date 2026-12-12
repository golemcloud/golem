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

import {
  PromiseId,
  getPromise,
  generateIdempotencyKey as rawGenerateIdempotencyKey,
  resolveComponentId as rawResolveComponentId,
  fork as rawFork,
  forkAgent as rawForkAgent,
  ForkResult as RawForkResult,
  getSelfMetadata as rawGetSelfMetadata,
  getAgentMetadata as rawGetAgentMetadata,
  AgentMetadata as RawAgentMetadata,
  AgentId as RawAgentId,
  GetAgents as RawGetAgents,
  AgentAnyFilter,
  AgentPropertyFilter,
  FilterComparator,
  StringFilterComparator,
  AgentStatus,
  RevertAgentTarget,
  OplogIndex,
} from 'golem:api/host@1.5.0';
import { AgentId } from '../agentId';
import { awaitAbortable } from '../internal/pollableUtils';
import * as wasiEnv from 'wasi:cli/environment@0.3.0';
import { Uuid } from '../uuid';
import { ComponentId, EnvironmentId } from '../ids';

// Re-export functions (pass-through — these don't return or accept UUID-containing types)
export {
  createPromise,
  getPromise,
  completePromise,
  oplogCommit,
  trap,
  updateAgent,
  revertAgent,
} from 'golem:api/host@1.5.0';

// Re-export classes (GetAgents is wrapped below)
export { GetPromiseResult } from 'golem:api/host@1.5.0';

// Re-export types (excluding those we shadow with rich classes or redefine)
export type {
  PromiseId,
  OplogIndex,
  ComponentRevision,
  UpdateMode,
  FilterComparator,
  StringFilterComparator,
  AgentStatus,
  AgentKeyFilter,
  AgentStatusFilter,
  AgentVersionFilter,
  AgentCreatedAtFilter,
  AgentEnvFilter,
  AgentConfigVarsFilter,
  AgentPropertyFilter,
  AgentAllFilter,
  AgentAnyFilter,
  RevertAgentTarget,
  Snapshot,
} from 'golem:api/host@1.5.0';

// Re-export rich types, shadowing raw WIT types
export { Uuid } from '../uuid';
export { ComponentId, AccountId, EnvironmentId } from '../ids';
export { AgentId } from '../agentId';

export { updateAgent as updateActor, revertAgent as revertActor } from 'golem:api/host@1.5.0';
export {
  forkAgent as forkActor,
  getAgentMetadata as getActorMetadata,
  getAgents as getActors,
  GetAgents as GetActors,
  getSelfAgentId as getSelfActorId,
};
export { AgentId as ActorId } from '../agentId';
export type { AgentMetadata as ActorMetadata };
export type {
  AgentStatus as ActorStatus,
  AgentKeyFilter as ActorKeyFilter,
  AgentStatusFilter as ActorStatusFilter,
  AgentVersionFilter as ActorVersionFilter,
  AgentCreatedAtFilter as ActorCreatedAtFilter,
  AgentEnvFilter as ActorEnvFilter,
  AgentConfigVarsFilter as ActorConfigVarsFilter,
  AgentPropertyFilter as ActorPropertyFilter,
  AgentAllFilter as ActorAllFilter,
  AgentAnyFilter as ActorAnyFilter,
  RevertAgentTarget as RevertActorTarget,
} from 'golem:api/host@1.5.0';

/**
 * Metadata about an agent.
 */
export type AgentMetadata = {
  agentId: AgentId;
  /** The name of the agent's type. Owners without an agent type have none. */
  agentTypeName?: string;
  /**
   * The incarnation of the agent: a deleted and re-created agent keeps its ID but gets a new
   * fingerprint.
   */
  fingerprint: Uuid;
  args: string[];
  env: [string, string][];
  config: [string, string][];
  status: string;
  componentRevision: bigint;
  retryCount: bigint;
  environmentId: EnvironmentId;
};

function wrapAgentMetadata(raw: RawAgentMetadata): AgentMetadata {
  return {
    agentId: AgentId.fromWit(raw.agentId),
    ...(raw.agentTypeName === undefined ? {} : { agentTypeName: raw.agentTypeName }),
    fingerprint: Uuid.from(raw.fingerprint),
    args: raw.args,
    env: raw.env,
    config: raw.config,
    status: raw.status,
    componentRevision: raw.componentRevision,
    retryCount: raw.retryCount,
    environmentId: EnvironmentId.from(raw.environmentId),
  };
}

/**
 * Generates an idempotency key as a rich {@link Uuid}.
 */
export function generateIdempotencyKey(): Uuid {
  return Uuid.from(rawGenerateIdempotencyKey());
}

/**
 * Get the component-id for a given component reference.
 * Returns undefined when no component with the specified reference exists.
 */
export async function resolveComponentId(
  componentReference: string,
): Promise<ComponentId | undefined> {
  const raw = await rawResolveComponentId(componentReference);
  return raw ? ComponentId.from(raw) : undefined;
}

/**
 * Get the current agent's metadata.
 * Requires view permission on the running agent. Stored env/config fields
 * are not filtered by the per-key permissions used for WASI reads.
 */
export async function getSelfMetadata(): Promise<AgentMetadata> {
  return wrapAgentMetadata(await rawGetSelfMetadata());
}

/**
 * Get agent metadata.
 */
export async function getAgentMetadata(agentId: AgentId): Promise<AgentMetadata | undefined> {
  const raw = await rawGetAgentMetadata(AgentId.toWit(agentId));
  return raw ? wrapAgentMetadata(raw) : undefined;
}

/**
 * Forks an agent at a given oplog index into a new agent of the same type, and returns the ID
 * that Golem issued for the new agent. The new agent has no key.
 */
export async function forkAgent(
  sourceAgentId: AgentId,
  oplogIdxCutOff: OplogIndex,
): Promise<AgentId> {
  return AgentId.fromWit(await rawForkAgent(AgentId.toWit(sourceAgentId), oplogIdxCutOff));
}

/**
 * Enumeration of the agents of one agent type in the current environment, with enriched
 * metadata.
 */
export class GetAgents {
  private readonly inner: RawGetAgents;

  constructor(agentTypeName: string, filter: AgentAnyFilter | undefined, precise: boolean) {
    this.inner = new RawGetAgents(agentTypeName, filter, precise);
  }

  async getNext(): Promise<AgentMetadata[] | undefined> {
    const raw = await this.inner.getNext();
    return raw ? raw.map(wrapAgentMetadata) : undefined;
  }
}

// ---------------------------------------------------------------------------
// Filter DSL for `getAgents`
// ---------------------------------------------------------------------------

type FilterNode =
  | { readonly kind: 'leaf'; readonly node: AgentPropertyFilter }
  | { readonly kind: 'all'; readonly children: readonly FilterNode[] }
  | { readonly kind: 'any'; readonly children: readonly FilterNode[] };

/**
 * Immutable filter for {@link getAgents}. Build leaves with the static
 * constructors and compose them with `.and(...)` (intersection) / `.or(...)`
 * (union); {@link toRaw} compiles to the WIT `agent-any-filter`.
 *
 * @example
 * Filter.status('equal', 'idle').and(Filter.key('starts-with', 'Counter('))
 */
export class Filter {
  private constructor(private readonly node: FilterNode) {}

  /** Match by the canonical key of keyed agents. An agent without a key never matches. */
  static key(comparator: StringFilterComparator, value: string): Filter {
    return Filter.leaf({ tag: 'key', val: { comparator, value } });
  }
  /** Match by agent status. */
  static status(comparator: FilterComparator, value: AgentStatus): Filter {
    return Filter.leaf({ tag: 'status', val: { comparator, value } });
  }
  /** Match by component version. */
  static version(comparator: FilterComparator, value: bigint): Filter {
    return Filter.leaf({ tag: 'version', val: { comparator, value } });
  }
  /** Match by creation time (epoch nanos). */
  static createdAt(comparator: FilterComparator, value: bigint): Filter {
    return Filter.leaf({ tag: 'created-at', val: { comparator, value } });
  }
  /** Match by env-var key/value. */
  static env(name: string, comparator: StringFilterComparator, value: string): Filter {
    return Filter.leaf({ tag: 'env', val: { name, comparator, value } });
  }
  /** Match by config-var key/value. */
  static config(name: string, comparator: StringFilterComparator, value: string): Filter {
    return Filter.leaf({ tag: 'config', val: { name, comparator, value } });
  }

  private static leaf(node: AgentPropertyFilter): Filter {
    return new Filter({ kind: 'leaf', node });
  }

  /** Intersection — both must match. */
  and(other: Filter): Filter {
    return new Filter({
      kind: 'all',
      children:
        this.node.kind === 'all' ? [...this.node.children, other.node] : [this.node, other.node],
    });
  }
  /** Union — either may match. */
  or(other: Filter): Filter {
    return new Filter({
      kind: 'any',
      children:
        this.node.kind === 'any' ? [...this.node.children, other.node] : [this.node, other.node],
    });
  }

  /** Compile to the WIT `agent-any-filter` (disjunctive normal form: OR of ANDs). */
  toRaw(): AgentAnyFilter {
    return { filters: toDnf(this.node).map((conj) => ({ filters: conj })) };
  }
}

function toDnf(node: FilterNode): AgentPropertyFilter[][] {
  switch (node.kind) {
    case 'leaf':
      return [[node.node]];
    case 'any': {
      const out: AgentPropertyFilter[][] = [];
      for (const child of node.children) for (const conj of toDnf(child)) out.push(conj);
      return out;
    }
    case 'all': {
      let acc: AgentPropertyFilter[][] = [[]];
      for (const child of node.children) {
        const childDnf = toDnf(child);
        const next: AgentPropertyFilter[][] = [];
        for (const left of acc) for (const right of childDnf) next.push([...left, ...right]);
        acc = next;
      }
      return acc;
    }
  }
}

/**
 * Enumerate the agents of an agent type in the current environment, optionally filtered. Lazily
 * pages through the host `get-agents` resource, yielding enriched {@link AgentMetadata}. Iterate
 * with `for await (const agent of getAgents(agentTypeName, filter))`.
 */
export async function* getAgents(
  agentTypeName: string,
  filter?: Filter | AgentAnyFilter,
  precise = false,
): AsyncGenerator<AgentMetadata> {
  const raw = filter instanceof Filter ? filter.toRaw() : filter;
  const pager = new GetAgents(agentTypeName, raw, precise);
  let page = await pager.getNext();
  while (page !== undefined) {
    yield* page;
    page = await pager.getNext();
  }
}

/** Builders for the `revert-agent` target (see {@link revertAgent}). */
export const RevertTarget = {
  /** Revert to a specific oplog index (kept as the last retained entry). */
  toOplogIndex(index: OplogIndex): RevertAgentTarget {
    return { tag: 'revert-to-oplog-index', val: index };
  },
  /** Revert the last N invocations. */
  lastInvocations(n: number | bigint): RevertAgentTarget {
    return { tag: 'revert-last-invocations', val: BigInt(n) };
  },
} as const;

/**
 * Details about the fork result.
 */
export type ForkDetails = {
  forkedAgentId: AgentId;
};

/**
 * Indicates which agent the code is running on after `fork`.
 */
export type ForkResult =
  | { tag: 'original'; val: ForkDetails }
  | { tag: 'forked'; val: ForkDetails };

/**
 * Forks the current agent. The new agent has the same type, a new ID that Golem issues and no
 * key; both sides receive its ID.
 */
export async function fork(): Promise<ForkResult> {
  const raw: RawForkResult = await rawFork();
  return {
    tag: raw.tag,
    val: { forkedAgentId: AgentId.fromWit(raw.val.forkedAgentId) },
  };
}

export async function awaitPromise(promiseId: PromiseId): Promise<Uint8Array> {
  return getPromise(promiseId).get();
}

/**
 * Awaits a Golem promise with abort support. When the signal is aborted,
 * the returned promise rejects, releasing the caller from waiting.
 *
 * **Note:** Aborting only cancels the local wait — the promise may still
 * be completed on the server side.
 */
export async function awaitAbortablePromise(
  promiseId: PromiseId,
  signal: AbortSignal,
): Promise<Uint8Array> {
  const promise = getPromise(promiseId);
  return awaitAbortable(promise.get(), signal);
}

/**
 * Returns the ID of the current agent, which Golem sets in `GOLEM_AGENT_ID`.
 *
 * The agent can read `GOLEM_AGENT_ID` only when its permission card allows
 * `env(?agent) @ ?agent : read : GOLEM_AGENT_ID`.
 */
export function getSelfAgentId(): AgentId {
  const env = wasiEnv.getEnvironment();
  const agentId: [string, string] | undefined = env.find(([key]) => key === 'GOLEM_AGENT_ID');
  if (!agentId) {
    throw new Error(
      "GOLEM_AGENT_ID is not readable: the agent's permission card must allow env(?agent) @ ?agent : read : GOLEM_AGENT_ID",
    );
  }
  return AgentId.parse(agentId[1]);
}
