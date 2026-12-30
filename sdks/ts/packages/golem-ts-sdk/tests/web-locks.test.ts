import { beforeEach, describe, expect, it, vi } from 'vitest';
import { z } from 'zod';
import { invocationId } from 'golem:agent/invocation-context@2.0.0';
import { installWebLocks } from '../src/internal/webLocks';
import { schemaValueToWit, v } from '../src/internal/schema-model';
import { selectSelfAgent } from './selfAgentTestSupport';

beforeEach(() => {
  Object.defineProperty(globalThis, 'navigator', { value: {}, configurable: true });
  installWebLocks();
});

describe('Web Locks', () => {
  it('cancels queued work on failure but keeps a running callback exclusive until it settles', async () => {
    const sdk = await import('../src');
    let release!: () => void;
    let enter!: () => void;
    const gate = new Promise<void>((resolve) => (release = resolve));
    const entered = new Promise<void>((resolve) => (enter = resolve));
    let queuedRan = false;
    const events: string[] = [];
    const pending: Promise<unknown>[] = [];
    sdk
      .defineAgent({
        name: 'LockFailure',
        id: {},
        methods: { fail: sdk.method({ input: {}, returns: z.void() }) },
      })
      .implement({
        init: () => ({}),
        methods: {
          async fail() {
            pending.push(
              navigator.locks
                .request('failed', async () => {
                  enter();
                  await gate;
                  events.push('first left');
                })
                .catch(() => {}),
            );
            await entered;
            pending.push(
              navigator.locks
                .request('failed', () => {
                  queuedRan = true;
                })
                .catch(() => {}),
            );
            throw new Error('invocation failed');
          },
        },
      });
    selectSelfAgent('LockFailure');
    const input = schemaValueToWit(v.record([]));
    await sdk.guest.initialize('LockFailure', input);
    vi.mocked(invocationId).mockReturnValue({
      owner: { tag: 'agent', val: { uuid: { highBits: 1n, lowBits: 2n } } },
      id: { highBits: 3n, lowBits: 4n },
    });
    await expect(sdk.guest.invoke('fail', input)).rejects.toMatchObject({ tag: 'custom-error' });
    vi.mocked(invocationId).mockReturnValue(undefined);
    const next = navigator.locks.request('failed', () => events.push('next entered'));
    expect(await navigator.locks.query()).toEqual({
      held: [{ name: 'failed', mode: 'exclusive' }],
      pending: [{ name: 'failed', mode: 'exclusive' }],
    });
    release();
    await Promise.all([...pending, next]);
    expect(queuedRan).toBe(false);
    expect(events).toEqual(['first left', 'next entered']);
  });

  it('holds across awaits and releases after callback rejection', async () => {
    let enter!: () => void;
    const entered = new Promise<void>((resolve) => (enter = resolve));
    let release!: () => void;
    const gate = new Promise<void>((resolve) => (release = resolve));
    const events: string[] = [];
    const first = navigator.locks.request('account', async (lock) => {
      expect(lock).toEqual({ name: 'account', mode: 'exclusive' });
      events.push('first');
      enter();
      await gate;
      events.push('failed');
      throw new Error('failure');
    });
    const failed = expect(first).rejects.toThrow('failure');
    await entered;
    const second = navigator.locks.request('account', () => events.push('second'));
    expect(await navigator.locks.query()).toEqual({
      held: [{ name: 'account', mode: 'exclusive' }],
      pending: [{ name: 'account', mode: 'exclusive' }],
    });
    const other = await navigator.locks.request('other', () => 'independent');
    expect(other).toBe('independent');
    expect(events).toEqual(['first']);
    release();
    await failed;
    await second;
    expect(events).toEqual(['first', 'failed', 'second']);
    expect(await navigator.locks.query()).toEqual({ held: [], pending: [] });
  });

  it('cancels a queued request without running its callback or blocking later requests', async () => {
    let release!: () => void;
    const gate = new Promise<void>((resolve) => (release = resolve));
    const held = navigator.locks.request('queue', () => gate);
    const controller = new AbortController();
    let called = false;
    const cancelled = navigator.locks.request('queue', { signal: controller.signal }, () => {
      called = true;
    });
    const rejected = expect(cancelled).rejects.toBe('cancelled');
    controller.abort('cancelled');
    await rejected;
    expect(called).toBe(false);
    expect(
      await navigator.locks.request('queue', { ifAvailable: true }, (lock) => lock),
    ).toBeNull();
    const next = navigator.locks.request('queue', () => 17);
    release();
    await held;
    expect(await next).toBe(17);
  });

  it('admits shared holders together without overtaking an exclusive waiter', async () => {
    let release!: () => void;
    const gate = new Promise<void>((resolve) => (release = resolve));
    const first = navigator.locks.request('shared', { mode: 'shared' }, () => gate);
    const second = navigator.locks.request('shared', { mode: 'shared' }, () => gate);
    const events: string[] = [];
    const writer = navigator.locks.request('shared', () => events.push('writer'));
    const reader = navigator.locks.request('shared', { mode: 'shared' }, () =>
      events.push('reader'),
    );
    expect((await navigator.locks.query()).held).toHaveLength(2);
    release();
    await Promise.all([first, second, writer, reader]);
    expect(events).toEqual(['writer', 'reader']);
  });
});
