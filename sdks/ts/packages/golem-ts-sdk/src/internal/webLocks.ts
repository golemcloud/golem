import { invocationId } from 'golem:agent/invocation-context@2.0.0';

interface Request {
  readonly name: string;
  readonly mode: LockMode;
  pendingOwner: string | undefined;
  readonly ready: () => void;
  readonly fail: (reason: unknown) => void;
  removeAbort?: () => void;
  held: boolean;
  cancelled?: { reason: unknown };
}

const requests = new Map<string, Request[]>();

function owner(): string | undefined {
  const id = invocationId();
  if (id === undefined) return undefined;
  const value = id.owner.tag === 'agent' ? id.owner.val.uuid : id.owner.val;
  return JSON.stringify([value, id.id], (_, value) =>
    typeof value === 'bigint' ? value.toString() : value,
  );
}

function grant(name: string): void {
  const queue = requests.get(name);
  if (!queue?.length) return;
  const held = queue.filter((request) => request.held);
  if (held.some((request) => request.mode === 'exclusive')) return;
  for (const request of queue) {
    if (request.held) continue;
    if (request.mode === 'exclusive' && held.length > 0) break;
    request.held = true;
    request.removeAbort?.();
    request.ready();
    held.push(request);
    if (request.mode === 'exclusive') break;
  }
}

function release(request: Request): void {
  const queue = requests.get(request.name);
  const index = queue?.indexOf(request) ?? -1;
  if (index < 0) return;
  queue!.splice(index, 1);
  request.removeAbort?.();
  if (queue!.length === 0) requests.delete(request.name);
  else grant(request.name);
}

/** Cancel requests whose callbacks have not started, including grants awaiting their turn. */
export function cancelPendingLocks(reason: unknown): void {
  const invocation = owner();
  if (invocation === undefined) return;
  const owned = [...requests.values()]
    .flat()
    .filter((request) => request.pendingOwner === invocation);
  // Remove all of the failed invocation's requests before admitting another holder.
  for (const request of owned) {
    request.cancelled = { reason };
    request.fail(reason);
    request.removeAbort?.();
    const queue = requests.get(request.name)!;
    queue.splice(queue.indexOf(request), 1);
    if (queue.length === 0) requests.delete(request.name);
  }
  for (const name of new Set(owned.map((request) => request.name))) grant(name);
}

/** Install the per-agent Web Locks manager without replacing a runtime's native implementation. */
export function installWebLocks(): void {
  if (globalThis.navigator?.locks !== undefined) return;
  const manager = {
    async request<T>(
      name: string,
      optionsOrCallback: LockOptions | LockGrantedCallback<T>,
      suppliedCallback?: LockGrantedCallback<T>,
    ): Promise<T> {
      name = String(name);
      const options = typeof optionsOrCallback === 'function' ? {} : optionsOrCallback;
      const callback =
        typeof optionsOrCallback === 'function' ? optionsOrCallback : suppliedCallback;
      if (typeof callback !== 'function') throw new TypeError('A lock callback is required');
      if (name.startsWith('-')) throw new DOMException('Reserved lock name', 'NotSupportedError');
      const mode = options.mode ?? 'exclusive';
      if (mode !== 'exclusive' && mode !== 'shared') throw new TypeError('Invalid lock mode');
      if (options.steal)
        throw new DOMException('Lock stealing is not supported', 'NotSupportedError');
      if (options.signal && options.ifAvailable) {
        throw new DOMException('signal and ifAvailable cannot be combined', 'NotSupportedError');
      }
      options.signal?.throwIfAborted();
      const queue = requests.get(name) ?? [];
      if (
        options.ifAvailable &&
        queue.some((r) => !r.held || r.mode === 'exclusive' || mode === 'exclusive')
      ) {
        return callback(null);
      }
      let request!: Request;
      const admitted = new Promise<void>((ready, fail) => {
        request = { name, mode, pendingOwner: owner(), ready, fail, held: false };
      });
      queue.push(request);
      requests.set(name, queue);
      if (options.signal) {
        const signal = options.signal;
        const abort = () => {
          request.fail(signal.reason);
          release(request);
        };
        signal.addEventListener('abort', abort, { once: true });
        request.removeAbort = () => signal.removeEventListener('abort', abort);
      }
      grant(name);
      try {
        // Register the continuation on the requesting invocation's task, not the releasing one.
        await admitted;
        if (request.cancelled) throw request.cancelled.reason;
        // Only the callback's settlement can release the lock once it starts.
        request.pendingOwner = undefined;
        return await callback({ name, mode });
      } finally {
        release(request);
      }
    },
    async query(): Promise<LockManagerSnapshot> {
      const all = [...requests.values()].flat();
      const info = ({ name, mode }: Request): LockInfo => ({ name, mode });
      return {
        held: all.filter((r) => r.held).map(info),
        pending: all.filter((r) => !r.held).map(info),
      };
    },
  };
  if (globalThis.navigator === undefined) {
    Object.defineProperty(globalThis, 'navigator', { value: {}, configurable: true });
  }
  Object.defineProperty(globalThis.navigator, 'locks', { value: manager, configurable: true });
}
