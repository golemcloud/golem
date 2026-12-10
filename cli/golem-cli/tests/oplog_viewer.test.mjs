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
function viewer(exportMode = false) {
  const context = {};
  const model = runInNewContext(
    script +
      '\n({ normalize, exportEntries, buildTrace, traceOutcome, setExport: v => EXPORT = v })',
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
  return v.buildTrace(v.normalize({ entries }));
};

test('overlapping invocations keep their own result and settlement, including nested anchors', () => {
  const model = build([
    invocation(1, 'a', 0),
    call(2, 1, 10),
    invocation(3, 'b', 20),
    call(4, 3, 30),
    call(5, 2, 40),
    entry(6, 'AgentInvocationReturned', 45, { invocationId: 'a' }),
    entry(7, 'AgentInvocationFinished', 50, { invocationId: 'b' }),
    entry(8, 'AgentInvocationFailed', 60, { invocationId: 'a', error: 'bad input' }),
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
      entry(3, 'Error', 15, { invocationId: 'a', retryFrom: 2 }),
      entry(4, 'Error', 20, { invocationId: 'a', retryFrom: 2 }),
      entry(5, outcome === 'cancelled' ? 'Cancelled' : 'End', 40, {
        startIndex: 2,
        spanFinished: { spanId: 's', finishedAt: timestamp(35), outcome },
      }),
    ]);
    assert.equal(model.invocations.length, 1);
    assert.equal(model.calls.length, 1);
    assert.equal(model.calls[0].outcome, outcome);
    assert.equal(model.invocations[0].result, null);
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
  const model = v.buildTrace(
    v.normalize(
      {
        entries: v.exportEntries([
          report(1, 'AgentInvocationStarted', 0, {
            invocation: variant('AgentMethodInvocation', {
              invocationId: token('id:abcdefgh-one'),
              methodName: text('one'),
              invocationContext: token('context:hidden'),
            }),
          }),
          report(2, 'AgentInvocationStarted', 1, {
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
        ]),
      },
      { exportMode: true }
    )
  );
  assert.equal(model.calls[0].owner, model.invocations[0]);
  assert.equal(model.calls[0].end - model.calls[0].start, 20);
  assert.equal(model.invocations[0].result.index, 5);
  assert.equal(model.invocations[1].result, null);
  assert.equal(model.invocations[0].span, undefined);
  assert.equal(model.invocations[0].context.token, 'context:hidden');
});
