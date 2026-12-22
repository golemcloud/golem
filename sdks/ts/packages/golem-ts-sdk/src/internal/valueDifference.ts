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

import { PrincipalRef } from '../caller';

/**
 * The path of the first difference between a value and the value that its
 * codec gives back, or `undefined` when they are equal. `PrincipalRef` values
 * compare with `equals`, and `-0` equals `0` unless `preserveZeroSign` is set,
 * as snapshot JSON keeps no sign of zero. Map entries compare by position,
 * because the codec keeps their order. A key whose value is `undefined` counts
 * as an absent key.
 */
export function valueDifference(
  saved: unknown,
  restored: unknown,
  path: readonly (string | number)[],
  preserveZeroSign = false,
): string | undefined {
  const here = () => (path.length === 0 ? 'the root' : path.join('.'));
  if (Object.is(saved, restored) || (!preserveZeroSign && saved === restored)) return undefined;
  if (
    saved === null ||
    restored === null ||
    typeof saved !== 'object' ||
    typeof restored !== 'object' ||
    Object.getPrototypeOf(saved) !== Object.getPrototypeOf(restored)
  ) {
    return here();
  }
  if (saved instanceof PrincipalRef) {
    return saved.equals(restored as PrincipalRef) ? undefined : here();
  }
  if (saved instanceof Map) {
    const left = [...saved];
    const right = [...(restored as Map<unknown, unknown>)];
    if (left.length !== right.length) return here();
    for (let index = 0; index < left.length; index++) {
      const nested =
        valueDifference(
          left[index][0],
          right[index][0],
          [...path, index, 'key'],
          preserveZeroSign,
        ) ??
        valueDifference(
          left[index][1],
          right[index][1],
          [...path, index, 'value'],
          preserveZeroSign,
        );
      if (nested !== undefined) return nested;
    }
    return undefined;
  }
  if (Array.isArray(saved) || ArrayBuffer.isView(saved)) {
    const left = saved as ArrayLike<unknown>;
    const right = restored as ArrayLike<unknown>;
    if (left.length !== right.length) return here();
    for (let index = 0; index < left.length; index++) {
      const nested = valueDifference(left[index], right[index], [...path, index], preserveZeroSign);
      if (nested !== undefined) return nested;
    }
    return undefined;
  }
  const left = saved as Record<string, unknown>;
  const right = restored as Record<string, unknown>;
  const keys = new Set([...Object.keys(left), ...Object.keys(right)]);
  for (const key of keys) {
    const nested = valueDifference(
      Object.hasOwn(left, key) ? left[key] : undefined,
      Object.hasOwn(right, key) ? right[key] : undefined,
      [...path, key],
      preserveZeroSign,
    );
    if (nested !== undefined) return nested;
  }
  return undefined;
}
