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

// Lazy, log-safe handle for a secret config field. A `Secret<T>` never holds the
// plaintext: `get()` reveals + decodes the LIVE value on every call (config may
// change between invocations; the caller caches by keeping the returned value),
// and `toJSON()` throws so the handle can never be accidentally serialized into
// a log line or a snapshot.

import type { Secret as RawSecret } from 'golem:core/types@2.0.0';
import {
  verifyMac as hostVerifyMac,
  type MacAlgorithm,
  type SignatureEncoding,
} from 'golem:secrets/verify-mac@0.1.0';

export type { MacAlgorithm, SignatureEncoding };

/**
 * A message and its signature. Text messages are checked as UTF-8. A text signature needs its
 * `encoding`; a `Uint8Array` signature is the raw MAC.
 */
export type VerifyMacOptions = {
  readonly algorithm: MacAlgorithm;
  readonly message: string | Uint8Array;
} & (
  | { readonly signature: string; readonly encoding: SignatureEncoding }
  | { readonly signature: Uint8Array; readonly encoding?: undefined }
);

type SecretHandleProvider = <R>(use: (handle: RawSecret) => R) => R;
const handleProviders = new WeakMap<Secret<unknown>, SecretHandleProvider>();

/**
 * A lazy, log-safe handle over a `secret<inner>` config field. Obtained from
 * `this.config.<field>` (and `InitContext.config.<field>`) for any field
 * declared with `s.secret(inner)`.
 *
 * - {@link get} performs the host read + reveal + decode fresh on every call, so
 *   it always reflects the current value; cache the result yourself if you need
 *   a stable snapshot within a single operation.
 * - {@link toJSON} throws, so `JSON.stringify(this.config)` (or a stray log of
 *   the whole config object) can never leak the plaintext.
 */
export class Secret<T> {
  constructor(
    private readonly read: () => Promise<T>,
    withHandle?: SecretHandleProvider,
  ) {
    if (withHandle !== undefined) handleProviders.set(this, withHandle);
  }

  /**
   * Reveal and decode the current plaintext value.
   *
   * The host returns an opaque secret handle for a `secret<inner>` field; this
   * reveals it (capability-gated via `golem:secrets/reveal`) against the inner
   * type graph and decodes the resulting value tree with the inner codec.
   *
   * Only resolves inside the Golem guest (the host bindings are unavailable in
   * plain Node), so it is exercised at invocation time, never at import time.
   */
  get(): Promise<T> {
    return this.read();
  }

  /**
   * Check the signature of a message with the current value of this secret, without exposing the
   * key to the agent. Resolves to `false` for a signature that does not match, does not decode, or
   * has another length.
   *
   * The agent needs `hold` on the secret, and does not need `reveal`.
   */
  async verifyMac(options: VerifyMacOptions): Promise<boolean> {
    return withConfigSecretHandle(this, (handle) => verifyMac(handle, options));
  }

  /** Refuse serialization so secrets never leak through logs / JSON / snapshots. */
  toJSON(): never {
    throw new Error(
      'Secret values are not serializable; call .get() to read the plaintext (and avoid logging it)',
    );
  }
}

/** {@link Secret.verifyMac} for a secret handle that the agent received as a value. */
export async function verifyMac(secret: RawSecret, options: VerifyMacOptions): Promise<boolean> {
  const { algorithm, message, signature, encoding } = options;
  if (typeof signature === 'string' && encoding === undefined) {
    throw new TypeError("A text signature needs an encoding: 'hex' or 'base64'");
  }
  return hostVerifyMac(secret, algorithm, utf8(message), utf8(signature), encoding);
}

function utf8(value: string | Uint8Array): Uint8Array {
  return typeof value === 'string' ? new TextEncoder().encode(value) : value;
}

export function withConfigSecretHandle<R>(
  secret: Secret<unknown>,
  use: (handle: RawSecret) => R,
): R {
  const provider = handleProviders.get(secret);
  if (provider === undefined) throw new TypeError('Invalid config Secret');
  return provider(use);
}
