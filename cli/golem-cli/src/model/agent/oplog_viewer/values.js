// ---------------------------------------------------------------------------
// Entry kind table: label, category, and whether the entry is a replay hint.
// ---------------------------------------------------------------------------
const KINDS = {
  Create: ['CREATE', 'lifecycle'],
  Start: ['START', 'host'],
  End: ['END', 'host'],
  Cancelled: ['CANCELLED', 'host'],
  CompletionDelivered: ['COMPLETION DELIVERED', 'host', 1],
  CompletionDiscarded: ['COMPLETION DISCARDED', 'host', 1],
  FilesystemOrderingPoint: ['FILESYSTEM ORDERING POINT', 'host', 1],
  HostStreamFrame: ['HOST STREAM FRAME', 'host', 1],
  AgentInvocationStarted: ['INVOKE', 'invocation'],
  AgentInvocationReturned: ['INVOKE RETURNED', 'invocation', 1],
  AgentInvocationFinished: ['INVOKE COMPLETED', 'invocation'],
  AgentInvocationFailed: ['INVOKE FAILED', 'invocation'],
  AgentInvocationSettled: ['INVOKE SETTLED', 'invocation', 1],
  PendingAgentInvocation: ['ENQUEUED', 'invocation', 1],
  CancelPendingInvocation: ['CANCEL INVOCATION', 'invocation', 1],
  AwaitedRpc: ['AWAITED RPC', 'invocation', 1],
  InvocationCancelRequested: ['INVOCATION CANCEL REQUESTED', 'invocation', 1],
  InvocationCancelDelivered: ['INVOCATION CANCEL DELIVERED', 'invocation', 1],
  Suspend: ['SUSPEND', 'lifecycle', 1],
  Error: ['ERROR', 'error', 1],
  RecoverySucceeded: ['RECOVERY SUCCEEDED', 'lifecycle', 1],
  Interrupted: ['INTERRUPTED', 'lifecycle', 1],
  Exited: ['EXITED', 'lifecycle', 1],
  Restart: ['RESTART', 'lifecycle', 1],
  Resumed: ['RESUMED', 'lifecycle', 1],
  Revert: ['REVERT', 'lifecycle', 1],
  SimulatedCrash: ['SIMULATED CRASH', 'lifecycle', 1],
  ResumeRequested: ['RESUME REQUESTED', 'lifecycle', 1],
  GrowMemory: ['GROW MEMORY', 'lifecycle', 1],
  MemorySizeReconciled: ['MEMORY SIZE RECONCILED', 'lifecycle', 1],
  BeginRemoteTransaction: ['BEGIN REMOTE TRANSACTION', 'region', 1],
  PreCommitRemoteTransaction: ['PRE COMMIT', 'region', 1],
  PreRollbackRemoteTransaction: ['PRE ROLLBACK', 'region', 1],
  CommittedRemoteTransaction: ['COMMITTED', 'region', 1],
  RolledBackRemoteTransaction: ['ROLLED BACK', 'region', 1],
  PendingUpdate: ['ENQUEUED UPDATE', 'update', 1],
  SuccessfulUpdate: ['SUCCESSFUL UPDATE', 'update', 1],
  FailedUpdate: ['FAILED UPDATE', 'update', 1],
  UpdateDrainStarted: ['UPDATE DRAIN STARTED', 'update', 1],
  CreateResource: ['CREATE RESOURCE', 'resource', 1],
  DropResource: ['DROP RESOURCE', 'resource', 1],
  Log: ['LOG', 'log', 1],
  ActivatePlugin: ['ACTIVATE PLUGIN', 'plugin', 1],
  DeactivatePlugin: ['DEACTIVATE PLUGIN', 'plugin', 1],
  OplogProcessorCheckpoint: ['OPLOG PROCESSOR CHECKPOINT', 'plugin', 1],
  Snapshot: ['SNAPSHOT', 'snapshot', 1],
  SnapshotConfirmed: ['SNAPSHOT CONFIRMED', 'snapshot', 1],
  PeriodicSnapshotRejections: ['PERIODIC SNAPSHOT REJECTIONS', 'snapshot', 1],
  SpanClosed: ['SPAN CLOSED', 'resource', 1],
  ToolAttachmentRead: ['TOOL ATTACHMENT READ', 'plugin', 1],
  ToolAttachmentControl: ['TOOL ATTACHMENT CONTROL', 'plugin', 1],
  SecretStandInCreated: ['SECRET STAND-IN CREATED', 'resource', 1],
  ToolResultContract: ['TOOL RESULT CONTRACT', 'resource', 1],
  RpcWaiterRegistered: ['RPC WAITER REGISTERED', 'invocation', 1],
  RpcWaitersWoken: ['RPC WAITERS WOKEN', 'invocation', 1],
  SetRetryPolicy: ['SET RETRY POLICY', 'retry'],
  RemoveRetryPolicy: ['REMOVE RETRY POLICY', 'retry'],
  CardEventQueued: ['CARD EVENT QUEUED', 'card', 1],
  CardInstalled: ['CARD INSTALLED', 'card', 1],
  CardInstallFailed: ['CARD INSTALL FAILED', 'card', 1],
  CardRevoked: ['CARD REVOKED', 'card', 1],
  CardExpired: ['CARD EXPIRED', 'card', 1],
  CardDerived: ['CARD DERIVED', 'card', 1],
  CardTransferStarted: ['CARD TRANSFER STARTED', 'card', 1],
  CardTransferred: ['CARD TRANSFER ADMITTED', 'card', 1],
  CardRevokedCascade: ['CARD REVOKED CASCADE', 'card', 1],
  CardTransferConfirmed: ['CARD TRANSFER CONFIRMED', 'card', 1],
  StreamRegistered: ['STREAM REGISTERED', 'stream', 1],
  StreamItems: ['STREAM ITEMS', 'stream', 1],
  StreamTerminal: ['STREAM TERMINAL', 'stream', 1],
  StreamSession: ['STREAM SESSION', 'stream', 1],
  Omitted: ['OMITTED ENTRY', 'lifecycle'],
};
const CATEGORIES = [
  'invocation',
  'host',
  'error',
  'log',
  'region',
  'lifecycle',
  'update',
  'snapshot',
  'resource',
  'plugin',
  'retry',
  'card',
  'stream',
];
const LOG_LEVELS = ['Stdout', 'Stderr', 'Trace', 'Debug', 'Info', 'Warn', 'Error', 'Critical'];

const $ = (s, el) => (el || document).querySelector(s);
const h = (tag, attrs, ...kids) => {
  const el = document.createElement(tag);
  if (attrs)
    for (const [k, v] of Object.entries(attrs)) {
      if (k === 'class') el.className = v;
      else if (k === 'style') el.style.cssText = v;
      else if (k.startsWith('on')) el.addEventListener(k.slice(2), v);
      else if (v !== null && v !== undefined) el.setAttribute(k, v);
    }
  for (const k of kids.flat())
    if (k !== null && k !== undefined && k !== false)
      el.append(k.nodeType ? k : document.createTextNode(String(k)));
  return el;
};
const kindInfo = (t) =>
  KINDS[t] || [t.replace(/([a-z])([A-Z])/g, '$1 $2').toUpperCase(), 'lifecycle'];
const isHint = (t) => !!(KINDS[t] || [])[2];
// An omitted entry keeps the category and replay role of the entry kind it stands for.
const classOf = (e) => (e.type === 'Omitted' && e.entry.entryType ? e.entry.entryType : e.type);
const catColor = (c) => `var(--c-${c})`;
const trunc = (s, n) => (s.length > n ? s.slice(0, n - 1) + '…' : s);
const fmtBytes = (n) =>
  n < 1024
    ? n + ' B'
    : n < 1048576
      ? (n / 1024).toFixed(1) + ' KiB'
      : n < 1073741824
        ? (n / 1048576).toFixed(1) + ' MiB'
        : (n / 1073741824).toFixed(2) + ' GiB';
const fmtDur = (ms) =>
  ms == null || isNaN(ms)
    ? ''
    : ms < 1
      ? ms.toFixed(2) + 'ms'
      : ms < 1000
        ? Math.round(ms) + 'ms'
        : ms < 60000
          ? (ms / 1000).toFixed(2) + 's'
          : ms < 3600000
            ? (ms / 60000).toFixed(1) + 'min'
            : (ms / 3600000).toFixed(2) + 'h';
const pad = (n, w) => String(n).padStart(w, '0');
const plural = (n, w) => n + ' ' + w + (n === 1 ? '' : 's');
function fmtTime(ts, rel) {
  if (ts == null || isNaN(ts)) return '';
  if (rel) {
    const d = ts - state.t0;
    return (d >= 0 ? '+' : '-') + fmtDur(Math.abs(d));
  }
  const d = new Date(ts);
  return `${pad(d.getHours(), 2)}:${pad(d.getMinutes(), 2)}:${pad(d.getSeconds(), 2)}.${pad(d.getMilliseconds(), 3)}`;
}
function fmtDate(ts) {
  return isNaN(ts) ? '' : new Date(ts).toLocaleString();
}
const idxOf = (v) => (v && typeof v === 'object' && 'value' in v ? v.value : v);
const indexLink = (i) =>
  h(
    'span',
    {
      class: 'idxlink',
      onclick: (ev) => {
        ev.stopPropagation();
        goTo(idxOf(i));
      },
    },
    '#' + idxOf(i)
  );
function toast(msg) {
  const t = $('#toast');
  t.textContent = msg;
  t.style.display = 'block';
  clearTimeout(toast.h);
  toast.h = setTimeout(() => (t.style.display = 'none'), 2200);
}

// ---------------------------------------------------------------------------
// Typed schema value decoding. Values are structural and schema-driven; field
// and case names come from the schema graph, so we walk both in parallel.
// ---------------------------------------------------------------------------
// ---------------------------------------------------------------------------
// Obfuscated export: report nodes. Customer values are tokens unless a keep flag shows more;
// a node shows only what it holds.
// ---------------------------------------------------------------------------
let EXPORT = false;
const REPORT_KINDS = new Set([
  'record',
  'tuple',
  'case',
  'list',
  'map',
  'bytes',
  'scalar',
  'quantity',
  'str',
  'agent',
  'redacted',
  'typeDescription',
  'text',
  'number',
  'timestamp',
  'flag',
]);
const isReportNode = (v) =>
  EXPORT &&
  !!v &&
  typeof v === 'object' &&
  !Array.isArray(v) &&
  typeof v.kind === 'string' &&
  REPORT_KINDS.has(v.kind);
const isMetaLeaf = (v) =>
  isReportNode(v) &&
  (v.kind === 'text' || v.kind === 'number' || v.kind === 'timestamp' || v.kind === 'flag');
// The same text as `ReportAgentRef::label()`: `Type[<uuid>]`, or the bare UUID without an agent type.
function agentLabel(ref) {
  const id = (ref && ref.agentId) || '';
  return ref && ref.agentType ? ref.agentType + '[' + id + ']' : id;
}
function tokText(t, full) {
  if (!t) return '';
  if (full) return t;
  const i = t.lastIndexOf(':');
  return t.slice(0, i + 1) + t.slice(i + 1, i + 9) + '…';
}
function typeDescText(d, depth) {
  if (!d) return '';
  depth = depth || 0;
  let s = d.kind + (d.typeName ? ' ' + d.typeName : '') + (d.role ? ' (' + d.role + ')' : '');
  if (depth > 6) return s;
  const named = (list) =>
    list.map((m) => m.name + (m.body ? ': ' + typeDescText(m.body, depth + 1) : ''));
  if (d.members && d.members.length) s += ' { ' + named(d.members).join(', ') + ' }';
  if (d.elements && d.elements.length)
    s += '<' + d.elements.map((x) => typeDescText(x, depth + 1)).join(', ') + '>';
  if (d.names && d.names.length) s += ' [' + d.names.join(', ') + ']';
  if (d.baseUnit) s += ' unit ' + d.baseUnit;
  if (d.allowedSuffixes && d.allowedSuffixes.length)
    s += ' suffixes [' + d.allowedSuffixes.join(', ') + ']';
  if (d.definitions && d.definitions.length)
    s +=
      ' where ' +
      d.definitions
        .map((m) => m.name + (m.body ? ' = ' + typeDescText(m.body, depth + 1) : ''))
        .join('; ');
  return s;
}
// One line of text for a report node. `full` writes whole tokens, as the search index needs.
function reportNodeText(node, budget, full) {
  const go = (n, d) => {
    if (n == null) return '';
    if (!isReportNode(n)) return typeof n === 'object' ? '' : String(n);
    if (d > 16) return '…';
    switch (n.kind) {
      case 'record':
        return (
          (n.typeName ? n.typeName + ' ' : '') +
          '{' +
          n.fields
            .map((f) => (f.name != null ? f.name + ': ' : '') + go(f.value, d + 1))
            .join(', ') +
          '}'
        );
      case 'tuple':
        return '(' + n.elements.map((x) => go(x, d + 1)).join(', ') + ')';
      case 'case': {
        let t = n.case != null ? n.case : n.tagToken ? 'tag ' + tokText(n.tagToken, full) : '';
        if (n.caseIndex != null) t = (t ? t + ' ' : '') + '(case ' + n.caseIndex + ')';
        if (n.payload) t += '(' + go(n.payload, d + 1) + ')';
        if (n.token) t = (t ? t + ' ' : '') + tokText(n.token, full);
        return t;
      }
      case 'list':
      case 'map': {
        let t =
          n.kind + (n.length != null ? '[' + n.length + ']' : '') + ' ' + tokText(n.token, full);
        if (n.elements) t += ' [' + n.elements.map((x) => go(x, d + 1)).join(', ') + ']';
        if (n.entries)
          t +=
            ' {' +
            n.entries.map((x) => go(x.key, d + 1) + ': ' + go(x.value, d + 1)).join(', ') +
            '}';
        return t;
      }
      case 'bytes':
        return (
          'bytes' + (n.length != null ? '[' + n.length + ']' : '') + ' ' + tokText(n.token, full)
        );
      case 'scalar':
        return n.value !== undefined ? String(n.value) : tokText(n.token, full);
      case 'quantity':
        return n.mantissa != null
          ? `quantity ${n.mantissa} scale ${n.scale != null ? n.scale : '?'}` +
              (n.unit ? ' ' + n.unit : n.unitToken ? ' ' + tokText(n.unitToken, full) : '')
          : tokText(n.token, full);
      case 'str':
        return n.value != null ? JSON.stringify(n.value) : tokText(n.token, full);
      case 'agent':
        return agentLabel(n);
      case 'redacted':
        return '‹redacted ' + n.reason + '›';
      case 'typeDescription':
        return 'type ' + typeDescText(n.description);
      case 'text':
      case 'timestamp':
        return String(n.value);
      case 'number':
      case 'flag':
        return String(n.value);
      default:
        return n.kind;
    }
  };
  const text = go(node, 0);
  return budget ? trunc(text, budget) : text;
}
// The text of an entry field: a plain value as text, a report node through `reportNodeText`.
function fieldText(v, n) {
  if (v == null) return '';
  if (isReportNode(v)) return reportNodeText(v, n || 200);
  if (typeof v === 'object') return trunc(JSON.stringify(v), n || 200);
  return n ? trunc(String(v), n) : String(v);
}
function numOf(v) {
  if (typeof v === 'number') return v;
  if (isReportNode(v) && v.kind === 'number') return v.value;
  if (isReportNode(v) && v.kind === 'scalar' && typeof v.value === 'number') return v.value;
  return null;
}
function countOf(v) {
  if (Array.isArray(v)) return v.length;
  if (
    isReportNode(v) &&
    (v.kind === 'list' || v.kind === 'map' || v.kind === 'bytes') &&
    v.length != null
  )
    return v.length;
  return null;
}
const pathText = (v) => (Array.isArray(v) ? v.join(' ') : fieldText(v));
// Byte sizes: in export mode only for numbers that the report holds.
const bytesText = (v) =>
  EXPORT ? (numOf(v) != null ? fmtBytes(numOf(v)) : '–') : fmtBytes(v || 0);

// The fields of `body` (and of the wrappers below) become plain values when they are kept
// metadata, so the structure code reads indices, names and cases as before. Every other field
// keeps its report node. A wrapper record becomes an object and a wrapper case with a kept case
// `{ type: <case>, …payload fields }`; `$payload` names the field of a payload that is no record.
const EXPORT_WRAPPERS = {
  invocation: { snapshot: {} },
  result: { result: { $payload: 'result' }, snapshot: {} },
  durableFunctionType: {},
  droppedRegion: {},
  plugin: {},
  policy: {},
  spanFinished: {},
  snapshotAssistedDetails: {},
  description: {},
  event: {},
  data: {},
  snapshot: {},
};
function wrapFields(fields, table) {
  const o = {};
  for (const f of fields)
    if (f.name != null) o[f.name] = wrapField(f.value, table && table[f.name]);
  return o;
}
function wrapField(v, table) {
  if (isMetaLeaf(v)) return v.value;
  if (!table || !isReportNode(v)) return v;
  if (v.kind === 'record') return wrapFields(v.fields, table);
  if (v.kind === 'case' && v.case != null) {
    const o = { type: v.case };
    if (v.payload) {
      if (v.payload.kind === 'record') Object.assign(o, wrapFields(v.payload.fields, table));
      else o[table.$payload || 'value'] = v.payload;
    }
    return o;
  }
  return v;
}
const fieldMap = (rec) => {
  const m = {};
  for (const f of rec.fields) if (f.name != null) m[f.name] = f.value;
  return m;
};
function exportEntityInvocation(n) {
  if (!isReportNode(n) || n.kind !== 'record') return null;
  const f = fieldMap(n);
  if (
    !isReportNode(f.entity) ||
    f.entity.kind !== 'record' ||
    !isMetaLeaf(f.startIndex) ||
    !isMetaLeaf(f.callMode)
  )
    return null;
  const ent = fieldMap(f.entity);
  if (!isMetaLeaf(ent.kind)) return null;
  const out = {
    entity: { kind: ent.kind.value, name: ent.name },
    startIndex: f.startIndex.value,
    callMode: f.callMode.value,
  };
  if (f.operation) {
    const op = f.operation;
    if (!isReportNode(op) || op.kind !== 'case' || op.case == null) return null;
    out.operation = Object.assign(
      { type: op.case },
      op.payload && op.payload.kind === 'record' ? wrapFields(op.payload.fields, null) : {}
    );
  }
  return out;
}
// The attribution of an entity, in the shape the structure code reads; `null` when the node
// does not match that path, so the detail panel shows the node itself.
function exportAttribution(a) {
  if (
    !isReportNode(a) ||
    a.kind !== 'case' ||
    a.case !== 'Entity' ||
    !a.payload ||
    a.payload.kind !== 'record'
  )
    return null;
  const f = fieldMap(a.payload);
  const invocation = exportEntityInvocation(f.invocation);
  if (!invocation) return null;
  const ancestors = [];
  if (f.ancestors) {
    if (!isReportNode(f.ancestors) || f.ancestors.kind !== 'tuple') return null;
    for (const x of f.ancestors.elements) {
      const i = exportEntityInvocation(x);
      if (!i) return null;
      ancestors.push(i);
    }
  }
  return { type: 'Entity', invocation, ancestors };
}
// Converts report entries into the envelopes that `normalize` and `buildTree` read.
function exportEntries(list) {
  return (list || [])
    .filter((r) => r && r.kind)
    .map((r) => {
      const env = {
        index: r.index,
        report: r,
        reportBody: r.body,
        reportAttribution: r.attribution,
      };
      if (r.omitted)
        env.entry = {
          type: 'Omitted',
          timestamp: r.timestamp,
          entryType: r.kind,
          size: r.omitted.size,
          reason: r.omitted.reason,
        };
      else
        env.entry = Object.assign(
          r.body && r.body.kind === 'record' ? wrapFields(r.body.fields, EXPORT_WRAPPERS) : {},
          { type: r.kind, timestamp: r.timestamp }
        );
      const attribution = r.attribution ? exportAttribution(r.attribution) : null;
      if (attribution) env.attribution = attribution;
      return env;
    });
}
function renderReportNode(key, n, open) {
  if (!isReportNode(n)) return renderJson(key, n, open);
  const ty = (t) => h('span', { class: 'ty' }, t);
  const tok = (t) => h('span', { class: 'tok', title: t }, tokText(t));
  const leaf = (...k) => h('div', { class: 'leaf' }, keyLabel(key), ...k);
  switch (n.kind) {
    case 'record':
      return treeDetails(
        h('span', null, keyLabel(key, n.typeName || null), n.role ? ty(n.role) : null),
        plural(n.fields.length, 'field'),
        (kids) =>
          n.fields.forEach((f, i) =>
            kids.append(renderReportNode(f.name != null ? f.name : '#' + i, f.value, open))
          ),
        open
      );
    case 'tuple':
      return treeDetails(
        h('span', null, keyLabel(key)),
        plural(n.elements.length, 'element'),
        (kids) => n.elements.forEach((x, i) => kids.append(renderReportNode(String(i), x, open))),
        open
      );
    case 'case': {
      const label = h(
        'span',
        null,
        keyLabel(key, n.typeName || null),
        ty(n.caseKind),
        ' ',
        n.case != null ? h('span', { class: 'b' }, n.case) : null,
        n.caseIndex != null ? [' ', h('span', { class: 'n' }, '(case ' + n.caseIndex + ')')] : null,
        n.tagToken ? [ty('tag'), ' ', tok(n.tagToken)] : null,
        n.token ? [' ', tok(n.token)] : null
      );
      if (!n.payload) return h('div', { class: 'leaf' }, label);
      return treeDetails(
        label,
        null,
        (kids) => kids.append(renderReportNode('payload', n.payload, open)),
        open
      );
    }
    case 'list':
    case 'map': {
      const items = n.elements || n.entries;
      const label = h(
        'span',
        null,
        keyLabel(key),
        ty(n.kind + (n.length != null ? ' · ' + plural(n.length, 'item') : '')),
        ' ',
        tok(n.token)
      );
      if (!items) return h('div', { class: 'leaf' }, label);
      return treeDetails(
        label,
        null,
        (kids) => {
          if (n.elements)
            n.elements.forEach((x, i) => kids.append(renderReportNode(String(i), x, open)));
          else
            n.entries.forEach((x, i) =>
              kids.append(
                renderReportNode('key ' + i, x.key, open),
                renderReportNode('value ' + i, x.value, open)
              )
            );
        },
        open && items.length <= 30
      );
    }
    case 'bytes':
      return leaf(
        ty('bytes' + (n.length != null ? ' · ' + fmtBytes(n.length) : '')),
        ' ',
        tok(n.token)
      );
    case 'scalar':
      return leaf(
        ty(n.scalarKind),
        ' ',
        n.value !== undefined
          ? h('span', { class: n.scalarKind === 'bool' ? 'b' : 'n' }, String(n.value))
          : tok(n.token)
      );
    case 'quantity':
      return leaf(
        ty('quantity'),
        ' ',
        n.mantissa != null
          ? h('span', { class: 'n' }, `${n.mantissa} scale ${n.scale != null ? n.scale : '?'}`)
          : tok(n.token),
        n.unit ? ' ' + n.unit : null,
        n.unitToken ? [' ', tok(n.unitToken)] : null
      );
    case 'str':
      return leaf(
        ty('str'),
        ' ',
        n.value != null ? h('span', { class: 's' }, JSON.stringify(n.value)) : tok(n.token)
      );
    case 'agent':
      return leaf(ty('agent'), ' ', h('span', { class: 'cap' }, agentLabel(n)));
    case 'redacted':
      return leaf(h('span', { class: 'secret' }, 'redacted · ' + n.reason));
    case 'typeDescription':
      return leaf(ty('type'), ' ', h('span', null, typeDescText(n.description)));
    case 'text':
    case 'timestamp':
      return leaf(h('span', { class: 's' }, String(n.value)));
    case 'flag':
      return leaf(h('span', { class: 'b' }, String(n.value)));
    case 'number': {
      const el = leaf(h('span', { class: 'n' }, String(n.value)));
      if (
        key &&
        /(Index|^retryFrom$|^start$|^end$|^confirmedUpTo$|^sendingUpTo$|^lastBatchStart$|^observationalOwner$)/.test(
          key
        ) &&
        n.value > 0
      )
        el.append(' ', indexLink(n.value));
      return el;
    }
    default:
      return leaf(ty(n.kind));
  }
}

function isTyped(v) {
  return (
    v &&
    typeof v === 'object' &&
    !Array.isArray(v) &&
    v.graph &&
    typeof v.graph === 'object' &&
    'root' in v.graph &&
    'value' in v &&
    Object.keys(v).length === 2
  );
}

function decodeTyped(tsv) {
  const graph = tsv.graph || {};
  const defs = new Map(
    (graph.defs || []).map((d) => [d.id && d.id.value !== undefined ? d.id.value : d.id, d])
  );
  const resolve = (ty, seen) => {
    let name = null;
    let n = 0;
    while (ty && ty.kind === 'ref' && n++ < 32) {
      const id = ty.value && ty.value.id;
      const key = id && id.value !== undefined ? id.value : id;
      const def = defs.get(key);
      if (!def) return [ty, name || shortTypeId(key)];
      name = def.name || name || shortTypeId(key);
      ty = def.body;
    }
    return [ty, name];
  };
  const node = (ty0, val, depth) => {
    if (depth > 200) return { t: 'prim', k: 'error', v: '<too deep>' };
    const [ty, tname] = resolve(ty0);
    const tk = ty ? ty.kind : null;
    const tv = (ty && ty.value) || {};
    const vk = val ? val.kind : null;
    const vv = val ? val.value : undefined;
    const withName = (n) => {
      if (tname) n.name = tname;
      return n;
    };
    switch (vk) {
      case 'bool':
        return { t: 'prim', k: 'bool', v: vv };
      case 's8':
      case 's16':
      case 's32':
      case 's64':
      case 'u8':
      case 'u16':
      case 'u32':
      case 'u64':
      case 'f32':
      case 'f64':
        return { t: 'prim', k: 'num', v: vv, ty: vk };
      case 'char':
      case 'string':
        return { t: 'prim', k: 'str', v: vv, ty: vk };
      case 'uuid':
        return { t: 'prim', k: 'str', v: vv, ty: 'uuid' };
      case 'path':
        return { t: 'prim', k: 'str', v: vv.path, ty: 'path' };
      case 'url':
        return { t: 'prim', k: 'str', v: vv.url, ty: 'url' };
      case 'datetime':
        return { t: 'prim', k: 'str', v: vv.value, ty: 'datetime' };
      case 'duration':
        return {
          t: 'prim',
          k: 'num',
          v: vv.nanoseconds,
          ty: 'duration',
          disp: fmtDur(vv.nanoseconds / 1e6),
        };
      case 'quantity':
        return {
          t: 'prim',
          k: 'num',
          v: vv.mantissa * Math.pow(10, -vv.scale),
          ty: 'quantity',
          disp: `${vv.mantissa * Math.pow(10, -vv.scale)} ${vv.unit}`,
        };
      case 'text':
        return {
          t: 'prim',
          k: 'str',
          v: vv.text,
          ty: 'text' + (vv.language ? ' ' + vv.language : ''),
        };
      case 'binary':
        return { t: 'binary', bytes: vv.bytes || [], mime: vv.mimeType || null };
      case 'record': {
        const fields = (tk === 'record' && tv.fields) || [];
        return withName({
          t: 'record',
          fields: (vv.fields || []).map((f, i) => ({
            name: fields[i] ? fields[i].name : String(i),
            node: node(fields[i] && fields[i].body, f, depth + 1),
          })),
        });
      }
      case 'variant': {
        const cases = (tk === 'variant' && tv.cases) || [];
        const c = cases[vv.case];
        return withName({
          t: 'variant',
          case: c ? c.name : 'case ' + vv.case,
          payload: vv.payload != null ? node(c && c.payload, vv.payload, depth + 1) : null,
        });
      }
      case 'enum': {
        const cases = (tk === 'enum' && tv.cases) || [];
        return withName({
          t: 'enum',
          case: cases[vv.case] != null ? cases[vv.case] : 'case ' + vv.case,
        });
      }
      case 'flags': {
        const flags = (tk === 'flags' && tv.flags) || [];
        return withName({
          t: 'flags',
          set: (vv.bits || [])
            .map((b, i) => (b ? (flags[i] != null ? flags[i] : 'flag ' + i) : null))
            .filter((x) => x !== null),
        });
      }
      case 'tuple': {
        const els = (tk === 'tuple' && tv.elements) || [];
        return withName({
          t: 'tuple',
          items: (vv.elements || []).map((e, i) => node(els[i], e, depth + 1)),
        });
      }
      case 'list':
      case 'fixed-list': {
        const el = tv.element;
        return withName({
          t: 'list',
          items: (vv.elements || []).map((e) => node(el, e, depth + 1)),
        });
      }
      case 'map':
        return withName({
          t: 'map',
          entries: (vv.entries || []).map(([k, v]) => [
            node(tv.key, k, depth + 1),
            node(tv.value, v, depth + 1),
          ]),
        });
      case 'option':
        return withName({
          t: 'option',
          inner: vv.inner != null ? node(tv.inner, vv.inner, depth + 1) : null,
        });
      case 'result': {
        const spec = tv.spec || {};
        const ok = vv.tag === 'ok';
        return withName({
          t: 'result',
          ok,
          inner: vv.value != null ? node(ok ? spec.ok : spec.err, vv.value, depth + 1) : null,
        });
      }
      case 'union': {
        const br = ((tv.spec || {}).branches || []).find((b) => b.tag === vv.tag);
        return withName({ t: 'union', tag: vv.tag, body: node(br && br.body, vv.body, depth + 1) });
      }
      case 'secret':
        return { t: 'cap', k: 'secret', meta: vv };
      case 'quota-token':
        return { t: 'cap', k: 'quota token', meta: vv };
      case 'permission-card':
        return { t: 'cap', k: 'permission card', meta: vv };
      default:
        return { t: 'raw', v: val };
    }
  };
  return node(graph.root, tsv.value, 0);
}
// Plain JSON projection of a decoded node (field/case names resolved).
function nodeToJson(n) {
  switch (n.t) {
    case 'prim':
      return n.v;
    case 'binary':
      return { bytes: n.bytes.length + ' bytes', mimeType: n.mime, base64: bytesToBase64(n.bytes) };
    case 'record': {
      const o = {};
      for (const f of n.fields) o[f.name] = nodeToJson(f.node);
      return o;
    }
    case 'variant':
      return n.payload ? { [n.case]: nodeToJson(n.payload) } : n.case;
    case 'enum':
      return n.case;
    case 'flags':
      return n.set;
    case 'tuple':
    case 'list':
      return n.items.map(nodeToJson);
    case 'map': {
      const o = {};
      for (const [k, v] of n.entries) {
        const kj = nodeToJson(k);
        o[typeof kj === 'string' ? kj : JSON.stringify(kj)] = nodeToJson(v);
      }
      return o;
    }
    case 'option':
      return n.inner ? nodeToJson(n.inner) : null;
    case 'result':
      return n.ok
        ? { ok: n.inner ? nodeToJson(n.inner) : null }
        : { err: n.inner ? nodeToJson(n.inner) : null };
    case 'union':
      return n.body ? nodeToJson(n.body) : n.tag;
    case 'cap':
      return { ['<' + n.k + '>']: n.meta };
    default:
      return n.v;
  }
}
// Compact single-line rendering used in summaries.
function nodeToText(n, budget) {
  budget = budget || 160;
  const s = (() => {
    switch (n.t) {
      case 'prim':
        return n.disp != null ? n.disp : n.k === 'str' ? JSON.stringify(n.v) : String(n.v);
      case 'binary':
        return `<${fmtBytes(n.bytes.length)}${n.mime ? ' ' + n.mime : ''}>`;
      case 'record':
        return '{' + n.fields.map((f) => f.name + ': ' + nodeToText(f.node, 40)).join(', ') + '}';
      case 'variant':
        return n.case + (n.payload ? '(' + nodeToText(n.payload, 60) + ')' : '');
      case 'enum':
        return n.case;
      case 'flags':
        return '{' + n.set.join(', ') + '}';
      case 'tuple':
        return '(' + n.items.map((i) => nodeToText(i, 40)).join(', ') + ')';
      case 'list':
        return (
          '[' +
          n.items
            .slice(0, 8)
            .map((i) => nodeToText(i, 40))
            .join(', ') +
          (n.items.length > 8 ? `, … ${n.items.length} items` : '') +
          ']'
        );
      case 'map':
        return (
          '{' +
          n.entries
            .slice(0, 6)
            .map(([k, v]) => nodeToText(k, 30) + ' → ' + nodeToText(v, 30))
            .join(', ') +
          (n.entries.length > 6 ? ', …' : '') +
          '}'
        );
      case 'option':
        return n.inner ? 'some(' + nodeToText(n.inner, 60) + ')' : 'none';
      case 'result':
        return (n.ok ? 'ok' : 'err') + (n.inner ? '(' + nodeToText(n.inner, 60) + ')' : '');
      case 'union':
        return nodeToText(n.body, 60);
      case 'cap':
        return (
          '<' +
          n.k +
          (n.meta && n.meta.configKey ? ' ' + [].concat(n.meta.configKey).join('.') : '') +
          '>'
        );
      default:
        return JSON.stringify(n.v);
    }
  })();
  return trunc(s, budget);
}
// Type ids are dotted paths; the last segment is enough as a display name.
const shortTypeId = (id) => String(id).split('.').pop();
function bytesToBase64(bytes) {
  let s = '';
  for (let i = 0; i < bytes.length; i += 0x8000)
    s += String.fromCharCode.apply(null, bytes.slice(i, i + 0x8000));
  return btoa(s);
}
function bytesToText(bytes) {
  try {
    return new TextDecoder('utf-8', { fatal: true }).decode(Uint8Array.from(bytes));
  } catch (e) {
    return null;
  }
}
function hexDump(bytes, limit) {
  const out = [];
  const n = Math.min(bytes.length, limit);
  for (let i = 0; i < n; i += 16) {
    const chunk = bytes.slice(i, i + 16);
    const hex = chunk
      .map((b) => pad(b.toString(16), 2))
      .join(' ')
      .padEnd(47);
    const asc = chunk.map((b) => (b >= 32 && b < 127 ? String.fromCharCode(b) : '.')).join('');
    out.push(pad(i.toString(16), 8) + '  ' + hex + '  |' + asc + '|');
  }
  if (bytes.length > n) out.push(`… ${bytes.length - n} more bytes`);
  return out.join('\n');
}
function looksLikeBytes(a) {
  return (
    Array.isArray(a) &&
    a.length > 0 &&
    a.length < 5e6 &&
    a.every((x) => Number.isInteger(x) && x >= 0 && x <= 255)
  );
}

// ---------------------------------------------------------------------------
// Rendering of decoded payloads and generic JSON as foldable trees.
// ---------------------------------------------------------------------------
function treeDetails(label, countText, kidsFn, open) {
  const d = h(
    'details',
    open ? { open: '' } : null,
    h('summary', null, label, countText ? h('span', { class: 'ty' }, countText) : null)
  );
  let built = false;
  const build = () => {
    if (built) return;
    built = true;
    const kids = h('div', { class: 'kids' });
    kidsFn(kids);
    d.append(kids);
  };
  if (open) build();
  else d.addEventListener('toggle', () => d.open && build());
  return d;
}
function primSpan(n) {
  if (n.k === 'str') return h('span', { class: 's' }, JSON.stringify(n.v));
  if (n.k === 'bool') return h('span', { class: 'b' }, String(n.v));
  if (n.k === 'num') return h('span', { class: 'n' }, n.disp != null ? n.disp : String(n.v));
  return h('span', null, String(n.v));
}
function keyLabel(key, tyName) {
  return [
    key != null ? h('span', { class: 'key' }, key + ': ') : null,
    tyName ? h('span', { class: 'ty' }, tyName) : null,
  ];
}
function renderNode(key, n, open) {
  const lbl = (extra) => h('span', null, keyLabel(key, n.name), extra);
  const list = (items, kids) => {
    const LIMIT = 100;
    let shown = 0;
    const more = () => {
      const end = Math.min(items.length, shown + LIMIT);
      for (; shown < end; shown++) kids.append(items[shown]());
      if (shown < items.length)
        kids.append(
          h(
            'div',
            {
              class: 'more',
              onclick: (ev) => {
                ev.target.remove();
                more();
              },
            },
            `… show more (${items.length - shown} remaining)`
          )
        );
    };
    more();
  };
  switch (n.t) {
    case 'prim':
      return h(
        'div',
        { class: 'leaf' },
        keyLabel(key, n.name),
        primSpan(n),
        n.ty && n.ty !== 'string' ? h('span', { class: 'ty' }, n.ty) : null
      );
    case 'binary':
      return binaryWidget(key, n.bytes, n.mime);
    case 'record':
      return treeDetails(
        lbl(h('span', { class: 'ty' }, 'record · ' + plural(n.fields.length, 'field'))),
        null,
        (kids) =>
          list(
            n.fields.map((f) => () => renderNode(f.name, f.node, open)),
            kids
          ),
        open
      );
    case 'variant':
      return n.payload
        ? treeDetails(
            lbl(h('span', { class: 'b' }, n.case)),
            'variant',
            (kids) => kids.append(renderNode(null, n.payload, open)),
            open
          )
        : h(
            'div',
            { class: 'leaf' },
            lbl(h('span', { class: 'b' }, n.case)),
            h('span', { class: 'ty' }, 'variant')
          );
    case 'enum':
      return h(
        'div',
        { class: 'leaf' },
        lbl(h('span', { class: 'b' }, n.case)),
        h('span', { class: 'ty' }, 'enum')
      );
    case 'flags':
      return h(
        'div',
        { class: 'leaf' },
        lbl(h('span', { class: 'b' }, '{' + n.set.join(', ') + '}')),
        h('span', { class: 'ty' }, 'flags')
      );
    case 'tuple':
    case 'list':
      return treeDetails(
        lbl(h('span', { class: 'ty' }, n.t + ' · ' + plural(n.items.length, 'item'))),
        null,
        (kids) =>
          list(
            n.items.map((it, i) => () => renderNode(String(i), it, open)),
            kids
          ),
        open && n.items.length <= 50
      );
    case 'map':
      return treeDetails(
        lbl(
          h(
            'span',
            { class: 'ty' },
            'map · ' + plural(n.entries.length, 'entry').replace('entrys', 'entries')
          )
        ),
        null,
        (kids) =>
          list(
            n.entries.map(
              ([k, v]) =>
                () =>
                  renderNode(nodeToText(k, 60), v, open)
            ),
            kids
          ),
        open && n.entries.length <= 50
      );
    case 'option':
      return n.inner
        ? renderNode(key, n.inner, open)
        : h('div', { class: 'leaf' }, lbl(h('span', { class: 'nul' }, 'none')));
    case 'result':
      return n.inner
        ? treeDetails(
            lbl(h('span', { class: n.ok ? 'ok b' : 'err' }, n.ok ? 'ok' : 'err')),
            'result',
            (kids) => kids.append(renderNode(null, n.inner, open)),
            open
          )
        : h(
            'div',
            { class: 'leaf' },
            lbl(h('span', { class: n.ok ? 'b' : 'err' }, n.ok ? 'ok' : 'err'))
          );
    case 'union':
      return renderNode(key, n.body, open);
    case 'cap':
      return h(
        'div',
        { class: 'leaf' },
        keyLabel(key, null),
        h('span', { class: 'secret' }, n.k),
        ' ',
        h(
          'span',
          { class: 'cap' },
          Object.entries(n.meta || {})
            .map(([k, v]) => `${k}=${Array.isArray(v) ? v.join('.') : v}`)
            .join(' ')
        )
      );
    default:
      return renderJson(key, n.v, open);
  }
}
function binaryWidget(key, bytes, mime) {
  const text = bytes.length <= 1048576 ? bytesToText(bytes) : null;
  let json = null;
  if (text) {
    try {
      json = JSON.parse(text);
    } catch (e) {}
  }
  const body = h('div');
  const tabs = h('div', { class: 'tabs', style: 'display:inline-flex;gap:3px' });
  const views = {
    preview: () =>
      json !== null
        ? h('pre', null, JSON.stringify(json, null, 2))
        : text !== null
          ? h('pre', null, text)
          : h('div', { class: 'hex' }, hexDump(bytes, 4096)),
    hex: () => h('div', { class: 'hex' }, hexDump(bytes, 8192)),
    base64: () => h('pre', null, bytesToBase64(bytes)),
  };
  const show = (name) => {
    body.replaceChildren(views[name]());
    for (const b of tabs.children) b.classList.toggle('active', b.dataset.v === name);
  };
  for (const name of Object.keys(views))
    tabs.append(
      h(
        'button',
        {
          class: 'copy',
          'data-v': name,
          onclick: (ev) => {
            ev.preventDefault();
            show(name);
          },
        },
        name
      )
    );
  const dl = h(
    'button',
    {
      class: 'copy',
      onclick: (ev) => {
        ev.preventDefault();
        const blob = new Blob([Uint8Array.from(bytes)], {
          type: mime || 'application/octet-stream',
        });
        const a = h('a', {
          href: URL.createObjectURL(blob),
          download: (key || 'payload') + '.bin',
        });
        a.click();
      },
    },
    'download'
  );
  const d = treeDetails(
    h(
      'span',
      null,
      keyLabel(key, null),
      h(
        'span',
        { class: 'ty' },
        `binary · ${fmtBytes(bytes.length)}${mime ? ' · ' + mime : ''}${json !== null ? ' · JSON' : text !== null ? ' · UTF-8' : ''}`
      )
    ),
    null,
    (kids) => {
      kids.append(h('div', { style: 'margin:3px 0' }, tabs, ' ', dl), body);
      show('preview');
    },
    false
  );
  return d;
}
// Generic JSON renderer for the parts of entries that are not typed payloads.
function renderJson(key, v, open) {
  if (isReportNode(v)) return renderReportNode(key, v, open);
  if (isTyped(v)) return renderTypedSection(key, v, open);
  if (v === null || v === undefined)
    return h('div', { class: 'leaf' }, keyLabel(key), h('span', { class: 'nul' }, 'null'));
  if (typeof v === 'string') {
    if (/^\s*[\[{]/.test(v) && v.length > 2) {
      try {
        const j = JSON.parse(v);
        return treeDetails(
          h('span', null, keyLabel(key), h('span', { class: 'ty' }, 'string · embedded JSON')),
          null,
          (kids) => kids.append(renderJson(null, j, true)),
          false
        );
      } catch (e) {}
    }
    if (v.includes('\n') || v.length > 200)
      return h(
        'div',
        { class: 'leaf' },
        keyLabel(key),
        h('span', { class: 'ty' }, plural(v.split('\n').length, 'line')),
        h('pre', { class: 'strblock' }, v)
      );
    return h('div', { class: 'leaf' }, keyLabel(key), h('span', { class: 's' }, JSON.stringify(v)));
  }
  if (typeof v === 'number' || typeof v === 'bigint') {
    const el = h('div', { class: 'leaf' }, keyLabel(key), h('span', { class: 'n' }, String(v)));
    if (
      key &&
      /(Index|^retryFrom$|^start$|^end$|^confirmedUpTo$|^sendingUpTo$|^lastBatchStart$|^observationalOwner$)/.test(
        key
      ) &&
      v > 0
    )
      el.append(' ', indexLink(v));
    return el;
  }
  if (typeof v === 'boolean')
    return h('div', { class: 'leaf' }, keyLabel(key), h('span', { class: 'b' }, String(v)));
  if (Array.isArray(v)) {
    if (looksLikeBytes(v) && key && /data|payload|bytes|hash/i.test(key))
      return binaryWidget(key, v, null);
    return treeDetails(
      h('span', null, keyLabel(key), h('span', { class: 'ty' }, plural(v.length, 'item'))),
      null,
      (kids) => {
        const LIMIT = 200;
        v.slice(0, LIMIT).forEach((x, i) => kids.append(renderJson(String(i), x, open)));
        if (v.length > LIMIT)
          kids.append(h('div', { class: 'more' }, `… ${v.length - LIMIT} more`));
      },
      open && v.length <= 30
    );
  }
  const keys = Object.keys(v).filter((k) => k !== 'type');
  return treeDetails(
    h(
      'span',
      null,
      keyLabel(key),
      v.type ? h('span', { class: 'b' }, v.type) : null,
      h('span', { class: 'ty' }, plural(keys.length, 'field'))
    ),
    null,
    (kids) => {
      for (const k of keys) kids.append(renderJson(k, v[k], open));
    },
    open
  );
}
// A typed payload: tabs to switch between the decoded tree, named JSON and the raw schema value.
function renderTypedSection(key, tsv, open) {
  let decoded = null;
  const dec = () => decoded || (decoded = decodeTyped(tsv));
  const body = h('div');
  const tabs = h('span', { class: 'tabs', style: 'display:inline-flex;gap:3px;margin-left:8px' });
  const views = {
    tree: () => renderNode(null, dec(), true),
    json: () => h('pre', null, JSON.stringify(nodeToJson(dec()), null, 2)),
    raw: () => renderJson(null, { value: tsv.value, graph: tsv.graph }, false),
  };
  const show = (name) => {
    body.replaceChildren(views[name]());
    for (const b of tabs.children) b.classList.toggle('active', b.dataset.v === name);
  };
  for (const name of Object.keys(views))
    tabs.append(
      h(
        'button',
        {
          class: 'copy',
          'data-v': name,
          onclick: (ev) => {
            ev.preventDefault();
            ev.stopPropagation();
            show(name);
          },
        },
        name
      )
    );
  tabs.append(
    h(
      'button',
      {
        class: 'copy',
        onclick: (ev) => {
          ev.preventDefault();
          ev.stopPropagation();
          copyText(JSON.stringify(nodeToJson(dec()), null, 2));
        },
      },
      'copy'
    )
  );
  const d = treeDetails(
    h(
      'span',
      null,
      keyLabel(key),
      h('span', { class: 'ty' }, 'typed value'),
      ' ',
      h('span', { class: 'val' }, trunc(nodeToText(dec(), 120), 120)),
      tabs
    ),
    null,
    (kids) => {
      kids.append(body);
      show('tree');
    },
    open
  );
  return d;
}
function copyText(t) {
  if (navigator.clipboard)
    navigator.clipboard.writeText(t).then(
      () => toast('Copied'),
      () => toast('Copy failed')
    );
  else toast('Clipboard unavailable');
}
