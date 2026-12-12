/**
 * Vitest mock for `wasi:blobstore/container`.
 *
 * Backed by an in-memory `Map<containerName, Map<objectName, ObjectEntry>>`
 * shared with the `wasi:blobstore/blobstore` mock. Object names list
 * is paginated by the `StreamObjectNames` resource using the same
 * "pop from tail" semantics as the Golem host.
 */

import {
  IncomingValue,
  type ObjectMetadata,
  OutgoingValue,
  type ContainerMetadata,
} from "./wasi-blobstore-types.js"
import { hostRange } from "../blob-range.js"

interface ObjectEntry {
  bytes: () => Uint8Array
  createdAt: bigint
}

interface ContainerEntry {
  name: string
  createdAt: bigint
  objects: Map<string, ObjectEntry>
}

const __containers: Map<string, ContainerEntry> = new Map()

export const __ensureContainer = (name: string): ContainerEntry => {
  let entry = __containers.get(name)
  if (!entry) {
    entry = { name, createdAt: BigInt(Date.now()), objects: new Map() }
    __containers.set(name, entry)
  }
  return entry
}

export const __hasContainer = (name: string): boolean => __containers.has(name)
export const __deleteContainerEntry = (name: string): boolean => __containers.delete(name)
export const __getContainerEntry = (name: string): ContainerEntry | undefined =>
  __containers.get(name)

const maybeFail = (op: string, condition: boolean, trace: string): void => {
  if (condition) {
    void op
    throw new Error(trace)
  }
}

export class StreamObjectNames {
  constructor(private _names: string[]) {}
  readStreamObjectNames(len: bigint): [string[], boolean] {
    const out: string[] = []
    const n = Number(len)
    while (out.length < n && this._names.length > 0) {
      // Pop from tail to mirror the Golem host's behaviour.
      const v = this._names.pop()
      if (v !== undefined) out.push(v)
    }
    return [out, this._names.length === 0]
  }
  skipStreamObjectNames(num: bigint): [bigint, boolean] {
    const n = Number(num)
    let skipped = 0
    while (skipped < n && this._names.length > 0) {
      this._names.pop()
      skipped++
    }
    return [BigInt(skipped), this._names.length === 0]
  }
}

export class Container {
  constructor(public readonly _entry: ContainerEntry) {}

  name(): string {
    return this._entry.name
  }

  info(): ContainerMetadata {
    return { name: this._entry.name, createdAt: this._entry.createdAt }
  }

  async getData(name: string, start: bigint, end: bigint): Promise<IncomingValue> {
    const obj = this._entry.objects.get(name)
    maybeFail("getData", obj === undefined, `object ${name} not found`)
    const bytes = obj!.bytes()
    // Mock follows the host, offsets included: see `test/blob-range.ts`.
    const resolved = hostRange(start, end, BigInt(bytes.length))
    if (resolved.kind === "error") {
      throw new Error(resolved.message)
    }
    const slice = bytes.subarray(resolved.first, resolved.last + 1)
    return new IncomingValue(new Uint8Array(slice))
  }

  async writeData(name: string, ov: OutgoingValue): Promise<void> {
    this._entry.objects.set(name, { bytes: () => ov.__getBytes(), createdAt: BigInt(Date.now()) })
  }

  async listObjects(): Promise<AsyncIterable<string>> {
    const names = Array.from(this._entry.objects.keys())
    return (async function* () {
      while (names.length > 0) yield names.pop()!
    })()
  }

  async deleteObject(name: string): Promise<void> {
    this._entry.objects.delete(name)
  }

  async deleteObjects(names: string[]): Promise<void> {
    for (const n of names) this._entry.objects.delete(n)
  }

  async hasObject(name: string): Promise<boolean> {
    return this._entry.objects.has(name)
  }

  async objectInfo(name: string): Promise<ObjectMetadata> {
    const obj = this._entry.objects.get(name)
    maybeFail("objectInfo", obj === undefined, `object ${name} not found`)
    return {
      name,
      container: this._entry.name,
      createdAt: obj!.createdAt,
      size: BigInt(obj!.bytes().length),
    }
  }

  async clear(): Promise<void> {
    this._entry.objects.clear()
  }
}
