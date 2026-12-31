import { describe, expect, it, vi } from 'vitest';
import { connectWebsocket, WebsocketError } from '../src/websocket';

const host = vi.hoisted(() => {
  vi.resetModules();
  return { connect: vi.fn() };
});
vi.mock('golem:websocket/client@1.5.0', () => ({ WebsocketConnection: host }));

describe('websocket reconstruction', () => {
  it('waits for connect and maps an asynchronous handshake rejection', async () => {
    let reject!: (error: unknown) => void;
    host.connect.mockReturnValue(
      new Promise((_, fail) => {
        reject = fail;
      }),
    );
    let settled = false;
    const connecting = connectWebsocket('wss://test').finally(() => {
      settled = true;
    });
    await Promise.resolve();
    expect(settled).toBe(false);
    const failure = { tag: 'connection-failure', val: 'handshake refused' };
    reject(failure);
    await expect(connecting).rejects.toMatchObject({
      operation: 'connect',
      tag: 'connection-failure',
      cause: failure,
    });
  });

  it('forwards the policy and normalizes absence to undefined', async () => {
    host.connect.mockResolvedValue({});
    await connectWebsocket('wss://test');
    expect(host.connect).toHaveBeenLastCalledWith('wss://test', undefined, undefined);
    for (const reconstructionPolicy of [
      'reconnect-automatically',
      'report-connection-loss',
    ] as const) {
      await connectWebsocket('wss://test', { headers: [['a', 'b']], reconstructionPolicy });
      expect(host.connect).toHaveBeenLastCalledWith(
        'wss://test',
        [['a', 'b']],
        reconstructionPolicy,
      );
    }
  });

  it('preserves payloadless loss from every operation', async () => {
    const loss = { tag: 'session-lost' };
    host.connect.mockResolvedValue({
      async send() {
        throw loss;
      },
      receive() {
        return Promise.reject(loss);
      },
      receiveWithTimeout() {
        return Promise.reject(loss);
      },
      async close() {
        throw loss;
      },
    });
    const socket = await connectWebsocket('wss://test');
    await expect(socket.send('hello')).rejects.toMatchObject({ tag: 'session-lost', cause: loss });
    await expect(socket.close()).rejects.toMatchObject({ tag: 'session-lost', cause: loss });
    await expect(socket.receive()).rejects.toMatchObject({ tag: 'session-lost', cause: loss });
    await expect(socket.receiveWithTimeout(1)).rejects.toMatchObject({
      tag: 'session-lost',
      cause: loss,
    });
    expect(new WebsocketError({ tag: 'not-a-host-tag' }, 'send').tag).toBeUndefined();
    expect(new WebsocketError(new Error('host', { cause: loss }), 'send').tag).toBe('session-lost');
  });

  it('preserves the typed egress refusal from connect', async () => {
    host.connect.mockRejectedValueOnce(
      new Error('host', { cause: { tag: 'egress-auth', val: 'consent-pending' } }),
    );
    await expect(connectWebsocket('wss://test')).rejects.toMatchObject({
      tag: 'egress-auth',
      egressAuthKind: 'consent-pending',
    });
  });

  it.each(['send', 'close'] as const)('waits for host %s completion', async (operation) => {
    let release!: () => void;
    const pending = new Promise<void>((resolve) => {
      release = resolve;
    });
    host.connect.mockResolvedValue({ [operation]: () => pending });
    const socket = await connectWebsocket('wss://test');
    let settled = false;
    const completion = (operation === 'send' ? socket.send('hello') : socket.close()).then(() => {
      settled = true;
    });
    await Promise.resolve();
    expect(settled).toBe(false);
    release();
    await completion;
    expect(settled).toBe(true);
  });
});
