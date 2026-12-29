#!/usr/bin/env node

import { createHmac } from "node:crypto"
import fs from "node:fs"
import path from "node:path"

const args = process.argv.slice(2)
const wasmPath = args.find(arg => arg.endsWith(".wasm"))
if (!wasmPath) {
  console.error(
    "usage: node scripts/run-wasm-test.mjs [--test-args=<file:start-end/...>] <test.wasm>",
  )
  process.exit(2)
}

// moon passes `--test-args=file:start-end,start-end/file2:start-end`; the
// final `:` of each entry separates the file name from its index ranges.
const testArgsPrefix = "--test-args="
const testArgs = args.find(arg => arg.startsWith(testArgsPrefix))
const requestedTests =
  testArgs === undefined
    ? null
    : testArgs
        .slice(testArgsPrefix.length)
        .split("/")
        .filter(entry => entry !== "")
        .map(entry => {
          const separator = entry.lastIndexOf(":")
          return [
            entry.slice(0, separator),
            entry
              .slice(separator + 1)
              .split(",")
              .map(range => {
                const [start, end] = range.split("-").map(Number)
                return { start, end }
              }),
          ]
        })

const bytes = fs.readFileSync(wasmPath)
const module = new WebAssembly.Module(bytes)
const exceptionTag = new WebAssembly.Tag({ parameters: [] })
let instance
let componentContext = 0
let nextWaitableSet = 1
// Fake `golem:agent/host` RPC client functions. `rpcHost.error` is the
// `rpc-error` case that the next call returns (-1: success), and
// `rpcHost.calls` describes every call so a test can check what reached the
// host.
const rpcHost = {
  error: -1,
  selfType: "Counter",
  drops: 0,
  calls: [],
}
const RPC_HOST_HANDLE = 800
const RPC_HOST_AGENT_ID = [42n, 17n]
const RPC_HOST_ERROR_MESSAGES = [
  "protocol failure",
  "denied by the host",
  "no agent of the type has the ID",
  "remote failure",
  null,
  null,
  "the key is current",
  "invocation was cancelled",
  "invocation is already running",
  "resources exhausted",
]
let schemaValueStreamHostMode = 0
let toolHostMode = 0
let toolPendingGet = false
let acceptedToolCancelled = false
let toolReplyNode = 0
let toolReplyEmpty = []
let toolNextOutput = 3001
const toolOutputReads = new Set()
let durableStreamHostMode = 0
let nextDurableStreamHandle = 400
const durableStreamResources = new Map()
const durableStreamReplies = []
const durableStreamConstructors = { reader: 0, writer: 0 }
const websocketHost = { policies: [], errorCase: -1 }
// Fake `golem:permissions` host for SDK unit tests. Strings and lists returned
// to the guest are written into buffers that the test allocates with the
// guest allocator and hands over with `push-permission-host-buffer`, because
// test binaries export no `cabi_realloc`.
const permissionHost = {
  buffers: [],
  nextHandle: 100,
  parents: new Map(),
  scopeRoots: new Map(),
  // Expiry seconds by handle; a card without an entry does not expire.
  expiries: new Map(),
  revokeCalls: 0,
  lastRevoked: -1,
  installCalls: 0,
  lastInstalled: -1,
  lastDeriveParent: -1,
  lastScopeParentCount: -1,
  lastLifespan: null,
  persistentTemplate: false,
  lentScope: false,
}

function resetPermissionHost() {
  permissionHost.buffers = []
  permissionHost.nextHandle = 100
  permissionHost.parents = new Map()
  permissionHost.scopeRoots = new Map()
  permissionHost.expiries = new Map()
  permissionHost.revokeCalls = 0
  permissionHost.lastRevoked = -1
  permissionHost.installCalls = 0
  permissionHost.lastInstalled = -1
  permissionHost.lastDeriveParent = -1
  permissionHost.lastScopeParentCount = -1
  permissionHost.lastLifespan = null
  permissionHost.persistentTemplate = false
  permissionHost.lentScope = false
}

function permissionHostAllocate(size) {
  const buffer = permissionHost.buffers.shift()
  if (!buffer) throw new Error("permission test host ran out of guest buffers")
  if (buffer.size < size) {
    throw new Error(`permission test host buffer too small: ${buffer.size} < ${size}`)
  }
  return buffer.ptr
}

function permissionHostReadString(ptr, len) {
  return String.fromCharCode(
    ...new Uint16Array(instance.exports.memory.buffer, ptr, len),
  )
}

function permissionHostWriteString(memory, at, text) {
  const ptr = permissionHostAllocate(text.length * 2)
  for (let index = 0; index < text.length; index++) {
    memory.setUint16(ptr + index * 2, text.charCodeAt(index), true)
  }
  memory.setInt32(at, ptr, true)
  memory.setInt32(at + 4, text.length, true)
}

function permissionHostWriteList(memory, at, elementSize, items, writeItem) {
  const ptr = permissionHostAllocate(Math.max(items.length * elementSize, 1))
  items.forEach((item, index) => writeItem(ptr + index * elementSize, item))
  memory.setInt32(at, ptr, true)
  memory.setInt32(at + 4, items.length, true)
}

const PERMISSION_ERROR_CASES = [
  "not-permitted",
  "lower-bound-too-broad",
  "upper-bound-too-broad",
  "wallet-multi-source-required",
  "card-revoked",
  "card-expired",
  "install-recipient-mismatch",
  "unknown-resource-class",
  "invalid-pattern",
  "invalid-verb",
  "invalid-owner",
  "invalid-recipient",
]

function permissionHostWriteError(memory, at, kind, message) {
  const tag = PERMISSION_ERROR_CASES.indexOf(kind)
  if (tag < 0) throw new Error(`unknown permission error case: ${kind}`)
  memory.setUint8(at, tag)
  permissionHostWriteString(memory, at + 4, message)
}

function permissionHostWriteCardId(memory, at, handle) {
  memory.setBigUint64(at, BigInt(handle), true)
  memory.setBigUint64(at + 8, 7n, true)
}

const PERMISSION_HOST_DERIVED_EXPIRY = 1700000000n

function permissionHostNewCard(parents, expiresAt) {
  const handle = permissionHost.nextHandle++
  permissionHost.parents.set(handle, parents)
  if (expiresAt !== undefined) permissionHost.expiries.set(handle, expiresAt)
  return handle
}

function permissionHostReadGrantVerb(listPtr, listLen) {
  if (listLen === 0) return null
  const memory = new DataView(instance.exports.memory.buffer)
  return permissionHostReadString(
    memory.getInt32(listPtr + 24, true),
    memory.getInt32(listPtr + 28, true),
  )
}

function permissionHostOkCard(retPtr, handle) {
  const memory = new DataView(instance.exports.memory.buffer)
  memory.setUint8(retPtr, 0)
  memory.setInt32(retPtr + 4, handle, true)
}

function permissionHostOkPersistentCard(retPtr, handle) {
  const memory = new DataView(instance.exports.memory.buffer)
  memory.setUint8(retPtr, 0)
  memory.setUint8(retPtr + 4, permissionHost.persistentTemplate ? 1 : 0)
  memory.setInt32(retPtr + 8, handle, true)
}

function permissionHostErr(retPtr, kind, message) {
  const memory = new DataView(instance.exports.memory.buffer)
  memory.setUint8(retPtr, 1)
  permissionHostWriteError(memory, retPtr + 4, kind, message)
}

const permissionHostImports = {
  "golem:permissions/types@0.1.0": {
    "[async-lower]id"(handle, retPtr) {
      permissionHostWriteCardId(
        new DataView(instance.exports.memory.buffer),
        retPtr,
        handle,
      )
      return 2
    },
    "[async-lower]parents"(handle, retPtr) {
      const memory = new DataView(instance.exports.memory.buffer)
      permissionHostWriteList(
        memory,
        retPtr,
        16,
        permissionHost.parents.get(handle) ?? [],
        (at, parent) => permissionHostWriteCardId(memory, at, parent),
      )
      return 2
    },
    "[async-lower]expires-at"(handle, retPtr) {
      const memory = new DataView(instance.exports.memory.buffer)
      const expiresAt = permissionHost.expiries.get(handle)
      if (expiresAt !== undefined) {
        memory.setUint8(retPtr, 1)
        memory.setBigInt64(retPtr + 8, expiresAt, true)
        memory.setUint32(retPtr + 16, 5, true)
      } else {
        memory.setUint8(retPtr, 0)
      }
      return 2
    },
  },
  "golem:permissions/inspect@0.1.0": {
    "[async-lower]inspect-card"(handle, retPtr) {
      const memory = new DataView(instance.exports.memory.buffer)
      if (handle !== 11) {
        memory.setUint8(retPtr, 1)
        permissionHostWriteError(memory, retPtr + 4, "not-permitted", "card:inspect is not permitted")
        return 2
      }
      memory.setUint8(retPtr, 0)
      const grant = ["card", "alice/*", "*", "inspect", "*"]
      permissionHostWriteList(memory, retPtr + 4, 40, [grant], (at, fields) =>
        fields.forEach((field, index) =>
          permissionHostWriteString(memory, at + index * 8, field),
        ),
      )
      for (const offset of [12, 20, 28]) {
        permissionHostWriteList(memory, retPtr + offset, 40, [], () => {})
      }
      return 2
    },
  },
  "golem:permissions/derive@0.1.0": {
    // The async lowering passes more than four flat parameters as a pointer to
    // the parameter record.
    "[async-lower]derive"(paramsPtr, retPtr) {
      const memory = new DataView(instance.exports.memory.buffer)
      const parent = memory.getInt32(paramsPtr, true)
      const hasLifespan = memory.getUint8(paramsPtr + 36)
      permissionHost.lastDeriveParent = parent
      permissionHost.lastLifespan = hasLifespan
        ? permissionHostReadString(
            memory.getUint32(paramsPtr + 40, true),
            memory.getUint32(paramsPtr + 44, true),
          )
        : null
      permissionHostOkPersistentCard(retPtr, permissionHostNewCard(
          [parent],
          hasLifespan !== 0 ? PERMISSION_HOST_DERIVED_EXPIRY : undefined,
        ))
      return 2
    },
    "[async-lower]derive-from-wallet"(paramsPtr, retPtr) {
      const memory = new DataView(instance.exports.memory.buffer)
      const hasLifespan = memory.getUint8(paramsPtr + 32)
      permissionHost.lastLifespan = hasLifespan
        ? permissionHostReadString(
            memory.getUint32(paramsPtr + 36, true),
            memory.getUint32(paramsPtr + 40, true),
          )
        : null
      const lp = memory.getUint32(paramsPtr, true)
      const lpn = memory.getUint32(paramsPtr + 4, true)
      if (permissionHostReadGrantVerb(lp, lpn) === "forbidden") {
        permissionHostErr(retPtr, "not-permitted", "card:derive is not permitted")
        return 2
      }
      permissionHostOkPersistentCard(retPtr, permissionHostNewCard(
          [11],
          hasLifespan !== 0 ? PERMISSION_HOST_DERIVED_EXPIRY : undefined,
        ))
      return 2
    },
    "[async-lower]derive-scope"(paramsPtr, retPtr) {
      const memory = new DataView(instance.exports.memory.buffer)
      const parentsPtr = memory.getUint32(paramsPtr, true)
      const parentsLen = memory.getUint32(paramsPtr + 4, true)
      const parents = []
      for (let index = 0; index < parentsLen; index++) {
        parents.push(memory.getInt32(parentsPtr + index * 4, true))
      }
      permissionHost.lastScopeParentCount = parents.length
      // A scope card names its root card ids, sorted and without duplicates
      // like the real host: a scope-card parent contributes its own roots.
      const roots = [
        ...new Set(parents.flatMap(parent => permissionHost.scopeRoots.get(parent) ?? [parent])),
      ].sort((left, right) => left - right)
      // Like the real host, a scope card expires with its earliest root.
      const rootExpiries = roots
        .map(root => permissionHost.expiries.get(root))
        .filter(expiresAt => expiresAt !== undefined)
      const handle = permissionHostNewCard(
        roots,
        rootExpiries.length === 0
          ? undefined
          : rootExpiries.reduce((left, right) => (left < right ? left : right)),
      )
      permissionHost.scopeRoots.set(handle, roots)
      permissionHostOkCard(retPtr, handle)
      return 2
    },
  },
  "golem:permissions/revoke@0.1.0": {
    "[async-lower]revoke-card"(handle, retPtr) {
      permissionHost.revokeCalls++
      permissionHost.lastRevoked = handle
      const memory = new DataView(instance.exports.memory.buffer)
      if (handle === 11) {
        memory.setUint8(retPtr, 0)
        memory.setUint32(retPtr + 4, 3, true)
      } else {
        permissionHostErr(retPtr, "card-revoked", "permission card is unknown or revoked")
      }
      return 2
    },
  },
  "golem:permissions/wallet@0.1.0": {
    "[async-lower]self-wallet"(retPtr) {
      const memory = new DataView(instance.exports.memory.buffer)
      // `wallet-card` cases: 0 concrete, 1 template, 2 scope.
      const entries = [[0, 11], [1, 12]]
      if (permissionHost.lentScope) entries.push([2, 13])
      permissionHostWriteList(memory, retPtr, 8, entries, (at, [tag, handle]) => {
        memory.setUint8(at, tag)
        memory.setInt32(at + 4, handle, true)
      })
      return 2
    },
    "[async-lower]self-version"(retPtr) {
      const memory = new DataView(instance.exports.memory.buffer)
      permissionHostWriteList(memory, retPtr, 1, [...Array(32).keys()], (at, byte) =>
        memory.setUint8(at, byte),
      )
      memory.setBigUint64(retPtr + 8, 9n, true)
      return 2
    },
    "[async-lower]install-card"(handle, holderTag, high, low, retPtr) {
      permissionHost.installCalls++
      permissionHost.lastInstalled = handle
      permissionHostErr(retPtr, "install-recipient-mismatch", "card does not cover the recipient")
      return 2
    },
  },
  "golem:permissions/kernel-introspection@0.1.0": {
    "list-modules"(retPtr) {
      const memory = new DataView(instance.exports.memory.buffer)
      permissionHostWriteList(memory, retPtr, 16, [["card", ["derive", "inspect"]]], (at, [name, verbs]) => {
        permissionHostWriteString(memory, at, name)
        permissionHostWriteList(memory, at + 8, 8, verbs, (verbAt, verb) =>
          permissionHostWriteString(memory, verbAt, verb),
        )
      })
    },
    "validate-grant"(cp, cl, op, ol, rp, rl, verbPtr, verbLen, idp, idl, retPtr) {
      const memory = new DataView(instance.exports.memory.buffer)
      const verb = permissionHostReadString(verbPtr, verbLen)
      if (verb === "read") {
        memory.setUint8(retPtr, 0)
      } else {
        memory.setUint8(retPtr, 1)
        permissionHostWriteError(memory, retPtr + 4, "invalid-verb", verb)
      }
    },
  },
}

function rpcHostUuid(high, low) {
  const hex = BigInt.asUintN(64, BigInt(high)).toString(16).padStart(16, "0") +
    BigInt.asUintN(64, BigInt(low)).toString(16).padStart(16, "0")
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`
}

function rpcHostWriteAgentId(at) {
  const memory = new DataView(instance.exports.memory.buffer)
  memory.setBigUint64(at, RPC_HOST_AGENT_ID[0], true)
  memory.setBigUint64(at + 8, RPC_HOST_AGENT_ID[1], true)
}

// Writes the configured `rpc-error` as the error case of a `result` whose
// tag is at `retPtr` and whose payload is at `retPtr + payload`. Returns
// false when the call succeeds.
function rpcHostWriteError(retPtr, payload) {
  if (rpcHost.error < 0) return false
  const memory = new DataView(instance.exports.memory.buffer)
  const message = RPC_HOST_ERROR_MESSAGES[rpcHost.error]
  if (message === undefined || message === null) {
    throw new Error(`unsupported rpc-error case in SDK unit-test host: ${rpcHost.error}`)
  }
  memory.setUint8(retPtr, 1)
  memory.setUint8(retPtr + payload, rpcHost.error)
  permissionHostWriteString(memory, retPtr + payload + 4, message)
  return true
}

function rpcHostWriteClientResult(retPtr, payload) {
  new Uint8Array(instance.exports.memory.buffer, retPtr, 44).fill(0)
  if (!rpcHostWriteError(retPtr, payload)) {
    new DataView(instance.exports.memory.buffer).setInt32(retPtr + payload, RPC_HOST_HANDLE, true)
  }
}

const resourceDrops = {
  secret: 0,
  "quota-token": 0,
  "permission-card": 0,
  "schema-value-stream": 0,
  "native-tool-call": 0,
  "native-tool-cancel": 0,
  "native-tool-terminal": 0,
  "accepted-tool-call": 0,
  "invocation-rebuild": 0,
  "invocation-drop": 0,
  "tool-result-decoder": 0,
  "tool-result-decoder-drop": 0,
  "tool-rpc-drop": 0,
  "tool-output-readable": 0,
  "tool-output-cancel-read": 0,
}

const rootImports = new Proxy(
  {},
  {
    get(_target, name) {
      switch (name) {
        case "[context-get-0]":
          return () => componentContext
        case "[context-set-0]":
          return value => {
            componentContext = value
          }
        case "[waitable-set-new]":
          return () => nextWaitableSet++
        case "[subtask-cancel]":
          return handle => {
            if (handle === 901 && toolPendingGet) {
              toolPendingGet = false
              resourceDrops["native-tool-cancel"]++
              resourceDrops["native-tool-terminal"]++
              return toolHostMode === 9 || toolHostMode === 14 ? 4 : 2
            }
            return schemaValueStreamHostMode === 3 || schemaValueStreamHostMode === 4
              ? 3
              : 0
          }
        case "[stream-new-unit]":
          return () => (802n << 32n) | 801n
        case "[async-lower][stream-read-unit]":
          return () => -1
        case "[async-lower][stream-write-unit]":
          return () => 16
        default:
          return () => 0
      }
    },
  },
)

let pendingHighSurrogate = ""
const importObject = {
  spectest: {
    print_char(value) {
      const character = String.fromCodePoint(value)
      if (value >= 0xd800 && value <= 0xdbff) {
        process.stdout.write(pendingHighSurrogate)
        pendingHighSurrogate = character
      } else {
        process.stdout.write(pendingHighSurrogate + character)
        pendingHighSurrogate = ""
      }
    },
  },
  exception: {
    tag: exceptionTag,
    throw() {
      throw new WebAssembly.Exception(exceptionTag, [])
    },
  },
  wasi_snapshot_preview1: {
    fd_write(_fd, iovecs, iovecCount, bytesWritten) {
      const memory = new DataView(instance.exports.memory.buffer)
      const output = []
      let total = 0
      for (let index = 0; index < iovecCount; index++) {
        const base = iovecs + index * 8
        const pointer = memory.getUint32(base, true)
        const length = memory.getUint32(base + 4, true)
        total += length
        output.push(
          new TextDecoder().decode(
            new Uint8Array(instance.exports.memory.buffer, pointer, length),
          ),
        )
      }
      memory.setUint32(bytesWritten, total, true)
      process.stdout.write(output.join(""))
      return 0
    },
  },
  __moonbit_fs_unstable: {
    begin_read_string(value) {
      return { value, offset: 0 }
    },
    string_read_char(handle) {
      if (handle.offset >= handle.value.length) {
        return -1
      }
      const codePoint = handle.value.codePointAt(handle.offset)
      handle.offset += codePoint > 0xffff ? 2 : 1
      return codePoint
    },
    finish_read_string() {},
  },
  "wasi:cli/environment@0.3.0": {
    "get-environment"(resultPtr) {
      const memory = new DataView(instance.exports.memory.buffer)
      memory.setUint32(resultPtr, permissionHostAllocate(0), true)
      memory.setUint32(resultPtr + 4, 0, true)
    },
  },
  "wasi:random/random@0.3.0": {
    "get-random-u64"() {
      const [value] = crypto.getRandomValues(new BigUint64Array(1))
      return BigInt.asIntN(64, value)
    },
  },
  "golem:agent/invocation-context@2.0.0": {
    caller() {
      throw new Error("unexpected caller read in SDK unit-test host")
    },
  },
  "golem:agent/host@2.0.0": {
    "[method]invocation.id"(handle, ret) {
      if (handle !== 7001) throw new Error("unknown invocation")
      const memory = new DataView(instance.exports.memory.buffer)
      new Uint8Array(instance.exports.memory.buffer, ret, 40).fill(0)
      memory.setUint8(ret, 1)
      permissionHostWriteString(memory, ret + 8, "sample")
      memory.setBigUint64(ret + 24, 17n, true)
      memory.setBigUint64(ret + 32, 29n, true)
    },
    "[static]invocation.get"(owner, pointer, length, high, low) {
      if (owner !== 1 || permissionHostReadString(Number(pointer), Number(length)) !== "sample" || high !== 17n || low !== 29n) {
        throw new Error("invocation ID changed during reconstruction")
      }
      resourceDrops["invocation-rebuild"]++
      return 7001
    },
    "[async-lower][method]invocation.await"(_handle, ret) {
      const memory = new DataView(instance.exports.memory.buffer)
      new Uint8Array(instance.exports.memory.buffer, ret, 52).fill(0)
      if (acceptedToolCancelled) {
        memory.setUint8(ret, 1)
        memory.setUint8(ret + 4, 7)
        permissionHostWriteString(memory, ret + 8, "invocation was cancelled")
      } else if (toolHostMode === 15) {
        memory.setUint8(ret, 1)
        memory.setUint8(ret + 4, 5) // RpcError::RemoteToolError
        memory.setUint8(ret + 8, 5) // ToolError::CustomError
        permissionHostWriteString(memory, ret + 12, "broken")
        memory.setInt32(ret + 20, toolReplyEmpty[0], true)
        memory.setInt32(ret + 28, toolReplyEmpty[1], true)
        memory.setInt32(ret + 40, toolReplyNode, true)
        memory.setInt32(ret + 44, 1, true)
      } else {
        memory.setUint8(ret + 4, 1) // InvocationOutput::Tool(None)
      }
      return 2
    },
    "[constructor]tool-result-decoder"() {
      return 8000 + ++resourceDrops["tool-result-decoder"]
    },
    "[resource-drop]tool-result-decoder"() { resourceDrops["tool-result-decoder-drop"]++ },
    "[async-lower][method]invocation.await-tool"(_handle, decoder, ret) {
      if (decoder <= 8000) throw new Error("unknown tool result decoder")
      const memory = new DataView(instance.exports.memory.buffer)
      new Uint8Array(instance.exports.memory.buffer, ret, 44).fill(0)
      if (acceptedToolCancelled) {
        memory.setUint8(ret, 1)
        memory.setUint8(ret + 4, 7)
        permissionHostWriteString(memory, ret + 8, "invocation was cancelled")
      } else if (toolHostMode === 16) {
        // Some(schema-value-tree) with the value node of `tool-host-reply`.
        memory.setUint8(ret + 4, 1)
        memory.setInt32(ret + 8, toolReplyNode, true)
        memory.setInt32(ret + 12, 1, true)
      }
      return 2
    },
    "[async-lower][method]invocation.status"(_handle, ret) {
      const memory = new DataView(instance.exports.memory.buffer)
      new Uint8Array(instance.exports.memory.buffer, ret, 44).fill(0)
      memory.setUint8(ret + 4, acceptedToolCancelled ? 8 : toolHostMode === 10 ? 1 : 6)
      return 2
    },
    "[async-lower][method]invocation.cancel"(_handle, ret) {
      const memory = new DataView(instance.exports.memory.buffer)
      new Uint8Array(instance.exports.memory.buffer, ret, 44).fill(0)
      const withdrawn = toolHostMode === 10 && !acceptedToolCancelled
      memory.setUint8(ret + 4, withdrawn ? 1 : 0)
      acceptedToolCancelled ||= withdrawn
      return 2
    },
    "[resource-drop]invocation"() { resourceDrops["invocation-drop"]++ },
    "get-config-value"() {
      throw new Error("unexpected config read in SDK unit-test host")
    },
    "[async-lower][static]wasm-rpc.upsert"(lowerPtr, retPtr) {
      const memory = new DataView(instance.exports.memory.buffer)
      rpcHost.calls.push(
        `upsert ${permissionHostReadString(memory.getInt32(lowerPtr, true), memory.getInt32(lowerPtr + 4, true))} ` +
          `nodes=${memory.getInt32(lowerPtr + 12, true)} root=${memory.getInt32(lowerPtr + 16, true)}`,
      )
      rpcHostWriteClientResult(retPtr, 4)
      return 2
    },
    "[async-lower][static]wasm-rpc.get-by-id"(namePtr, nameLen, high, low, retPtr) {
      rpcHost.calls.push(
        `get-by-id ${permissionHostReadString(namePtr, nameLen)} ${rpcHostUuid(high, low)}`,
      )
      rpcHostWriteClientResult(retPtr, 4)
      return 2
    },
    "[async-lower][static]wasm-rpc.create"(lowerPtr, resultPtr) {
      const memory = new DataView(instance.exports.memory.buffer)
      const string = at =>
        permissionHostReadString(memory.getInt32(at, true), memory.getInt32(at + 4, true))
      const list = (at, size, read) =>
        Array.from({ length: memory.getInt32(at + 4, true) }, (_, index) =>
          read(memory.getInt32(at, true) + index * size),
        )
      const config = list(lowerPtr + 24, 40, at =>
        list(at, 8, string).join("."),
      )
      const env = list(lowerPtr + 32, 16, at => `${string(at)}=${string(at + 8)}`)
      rpcHost.calls.push(
        `create ${string(lowerPtr)} nodes=${memory.getInt32(lowerPtr + 12, true)} ` +
          `keyed=${memory.getUint8(lowerPtr + 20) !== 0} ` +
          `config=[${config.join(",")}] env=[${env.join(",")}]`,
      )
      new Uint8Array(instance.exports.memory.buffer, resultPtr, 48).fill(0)
      if (!rpcHostWriteError(resultPtr, 8)) {
        memory.setInt32(resultPtr + 8, RPC_HOST_HANDLE, true)
        rpcHostWriteAgentId(resultPtr + 16)
      }
      return 2
    },
    "[async-lower][method]wasm-rpc.agent-id"(handle, resultPtr) {
      if (handle !== RPC_HOST_HANDLE) throw new Error("agent-id on a different RPC resource")
      rpcHost.calls.push("agent-id")
      new Uint8Array(instance.exports.memory.buffer, resultPtr, 48).fill(0)
      if (!rpcHostWriteError(resultPtr, 8)) rpcHostWriteAgentId(resultPtr + 8)
      return 2
    },
    "[async-lower][static]wasm-rpc.bind-self"(retPtr) {
      rpcHost.calls.push("bind-self")
      new Uint8Array(instance.exports.memory.buffer, retPtr, 48).fill(0)
      if (!rpcHostWriteError(retPtr, 8)) {
        rpcHostWriteAgentId(retPtr + 8)
        new DataView(instance.exports.memory.buffer).setInt32(retPtr + 24, RPC_HOST_HANDLE, true)
      }
      return 2
    },
    "[async-lower]get-agent-type-by-agent-id"(high, low, retPtr) {
      rpcHost.calls.push(`get-agent-type-by-agent-id ${rpcHostUuid(high, low)}`)
      const memory = new DataView(instance.exports.memory.buffer)
      new Uint8Array(instance.exports.memory.buffer, retPtr, 248).fill(0)
      if (rpcHost.selfType === null) return 2
      memory.setUint8(retPtr, 1)
      // Only the type name matters to the SDK. Every string and list of the
      // agent type still needs a guest allocation, because the generated
      // lifter takes ownership of it.
      const agentType = retPtr + 8
      permissionHostWriteString(memory, agentType, rpcHost.selfType)
      for (const offset of [12, 20, 60]) permissionHostWriteString(memory, agentType + offset, "")
      for (const offset of [28, 36, 84, 92, 100, 232])
        memory.setInt32(agentType + offset, permissionHostAllocate(1), true)
      return 2
    },
    "[resource-drop]wasm-rpc"(handle) {
      if (handle !== RPC_HOST_HANDLE) throw new Error("dropped a different RPC resource")
      rpcHost.drops++
    },
  },
  "golem:secrets/verify-mac@0.1.0": {
    // Every secret handle holds the key `key`, except 78, which the agent may
    // not hold.
    "[async-lower]verify-mac"(params, retPtr) {
      const memory = new DataView(instance.exports.memory.buffer)
      const bytes = at =>
        Buffer.from(memory.buffer, memory.getInt32(at, true), memory.getInt32(at + 4, true))
      new Uint8Array(memory.buffer, retPtr, 16).fill(0)
      if (memory.getInt32(params, true) === 78) {
        memory.setUint8(retPtr, 1)
        memory.setUint8(retPtr + 4, 0)
        memory.setUint8(retPtr + 8, 3)
        return 2
      }
      const algorithm = ["sha1", "sha256"][memory.getUint8(params + 4)]
      const mac = createHmac(algorithm, "key").update(bytes(params + 8)).digest()
      const encoding = memory.getUint8(params + 24) === 0
        ? null
        : ["hex", "base64"][memory.getUint8(params + 25)]
      const expected = encoding === null ? mac : Buffer.from(mac.toString(encoding))
      memory.setUint8(retPtr + 4, expected.equals(bytes(params + 16)) ? 1 : 0)
      return 2
    },
  },
  "wasi:logging/logging": {
    log() {
      throw new Error("unexpected guest log in SDK unit-test host")
    },
  },
  "$root": rootImports,
  "[export]$root": rootImports,
  "golem:test": {
    "reset-rpc-host"() {
      rpcHost.error = -1
      rpcHost.selfType = "Counter"
      rpcHost.drops = 0
      rpcHost.calls = []
      resetPermissionHost()
    },
    "set-rpc-host-error"(tag) {
      rpcHost.error = tag
    },
    "set-rpc-host-unknown-self-type"() {
      rpcHost.selfType = null
    },
    "rpc-host-drops"() {
      return rpcHost.drops
    },
    "rpc-host-calls"(retPtr) {
      permissionHostWriteString(
        new DataView(instance.exports.memory.buffer),
        retPtr,
        rpcHost.calls.join("\n"),
      )
    },
    "reset-resource-drop-counts"() {
      for (const kind of Object.keys(resourceDrops)) {
        resourceDrops[kind] = 0
      }
    },
    "resource-drop-count"(kind) {
      switch (kind) {
        case 0:
          return resourceDrops.secret
        case 1:
          return resourceDrops["quota-token"]
        case 2:
          return resourceDrops["permission-card"]
        case 3:
          return resourceDrops["schema-value-stream"]
        case 6:
          return resourceDrops["tool-output-readable"]
        case 7:
          return resourceDrops["tool-output-cancel-read"]
        case 8:
          return resourceDrops["native-tool-call"]
        case 9:
          return resourceDrops["native-tool-cancel"]
        case 10:
          return resourceDrops["native-tool-terminal"]
        case 11:
          return resourceDrops["accepted-tool-call"]
        case 12:
          return resourceDrops["invocation-rebuild"]
        case 13:
          return resourceDrops["invocation-drop"]
        case 14:
          return resourceDrops["tool-rpc-drop"]
        case 15:
          return resourceDrops["tool-result-decoder"]
        case 16:
          return resourceDrops["tool-result-decoder-drop"]
        default:
          throw new Error(`unknown resource kind requested by test: ${kind}`)
      }
    },
    "reset-permission-host"() {
      resetPermissionHost()
    },
    "set-persistent-template"(enabled) {
      permissionHost.persistentTemplate = enabled !== 0
    },
    "lend-permission-scope-card"() {
      // The lent scope card 13 has the root 12, which expires.
      permissionHost.lentScope = true
      permissionHost.parents.set(13, [12])
      permissionHost.scopeRoots.set(13, [12])
      permissionHost.expiries.set(12, PERMISSION_HOST_DERIVED_EXPIRY)
      permissionHost.expiries.set(13, PERMISSION_HOST_DERIVED_EXPIRY)
    },
    "set-permission-card-expiry"(handle, seconds) {
      permissionHost.expiries.set(handle, BigInt(seconds))
    },
    "push-permission-host-buffer"(ptr, size) {
      permissionHost.buffers.push({ ptr, size })
    },
    "permission-host-stat"(field) {
      switch (field) {
        case 0:
          return permissionHost.revokeCalls
        case 1:
          return permissionHost.lastRevoked
        case 2:
          return permissionHost.installCalls
        case 3:
          return permissionHost.lastInstalled
        case 4:
          return permissionHost.lastDeriveParent
        case 5:
          return permissionHost.lastScopeParentCount
        case 6:
          return permissionHost.lastLifespan === null
            ? -1
            : permissionHost.lastLifespan.length
        default:
          throw new Error(`unknown permission host statistic: ${field}`)
      }
    },
    "set-schema-value-stream-host-mode"(mode) {
      schemaValueStreamHostMode = mode
    },
    "set-tool-host-mode"(mode) {
      toolHostMode = mode
      acceptedToolCancelled = false
      toolNextOutput = 3001
      toolOutputReads.clear()
    },
    "tool-result-node"(pointer, types, defs, name) {
      toolReplyNode = pointer
      toolReplyEmpty = [types, defs, name]
    },
    "settle-tool-result"() {
      if (!toolPendingGet) throw new Error("no active tool result get")
      toolPendingGet = false
      resourceDrops["native-tool-terminal"]++
      return 901
    },
    "set-websocket-host-error"(errorCase) {
      websocketHost.errorCase = errorCase
    },
    "websocket-connect-policy"(index) {
      return websocketHost.policies.at(index) ?? -2
    },
    "set-durable-stream-host-mode"(mode) {
      durableStreamHostMode = mode
    },
    "durable-stream-reply-string"(pointer, length) {
      durableStreamReplies.push([pointer, length])
    },
    "durable-stream-resource-stat"(handle, field) {
      if (field === 0) return durableStreamConstructors.reader
      if (field === 1) return durableStreamConstructors.writer
      const resource = durableStreamResources.get(handle)
      if (!resource) throw new Error("unknown DS resource")
      if (field === 2) return resource.calls
      if (field === 3) return resource.dropped ? 1 : 0
      throw new Error("unknown DS resource statistic")
    },
  },
}

for (const imported of WebAssembly.Module.imports(module)) {
  if (imported.kind === "function" &&
      imported.module === "golem:agent/invocation-context@2.0.0" &&
      imported.name === "caller") {
    importObject[imported.module] ??= {}
    importObject[imported.module][imported.name] = result => {
      // caller { original: anonymous, immediate: anonymous }.
      const memory = new DataView(instance.exports.memory.buffer)
      memory.setUint8(result, 3)
      memory.setUint8(result + 112, 3)
    }
    continue
  }
  if (imported.kind === "function" && imported.module === "golem:agent/durable-streams@2.0.0") {
    importObject[imported.module] ??= {}
    importObject[imported.module][imported.name] = (...args) => {
      const memory = new DataView(instance.exports.memory.buffer)
      const string = (pointer, length) => String.fromCharCode(
        ...new Uint16Array(instance.exports.memory.buffer, pointer, length),
      )
      const writer = imported.name.includes("durable-stream-writer")
      const kind = writer ? "writer" : "reader"
      if (imported.name === `[async-lower][static]durable-stream-${kind}.open`) {
        const [options, result] = args
        const text = at => string(memory.getInt32(at, true), memory.getInt32(at + 4, true))
        const auth = at => memory.getUint8(at) ? memory.getInt32(at + 4, true) : null
        const descriptor = writer ? {
          url: text(options), contentType: text(options + 8),
          producerId: text(options + 16), epoch: memory.getBigUint64(options + 24, true),
          timeout: memory.getBigUint64(options + 32, true), auth: auth(options + 40),
        } : {
          url: text(options), mode: memory.getUint8(options + 8),
          timeout: memory.getBigUint64(options + 16, true), auth: auth(options + 24),
        }
        if (durableStreamHostMode !== 0 &&
            (descriptor.url !== "https://example.test/stream" ||
             descriptor.auth !== 77 || descriptor.timeout !== 12345n ||
             (writer && (descriptor.contentType !== "application/json" || descriptor.producerId !== "producer")))) {
          throw new Error("incorrect immutable DS descriptor or borrowed secret lowering")
        }
        const handle = nextDurableStreamHandle++
        durableStreamConstructors[kind]++
        durableStreamResources.set(handle, {
          kind, descriptor: Object.freeze(descriptor), calls: 0, dropped: false,
          requests: new Map(),
        })
        memory.setInt32(result, handle, true)
        return 2
      }
      const dropping = imported.name === `[resource-drop]durable-stream-${kind}`
      const handle = dropping ? args[0] : memory.getInt32(args[0], true)
      const resource = durableStreamResources.get(handle)
      if (!resource || resource.kind !== kind || resource.dropped) {
        throw new Error("invalid or dropped DS resource handle")
      }
      if (dropping) {
        resource.dropped = true
        return
      }
      const method = writer ? "append" : "read"
      if (imported.name !== `[async-lower][method]durable-stream-${kind}.${method}` || durableStreamHostMode === 0) {
        throw new Error(`unexpected live import in SDK state test: ${imported.name}`)
      }
      const [request, result] = args
      resource.calls++
      const sequence = writer ? memory.getBigUint64(request + 24, true) : null
      if (writer) {
        const tag = memory.getUint8(request + 8)
        const pointer = memory.getInt32(request + 12, true)
        const length = memory.getInt32(request + 16, true)
        const payload = tag === 0 ? Array.from({ length }, (_, index) => {
          const base = pointer + index * 8
          return string(memory.getInt32(base, true), memory.getInt32(base + 4, true))
        }) : Array.from(new Uint8Array(instance.exports.memory.buffer, pointer, length))
        const body = JSON.stringify([tag, payload, memory.getUint8(request + 32)])
        if (resource.requests.has(sequence) && resource.requests.get(sequence) !== body) {
          throw new Error("uncertain append changed body or close flag on the same resource")
        }
        resource.requests.set(sequence, body)
      }
      const replyString = offset => {
        const reply = durableStreamReplies.shift()
        if (!reply) throw new Error("fixture reply string not supplied")
        memory.setInt32(offset, reply[0], true)
        memory.setInt32(offset + 4, reply[1], true)
      }
      new Uint8Array(instance.exports.memory.buffer, result, 72).fill(0)
      if (!writer && durableStreamHostMode === 4) {
        const offset = string(memory.getInt32(request + 4, true), memory.getInt32(request + 8, true))
        const cursor = memory.getUint8(request + 12) ? string(memory.getInt32(request + 16, true), memory.getInt32(request + 20, true)) : null
        const contentType = memory.getUint8(request + 28) ? string(memory.getInt32(request + 32, true), memory.getInt32(request + 36, true)) : null
        const first = resource.calls === 1
        if (offset !== (first ? "now" : "opaque:next") ||
            cursor !== (first ? null : "independent:cursor") ||
            contentType !== (first ? null : "application/json") ||
            memory.getUint8(request + 24) !== (first ? 0 : 2)) {
          throw new Error("incorrect compact read checkpoint, transport or pinned content type")
        }
        replyString(result + 8) // owned byte allocation
        replyString(result + 16)
        replyString(result + 24)
        memory.setUint8(result + 32, 1)
        replyString(result + 36)
        memory.setUint8(result + 44, 1)
        memory.setUint8(result + 45, first ? 0 : 1)
      } else if (writer && (durableStreamHostMode === 2 || durableStreamHostMode === 3)) {
        if (durableStreamHostMode === 3) {
          memory.setUint8(result + 8, 1)
          replyString(result + 12)
        }
        memory.setBigUint64(result + 24, resource.descriptor.epoch, true)
        memory.setBigUint64(result + 32, sequence, true)
        memory.setUint8(result + 40, memory.getUint8(request + 32))
      } else {
        memory.setUint8(result, 1)
        memory.setUint8(result + 8, 13) // unavailable
        replyString(result + 12)
        memory.setUint8(result + 24, 1)
        memory.setBigUint64(result + 32, 987n, true)
        memory.setUint8(result + 40, 1)
        memory.setBigUint64(result + 48, 9007199254740991n, true)
        memory.setUint8(result + 56, 1)
        memory.setBigUint64(result + 64, 9007199254740990n, true)
      }
      return 2
    }
    continue
  }
  if (
    imported.kind === "function" &&
    ((imported.module === "wasi:clocks/monotonic-clock@0.3.0" &&
        imported.name === "[async-lower]wait-for") ||
      (imported.module === "golem:core/types@2.0.0" &&
        (imported.name === "parse-uuid" ||
          imported.name === "uuid-to-string")) ||
      (imported.module === "golem:api/host@1.5.0" &&
        imported.name === "generate-idempotency-key"))
  ) {
    importObject[imported.module] ??= {}
    importObject[imported.module][imported.name] = request => {
      if (imported.name === "[async-lower]wait-for" && durableStreamHostMode === 1) {
        if (request !== 1000000n) throw new Error("incorrect timer duration lowering")
        return 2
      }
      throw new Error(`unexpected live import in SDK state test: ${imported.name}`)
    }
    continue
  }
  if (
    imported.kind === "function" &&
    imported.module === "golem:tool/streams@0.1.0"
  ) {
    importObject[imported.module] ??= {}
    importObject[imported.module][imported.name] = () => 0
    continue
  }
  if (
    imported.kind === "function" &&
    imported.module === "golem:tool/underlying@0.1.0"
  ) {
    importObject[imported.module] ??= {}
    importObject[imported.module][imported.name] = () => {
      throw new Error(`unexpected live import in SDK state test: ${imported.name}`)
    }
    continue
  }
  if (
    imported.kind === "function" &&
    imported.module === "golem:tool/host@0.1.0"
  ) {
    importObject[imported.module] ??= {}
    importObject[imported.module][imported.name] = (...args) => {
      if (toolHostMode === 0) {
        throw new Error(
          `cancelled tool input unexpectedly reached the host: ${imported.name}`,
        )
      }
      const memory = new DataView(instance.exports.memory.buffer)
      switch (imported.name) {
        case "[constructor]tool-rpc":
          return 1001
        case "[static]tool-rpc.create": {
          const resultPtr = args[2]
          memory.setUint8(resultPtr, 0)
          memory.setInt32(resultPtr + 4, 1001, true)
          return
        }
        case "[resource-drop]tool-rpc":
          if (toolPendingGet) throw new Error("dropped tool RPC with an active native borrow")
          resourceDrops["tool-rpc-drop"]++
          return
        case "[async-lower]create-output": {
          const resultPtr = args[0]
          memory.setInt32(resultPtr, toolNextOutput++, true)
          memory.setInt32(resultPtr + 4, toolNextOutput++, true)
          return 2
        }
        case "[async-lower][stream-read-0]create-output": {
          if (toolHostMode === 8 && !toolOutputReads.has(args[0])) {
            toolOutputReads.add(args[0])
            const pointer = args[1]
            // One canonical result<list<u8>, failure> item, backed by owned bytes.
            memory.setUint8(pointer, 0)
            memory.setInt32(pointer + 4, toolReplyNode, true)
            memory.setInt32(pointer + 8, 2, true)
            return 16
          }
          return toolHostMode === 3 ? -1 : 1
        }
        case "[stream-cancel-read-0]create-output":
          resourceDrops["tool-output-cancel-read"]++
          return 2
        case "[stream-drop-readable-0]create-output":
          resourceDrops["tool-output-readable"]++
          return
        case "[async-lower][method]tool-rpc.invoke-and-await": {
          resourceDrops["native-tool-call"]++
          const resultPtr = args[1]
          new Uint8Array(instance.exports.memory.buffer, resultPtr, 56).fill(0)
          if (toolHostMode >= 4 && toolHostMode <= 7) {
            const custom = toolHostMode === 5 || toolHostMode === 7
            const payload = custom ? resultPtr + 20 : resultPtr + 8
            if (custom) {
              memory.setUint8(resultPtr, 1)
              memory.setUint8(resultPtr + 4, 5)
              memory.setUint8(resultPtr + 8, 5)
              memory.setInt32(resultPtr + 12, toolReplyEmpty[2], true)
            } else {
              memory.setUint8(resultPtr + 4, 1)
            }
            memory.setInt32(payload, toolReplyEmpty[0], true)
            memory.setInt32(payload + 8, toolReplyEmpty[1], true)
            memory.setInt32(payload + 20, toolReplyNode, true)
            memory.setInt32(payload + 24, 1, true)
            if (toolHostMode <= 5) {
              toolPendingGet = true
              return (901 << 4) | 1
            }
            resourceDrops["native-tool-terminal"]++
            return 2
          }
          if (toolHostMode === 9) {
            toolPendingGet = true
            return (901 << 4) | 1
          }
          if (toolHostMode === 1) {
            memory.setUint8(resultPtr, 1)
            memory.setUint8(resultPtr + 4, 7)
            permissionHostWriteString(memory, resultPtr + 8, "invocation was cancelled")
          } else {
            memory.setUint8(resultPtr, 0)
            memory.setUint8(resultPtr + 4, 0)
            memory.setUint8(resultPtr + 40, 0)
            memory.setUint8(resultPtr + 48, 0)
          }
          resourceDrops["native-tool-terminal"]++
          return 2
        }
        case "[async-lower][method]tool-rpc.trigger":
        case "[async-lower][method]tool-rpc.schedule": {
          if (toolHostMode < 10 || toolHostMode > 14) throw new Error("unexpected acceptance")
          if (imported.name.endsWith("schedule")) {
            if (memory.getBigInt64(args[0] + 8, true) !== 123n) throw new Error("schedule deadline changed")
          }
          resourceDrops["accepted-tool-call"]++
          new Uint8Array(instance.exports.memory.buffer, args[1], 52).fill(0)
          memory.setInt32(args[1] + 4, 7001, true)
          if (toolHostMode === 13) {
            memory.setUint8(args[1], 1)
            memory.setUint8(args[1] + 4, 7)
            permissionHostWriteString(memory, args[1] + 8, "invocation was cancelled")
          }
          if (toolHostMode >= 12) {
            toolPendingGet = true
            return (901 << 4) | 1
          }
          return 2
        }
        default:
          throw new Error(`unsupported tool test import: ${imported.name}`)
      }
    }
    continue
  }
  if (
    imported.kind === "function" &&
    imported.module === "golem:core/types@2.0.0" &&
    imported.name.startsWith("[resource-drop]")
  ) {
    importObject[imported.module] ??= {}
    const kind = imported.name.slice("[resource-drop]".length)
    if (!(kind in resourceDrops)) {
      throw new Error(`unsupported resource-drop test import: ${kind}`)
    }
    importObject[imported.module][imported.name] = () => {
      resourceDrops[kind]++
    }
    continue
  }
  if (
    imported.kind === "function" &&
    imported.module === "golem:core/types@2.0.0" &&
    imported.name.includes("schema-value-stream")
  ) {
    importObject[imported.module] ??= {}
    switch (imported.name) {
      case "[stream-new-0][static]schema-value-stream.wrap":
      case "[future-new-1][static]schema-value-stream.wrap":
        importObject[imported.module][imported.name] = () =>
          (12n << 32n) | 11n
        break
      case "[async-lower][static]schema-value-stream.wrap":
        importObject[imported.module][imported.name] = (_reader, _outcome, resultPtr) => {
          if (schemaValueStreamHostMode === 3) {
            return (1 << 4) | 0
          }
          new DataView(instance.exports.memory.buffer).setInt32(
            resultPtr,
            901,
            true,
          )
          return 2
        }
        break
      case "[async-lower][static]schema-value-stream.unwrap":
        importObject[imported.module][imported.name] = (_stream, resultPtr) => {
          if (schemaValueStreamHostMode === 4) {
            return (1 << 4) | 0
          }
          if (schemaValueStreamHostMode === 1) {
            return 4
          }
          new DataView(instance.exports.memory.buffer).setInt32(
            resultPtr,
            701,
            true,
          )
          new DataView(instance.exports.memory.buffer).setInt32(
            resultPtr + 4,
            702,
            true,
          )
          return 2
        }
        break
      case "[async-lower][future-read-1][static]schema-value-stream.unwrap":
        importObject[imported.module][imported.name] = (_future, resultPtr) => {
          new DataView(instance.exports.memory.buffer).setUint8(resultPtr, 0)
          return 0
        }
        break
      case "[async-lower][future-write-1][static]schema-value-stream.wrap":
        importObject[imported.module][imported.name] = () =>
          schemaValueStreamHostMode === 3 ? 1 : 0
        break
      case "[async-lower][stream-read-0][static]schema-value-stream.unwrap":
        importObject[imported.module][imported.name] = () =>
          schemaValueStreamHostMode === 2 ? 2 : 1
        break
      default:
        importObject[imported.module][imported.name] = () => 0
        break
    }
    continue
  }
  if (
    imported.kind === "function" &&
    imported.module === "golem:websocket/client@1.5.0"
  ) {
    importObject[imported.module] ??= {}
    importObject[imported.module][imported.name] = (...args) => {
      const memory = new DataView(instance.exports.memory.buffer)
      const result = args[args.length - 1]
      // result<_, error>: an error case without payload, or none of `closed`.
      const reply = () => {
        new Uint8Array(instance.exports.memory.buffer, result, 24).fill(0)
        if (websocketHost.errorCase >= 0) {
          memory.setUint8(result, 1)
          memory.setUint8(result + 4, websocketHost.errorCase)
        }
      }
      switch (imported.name) {
        case "[async-lower][static]websocket-connection.connect": {
          const request = args[0]
          websocketHost.policies.push(memory.getUint8(request + 20) ? memory.getUint8(request + 21) : -1)
          new Uint8Array(instance.exports.memory.buffer, result, 24).fill(0)
          memory.setInt32(result + 4, 500, true)
          return 2
        }
        case "[async-lower][method]websocket-connection.send":
        case "[async-lower][method]websocket-connection.close":
          reply()
          return 2
        case "[resource-drop]websocket-connection":
          return
        default:
          throw new Error(`unexpected live import in SDK state test: ${imported.name}`)
      }
    }
    continue
  }
  if (
    imported.kind === "function" &&
    permissionHostImports[imported.module]?.[imported.name] !== undefined
  ) {
    importObject[imported.module] ??= {}
    importObject[imported.module][imported.name] =
      permissionHostImports[imported.module][imported.name]
    continue
  }
  if (importObject[imported.module]?.[imported.name] !== undefined) {
    continue
  }
  throw new Error(
    `unsupported WebAssembly test import: ${imported.module}#${imported.name}`,
  )
}

instance = await WebAssembly.instantiate(module, importObject)
// Top-level initializers, including the generated test tables, run here.
;(instance.exports._initialize ?? instance.exports._start)?.()

function executeRanges(fileAndIndex) {
  for (const [filename, ranges] of fileAndIndex) {
    for (const { start, end } of ranges) {
      for (let index = start; index < end; index++) {
        console.log("----- BEGIN MOON TEST RESULT -----")
        console.log(JSON.stringify({ type: "start", file: filename, index }))
        console.log("----- END MOON TEST RESULT -----")
        try {
          instance.exports.moonbit_test_driver_internal_execute(filename, index)
        } catch (error) {
          const message = error?.stack?.toString() ?? String(error)
          console.log("----- BEGIN MOON TEST RESULT -----")
          console.log(
            JSON.stringify({
              type: "result",
              file: filename,
              index,
              message,
            }),
          )
          console.log("----- END MOON TEST RESULT -----")
        }
      }
    }
  }
}

if (requestedTests) {
  executeRanges(requestedTests)
} else {
  const match = path.basename(wasmPath).match(/\.(\w+)_test\.wasm$/)
  if (!match) {
    throw new Error(`cannot infer test metadata for ${wasmPath}`)
  }
  const metadataPath = path.join(
    path.dirname(wasmPath),
    `__${match[1]}_test_info.json`,
  )
  const metadata = JSON.parse(fs.readFileSync(metadataPath, "utf8"))
  executeRanges(
    Object.entries(metadata.tests).map(([filename, tests]) => [
      filename,
      tests.map(({ index }) => ({ start: index, end: index + 1 })),
    ]),
  )
}

instance.exports.moonbit_test_driver_finish()
process.stdout.write(pendingHighSurrogate)
