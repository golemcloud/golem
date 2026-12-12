// ---------------------------------------------------------------------------
// Trace relationships use physical oplog indices. IDs establish edges, never row identity.
// Report records expose only kept structure; opaque tokens stay opaque.
// ---------------------------------------------------------------------------
function traceField(v, key) {
  if (isReportNode(v))
    return v.kind === 'record' ? (v.fields.find((f) => f.name === key) || {}).value : null;
  return v && typeof v === 'object' ? v[key] : null;
}
function traceValue(v) {
  if (isReportNode(v)) return isMetaLeaf(v) ? v.value : v.token || null;
  return v != null && typeof v === 'object' ? (v.value ?? null) : v;
}
const traceId = (v) => {
  const x = traceValue(v);
  return x == null ? null : String(x);
};
const traceIndex = (v) => {
  const x = traceValue(v);
  return x == null ? null : Number(x);
};
const traceTime = (v) => {
  const t = Date.parse(traceValue(v));
  return Number.isFinite(t) ? t : null;
};
function buildRelationships(entries, extraDropped) {
  const invocations = [],
    calls = [],
    events = [],
    eventOf = new Map(),
    byIndex = new Map(),
    invocationIds = new Map(),
    spans = new Map();
  const regions = [...(extraDropped || [])];
  for (const e of entries)
    if (e.type === 'Revert' && e.entry.droppedRegion)
      regions.push([idxOf(e.entry.droppedRegion.start), idxOf(e.entry.droppedRegion.end), e.index]);
  for (const e of entries) {
    delete e.dropped;
    const region = regions.find(([lo, hi]) => e.index >= lo && e.index <= hi);
    if (region) e.dropped = region[2] ?? 'the loaded history';
  }
  const historical = (e) => !!e.dropped;
  const addCandidate = (map, key, n) => {
    if (key != null) {
      if (!map.has(key)) map.set(key, []);
      map.get(key).push(n);
    }
  };
  const candidate = (list, e) =>
    (list || []).findLast((n) => n.e.index <= e.index && n.historical === historical(e));
  const base = (e, kind, label) => ({
    key: kind + ':' + e.index,
    kind,
    label,
    e,
    start: Number.isFinite(e.ts) ? e.ts : null,
    end: null,
    historical: historical(e),
    events: [],
    owner: null,
    parent: null,
  });
  for (const e of entries) {
    const p = e.entry;
    if (e.type === 'AgentInvocationStarted') {
      const inv = p.invocation || {},
        n = base(e, 'invocation', invocationName(inv));
      n.id = traceId(p.invocationId);
      n.trace = traceId(inv.traceId);
      n.context = inv.invocationContext;
      n.result = null;
      n.returned = null;
      n.settled = null;
      n.executionEnd = null;
      n.owner = n;
      if (Array.isArray(n.context)) {
        const local = (n.context[0] || []).find((s) => s.type === 'LocalSpan' && !s.inherited);
        if (local)
          n.span = {
            traceId: inv.traceId,
            spanId: local.spanId,
            parentSpanId: local.parentId,
            attributes: local.attributes,
            links: local.linkedContext,
            startedAt: local.start,
          };
      }
      invocations.push(n);
      byIndex.set(e.index, n);
      addCandidate(invocationIds, n.id, n);
    } else if (e.type === 'Start') {
      const n = base(e, 'call', fieldText(p.functionName));
      n.span = p.spanStarted || null;
      const attributes = traceField(n.span, 'attributes');
      if (Array.isArray(attributes)) {
        const attr = (key) => traceValue((attributes.find((a) => a.key === key) || {}).value);
        const name = attr('name'),
          method = attr('request.method'),
          uri = attr('request.uri');
        if (method && uri) n.label = method + ' ' + uri;
        else if (name)
          n.label = name + (attr('function_name') ? ' · ' + attr('function_name') : '');
      }
      const started = traceTime(traceField(n.span, 'startedAt'));
      if (started != null) n.start = started;
      n.callEnd = null;
      n.spanEnd = null;
      n.finished = null;
      n.outcome = p.denial != null ? 'denied' : null;
      calls.push(n);
      byIndex.set(e.index, n);
    }
  }
  // Resolve only recorded owner edges. Missing/cyclic anchors stay unattributed.
  function owner(n) {
    const path = [],
      seen = new Set();
    let current = n;
    while (current && current.kind !== 'invocation' && !current.owner) {
      if (seen.has(current)) return null;
      seen.add(current);
      path.push(current);
      const p = current.e.entry,
        anchor = traceIndex(traceField(p.invocationId, 'anchor'));
      const entity =
        current.e.attribution && current.e.attribution.type === 'Entity'
          ? idxOf(current.e.attribution.invocation.startIndex)
          : null;
      const target = byIndex.get(
        anchor ?? traceIndex(p.observationalOwner) ?? traceIndex(p.parentStartIndex) ?? entity
      );
      current = target && target.historical === current.historical ? target : null;
    }
    const resolved = current ? current.owner || current : null;
    for (const item of path) item.owner = resolved;
    return resolved;
  }
  for (const n of calls) owner(n);
  for (const n of [...invocations, ...calls]) {
    const id = traceId(traceField(n.span, 'spanId'));
    addCandidate(spans, id, n);
  }
  const exactCall = (index, e) => {
    const n = byIndex.get(traceIndex(index));
    return n && n.kind === 'call' && n.historical === historical(e) ? n : null;
  };
  for (const e of entries) {
    const p = e.entry;
    if (e.type === 'AgentInvocationStarted' || e.type === 'Start') continue;
    let n = null;
    if (
      [
        'AgentInvocationReturned',
        'AgentInvocationFinished',
        'AgentInvocationFailed',
        'AgentInvocationSettled',
      ].includes(e.type)
    ) {
      if (e.type === 'AgentInvocationFailed') {
        const start = byIndex.get(traceIndex(p.startIndex));
        n =
          start?.kind === 'invocation' && start.id === traceId(p.invocationId)
            ? candidate([start], e)
            : null;
      } else n = candidate(invocationIds.get(traceId(p.invocationId)), e);
      if (n) {
        if (e.type === 'AgentInvocationReturned') n.returned = e;
        else if (e.type === 'AgentInvocationSettled') {
          n.settled = e;
          n.executionEnd = e;
          n.end = e.ts;
        } else {
          n.result = e;
          // These invocation kinds record their terminal after their work. Methods with
          // streams establish this through their recorded early return, not their result alone.
          if (
            n.returned ||
            (n.e.entry.invocation?.type === 'AgentInitialization' &&
              e.type === 'AgentInvocationFailed') ||
            [
              'LoadSnapshot',
              'SaveSnapshot',
              'ManualUpdate',
              'ProcessOplogEntries',
              'ExternalTool',
            ].includes(n.e.entry.invocation?.type)
          ) {
            n.executionEnd = e;
            n.end = e.ts;
          }
        }
      }
    } else if (
      ['End', 'Cancelled', 'CompletionDelivered', 'CompletionDiscarded'].includes(e.type)
    ) {
      n = exactCall(p.startIndex, e);
      if (n && (e.type === 'End' || e.type === 'Cancelled')) {
        n.callEnd = e;
        if (!n.span) n.end = e.ts;
        if (e.type === 'Cancelled' && !n.outcome) n.outcome = 'cancelled';
      }
    } else if (e.type === 'HostStreamFrame') n = exactCall(p.parentStartIndex, e);
    else if (e.type === 'FilesystemOrderingPoint') n = exactCall(p.anchor, e);
    else if (p.traceContext) {
      const context = p.traceContext,
        trace = traceId(traceField(context, 'traceId'));
      n = candidate(
        (spans.get(traceId(traceField(context, 'spanId'))) || []).filter(
          (s) => traceId(traceField(s.span, 'traceId')) === trace
        ),
        e
      );
    } else if (e.type === 'Error')
      n =
        exactCall(p.retryingStartIndex, e) ||
        candidate(invocationIds.get(traceId(p.invocationId)), e);
    else if (p.invocationId != null && traceField(p.invocationId, 'anchor') != null)
      n = byIndex.get(traceIndex(traceField(p.invocationId, 'anchor')));
    const finished = p.spanFinished;
    if (finished) {
      const id = traceId(traceField(finished, 'spanId'));
      const resource = exactCall(p.resourceStartIndex, e);
      const candidates = (spans.get(id) || []).filter(
        (s) => s.e.index <= e.index && s.historical === historical(e)
      );
      const s =
        p.resourceStartIndex != null
          ? resource
          : n && traceId(traceField(n.span, 'spanId')) === id
            ? n
            : candidates.length === 1
              ? candidates[0]
              : null;
      if (s && s.historical === historical(e)) {
        s.finished = e;
        s.spanEnd = finished;
        if (s.kind === 'call') s.end = traceTime(traceField(finished, 'finishedAt'));
        s.outcome = traceValue(traceField(finished, 'outcome'));
        if (n && n !== s) s.events.push(e);
        n = n || s;
      }
    }
    if (n && n.historical !== historical(e)) n = null;
    if (!n && e.attribution && e.attribution.type === 'Entity')
      n = exactCall(e.attribution.invocation.startIndex, e);
    if (n) n.events.push(e);
    const event = { e, node: n, owner: n ? n.owner || owner(n) : null, historical: historical(e) };
    events.push(event);
    eventOf.set(e.index, event);
  }
  // Trace parentage and durable call parentage are separate. The waterfall prefers span edges.
  for (const n of calls) {
    const p = n.e.entry,
      spanParent = traceId(traceField(n.span, 'parentSpanId')),
      trace = traceId(traceField(n.span, 'traceId'));
    const parents = (spans.get(spanParent) || []).filter(
      (s) => s !== n && traceId(traceField(s.span, 'traceId')) === trace && s.owner === n.owner
    );
    n.parent = candidate(parents, n.e) || exactCall(p.parentStartIndex, n.e) || n.owner;
    if (n.parent === n) n.parent = n.owner;
  }
  const times = entries
    .map((e) => e.ts)
    .concat([...invocations, ...calls].flatMap((n) => [n.start, n.end]))
    .filter((t) => t != null && Number.isFinite(t));
  let lo = 0,
    hi = 0;
  if (times.length) {
    lo = times.reduce((a, b) => Math.min(a, b));
    hi = times.reduce((a, b) => Math.max(a, b));
  }
  return { invocations, calls, events, eventOf, byIndex, lo, hi };
}
