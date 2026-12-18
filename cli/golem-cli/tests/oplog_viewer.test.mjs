// Run with: node --test cli/golem-cli/tests/oplog_viewer.test.mjs
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { runInNewContext } from 'node:vm';

// Use the Rust embedding list so these tests evaluate the sources the offline page ships.
// Startup belongs to the HTML shell; evaluating the sources needs no DOM or network.
const source = new URL('../src/model/agent/', import.meta.url);
const rust = readFileSync(new URL('oplog_html.rs', source), 'utf8');
const assets = rust.match(/const VIEWER_SCRIPTS: &[\s\S]*?= &\[([\s\S]*?)\];/)[1];
const script = [...assets.matchAll(/include_str!\("([^"]+)"\)/g)]
  .map(([, path]) => readFileSync(new URL(path, source), 'utf8'))
  .join('\n');
function viewer(exportMode = false, context = {}) {
  const model = runInNewContext(
    script +
      '\n({ normalize, parseDump, exportEntries, buildRelationships, buildTree, traceOutcome, kindInfo, isHint, buildGraph, graphChips, renderExportBanner, renderNodeEl, shownAgent, initExport, setExport: v => EXPORT = v, setGraph: g => GRAPH = g, graph: () => GRAPH })',
    context
  );
  model.setExport(exportMode);
  return model;
}
const timestamp = (ms) => new Date(Date.UTC(2026, 0, 1) + ms).toISOString();
const entry = (index, type, ms, fields = {}) => ({
  index,
  entry: { type, timestamp: timestamp(ms), ...fields },
});
const invocation = (index, id, ms) =>
  entry(index, 'AgentInvocationStarted', ms, {
    invocationId: id,
    invocation: {
      type: 'AgentMethodInvocation',
      invocationId: id,
      methodName: id,
      traceId: `trace-${id}`,
    },
  });
const call = (index, anchor, ms, fields = {}) =>
  entry(index, 'Start', ms, {
    functionName: `call-${index}`,
    invocationId: { anchor, ordinal: 1 },
    ...fields,
  });
const span = (id, ms, fields = {}) => ({
  traceId: 'trace-a',
  spanId: id,
  startedAt: timestamp(ms),
  ...fields,
});
const build = (entries) => {
  const v = viewer();
  const normalized = v.normalize({ entries });
  const model = v.buildRelationships(normalized);
  model.tree = v.buildTree(normalized, model);
  return model;
};

test('JSON import accepts the CLI stream, a JSON array, a single entry and a viewer document', () => {
  const v = viewer();
  const entries = [entry(3, 'Suspend', 0), entry(9, 'Resumed', 50)];
  for (const text of [
    JSON.stringify(entries),
    entries.map((e) => JSON.stringify(e)).join('\n'),
    JSON.stringify({ entries }),
  ]) {
    const loaded = v.normalize(v.parseDump(text));
    assert.equal(loaded.length, 2);
    assert.equal(loaded[0].index, 3);
    assert.equal(loaded[1].type, 'Resumed');
  }
  assert.equal(v.normalize(v.parseDump(JSON.stringify(entries[1])))[0].index, 9);
  assert.equal(v.kindInfo('AgentInvocationFailed')[1], 'invocation');
  assert.equal(v.kindInfo('AgentInvocationReturned')[1], 'invocation');
  assert.equal(v.isHint('AgentInvocationReturned'), true);
  assert.equal(v.isHint('AgentInvocationFailed'), false);
});

test('overlapping invocations keep their own result and settlement, including nested anchors', () => {
  const model = build([
    invocation(1, 'a', 0),
    call(2, 1, 10),
    invocation(3, 'b', 20),
    call(4, 3, 30),
    call(5, 2, 40),
    entry(6, 'AgentInvocationReturned', 45, { invocationId: 'a' }),
    entry(7, 'AgentInvocationFinished', 50, { invocationId: 'b' }),
    entry(8, 'AgentInvocationFailed', 60, {
      invocationId: 'a',
      startIndex: 1,
      error: 'bad input',
    }),
    invocation(9, 'c', 70),
    entry(10, 'AgentInvocationSettled', 90, { invocationId: 'a' }),
  ]);
  const [a, b] = model.invocations;
  assert.equal(model.calls[0].owner, a);
  assert.equal(model.calls[1].owner, b);
  assert.equal(model.calls[2].owner, a);
  assert.equal(a.returned.index, 6);
  assert.equal(a.result.index, 8);
  assert.equal(a.settled.index, 10);
  assert.equal(a.end, Date.parse(timestamp(90)));
  assert.equal(b.result.index, 7);
  assert.equal(b.end, null);
  assert.match(viewer().traceOutcome(b), /execution end unknown/);
  const tree = model.tree.nodeOf;
  assert.equal(tree.get(2).parent, tree.get(1));
  assert.equal(tree.get(4).parent, tree.get(3));
  assert.equal(tree.get(5).parent, tree.get(1));
  assert.equal(tree.get(1).result.index, 8);
  assert.equal(tree.get(1).end.index, 10);
  assert.equal(tree.get(3).result.index, 7);
  assert.equal(tree.get(3).end, null);
});

test('streamed results end execution, while scalar results still await settlement', () => {
  const records = [
    invocation(1, 'stream', 0),
    entry(2, 'AgentInvocationReturned', 5, { invocationId: 'stream' }),
    invocation(3, 'scalar', 7),
    entry(4, 'AgentInvocationFinished', 20, { invocationId: 'scalar' }),
    entry(5, 'AgentInvocationFinished', 50, { invocationId: 'stream' }),
  ];
  const model = build(records);
  const [stream, scalar] = model.invocations;
  assert.equal(stream.returned.index, 2);
  assert.equal(stream.result.index, 5);
  assert.equal(stream.end - stream.start, 50);
  assert.equal(stream.settled, null);
  assert.equal(model.tree.nodeOf.get(1).end.index, 5);
  assert.match(viewer().traceOutcome(stream), /execution ended/);
  assert.equal(scalar.end, null);
  assert.equal(model.tree.nodeOf.get(3).end, null);
  assert.match(viewer().traceOutcome(scalar), /execution end unknown/);
  assert.equal(build(records.slice(0, -1)).invocations[0].end, null);
});

test('failed constructors end execution, while successful constructors await settlement', () => {
  for (const terminal of ['AgentInvocationFailed', 'AgentInvocationFinished']) {
    const records = [
      entry(1, 'AgentInvocationStarted', 410, {
        invocationId: 'constructor',
        invocation: { type: 'AgentInitialization' },
      }),
      entry(2, terminal, 435, { invocationId: 'constructor', startIndex: 1 }),
    ];
    const model = build(records);
    const n = model.invocations[0];
    assert.equal(n.result.index, 2);
    if (terminal === 'AgentInvocationFailed') {
      assert.equal(n.end - n.start, 25);
      assert.equal(model.tree.nodeOf.get(1).end.index, 2);
      assert.doesNotMatch(viewer().traceOutcome(n), /end unknown/);
    } else {
      assert.equal(n.end, null);
      assert.equal(model.tree.nodeOf.get(1).end, null);
      assert.match(viewer().traceOutcome(n), /end unknown/);
      const settled = build([
        ...records,
        entry(3, 'AgentInvocationSettled', 470, { invocationId: 'constructor' }),
      ]);
      assert.equal(settled.invocations[0].end - settled.invocations[0].start, 60);
      assert.equal(settled.tree.nodeOf.get(1).end.index, 3);
    }
  }
});

test('administrative and processor results join by the recorded start ID and end execution', () => {
  for (const type of [
    'LoadSnapshot',
    'SaveSnapshot',
    'ManualUpdate',
    'ProcessOplogEntries',
    'ExternalTool',
  ]) {
    for (const terminal of ['AgentInvocationFinished', 'AgentInvocationFailed']) {
      const model = build([
        entry(4, 'AgentInvocationStarted', 3, { invocationId: 'admin', invocation: { type } }),
        invocation(5, 'unrelated', 10),
        entry(6, terminal, 53, { invocationId: 'admin', startIndex: 4 }),
      ]);
      const n = model.invocations[0];
      assert.equal(model.invocations[1].result, null);
      assert.equal(n.result.index, 6);
      assert.equal(n.end - n.start, 50);
      assert.equal(model.tree.nodeOf.get(4).result.index, 6);
      assert.equal(model.tree.nodeOf.get(4).end.index, 6);
      assert.equal(model.eventOf.get(6).node, n);
    }
  }
});

test('observational ownership does not replace durable parentage or invent missing owners', () => {
  const model = build([
    invocation(1, 'a', 0),
    call(2, 1, 10),
    call(3, 1, 20),
    entry(4, 'Start', 30, { functionName: 'observed', observationalOwner: 2 }),
    entry(5, 'Start', 40, {
      functionName: 'observed entity call',
      observationalOwner: 2,
      parentStartIndex: 3,
    }),
    entry(6, 'Start', 50, {
      functionName: 'owner missing',
      observationalOwner: 99,
      parentStartIndex: 3,
    }),
    entry(7, 'End', 60, { startIndex: 4 }),
  ]);
  assert.equal(model.byIndex.get(4).owner, model.invocations[0]);
  assert.equal(model.byIndex.get(5).owner, model.invocations[0]);
  assert.equal(model.byIndex.get(5).parent, model.byIndex.get(3));
  assert.equal(model.byIndex.get(6).owner, null);
  assert.equal(model.eventOf.get(7).owner, model.invocations[0]);
  assert.equal(model.tree.nodeOf.get(4).parent, model.tree.nodeOf.get(1));
});

test('a resource span can outlive its durable call and uses explicit span timestamps', () => {
  const model = build([
    invocation(1, 'a', 0),
    call(2, 1, 20, { spanStarted: span('resource', 10) }),
    entry(3, 'End', 40, { startIndex: 2 }),
    entry(4, 'SpanClosed', 100, {
      resourceStartIndex: 2,
      spanFinished: { spanId: 'resource', finishedAt: timestamp(90), outcome: 'completed' },
    }),
  ]);
  const n = model.calls[0];
  assert.equal(n.callEnd.ts - n.e.ts, 20);
  assert.equal(n.end - n.start, 80);
  assert.equal(n.finished.index, 4);
  assert.equal(n.outcome, 'completed');
});

test('outcomes are recorded facts and retries do not create additional executions', () => {
  for (const outcome of ['completed', 'failed', 'cancelled', 'abandoned', 'denied']) {
    const model = build([
      invocation(1, 'a', 0),
      call(2, 1, 10, {
        spanStarted: span('s', 10),
        ...(outcome === 'denied' ? { denial: 'policy' } : {}),
      }),
      entry(3, 'Error', 15, { invocationId: 'a', retryFrom: 1, retryingStartIndex: 2 }),
      entry(4, 'Error', 20, { invocationId: 'a', retryFrom: 1, retryingStartIndex: 99 }),
      entry(5, outcome === 'cancelled' ? 'Cancelled' : 'End', 40, {
        startIndex: 2,
        spanFinished: { spanId: 's', finishedAt: timestamp(35), outcome },
      }),
    ]);
    assert.equal(model.invocations.length, 1);
    assert.equal(model.calls.length, 1);
    assert.equal(model.calls[0].outcome, outcome);
    assert.equal(model.invocations[0].result, null);
    assert.equal(model.eventOf.get(3).node, model.calls[0]);
    assert.equal(model.eventOf.get(4).node, model.invocations[0]);
    assert.deepEqual(
      Array.from(model.calls[0].events, (e) => e.index),
      [3, 5]
    );
  }
});

test('partial and filtered windows never borrow an unrelated invocation or fabricate an end', () => {
  const model = build([
    invocation(10, 'b', 0),
    call(12, 2, 10, { spanStarted: span('s', 10) }),
    call(13, 14, 20),
    call(14, 13, 30),
    entry(15, 'End', 40, { startIndex: 99 }),
    entry(16, 'Log', 45, { level: 'Info', message: 'unowned' }),
    entry(17, 'AgentInvocationFinished', 50, { invocationId: 'b' }),
    entry(18, 'SpanClosed', 60, {
      resourceStartIndex: 99,
      spanFinished: { spanId: 's', finishedAt: timestamp(60), outcome: 'completed' },
    }),
  ]);
  for (const n of model.calls) {
    assert.equal(n.owner, null);
    assert.equal(n.end, null);
  }
  assert.equal(model.invocations[0].end, null);
  assert.equal(model.events.find((x) => x.e.index === 16).owner, null);
});

test('failures use their physical invocation start rather than another start with the same ID', () => {
  const model = build([
    invocation(1, 'same', 0),
    entry(8, 'AgentInvocationFailed', 10, {
      invocationId: 'same',
      startIndex: 7,
      error: 'start missing',
    }),
    invocation(9, 'same', 20),
    entry(10, 'AgentInvocationFailed', 30, {
      invocationId: 'same',
      startIndex: 1,
      error: 'first start',
    }),
    entry(11, 'AgentInvocationFailed', 40, {
      invocationId: 'other',
      startIndex: 9,
      error: 'wrong ID',
    }),
  ]);
  assert.equal(model.eventOf.get(8).owner, null);
  assert.equal(model.eventOf.get(10).owner, model.invocations[0]);
  assert.equal(model.invocations[0].result.index, 10);
  assert.equal(model.invocations[1].result, null);
  assert.equal(model.eventOf.get(11).owner, null);
});

test('span parentage and logs use trace IDs, while missing log context stays unresolved', () => {
  const model = build([
    invocation(1, 'a', 0),
    call(2, 1, 10, { spanStarted: span('parent', 10) }),
    call(3, 1, 20, { spanStarted: span('child', 20, { parentSpanId: 'parent' }) }),
    invocation(4, 'b', 30),
    call(5, 4, 40, { spanStarted: span('child', 40, { traceId: 'trace-b' }) }),
    entry(6, 'Log', 50, {
      message: 'a log after b started',
      traceContext: { traceId: 'trace-a', spanId: 'child' },
    }),
    entry(7, 'Log', 60, {
      message: 'not enough information',
      traceContext: { traceId: 'missing', spanId: 'child' },
    }),
  ]);
  assert.equal(model.calls[1].parent, model.calls[0]);
  assert.equal(model.events.find((x) => x.e.index === 6).node, model.calls[1]);
  assert.equal(model.events.find((x) => x.e.index === 6).owner, model.invocations[0]);
  assert.equal(model.events.find((x) => x.e.index === 7).owner, null);
});

test('reverted terminals do not close retained records and repeated identities stay separate', () => {
  const model = build([
    invocation(1, 'a', 0),
    call(2, 1, 10, { spanStarted: span('same', 10) }),
    entry(3, 'End', 20, {
      startIndex: 2,
      spanFinished: { spanId: 'same', finishedAt: timestamp(20), outcome: 'failed' },
    }),
    entry(4, 'AgentInvocationSettled', 25, { invocationId: 'a' }),
    entry(5, 'Revert', 30, { droppedRegion: { start: 3, end: 4 } }),
    entry(6, 'End', 40, {
      startIndex: 2,
      spanFinished: { spanId: 'same', finishedAt: timestamp(40), outcome: 'completed' },
    }),
    invocation(7, 'a', 50),
    entry(8, 'AgentInvocationFinished', 60, { invocationId: 'a' }),
  ]);
  assert.equal(model.invocations.length, 2);
  assert.equal(model.invocations[0].settled, null);
  assert.equal(model.invocations[0].result, null);
  assert.equal(model.invocations[1].result.index, 8);
  assert.equal(model.calls[0].finished.index, 6);
  assert.equal(model.events.find((x) => x.e.index === 3).historical, true);
  assert.equal(model.tree.nodeOf.get(1).end, null);
  assert.equal(model.tree.nodeOf.get(2).end.index, 6);
  assert.equal(model.tree.nodeOf.get(3).e.dropped, 5);
  assert.equal(model.tree.nodeOf.get(3).parent.kind, 'root');
});

test('default obfuscated reports join full tokens and kept anchors without disclosing opaque context', () => {
  const token = (value) => ({ kind: 'str', token: value });
  const text = (value) => ({ kind: 'text', value });
  const num = (value) => ({ kind: 'number', value });
  const time = (ms) => ({ kind: 'timestamp', value: timestamp(ms) });
  const record = (fields) => ({
    kind: 'record',
    fields: Object.entries(fields).map(([name, value]) => ({ name, value })),
  });
  const variant = (name, fields) => ({
    kind: 'case',
    caseKind: 'variant',
    case: name,
    payload: record(fields),
  });
  const report = (index, kind, ms, fields) => ({
    index,
    kind,
    timestamp: timestamp(ms),
    body: record(fields),
  });
  const v = viewer(true);
  const model = v.buildRelationships(
    v.normalize(
      {
        entries: v.exportEntries([
          report(1, 'AgentInvocationStarted', 0, {
            invocationId: token('id:abcdefgh-one'),
            invocation: variant('AgentMethodInvocation', {
              invocationId: token('id:abcdefgh-one'),
              methodName: text('one'),
              invocationContext: token('context:hidden'),
            }),
          }),
          report(2, 'AgentInvocationStarted', 1, {
            invocationId: token('id:abcdefgh-two'),
            invocation: variant('AgentMethodInvocation', {
              invocationId: token('id:abcdefgh-two'),
              methodName: text('two'),
            }),
          }),
          report(3, 'Start', 20, {
            functionName: text('http'),
            invocationId: record({ anchor: num(1), ordinal: num(1) }),
            spanStarted: record({
              spanId: token('span:one'),
              traceId: token('trace:one'),
              startedAt: time(10),
              attributes: token('attributes:hidden'),
            }),
          }),
          report(4, 'End', 40, {
            startIndex: num(3),
            spanFinished: record({
              spanId: token('span:one'),
              finishedAt: time(30),
              outcome: text('completed'),
            }),
          }),
          report(5, 'AgentInvocationFinished', 50, { invocationId: token('id:abcdefgh-one') }),
          report(6, 'Start', 60, { functionName: text('observed'), observationalOwner: num(3) }),
          report(7, 'Start', 70, {
            functionName: text('observed with parent'),
            observationalOwner: num(6),
            parentStartIndex: num(3),
          }),
          report(8, 'AgentInvocationFailed', 80, {
            invocationId: token('id:abcdefgh-two'),
            startIndex: num(99),
            error: token('error:hidden'),
          }),
        ]),
      },
      { exportMode: true }
    )
  );
  assert.equal(model.calls[0].owner, model.invocations[0]);
  assert.equal(model.calls[0].end - model.calls[0].start, 20);
  assert.equal(model.invocations[0].result.index, 5);
  assert.equal(model.invocations[1].result, null);
  assert.equal(model.calls[1].owner, model.invocations[0]);
  assert.equal(model.calls[2].owner, model.invocations[0]);
  assert.equal(model.calls[2].parent, model.calls[0]);
  assert.equal(model.eventOf.get(8).owner, null);
  assert.equal(model.invocations[0].span, undefined);
  assert.equal(model.invocations[0].context.token, 'context:hidden');
});

test('graph marks come from the links: caller Start and End, the callee entry, and nothing else', () => {
  const v = viewer(true);
  const id = (n) => `0000002a-0000-8000-8000-${String(n).padStart(12, '0')}`;
  const report = (index, kind, startIndex) => ({
    index,
    kind,
    timestamp: timestamp(index),
    body:
      startIndex == null
        ? undefined
        : {
            kind: 'record',
            fields: [{ name: 'startIndex', value: { kind: 'number', value: startIndex } }],
          },
  });
  const agent = (n, agentType, depth, entries, links) => ({
    agent: { agent: agentType ? { agentId: id(n), agentType } : { agentId: id(n) }, depth },
    entries,
    links,
  });
  const graph = v.buildGraph([
    agent(
      1,
      'Root',
      0,
      [
        report(3, 'Start'),
        report(4, 'End', 3),
        report(5, 'End', 3),
        report(6, 'Cancelled', 3),
        report(7, 'Start'),
        report(9, 'End', 7),
      ],
      [
        {
          target: id(2),
          oplogIndex: 3,
          kind: 'rpcInvoke',
          pairing: { kind: 'paired', calleeIndex: 2 },
        },
        {
          target: id(2),
          oplogIndex: 7,
          kind: 'rpcInvoke',
          pairing: { kind: 'notPaired', reason: 'noMatch' },
        },
        {
          target: id(4),
          oplogIndex: 8,
          kind: 'rpcInvoke',
          notExported: 'depth',
          pairing: { kind: 'notPaired', reason: 'notExported' },
        },
      ]
    ),
    agent(2, 'Relay', 1, [report(2, 'AgentInvocationStarted'), report(3, 'Start')], []),
    agent(3, null, 1, [report(2, 'AgentInvocationStarted'), report(5, 'End', 3)], []),
  ]);
  const types = (agentIndex, index) =>
    [...(graph.marks[agentIndex].get(index) || [])].map((m) => m.type);
  const paired = graph.marks[0].get(3).find((m) => m.type === 'paired');
  assert.deepEqual(types(0, 3), ['link', 'paired']);
  assert.equal(paired.target, 1);
  assert.equal(paired.index, 2);
  // A reverted End and the End that replaces it both close the same Start.
  assert.deepEqual(types(0, 4), ['paired']);
  assert.deepEqual(types(0, 5), ['paired']);
  assert.equal(graph.marks[0].get(4)[0].index, 2);
  assert.deepEqual(types(0, 6), []);
  assert.deepEqual(types(0, 7), ['link', 'notPaired']);
  assert.deepEqual(types(0, 9), []);
  assert.equal(graph.marks[0].get(3)[0].target, 1);
  assert.equal(graph.marks[0].get(8)[0].target, null);
  assert.deepEqual(types(0, 8), ['link', 'notPaired']);
  const caller = graph.marks[1].get(2);
  assert.deepEqual(
    [...caller].map((m) => [m.type, m.target, m.index]),
    [['caller', 0, 3]]
  );
  assert.deepEqual(types(1, 3), []);
  assert.equal(graph.marks[2].size, 0);
  assert.equal(graph.label(id(1)), `Root[${id(1)}]`);
  assert.equal(graph.label(id(4)), id(4));
  assert.equal(graph.short(id(2)), 'Relay[…00000002]');
  assert.equal(graph.short(id(3)), '…00000003');
});

// A small DOM for the parts of the export viewer that build elements with `h`.
function fakeDocument() {
  const byId = new Map();
  class Text {
    constructor(text) {
      this.nodeType = 3;
      this.textContent = String(text);
    }
  }
  class Element {
    constructor(tag) {
      this.nodeType = 1;
      this.tagName = tag.toUpperCase();
      this.children = [];
      this.attributes = {};
      this.listeners = {};
      this.dataset = {};
      this.style = { cssText: '', setProperty() {} };
      const classes = new Set();
      this.classes = classes;
      this.classList = {
        add: (...names) => names.forEach((c) => classes.add(c)),
        remove: (...names) => names.forEach((c) => classes.delete(c)),
        contains: (c) => classes.has(c),
      };
    }
    set className(value) {
      this.classes.clear();
      value
        .split(/\s+/)
        .filter(Boolean)
        .forEach((c) => this.classes.add(c));
    }
    setAttribute(key, value) {
      this.attributes[key] = String(value);
      if (key === 'id') byId.set(value, this);
    }
    addEventListener(type, listener) {
      (this.listeners[type] ||= []).push(listener);
    }
    append(...nodes) {
      for (const node of nodes) this.children.push(node.nodeType ? node : new Text(node));
    }
    replaceChildren(...nodes) {
      this.children = [];
      this.append(...nodes);
    }
    get textContent() {
      return this.children.map((child) => child.textContent).join('');
    }
    // Every element below this one that has the class.
    find(className) {
      const found = [];
      const walk = (el) =>
        el.children.forEach((child) => {
          if (child.nodeType !== 1) return;
          if (child.classes.has(className)) found.push(child);
          walk(child);
        });
      walk(this);
      return found;
    }
  }
  const document = {
    createElement: (tag) => new Element(tag),
    createTextNode: (text) => new Text(text),
    querySelector: (selector) => byId.get(selector.replace(/^#/, '')) || null,
  };
  for (const id of ['app', 'exportbanner']) document.createElement('div').setAttribute('id', id);
  return document;
}

function graphViewer() {
  const document = fakeDocument();
  const v = viewer(true, { document, URLSearchParams });
  const id = (n) => `0000002a-0000-8000-8000-${String(n).padStart(12, '0')}`;
  const report = (index, kind) => ({
    index,
    kind,
    timestamp: timestamp(index),
    body: { kind: 'record', fields: [] },
  });
  const agents = [
    {
      agent: { agent: { agentId: id(1), agentType: 'Root' }, depth: 0 },
      entries: [report(1, 'Create'), report(3, 'Log')],
      links: [
        {
          target: id(2),
          oplogIndex: 3,
          kind: 'rpcInvoke',
          pairing: { kind: 'paired', calleeIndex: 2 },
        },
        {
          target: id(2),
          oplogIndex: 3,
          kind: 'rpcActivate',
          notExported: 'replaced',
          pairing: { kind: 'notPaired', reason: 'notExported' },
        },
      ],
    },
    {
      agent: { agent: { agentId: id(2), agentType: 'Relay' }, depth: 1 },
      entries: [report(2, 'Log')],
      links: [],
    },
  ];
  const graph = v.buildGraph(agents);
  graph.selected = 0;
  v.setGraph(graph);
  return { v, document, id, agents, graph };
}

test('graph chips: a call to an exported agent links, a not exported call to it does not', () => {
  const { v, id } = graphViewer();
  const chips = v.graphChips([3]);
  const byText = (text) => chips.find((chip) => chip.textContent.startsWith(text));
  const go = byText('rpcInvoke → Relay[');
  assert.equal(go.tagName, 'BUTTON');
  assert.equal(go.attributes['aria-label'], `rpcInvoke → Relay[${id(2)}] · show this agent`);
  assert.equal(byText('→ Relay[').tagName, 'BUTTON');
  const replaced = byText('rpcActivate → Relay[');
  assert.equal(replaced.tagName, 'SPAN');
  assert.match(replaced.textContent, /not exported: replaced/);
  assert.equal(byText('not paired: notExported').tagName, 'SPAN');
});

test('graph chips render on their own line of the row of their entry', () => {
  const { v } = graphViewer();
  const entries = v.normalize(
    { entries: v.exportEntries(graphViewer().agents[0].entries) },
    { exportMode: true }
  );
  const model = v.buildRelationships(entries);
  const { nodeOf } = v.buildTree(entries, model);
  const row = (index) => v.renderNodeEl(nodeOf.get(index), { ts: null });
  const [line] = row(3).find('graphchips');
  assert.equal(line.children.length, 4);
  assert.equal(row(1).find('graphchips').length, 0);
});

test('the graph banner names the mode and lists the graph coverage with keyboard links', () => {
  const { v, document, id } = graphViewer();
  const list = { shown: [], discovered: 0 };
  const coverage = {
    hydrationFailures: {
      shown: [{ agentId: id(2), index: 2, kind: 'Log', size: 9, reason: 'tooLarge' }],
      discovered: 1,
    },
    startUnknown: list,
    schemaLessRpcValues: list,
    hostTypeMismatches: list,
    notes: [],
    incomplete: true,
    followRpc: { requested: 2, reached: 1 },
    truncatedAgents: list,
    notExported: { shown: [], discovered: 3 },
    linksUnknown: list,
    notPaired: list,
  };
  v.renderExportBanner({ obfuscate: false }, coverage);
  const banner = document.querySelector('#exportbanner');
  assert.match(banner.textContent, /^Report in clear · customer values are shown as recorded/);
  assert.doesNotMatch(banner.textContent, /Obfuscated|tokens/);
  assert.match(banner.textContent, /followed RPC depth: 1 of 2/);
  assert.match(banner.textContent, /links not exported: 3/);
  assert.match(banner.textContent, new RegExp(`Relay\\[${id(2)}\\] #2 Log`));
  for (const link of banner.find('idxlink')) assert.equal(link.tagName, 'BUTTON');
  v.renderExportBanner({ obfuscate: true }, coverage);
  assert.match(banner.textContent, /^Obfuscated report · customer values are tokens/);
});

test('a graph page opens the agent that its URL names', () => {
  const document = fakeDocument();
  document.createElement('select').setAttribute('id', 'h-agentpick');
  const { id, agents } = graphViewer();
  const open = (search) => {
    const shown = [];
    const context = { document, URLSearchParams, location: { search, hash: '#e2' } };
    const v = viewer(true, context);
    context.renderAgentPicker = () => {};
    context.setEntries = (entries) => shown.push(entries.map((e) => e.index));
    v.initExport({ mode: 'export', header: {}, agents });
    return { selected: v.graph().selected, shown, picker: document.querySelector('#h-agentpick') };
  };
  const callee = open(`?agent=${id(2)}`);
  assert.equal(callee.selected, 1);
  assert.equal(callee.picker.value, '1');
  assert.deepEqual(callee.shown, [[2]]);
  const root = open('');
  assert.equal(root.selected, 0);
  assert.deepEqual(root.shown, [[1, 3]]);
});

test('the URL names the shown agent of a graph page', () => {
  const { v, id } = graphViewer();
  assert.equal(v.shownAgent(`?agent=${id(2)}`), 1);
  assert.equal(v.shownAgent(''), 0);
  assert.equal(v.shownAgent(`?agent=${id(9)}`), 0);
});
