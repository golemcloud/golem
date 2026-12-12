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

// Plain-async wrapper around `wasi:blobstore/blobstore` +
// `wasi:blobstore/container` + `wasi:blobstore/types`. Operations return
// `Promise`s and throw a typed `BlobstoreError` on failure.

import * as Blob from 'wasi:blobstore/blobstore';
import * as ContainerNS from 'wasi:blobstore/container';
import * as Types from 'wasi:blobstore/types';
import { compileSchema } from './schema/adapter';
import type { StandardSchemaV1 } from './schema/standardSchema';
import { decodeUtf8 } from './internal/utf8';

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

const messageOf = (e: unknown): string => {
  if (e !== null && typeof e === 'object') {
    const obj = e as { message?: string };
    if (typeof obj.message === 'string') return obj.message;
  }
  if (typeof e === 'string') return e;
  return String(e);
};

/**
 * Raised when any host call into `wasi:blobstore/*` traps. The blobstore WIT
 * error type is a plain `string`, so {@link trace} carries it verbatim.
 */
export class BlobstoreError extends Error {
  override readonly name = 'BlobstoreError';
  readonly trace: string;
  readonly operation: string;
  constructor(
    readonly cause: unknown,
    operation: string,
  ) {
    const t = messageOf(cause);
    super(`BlobstoreError(${operation}): ${t}`);
    this.trace = t;
    this.operation = operation;
  }
}

const wrap = <A>(operation: string, fn: () => A): A => {
  try {
    return fn();
  } catch (cause) {
    if (cause instanceof BlobstoreError) throw cause;
    throw new BlobstoreError(cause, operation);
  }
};

const wrapAsync = async <A>(operation: string, fn: () => A | Promise<A>): Promise<A> => {
  try {
    return await fn();
  } catch (cause) {
    if (cause instanceof BlobstoreError) throw cause;
    throw new BlobstoreError(cause, operation);
  }
};

// ---------------------------------------------------------------------------
// Schema codec — UTF-8 JSON over a Standard Schema
// ---------------------------------------------------------------------------

const textEncoder = new TextEncoder();

const validateSync = <T>(schema: StandardSchemaV1, value: unknown): T => {
  const result = schema['~standard'].validate(value);
  if (result instanceof Promise) {
    throw new Error('Schema validation must be synchronous for blobstore payloads');
  }
  if (result.issues !== undefined) {
    const msg = result.issues.map((i) => i.message).join('; ');
    throw new Error(`Schema validation failed: ${msg}`);
  }
  return result.value as T;
};

const encodeValue = <T>(schema: StandardSchemaV1, value: T): Uint8Array =>
  wrap('schema.encode', () => {
    const validated = validateSync<T>(schema, value);
    return textEncoder.encode(JSON.stringify(validated));
  });

const decodeValue = <T>(schema: StandardSchemaV1, bytes: Uint8Array): T =>
  wrap('schema.decode', () => {
    const json = decodeUtf8(bytes);
    const parsed: unknown = JSON.parse(json);
    return validateSync<T>(schema, parsed);
  });

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/** Object identifier — `(containerName, objectName)` pair. */
export interface ObjectId {
  readonly container: string;
  readonly object: string;
}

/**
 * Container metadata. The WIT `created-at` `u64` is populated by the Golem
 * host as Unix milliseconds (it is actually `last_modified_at`; object stores
 * have no separate creation time). Exposed as both a JS `Date` and the raw
 * bigint.
 */
export interface ContainerMetadata {
  readonly name: string;
  readonly createdAt: Date;
  readonly createdAtMillis: bigint;
}

/** Object metadata. Same `created-at` caveat as {@link ContainerMetadata}. */
export interface ObjectMetadata {
  readonly name: string;
  readonly container: string;
  readonly createdAt: Date;
  readonly createdAtMillis: bigint;
  readonly size: bigint;
}

/**
 * Schema-typed view of a {@link Container}. Object bodies are JSON-encoded via
 * the supplied Standard Schema.
 */
export interface SchemaContainer<T> {
  getData(name: string): Promise<T>;
  writeData(name: string, value: T): Promise<void>;
  has(name: string): Promise<boolean>;
  info(name: string): Promise<ObjectMetadata>;
  delete(name: string): Promise<void>;
}

/**
 * Handle on an open blob container. Acquired via {@link createContainer},
 * {@link getContainer} or {@link getOrCreateContainer}. GC-managed lifetime.
 */
export interface Container {
  readonly name: string;

  /** Container metadata. */
  info(): Promise<ContainerMetadata>;
  /** Remove all objects, leaving the container empty. */
  clear(): Promise<void>;

  /**
   * Read an object's bytes. With no range, the whole object is read. With an
   * explicit `[start, end]` range, both offsets are inclusive, and the read
   * gives an error when a byte of the range is not in the object.
   */
  getData(name: string, start?: bigint, end?: bigint): Promise<Uint8Array>;
  /** Create or replace `name` with `data` (chunked at 4096 bytes per write). */
  writeData(name: string, data: Uint8Array): Promise<void>;

  /** True if the named object exists in this container. */
  has(name: string): Promise<boolean>;
  /** Metadata for the named object. Gives an error if the object does not exist. */
  objectInfo(name: string): Promise<ObjectMetadata>;
  /** Delete the named object. Does NOT fail if it does not exist. */
  delete(name: string): Promise<void>;
  /** Delete multiple objects. */
  deleteMany(names: readonly string[]): Promise<void>;

  /**
   * All object names in this container. The Golem host eagerly snapshots the
   * full name list when `list-objects` is called and pins it to the oplog;
   * this drains the whole snapshot (page size 256). Order is not guaranteed.
   */
  listObjects(): Promise<string[]>;

  /** Build a schema-typed view of this container. */
  forSchema<S extends StandardSchemaV1>(
    schema: S,
  ): SchemaContainer<StandardSchemaV1.InferOutput<S>>;
}

// ---------------------------------------------------------------------------
// Host plumbing helpers
// ---------------------------------------------------------------------------

const CHUNK_SIZE = 4096;

const consumeIncoming = (iv: Types.IncomingValue): Uint8Array =>
  wrap('incomingValueConsumeSync', () => iv.incomingValueConsumeSync());

const buildOutgoingValue = (bytes: Uint8Array): Promise<Types.OutgoingValue> =>
  wrapAsync('outgoingValueWriteBody', async () => {
    const ov = Types.OutgoingValue.newOutgoingValue();
    let complete!: () => void;
    let fail!: (cause: unknown) => void;
    const consumed = new Promise<void>((resolve, reject) => {
      complete = resolve;
      fail = reject;
    });
    const chunks: AsyncIterable<number> & Iterable<number> = {
      *[Symbol.iterator]() {
        let finished = false;
        try {
          for (let offset = 0; offset < bytes.length; offset += CHUNK_SIZE) {
            yield* bytes.subarray(offset, offset + CHUNK_SIZE);
          }
          finished = true;
          complete();
        } finally {
          if (!finished) fail(new Error('blob body consumer closed before all bytes were written'));
        }
      },
      async *[Symbol.asyncIterator]() {
        for (const byte of chunks) yield byte;
      },
    };
    ov.outgoingValueWriteBody(chunks);
    await consumed;
    return ov;
  });

const toContainerMetadata = (
  m: ContainerNS.ContainerMetadata | Types.ContainerMetadata,
): ContainerMetadata => ({
  name: m.name,
  createdAt: new Date(Number(m.createdAt)),
  createdAtMillis: m.createdAt,
});

const toObjectMetadata = (m: Types.ObjectMetadata): ObjectMetadata => ({
  name: m.name,
  container: m.container,
  createdAt: new Date(Number(m.createdAt)),
  createdAtMillis: m.createdAt,
  size: m.size,
});

const readRange = (
  handle: ContainerNS.Container,
  name: string,
  start: bigint,
  end: bigint,
): Promise<Uint8Array> =>
  wrapAsync('container.getData', async () => {
    const iv = await handle.getData(name, start, end);
    return consumeIncoming(iv);
  });

// ---------------------------------------------------------------------------
// SchemaContainer factory
// ---------------------------------------------------------------------------

const makeSchemaContainer = <T>(
  container: Container,
  schema: StandardSchemaV1,
): SchemaContainer<T> => ({
  async getData(name) {
    const bytes = await container.getData(name);
    return decodeValue<T>(schema, bytes);
  },
  async writeData(name, value) {
    await container.writeData(name, encodeValue(schema, value));
  },
  has(name) {
    return container.has(name);
  },
  info(name) {
    return container.objectInfo(name);
  },
  delete(name) {
    return container.delete(name);
  },
});

// ---------------------------------------------------------------------------
// Container factory
// ---------------------------------------------------------------------------

const makeContainer = (name: string, handle: ContainerNS.Container): Container => {
  const objectInfo = async (objectName: string): Promise<ObjectMetadata> => {
    const m = await wrapAsync('container.objectInfo', () => handle.objectInfo(objectName));
    return toObjectMetadata(m);
  };

  const self: Container = {
    name,
    async info() {
      const m = wrap('container.info', () => handle.info());
      return toContainerMetadata(m);
    },
    async clear() {
      await wrapAsync('container.clear', () => handle.clear());
    },
    async getData(objectName, start, end) {
      if (start !== undefined && end !== undefined) {
        return readRange(handle, objectName, start, end);
      }
      // Whole-object read. `end` is inclusive, so an empty object has no range to read.
      const meta = await objectInfo(objectName);
      const size = meta.size;
      if (size === 0n) return new Uint8Array(0);
      return readRange(handle, objectName, 0n, size - 1n);
    },
    async writeData(objectName, data) {
      const ov = await buildOutgoingValue(data);
      await wrapAsync('container.writeData', () => handle.writeData(objectName, ov));
    },
    async has(objectName) {
      return wrapAsync('container.hasObject', () => handle.hasObject(objectName));
    },
    objectInfo,
    async delete(objectName) {
      await wrapAsync('container.deleteObject', () => handle.deleteObject(objectName));
    },
    async deleteMany(names) {
      await wrapAsync('container.deleteObjects', () => handle.deleteObjects([...names]));
    },
    async listObjects() {
      const iter = await wrapAsync('container.listObjects', () => handle.listObjects());
      const out: string[] = [];
      try {
        for await (const name of iter) out.push(name);
      } catch (cause) {
        throw new BlobstoreError(cause, 'container.listObjects');
      }
      return out;
    },
    forSchema<S extends StandardSchemaV1>(schema: S) {
      compileSchema(schema);
      return makeSchemaContainer<StandardSchemaV1.InferOutput<S>>(self, schema);
    },
  };
  return self;
};

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/** Create a container if it does not exist, or open the existing container. */
export async function createContainer(name: string): Promise<Container> {
  const handle = await wrapAsync('createContainer', () => Blob.createContainer(name));
  return makeContainer(name, handle);
}

/** Open an existing container by name. Gives an error if it does not exist. */
export async function getContainer(name: string): Promise<Container> {
  const handle = await wrapAsync('getContainer', () => Blob.getContainer(name));
  return makeContainer(name, handle);
}

/** True if a container with the given name exists. */
export async function containerExists(name: string): Promise<boolean> {
  return wrapAsync('containerExists', () => Blob.containerExists(name));
}

/**
 * Open the named container, creating it first if it does not exist.
 * Container creation is idempotent, so this is the same operation as
 * {@link createContainer}.
 */
export async function getOrCreateContainer(name: string): Promise<Container> {
  return createContainer(name);
}

/** Delete a container and all of its objects. */
export async function deleteContainer(name: string): Promise<void> {
  await wrapAsync('deleteContainer', () => Blob.deleteContainer(name));
}

/** Copy an object to the same or a different container. Overwrites the destination. */
export async function copyObject(src: ObjectId, dest: ObjectId): Promise<void> {
  await wrapAsync('copyObject', () => Blob.copyObject(src, dest));
}

/** Move (rename) an object. Overwrites the destination. */
export async function moveObject(src: ObjectId, dest: ObjectId): Promise<void> {
  await wrapAsync('moveObject', () => Blob.moveObject(src, dest));
}
