const Module = require("node:module");

// Generated native imports capture the signal synchronously, not on a later continuation.
const importAbort = {
  current: undefined,
  withSignal(signal, fn) {
    const previous = this.current;
    this.current = signal;
    try { return fn(); } finally { this.current = previous; }
  },
  invoke(fn) {
    const signal = this.current;
    if (signal?.aborted) return Promise.reject(signal.reason);
    if (!signal) return fn();
    return new Promise((resolve, reject) => {
      const abort = () => reject(signal.reason);
      signal.addEventListener("abort", abort, { once: true });
      Promise.resolve().then(fn).then(resolve, reject).finally(() => signal.removeEventListener("abort", abort));
    });
  },
};
globalThis.__golemImportAbort = importAbort;

function missingHostImport(name) {
  return (...args) => {
    const implementation = globalThis.__golemScalaTestHost?.[name];
    if (typeof implementation === "function") {
      return implementation(...args);
    }
    throw new Error(`Unexpected Golem host import in Scala.js tests: ${name}`);
  };
}

const durableStreamResources = { readers: [], writers: [] };
globalThis.__golemDurableStreamResources = durableStreamResources;

function durableStreamResource(kind, method, requestKeys) {
  return class {
    static async open(options, auth) {
      return new this(options, auth);
    }
    constructor(options, auth) {
      this.options = Object.freeze({ ...options });
      this.auth = auth;
      this.requests = [];
      this.active = 0;
      this.drops = 0;
      durableStreamResources[kind].push(this);
      globalThis.__golemScalaTestHost?.constructStream?.(this);
    }
    async [method](request) {
      if (this.drops) throw new Error("using a dropped Durable Streams resource");
      if (Object.keys(request).sort().join() !== requestKeys.join()) {
        throw new Error(`unexpected ${method} request fields: ${Object.keys(request)}`);
      }
      this.requests.push(request);
      this.active++;
      try {
        return await missingHostImport(`${method}Stream`)(request, this);
      } finally {
        this.active--;
      }
    }
    [Symbol.dispose]() {
      if (this.active) throw new Error("dropping a borrowed Durable Streams resource");
      if (this.drops++) throw new Error("dropping a Durable Streams resource twice");
    }
  };
}

// A model of the runtime's custom invocation context cell. It switches tokens only when SDK code
// asks it to, so tests observe exactly the switches the SDK makes.
const customContext = (() => {
  const root = { name: "root", parent: null, closed: false };
  const state = { root, current: root, scopes: [], events: [] };
  const resolve = (token) => {
    let resolved = token ?? root;
    while (resolved.closed) resolved = resolved.parent ?? root;
    return resolved;
  };
  state.reset = () => {
    state.current = root;
    state.scopes.length = 0;
    state.events.length = 0;
  };
  state.currentName = () => state.current.name;
  state.module = {
    capture: () => state.current,
    run: (token, fn) => {
      const previous = state.current;
      state.current = resolve(token);
      try {
        return fn();
      } finally {
        state.current = previous;
      }
    },
    enterLive: (live) => {
      live.enter();
      const token = { name: live.functionName, parent: state.current, closed: false };
      state.scopes.push(token);
      state.current = token;
      return token;
    },
    close: (token) => {
      if (state.scopes.some((scope) => scope.parent === token && !scope.closed)) {
        throw new Error(`closing ${token.name} with open descendants`);
      }
      if (token.closed) throw new Error(`closing ${token.name} twice`);
      token.closed = true;
      state.events.push(`close ${token.name}`);
      if (state.current === token) state.current = resolve(token);
    },
  };
  return state;
})();
globalThis.__golemCustomInvocationContext = customContext;

// A durability host whose async admissions are released by the test, in any order.
const durability = (() => {
  const state = { pending: [], replayed: {}, heldFinishes: {}, events: customContext.events };
  state.reset = () => {
    customContext.reset();
    state.pending.length = 0;
    state.replayed = {};
    state.heldFinishes = {};
  };
  // `finishAsync` of a held function name stays pending until the test releases it.
  state.holdFinish = (functionName) => {
    state.heldFinishes[functionName] = null;
  };
  state.releaseFinish = (functionName) => {
    const release = state.heldFinishes[functionName];
    if (typeof release !== "function") throw new Error(`no held finish of ${functionName}`);
    delete state.heldFinishes[functionName];
    release();
  };
  state.admit = (functionName) => {
    const index = state.pending.findIndex((admission) => admission.functionName === functionName);
    if (index < 0) throw new Error(`no pending admission of ${functionName}`);
    const [admission] = state.pending.splice(index, 1);
    admission.resolve();
  };
  class LiveCustomDurableInvocation {
    constructor(functionName) {
      this.functionName = functionName;
    }
    enter() {
      state.events.push(`enter ${this.functionName} in ${customContext.currentName()}`);
    }
    static finish(live) {
      state.events.push(`finish ${live.functionName} in ${customContext.currentName()}`);
    }
    static async finishAsync(live, response) {
      state.events.push(`finish ${live.functionName} in ${customContext.currentName()}`);
      if (live.functionName in state.heldFinishes) {
        await new Promise((resolve) => {
          state.heldFinishes[live.functionName] = resolve;
        });
      }
    }
    [Symbol.dispose]() {
      state.events.push(`drop ${this.functionName} in ${customContext.currentName()}`);
    }
  }
  state.module = {
    LiveCustomDurableInvocation,
    observeFunctionCall: () => {},
    beginCustomDurableInvocation: (functionName) => {
      state.events.push(`begin ${functionName} in ${customContext.currentName()}`);
      return { tag: "live", val: new LiveCustomDurableInvocation(functionName) };
    },
    beginCustomDurableInvocationAsync: (functionName) => {
      state.events.push(`begin ${functionName} in ${customContext.currentName()}`);
      return new Promise((resolve) => {
        state.pending.push({
          functionName,
          resolve: () => {
            const replayed = state.replayed[functionName];
            resolve(replayed ? { tag: "replayed", val: replayed } : { tag: "live", val: new LiveCustomDurableInvocation(functionName) });
          },
        });
      });
    },
  };
  return state;
})();
globalThis.__golemDurability = durability;

const load = Module._load;
const state = {
  wraps: 0,
  unwraps: 0,
  failWrapAt: 0,
  deferWrapAt: 0,
  pendingWraps: [],
};

globalThis.__golemSchemaValueStreamMock = {
  state,
  reset() {
    state.wraps = 0;
    state.unwraps = 0;
    state.failWrapAt = 0;
    state.deferWrapAt = 0;
    state.pendingWraps.length = 0;
  },
  async waitForPendingWrap() {
    while (state.pendingWraps.length === 0) {
      await new Promise((resolve) => setTimeout(resolve, 0));
    }
  },
  releaseWraps() {
    const pending = state.pendingWraps.splice(0);
    for (const release of pending) release();
  },
};

Module._load = function (request) {
  if (request === "golem:core/types@2.0.0") {
    return {
      SchemaValueStream: {
        wrap: async (iterable, outcome) => {
          state.wraps += 1;
          if (state.failWrapAt === state.wraps) {
            throw new Error(`schema stream wrap ${state.wraps} failed`);
          }
          if (state.deferWrapAt === state.wraps) {
            await new Promise((resolve) => {
              state.pendingWraps.push(resolve);
            });
          }
          return { iterable, outcome };
        },
        unwrap: async (stream) => {
          state.unwraps += 1;
          return [stream.iterable, stream.outcome ?? Promise.resolve({ tag: "ok", val: undefined })];
        },
      },
    };
  }
  if (request === "golem:agent/host@2.0.0") {
    return {
      getConfigValue: missingHostImport("getConfigValue"),
      getAllAgentTypes: missingHostImport("getAllAgentTypes"),
      getAgentType: missingHostImport("getAgentType"),
      getAgentTypeByAgentId: missingHostImport("getAgentTypeByAgentId"),
      lookupAgentId: missingHostImport("lookupAgentId"),
      WasmRpc: class {
        constructor(...args) {
          this.args = args;
        }
        static async upsert(...args) {
          await globalThis.__golemScalaTestHost?.wasmRpcUpsert?.(...args);
          return new this("upsert", ...args);
        }
        static async getById(...args) {
          await globalThis.__golemScalaTestHost?.wasmRpcGetById?.(...args);
          return new this("get-by-id", ...args);
        }
        static async create(...args) {
          const agentId = await missingHostImport("wasmRpcCreate")(...args);
          return { client: new this("create", ...args), agentId };
        }
        static bindSelf(...args) {
          return missingHostImport("bindSelf")(...args);
        }
        async agentId(...args) {
          return missingHostImport("wasmRpcAgentId")(this, ...args);
        }
        async invokeAndAwait(...args) {
          return missingHostImport("wasmRpcInvokeAndAwait")(...args);
        }
        async trigger(...args) {
          return missingHostImport("wasmRpcTrigger")(...args);
        }
        async schedule(...args) {
          return missingHostImport("wasmRpcSchedule")(...args);
        }
      },
      Invocation: class {
        static get(...args) {
          return missingHostImport("invocationGet")(...args);
        }
      },
    };
  }
  if (request === "golem:agent/invocation-context@2.0.0") {
    const anonymousCaller = () => ({ original: { tag: "anonymous" }, immediate: { tag: "anonymous" }, tokens: [] });
    return {
      invocationId: missingHostImport("invocationId"),
      caller: (...args) => (globalThis.__golemScalaTestHost?.caller ?? anonymousCaller)(...args),
      cancelRequested: () => (globalThis.__golemScalaTestHost?.cancelRequested ?? (() => ({ weak: () => new Promise(() => {}) })))(),
    };
  }
  if (request === "wasm-rquickjs:import-abort") {
    return { withSignal: (signal, fn) => importAbort.withSignal(signal, fn) };
  }
  if (request === "golem:tool/host@0.1.0") {
    return {
      createStdin: missingHostImport("createStdin"),
      createOutput: missingHostImport("createOutput"),
      ToolRpc: Object.assign(missingHostImport("ToolRpc"), {
        create: missingHostImport("createToolRpc"),
      }),
    };
  }
  if (request === "golem:agent/durable-streams@2.0.0") {
    return {
      DurableStreamReader: durableStreamResource("readers", "read", ["checkpoint", "contentType", "transport"]),
      DurableStreamWriter: durableStreamResource("writers", "append", ["close", "payload", "sequence"]),
    };
  }
  if (request === "golem:websocket/client@1.5.0") {
    return {
      WebsocketConnection: { connect: missingHostImport("websocketConnect") },
    };
  }
  if (request === "golem:api/host@1.5.0") {
    return {
      getSelfMetadata: missingHostImport("getSelfMetadata"),
      generateIdempotencyKey: missingHostImport("generateIdempotencyKey"),
      trap: (reason) => { throw new Error(reason); },
    };
  }
  if (request === "golem:api/retry@1.5.0") {
    return {
      resolveRetryPolicy: missingHostImport("resolveRetryPolicy"),
      nextRetryDelay: missingHostImport("nextRetryDelay"),
    };
  }
  if (request === "golem:api/retry-scope@1.5.0") {
    return {
      RetryPolicyScope: function RetryPolicyScope() {
        missingHostImport("RetryPolicyScope")();
      },
    };
  }
  if (request === "wasi:cli/environment@0.2.6") {
    return { getEnvironment: missingHostImport("getEnvironment") };
  }
  if (request === "wasi:clocks/monotonic-clock@0.3.0") {
    return {
      now: missingHostImport("now"),
      waitFor: missingHostImport("waitFor"),
    };
  }
  if (request === "golem:secrets/reveal@0.1.0") {
    return { reveal: missingHostImport("reveal") };
  }
  if (request === "golem:secrets/verify-mac@0.1.0") {
    return { verifyMac: missingHostImport("verifyMac") };
  }
  if (request === "golem:permissions/types@0.1.0") {
    return {
      id: missingHostImport("id"),
      parents: missingHostImport("parents"),
      expiresAt: missingHostImport("expiresAt"),
    };
  }
  if (request === "golem:permissions/inspect@0.1.0") {
    return { inspectCard: missingHostImport("inspectCard") };
  }
  if (request === "golem:permissions/derive@0.1.0") {
    return {
      derive: missingHostImport("derive"),
      deriveFromWallet: missingHostImport("deriveFromWallet"),
      deriveScope: missingHostImport("deriveScope"),
    };
  }
  if (request === "golem:permissions/revoke@0.1.0") {
    return { revokeCard: missingHostImport("revokeCard") };
  }
  if (request === "golem:permissions/wallet@0.1.0") {
    return {
      selfWallet: missingHostImport("selfWallet"),
      selfVersion: missingHostImport("selfVersion"),
      installCard: missingHostImport("installCard"),
    };
  }
  if (request === "wasm-rquickjs:custom-invocation-context") {
    return customContext.module;
  }
  if (request === "wasm-rquickjs:task-context") {
    return {
      capture: () => ({}),
      isCurrent: () => true,
      enqueue: (_, callback) => queueMicrotask(callback),
    };
  }
  if (request === "golem:durability/durability@1.6.0") {
    return durability.module;
  }
  if (request === "wasm-rquickjs:execution") {
    return {
      runJavaScript: missingHostImport("runJavaScript"),
      startJavaScript: missingHostImport("startJavaScript"),
    };
  }
  if (request === "golem:permissions/kernel-introspection@0.1.0") {
    return {
      listModules: missingHostImport("listModules"),
      validateGrant: missingHostImport("validateGrant"),
    };
  }
  return load.apply(this, arguments);
};
