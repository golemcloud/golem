const state = {
  entries: [],
  root: null,
  relationships: null,
  nodeOf: new Map(),
  t0: 0,
  t1: 0,
  cats: new Set(CATEGORIES),
  types: null,
  hints: true,
  minLog: 0,
  q: '',
  from: null,
  to: null,
  rel: false,
  selected: null,
  expandedDefault: true,
  meta: {},
  openKeys: new Map(),
  forceOpen: null,
  live: null,
};
let LIVE = false;
let elCache = new Map();
// Export pages take their identity only from the header root reference.
function exportMeta(header) {
  return {
    agentId: agentLabel(header && header.root),
    generatedAt: header && header.generatedAt,
    cliVersion: header && header.cliVersion,
  };
}
const pageEntries = (page) =>
  EXPORT
    ? normalize({ entries: exportEntries(page.entries) }, { exportMode: true })
    : normalize(page);
function mergeCoverage(a, b) {
  if (!a) return b || null;
  if (!b) return a;
  const list = (x, y) => ({
    shown: x.shown.concat(y.shown).slice(0, 100),
    discovered: x.discovered + y.discovered,
  });
  const out = {
    hydrationFailures: list(a.hydrationFailures, b.hydrationFailures),
    startUnknown: list(a.startUnknown, b.startUnknown),
    schemaLessRpcValues: list(a.schemaLessRpcValues, b.schemaLessRpcValues),
    hostTypeMismatches: list(a.hostTypeMismatches, b.hostTypeMismatches),
    notes: [...new Set([...(a.notes || []), ...(b.notes || [])])],
  };
  out.incomplete = out.hydrationFailures.discovered > 0 || out.startUnknown.discovered > 0;
  return out;
}
// The part of a page's coverage about entries before `lo`. The shown items are the first ones in
// index order, so items beyond the cap count only when every shown item is before `lo`.
function coverageBefore(c, lo) {
  if (!c) return c;
  const list = (x) => {
    const shown = x.shown.filter((i) => i.index < lo);
    return {
      shown,
      discovered:
        shown.length + (shown.length === x.shown.length ? x.discovered - x.shown.length : 0),
    };
  };
  return {
    ...c,
    hydrationFailures: list(c.hydrationFailures),
    startUnknown: list(c.startUnknown),
    schemaLessRpcValues: list(c.schemaLessRpcValues),
    hostTypeMismatches: list(c.hostTypeMismatches),
  };
}
function renderExportBanner(header, coverage) {
  const b = $('#exportbanner');
  b.replaceChildren();
  $('#app').classList.add('export');
  b.classList.remove('hidden');
  header = header || {};
  const kept = [
    header.keepScalars && 'scalars',
    header.keepShape && 'shape',
    header.keepErrorText && 'error text',
  ].filter(Boolean);
  // A graph export without `--obfuscate` shows customer values in clear.
  const obfuscated = header.obfuscate !== false;
  b.append(
    h(
      'div',
      null,
      h('b', null, obfuscated ? 'Obfuscated report' : 'Report in clear'),
      (obfuscated
        ? ' · customer values are tokens, equal only inside this ' +
          (LIVE ? 'viewer process' : 'export') +
          ' · kept: ' +
          (kept.length ? kept.join(', ') : 'none')
        : ' · customer values are shown as recorded') +
        (header.filtered ? ' · filtered by a query' : '')
    )
  );
  if (!coverage) return;
  const list = (title, l, item) => {
    const row = h(
      'div',
      { class: 'cov' },
      h('span', null, `${title}: `, h('b', null, l.discovered))
    );
    for (const x of l.shown) row.append(item(x));
    if (l.discovered > l.shown.length)
      row.append(h('span', { class: 'muted' }, `… ${l.discovered - l.shown.length} more`));
    return row;
  };
  // In a graph export, an item names its agent, and its index links open that agent.
  const at = (x, i) =>
    GRAPH ? [GRAPH.label(x.agentId), ' ', agentIndexLink(x.agentId, i)] : [indexLink(i)];
  b.append(
    list(
      LIVE ? 'omitted entries (loaded pages)' : 'omitted entries',
      coverage.hydrationFailures,
      (x) =>
        h(
          'span',
          null,
          at(x, x.index),
          ` ${x.kind} · ${fmtBytes(x.size)} · ${x.reason === 'tooLarge' ? 'too large' : 'read failed'}`
        )
    ),
    list('results with an unknown Start', coverage.startUnknown, (x) =>
      h(
        'span',
        null,
        at(x, x.index),
        ' ← ',
        GRAPH ? agentIndexLink(x.agentId, x.startIndex) : indexLink(x.startIndex)
      )
    ),
    list('RPC values without a schema', coverage.schemaLessRpcValues, (x) =>
      h('span', null, at(x, x.index), ' ' + x.path)
    ),
    list('host payloads with another type', coverage.hostTypeMismatches, (x) =>
      h('span', null, at(x, x.index), ' ' + x.direction)
    )
  );
  // The graph lists are fields of the coverage of a graph export.
  if (GRAPH && coverage.followRpc) renderGraphCoverage(b, coverage, list);
  for (const note of coverage.notes || []) b.append(h('div', { class: 'muted' }, 'note: ' + note));
  if (coverage.incomplete)
    b.append(h('div', { class: 'err' }, 'Some entries are not in the report in full.'));
}
function hideExportBanner() {
  $('#app').classList.remove('export');
  $('#exportbanner').classList.add('hidden');
}
function initExport(doc) {
  EXPORT = true;
  state.exportHeader = doc.header || {};
  state.meta = exportMeta(state.exportHeader);
  state.openKeys.clear();
  if (Array.isArray(doc.agents)) {
    GRAPH = buildGraph(doc.agents);
    renderAgentPicker();
    selectAgent(shownAgent(location.search));
  } else setEntries(normalize({ entries: exportEntries(doc.entries) }, { exportMode: true }));
  renderExportBanner(state.exportHeader, doc.coverage || null);
}

// ---------------------------------------------------------------------------
// Graph exports (`--follow-rpc --html`): one agent at a time, with chips for the links that
// its entries record and for the paired callee invocations. The marks come only from the links
// of the agents, never from the capped coverage lists.
// ---------------------------------------------------------------------------
let GRAPH = null;
// The `Start` index of an `End` whose body the report holds.
function reportEndStart(r) {
  if (r.kind !== 'End' || !r.body || r.body.kind !== 'record') return null;
  const f = r.body.fields.find((x) => x.name === 'startIndex');
  return f && f.value && f.value.kind === 'number' ? f.value.value : null;
}
function buildGraph(agents) {
  const idOf = (a) => a.agent.agent.agentId;
  const labels = new Map(agents.map((a) => [idOf(a), agentLabel(a.agent.agent)]));
  const position = new Map(agents.map((a, i) => [idOf(a), i]));
  const marks = agents.map(() => new Map());
  const mark = (i, index, m) => {
    if (i == null) return;
    const list = marks[i].get(index) || [];
    if (!list.some((x) => x.key === m.key)) list.push(m);
    marks[i].set(index, list);
  };
  agents.forEach((a, i) => {
    const ends = new Map();
    for (const r of a.entries) {
      const start = reportEndStart(r);
      if (start == null) continue;
      if (!ends.has(start)) ends.set(start, []);
      ends.get(start).push(r.index);
    }
    for (const link of a.links || []) {
      const target = position.get(link.target);
      mark(i, link.oplogIndex, {
        key: `link ${link.kind} ${link.target}`,
        type: 'link',
        link,
        target: link.notExported ? null : target,
      });
      const p = link.pairing;
      if (p && p.kind === 'paired') {
        const out = {
          key: `paired ${link.target} ${p.calleeIndex}`,
          type: 'paired',
          link,
          target,
          index: p.calleeIndex,
        };
        mark(i, link.oplogIndex, out);
        for (const end of ends.get(link.oplogIndex) || []) mark(i, end, out);
        mark(target, p.calleeIndex, {
          key: `caller ${idOf(a)} ${link.oplogIndex}`,
          type: 'caller',
          link,
          target: i,
          index: link.oplogIndex,
        });
      } else if (p && p.kind === 'notPaired')
        mark(i, link.oplogIndex, { key: `notPaired ${link.target}`, type: 'notPaired', link });
    }
  });
  const label = (id) => labels.get(id) || id;
  return {
    agents,
    marks,
    position,
    selected: null,
    label,
    // The label in a chip: the agent type and the end of the UUID. The tooltip has it in full.
    short: (id) => {
      const full = label(id);
      const tail = '…' + id.slice(-8);
      return full.endsWith(']') ? full.slice(0, full.lastIndexOf('[') + 1) + tail + ']' : tail;
    },
  };
}
// The agent that the URL names: the URL keeps the shown agent, so a reload or a bookmark opens it
// again. The root without one.
function shownAgent(search) {
  const shown = GRAPH.position.get(new URLSearchParams(search).get('agent'));
  return shown == null ? 0 : shown;
}
function renderAgentPicker() {
  const pick = h(
    'select',
    {
      id: 'h-agentpick',
      title: 'Exported agent',
      'aria-label': 'Exported agent',
      onchange: (ev) => selectAgent(Number(ev.target.value)),
    },
    GRAPH.agents.map((a, i) =>
      h('option', { value: String(i) }, GRAPH.label(a.agent.agent.agentId))
    )
  );
  $('header h1').after(pick);
}
// Shows the agent at `i` of the graph, and selects its entry at `index`, if any.
function selectAgent(i, index) {
  const a = GRAPH.agents[i];
  if (!a) return;
  if (GRAPH.selected !== i) {
    if (GRAPH.selected != null) {
      const url = new URL(location.href);
      url.searchParams.set('agent', a.agent.agent.agentId);
      url.hash = '';
      history.replaceState(null, '', url);
    }
    GRAPH.selected = i;
    $('#h-agentpick').value = String(i);
    state.meta = Object.assign(exportMeta(state.exportHeader), {
      agentId: GRAPH.label(a.agent.agent.agentId),
    });
    state.openKeys.clear();
    setEntries(normalize({ entries: exportEntries(a.entries) }, { exportMode: true }));
    document.title = 'Golem oplog · ' + agentLabel(state.exportHeader.root);
  }
  if (index != null) goTo(index);
}
// A link to the entry at `index` of the agent `agentId` of a graph export.
function agentIndexLink(agentId, index) {
  if (!GRAPH) return indexLink(index);
  return h(
    'button',
    {
      class: 'idxlink',
      type: 'button',
      onclick: (ev) => {
        ev.stopPropagation();
        const i = GRAPH.position.get(agentId);
        if (i != null) selectAgent(i, index);
        else toast('Agent ' + agentId + ' is not in this report');
      },
    },
    '#' + index
  );
}
// The chips of the entries at `indices` of the selected agent of a graph export.
function graphChips(indices) {
  if (!GRAPH) return [];
  const marks = GRAPH.marks[GRAPH.selected];
  const seen = new Set();
  const out = [];
  for (const index of indices)
    for (const m of marks.get(index) || []) {
      if (seen.has(m.key)) continue;
      seen.add(m.key);
      out.push(graphChip(m));
    }
  return out;
}
function graphChip(m) {
  const go = (target, index, text, title) =>
    target == null
      ? h('span', { class: 'tag graph', title }, text)
      : h(
          'button',
          {
            class: 'tag graph go',
            title,
            'aria-label': title,
            onclick: (ev) => {
              ev.stopPropagation();
              selectAgent(target, index);
            },
          },
          text
        );
  const target = m.link.target;
  switch (m.type) {
    case 'link': {
      const reason = m.link.notExported ? ` · not exported: ${m.link.notExported}` : '';
      return go(
        m.target,
        null,
        `${m.link.kind} → ${GRAPH.short(target)}${reason}`,
        `${m.link.kind} → ${GRAPH.label(target)}${reason}` +
          (m.target == null ? '' : ' · show this agent')
      );
    }
    case 'paired':
      return go(
        m.target,
        m.index,
        `→ ${GRAPH.short(target)} #${m.index}`,
        `→ ${GRAPH.label(target)} #${m.index} · go to the callee invocation`
      );
    case 'caller': {
      const caller = GRAPH.agents[m.target].agent.agent.agentId;
      return go(
        m.target,
        m.index,
        `← ${GRAPH.short(caller)} #${m.index}`,
        `← ${GRAPH.label(caller)} #${m.index} · go to the call in the caller`
      );
    }
    default:
      return h('span', { class: 'tag graph' }, 'not paired: ' + m.link.pairing.reason);
  }
}
function renderGraphCoverage(b, graph, list) {
  const label = (id) => GRAPH.label(id);
  b.append(
    h(
      'div',
      { class: 'cov' },
      'followed RPC depth: ',
      h('b', null, graph.followRpc.reached),
      ' of ',
      h('b', null, graph.followRpc.requested)
    ),
    list('truncated agents', graph.truncatedAgents, (x) =>
      h(
        'span',
        null,
        label(x.agentId),
        ' ',
        x.lastExportedIndex != null
          ? ['to ', agentIndexLink(x.agentId, x.lastExportedIndex)]
          : 'no entries',
        ` (${x.reason})`
      )
    ),
    list('links not exported', graph.notExported, (x) =>
      h(
        'span',
        null,
        label(x.sourceAgentId),
        ' ',
        agentIndexLink(x.sourceAgentId, x.oplogIndex),
        ` ${x.kind} → ${label(x.target)} (${x.reason})`
      )
    ),
    list('entries with unknown links', graph.linksUnknown, (x) =>
      h('span', null, label(x.agentId), ' ', agentIndexLink(x.agentId, x.index), ' ' + x.kind)
    ),
    list('calls not paired', graph.notPaired, (x) =>
      h(
        'span',
        null,
        label(x.callerAgentId),
        ' ',
        agentIndexLink(x.callerAgentId, x.callerIndex),
        ` (${x.reason})`
      )
    )
  );
}
function docMeta(doc) {
  return {
    agentId: doc.agentId,
    componentName: doc.componentName,
    componentId: doc.componentId,
    generatedAt: doc.generatedAt,
    cliVersion: doc.cliVersion,
    from: doc.from,
    query: doc.query,
  };
}
function load(doc) {
  state.meta = Array.isArray(doc.entries) ? docMeta(doc) : state.meta.agentId ? state.meta : {};
  state.openKeys.clear();
  setEntries(normalize(doc));
}
// Replaces the entry set (the whole dump, or the loaded window in live mode) and re-renders.
// `opts.keepScroll` keeps the list position when entries were appended; `opts.anchorIndex`
// scrolls the entry with that index to the top, used when entries were prepended.
function setEntries(entries, opts) {
  opts = opts || {};
  const list = $('#list');
  const scrollTop = list.scrollTop;
  const renderedTop = topLevel.length;
  const selectedIndex = state.selected && state.selected.n.e ? state.selected.n.e.index : null;
  state.entries = entries;
  if (!opts.keepScroll && opts.anchorIndex == null) {
    traceState.overviewPage = 0;
    traceState.eventPage = 0;
    $('#trace').replaceChildren();
  }
  state.relationships = buildRelationships(entries, LIVE ? metadataDroppedRegions() : []);
  state.t0 = entries.length ? entries[0].ts : 0;
  state.t1 = entries.length ? entries[entries.length - 1].ts : 0;
  state.expandedDefault = entries.length <= 3000;
  const { root, nodeOf } = buildTree(entries, state.relationships);
  state.root = root;
  state.nodeOf = nodeOf;
  state.selected = null;
  $('#h-agent').textContent = state.meta.agentId || '(loaded dump)';
  document.title = 'Golem oplog · ' + (state.meta.agentId || 'dump');
  $('#h-meta').replaceChildren(
    ...[
      state.meta.componentName
        ? h('span', null, 'component ', h('b', null, state.meta.componentName))
        : null,
      h('span', null, h('b', null, entries.length), LIVE ? ' entries loaded' : ' entries'),
      entries.length
        ? h(
            'span',
            null,
            fmtDate(state.t0),
            ' → ',
            fmtDate(state.t1),
            ' (',
            fmtDur(state.t1 - state.t0),
            ')'
          )
        : null,
      !LIVE && state.meta.query
        ? h('span', null, 'query ', h('code', null, state.meta.query))
        : null,
      !LIVE && state.meta.from != null ? h('span', null, 'from #' + state.meta.from) : null,
    ].filter(Boolean)
  );
  renderChips();
  renderList();
  drawMinimap();
  renderSidebar();
  renderLiveBar();
  renderTrace();
  if (opts.keepScroll) {
    while (renderCursor < Math.min(renderedTop, topLevel.length)) renderMore();
    list.scrollTop = scrollTop;
  }
  if (opts.anchorIndex != null) {
    const n = state.nodeOf.get(opts.anchorIndex);
    const el = n && ensureRendered(n);
    if (el) el.scrollIntoView({ block: 'start' });
  }
  if (selectedIndex != null) {
    const n = state.nodeOf.get(selectedIndex);
    const el = n && elCache.get(nodeKey(n));
    if (el) select(el, n);
  }
}

// ---------------------------------------------------------------------------
// Live mode: the page is served by `golem agent oplog --serve` and loads entries page by page
// through the server's JSON API, which forwards to the worker service.
// ---------------------------------------------------------------------------
async function api(path, params) {
  const url = new URL(path, location.href);
  for (const [k, v] of Object.entries(params || {}))
    if (v !== null && v !== undefined && v !== '') url.searchParams.set(k, v);
  const res = await fetch(url);
  if (!res.ok) throw new Error(`${res.status} ${(await res.text()).slice(0, 300)}`);
  return res.json();
}
function fetchPage(params) {
  const cursor = params.cursor;
  return api('api/oplog', {
    from: params.from,
    cursorIndex: cursor ? idxOf(cursor.nextOplogIndex) : null,
    cursorRevision: cursor ? cursor.currentComponentRevision : null,
    cursorQueryHash: cursor ? cursor.queryHash : null,
    count: state.live.pageSize,
    query: params.query,
  });
}
// A page has a cursor while the oplog has entries after it. A search page can be empty and still
// have a cursor, when the server spent its scan budget before a match, so this follows the cursor
// until a page has entries that `keep` accepts or the cursor ends. The coverage it returns covers
// every page it read.
async function fetchEntries(params, keep) {
  let page = await fetchPage(params);
  let coverage = page.coverage || null;
  let entries = pageEntries(page).filter(keep);
  while (!entries.length && page.next) {
    page = await fetchPage({ ...params, cursor: page.next });
    coverage = mergeCoverage(coverage, page.coverage);
    entries = pageEntries(page).filter(keep);
  }
  return { page, entries, coverage };
}
function setLoading(on) {
  state.live.loading = on;
  renderLiveBar();
}
// The agent's last oplog index tells earlier than the cursor whether the loaded window already
// reached the end.
function updateHasMore(page) {
  const L = state.live;
  const last = L.meta && L.meta.lastOplogIndex;
  L.next = page.next || null;
  L.hasMore = !!page.next && !(last && !L.serverQuery && L.hi >= last);
}
function metadataDroppedRegions() {
  const m = state.live && state.live.meta;
  if (!m) return [];
  const regions = [...(m.skippedRegions || []), ...(m.deletedRegions || [])];
  return regions.map((r) => [idxOf(r.start), idxOf(r.end), 'the agent metadata']);
}
async function refreshAgent() {
  try {
    const m = await api('api/agent');
    const before = JSON.stringify(metadataDroppedRegions());
    state.live.meta = {
      status: m.status,
      lastOplogIndex: idxOf(m.lastOplogIndex),
      retryCount: m.retryCount,
      componentRevision: m.componentRevision,
      pendingInvocationCount: m.pendingInvocationCount,
      lastError: m.lastError,
      skippedRegions: m.skippedRegions || [],
      deletedRegions: m.deletedRegions || [],
    };
    if (JSON.stringify(metadataDroppedRegions()) !== before && state.entries.length)
      setEntries(state.entries, { keepScroll: true });
    if (
      state.live.hasMore &&
      !state.live.serverQuery &&
      state.live.hi >= state.live.meta.lastOplogIndex
    )
      state.live.hasMore = false;
    renderLiveBar();
    drawMinimap();
  } catch (e) {
    toast('Could not load agent metadata: ' + e.message);
  }
}
// Loads a fresh window starting at `from` (or the start), optionally filtered by a server query.
async function loadWindow(params) {
  const L = state.live;
  if (L.loading) return;
  setLoading(true);
  try {
    const query = params.query || null;
    const from = params.from || null;
    const { page, entries, coverage } = await fetchEntries({ from, query }, () => true);
    L.serverQuery = query;
    L.from = from;
    $('#squery').value = query || '';
    if (EXPORT) {
      L.coverage = coverage;
      renderExportBanner(state.exportHeader, L.coverage);
    }
    L.lo = entries.length ? entries[0].index : L.from || 1;
    L.hi = entries.length ? entries[entries.length - 1].index : L.lo - 1;
    updateHasMore(page);
    state.openKeys.clear();
    state.forceOpen = null;
    setEntries(entries);
    $('#list').scrollTop = 0;
  } catch (e) {
    toast('Loading failed: ' + e.message);
  } finally {
    setLoading(false);
  }
}
async function loadMore() {
  const L = state.live;
  if (!L || L.loading || !L.hasMore) return;
  setLoading(true);
  try {
    const { page, entries, coverage } = await fetchEntries(
      { from: L.from, cursor: L.next, query: L.serverQuery },
      (e) => e.index > L.hi
    );
    if (EXPORT) {
      L.coverage = mergeCoverage(L.coverage, coverage);
      renderExportBanner(state.exportHeader, L.coverage);
    }
    if (entries.length) L.hi = entries[entries.length - 1].index;
    updateHasMore(page);
    if (entries.length) setEntries(state.entries.concat(entries), { keepScroll: true });
    else renderLiveBar();
  } catch (e) {
    toast('Loading failed: ' + e.message);
  } finally {
    setLoading(false);
  }
}
// Prepends the page before the loaded window. Only available without a server query, because
// query results are sparse and have no contiguous "before".
async function loadEarlier() {
  const L = state.live;
  if (!L || L.loading || L.lo <= 1 || L.serverQuery) return;
  setLoading(true);
  try {
    const from = Math.max(1, L.lo - L.pageSize);
    const collected = [];
    let cursor = null;
    for (let guard = 0; guard < 50; guard++) {
      const page = await fetchPage({ from, cursor, query: null });
      const got = pageEntries(page);
      if (EXPORT) {
        L.coverage = mergeCoverage(L.coverage, coverageBefore(page.coverage, L.lo));
        renderExportBanner(state.exportHeader, L.coverage);
      }
      collected.push(...got.filter((e) => e.index < L.lo));
      cursor = page.next || null;
      if (!cursor || !got.length || got[got.length - 1].index >= L.lo - 1) break;
    }
    if (collected.length) {
      const anchor = L.lo;
      L.lo = collected[0].index;
      L.from = L.lo;
      setEntries(collected.concat(state.entries), { anchorIndex: anchor });
    } else {
      L.lo = from;
      renderLiveBar();
    }
  } catch (e) {
    toast('Loading failed: ' + e.message);
  } finally {
    setLoading(false);
  }
}
// Appends entries written after the loaded window, used by follow mode.
async function pollNewEntries() {
  const L = state.live;
  if (!L || L.loading || L.serverQuery) return;
  if (L.hasMore) {
    await loadMore();
    return;
  }
  setLoading(true);
  try {
    const page = await fetchPage({ from: L.hi + 1, query: null });
    const entries = pageEntries(page).filter((e) => e.index > L.hi);
    if (EXPORT && entries.length) {
      L.coverage = mergeCoverage(L.coverage, page.coverage);
      renderExportBanner(state.exportHeader, L.coverage);
    }
    if (entries.length) L.hi = entries[entries.length - 1].index;
    updateHasMore(page);
    if (entries.length) {
      setEntries(state.entries.concat(entries), { keepScroll: true });
      if (L.follow) $('#sentinel').scrollIntoView({ block: 'end' });
    }
  } catch (e) {
    toast('Polling failed: ' + e.message);
  } finally {
    setLoading(false);
  }
  refreshAgent();
}
function showContext(index) {
  loadWindow({ from: Math.max(1, index - 25), query: null }).then(() => goTo(index, true));
}
function renderLiveBar() {
  if (!LIVE) return;
  const L = state.live;
  const m = L.meta || {};
  const bar = $('#livebar');
  bar.replaceChildren();
  bar.append(h('span', { class: 'pill live' }, 'live'));
  if (m.status)
    bar.append(
      h(
        'span',
        {
          class: 'pill status-' + m.status,
          title: m.lastError ? 'last error: ' + m.lastError : '',
        },
        m.status +
          (m.retryCount ? ` · ${m.retryCount} retries` : '') +
          (m.pendingInvocationCount ? ` · ${m.pendingInvocationCount} pending` : '')
      )
    );
  const total = m.lastOplogIndex != null ? ` of #${m.lastOplogIndex}` : '';
  bar.append(
    h(
      'span',
      null,
      L.serverQuery
        ? `${state.entries.length} hits for `
        : `loaded #${L.lo || '–'} – #${L.hi || '–'}${total}`,
      L.serverQuery ? h('code', null, L.serverQuery) : null,
      L.hasMore ? ' (more available)' : ''
    )
  );
  bar.append(
    h(
      'button',
      {
        disabled: L.lo <= 1 || L.serverQuery || L.loading ? '' : null,
        onclick: loadEarlier,
        title: 'load the page before the loaded window',
      },
      '◀ earlier'
    )
  );
  bar.append(
    h(
      'button',
      {
        disabled: !L.hasMore || L.loading ? '' : null,
        onclick: loadMore,
        title: 'load the next page',
      },
      'more ▶'
    )
  );
  bar.append(
    h(
      'button',
      {
        disabled: L.loading ? '' : null,
        onclick: () => {
          refreshAgent();
          if (!L.serverQuery) pollNewEntries();
        },
        title: 'refresh the agent status and load new entries',
      },
      '⟳'
    )
  );
  bar.append(
    h(
      'label',
      { title: 'poll for new entries every 2 seconds' },
      h('input', {
        type: 'checkbox',
        ...(L.follow ? { checked: '' } : {}),
        onchange: (ev) => {
          L.follow = ev.target.checked;
          if (L.follow) pollNewEntries();
        },
      }),
      ' follow'
    )
  );
  if (L.loading) bar.append(h('span', { class: 'busy' }, 'loading…'));
}
function initLive(doc) {
  LIVE = true;
  if (EXPORT) {
    state.exportHeader = doc.header || {};
    state.meta = exportMeta(state.exportHeader);
    renderExportBanner(state.exportHeader, null);
  } else state.meta = docMeta(doc);
  state.live = {
    pageSize: Math.max(1, Number(doc.pageSize) || 100),
    lo: 0,
    hi: 0,
    from: doc.from || null,
    next: null,
    hasMore: false,
    serverQuery: doc.query || null,
    loading: false,
    follow: false,
    meta: null,
    coverage: null,
  };
  $('#livebar').classList.remove('hidden');
  $('#sq-wrap').classList.remove('hidden');
  $('#btn-load').classList.add('hidden');
  $('#squery').value = state.live.serverQuery || '';
  $('#squery').addEventListener('keydown', (ev) => {
    if (ev.key === 'Enter') loadWindow({ from: null, query: ev.target.value.trim() });
  });
  $('#btn-sq-clear').addEventListener('click', () => loadWindow({ from: null, query: null }));
  setInterval(() => {
    if (state.live.follow) pollNewEntries();
  }, 2000);
  refreshAgent().finally(() =>
    loadWindow({ from: state.live.from, query: state.live.serverQuery })
  );
}
function parseDump(text) {
  text = text.trim();
  try {
    const j = JSON.parse(text);
    return j;
  } catch (e) {}
  // Newline-delimited documents, as emitted by `--format json`.
  const out = [];
  let depth = 0;
  let start = -1;
  let inStr = false;
  let escp = false;
  for (let i = 0; i < text.length; i++) {
    const ch = text[i];
    if (inStr) {
      if (escp) escp = false;
      else if (ch === '\\') escp = true;
      else if (ch === '"') inStr = false;
      continue;
    }
    if (ch === '"') inStr = true;
    else if (ch === '{') {
      if (depth++ === 0) start = i;
    } else if (ch === '}') {
      if (--depth === 0 && start >= 0) {
        try {
          out.push(JSON.parse(text.slice(start, i + 1)));
        } catch (e) {}
        start = -1;
      }
    }
  }
  return out;
}
function loadFile(file) {
  if (LIVE) {
    toast('File imports are not available in live mode. Open a dump viewer to load a file.');
    return;
  }
  file.text().then((t) => {
    const doc = parseDump(t);
    const n = normalize(doc).length;
    if (!n) {
      toast('No oplog entries found in ' + file.name);
      return;
    }
    EXPORT = false;
    hideExportBanner();
    if (GRAPH) {
      GRAPH = null;
      $('#h-agentpick').remove();
    }
    state.meta = { agentId: file.name };
    load(doc);
    toast(`Loaded ${n} entries from ${file.name}`);
  });
}

// ---------------------------------------------------------------------------
// Wiring.
// ---------------------------------------------------------------------------
function init() {
  new IntersectionObserver(
    (es) => {
      if (!es[0].isIntersecting) return;
      if (renderCursor < topLevel.length) renderMore();
      else if (LIVE && state.live.hasMore && !state.live.loading) loadMore();
    },
    { root: $('#list'), rootMargin: '600px' }
  ).observe($('#sentinel'));
  const raw = $('#oplog-data').textContent;
  let doc = {};
  try {
    doc = JSON.parse(raw);
  } catch (e) {
    doc = {};
  }
  setupMinimap();
  const theme =
    localStorage.getItem('golem-oplog-theme') ||
    (matchMedia('(prefers-color-scheme: light)').matches ? 'light' : 'dark');
  document.documentElement.dataset.theme = theme;
  if (doc.mode === 'live') initLive(doc);
  else if (doc.mode === 'export') initExport(doc);
  else if (doc.mode === 'liveexport') {
    EXPORT = true;
    initLive(doc);
  } else load(doc);
  $('#btn-oplog').addEventListener('click', () => setTraceMode(false));
  let deb;
  $('#search').addEventListener('input', (ev) => {
    state.q = ev.target.value.trim().toLowerCase();
    clearTimeout(deb);
    deb = setTimeout(renderList, 180);
  });
  $('#btn-trace').addEventListener('click', () => {
    clearTimeout(deb);
    if (state.root) renderList();
    setTraceMode(true);
  });
  $('#cb-hints').addEventListener('change', (ev) => {
    state.hints = ev.target.checked;
    renderList();
  });
  $('#loglevel').addEventListener('change', (ev) => {
    state.minLog = ev.target.selectedIndex;
    renderList();
  });
  $('#idx-from').addEventListener('change', (ev) => {
    state.from = ev.target.value ? Number(ev.target.value) : null;
    renderList();
  });
  $('#idx-to').addEventListener('change', (ev) => {
    state.to = ev.target.value ? Number(ev.target.value) : null;
    renderList();
  });
  $('#cb-rel').addEventListener('change', (ev) => {
    state.rel = ev.target.checked;
    renderList();
  });
  $('#btn-expand').addEventListener('click', () => setAllOpen(true));
  $('#btn-collapse').addEventListener('click', () => setAllOpen(false));
  $('#btn-sidebar').addEventListener('click', () => {
    $('#main').classList.toggle('nosidebar');
    $('#sidebar').classList.toggle('hidden');
    $('#btn-sidebar').classList.toggle('active');
    drawMinimap();
  });
  $('#btn-theme').addEventListener('click', () => {
    const t = document.documentElement.dataset.theme === 'light' ? 'dark' : 'light';
    document.documentElement.dataset.theme = t;
    localStorage.setItem('golem-oplog-theme', t);
    drawMinimap();
  });
  $('#btn-help').addEventListener('click', () => $('#help').classList.toggle('on'));
  $('#btn-load').addEventListener('click', () => $('#file').click());
  $('#file').addEventListener('change', (ev) => {
    if (ev.target.files[0]) loadFile(ev.target.files[0]);
    ev.target.value = '';
  });
  for (const b of document.querySelectorAll('#sidebar .tabs button'))
    b.addEventListener('click', () => {
      for (const x of document.querySelectorAll('#sidebar .tabs button'))
        x.classList.toggle('active', x === b);
      for (const p of document.querySelectorAll('#sidebar .pane'))
        p.classList.toggle('hidden', p.id !== 'pane-' + b.dataset.pane);
    });
  document.addEventListener('dragover', (ev) => {
    ev.preventDefault();
    $('#drop').classList.add('on');
  });
  document.addEventListener('dragleave', (ev) => {
    if (!ev.relatedTarget) $('#drop').classList.remove('on');
  });
  document.addEventListener('drop', (ev) => {
    ev.preventDefault();
    $('#drop').classList.remove('on');
    if (ev.dataTransfer.files[0]) loadFile(ev.dataTransfer.files[0]);
  });
  document.addEventListener('keydown', (ev) => {
    if (ev.target.matches('input, select, textarea')) {
      if (ev.key === 'Escape') ev.target.blur();
      return;
    }
    if (traceState.mode) {
      if (['j', 'k', 'ArrowDown', 'ArrowUp'].includes(ev.key)) {
        const rows = [...$('#trace').querySelectorAll('[data-trace-key]')];
        const i = rows.findIndex((x) => x.dataset.traceKey === traceState.selected),
          dir = ['j', 'ArrowDown'].includes(ev.key) ? 1 : -1;
        const row = rows[Math.max(0, Math.min(rows.length - 1, i + dir))];
        if (row) {
          row.click();
          document.activeElement.scrollIntoView({ block: 'nearest' });
        }
        ev.preventDefault();
      } else if (ev.key === '/') {
        $('#trace-search').focus();
        ev.preventDefault();
      } else if (ev.key === 't') $('#btn-theme').click();
      else if (ev.key === '?') $('#btn-help').click();
      else if (ev.key === 'Escape') setTraceMode(false);
      return;
    }
    if (ev.target.closest('button, a') && ['Enter', ' '].includes(ev.key)) return;
    const sel = state.selected;
    const rowsEls = () => [...document.querySelectorAll('#rows .node')];
    const move = (dir) => {
      const all = rowsEls();
      if (!all.length) return;
      let i = sel ? all.indexOf(sel.el) : -1;
      i = Math.max(0, Math.min(all.length - 1, i + dir));
      const el = all[i];
      const n = findNode(el);
      if (n) {
        select(el, n);
        el.scrollIntoView({ block: 'nearest' });
      }
    };
    switch (ev.key) {
      case 'j':
      case 'ArrowDown':
        move(1);
        ev.preventDefault();
        break;
      case 'k':
      case 'ArrowUp':
        move(-1);
        ev.preventDefault();
        break;
      case 'Enter':
      case ' ':
        if (sel) {
          toggleDetails(sel.el, sel.n);
          ev.preventDefault();
        }
        break;
      case 'ArrowRight':
        if (sel && sel.n.kind !== 'entry') toggleGroup(sel.el, sel.n, true);
        break;
      case 'ArrowLeft':
        if (sel && sel.n.kind !== 'entry' && sel.el.classList.contains('open'))
          toggleGroup(sel.el, sel.n, false);
        else if (sel && sel.n.parent && sel.n.parent.kind !== 'root') {
          const pel = elCache.get(nodeKey(sel.n.parent));
          if (pel) {
            select(pel, sel.n.parent);
            pel.scrollIntoView({ block: 'nearest' });
          }
        }
        break;
      case '/':
        $('#search').focus();
        ev.preventDefault();
        break;
      case 'e':
        setAllOpen(true);
        break;
      case 'c':
        setAllOpen(false);
        break;
      case 'h':
        $('#cb-hints').checked = !$('#cb-hints').checked;
        state.hints = $('#cb-hints').checked;
        renderList();
        break;
      case 's':
        $('#btn-sidebar').click();
        break;
      case 't':
        $('#btn-theme').click();
        break;
      case 'g': {
        const v = prompt('Go to oplog index');
        if (v) goTo(Number(v));
        break;
      }
      case '?':
        $('#help').classList.toggle('on');
        break;
      case 'Escape':
        $('#help').classList.remove('on');
        break;
    }
  });
  const followHash = () => {
    if (location.hash.startsWith('#e')) {
      const i = Number(location.hash.slice(2));
      if (i && !(state.selected && state.selected.n.e && state.selected.n.e.index === i)) goTo(i);
    }
  };
  window.addEventListener('hashchange', followHash);
  setTimeout(followHash, 50);
}
function findNode(el) {
  const key = el.dataset.key;
  if (key && key.startsWith('ent')) {
    let found = null;
    const walk = (n) => {
      if (found) return;
      if (n.kind === 'entity' && nodeKey(n) === key) found = n;
      n.children.forEach(walk);
    };
    walk(state.root);
    return found;
  }
  const idx = Number(el.dataset.index);
  const n = state.nodeOf.get(idx);
  return n || null;
}
