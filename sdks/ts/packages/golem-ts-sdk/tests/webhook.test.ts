import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { PromiseId } from 'golem:api/host@1.5.0';
import { createWebhook } from '../src/webhook';

const host = vi.hoisted(() => {
  vi.resetModules();
  return { createPromise: vi.fn(), getPromise: vi.fn(), createWebhook: vi.fn() };
});
vi.mock('golem:api/host@1.5.0', () => host);
vi.mock('golem:agent/host@2.0.0', () => ({
  createWebhook: host.createWebhook,
}));

beforeEach(() => vi.resetAllMocks());

describe('webhook initialization', () => {
  it('exposes the URL after creation without waiting for the payload', async () => {
    let created!: (id: PromiseId) => void;
    let registered!: (url: string) => void;
    let received!: (bytes: Uint8Array) => void;
    host.createPromise.mockReturnValue(new Promise<PromiseId>((resolve) => (created = resolve)));
    host.createWebhook.mockReturnValue(new Promise<string>((resolve) => (registered = resolve)));
    const incoming = new Promise<Uint8Array>((resolve) => (received = resolve));
    host.getPromise.mockReturnValue({ get: () => incoming });
    const id: PromiseId = {
      agentId: { uuid: { highBits: 1n, lowBits: 2n } },
      fingerprint: { highBits: 3n, lowBits: 4n },
      oplogIdx: 19n,
    };

    const webhook = createWebhook();
    let urlReady = false;
    const url = webhook.getUrl().then((value) => {
      urlReady = true;
      return value;
    });
    await Promise.resolve();
    expect(urlReady).toBe(false);
    created(id);
    await Promise.resolve();
    expect(urlReady).toBe(false);
    registered('https://example.com/webhook/19');
    await expect(url).resolves.toBe('https://example.com/webhook/19');
    await expect(webhook.getUrl()).resolves.toBe('https://example.com/webhook/19');

    let payloadReady = false;
    const payload = Promise.resolve(webhook).then((value) => {
      payloadReady = true;
      return value;
    });
    await Promise.resolve();
    expect(payloadReady).toBe(false);
    received(new Uint8Array([0, 255, 19]));
    expect((await payload).bytes()).toEqual(new Uint8Array([0, 255, 19]));
  });

  it('propagates creation failure to both the URL and payload wait', async () => {
    const failure = new Error('promise storage unavailable');
    host.createPromise.mockRejectedValue(failure);
    const unhandled: unknown[] = [];
    const onUnhandled = (reason: unknown) => unhandled.push(reason);
    process.on('unhandledRejection', onUnhandled);
    const webhook = createWebhook();
    // The caller keeps the handle and observes it only after the creation failed.
    await new Promise((resolve) => setTimeout(resolve, 0));
    process.off('unhandledRejection', onUnhandled);
    expect(unhandled).toEqual([]);
    await Promise.all([
      expect(webhook.getUrl()).rejects.toBe(failure),
      expect(Promise.resolve(webhook)).rejects.toBe(failure),
    ]);
  });

  it('propagates registration failure to both the URL and payload wait', async () => {
    const failure = new Error('deployment lookup unavailable');
    host.createPromise.mockResolvedValue({
      agentId: { uuid: { highBits: 1n, lowBits: 2n } },
      fingerprint: { highBits: 3n, lowBits: 4n },
      oplogIdx: 23n,
    } satisfies PromiseId);
    host.createWebhook.mockRejectedValue(failure);
    const webhook = createWebhook();
    await Promise.all([
      expect(webhook.getUrl()).rejects.toBe(failure),
      expect(Promise.resolve(webhook)).rejects.toBe(failure),
    ]);
  });
});
