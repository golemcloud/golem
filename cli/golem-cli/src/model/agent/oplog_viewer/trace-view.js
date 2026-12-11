const traceState = {
  mode: false,
  invocation: null,
  selected: null,
  tab: 'details',
  query: '',
  focus: false,
  calls: false,
  limit: 300,
  overviewPage: 0,
  eventPage: 0,
};
function setTraceMode(on) {
  traceState.mode = on;
  $('#app').classList.toggle('trace-mode', on);
  $('#trace').classList.toggle('hidden', !on);
  for (const [id, active] of [
    ['btn-oplog', !on],
    ['btn-trace', on],
  ]) {
    $('#' + id).classList.toggle('active', active);
    $('#' + id).setAttribute('aria-pressed', active);
  }
  for (const id of ['btn-expand', 'btn-collapse', 'btn-sidebar'])
    $('#' + id).classList.toggle('hidden', on);
  if (on) renderTrace();
  else drawMinimap();
}
function traceChoose(key) {
  if (key !== traceState.selected) traceState.eventPage = 0;
  traceState.selected = key;
  traceState.focus = false;
  renderTrace();
}
function traceSource(e) {
  setTraceMode(false);
  goTo(e.index);
}
function traceOutcome(n) {
  if (n.kind === 'event') return n.e.type + (n.missingStart ? '; opening Start not loaded' : '');
  if (n.kind === 'invocation')
    return n.result
      ? (invocationError(n) ? 'Failure result recorded' : 'Success result recorded') +
          (n.settled
            ? '; settlement observed'
            : n.executionEnd
              ? '; execution ended'
              : '; execution end unknown')
      : n.settled
        ? 'Settlement observed'
        : 'No result or execution end loaded';
  return n.outcome || (n.callEnd ? 'Call ended; span outcome not recorded' : 'No end loaded');
}
function traceColor(n) {
  if (
    (n.outcome && ['failed', 'denied', 'abandoned', 'cancelled'].includes(n.outcome)) ||
    n.e.type === 'Error' ||
    n.e.type === 'AgentInvocationFailed' ||
    invocationError(n)
  )
    return catColor('error');
  return catColor(
    n.kind === 'invocation' || n.e.type.startsWith('AgentInvocation')
      ? 'invocation'
      : n.e.type === 'Log'
        ? 'log'
        : n.span
          ? 'host'
          : 'lifecycle'
  );
}
function renderTrace(resetOverview = false) {
  if (!traceState.mode) return;
  const model = state.relationships,
    root = $('#trace');
  const scrollTop = root.scrollTop;
  const overviewScroll = resetOverview
    ? 0
    : root.querySelector('.trace-overview-list')?.scrollTop || 0;
  root.replaceChildren();
  if (!model || !state.entries.length) {
    root.append(h('div', { class: 'empty' }, 'No loaded oplog entries.'));
    return;
  }
  const chooseInvocation = (n, control) => {
    traceState.invocation = n ? n.key : 'unattributed';
    traceState.selected = null;
    traceState.focus = false;
    traceState.limit = 300;
    renderTrace();
    root
      .querySelector(
        `[data-invocation-key="${n ? n.key : 'unattributed'}"][data-control="${control}"]`
      )
      ?.focus();
  };
  let inv = model.invocations.find((n) => n.key === traceState.invocation);
  if (!inv && traceState.invocation !== 'unattributed') {
    inv =
      model.invocations.find((n) => !n.historical && n.label !== 'initialize') ||
      model.invocations[0];
    traceState.invocation = inv ? inv.key : 'unattributed';
  }
  const overview = h(
    'div',
    { class: 'trace-overview' },
    h('div', null, 'Agent invocations'),
    h(
      'div',
      { class: 'trace-note' },
      `Loaded window #${state.entries[0].index}–#${state.entries[state.entries.length - 1].index}. Trace uses all loaded records, independently of Oplog filters. Missing boundaries remain unknown.`
    )
  );
  const pageSize = 100;
  const lastPage = Math.max(0, Math.ceil(model.invocations.length / pageSize) - 1);
  traceState.overviewPage = Math.min(traceState.overviewPage, lastPage);
  const pageStart = traceState.overviewPage * pageSize;
  if (lastPage) {
    const page = (delta) => {
      traceState.overviewPage += delta;
      renderTrace(true);
      $('#trace-inv-page').focus();
    };
    overview.append(
      h(
        'div',
        { class: 'trace-tools' },
        h(
          'span',
          { id: 'trace-inv-page', tabindex: '-1' },
          `Invocations ${pageStart + 1}–${Math.min(pageStart + pageSize, model.invocations.length)} of ${model.invocations.length}`
        ),
        h(
          'button',
          { disabled: traceState.overviewPage === 0 ? '' : null, onclick: () => page(-1) },
          'Previous invocations'
        ),
        h(
          'button',
          { disabled: traceState.overviewPage === lastPage ? '' : null, onclick: () => page(1) },
          'Next invocations'
        )
      )
    );
  }
  const overviewList = h('div', { class: 'trace-overview-list' });
  const fullWidth = Math.max(1, model.hi - model.lo);
  for (const n of model.invocations.slice(pageStart, pageStart + pageSize)) {
    const left = Math.max(0, (((n.start ?? model.lo) - model.lo) / fullWidth) * 100),
      end = n.end ?? model.hi;
    const track = h(
      'div',
      { class: 'trace-overview-track' },
      h('button', {
        class: (n === inv ? 'active ' : '') + (n.end == null ? 'unknown' : ''),
        style: `left:min(${left}%, calc(100% - 4px));width:${Math.max(0.2, Math.min(100 - left, ((end - (n.start ?? model.lo)) / fullWidth) * 100))}%`,
        title: traceOutcome(n),
        'data-invocation-key': n.key,
        'data-control': 'bar',
        'aria-label': `Inspect ${n.label} at #${n.e.index}`,
        onclick: () => chooseInvocation(n, 'bar'),
      })
    );
    overviewList.append(
      h(
        'div',
        { class: 'trace-overview-row' },
        h(
          'button',
          {
            class: n === inv ? 'active' : '',
            title: n.label,
            'data-invocation-key': n.key,
            'data-control': 'label',
            onclick: () => chooseInvocation(n, 'label'),
          },
          '#' + n.e.index + ' ' + (n.historical ? '[reverted] ' : '') + n.label
        ),
        track
      )
    );
  }
  overview.append(overviewList);
  const unowned =
    model.calls.filter((n) => !n.owner).length + model.events.filter((x) => !x.owner).length;
  if (unowned)
    overview.append(
      h(
        'button',
        {
          class: !inv ? 'active' : '',
          'data-invocation-key': 'unattributed',
          'data-control': 'label',
          onclick: () => chooseInvocation(null, 'label'),
        },
        'Agent-level / unresolved ownership (' + unowned + ')'
      )
    );
  root.append(overview);
  overviewList.scrollTop = overviewScroll;
  const owned = model.calls.filter((n) => n.owner === (inv || null));
  const markers = model.events
    .filter(
      (x) =>
        x.owner === (inv || null) &&
        ([
          'AgentInvocationReturned',
          'AgentInvocationFinished',
          'AgentInvocationFailed',
          'AgentInvocationSettled',
          'Log',
          'Error',
          'Interrupted',
          'Resumed',
          'Revert',
          'Omitted',
        ].includes(x.e.type) ||
          (!x.node &&
            (x.e.type === 'SpanClosed' ||
              (traceState.calls &&
                ['End', 'Cancelled', 'CompletionDelivered', 'CompletionDiscarded'].includes(
                  x.e.type
                )))))
    )
    .map((x) => ({
      key: 'event:' + x.e.index,
      kind: 'event',
      label:
        x.e.type === 'Log'
          ? '[' + fieldText(x.e.entry.level) + '] ' + fieldText(x.e.entry.message, 100)
          : kindInfo(x.e.type)[0].toLowerCase(),
      e: x.e,
      start: x.e.ts,
      end: x.e.ts,
      historical: x.historical,
      parent: x.node,
      owner: x.owner,
      missingStart:
        !x.node &&
        ['SpanClosed', 'End', 'Cancelled', 'CompletionDelivered', 'CompletionDiscarded'].includes(
          x.e.type
        ),
      events: [],
    }));
  const all = [...(inv ? [inv] : []), ...owned, ...markers];
  let selected =
    all.find((n) => n.key === traceState.selected) || owned.find((n) => n.span) || inv || all[0];
  if (selected) {
    if (selected.key !== traceState.selected) traceState.eventPage = 0;
    traceState.selected = selected.key;
  }
  const filtered = all.filter(
    (n) =>
      (traceState.calls || n.kind !== 'call' || n.span || n.key === traceState.selected) &&
      (!traceState.query || (n.label + ' #' + n.e.index).toLowerCase().includes(traceState.query))
  );
  // Walk visible parents so low-level calls do not introduce empty indentation levels.
  const visible = new Set(filtered),
    children = new Map();
  for (const n of filtered) {
    let parent = n.parent,
      seen = new Set([n]);
    while (parent && !visible.has(parent) && !seen.has(parent)) {
      seen.add(parent);
      parent = parent.parent;
    }
    if (seen.has(parent)) parent = null;
    const key = parent && visible.has(parent) ? parent : null;
    if (!children.has(key)) children.set(key, []);
    children.get(key).push(n);
  }
  const ordered = [],
    visited = new Set();
  for (const list of children.values()) list.sort((a, b) => a.e.index - b.e.index);
  const pending = (children.get(null) || []).map((n) => [n, 0]).reverse();
  while (pending.length) {
    const [n, depth] = pending.pop();
    if (visited.has(n)) continue;
    visited.add(n);
    ordered.push([n, depth]);
    for (const child of [...(children.get(n) || [])].reverse())
      pending.push([child, Math.min(depth + 1, 12)]);
  }
  for (const n of filtered) if (!visited.has(n)) ordered.push([n, 0]);
  let lo = inv ? (inv.start ?? model.lo) : model.lo,
    hi = model.hi;
  if (inv && inv.end != null)
    hi = owned.reduce((end, n) => Math.max(end, n.end ?? n.start ?? lo), inv.end);
  if (traceState.focus && selected && selected.start != null) {
    lo = selected.start;
    hi = selected.end ?? model.hi;
  }
  const width = Math.max(1, hi - lo);
  const search = h('input', {
    type: 'text',
    id: 'trace-search',
    placeholder: 'Find span or call',
    'aria-label': 'Find span or call',
    value: traceState.query,
    oninput: (ev) => {
      const pos = ev.target.selectionStart;
      traceState.query = ev.target.value.toLowerCase();
      renderTrace();
      $('#trace-search').focus();
      $('#trace-search').setSelectionRange(pos, pos);
    },
  });
  const callsToggle = h('input', {
    type: 'checkbox',
    id: 'trace-calls',
    onchange: (ev) => {
      traceState.calls = ev.target.checked;
      renderTrace();
      $('#trace-calls').focus();
    },
  });
  callsToggle.checked = traceState.calls;
  const tools = h(
    'div',
    { class: 'trace-tools' },
    h('span', { class: 'mono' }, inv ? inv.label : 'Agent-level / unresolved'),
    h('span', { class: 'spacer' }),
    search,
    h('label', null, callsToggle, ' durable calls'),
    h(
      'button',
      {
        id: 'trace-focus',
        onclick: () => {
          traceState.focus = !traceState.focus;
          renderTrace();
          $('#trace-focus').focus();
        },
      },
      traceState.focus ? 'Fit invocation' : 'Focus selected'
    )
  );
  const ticks = [0, 0.25, 0.5, 0.75, 1].map((f) => lo + width * f - model.lo);
  let tickLabels = ticks.map(fmtDur);
  if (new Set(tickLabels).size < ticks.length) {
    const precision = Math.min(6, Math.max(0, Math.ceil(Math.log10(4000 / width))));
    tickLabels = ticks.map((t) => (t / 1000).toFixed(precision) + 's');
  }
  const waterfall = h(
    'div',
    { class: 'trace-waterfall' },
    tools,
    h(
      'div',
      { class: 'trace-note', style: 'padding:6px 14px' },
      'Solid: recorded span · dashed: durable call · hatched end: unknown · diamond: event'
    ),
    h(
      'div',
      { class: 'trace-head' },
      h('span', null, 'Operation'),
      h(
        'div',
        { class: 'trace-ticks' },
        tickLabels.map((label) => h('span', null, '+' + label))
      )
    )
  );
  for (const [n, depth] of ordered.slice(0, traceState.limit)) {
    const start = n.start,
      end = n.end ?? hi,
      invalid = start == null || !Number.isFinite(end) || end < start;
    const left = start == null ? 0 : Math.max(0, Math.min(100, ((start - lo) / width) * 100));
    const w = invalid
      ? 0
      : Math.max(
          0,
          Math.min(100 - left, ((Math.min(hi, end) - Math.max(lo, start)) / width) * 100)
        );
    const bar = h('span', {
      class:
        'trace-bar' +
        (n.kind === 'event'
          ? ' point'
          : n.end == null
            ? ' unknown'
            : !n.span && n.kind === 'call'
              ? ' call'
              : ''),
      style: `left:${left}%;width:${w}%;--c:${traceColor(n)}`,
    });
    if (!invalid && n.end != null && n.kind !== 'event' && left + w < 85)
      bar.append(h('span', { class: 'trace-duration' }, fmtDur(n.end - start)));
    const row = h(
      'button',
      {
        class:
          'trace-row' + (n === selected ? ' selected' : '') + (n.historical ? ' historical' : ''),
        'data-trace-key': n.key,
        'aria-pressed': n === selected,
        title: `#${n.e.index} ${n.label} · ${traceOutcome(n)}`,
        onclick: () => {
          traceChoose(n.key);
          const el = [...root.querySelectorAll('[data-trace-key]')].find(
            (x) => x.dataset.traceKey === n.key
          );
          if (el) el.focus({ preventScroll: true });
        },
      },
      h(
        'span',
        { class: 'trace-label', style: `--depth:${depth};--c:${traceColor(n)}` },
        h('i'),
        n.label
      ),
      h('span', { class: 'trace-track' }, invalid || end < lo || start > hi ? null : bar)
    );
    waterfall.append(row);
  }
  if (!ordered.length)
    waterfall.append(
      h(
        'div',
        { class: 'empty' },
        'No matching spans. Enable durable calls to show calls without recorded spans.'
      )
    );
  if (ordered.length > traceState.limit)
    waterfall.append(
      h(
        'button',
        {
          onclick: () => {
            traceState.limit += 300;
            renderTrace();
          },
        },
        `Show more (${ordered.length - traceState.limit} remaining)`
      )
    );
  const footer = h(
    'div',
    { class: 'trace-footer' },
    'Times use recorded wall clocks, not CPU time. Overlapping durations must not be added. Result recorded does not prove execution ended. Remote execution is not loaded.'
  );
  if (LIVE && state.live.hasMore)
    footer.append(' ', h('button', { onclick: () => loadMore() }, 'Load more entries'));
  waterfall.append(footer);
  const inspector = h('aside', { class: 'trace-inspector', 'aria-label': 'Selected operation' });
  if (selected) renderTraceDetails(inspector, selected, model);
  root.append(h('div', { class: 'trace-workbench' }, waterfall, inspector));
  root.scrollTop = scrollTop;
}
function renderTraceDetails(panel, n, model) {
  const p = n.e.entry,
    duration =
      n.start == null || n.end == null
        ? 'Unknown end'
        : n.end < n.start
          ? 'Clock order inconsistent'
          : fmtDur(n.end - n.start);
  panel.append(
    h(
      'div',
      { class: 'trace-inspector-title' },
      h('h2', null, n.label),
      h(
        'div',
        { class: 'trace-note' },
        n.kind === 'invocation'
          ? 'Invocation · ' + duration
          : n.kind === 'event'
            ? 'Recorded event'
            : (n.span ? 'Recorded span' : 'Durable call without span metadata') + ' · ' + duration
      )
    )
  );
  const tabs = h('div', { class: 'trace-tabs' });
  for (const tab of ['details', 'payload', 'events', 'raw'])
    tabs.append(
      h(
        'button',
        {
          class: traceState.tab === tab ? 'active' : '',
          'aria-pressed': traceState.tab === tab,
          onclick: () => {
            traceState.tab = tab;
            renderTrace();
            const b = [...$('#trace').querySelectorAll('.trace-tabs button')].find(
              (x) => x.textContent === tab
            );
            if (b) b.focus();
          },
        },
        tab
      )
    );
  const body = h('div', { class: 'trace-inspector-body' });
  panel.append(tabs, body);
  const source = (e) =>
    h(
      'button',
      { class: 'trace-event', onclick: () => traceSource(e) },
      '#' + e.index + ' ' + e.type + ' · ' + fmtTime(e.ts)
    );
  if (traceState.tab === 'details') {
    const fields = h('dl', { class: 'trace-fields' });
    const add = (key, value) => fields.append(h('dt', null, key), h('dd', null, value));
    add('Offset', n.start == null ? 'Unknown' : '+' + fmtDur(n.start - model.lo));
    add('Duration', duration);
    add('Evidence', traceOutcome(n));
    if (n.historical) add('History', 'Reverted record; does not close retained execution');
    if (n.owner && n.owner !== n) add('Invocation', '#' + n.owner.e.index + ' ' + n.owner.label);
    else if (n.kind !== 'invocation') add('Invocation', 'Agent-level or owner not loaded');
    const span = n.span;
    if (span) {
      for (const [key, field] of [
        ['Trace ID', 'traceId'],
        ['Span ID', 'spanId'],
        ['Parent span', 'parentSpanId'],
        ['Span kind', 'kind'],
      ]) {
        const v = traceField(span, field);
        if (v != null) add(key, fieldText(v));
      }
    } else if (n.kind === 'invocation' && p.invocation && p.invocation.traceId)
      add('Trace ID', fieldText(p.invocation.traceId));
    if (n.kind === 'call') {
      add('Call interval', n.callEnd ? fmtDur(n.callEnd.ts - n.e.ts) : 'End not loaded');
      if (p.parentStartIndex != null) add('Parent call', '#' + traceIndex(p.parentStartIndex));
      if (p.observationalOwner != null)
        add('Observed owner', '#' + traceIndex(p.observationalOwner));
      if (p.denial != null) add('Denial', fieldText(p.denial));
    }
    body.append(fields);
    const show = (key, value) => {
      if (value == null || (Array.isArray(value) && !value.length)) return;
      body.append(h('h3', null, key));
      if (Array.isArray(value) && value.every((a) => a && a.key != null)) {
        const fields = h('dl', { class: 'trace-fields' });
        for (const a of value)
          fields.append(h('dt', null, a.key), h('dd', null, fieldText(traceValue(a.value))));
        body.append(fields);
      } else body.append(h('div', { class: 'tree' }, renderJson(null, value, true)));
    };
    if (span) {
      show('Recorded attributes', traceField(span, 'attributes'));
      show('Recorded links', traceField(span, 'links'));
    }
    for (const e of n.events)
      if (e.entry.spanAttributes) show('Final span attributes', e.entry.spanAttributes);
    if (n.kind === 'invocation')
      show('Invocation context (parents are context, not remote execution)', n.context);
    if (EXPORT)
      body.append(
        h(
          'p',
          { class: 'trace-note' },
          'Obfuscated values remain tokens. Hidden context, attributes and links cannot be reconstructed.'
        )
      );
  } else if (traceState.tab === 'payload') {
    const show = (key, value) => {
      if (value != null)
        body.append(h('h3', null, key), h('div', { class: 'tree' }, renderJson(null, value, true)));
    };
    show('Input', n.kind === 'invocation' ? invocationInput(p.invocation) : p.request);
    if (n.kind === 'invocation') {
      if (n.returned) show('Export returned', n.returned.entry.result);
      if (n.result) show('Recorded result', n.result.entry.result || n.result.entry.error);
    } else if (n.callEnd)
      show('Call response', n.callEnd.entry.response ?? n.callEnd.entry.partial);
    if (!body.childNodes.length)
      body.append(
        h(
          'p',
          { class: 'trace-note' },
          'No payload recorded on this operation. Open raw for its source fields.'
        )
      );
  } else if (traceState.tab === 'events') {
    const related =
      n.kind === 'invocation'
        ? model.events.filter((x) => x.owner === n).map((x) => x.e)
        : n.events;
    const pageSize = 100;
    const lastPage = Math.max(0, Math.ceil(related.length / pageSize) - 1);
    traceState.eventPage = Math.min(traceState.eventPage, lastPage);
    const pageStart = traceState.eventPage * pageSize;
    if (lastPage) {
      const page = (delta) => {
        traceState.eventPage += delta;
        renderTrace();
        $('#trace-event-page').focus();
      };
      body.append(
        h(
          'div',
          { class: 'trace-tools' },
          h(
            'span',
            { id: 'trace-event-page', tabindex: '-1' },
            `Events ${pageStart + 1}–${Math.min(pageStart + pageSize, related.length)} of ${related.length}`
          ),
          h(
            'button',
            { disabled: traceState.eventPage === 0 ? '' : null, onclick: () => page(-1) },
            'Previous events'
          ),
          h(
            'button',
            { disabled: traceState.eventPage === lastPage ? '' : null, onclick: () => page(1) },
            'Next events'
          )
        )
      );
    }
    body.append(
      h(
        'p',
        { class: 'trace-note' },
        'Events use recorded ownership or span correlation, never timestamp proximity.'
      )
    );
    for (const e of related.slice(pageStart, pageStart + pageSize)) body.append(source(e));
    if (!related.length)
      body.append(h('p', { class: 'trace-note' }, 'No correlated events loaded.'));
  } else body.append(detailFields(n.e));
  body.append(h('h3', null, 'Source entries'), source(n.e));
  for (const e of [
    ...new Set([n.callEnd, n.finished, n.returned, n.result, n.settled].filter(Boolean)),
  ])
    body.append(source(e));
}
