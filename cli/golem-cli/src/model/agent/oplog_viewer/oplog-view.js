function searchText(e) {
  if (e._s === undefined) {
    const parts = [e.type, kindInfo(e.type)[0]];
    const walk = (v, d) => {
      if (d > 12 || v == null) return;
      if (isTyped(v)) {
        parts.push(nodeToText(decodeTyped(v), 2000));
        return;
      }
      if (typeof v === 'object') {
        if (Array.isArray(v)) {
          if (!looksLikeBytes(v)) v.forEach((x) => walk(x, d + 1));
        } else
          for (const [k, x] of Object.entries(v)) {
            parts.push(k);
            walk(x, d + 1);
          }
      } else parts.push(String(v));
    };
    if (EXPORT && e.report) {
      const plain = (v, d) => {
        if (d > 12 || v == null || isReportNode(v)) return;
        if (typeof v === 'object') {
          if (Array.isArray(v)) v.forEach((x) => plain(x, d + 1));
          else
            for (const [k, x] of Object.entries(v)) {
              parts.push(k);
              plain(x, d + 1);
            }
        } else parts.push(String(v));
      };
      plain(e.entry, 0);
      plain(e.attribution, 0);
      parts.push(
        reportNodeText(e.reportBody, 4000, true),
        reportNodeText(e.reportAttribution, 1000, true)
      );
    } else {
      walk(e.entry, 0);
      walk(e.attribution, 0);
    }
    e._s = parts.join(' ').toLowerCase();
  }
  return e._s;
}
function entryVisible(e) {
  const [, cat] = kindInfo(classOf(e));
  if (!state.cats.has(cat)) return false;
  if (state.types && !state.types.has(e.type)) return false;
  if (!state.hints && isHint(classOf(e)) && classOf(e) !== 'Error') return false;
  if (e.type === 'Log' && LOG_LEVELS.indexOf(e.entry.level) < state.minLog) return false;
  if (state.from != null && e.index < state.from) return false;
  if (state.to != null && e.index > state.to) return false;
  if (state.q && !searchText(e).includes(state.q)) return false;
  return true;
}
// Count visible entries in a subtree (a group is shown when any member is visible).
function computeVisible(n) {
  let c = 0;
  if (n.e && entryVisible(n.e)) c++;
  for (const k of n.children) c += computeVisible(k);
  for (const k of n.members) c += computeVisible(k);
  n.vis = c;
  return c;
}
function rowTime(e, prevTs) {
  const d = prevTs != null && !isNaN(e.ts) ? e.ts - prevTs : null;
  return h(
    'span',
    { class: 'time', title: e.entry.timestamp },
    fmtTime(e.ts, state.rel),
    d != null && d > 0 ? h('span', { class: 'd' }, '+' + fmtDur(d)) : null
  );
}
function badge(t, c) {
  const [label, cat] = kindInfo(t);
  return h('span', { class: 'badge', style: `--c:${catColor(c || cat)}` }, label);
}
function attrTag(e) {
  if (e.attribution && e.attribution.type === 'Entity') {
    const inv = e.attribution.invocation;
    return h(
      'span',
      {
        class: 'tag attr',
        title: 'executed by ' + inv.entity.kind + ' ' + fieldText(inv.entity.name),
      },
      fieldText(inv.entity.name, EXPORT ? 40 : undefined)
    );
  }
  return null;
}
function nodeKey(n) {
  return n.kind === 'entity' ? 'ent' + idxOf(n.inv.startIndex) : n.e ? n.e.index : 'root';
}

function groupHeader(n) {
  const e = n.e;
  const parts = [];
  let cls = 'row';
  let right = [];
  if (n.kind === 'invocation') {
    const inv = e.entry.invocation;
    const inp = invocationInput(inv);
    parts.push(
      badge(e.type),
      h(
        'span',
        { class: 'sum' },
        span('fn', invocationName(inv)),
        inp ? span('val', '(' + typedText(inp, 100) + ')') : null,
        n.result
          ? (() => {
              const r = n.result.entry.result;
              const err = invocationError(n);
              const out = resultOutput(r);
              return err
                ? [span('err', ' ✗ ' + trunc(err, 80))]
                : out
                  ? [arrow(), span('val', typedText(out, 80))]
                  : [arrow(), span('ok', 'ok')];
            })()
          : span(
              'val',
              n.returned ? ' · export returned; result not loaded' : ' · result not loaded'
            )
      )
    );
    right.push(h('span', { class: 'tag dur' }, n.end ? fmtDur(n.end.ts - e.ts) : 'end unknown'));
    const fuel = (n.end || n.result)?.entry.consumedFuel;
    if (fuel)
      right.push(
        h('span', { class: 'tag fuel', title: 'consumed fuel' }, '⛽ ' + fieldText(fuel, 40))
      );
    const errs = countErrors(n);
    if (errs) right.push(h('span', { class: 'tag warn' }, errs + ' error' + (errs > 1 ? 's' : '')));
    right.push(h('span', { class: 'tag' }, n.vis + ' entries'));
  } else if (n.kind === 'host') {
    const p = e.entry;
    const end = n.end;
    parts.push(
      badge(end ? (end.type === 'Cancelled' ? 'Cancelled' : 'Start') : 'Start'),
      h(
        'span',
        { class: 'sum' },
        span('fn', p.functionName),
        span('val', '(' + typedText(p.request, 90) + ')'),
        end
          ? end.type === 'Cancelled'
            ? [
                span('err', ' ✗ cancelled'),
                end.entry.partial != null
                  ? span('val', ' partial: ' + typedText(end.entry.partial, 60))
                  : null,
              ]
            : end.entry.response != null
              ? [arrow(), span('val', typedText(end.entry.response, 110))]
              : [arrow(), span('ok', 'done')]
          : span(
              beyondWindow() ? 'val' : 'err',
              beyondWindow() ? ' · end not loaded yet' : ' · no end recorded'
            )
      )
    );
    if (end) right.push(h('span', { class: 'tag dur' }, fmtDur(end.ts - e.ts)));
    right.push(
      h('span', { class: 'tag', title: 'durable function type' }, dft(p.durableFunctionType))
    );
    if (n.completion)
      right.push(
        h(
          'span',
          {
            class: 'tag ' + (n.completion.type === 'CompletionDiscarded' ? 'warn' : ''),
            title: n.completion.type,
          },
          n.completion.type === 'CompletionDiscarded' ? 'discarded' : 'delivered'
        )
      );
    if (n.frames.length) right.push(h('span', { class: 'tag' }, n.frames.length + ' frames'));
    if (p.observationalOwner != null) right.push(h('span', { class: 'tag' }, 'observational'));
    if (p.denial != null)
      right.push(h('span', { class: 'tag warn', title: fieldText(p.denial) }, 'denied'));
    if (end) right.push(h('span', { class: 'tag', title: 'end entry index' }, '→ #' + end.index));
  } else if (n.kind === 'entity') {
    const inv = n.inv;
    const op = inv.operation;
    parts.push(
      h(
        'span',
        { class: 'badge', style: `--c:${catColor('plugin')}` },
        inv.entity.kind === 'toolMiddleware' ? 'MIDDLEWARE' : 'TOOL'
      ),
      h(
        'span',
        { class: 'sum' },
        span('fn', fieldText(inv.entity.name, EXPORT ? 60 : undefined)),
        op && op.type === 'Tool'
          ? span(
              'val',
              ' ' + (EXPORT ? pathText(op.commandPath) : (op.commandPath || []).join(' '))
            )
          : null,
        span(
          'val',
          ` · ${inv.callMode.replace(/([a-z])([A-Z])/g, '$1 $2').toLowerCase()} · start #${idxOf(inv.startIndex)}`
        )
      )
    );
    right.push(h('span', { class: 'tag' }, n.vis + ' entries'));
  }
  return { parts, cls, right };
}
// In live mode an open group may simply continue past the loaded window.
function beyondWindow() {
  return LIVE && state.live.hasMore;
}
function countErrors(n) {
  let c = 0;
  if (n.e && n.e.type === 'Error') c++;
  for (const k of n.children) c += countErrors(k);
  return c;
}

function renderNodeEl(n, prev) {
  const isGroup = n.kind !== 'entry';
  const e = n.e;
  const el = h('div', {
    class: 'node ' + (isGroup ? 'group ' + n.kind : 'entry'),
    'data-key': nodeKey(n),
  });
  if (e) {
    el.dataset.index = e.index;
    if (e.dropped) {
      el.classList.add('dropped');
      el.title = 'ignored during replay (dropped by #' + e.dropped + ')';
    }
    if (isHint(classOf(e))) el.classList.add('hint');
    if (e.type === 'Log') {
      if (['Error', 'Critical', 'Stderr'].includes(e.entry.level)) el.classList.add('err-level');
      else if (e.entry.level === 'Warn') el.classList.add('warn-level');
    }
  }
  el.style.setProperty('--c', catColor(e ? kindInfo(classOf(e))[1] : 'plugin'));
  if (e && e.revision != null && e.type === 'SuccessfulUpdate')
    el.append(h('div', { class: 'divider' }, `component revision ${e.revision} from here`));
  const row = h('div', { class: 'row' });
  const caret = h('span', { class: 'caret' }, isGroup ? '▶' : '');
  row.append(
    h('span', { class: 'idx' }, caret, e ? '#' + e.index : ''),
    e ? rowTime(e, prev.ts) : h('span', { class: 'time' })
  );
  if (isGroup) {
    const { parts, right } = groupHeader(n);
    row.append(
      h('span', { class: 'kind' }, parts[0]),
      parts[1],
      h('span', { class: 'right' }, ...right, attrTag(e || { attribution: null }))
    );
  } else {
    const right = [];
    if (
      (e.type === 'AgentInvocationFinished' || e.type === 'AgentInvocationSettled') &&
      e.entry.consumedFuel
    )
      right.push(h('span', { class: 'tag fuel' }, '⛽ ' + fieldText(e.entry.consumedFuel, 40)));
    if (e.type === 'Error') right.push(h('span', { class: 'tag warn' }, 'attempt ' + e.attempt));
    const a = attrTag(e);
    if (a) right.push(a);
    if (state.live && state.live.serverQuery)
      right.push(
        h(
          'span',
          {
            class: 'tag ctx',
            title: 'load the oplog around this entry',
            onclick: (ev) => {
              ev.stopPropagation();
              showContext(e.index);
            },
          },
          'context'
        )
      );
    row.append(
      h('span', { class: 'kind' }, badge(e.type, kindInfo(classOf(e))[1])),
      h('span', { class: 'sum' }, ...summary(e)),
      h('span', { class: 'right' }, ...right)
    );
  }
  // The chips of a graph export go on a line of their own, so that the summary keeps its width.
  const chips = e ? graphChips(n.end ? [e.index, n.end.index] : [e.index]) : [];
  if (chips.length) row.append(h('span', { class: 'graphchips' }, ...chips));
  el.append(row);
  if (e) prev.ts = e.ts;
  row.addEventListener('click', (ev) => {
    if (ev.target.closest('.idxlink, button, a')) return;
    select(el, n);
    if (isGroup && ev.target.closest('.caret')) toggleGroup(el, n);
    else toggleDetails(el, n);
  });
  if (isGroup) {
    const key = nodeKey(n);
    const open = state.openKeys.has(key) ? state.openKeys.get(key) : defaultOpen(n);
    if (open) {
      el.classList.add('open');
      el.append(renderChildren(n, prev));
    }
  }
  elCache.set(nodeKey(n), el);
  return el;
}
function defaultOpen(n) {
  if (state.forceOpen !== null) return state.forceOpen;
  if (n.kind === 'host') return false;
  if (n.kind === 'invocation') return state.expandedDefault;
  return true;
}
function renderChildren(n, prev) {
  const c = h('div', { class: 'children' });
  const p = prev || { ts: n.e ? n.e.ts : null };
  const all = n.members.length
    ? [...n.children, ...n.members].sort(
        (a, b) =>
          (a.e ? a.e.index : idxOf(a.inv.startIndex)) - (b.e ? b.e.index : idxOf(b.inv.startIndex))
      )
    : n.children;
  for (const k of all) if (k.vis > 0) c.append(renderNodeEl(k, p));
  return c;
}
function toggleGroup(el, n, force) {
  const open = force !== undefined ? force : !el.classList.contains('open');
  state.openKeys.set(nodeKey(n), open);
  el.classList.toggle('open', open);
  const existing = el.querySelector(':scope > .children');
  if (open && !existing) el.append(renderChildren(n));
  if (!open && existing) existing.remove();
}
function toggleDetails(el, n) {
  if (!n.e) {
    toggleGroup(el, n);
    return;
  }
  const existing = el.querySelector(':scope > .details');
  if (existing) {
    existing.remove();
    return;
  }
  const d = detailFields(n.e);
  el.querySelector(':scope > .row').after(d);
}
function select(el, n) {
  if (state.selected && state.selected.el) state.selected.el.classList.remove('selected');
  state.selected = { el, n };
  el.classList.add('selected');
  if (n.e) history.replaceState(null, '', '#e' + n.e.index);
}

let renderCursor = 0;
let topLevel = [];
function renderList() {
  elCache = new Map();
  const rows = $('#rows');
  rows.replaceChildren();
  computeVisible(state.root);
  topLevel = state.root.children.filter((k) => k.vis > 0);
  renderCursor = 0;
  renderMore();
  const total = state.entries.length;
  const vis = state.root.vis;
  $('#matchinfo').textContent = vis === total ? `${total} entries` : `${vis} of ${total} entries`;
  if (!topLevel.length)
    rows.append(
      h(
        'div',
        { class: 'empty' },
        total ? 'No entries match the current filters.' : 'No oplog entries.'
      )
    );
}
function renderMore() {
  const rows = $('#rows');
  const frag = document.createDocumentFragment();
  const prev = { ts: renderCursor > 0 ? lastTs(topLevel[renderCursor - 1]) : null };
  const end = Math.min(topLevel.length, renderCursor + 200);
  for (; renderCursor < end; renderCursor++)
    frag.append(renderNodeEl(topLevel[renderCursor], prev));
  rows.append(frag);
}
function lastTs(n) {
  let last = n.e ? n.e.ts : null;
  if (n.end) last = n.end.ts;
  for (const k of n.children) {
    const t = lastTs(k);
    if (t != null) last = t;
  }
  return last;
}

function ensureRendered(n) {
  const chain = [];
  for (let p = n; p && p.kind !== 'root'; p = p.parent) chain.push(p);
  chain.reverse();
  // Render top level up to the ancestor.
  const top = chain[0];
  const ti = topLevel.indexOf(top);
  if (ti < 0) return null;
  while (renderCursor <= ti) renderMore();
  let el = null;
  for (const p of chain) {
    el = elCache.get(nodeKey(p));
    if (!el) return null;
    if (p !== n && p.kind !== 'entry') toggleGroup(el, p, true);
  }
  return el;
}
function goTo(index, loaded) {
  if (traceState.mode) setTraceMode(false);
  index = Number(index);
  const n = state.nodeOf.get(index);
  if (!n) {
    if (LIVE && !loaded) {
      loadWindow({ from: index, query: null }).then(() => goTo(index, true));
      return;
    }
    toast(
      LIVE ? 'Entry #' + index + ' does not exist' : 'Entry #' + index + ' is not in this dump'
    );
    return;
  }
  const check = computeVisible(n) > 0 && chainVisible(n);
  if (!check) {
    clearFilters();
    renderList();
  }
  const el = ensureRendered(n);
  if (!el) {
    toast('Could not reveal #' + index);
    return;
  }
  select(el, n);
  el.scrollIntoView({ block: 'center' });
  el.classList.remove('flash');
  void el.offsetWidth;
  el.classList.add('flash');
}
function chainVisible(n) {
  for (let p = n; p && p.kind !== 'root'; p = p.parent) if (!(p.vis > 0)) return false;
  return true;
}
function clearFilters() {
  state.cats = new Set(CATEGORIES);
  state.types = null;
  state.hints = true;
  state.minLog = 0;
  state.q = '';
  state.from = null;
  state.to = null;
  $('#search').value = '';
  $('#cb-hints').checked = true;
  $('#loglevel').selectedIndex = 0;
  $('#idx-from').value = '';
  $('#idx-to').value = '';
  renderChips();
  toast('Filters cleared');
}
function setAllOpen(open) {
  state.forceOpen = open;
  state.openKeys.clear();
  renderList();
}

// ---------------------------------------------------------------------------
// Toolbar, chips, minimap, sidebar.
// ---------------------------------------------------------------------------
function renderChips() {
  const counts = {};
  for (const e of state.entries) {
    const c = kindInfo(classOf(e))[1];
    counts[c] = (counts[c] || 0) + 1;
  }
  const el = $('#chips');
  el.replaceChildren();
  for (const c of CATEGORIES) {
    if (!counts[c]) continue;
    const chip = h(
      'span',
      {
        class: 'chip' + (state.cats.has(c) ? '' : ' off'),
        style: `--c:${catColor(c)}`,
        title: 'click: toggle · shift+click: only this',
      },
      h('span', { class: 'dot' }),
      c,
      h('span', { class: 'n' }, counts[c])
    );
    chip.addEventListener('click', (ev) => {
      if (ev.shiftKey) {
        state.cats =
          state.cats.size === 1 && state.cats.has(c) ? new Set(CATEGORIES) : new Set([c]);
      } else {
        if (state.cats.has(c)) state.cats.delete(c);
        else state.cats.add(c);
      }
      state.types = null;
      renderChips();
      renderList();
    });
    el.append(chip);
  }
  if (state.types)
    el.append(
      h(
        'span',
        {
          class: 'chip',
          style: '--c:var(--accent)',
          onclick: () => {
            state.types = null;
            renderChips();
            renderList();
          },
        },
        h('span', { class: 'dot' }),
        'type: ' + [...state.types].join(', '),
        ' ✕'
      )
    );
}
function drawMinimap() {
  const canvas = $('#minimap canvas');
  const W = canvas.clientWidth;
  const H = 34;
  canvas.width = W * devicePixelRatio;
  canvas.height = H * devicePixelRatio;
  const ctx = canvas.getContext('2d');
  ctx.scale(devicePixelRatio, devicePixelRatio);
  ctx.clearRect(0, 0, W, H);
  const n = state.entries.length;
  if (!n) return;
  const cs = getComputedStyle(document.documentElement);
  const colors = {};
  for (const c of CATEGORIES) colors[c] = cs.getPropertyValue('--c-' + c).trim();
  const px = Math.max(1, W / n);
  // In live mode a thin bar at the bottom shows where the loaded window lies in the whole oplog.
  const H2 = LIVE ? H - 5 : H;
  if (LIVE && state.live.meta && state.live.meta.lastOplogIndex) {
    const last = state.live.meta.lastOplogIndex;
    ctx.fillStyle = colors.lifecycle;
    ctx.globalAlpha = 0.25;
    ctx.fillRect(0, H - 4, W, 4);
    ctx.globalAlpha = 1;
    ctx.fillStyle = cs.getPropertyValue('--accent').trim();
    const x0 = ((state.live.lo - 1) / last) * W;
    const x1 = (state.live.hi / last) * W;
    ctx.fillRect(x0, H - 4, Math.max(2, x1 - x0), 4);
  }
  // Shade only invocation intervals with a recorded execution end.
  const positions = new Map(state.entries.map((e, i) => [e.index, i]));
  ctx.fillStyle = colors.invocation;
  ctx.globalAlpha = 0.18;
  for (const invocation of state.relationships.invocations) {
    if (!invocation.executionEnd) continue;
    const i = positions.get(invocation.e.index),
      j = positions.get(invocation.executionEnd.index);
    ctx.fillRect((i / n) * W, 0, Math.max(1, ((j - i + 1) / n) * W), H2);
  }
  ctx.globalAlpha = 1;
  // Entries remain visible whether or not their invocation has a known end.
  for (let i = 0; i < n; i++) {
    const e = state.entries[i];
    const [, cat] = kindInfo(classOf(e));
    const x = (i / n) * W;
    const tall = cat === 'error' || cat === 'update' || cat === 'invocation';
    ctx.fillStyle = colors[cat] || '#888';
    ctx.fillRect(x, tall ? 4 : 12, Math.max(px, 1), tall ? H2 - 8 : H2 - 20);
  }
}
function setupMinimap() {
  const mm = $('#minimap');
  const tip = $('#mmtip');
  const at = (ev) => {
    const r = mm.getBoundingClientRect();
    const i = Math.min(
      state.entries.length - 1,
      Math.max(0, Math.floor(((ev.clientX - r.left) / r.width) * state.entries.length))
    );
    return state.entries[i];
  };
  mm.addEventListener('mousemove', (ev) => {
    const e = at(ev);
    if (!e) return;
    tip.style.display = 'block';
    tip.style.left = ev.clientX - mm.getBoundingClientRect().left + 10 + 'px';
    tip.style.top = '36px';
    tip.textContent = `#${e.index} ${kindInfo(e.type)[0]} · ${fmtTime(e.ts)}`;
  });
  mm.addEventListener('mouseleave', () => (tip.style.display = 'none'));
  mm.addEventListener('click', (ev) => {
    const e = at(ev);
    if (e) goTo(e.index);
  });
  window.addEventListener('resize', drawMinimap);
}
function renderSidebar() {
  // Stats
  const byType = {};
  let fuel = 0;
  let tokenizedFuel = 0;
  let errors = 0;
  let invocations = 0;
  let logs = 0;
  for (const e of state.entries) {
    byType[e.type] = (byType[e.type] || 0) + 1;
    if (e.type === 'AgentInvocationFinished' || e.type === 'AgentInvocationSettled') {
      const f = numOf(e.entry.consumedFuel);
      if (f != null) fuel += f;
      else if (e.entry.consumedFuel != null) tokenizedFuel++;
    }
    if (e.type === 'AgentInvocationStarted') invocations++;
    if (e.type === 'Error') errors++;
    if (e.type === 'Log') logs++;
  }
  const first = state.entries[0];
  const last = state.entries[state.entries.length - 1];
  const stats = $('#pane-stats');
  stats.replaceChildren();
  const tbl = (rows) => {
    const t = h('table');
    for (const [k, v] of rows)
      t.append(h('tr', null, h('td', null, k), h('td', { class: 'num' }, v)));
    return t;
  };
  if (LIVE)
    stats.append(
      h(
        'div',
        { class: 'muted', style: 'margin-top:8px' },
        'Statistics cover the loaded window only.'
      )
    );
  stats.append(
    h('h3', null, 'overview'),
    tbl([
      ['entries', state.entries.length],
      ['index range', first ? `#${first.index} – #${last.index}` : '–'],
      ['time span', first ? fmtDur(last.ts - first.ts) : '–'],
      ['invocations', invocations],
      ['errors', errors],
      ['log entries', logs],
      [
        'fuel consumed',
        (tokenizedFuel && !fuel ? '–' : fuel.toLocaleString()) +
          (tokenizedFuel ? ` · ${tokenizedFuel} tokenized` : ''),
      ],
    ])
  );
  const create = state.entries.find((e) => e.type === 'Create');
  if (create) {
    const p = create.entry;
    stats.append(
      h('h3', null, 'agent'),
      tbl([
        ['mode', p.agentMode || ''],
        ['owner kind', p.ownerKind || ''],
        ['initial revision', p.componentRevision],
        ['component size', bytesText(p.componentSize)],
        ['initial memory', bytesText(p.initialTotalLinearMemorySize)],
        [
          'env vars',
          EXPORT
            ? isReportNode(p.env) && p.env.kind === 'record'
              ? p.env.fields.length
              : countOf(p.env) != null
                ? countOf(p.env)
                : '–'
            : Object.keys(p.env || {}).length,
        ],
        [
          'plugins',
          EXPORT
            ? countOf(p.initialActivePlugins) != null
              ? countOf(p.initialActivePlugins)
              : '–'
            : (p.initialActivePlugins || []).length,
        ],
        [
          'created by',
          EXPORT
            ? fieldText(p.createdBy, 40)
            : (p.createdBy && p.createdBy.value) || JSON.stringify(p.createdBy),
        ],
        ['instance id', EXPORT ? fieldText(p.instanceId, 40) : p.instanceId || ''],
      ])
    );
  }
  stats.append(h('h3', null, 'entries by type · click to filter'));
  const t = h('table');
  for (const [ty, c] of Object.entries(byType).sort((a, b) => b[1] - a[1])) {
    const [label, cat] = kindInfo(ty);
    const r = h(
      'tr',
      {
        class: 'statrow',
        onclick: () => {
          state.types =
            state.types && state.types.has(ty) && state.types.size === 1 ? null : new Set([ty]);
          state.cats = new Set(CATEGORIES);
          renderChips();
          renderList();
        },
      },
      h('td', null, h('span', { class: 'badge', style: `--c:${catColor(cat)}` }, label)),
      h('td', { class: 'num' }, c)
    );
    t.append(r);
  }
  stats.append(t);
  // Invocations timeline
  const tl = $('#pane-timeline');
  tl.replaceChildren();
  const invs = state.root.children.filter((n) => n.kind === 'invocation');
  if (!invs.length) tl.append(h('div', { class: 'muted' }, 'No invocations in this dump.'));
  else {
    const t0 = state.t0;
    const span_ = Math.max(1, state.t1 - t0);
    tl.append(
      h(
        'div',
        { class: 'muted', style: 'margin-bottom:6px' },
        `${invs.length} invocations · bars are positioned on the oplog's time span (${fmtDur(span_)})`
      )
    );
    const g = h('div', { class: 'gantt' });
    for (const n of invs) {
      const s = n.e.ts;
      const en = n.end ? n.end.ts : state.t1;
      const duration = n.end ? fmtDur(en - s) : 'execution end unknown';
      const left = ((s - t0) / span_) * 100;
      const w = Math.max(0.5, ((en - s) / span_) * 100);
      const err = countErrors(n) > 0 || invocationError(n);
      g.append(
        h(
          'div',
          {
            class: 'bar',
            title: `#${n.e.index} ${invocationName(n.e.entry.invocation)} · ${duration}`,
            onclick: () => goTo(n.e.index),
          },
          h('i', {
            class: (err ? 'err ' : '') + (n.end ? '' : 'unknown'),
            style: `left:${left}%;width:${w}%`,
          }),
          h(
            'span',
            null,
            `#${n.e.index} ${invocationName(n.e.entry.invocation)} `,
            h('span', { class: 'muted' }, duration)
          )
        )
      );
    }
    tl.append(g);
  }
  // Console: stdout/stderr fragments stitched together in order.
  const con = $('#pane-console');
  con.replaceChildren();
  const frags = state.entries.filter(
    (e) => e.type === 'Log' && (e.entry.level === 'Stdout' || e.entry.level === 'Stderr')
  );
  const other = state.entries.filter(
    (e) => e.type === 'Log' && e.entry.level !== 'Stdout' && e.entry.level !== 'Stderr'
  );
  if (!frags.length && !other.length)
    con.append(h('div', { class: 'muted' }, 'No log entries in this dump.'));
  if (frags.length) {
    con.append(h('h3', null, 'stdout / stderr · click a fragment to jump'));
    const box = h('div', { class: 'console' });
    for (const e of frags)
      box.append(
        h(
          'span',
          {
            class: e.entry.level === 'Stderr' ? 'stderr' : '',
            title: '#' + e.index + ' ' + fmtTime(e.ts),
            onclick: () => goTo(e.index),
          },
          fieldText(e.entry.message)
        )
      );
    con.append(box);
  }
  if (other.length) {
    con.append(h('h3', null, 'structured logs'));
    const box = h('div', { class: 'console' });
    for (const e of other)
      box.append(
        h(
          'span',
          {
            class: ['Error', 'Critical'].includes(e.entry.level) ? 'stderr' : '',
            onclick: () => goTo(e.index),
          },
          `${fmtTime(e.ts)} [${e.entry.level}] ${e.entry.context ? fieldText(e.entry.context) + ': ' : ''}${fieldText(e.entry.message)}\n`
        )
      );
    con.append(box);
  }
  // About
  const ab = $('#pane-about');
  ab.replaceChildren();
  const m = state.meta;
  ab.append(
    h('h3', null, 'source'),
    EXPORT
      ? tbl([
          [
            'mode',
            LIVE
              ? 'live export (obfuscated pages served by golem-cli)'
              : 'export (obfuscated report)',
          ],
          ['agent', m.agentId || ''],
          ['generated', m.generatedAt ? fmtDate(Date.parse(m.generatedAt)) : ''],
          ['cli version', m.cliVersion || ''],
        ])
      : tbl([
          [
            'mode',
            LIVE
              ? 'live (served by golem-cli, loads pages through the API)'
              : 'static (entries embedded in the page)',
          ],
          ['agent', m.agentId || ''],
          ['component', m.componentName || ''],
          ['component id', m.componentId || ''],
          ['generated', m.generatedAt ? fmtDate(Date.parse(m.generatedAt)) : ''],
          ['cli version', m.cliVersion || ''],
          ['--from', m.from != null ? m.from : '–'],
          ['--query', m.query || '–'],
        ]),
    h('h3', null, 'legend'),
    h(
      'div',
      null,
      CATEGORIES.map((c) =>
        h(
          'div',
          { style: 'margin:2px 0' },
          h('span', { class: 'badge', style: `--c:${catColor(c)}` }, c),
          ' ',
          h('span', { class: 'muted' }, LEGEND[c])
        )
      )
    ),
    h('h3', null, 'notes'),
    h(
      'div',
      { class: 'muted' },
      'Hint entries are not consumed during replay. Entries struck through lie in a dropped or skipped region. A START row is merged with its END / CANCELLED entry; expand it to see stream frames, the end entry and completion markers. Entries executed by a tool entity are nested under the tool invocation.'
    )
  );
}
const LEGEND = {
  invocation: 'agent invocations: start, finish, queue',
  host: 'durable host calls and their completions',
  error: 'failures and retries',
  log: 'stdout, stderr and structured logs',
  region: 'remote transactions',
  lifecycle: 'create, suspend, restart, exit',
  update: 'component updates',
  snapshot: 'state and filesystem snapshots',
  resource: 'resource instances',
  plugin: 'plugins and oplog processors',
  retry: 'retry policies',
  card: 'permission cards and wallet',
  stream: 'durable streams',
};
