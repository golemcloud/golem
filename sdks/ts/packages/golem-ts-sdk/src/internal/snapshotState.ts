import { SnapshotError } from '../snapshot';

const marker = '$golemSnapshot';
const decimal = /^(?:0|-?[1-9][0-9]*)$/;
const arrayIndex = /^(?:0|[1-9][0-9]*)$/;

/** Encode state only; the version envelope and binary parts retain their own formats. */
export function encodeSnapshotState(
  value: unknown,
  onOmit?: () => void,
  path = 'state',
  ancestors = new Set<object>(),
): unknown {
  if (typeof value === 'bigint') return { [marker]: ['bigint', value.toString()] };
  if (
    value === undefined ||
    typeof value === 'function' ||
    typeof value === 'symbol' ||
    (typeof value === 'number' && !Number.isFinite(value))
  ) {
    throw `Snapshot ${path} is not JSON-deserializable; use custom save/load functions.`;
  }
  if (value === null || typeof value !== 'object') return value;
  if (ancestors.has(value)) {
    throw `Snapshot ${path} contains a cycle; use custom save/load functions.`;
  }
  if (!Array.isArray(value) && Object.getPrototypeOf(value) !== Object.prototype) {
    throw `Snapshot ${path} is not a plain JSON value; use custom save/load functions.`;
  }
  ancestors.add(value);
  let encoded: unknown;
  if (Array.isArray(value)) {
    encoded = value.map((item, index) =>
      encodeSnapshotState(item, onOmit, `${path}.${index}`, ancestors),
    );
  } else {
    const entries = Object.entries(value)
      .filter(([, item]) => {
        if (item !== undefined) return true;
        onOmit?.();
        return false;
      })
      .map(([key, item]) => [key, encodeSnapshotState(item, onOmit, `${path}.${key}`, ancestors)]);
    encoded = Object.hasOwn(value, marker)
      ? { [marker]: ['object', entries] }
      : Object.fromEntries(entries);
  }
  ancestors.delete(value);
  return encoded;
}

/** Copy acyclic encoder-checked input, keeping aliases and undefined keys for validation. */
export function copySnapshotState(
  value: unknown,
  validation?: 'input' | 'output',
  path = 'state',
  copies = new WeakMap<object, unknown>(),
): unknown {
  if (value === null || typeof value !== 'object') return value;
  const existing = copies.get(value);
  if (existing !== undefined) return existing;
  if (validation) {
    if (validation === 'output' && !Object.isExtensible(value)) {
      throw `Snapshot ${path} is non-extensible; return extensible schema output for omission validation.`;
    }
    const frozen = Object.isFrozen(value);
    const sealed = Object.isSealed(value);
    for (const key of Reflect.ownKeys(value)) {
      const arrayLength = Array.isArray(value) && key === 'length';
      if (
        !arrayLength &&
        (typeof key === 'symbol' ||
          !Object.prototype.propertyIsEnumerable.call(value, key) ||
          (Array.isArray(value) && (!arrayIndex.test(key) || Number(key) >= value.length)))
      ) {
        throw `Snapshot ${path}.${String(key)} cannot be copied without losing properties; use plain enumerable object properties and array elements.`;
      }
      const descriptor = Object.getOwnPropertyDescriptor(value, key)!;
      if (
        !('value' in descriptor) ||
        descriptor.writable !== !frozen ||
        descriptor.configurable !== (!arrayLength && !sealed)
      ) {
        throw `Snapshot ${path}.${String(key)} has a descriptor the snapshot copy cannot preserve; use writable, configurable data properties.`;
      }
    }
  }
  const copy = Array.isArray(value)
    ? value.map((item, index) => copySnapshotState(item, validation, `${path}.${index}`, copies))
    : Object.fromEntries(
        Object.entries(value).map(([key, item]) => [
          key,
          copySnapshotState(item, validation, `${path}.${key}`, copies),
        ]),
      );
  copies.set(value, copy);
  if (Object.isFrozen(value)) Object.freeze(copy);
  else if (Object.isSealed(value)) Object.seal(copy);
  else if (!Object.isExtensible(value)) Object.preventExtensions(copy);
  return copy;
}

export function decodeSnapshotState(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(decodeSnapshotState);
  if (value === null || typeof value !== 'object') return value;
  if (Object.hasOwn(value, marker) && Object.keys(value).length === 1) {
    const tag = (value as Record<string, unknown>)[marker];
    if (Array.isArray(tag) && tag.length === 2) {
      if (
        tag[0] === 'bigint' &&
        typeof tag[1] === 'string' &&
        decimal.exec(tag[1])?.[0] === tag[1]
      ) {
        return BigInt(tag[1]);
      }
      if (tag[0] === 'object' && Array.isArray(tag[1])) {
        const keys = new Set<string>();
        return Object.fromEntries(
          tag[1].map((entry: unknown) => {
            if (
              !Array.isArray(entry) ||
              entry.length !== 2 ||
              typeof entry[0] !== 'string' ||
              keys.has(entry[0])
            ) {
              throw new SnapshotError('invalid snapshot state object entry');
            }
            keys.add(entry[0]);
            return [entry[0], decodeSnapshotState(entry[1])];
          }),
        );
      }
    }
    throw new SnapshotError('invalid snapshot state tag');
  }
  return Object.fromEntries(
    Object.entries(value).map(([key, item]) => [key, decodeSnapshotState(item)]),
  );
}
