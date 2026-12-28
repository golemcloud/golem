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

import { cancelRequested } from 'golem:agent/invocation-context@2.0.0';

/** Capture the owner now without keeping its invocation alive until cancellation. */
export function currentCancellationSignal(): AbortSignal {
  const controller = new AbortController();
  const cancellation = cancelRequested() as Promise<void> & { weak(): Promise<void> };
  void cancellation.weak().then(() => controller.abort());
  return controller.signal;
}

export function isInvocationCancellation(error: unknown, signal: AbortSignal): boolean {
  return (
    signal.aborted &&
    (error === signal.reason || (error instanceof Error && error.name === 'AbortError'))
  );
}

export function throwIfAborted(signal?: AbortSignal): void {
  if (!signal?.aborted) return;

  if (signal.reason !== undefined) {
    throw signal.reason;
  }

  const err = new Error('The operation was aborted.');
  err.name = 'AbortError';
  throw err;
}

export async function awaitAbortable<T>(
  promise: Promise<T>,
  signal?: AbortSignal,
  onAbort?: () => void,
): Promise<T> {
  if (!signal) {
    return promise;
  }

  if (signal.aborted) {
    promise.catch(() => undefined);
  }
  throwIfAborted(signal);

  let abortListener: (() => void) | undefined;
  const abort = new Promise<never>((_, reject) => {
    abortListener = () => {
      try {
        throwIfAborted(signal);
      } catch (reason) {
        reject(reason);
      }

      try {
        onAbort?.();
      } catch {
        // Cancellation is best-effort; the signal reason determines the rejection.
      }
    };
    signal.addEventListener('abort', abortListener, { once: true });
  });

  try {
    return await Promise.race([promise, abort]);
  } finally {
    if (abortListener) {
      signal.removeEventListener('abort', abortListener);
    }
  }
}
