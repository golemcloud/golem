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

// A default TypeScript agent. Its invocations overlap in one instance, and the timers
// and promise jobs that an invocation starts run on that invocation's task, also after it
// returned. Each observation reads the invocation context and the `SCOPE_ENV` variable from the
// host, so it shows which invocation the host attributed the work to.

import { z } from "zod";
import {
  AgentId,
  awaitPromise,
  createPromise,
  defineAgent,
  type InvocationContext,
  InvocationId,
  method,
  s,
  Uuid,
} from "@golemcloud/golem-ts-sdk";
import type { PromiseId } from "golem:api/host@1.5.0";
import { invocationId } from "golem:agent/invocation-context@2.0.0";
import { getEnvironment } from "wasi:cli/environment@0.3.0";
import { newToken, reserve, split, Reservation } from "golem:quota/types@1.5.0";

export const OVERLAP_SCOPE_ENV = "SCOPE_ENV";

export const PromiseIdSchema = z.object({
  agentId: z.object({ uuid: s.uuid() }),
  fingerprint: s.uuid(),
  oplogIdx: s.u64(),
});

export const ObservationSchema = z.object({
  invocationId: z.string(),
  caller: z.string(),
  env: z.string(),
});

type Observation = z.infer<typeof ObservationSchema>;

/** The invocation that armed a timer, and what the timer callback observed. */
export const TimerObservationSchema = z.object({
  armed: z.string(),
  observation: ObservationSchema,
});

/** The running invocation as `<agent-id>.<uuid>`, as the host reports it. */
function currentInvocation(): string {
  const id = invocationId();
  if (id === undefined) return "none";
  return id.owner.tag === "agent"
    ? new InvocationId(AgentId.fromWit(id.owner.val), id.id).toString()
    : `tool:${id.owner.val}`;
}

/** The immediate caller of the invocation that `ctx` belongs to, as the SDK reports it. */
function callerOf(ctx: InvocationContext): string {
  const immediate = ctx.caller.immediate;
  return immediate.kind === "agent"
    ? `agent:${immediate.agentType}`
    : immediate.kind;
}

function observe(ctx: InvocationContext): Observation {
  return {
    invocationId: currentInvocation(),
    caller: callerOf(ctx),
    env:
      getEnvironment().find(([key]) => key === OVERLAP_SCOPE_ENV)?.[1] ??
      "<absent>",
  };
}

function yieldToHost(): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, 1));
}

export const TsOverlap = defineAgent({
  name: "TsOverlap",
  id: { name: z.string() },
  methods: {
    createRelease: method({ input: {}, returns: PromiseIdSchema }),
    overlapQuota: method({
      input: { resource: z.string(), release: PromiseIdSchema },
      returns: z.boolean(),
    }),
    overlapQuotaSplit: method({
      input: { resource: z.string(), release: PromiseIdSchema },
      returns: z.object({ parent: s.quotaToken(), child: s.quotaToken() }),
    }),
    armTimer: method({
      input: { release: PromiseIdSchema },
      returns: z.string(),
    }),
    armAndAwaitTimer: method({
      input: { release: PromiseIdSchema },
      returns: TimerObservationSchema,
    }),
    observe: method({ input: {}, returns: ObservationSchema }),
    observations: method({ input: {}, returns: z.array(ObservationSchema) }),
    yieldUntil: method({ input: { target: z.number() }, returns: z.number() }),
    mutate: method({ input: {}, returns: z.number() }),
    log: method({ input: {}, returns: z.array(z.string()) }),
    lock: method({ input: { label: z.string(), release: PromiseIdSchema }, returns: z.string() }),
    failWithLock: method({ input: { release: PromiseIdSchema }, returns: z.void() }),
    lockState: method({ input: {}, returns: z.object({ held: z.number(), pending: z.number() }) }),
    lockEvents: method({ input: {}, returns: z.array(z.string()) }),
  },
});

export const TsOverlapImpl = TsOverlap.implement({
  init: () => ({
    observations: [] as Observation[],
    shared: 0,
    log: [] as string[],
    lockEvents: [] as string[],
  }),
  methods: {
    async lock({ label, release }, ctx) {
      return navigator.locks.request('state', async () => {
        this.lockEvents.push(`${label}:entered`);
        const before = currentInvocation();
        await awaitPromise(release as unknown as PromiseId);
        if (currentInvocation() !== before) throw new Error('lock continuation changed invocation');
        this.lockEvents.push(`${label}:left:${callerOf(ctx)}`);
        return label;
      });
    },

    async failWithLock({ release }) {
      let enter!: () => void;
      const entered = new Promise<void>((resolve) => { enter = resolve; });
      void navigator.locks.request('state', async () => {
        enter();
        await awaitPromise(release as unknown as PromiseId);
      });
      await entered;
      throw new Error('failed lock owner');
    },

    async lockState() {
      const state = await navigator.locks.query();
      return { held: state.held?.length ?? 0, pending: state.pending?.length ?? 0 };
    },

    lockEvents() { return [...this.lockEvents]; },

    async createRelease() {
      const release = await createPromise();
      return {
        ...release,
        agentId: { ...release.agentId, uuid: Uuid.from(release.agentId.uuid) },
        fingerprint: Uuid.from(release.fingerprint),
      };
    },

    async overlapQuota({ resource, release }) {
      const token = newToken(resource, 1n);
      const held = await reserve(token, 1n);
      const waiter = reserve(token, 1n).then(async (reservation) => {
        await Reservation.commit(reservation, 1n);
      });
      const holder = awaitPromise(release as unknown as PromiseId).then(async () => {
        await Reservation.commit(held, 0n);
      });
      await Promise.all([waiter, holder]);
      return true;
    },

    async overlapQuotaSplit({ resource, release }) {
      const token = newToken(resource, 3n);
      const pending = reserve(token, 2n);
      const child = awaitPromise(release as unknown as PromiseId).then(() => split(token, 1n));
      const [reservation, splitToken] = await Promise.all([pending, child]);
      await Reservation.commit(reservation, 0n);
      return { parent: token, child: splitToken };
    },

    // Arms a timer and returns at once. The timer callback waits for `release`, then observes.
    armTimer({ release }, ctx) {
      setTimeout(() => {
        void awaitPromise(release as unknown as PromiseId).then(() => {
          this.observations.push(observe(ctx));
        });
      }, 0);
      return currentInvocation();
    },

    // Arms the same timer as `armTimer`, but returns only after the callback observed.
    async armAndAwaitTimer({ release }, ctx) {
      const armed = currentInvocation();
      const observation = await new Promise<Observation>((resolve) => {
        setTimeout(() => {
          void awaitPromise(release as unknown as PromiseId).then(() => {
            const observation = observe(ctx);
            this.observations.push(observation);
            resolve(observation);
          });
        }, 0);
      });
      return { armed, observation };
    },

    observe(_input, ctx) {
      return observe(ctx);
    },

    observations() {
      return [...this.observations];
    },

    // Yields to the host until `mutate` calls raised the shared value to `target`, logging each
    // round in which it saw a new value.
    async yieldUntil({ target }) {
      let round = 0;
      let seen = this.shared;
      while (this.shared < target) {
        await yieldToHost();
        round += 1;
        if (this.shared !== seen) {
          seen = this.shared;
          this.log.push(`a:${seen}@${round}`);
        }
      }
      return round;
    },

    mutate() {
      this.shared += 1;
      this.log.push(`b:${this.shared}`);
      return this.shared;
    },

    log() {
      return [...this.log];
    },
  },
});
