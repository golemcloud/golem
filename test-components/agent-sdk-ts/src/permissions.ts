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

// Agents exercising the typed permission-card API end to end. The executor test
// grants `PermissionCaller` the concrete grants below and gives
// `PermissionCallee` and `PermissionNoAuthority` no host permissions beyond the
// GOLEM_* environment variables.

import { z } from 'zod';
import {
  defineAgent,
  Duration,
  getSelfMetadata,
  isRemoteCallError,
  method,
  permissions,
  s,
  type PolymorphicPermissionCard,
} from '@golemcloud/golem-ts-sdk';
import { getEnvironment } from 'wasi:cli/environment@0.3.0';
import { PromiseIdSchema, TimerObservationSchema, TsOverlap } from './non-serial.js';

const SCOPE_ENV = 'SCOPE_ENV';
const ABSENT = '<absent>';

const inspectGrant: permissions.PatternGrant = {
  class: 'card',
  owner: '*',
  recipient: '*',
  verb: 'inspect',
  resourceId: '*',
};

const envGrant: permissions.PatternGrant = {
  class: 'env',
  owner: '*/*/*/*/*',
  recipient: '*',
  verb: 'read',
  resourceId: SCOPE_ENV,
};

const mismatchedRecipientGrant: permissions.PatternGrant = {
  ...inspectGrant,
  recipient: 'nobody@example.com/*/*/*/*',
};

function render(grant: permissions.PatternGrant): string {
  return `${grant.class}(${grant.owner}) @ ${grant.recipient} : ${grant.verb} : ${grant.resourceId}`;
}

function sameGrant(left: permissions.PatternGrant, right: permissions.PatternGrant): boolean {
  return render(left) === render(right);
}

/** The template wallet card with the caller's env grant. Releases the other wallet cards. */
async function templateCard(): Promise<PolymorphicPermissionCard> {
  let template: PolymorphicPermissionCard | undefined;
  for (const entry of await permissions.wallet()) {
    const view =
      template === undefined && entry.tag === 'template' ? await entry.card.inspect() : undefined;
    if (
      entry.tag === 'template' &&
      view !== undefined &&
      view.isOk() &&
      view.unwrap().lowerPositive.some((grant) => sameGrant(grant, envGrant))
    ) {
      template = entry.card;
    } else {
      entry.card.release();
    }
  }
  if (template === undefined) {
    throw new Error('the caller wallet has no template card with the env grant');
  }
  return template;
}

/**
 * The sorted kinds of this agent's wallet cards, and the expiry of a listed
 * scope card. Releases every card.
 */
async function walletKinds(): Promise<{ kinds: string[]; scopeExpiresAt: number }> {
  const kinds: string[] = [];
  let scopeExpiresAt = -1;
  for (const entry of await permissions.wallet()) {
    kinds.push(entry.tag);
    if (entry.tag === 'scope') {
      const expiresAt = await entry.card.expiresAt();
      scopeExpiresAt = expiresAt === undefined ? 0 : Number(expiresAt.seconds);
    }
    entry.card.release();
  }
  return { kinds: kinds.sort(), scopeExpiresAt };
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export const PermissionCallee = defineAgent({
  name: 'PermissionCallee',
  id: { name: z.string() },
  methods: {
    scopeEnv: method({ input: {}, returns: z.string() }),
    walletKinds: method({
      input: {},
      returns: z.object({ kinds: z.array(z.string()), scopeExpiresAt: z.number() }),
    }),
    echoCard: method({
      input: { card: s.permissionCard({ polymorphic: false }) },
      returns: s.permissionCard({ polymorphic: false }),
    }),
    echoTemplate: method({
      input: { card: s.permissionCard({ polymorphic: true }) },
      returns: s.permissionCard({ polymorphic: true }),
    }),
  },
});

export const PermissionCalleeImpl = PermissionCallee.implement({
  init: () => ({}),
  methods: {
    scopeEnv() {
      return getEnvironment().find(([key]) => key === SCOPE_ENV)?.[1] ?? ABSENT;
    },
    async walletKinds() {
      return await walletKinds();
    },
    echoCard({ card }) {
      if (card.isMoved()) throw new Error('the received card is not usable');
      return card;
    },
    echoTemplate({ card }) {
      if (card.isMoved()) throw new Error('the received template card is not usable');
      return card;
    },
  },
});

export const PermissionCaller = defineAgent({
  name: 'PermissionCaller',
  id: { name: z.string() },
  methods: {
    walletDerivation: method({
      input: {},
      returns: z.object({
        parentFromWallet: z.boolean(),
        parentGrants: z.array(z.string()),
        parentExpires: z.boolean(),
        childOfParent: z.boolean(),
        childGrants: z.array(z.string()),
        childLifespanSeconds: z.number(),
      }),
    }),
    scopeRpc: method({
      input: { calleeName: z.string() },
      returns: z.object({
        before: z.string(),
        during: z.string(),
        after: z.string(),
        clientDefault: z.string(),
        suppressed: z.string(),
        scopeCardKept: z.boolean(),
      }),
    }),
    installAndRevoke: method({
      input: { calleeName: z.string() },
      returns: z.object({
        walletBefore: z.array(z.string()),
        installed: z.boolean(),
        movedError: z.string(),
        walletAfterInstall: z.array(z.string()),
        envAfterInstall: z.string(),
        revokedCount: z.number(),
        walletAfterRevoke: z.array(z.string()),
        envAfterRevoke: z.string(),
      }),
    }),
    walletCardKinds: method({
      input: { calleeName: z.string() },
      returns: z.object({
        ownBefore: z.array(z.string()),
        own: z.array(z.string()),
        templateChildIsConcrete: z.boolean(),
        longExpiresAt: z.number(),
        parentExpiresAt: z.number(),
        scopeExpiresAt: z.number(),
        calleeWithoutScope: z.array(z.string()),
        calleeWithScope: z.array(z.string()),
        calleeScopeExpiresAt: z.number(),
      }),
    }),
    keepScopeCard: method({ input: {}, returns: z.void() }),
    useKeptScopeCard: method({ input: { calleeName: z.string() }, returns: z.string() }),
    cardRoundTrip: method({
      input: { calleeName: z.string() },
      returns: z.object({
        movedAfterSend: z.boolean(),
        sameCard: z.boolean(),
        returnedInspectable: z.boolean(),
        templateMovedAfterSend: z.boolean(),
        sameTemplate: z.boolean(),
        returnedTemplateInspectable: z.boolean(),
      }),
    }),
    recipientMismatch: method({
      input: { calleeName: z.string() },
      returns: z.object({ error: z.string(), moved: z.boolean() }),
    }),
    lendToOverlapTimer: method({
      input: { overlapName: z.string(), release: PromiseIdSchema, awaitTimer: z.boolean() },
      returns: TimerObservationSchema,
    }),
  },
});

async function calleeHolder(calleeName: string): Promise<permissions.Holder> {
  return permissions.Holder.agent(
    await (await PermissionCallee.client.upsert({ name: calleeName })).agentId(),
  );
}

export const PermissionCallerImpl = PermissionCaller.implement({
  init: (): { keptScope?: permissions.ScopeCard } => ({}),
  methods: {
    async walletDerivation() {
      const template = await templateCard();
      const parent = (
        await permissions.deriveFromWallet({ lowerPositive: [inspectGrant, envGrant] })
      ).unwrap();
      const child = (
        await parent.derive({ lowerPositive: [envGrant] }, permissions.Lifespan.of(Duration.hours(1)))
      ).unwrap();
      const now = BigInt(Math.floor(Date.now() / 1000));
      const expiresAt = await child.expiresAt();
      const parentParents = await parent.parents();
      const childParents = await child.parents();
      const result = {
        parentFromWallet: parentParents.includes(await template.id()),
        parentGrants: (await parent.inspect()).unwrap().lowerPositive.map(render),
        parentExpires: (await parent.expiresAt()) !== undefined,
        childOfParent: childParents.length === 1 && childParents[0] === (await parent.id()),
        childGrants: (await child.inspect()).unwrap().lowerPositive.map(render),
        childLifespanSeconds: expiresAt === undefined ? -1 : Number(expiresAt.seconds - now),
      };
      template.release();
      parent.release();
      child.release();
      return result;
    },

    async scopeRpc({ calleeName }) {
      const template = await templateCard();
      const scope = (
        await permissions.deriveScope([template], { lowerPositive: [envGrant] })
      ).unwrap();
      const callee = await PermissionCallee.client.upsert({ name: calleeName });
      const before = await callee.scopeEnv();
      const during = await callee.scopeEnv({ scopeCard: scope });
      const after = await callee.scopeEnv();
      const scoped = await PermissionCallee.client.upsert({ name: calleeName }, { scopeCard: scope });
      const clientDefault = await scoped.scopeEnv();
      const suppressed = await scoped.scopeEnv({ scopeCard: null });
      const scopeCardKept = !scope.isMoved() && !template.isMoved();
      scope.release();
      template.release();
      return { before, during, after, clientDefault, suppressed, scopeCardKept };
    },

    async installAndRevoke({ calleeName }) {
      const callee = await PermissionCallee.client.upsert({ name: calleeName });
      const walletBefore = (await callee.walletKinds()).kinds;
      const parent = (
        await permissions.deriveFromWallet({ lowerPositive: [inspectGrant, envGrant] })
      ).unwrap();
      const child = (await parent.derive({ lowerPositive: [envGrant] })).unwrap();
      const holder = await calleeHolder(calleeName);
      const installed = (await child.install(holder)).isOk();
      let movedError = '';
      try {
        await child.id();
      } catch (error) {
        movedError = errorMessage(error);
      }
      const walletAfterInstall = (await callee.walletKinds()).kinds;
      const envAfterInstall = await callee.scopeEnv();
      const keptChild = (await parent.derive({ lowerPositive: [envGrant] })).unwrap();
      const revokedCount = (await parent.revoke()).unwrap();
      const walletAfterRevoke = (await callee.walletKinds()).kinds;
      const envAfterRevoke = await callee.scopeEnv();
      keptChild.release();
      return {
        walletBefore,
        installed,
        movedError,
        walletAfterInstall,
        envAfterInstall,
        revokedCount,
        walletAfterRevoke,
        envAfterRevoke,
      };
    },

    async walletCardKinds({ calleeName }) {
      const ownBefore = (await walletKinds()).kinds;
      const template = await templateCard();
      const deriveFor = async (hours: number) =>
        (
          await template.derive(
            { lowerPositive: [inspectGrant, envGrant] },
            permissions.Lifespan.of(Duration.hours(hours)),
          )
        ).unwrap();
      const longParent = await deriveFor(2);
      const parent = await deriveFor(1);
      const templateChildIsConcrete = parent instanceof permissions.PermissionCard;
      const longExpiresAt = (await longParent.expiresAt())?.seconds ?? -1n;
      const parentExpiresAt = (await parent.expiresAt())?.seconds ?? -1n;
      template.release();
      // A persistent scope parent must be in the wallet, so install the expiring cards on this
      // agent and take them from the wallet again.
      const self = permissions.Holder.agent((await getSelfMetadata()).agentId);
      (await longParent.install(self)).unwrap();
      (await parent.install(self)).unwrap();
      const own: string[] = [];
      let walletTemplate: PolymorphicPermissionCard | undefined;
      let walletLong: permissions.PermissionCard | undefined;
      let walletShort: permissions.PermissionCard | undefined;
      for (const entry of await permissions.wallet()) {
        own.push(entry.tag);
        const expiresAt =
          entry.tag === 'concrete' ? (await entry.card.expiresAt())?.seconds : undefined;
        if (entry.tag === 'template' && walletTemplate === undefined) {
          walletTemplate = entry.card;
        } else if (entry.tag === 'concrete' && expiresAt === longExpiresAt) {
          walletLong = entry.card;
        } else if (entry.tag === 'concrete' && expiresAt === parentExpiresAt) {
          walletShort = entry.card;
        } else {
          entry.card.release();
        }
      }
      if (walletTemplate === undefined || walletLong === undefined || walletShort === undefined) {
        throw new Error('the wallet lacks the template or an installed concrete card');
      }
      // The two-hour root comes first and the template root never expires, so only the earliest
      // root expiry gives the one-hour expiry of `parent`.
      const scope = (
        await permissions.deriveScope([walletLong, walletTemplate, walletShort], {
          lowerPositive: [inspectGrant, envGrant],
        })
      ).unwrap();
      const callee = await PermissionCallee.client.upsert({ name: calleeName });
      const calleeWithoutScope = await callee.walletKinds();
      const calleeWithScope = await callee.walletKinds({ scopeCard: scope });
      const result = {
        ownBefore,
        own: own.sort(),
        templateChildIsConcrete,
        longExpiresAt: Number(longExpiresAt),
        parentExpiresAt: Number(parentExpiresAt),
        scopeExpiresAt: Number((await scope.expiresAt())?.seconds ?? -1n),
        calleeWithoutScope: calleeWithoutScope.kinds,
        calleeWithScope: calleeWithScope.kinds,
        calleeScopeExpiresAt: calleeWithScope.scopeExpiresAt,
      };
      scope.release();
      walletLong.release();
      walletShort.release();
      walletTemplate.release();
      return result;
    },

    async keepScopeCard() {
      const template = await templateCard();
      this.keptScope = (
        await permissions.deriveScope([template], { lowerPositive: [envGrant] })
      ).unwrap();
      template.release();
    },

    async useKeptScopeCard({ calleeName }) {
      const scope = this.keptScope;
      if (scope === undefined) throw new Error('no kept scope card');
      try {
        return await (await PermissionCallee.client.upsert({ name: calleeName })).scopeEnv({ scopeCard: scope });
      } catch (error) {
        return isRemoteCallError(error) ? error.cause.tag : `unexpected: ${errorMessage(error)}`;
      }
    },

    async cardRoundTrip({ calleeName }) {
      const card = (await permissions.deriveFromWallet({ lowerPositive: [inspectGrant] })).unwrap();
      if (!(card instanceof permissions.PermissionCard)) throw new Error('expected concrete card');
      const id = await card.id();
      const client = await PermissionCallee.client.upsert({ name: calleeName });
      const returned = await client.echoCard({ card });
      const template = await templateCard();
      const templateId = await template.id();
      const templateClient = await PermissionCallee.client.upsert({ name: calleeName });
      const returnedTemplate = await templateClient.echoTemplate({ card: template });
      const result = {
        movedAfterSend: card.isMoved(),
        sameCard: (await returned.id()) === id,
        returnedInspectable: (await returned.inspect()).isOk(),
        templateMovedAfterSend: template.isMoved(),
        sameTemplate:
          returnedTemplate instanceof permissions.PolymorphicPermissionCard &&
          (await returnedTemplate.id()) === templateId,
        returnedTemplateInspectable: (await returnedTemplate.inspect()).isOk(),
      };
      returned.release();
      returnedTemplate.release();
      return result;
    },

    async recipientMismatch({ calleeName }) {
      const card = (
        await permissions.deriveFromWallet({ lowerPositive: [mismatchedRecipientGrant] })
      ).unwrap();
      const holder = await calleeHolder(calleeName);
      const result = await card.install(holder);
      return {
        error: result.isErr() ? result.unwrapErr().kind : 'installed',
        moved: card.isMoved(),
      };
    },

    // Lends a scope card to a `TsOverlap` timer. With `awaitTimer`, the invocation returns after
    // its timer callback observed; otherwise it returns first, and the callback observes later.
    // The scope card is valid only during this invocation, so it waits here until the callback
    // has observed.
    async lendToOverlapTimer({ overlapName, release, awaitTimer }) {
      const template = await templateCard();
      const scope = (
        await permissions.deriveScope([template], { lowerPositive: [envGrant] })
      ).unwrap();
      const overlap = await TsOverlap.client.upsert({ name: overlapName });
      let result;
      if (awaitTimer) {
        result = await overlap.armAndAwaitTimer({ release }, { scopeCard: scope });
      } else {
        const armed = await overlap.armTimer({ release }, { scopeCard: scope });
        let observations = await overlap.observations();
        while (observations.length === 0) {
          await new Promise((resolve) => setTimeout(resolve, 100));
          observations = await overlap.observations();
        }
        result = { armed, observation: observations[0]! };
      }
      scope.release();
      template.release();
      return result;
    },
  },
});

export const PermissionNoAuthority = defineAgent({
  name: 'PermissionNoAuthority',
  id: { name: z.string() },
  methods: {
    deriveFromWallet: method({ input: {}, returns: z.string() }),
  },
});

export const PermissionNoAuthorityImpl = PermissionNoAuthority.implement({
  init: () => ({}),
  methods: {
    async deriveFromWallet() {
      const result = await permissions.deriveFromWallet({ lowerPositive: [inspectGrant] });
      if (result.isOk()) {
        result.unwrap().release();
        return 'derived';
      }
      return result.unwrapErr().kind;
    },
  },
});
