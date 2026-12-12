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

import { afterEach, describe, expect, it, vi } from 'vitest';

type PermissionsModule = typeof import('../src/host/permissions');
type PublicPermissionsModule = typeof import('../src/permissions');

interface FakeCard {
  readonly name: string;
  readonly id: bigint;
  readonly parents: bigint[];
  disposed: boolean;
  [Symbol.dispose](): void;
}

function fakeCard(name: string, id: bigint, parents: bigint[] = []): FakeCard {
  return {
    name,
    id,
    parents,
    disposed: false,
    [Symbol.dispose]() {
      this.disposed = true;
    },
  };
}

const cardId = (id: bigint) => ({ uuid: { highBits: 7n, lowBits: id } });

type WalletTag = 'concrete' | 'template' | 'scope';

interface Host {
  wallet: { tag: WalletTag; val: FakeCard }[];
  derive: ReturnType<typeof vi.fn>;
  deriveFromWallet: ReturnType<typeof vi.fn>;
  deriveScope: ReturnType<typeof vi.fn>;
  inspectCard: ReturnType<typeof vi.fn>;
  revokeCard: ReturnType<typeof vi.fn>;
  installCard: ReturnType<typeof vi.fn>;
  validateGrant: ReturnType<typeof vi.fn>;
}

const MODULES = [
  'golem:permissions/types@0.1.0',
  'golem:permissions/inspect@0.1.0',
  'golem:permissions/derive@0.1.0',
  'golem:permissions/revoke@0.1.0',
  'golem:permissions/wallet@0.1.0',
  'golem:permissions/kernel-introspection@0.1.0',
];

async function loadPermissions(): Promise<{
  host: Host;
  permissions: PermissionsModule;
  publicPermissions: PublicPermissionsModule;
}> {
  vi.resetModules();
  const host: Host = {
    wallet: [{ tag: 'template', val: fakeCard('template', 1n) }],
    derive: vi.fn(async (parent: FakeCard) => ({
      tag: 'concrete',
      val: fakeCard('child', 3n, [parent.id]),
    })),
    deriveFromWallet: vi.fn(async () => ({
      tag: 'concrete',
      val: fakeCard('wallet-derived', 2n, [1n]),
    })),
    deriveScope: vi.fn(async (parents: FakeCard[]) =>
      fakeCard(
        'scope',
        4n,
        parents.map((parent) => parent.id),
      ),
    ),
    inspectCard: vi.fn(async () => ({
      lowerPositive: [
        { class_: 'env', owner: '*/*/*/*/*', recipient: '*', verb: 'read', resourceId: 'A' },
      ],
      lowerNegative: [],
      upperPositive: [],
      upperNegative: [],
    })),
    revokeCard: vi.fn(async () => 2),
    installCard: vi.fn(async () => undefined),
    validateGrant: vi.fn(),
  };
  vi.doMock('golem:permissions/types@0.1.0', () => ({
    id: async (card: FakeCard) => cardId(card.id),
    parents: async (card: FakeCard) => card.parents.map(cardId),
    expiresAt: async (card: FakeCard) =>
      card.name === 'child'
        ? { seconds: 1_700_000_000n, nanoseconds: 5 }
        : card.name === 'scope'
          ? { seconds: 1_600_000_000n, nanoseconds: 7 }
          : undefined,
  }));
  vi.doMock('golem:permissions/inspect@0.1.0', () => ({ inspectCard: host.inspectCard }));
  vi.doMock('golem:permissions/derive@0.1.0', () => ({
    derive: host.derive,
    deriveFromWallet: host.deriveFromWallet,
    deriveScope: host.deriveScope,
  }));
  vi.doMock('golem:permissions/revoke@0.1.0', () => ({ revokeCard: host.revokeCard }));
  vi.doMock('golem:permissions/wallet@0.1.0', () => ({
    selfWallet: async () => host.wallet,
    selfVersion: async () => ({ walletIdHash: new Uint8Array([1, 2]), generation: 9n }),
    installCard: host.installCard,
  }));
  vi.doMock('golem:permissions/kernel-introspection@0.1.0', () => ({
    listModules: () => [{ className: 'env', verbs: ['read'] }],
    validateGrant: host.validateGrant,
  }));
  return {
    host,
    permissions: await import('../src/host/permissions'),
    publicPermissions: await import('../src/permissions'),
  };
}

const envGrant = {
  class: 'env',
  owner: '*/*/*/*/*',
  recipient: '*',
  verb: 'read',
  resourceId: 'SCOPE_ENV',
} as const;
const grant = (resourceId: string) => ({ ...envGrant, resourceId });
const rawGrant = (resourceId: string) => ({
  class_: 'env',
  owner: '*/*/*/*/*',
  recipient: '*',
  verb: 'read',
  resourceId,
});

async function walletCard<Tag extends WalletTag>(
  permissions: PermissionsModule,
  tag: Tag,
): Promise<
  Extract<Awaited<ReturnType<PermissionsModule['wallet']>>[number], { tag: Tag }>['card']
> {
  const entry = (await permissions.wallet()).find((card) => card.tag === tag);
  if (entry === undefined) throw new Error(`no ${tag} wallet card`);
  return entry.card as never;
}

afterEach(() => {
  for (const module of MODULES) vi.doUnmock(module);
  vi.resetModules();
});

describe('permission cards', () => {
  it('borrows cards for inspection and interns card IDs for equality', async () => {
    const { permissions } = await loadPermissions();
    const template = await walletCard(permissions, 'template');
    const parent = (await permissions.deriveFromWallet({ upperPositive: [envGrant] })).unwrap();
    const child = (await parent.derive({})).unwrap();

    expect(await parent.parents()).toEqual([await template.id()]);
    expect((await child.parents())[0]).toBe(await parent.id());
    expect((await child.parents())[0].equals(await parent.id())).toBe(true);
    expect((await child.id()).equals(await parent.id())).toBe(false);
    expect(new Set([await parent.id(), await parent.id(), await child.id()]).size).toBe(2);
    expect(String(await parent.id())).toBe('CardId(<redacted>)');
    expect(`${await parent.id()}`).toBe('CardId(<redacted>)');
    expect(JSON.stringify({ id: await parent.id() })).toBe('{"id":"CardId(<redacted>)"}');
    expect(await child.expiresAt()).toEqual({ seconds: 1_700_000_000n, nanoseconds: 5 });
    expect(await parent.expiresAt()).toBeUndefined();
    expect((await parent.inspect()).unwrap()).toEqual({
      lowerPositive: [grant('A')],
      lowerNegative: [],
      upperPositive: [],
      upperNegative: [],
    });
    expect(parent.isMoved()).toBe(false);
  });

  it('sends each bounds list to its own WIT parameter', async () => {
    const { host, permissions } = await loadPermissions();
    const parent = (
      await permissions.deriveFromWallet(
        {
          lowerPositive: [grant('lp')],
          lowerNegative: [grant('ln')],
          upperPositive: [grant('up')],
          upperNegative: [grant('un')],
        },
        permissions.Lifespan.iso8601('P1D'),
      )
    ).unwrap();
    expect(host.deriveFromWallet).toHaveBeenCalledWith(
      [rawGrant('lp')],
      [rawGrant('ln')],
      [rawGrant('up')],
      [rawGrant('un')],
      { iso8601: 'P1D' },
    );

    await parent.derive({ upperPositive: [grant('keep')], lowerNegative: [grant('deny')] });
    expect(host.derive).toHaveBeenCalledWith(
      expect.objectContaining({ name: 'wallet-derived' }),
      [],
      [rawGrant('deny')],
      [rawGrant('keep')],
      [],
      undefined,
    );

    await permissions.deriveScope([parent], { upperNegative: [grant('scope-deny')] });
    expect(host.deriveScope).toHaveBeenCalledWith(
      [expect.objectContaining({ name: 'wallet-derived' })],
      [],
      [],
      [],
      [rawGrant('scope-deny')],
    );
    expect(parent.isMoved()).toBe(false);
  });

  it('builds ISO-8601 lifespans from SDK durations', async () => {
    const { permissions } = await loadPermissions();
    const { Duration } = await import('../src/host/retryBuilder');
    expect(permissions.Lifespan.of(Duration.milliseconds(1500)).iso8601).toBe('PT1.5S');
    expect(permissions.Lifespan.of(Duration.hours(2)).iso8601).toBe('PT7200S');
    expect(permissions.Lifespan.of(Duration.nanoseconds(1)).iso8601).toBe('PT0.000000001S');
    expect(() => permissions.Lifespan.of(Duration.nanoseconds(0))).toThrow(RangeError);
    expect(permissions.Lifespan.iso8601('P1DT2H').iso8601).toBe('P1DT2H');
    const parent = (await permissions.deriveFromWallet({})).unwrap();
    await expect(
      parent.derive({}, { iso8601: 'PT1S' } as unknown as InstanceType<
        PermissionsModule['Lifespan']
      >),
    ).rejects.toThrow(/expected a Lifespan/);
  });

  it('maps host permission errors into Result.err and rethrows traps', async () => {
    const { host, permissions } = await loadPermissions();
    host.deriveFromWallet.mockImplementationOnce(() => {
      throw { tag: 'upper-bound-too-broad', val: 'grant exceeds the wallet' };
    });
    const failed = await permissions.deriveFromWallet({ upperPositive: [envGrant] });
    expect(failed.isErr()).toBe(true);
    const error = failed.unwrapErr();
    expect(error).toBeInstanceOf(permissions.PermissionError);
    expect(error).toMatchObject({
      kind: 'upper-bound-too-broad',
      details: 'grant exceeds the wallet',
    });

    const trap = new Error('host trap');
    host.deriveFromWallet.mockImplementationOnce(() => {
      throw trap;
    });
    await expect(permissions.deriveFromWallet({})).rejects.toThrow(trap);

    host.deriveFromWallet.mockImplementationOnce(() => {
      throw { tag: 'card-polymorphic-not-usable', val: 'removed from the WIT' };
    });
    await expect(permissions.deriveFromWallet({})).rejects.toThrow();

    host.validateGrant.mockImplementationOnce(() => {
      throw { tag: 'invalid-verb', val: 'fly' };
    });
    expect(permissions.validateGrant({ ...envGrant, verb: 'fly' }).unwrapErr().kind).toBe(
      'invalid-verb',
    );
    expect(host.validateGrant).toHaveBeenCalledWith({ ...rawGrant('SCOPE_ENV'), verb: 'fly' });
  });

  it('pins the permission-error cases to the WIT variant', async () => {
    const { permissions } = await loadPermissions();
    expect(permissions.PERMISSION_ERROR_KINDS).toHaveLength(12);
    expect(new Set(permissions.PERMISSION_ERROR_KINDS).size).toBe(12);
    expect(permissions.PERMISSION_ERROR_KINDS).toContain('install-recipient-mismatch');
  });

  it('keeps a card in place while an async host call borrows it', async () => {
    const { host, permissions } = await loadPermissions();
    let open!: () => void;
    const gate = new Promise<void>((resolve) => {
      open = resolve;
    });
    const view = await host.inspectCard();
    host.inspectCard.mockImplementation(async () => {
      await gate;
      return view;
    });
    const card = (await permissions.deriveFromWallet({})).unwrap();
    const pendingInspect = card.inspect();
    await card.id();
    // The inspection still borrows the card after the identifier call settled.
    expect(() => card.revoke()).toThrow(/borrowed by a pending host call/);
    expect(() => card.release()).toThrow(/borrowed by a pending host call/);
    expect(card.isMoved()).toBe(false);
    expect(host.revokeCard).not.toHaveBeenCalled();

    const parent = (await permissions.deriveFromWallet({})).unwrap();
    const scope = (await permissions.deriveScope([parent], {})).unwrap();
    const pendingScopeInspect = scope.inspect();
    expect(() => scope.release()).toThrow(/borrowed by a pending host call/);
    expect(scope.isMoved()).toBe(false);

    open();
    (await pendingInspect).unwrap();
    (await pendingScopeInspect).unwrap();
    expect((await card.revoke()).unwrap()).toBe(2);
    expect(host.revokeCard).toHaveBeenCalledOnce();
    scope.release();
    expect(scope.isMoved()).toBe(true);
  });

  it('keeps derive parents in place until the derivation settles', async () => {
    const { host, permissions } = await loadPermissions();
    let open!: () => void;
    const gate = new Promise<void>((resolve) => {
      open = resolve;
    });
    const parent = (await permissions.deriveFromWallet({})).unwrap();
    const other = (await permissions.deriveFromWallet({})).unwrap();
    host.derive.mockImplementationOnce(async (card: FakeCard) => {
      await gate;
      return { tag: 'concrete', val: fakeCard('child', 3n, [card.id]) };
    });
    host.deriveScope.mockImplementationOnce(async (parents: FakeCard[]) => {
      await gate;
      return fakeCard(
        'scope',
        4n,
        parents.map((card) => card.id),
      );
    });
    const pendingChild = parent.derive({});
    const pendingScope = permissions.deriveScope([parent, other], {});
    expect(() => parent.revoke()).toThrow(/borrowed by a pending host call/);
    const { AgentId } = await import('../src/agentId');
    const { Uuid } = await import('../src/uuid');
    const target = permissions.Holder.agent(AgentId.fromWit({ uuid: new Uuid(11n, 12n) }));
    expect(() => other.install(target)).toThrow(/borrowed by a pending host call/);
    expect(() => other.release()).toThrow(/borrowed by a pending host call/);
    expect(host.revokeCard).not.toHaveBeenCalled();

    open();
    expect(await (await pendingChild).unwrap().parents()).toEqual([await parent.id()]);
    (await pendingScope).unwrap();
    other.release();
    expect((await parent.revoke()).unwrap()).toBe(2);
  });

  it('releases the borrowed scope parents when a later parent cannot be borrowed', async () => {
    const { host, permissions } = await loadPermissions();
    const first = (await permissions.deriveFromWallet({})).unwrap();
    const moved = (await permissions.deriveFromWallet({})).unwrap();
    moved.release();
    await expect(permissions.deriveScope([first, moved], {})).rejects.toThrow(/already been moved/);
    expect(host.deriveScope).not.toHaveBeenCalled();
    first.release();
    expect(first.isMoved()).toBe(true);
  });

  it('returns host permission errors of an async inspection as Result.err', async () => {
    const { host, permissions } = await loadPermissions();
    const card = (await permissions.deriveFromWallet({})).unwrap();
    host.inspectCard.mockImplementationOnce(async () => {
      throw { tag: 'not-permitted', val: 'no inspect authority' };
    });
    expect((await card.inspect()).unwrapErr().kind).toBe('not-permitted');
    const trap = new Error('host trap');
    host.inspectCard.mockImplementationOnce(async () => {
      throw trap;
    });
    await expect(card.inspect()).rejects.toThrow(trap);
    expect(card.isMoved()).toBe(false);
    expect((await card.revoke()).isOk()).toBe(true);
  });

  it('moves a card before revoking it, even when the host reports an error', async () => {
    const { host, permissions } = await loadPermissions();
    const revoked = (await permissions.deriveFromWallet({})).unwrap();
    expect((await revoked.revoke()).unwrap()).toBe(2);
    expect(revoked.isMoved()).toBe(true);
    await expect(revoked.id()).rejects.toThrow(/already been moved/);
    expect(() => revoked.revoke()).toThrow(/already been moved/);
    expect(host.revokeCard).toHaveBeenCalledOnce();

    const denied = (await permissions.deriveFromWallet({})).unwrap();
    host.revokeCard.mockImplementationOnce(() => {
      throw { tag: 'not-permitted', val: 'no revoke authority' };
    });
    expect((await denied.revoke()).unwrapErr().kind).toBe('not-permitted');
    expect(denied.isMoved()).toBe(true);
    await expect(denied.inspect()).rejects.toThrow(/already been moved/);
  });

  it('installs a card on an agent holder and moves it on failure', async () => {
    const { host, permissions } = await loadPermissions();
    const { AgentId } = await import('../src/agentId');
    const { Uuid } = await import('../src/uuid');
    const target = permissions.Holder.agent(AgentId.fromWit({ uuid: new Uuid(11n, 12n) }));
    const installed = (await permissions.deriveFromWallet({})).unwrap();
    expect((await installed.install(target)).isOk()).toBe(true);
    expect(host.installCard).toHaveBeenCalledWith(
      expect.objectContaining({ name: 'wallet-derived' }),
      {
        tag: 'agent',
        val: { uuid: { highBits: 11n, lowBits: 12n } },
      },
    );
    expect(installed.isMoved()).toBe(true);

    const mismatched = (await permissions.deriveFromWallet({})).unwrap();
    host.installCard.mockImplementationOnce(() => {
      throw { tag: 'install-recipient-mismatch', val: 'no matching recipient' };
    });
    expect((await mismatched.install(target)).unwrapErr().kind).toBe('install-recipient-mismatch');
    expect(mismatched.isMoved()).toBe(true);

    const kept = (await permissions.deriveFromWallet({})).unwrap();
    expect(() => kept.install({ tag: 'agent', val: target.val } as never)).toThrow(TypeError);
    expect(kept.isMoved()).toBe(false);
  });

  it('labels each wallet card with its kind and its own card type', async () => {
    const { host, permissions } = await loadPermissions();
    host.wallet = [
      { tag: 'concrete', val: fakeCard('concrete', 11n) },
      { tag: 'template', val: fakeCard('template', 12n) },
      { tag: 'scope', val: fakeCard('scope', 13n, [12n]) },
    ];
    const [concrete, template, scope] = await permissions.wallet();
    expect(Object.isFrozen(concrete)).toBe(true);
    if (concrete.tag !== 'concrete' || template.tag !== 'template' || scope.tag !== 'scope') {
      throw new Error('the wallet lost the host order or labels');
    }
    expect(concrete.card).toBeInstanceOf(permissions.PermissionCard);
    expect(concrete.card).not.toBeInstanceOf(permissions.PolymorphicPermissionCard);
    expect(template.card).toBeInstanceOf(permissions.PolymorphicPermissionCard);
    expect(template.card).not.toBeInstanceOf(permissions.PermissionCard);
    expect(scope.card).toBeInstanceOf(permissions.ScopeCard);
    expect(scope.card).not.toBeInstanceOf(permissions.PermissionCard);
    expect(scope.card).not.toBeInstanceOf(permissions.PolymorphicPermissionCard);
    expect(await scope.card.parents()).toEqual([await template.card.id()]);
    expect(await scope.card.expiresAt()).toEqual({ seconds: 1_600_000_000n, nanoseconds: 7 });

    concrete.card.release();
    template.card.release();
    scope.card.release();
    expect(host.wallet.map((entry) => entry.val.disposed)).toEqual([true, true, true]);
    expect(scope.card.isMoved()).toBe(true);
    await expect(scope.card.expiresAt()).rejects.toThrow(/already been released/);
  });

  it('releases the adopted wallet cards when a later entry fails', async () => {
    const { host, permissions } = await loadPermissions();
    const shared = fakeCard('shared', 21n);
    const held = (await permissions.deriveFromWallet({})).unwrap();
    host.deriveFromWallet.mockImplementationOnce(() => ({ tag: 'concrete', val: shared }));
    const owner = (await permissions.deriveFromWallet({})).unwrap();
    const first = fakeCard('first', 22n);
    const last = fakeCard('last', 23n);
    host.wallet = [
      { tag: 'concrete', val: first },
      { tag: 'template', val: shared },
      { tag: 'concrete', val: last },
    ];
    await expect(permissions.wallet()).rejects.toThrow(/already owned/);
    expect(first.disposed).toBe(true);
    expect(last.disposed).toBe(true);
    // The failing entry belongs to another card, which keeps it.
    expect(shared.disposed).toBe(false);
    expect(owner.isMoved()).toBe(false);
    expect(held.isMoved()).toBe(false);

    // An entry that fails for another reason is disposed, and a cleanup failure neither stops
    // the rest of the cleanup nor hides the original error.
    const failingRelease = fakeCard('failing-release', 25n);
    failingRelease[Symbol.dispose] = () => {
      throw new Error('dispose failed');
    };
    const unknown = fakeCard('unknown', 24n);
    const after = fakeCard('after', 26n);
    host.wallet = [
      { tag: 'concrete', val: failingRelease },
      { tag: 'other' as never, val: unknown },
      { tag: 'scope', val: after },
    ];
    await expect(permissions.wallet()).rejects.toThrow(/unknown wallet card kind 'other'/);
    expect(unknown.disposed).toBe(true);
    expect(after.disposed).toBe(true);
  });

  it('returns owned wallet cards that the caller can release', async () => {
    const { host, permissions } = await loadPermissions();
    const card = await walletCard(permissions, 'template');
    card.release();
    expect(host.wallet[0].val.disposed).toBe(true);
    expect(card.isMoved()).toBe(true);
    expect(() => card.release()).toThrow(/already been moved/);
    expect(await permissions.walletVersion()).toEqual({
      walletIdHash: new Uint8Array([1, 2]),
      generation: 9n,
    });
    expect(permissions.listModules()).toEqual([{ className: 'env', verbs: ['read'] }]);
  });

  it('borrows scope parents and rejects a moved parent before the host call', async () => {
    const { host, permissions } = await loadPermissions();
    const parent = (await permissions.deriveFromWallet({})).unwrap();
    const scope = (await permissions.deriveScope([parent], { upperPositive: [envGrant] })).unwrap();
    expect(await scope.parents()).toEqual([await parent.id()]);
    expect(parent.isMoved()).toBe(false);
    parent.release();
    await expect(permissions.deriveScope([parent], {})).rejects.toThrow(/already been moved/);
    expect(host.deriveScope).toHaveBeenCalledOnce();
  });

  it('derives a scope card that has no persistent-card operations', async () => {
    const { host, permissions } = await loadPermissions();
    const parent = (await permissions.deriveFromWallet({})).unwrap();
    const scope = (await permissions.deriveScope([parent], { lowerPositive: [envGrant] })).unwrap();
    expect(scope).toBeInstanceOf(permissions.ScopeCard);
    expect(scope).not.toBeInstanceOf(permissions.PermissionCard);
    expect(Object.isFrozen(scope)).toBe(true);
    for (const operation of ['revoke', 'install', 'derive']) {
      expect(operation in scope).toBe(false);
    }
    // The host reports the earliest expiry of the scope card's root cards.
    expect(await scope.expiresAt()).toEqual({ seconds: 1_600_000_000n, nanoseconds: 7 });
    expect(Object.isFrozen(await scope.expiresAt())).toBe(true);
    expect((await scope.inspect()).unwrap().lowerPositive).toEqual([grant('A')]);
    expect(() => JSON.stringify(scope)).toThrow(/cannot be serialized/);

    const nested = (await permissions.deriveScope([scope, parent], {})).unwrap();
    expect(host.deriveScope).toHaveBeenLastCalledWith(
      [
        expect.objectContaining({ name: 'scope' }),
        expect.objectContaining({ name: 'wallet-derived' }),
      ],
      [],
      [],
      [],
      [],
    );
    nested.release();
    expect(nested.isMoved()).toBe(true);
    await expect(nested.id()).rejects.toThrow(/already been released/);
    await expect(permissions.deriveScope([nested], {})).rejects.toThrow(/already been released/);
    expect(scope.isMoved()).toBe(false);
  });

  it('preserves the host template tag for wallet and child derivation', async () => {
    const { host, permissions } = await loadPermissions();
    host.deriveFromWallet.mockReturnValueOnce({ tag: 'template', val: fakeCard('parent', 10n) });
    host.derive.mockReturnValueOnce({ tag: 'template', val: fakeCard('child', 11n) });
    const parent = (await permissions.deriveFromWallet({})).unwrap();
    const child = (await parent.derive({})).unwrap();
    for (const card of [parent, child]) {
      expect(card).toBeInstanceOf(permissions.PolymorphicPermissionCard);
      expect(card).not.toBeInstanceOf(permissions.PermissionCard);
      card.release();
    }
  });

  it('gives template cards the persistent operations, and derives concrete children', async () => {
    const { host, permissions } = await loadPermissions();
    const template = await walletCard(permissions, 'template');
    expect((await template.inspect()).unwrap().lowerPositive).toEqual([grant('A')]);
    expect(await template.expiresAt()).toBeUndefined();

    const child = (await template.derive({ lowerPositive: [envGrant] })).unwrap();
    expect(child).toBeInstanceOf(permissions.PermissionCard);
    expect(child).not.toBeInstanceOf(permissions.PolymorphicPermissionCard);
    expect(await child.parents()).toEqual([await template.id()]);

    const scope = (
      await permissions.deriveScope([template], { lowerPositive: [envGrant] })
    ).unwrap();
    expect(host.deriveScope).toHaveBeenLastCalledWith(
      [expect.objectContaining({ name: 'template' })],
      [rawGrant('SCOPE_ENV')],
      [],
      [],
      [],
    );
    expect(await scope.parents()).toEqual([await template.id()]);
    expect(template.isMoved()).toBe(false);

    host.revokeCard.mockImplementationOnce(() => {
      throw { tag: 'not-permitted', val: 'no revoke authority' };
    });
    expect((await template.revoke()).unwrapErr().kind).toBe('not-permitted');
    expect(template.isMoved()).toBe(true);
    await expect(template.derive({})).rejects.toThrow(/already been moved/);

    const { AgentId } = await import('../src/agentId');
    const { Uuid } = await import('../src/uuid');
    host.wallet = [{ tag: 'template', val: fakeCard('template', 1n) }];
    const installed = await walletCard(permissions, 'template');
    host.installCard.mockImplementationOnce(() => {
      throw { tag: 'install-recipient-mismatch', val: 'no matching recipient' };
    });
    const target = permissions.Holder.agent(AgentId.fromWit({ uuid: new Uuid(1n, 2n) }));
    expect((await installed.install(target)).unwrapErr().kind).toBe('install-recipient-mismatch');
    expect(installed.isMoved()).toBe(true);
    expect(() => installed.install(target)).toThrow(/already been moved/);
  });

  it('compares cards by identity in structural equality', async () => {
    const { permissions } = await loadPermissions();
    await import('../src/index');
    const { deepEqual } = await import('../src/internal/schema-model/model');
    const { compileSchema } = await import('../src/schema/adapter');
    const { sourceValueIsCanonical } = await import('../src/schema/codec');
    const { s } = await import('../src/schema/markers');
    const { z } = await import('zod');
    const first = (await permissions.deriveFromWallet({})).unwrap();
    const second = (await permissions.deriveFromWallet({})).unwrap();
    expect(deepEqual(first, first)).toBe(true);
    expect(deepEqual(first, second)).toBe(false);
    expect(deepEqual({ card: first }, { card: second })).toBe(false);

    const codec = compileSchema(
      z.object({
        a: s.permissionCard({ polymorphic: false }),
        b: s.permissionCard({ polymorphic: false }),
      }),
    );
    const source = { a: first, b: second };
    expect(sourceValueIsCanonical(codec, source, codec.toValue(source))).toBe(true);
    expect(sourceValueIsCanonical(codec, source, codec.toValue({ a: second, b: first }))).toBe(
      false,
    );
  });
});

describe('permission card non-forgeability', () => {
  it('has no public constructor and no forged instances', async () => {
    const { permissions, publicPermissions } = await loadPermissions();
    const { GuestPermissionCardHandle } =
      await import('../src/internal/schema-model/permissionCardHandle');
    const PermissionCard = publicPermissions.PermissionCard as unknown as new (
      ...args: unknown[]
    ) => unknown;
    expect(
      () => new PermissionCard(Symbol('golem:permission-card internal capability'), {}),
    ).toThrow(/internal SDK operation/);
    expect(() => new PermissionCard(undefined, fakeCard('forged', 99n))).toThrow(
      /internal SDK operation/,
    );
    expect(
      () =>
        new (GuestPermissionCardHandle as unknown as new (...args: unknown[]) => unknown)(
          Symbol('golem:permission-card internal capability'),
          fakeCard('forged', 99n),
        ),
    ).toThrow(/internal SDK operation/);

    const forged = Object.create(permissions.PermissionCard.prototype) as InstanceType<
      PermissionsModule['PermissionCard']
    >;
    await expect(forged.id()).rejects.toThrow('invalid permission card');
    expect(() => forged.revoke()).toThrow('invalid permission card');
    await expect(permissions.deriveScope([forged], {})).rejects.toThrow('invalid permission card');

    const PolymorphicPermissionCard =
      publicPermissions.PolymorphicPermissionCard as unknown as new (...args: unknown[]) => unknown;
    expect(
      () => new PolymorphicPermissionCard(Symbol('golem:permission-card internal capability'), {}),
    ).toThrow(/internal SDK operation/);
    expect(() => new PolymorphicPermissionCard(undefined, fakeCard('forged', 99n))).toThrow(
      /internal SDK operation/,
    );
    // A card's kind cannot change after construction.
    const concrete = (await permissions.deriveFromWallet({})).unwrap();
    expect(() =>
      Object.setPrototypeOf(concrete, permissions.PolymorphicPermissionCard.prototype),
    ).toThrow(TypeError);
    expect(concrete).toBeInstanceOf(permissions.PermissionCard);
    expect(concrete).not.toBeInstanceOf(permissions.PolymorphicPermissionCard);
    expect(Object.isFrozen(concrete)).toBe(true);

    const forgedTemplate = Object.create(
      permissions.PolymorphicPermissionCard.prototype,
    ) as InstanceType<PermissionsModule['PolymorphicPermissionCard']>;
    await expect(forgedTemplate.id()).rejects.toThrow('invalid permission card');
    expect(() => forgedTemplate.install(undefined as never)).toThrow(TypeError);
    expect(() => forgedTemplate.release()).toThrow('invalid permission card');
    await expect(permissions.deriveScope([forgedTemplate], {})).rejects.toThrow(
      'invalid permission card',
    );
    await expect(permissions.deriveScope([{} as never], {})).rejects.toThrow(TypeError);

    const CardId = publicPermissions.CardId as unknown as new (...args: unknown[]) => unknown;
    expect(() => new CardId(Symbol('golem:card-id internal capability'), '7:1')).toThrow(
      /internal SDK operation/,
    );
  });

  it('cannot serialize cards or card IDs', async () => {
    const { host, permissions } = await loadPermissions();
    const card = (await permissions.deriveFromWallet({})).unwrap();
    expect(() => JSON.stringify(card)).toThrow(/cannot be serialized/);
    expect(Object.keys(card)).toEqual([]);
    const template = await walletCard(permissions, 'template');
    expect(() => JSON.stringify({ template })).toThrow(/cannot be serialized/);
    expect(Object.keys(template)).toEqual([]);
    host.wallet = [{ tag: 'concrete', val: fakeCard('concrete', 5n) }];
    const listed = await permissions.wallet();
    expect(() => JSON.stringify(listed)).toThrow(/cannot be serialized/);
  });

  it('keeps SDK-internal card conversions out of the public namespace', async () => {
    const { publicPermissions } = await loadPermissions();
    expect(Object.keys(publicPermissions).sort()).toEqual([
      'CardId',
      'Holder',
      'Lifespan',
      'PERMISSION_ERROR_KINDS',
      'PermissionCard',
      'PermissionError',
      'PolymorphicPermissionCard',
      'ScopeCard',
      'deriveFromWallet',
      'deriveScope',
      'listModules',
      'validateGrant',
      'wallet',
      'walletVersion',
    ]);
  });

  it('fails loudly after a card moves through a schema value', async () => {
    const { permissions } = await loadPermissions();
    const { compileSchema } = await import('../src/schema/adapter');
    const { s } = await import('../src/schema/markers');
    const { schemaValueToWit } = await import('../src/internal/schema-model');
    const codec = compileSchema(s.permissionCard({ polymorphic: false }));
    const card = (await permissions.deriveFromWallet({})).unwrap();

    expect(() => codec.toValue({ id: 'not-a-card' })).toThrow(/Expected a PermissionCard/);
    const tree = schemaValueToWit(codec.toValue(card));
    expect(tree.valueNodes[tree.root]).toMatchObject({ tag: 'permission-card-handle' });
    expect(card.isMoved()).toBe(true);
    await expect(card.derive({})).rejects.toThrow(/already been moved/);
    expect(() => schemaValueToWit(codec.toValue(card))).toThrow(/already transferred/);

    const templateCodec = compileSchema(s.permissionCard({ polymorphic: true }));
    const template = await walletCard(permissions, 'template');
    const templateTree = schemaValueToWit(templateCodec.toValue(template));
    expect(templateTree.valueNodes[templateTree.root]).toMatchObject({
      tag: 'permission-card-handle',
    });
    expect(template.isMoved()).toBe(true);
    await expect(template.inspect()).rejects.toThrow(/already been moved/);
    expect(() => schemaValueToWit(templateCodec.toValue(template))).toThrow(/already transferred/);
  });

  it('keeps each schema flag to its own card type', async () => {
    const { host, permissions } = await loadPermissions();
    const { compileSchema } = await import('../src/schema/adapter');
    const { s } = await import('../src/schema/markers');
    const { schemaValueFromWit, schemaValueToWit } = await import('../src/internal/schema-model');
    const { PermissionCard: RawPermissionCard } = await import('golem:core/types@2.0.0');
    const concreteCodec = compileSchema(s.permissionCard({ polymorphic: false }));
    const templateCodec = compileSchema(s.permissionCard({ polymorphic: true }));
    // Only instances of the host resource class lift from a wire value.
    host.deriveFromWallet.mockImplementationOnce(() => ({
      tag: 'concrete',
      val: Object.assign(Object.create(RawPermissionCard.prototype), fakeCard('wire', 5n, [1n])),
    }));
    const concrete = (await permissions.deriveFromWallet({})).unwrap();
    const template = await walletCard(permissions, 'template');

    expect(() => templateCodec.toValue(concrete)).toThrow(/Expected a PolymorphicPermissionCard/);
    expect(() => concreteCodec.toValue(template)).toThrow(/Expected a PermissionCard/);
    expect(concrete.isMoved()).toBe(false);
    expect(template.isMoved()).toBe(false);
    expect(s.permissionCard({ polymorphic: true })['~standard'].validate(concrete)).toHaveProperty(
      'issues',
    );
    expect(s.permissionCard({ polymorphic: false })['~standard'].validate(template)).toHaveProperty(
      'issues',
    );
    expect(() => s.permissionCard({ polymorphic: 'yes' } as never)).toThrow(TypeError);

    // A local schema round trip decodes a card as the declared type.
    const decoded = templateCodec.fromValue(
      schemaValueFromWit(schemaValueToWit(concreteCodec.toValue(concrete))),
    );
    expect(concrete.isMoved()).toBe(true);
    expect(decoded).toBeInstanceOf(permissions.PolymorphicPermissionCard);
    expect(await decoded.parents()).toEqual([await template.id()]);

    // A local decode would put the card's handle into a second card, also of the other kind.
    expect(() => templateCodec.fromValue(templateCodec.toValue(template))).toThrow(
      /already held by another card/,
    );
    expect(() => concreteCodec.fromValue(templateCodec.toValue(template))).toThrow(
      /already held by another card/,
    );
    expect(template.isMoved()).toBe(false);
    const other = (await permissions.deriveFromWallet({})).unwrap();
    expect(() => templateCodec.fromValue(concreteCodec.toValue(other))).toThrow(
      /already held by another card/,
    );
    expect(other.isMoved()).toBe(false);
  });
});
