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

// Unit tests for the KeyValue / Blobstore / WebSocket surfaces.
//
// The real host bindings (`wasi:keyvalue/*`, `wasi:blobstore/*`,
// `golem:websocket/*`) are WASM-only and do not resolve under node/vitest, so
// we replace them with in-memory fakes. Key-value and WebSocket use `vi.mock`,
// while blobstore uses the test alias in `vitest.config.ts`. These fakes let us drive
// the PURE logic the surfaces own — the `forSchema` JSON validate/encode/decode
// round-trip, the typed error classes, the whole-object read, and the
// list-objects paging — without touching a live host.

import { beforeEach, describe, expect, it, vi } from 'vitest';
import * as KvBatch from 'wasi:keyvalue/eventual-batch@0.1.0';
import * as KvEventual from 'wasi:keyvalue/eventual@0.1.0';
import { z } from 'zod';

// Register the Zod Standard Schema walker (compileSchema dispatches on vendor).
import '../src/schema/zod';
import {
  __blobTestState,
  Container as HostContainer,
  OutgoingValue as HostOutgoingValue,
} from './mocks/blobstore';

// ---------------------------------------------------------------------------
// In-memory host fakes (hoisted so the vi.mock factories can reference them)
// ---------------------------------------------------------------------------

const h = vi.hoisted(() => {
  vi.resetModules();
  type Msg = { tag: 'text'; val: string } | { tag: 'binary'; val: Uint8Array };

  // --- keyvalue -------------------------------------------------------------

  class FakeIncomingValue {
    constructor(private readonly bytes: Uint8Array) {}
    incomingValueConsumeSync(): Uint8Array {
      return this.bytes;
    }
  }

  class FakeOutgoingValue {
    bytes: Uint8Array<ArrayBufferLike> = new Uint8Array(0);
    static newOutgoingValue(): FakeOutgoingValue {
      return new FakeOutgoingValue();
    }
    outgoingValueWriteBodySync(value: Uint8Array): void {
      this.bytes = value;
    }
  }

  const kvStores = new Map<string, Map<string, Uint8Array>>();

  class FakeBucket {
    constructor(readonly store: Map<string, Uint8Array>) {}
    static openBucket(name: string): FakeBucket {
      let store = kvStores.get(name);
      if (store === undefined) {
        store = new Map();
        kvStores.set(name, store);
      }
      return new FakeBucket(store);
    }
  }

  // --- websocket ------------------------------------------------------------

  // Holds the most recently constructed fake connection so the receive test can
  // seed its inbox (connectWebsocket does not expose the raw resource).
  const ws: { last: FakeWebsocketConnection | undefined } = { last: undefined };

  class FakeWebsocketConnection {
    sent: Msg[] = [];
    inbox: Msg[] = [];
    closed: { code?: number; reason?: string } | undefined;
    static connect(url: string): FakeWebsocketConnection {
      if (url.startsWith('bad')) {
        throw { tag: 'connection-failure', val: 'refused' };
      }
      const c = new FakeWebsocketConnection();
      ws.last = c;
      return c;
    }
    send(message: Msg): void {
      this.sent.push(message);
    }
    receive(): Msg {
      const m = this.inbox.shift();
      if (m === undefined) throw { tag: 'receive-failure', val: 'empty' };
      return m;
    }
    receiveWithTimeout(_timeoutMs: bigint): Msg | undefined {
      return this.inbox.shift();
    }
    close(code?: number, reason?: string): void {
      this.closed = { code, reason };
    }
    subscribe(): unknown {
      return {};
    }
  }

  return {
    kvStores,
    ws,
    FakeIncomingValue,
    FakeOutgoingValue,
    FakeBucket,
    FakeWebsocketConnection,
  };
});

// ---------------------------------------------------------------------------
// Host binding mocks
// ---------------------------------------------------------------------------

vi.mock('wasi:keyvalue/types@0.1.0', () => ({
  Bucket: h.FakeBucket,
  OutgoingValue: h.FakeOutgoingValue,
  IncomingValue: h.FakeIncomingValue,
}));

vi.mock('wasi:keyvalue/eventual@0.1.0', () => ({
  get: vi.fn(async (bucket: InstanceType<typeof h.FakeBucket>, key: string) => {
    const v = bucket.store.get(key);
    return v === undefined ? undefined : new h.FakeIncomingValue(v);
  }),
  set: vi.fn(
    async (
      bucket: InstanceType<typeof h.FakeBucket>,
      key: string,
      ov: InstanceType<typeof h.FakeOutgoingValue>,
    ) => {
      bucket.store.set(key, ov.bytes);
    },
  ),
  delete_: vi.fn(async (bucket: InstanceType<typeof h.FakeBucket>, key: string) => {
    bucket.store.delete(key);
  }),
  exists: vi.fn(async (bucket: InstanceType<typeof h.FakeBucket>, key: string) =>
    bucket.store.has(key),
  ),
}));

vi.mock('wasi:keyvalue/eventual-batch@0.1.0', () => ({
  getMany: vi.fn(async (bucket: InstanceType<typeof h.FakeBucket>, keys: string[]) =>
    keys.map((k) => {
      const v = bucket.store.get(k);
      return v === undefined ? undefined : new h.FakeIncomingValue(v);
    }),
  ),
  setMany: vi.fn(
    async (
      bucket: InstanceType<typeof h.FakeBucket>,
      kvs: [string, InstanceType<typeof h.FakeOutgoingValue>][],
    ) => {
      for (const [k, ov] of kvs) bucket.store.set(k, ov.bytes);
    },
  ),
  deleteMany: vi.fn(async (bucket: InstanceType<typeof h.FakeBucket>, keys: string[]) => {
    for (const k of keys) bucket.store.delete(k);
  }),
  keys: vi.fn(async (bucket: InstanceType<typeof h.FakeBucket>) => Array.from(bucket.store.keys())),
}));

vi.mock('golem:websocket/client@1.5.0', () => ({
  WebsocketConnection: h.FakeWebsocketConnection,
}));

// ---------------------------------------------------------------------------
// Imports of the surfaces under test (after the mocks are registered)
// ---------------------------------------------------------------------------

import * as keyvalue from '../src/keyvalue';
import * as blobstore from '../src/blobstore';
import * as websocket from '../src/websocket';

beforeEach(() => {
  h.kvStores.clear();
  __blobTestState.containers.clear();
  __blobTestState.lastOutgoingBody = undefined;
  h.ws.last = undefined;
});

// ---------------------------------------------------------------------------
// KeyValue
// ---------------------------------------------------------------------------

describe('keyvalue async set', () => {
  it('waits for host completion and maps asynchronous refusal through schema writes', async () => {
    const bucket = await keyvalue.openBucket('async-set');
    let refuse!: (error: unknown) => void;
    vi.mocked(KvEventual.set).mockImplementationOnce(
      () =>
        new Promise<void>((_, reject) => {
          refuse = reject;
        }),
    );
    let settled = false;
    const pending = bucket
      .forSchema(z.string())
      .set('held', 'asymmetric')
      .finally(() => {
        settled = true;
      });
    await Promise.resolve();
    expect(settled).toBe(false);
    refuse({ trace: () => 'key-value permission denied: write' });
    await expect(pending).rejects.toMatchObject({
      name: 'KeyValueError',
      operation: 'eventual.set',
      trace: 'key-value permission denied: write',
    });
  });
});

describe('keyvalue async delete-many', () => {
  it('waits for asynchronous refusal in raw and schema batch deletions', async () => {
    const bucket = await keyvalue.openBucket('async-delete-many');
    for (const remove of [
      () => bucket.deleteMany(['missing', 'beta', 'beta', 'a']),
      () => bucket.forSchema(z.string()).deleteMany(['missing', 'beta', 'beta', 'a']),
    ]) {
      let refuse!: (error: unknown) => void;
      vi.mocked(KvBatch.deleteMany).mockImplementationOnce(
        () =>
          new Promise<void>((_, reject) => {
            refuse = reject;
          }),
      );
      let settled = false;
      const pending = remove().finally(() => {
        settled = true;
      });
      await Promise.resolve();
      expect(settled).toBe(false);
      refuse({ trace: () => 'key-value permission denied: delete' });
      await expect(pending).rejects.toMatchObject({
        name: 'KeyValueError',
        operation: 'eventual-batch.delete-many',
        trace: 'key-value permission denied: delete',
      });
    }
  });
});

describe('keyvalue async set-many', () => {
  it('waits for asynchronous refusal in raw and schema batch writes', async () => {
    const bucket = await keyvalue.openBucket('async-set-many');
    for (const write of [
      () =>
        bucket.setMany([
          ['beta', new Uint8Array([0, 255, 17])],
          ['empty', new Uint8Array()],
        ]),
      () =>
        bucket.forSchema(z.string()).setMany([
          ['beta', 'asymmetric'],
          ['empty', ''],
        ]),
    ]) {
      let refuse!: (error: unknown) => void;
      vi.mocked(KvBatch.setMany).mockImplementationOnce(
        () =>
          new Promise<void>((_, reject) => {
            refuse = reject;
          }),
      );
      let settled = false;
      const pending = write().finally(() => {
        settled = true;
      });
      await Promise.resolve();
      expect(settled).toBe(false);
      refuse({ trace: () => 'key-value permission denied: write' });
      await expect(pending).rejects.toMatchObject({
        name: 'KeyValueError',
        operation: 'eventual-batch.set-many',
        trace: 'key-value permission denied: write',
      });
    }
  });
});

describe('keyvalue async get', () => {
  it('preserves exact bytes and distinguishes empty from missing values', async () => {
    const bucket = await keyvalue.openBucket('async-get');
    const bytes = new Uint8Array([0, 255, 7, 128, 3]);
    await bucket.set('present', bytes);
    await bucket.set('empty', new Uint8Array(0));
    expect(await bucket.get('present')).toEqual(bytes);
    expect(await bucket.get('empty')).toEqual(new Uint8Array(0));
    expect(await bucket.get('missing')).toBeUndefined();
    const schema = bucket.forSchema(z.string());
    await schema.set('json', 'asymmetric');
    expect(await schema.get('json')).toBe('asymmetric');
    expect(await schema.get('missing')).toBeUndefined();
  });

  it('waits for the host and preserves asynchronous error.trace refusals', async () => {
    const bucket = await keyvalue.openBucket('async-get-refusal');
    let refuse!: (error: unknown) => void;
    vi.mocked(KvEventual.get).mockImplementationOnce(
      () =>
        new Promise((_, reject) => {
          refuse = reject;
        }),
    );
    const pending = bucket.forSchema(z.string()).get('held');
    let settled = false;
    const observed = pending.finally(() => {
      settled = true;
    });
    await Promise.resolve();
    expect(settled).toBe(false);
    refuse({ trace: () => 'key-value permission denied: held' });
    await expect(observed).rejects.toMatchObject({
      name: 'KeyValueError',
      operation: 'eventual.get',
      trace: 'key-value permission denied: held',
    });
  });
});

describe('keyvalue async keys', () => {
  it('preserves the host vector and maps asynchronous refusal for raw and schema buckets', async () => {
    const bucket = await keyvalue.openBucket('keys-values');
    for (const view of [bucket, bucket.forSchema(z.string())]) {
      vi.mocked(KvBatch.keys).mockResolvedValueOnce(['zzz', 'a', 'beta']);
      expect(await view.keys()).toEqual(['zzz', 'a', 'beta']);
      vi.mocked(KvBatch.keys).mockResolvedValueOnce([]);
      expect(await view.keys()).toEqual([]);
      let refuse!: (error: unknown) => void;
      vi.mocked(KvBatch.keys).mockImplementationOnce(
        () =>
          new Promise((_, reject) => {
            refuse = reject;
          }),
      );
      let settled = false;
      const pending = view.keys().finally(() => {
        settled = true;
      });
      await Promise.resolve();
      expect(settled).toBe(false);
      refuse({ trace: () => 'key-value permission denied: list' });
      await expect(pending).rejects.toMatchObject({
        name: 'KeyValueError',
        operation: 'eventual-batch.keys',
        trace: 'key-value permission denied: list',
      });
    }
  });
});

describe('keyvalue async get-many', () => {
  it('preserves ordered duplicates, missing and empty values, including an empty batch', async () => {
    const bucket = await keyvalue.openBucket('get-many-values');
    const bytes = new Uint8Array([0, 255, 7, 128, 3]);
    await bucket.set('a', bytes);
    await bucket.set('b', new Uint8Array([19, 2]));
    await bucket.set('empty', new Uint8Array(0));
    const got = await bucket.getMany(['a', 'missing', 'empty', 'b', 'a']);
    expect(got).toEqual([bytes, undefined, new Uint8Array(0), new Uint8Array([19, 2]), bytes]);
    expect(await bucket.getMany([])).toEqual([]);
    const schema = bucket.forSchema(z.string());
    await schema.set('json', 'asymmetric');
    expect(await schema.getMany(['json', 'missing', 'json'])).toEqual([
      'asymmetric',
      undefined,
      'asymmetric',
    ]);
  });

  it('waits for host completion and maps asynchronous refusal for raw and schema batches', async () => {
    const bucket = await keyvalue.openBucket('get-many-refusal');
    for (const view of [bucket, bucket.forSchema(z.string())]) {
      let refuse!: (error: unknown) => void;
      vi.mocked(KvBatch.getMany).mockImplementationOnce(
        () =>
          new Promise((_, reject) => {
            refuse = reject;
          }),
      );
      let settled = false;
      const pending = view.getMany(['allowed', 'denied', 'allowed']).finally(() => {
        settled = true;
      });
      await Promise.resolve();
      expect(settled).toBe(false);
      refuse({ trace: () => 'key-value permission denied: read' });
      await expect(pending).rejects.toMatchObject({
        name: 'KeyValueError',
        operation: 'eventual-batch.get-many',
        trace: 'key-value permission denied: read',
      });
    }
  });
});

describe('keyvalue async delete', () => {
  it('waits for host completion and maps asynchronous refusal for raw and schema buckets', async () => {
    const bucket = await keyvalue.openBucket('delete-refusal');
    for (const view of [bucket, bucket.forSchema(z.string())]) {
      let refuse!: (error: unknown) => void;
      vi.mocked(KvEventual.delete_).mockImplementationOnce(
        () =>
          new Promise<void>((_, reject) => {
            refuse = reject;
          }),
      );
      let settled = false;
      const pending = view.delete('held').finally(() => {
        settled = true;
      });
      await Promise.resolve();
      expect(settled).toBe(false);
      refuse({ trace: () => 'key-value permission denied: delete' });
      await expect(pending).rejects.toMatchObject({
        name: 'KeyValueError',
        operation: 'eventual.delete',
        trace: 'key-value permission denied: delete',
      });
    }
  });
});

describe('keyvalue async exists', () => {
  it('awaits present and missing results through raw and schema buckets', async () => {
    const bucket = await keyvalue.openBucket('async-exists');
    await bucket.set('present', new Uint8Array([7]));
    expect(await bucket.exists('present')).toBe(true);
    expect(await bucket.forSchema(z.string()).exists('missing')).toBe(false);
  });

  it('waits for the host and maps asynchronous error.trace refusals', async () => {
    const bucket = await keyvalue.openBucket('async-refusal');
    let refuse!: (error: unknown) => void;
    vi.mocked(KvEventual.exists).mockImplementationOnce(
      () =>
        new Promise<boolean>((_, reject) => {
          refuse = reject;
        }),
    );
    const pending = bucket.forSchema(z.string()).exists('held');
    let settled = false;
    const observed = pending.finally(() => {
      settled = true;
    });
    await Promise.resolve();
    expect(settled).toBe(false);
    refuse({ trace: () => 'key-value permission denied: held' });
    await expect(observed).rejects.toMatchObject({
      name: 'KeyValueError',
      operation: 'eventual.exists',
      trace: 'key-value permission denied: held',
    });
  });
});

// NOTE: skipped under the global host-binding alias (vitest alias vs vi.mock); validated in the playground.
describe.skip('keyvalue', () => {
  it('exports the expected public surface', () => {
    expect(typeof keyvalue.openBucket).toBe('function');
    expect(typeof keyvalue.KeyValueError).toBe('function');
  });

  it('round-trips raw Uint8Array values', async () => {
    const bucket = await keyvalue.openBucket('raw');
    expect(await bucket.get('missing')).toBeUndefined();
    expect(await bucket.exists('missing')).toBe(false);
    await bucket.set('a', new Uint8Array([1, 2, 3]));
    expect(await bucket.exists('a')).toBe(true);
    expect(Array.from((await bucket.get('a'))!)).toEqual([1, 2, 3]);
    await bucket.delete('a');
    expect(await bucket.get('a')).toBeUndefined();
  });

  it('batch operations align positionally and report keys', async () => {
    const bucket = await keyvalue.openBucket('batch');
    await bucket.setMany([
      ['x', new Uint8Array([10])],
      ['y', new Uint8Array([20])],
    ]);
    const got = await bucket.getMany(['x', 'absent', 'y']);
    expect(got[0] && Array.from(got[0])).toEqual([10]);
    expect(got[1]).toBeUndefined();
    expect(got[2] && Array.from(got[2])).toEqual([20]);
    expect((await bucket.keys()).sort()).toEqual(['x', 'y']);
    await bucket.deleteMany(['x', 'y']);
    expect(await bucket.keys()).toEqual([]);
  });

  it('forSchema validates + JSON round-trips typed values', async () => {
    const User = z.object({ id: z.string(), age: z.number() });
    const bucket = await keyvalue.openBucket('users');
    const users = bucket.forSchema(User);

    expect(await users.get('u1')).toBeUndefined();
    users.set('u1', { id: 'u1', age: 30 });
    expect(await users.get('u1')).toEqual({ id: 'u1', age: 30 });

    // The raw bytes are UTF-8 JSON, decodable by a plain TextDecoder.
    const raw = (await bucket.get('u1'))!;
    expect(JSON.parse(new TextDecoder().decode(raw))).toEqual({ id: 'u1', age: 30 });

    await users.setMany([
      ['u2', { id: 'u2', age: 1 }],
      ['u3', { id: 'u3', age: 2 }],
    ]);
    expect(await users.getMany(['u2', 'absent', 'u3'])).toEqual([
      { id: 'u2', age: 1 },
      undefined,
      { id: 'u3', age: 2 },
    ]);
  });

  it('forSchema throws on writing a value that fails validation', async () => {
    const Num = z.object({ n: z.number() });
    const bucket = await keyvalue.openBucket('nums');
    const view = bucket.forSchema(Num);
    expect(() => view.set('k', { n: 'not-a-number' } as unknown as { n: number })).toThrow(
      keyvalue.KeyValueError,
    );
  });

  it('forSchema throws KeyValueError when stored bytes are not valid JSON', async () => {
    const Obj = z.object({ a: z.number() });
    const bucket = await keyvalue.openBucket('corrupt');
    bucket.set('k', new Uint8Array([0xff, 0xfe, 0xfd])); // invalid UTF-8 / JSON
    const view = bucket.forSchema(Obj);
    await expect(view.get('k')).rejects.toThrow(keyvalue.KeyValueError);
  });
});

// ---------------------------------------------------------------------------
// Blobstore
// ---------------------------------------------------------------------------

describe('blobstore', () => {
  it('exports the expected public surface', () => {
    for (const fn of [
      'createContainer',
      'getContainer',
      'getOrCreateContainer',
      'containerExists',
      'deleteContainer',
      'copyObject',
      'moveObject',
    ] as const) {
      expect(typeof blobstore[fn]).toBe('function');
    }
    expect(typeof blobstore.BlobstoreError).toBe('function');
  });

  it('creates, writes, reads, lists and deletes objects', async () => {
    const c = await blobstore.createContainer('photos');
    expect(c.name).toBe('photos');
    await c.writeData('a.txt', new TextEncoder().encode('hello'));
    expect(await c.has('a.txt')).toBe(true);
    expect(new TextDecoder().decode(await c.getData('a.txt'))).toBe('hello');

    const info = await c.objectInfo('a.txt');
    expect(info.size).toBe(5n);
    expect(info.createdAt).toBeInstanceOf(Date);

    await c.writeData('b.txt', new TextEncoder().encode('x'));
    expect((await c.listObjects()).sort()).toEqual(['a.txt', 'b.txt']);

    await c.delete('a.txt');
    expect(await c.has('a.txt')).toBe(false);
  });

  it('whole-object read of an empty object returns no bytes without a host call', async () => {
    const c = await blobstore.createContainer('empty');
    await c.writeData('o', new Uint8Array(0));
    expect((await c.getData('o')).length).toBe(0);
  });

  it('waits for a pending mutation and wraps its asynchronous rejection', async () => {
    const c = await blobstore.createContainer('pending');
    let reject!: (cause: Error) => void;
    const pending = new Promise<void>((_, fail) => {
      reject = fail;
    });
    const write = vi.spyOn(HostContainer.prototype, 'writeData').mockReturnValueOnce(pending);
    try {
      let settled = false;
      const result = c.writeData('o', new Uint8Array([1]));
      const rejection = expect(result).rejects.toMatchObject({
        operation: 'container.writeData',
        cause: new Error('backend unavailable'),
      });
      void result.then(
        () => {
          settled = true;
        },
        () => {
          settled = true;
        },
      );
      await Promise.resolve();
      await Promise.resolve();
      expect(settled).toBe(false);
      reject(new Error('backend unavailable'));
      await rejection;
    } finally {
      write.mockRestore();
    }
  });

  it('wraps asynchronous read failures as BlobstoreError', async () => {
    const c = await blobstore.createContainer('missing-object');
    await expect(c.getData('absent', 0n, 1n)).rejects.toBeInstanceOf(blobstore.BlobstoreError);
    await expect(c.objectInfo('absent')).rejects.toMatchObject({
      operation: 'container.objectInfo',
    });
  });

  it('chunks writes larger than 4096 bytes and reads them back intact', async () => {
    const c = await blobstore.createContainer('big');
    const big = new Uint8Array(10000).map((_, i) => i % 256);
    await c.writeData('blob', big);
    const back = await c.getData('blob');
    expect(back.length).toBe(10000);
    expect(Array.from(back)).toEqual(Array.from(big));
  });

  it('explicit byte range is passed to the host verbatim', async () => {
    const c = await blobstore.createContainer('ranged');
    await c.writeData('o', new TextEncoder().encode('abcdef'));
    // inclusive [1, 3] -> "bcd"
    expect(new TextDecoder().decode(await c.getData('o', 1n, 3n))).toBe('bcd');
  });

  it('getOrCreateContainer is idempotent', async () => {
    const a = await blobstore.getOrCreateContainer('shared');
    const b = await blobstore.getOrCreateContainer('shared');
    expect(a.name).toBe('shared');
    expect(b.name).toBe('shared');
  });

  it('createContainer opens an existing container', async () => {
    const a = await blobstore.createContainer('existing');
    const b = await blobstore.createContainer('existing');
    expect(a.name).toBe('existing');
    expect(b.name).toBe('existing');
  });

  it('streams outgoing data through its async iterator', async () => {
    const container = await blobstore.createContainer('async-outgoing');
    let consume!: () => Promise<void>;
    const body = vi
      .spyOn(HostOutgoingValue.prototype, 'outgoingValueWriteBody')
      .mockImplementation(function (this: HostOutgoingValue, data) {
        consume = async () => {
          const streamed: number[] = [];
          for await (const byte of data) streamed.push(byte);
          this.bytes = Uint8Array.from(streamed);
        };
      });
    try {
      const result = container.writeData('object', new Uint8Array([1, 3, 7]));
      await Promise.resolve();
      expect(await container.has('object')).toBe(false);
      await consume();
      await result;
      expect(await container.getData('object')).toEqual(new Uint8Array([1, 3, 7]));
    } finally {
      body.mockRestore();
    }
  });

  it('forSchema validates + JSON round-trips object bodies', async () => {
    const Doc = z.object({ title: z.string(), n: z.number() });
    const c = await blobstore.createContainer('docs');
    const docs = c.forSchema(Doc);
    await docs.writeData('d1', { title: 'hi', n: 7 });
    expect(await docs.getData('d1')).toEqual({ title: 'hi', n: 7 });
    expect(await docs.has('d1')).toBe(true);
  });

  it('forSchema throws BlobstoreError on invalid write', async () => {
    const Doc = z.object({ n: z.number() });
    const c = await blobstore.createContainer('bad');
    const docs = c.forSchema(Doc);
    await expect(docs.writeData('d', { n: 'nope' } as unknown as { n: number })).rejects.toThrow(
      blobstore.BlobstoreError,
    );
  });
});

// ---------------------------------------------------------------------------
// WebSocket
// ---------------------------------------------------------------------------

describe.skip('websocket', () => {
  it('exports the expected public surface', () => {
    expect(typeof websocket.connectWebsocket).toBe('function');
    expect(typeof websocket.WebsocketError).toBe('function');
  });

  it('connects and forwards sent text + binary messages to the host', async () => {
    const handle = await websocket.connectWebsocket('wss://example/ws');
    handle.send('hello');
    handle.send(new Uint8Array([1, 2]));
    handle.close(1000, 'bye');

    const fake = h.ws.last!;
    expect(fake.sent[0]).toEqual({ tag: 'text', val: 'hello' });
    expect(fake.sent[1].tag).toBe('binary');
    expect(fake.closed).toEqual({ code: 1000, reason: 'bye' });
  });

  it('maps received host messages to the tagged union', async () => {
    const handle = await websocket.connectWebsocket('wss://example/ws');
    const fake = h.ws.last!;
    fake.inbox.push({ tag: 'text', val: 'pong' });
    fake.inbox.push({ tag: 'binary', val: new Uint8Array([9]) });

    const m1 = await handle.receive();
    expect(m1).toEqual({ tag: 'text', val: 'pong' });
    const m2 = await handle.receive();
    expect(m2.tag).toBe('binary');
    expect(m2.tag === 'binary' && Array.from(m2.val)).toEqual([9]);

    expect(await handle.receiveWithTimeout(5)).toBeUndefined();
  });

  it('wraps host connection failures as WebsocketError with the tag', async () => {
    await expect(websocket.connectWebsocket('bad://nope')).rejects.toThrow(
      websocket.WebsocketError,
    );
    try {
      await websocket.connectWebsocket('bad://nope');
    } catch (e) {
      expect(e).toBeInstanceOf(websocket.WebsocketError);
      expect((e as websocket.WebsocketError).tag).toBe('connection-failure');
      expect((e as websocket.WebsocketError).operation).toBe('connect');
    }
  });
});
