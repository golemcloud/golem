// ---------------------------------------------------------------------------
// Per-entry summaries and detail fields.
// ---------------------------------------------------------------------------
const typedText = (v, n) =>
  v == null
    ? ''
    : isReportNode(v)
      ? reportNodeText(v, n || 100)
      : isTyped(v)
        ? nodeToText(decodeTyped(v), n || 100)
        : trunc(JSON.stringify(v), n || 100);
function invocationName(inv) {
  if (!inv) return '?';
  switch (inv.type) {
    case 'AgentInitialization':
      return 'initialize';
    case 'AgentMethodInvocation':
      return fieldText(inv.methodName);
    case 'ExternalTool': {
      const path = Array.isArray(inv.commandPath)
        ? inv.commandPath.join('/')
        : fieldText(inv.commandPath);
      return 'tool ' + fieldText(inv.toolName) + (path ? ' ' + path : '');
    }
    case 'SaveSnapshot':
      return 'save snapshot';
    case 'LoadSnapshot':
      return 'load snapshot';
    case 'ProcessOplogEntries':
      return 'process oplog entries';
    case 'ManualUpdate':
      return 'manual update → revision ' + inv.targetRevision;
    default:
      return inv.type;
  }
}
function invocationInput(inv) {
  if (!inv) return null;
  return inv.constructorParameters || inv.functionInput || inv.input || null;
}
function resultOutput(r) {
  if (!r) return null;
  if (r.output) return r.output;
  if (r.type === 'ExternalTool' && r.result)
    return r.result.type === 'Success' ? r.result.result || null : null;
  return null;
}
function resultError(r) {
  if (!r) return null;
  if (r.error) return fieldText(r.error);
  if (r.type === 'ExternalTool' && r.result && r.result.type === 'Failure')
    return EXPORT
      ? 'failure ' + typedText(r.result.result, 190)
      : JSON.stringify(r.result).slice(0, 200);
  return null;
}
function snapshotText(s) {
  if (!s) return '';
  if (EXPORT)
    return [
      s.type,
      s.mimeType != null ? fieldText(s.mimeType) : null,
      s.size != null ? bytesText(s.size) : null,
    ]
      .filter((x) => x != null)
      .join(' · ');
  if (s.type === 'Raw') return `${s.mimeType} · ${fmtBytes((s.data || []).length)}`;
  if (s.type === 'Json') return trunc(JSON.stringify(s.data), 120);
  if (s.type === 'Multipart') return `${s.mimeType} · ${(s.parts || []).length} parts`;
  return s.type;
}
function dft(d) {
  if (!d) return '';
  const t = d.type || '';
  return (
    t.replace(/([a-z])([A-Z])/g, '$1 $2').toLowerCase() + (d.index != null ? ' #' + d.index : '')
  );
}
const span = (cls, ...k) => h('span', { class: cls }, ...k);
const arrow = () => span('arrow', '→');

function summary(e) {
  const p = e.entry;
  const t = e.type;
  switch (t) {
    case 'Create':
      return [
        span('fn', 'agent created'),
        ' ',
        span(
          'val',
          `revision ${p.componentRevision} · ${p.agentMode || ''} · ${bytesText(p.componentSize)}` +
            (p.parent ? ` · parent ${EXPORT ? fieldText(p.parent) : p.parent.agentId || ''}` : '')
        ),
      ];
    case 'Start':
      return [
        span('fn', p.functionName),
        span('val', '(' + typedText(p.request, 110) + ')'),
        p.observationalOwner != null ? span('val', ' · observational') : null,
        p.denial != null ? span('err', ' · denied: ' + fieldText(p.denial)) : null,
      ];
    case 'End':
      return [
        span('val', '← #' + idxOf(p.startIndex)),
        ' ',
        p.response != null
          ? [arrow(), span('val', typedText(p.response, 120))]
          : span('val', 'scope end'),
        p.forcedCommit ? span('val', ' · forced commit') : null,
      ];
    case 'Cancelled':
      return [
        span('err', 'cancelled'),
        span('val', ' ← #' + idxOf(p.startIndex)),
        p.partial != null
          ? [span('val', ' · partial: '), span('val', typedText(p.partial, 80))]
          : null,
      ];
    case 'CompletionDelivered':
      return [span('val', 'result of #' + idxOf(p.startIndex) + ' delivered to the guest')];
    case 'FilesystemOrderingPoint':
      return [span('val', 'ordering point ' + fieldText(p.point) + ' of #' + idxOf(p.anchor))];
    case 'CompletionDiscarded':
      return [
        span('val', 'result of #' + idxOf(p.startIndex) + ' discarded (guest dropped the future)'),
      ];
    case 'HostStreamFrame':
      return [
        span('val', `${p.kind} frame for #${idxOf(p.parentStartIndex)}: `),
        span('val', typedText(p.payload, 100)),
      ];
    case 'AgentInvocationStarted': {
      const inv = p.invocation;
      const inp = invocationInput(inv);
      return [
        span('fn', invocationName(inv)),
        inp ? span('val', '(' + typedText(inp, 110) + ')') : null,
      ];
    }
    case 'AgentInvocationFinished': {
      const r = p.result;
      const err = resultError(r);
      const out = resultOutput(r);
      return [
        span('val', p.methodName || (r && r.type) || ''),
        ' ',
        err
          ? [span('err', 'error: ' + err)]
          : out
            ? [arrow(), span('val', typedText(out, 120))]
            : r && r.type === 'SaveSnapshot'
              ? [arrow(), span('val', snapshotText(r.snapshot))]
              : span('ok', 'ok'),
      ];
    }
    case 'AgentInvocationSettled':
      return [
        span(
          'val',
          'background work ended · invocation id ' +
            (EXPORT
              ? fieldText(p.invocationId)
              : (p.invocationId && p.invocationId.value) || p.invocationId)
        ),
      ];
    case 'PendingAgentInvocation': {
      const inv = p.invocation;
      const inp = invocationInput(inv);
      return [
        span('fn', invocationName(inv)),
        inp ? span('val', '(' + typedText(inp, 100) + ')') : null,
        span('val', ' · queued'),
      ];
    }
    case 'CancelPendingInvocation':
      return [
        span(
          'val',
          'invocation id ' +
            (EXPORT
              ? fieldText(p.invocationId)
              : (p.invocationId && p.invocationId.value) || p.invocationId)
        ),
      ];
    case 'Error':
      return [
        span(
          'err',
          (p.kind || '') +
            ': ' +
            (EXPORT ? fieldText(p.error, 200) : trunc(String(p.error || ''), 200))
        ),
        span(
          'val',
          ` · retry from #${idxOf(p.retryFrom)}` + (e.attempt ? ` · attempt ${e.attempt}` : '')
        ),
      ];
    case 'Revert':
      return [
        span(
          'val',
          `dropped #${idxOf(p.droppedRegion.start)} … #${idxOf(p.droppedRegion.end)} · reverted to #${idxOf(p.droppedRegion.start) - 1}`
        ),
      ];
    case 'BeginRemoteTransaction':
      return [
        span(
          'val',
          'transaction ' +
            (EXPORT
              ? fieldText(p.transactionId)
              : (p.transactionId && p.transactionId.value) || p.transactionId)
        ),
      ];
    case 'PreCommitRemoteTransaction':
    case 'PreRollbackRemoteTransaction':
    case 'CommittedRemoteTransaction':
    case 'RolledBackRemoteTransaction':
      return [span('val', 'begin #' + idxOf(p.beginIndex))];
    case 'PendingUpdate':
      return [
        span('fn', '→ revision ' + p.targetRevision),
        span(
          'val',
          ' · ' +
            ((p.description && p.description.type) || '')
              .replace(/([a-z])([A-Z])/g, '$1 $2')
              .toLowerCase() +
            ` · attempt #${idxOf(p.updateAttemptIndex)}`
        ),
      ];
    case 'SuccessfulUpdate':
      return [
        span('ok', 'now at revision ' + p.targetRevision),
        span(
          'val',
          ` · ${bytesText(p.newComponentSize)}` +
            (p.snapshotAssistedDetails
              ? ` · snapshot assisted from #${idxOf(p.snapshotAssistedDetails.snapshotIndex)}`
              : '')
        ),
      ];
    case 'FailedUpdate':
      return [
        span('err', 'update to revision ' + p.targetRevision + ' failed'),
        span(
          'val',
          p.details ? ': ' + (EXPORT ? fieldText(p.details, 150) : trunc(p.details, 150)) : ''
        ),
      ];
    case 'GrowMemory':
      return [span('val', '+' + bytesText(p.delta))];
    case 'MemorySizeReconciled':
      return [span('val', 'allocated ' + bytesText(p.bytes))];
    case 'CreateResource':
    case 'DropResource':
      return [
        span('fn', p.name || ''),
        span('val', ` · id ${fieldText(p.id)} · owner ${fieldText(p.owner)}`),
      ];
    case 'Log':
      return [
        span('val', `[${p.level}] `),
        span(
          p.level === 'Stderr' ? 'err' : '',
          EXPORT
            ? fieldText(p.message, 300)
            : trunc(String(p.message || '').replace(/\n+$/, ''), 300)
        ),
        p.context ? span('val', ' · ' + fieldText(p.context)) : null,
      ];
    case 'ActivatePlugin':
    case 'DeactivatePlugin':
      if (isReportNode(p.plugin))
        return [span('fn', 'plugin'), span('val', ' ' + fieldText(p.plugin))];
      return [
        span('fn', p.plugin.pluginName),
        span('val', ` v${p.plugin.pluginVersion} · priority ${idxOf(p.plugin.pluginPriority)}`),
      ];
    case 'OplogProcessorCheckpoint':
      return [
        span('fn', isReportNode(p.plugin) ? 'plugin ' + fieldText(p.plugin) : p.plugin.pluginName),
        span(
          'val',
          ` · confirmed up to #${idxOf(p.confirmedUpTo)} · sending up to #${idxOf(p.sendingUpTo)}`
        ),
      ];
    case 'Snapshot':
      return [
        span('val', snapshotText(p.data)),
        p.filesystemSnapshot ? span('val', ' · fs ' + fieldText(p.filesystemSnapshot)) : null,
      ];
    case 'Omitted':
      return [
        span(
          'val',
          EXPORT
            ? `${p.entryType} · ${fmtBytes(p.size || 0)} · ${p.reason === 'tooLarge' ? 'too large for --max-entry-bytes' : 'read failed'}`
            : `${p.entryType} · ${fmtBytes(p.size || 0)} · omitted from the oplog page`
        ),
      ];
    case 'SnapshotConfirmed':
      return [span('val', 'fs snapshot ' + fieldText(p.filesystemSnapshot))];
    case 'SpanClosed':
      return [
        span(
          'val',
          'span ' +
            fieldText(p.spanFinished.spanId) +
            ' closed' +
            (p.resourceStartIndex != null ? ' · opened at #' + idxOf(p.resourceStartIndex) : '')
        ),
      ];
    case 'RpcWaiterRegistered':
      return [
        span(
          'val',
          'invocation ' +
            fieldText(p.invocationId) +
            ' · waiter ' +
            (EXPORT ? fieldText(p.waiterAgentId) : p.waiterAgentId.agentId || '')
        ),
      ];
    case 'RpcWaitersWoken':
      return [span('val', 'invocation ' + fieldText(p.invocationId))];
    case 'SetRetryPolicy':
      return [
        span('fn', fieldText(p.policy.name)),
        span('val', ` · priority ${fieldText(p.policy.priority)}`),
      ];
    case 'RemoveRetryPolicy':
      return [span('fn', fieldText(p.name))];
    case 'StreamRegistered':
    case 'StreamItems':
    case 'StreamTerminal':
    case 'StreamSession':
      return [span('val', typedText(p.record, 160))];
    case 'CardEventQueued':
      return [span('val', `${p.event.type} · card ${fieldText(p.event.cardId)}`)];
    case 'CardInstalled':
    case 'CardRevoked':
    case 'CardExpired':
    case 'CardDerived':
    case 'CardInstallFailed':
      return [
        span(
          'val',
          `card ${fieldText(p.cardId)}` +
            (p.reason ? ' · ' + fieldText(p.reason) : '') +
            (p.walletGeneration != null
              ? ` · wallet generation ${fieldText(p.walletGeneration)}`
              : '')
        ),
      ];
    case 'CardTransferStarted':
    case 'CardTransferred':
    case 'CardTransferConfirmed':
      return [
        span(
          'val',
          `transfer ${fieldText(p.transferId)} · card ${fieldText(p.cardId || p.sourceCardId)}`
        ),
      ];
    case 'CardRevokedCascade':
      return [
        span(
          'val',
          `${EXPORT ? (countOf(p.revokedCardIds) != null ? countOf(p.revokedCardIds) : fieldText(p.revokedCardIds, 40)) : (p.revokedCardIds || []).length} cards revoked · wallet generation ${fieldText(p.localWalletGeneration)}`
        ),
      ];
    default:
      return [
        span(
          'val',
          Object.keys(p)
            .filter((k) => k !== 'type' && k !== 'timestamp')
            .map((k) => `${k}=${EXPORT ? fieldText(p[k], 40) : trunc(JSON.stringify(p[k]), 40)}`)
            .join(' ')
        ),
      ];
  }
}

// Detail panel: all fields of the entry, with typed payloads decoded and indices linked.
function detailFields(e) {
  const p = e.entry;
  const rows = [];
  const add = (k, v) => rows.push([k, v]);
  add(
    'type',
    h(
      'span',
      null,
      e.type,
      isHint(classOf(e))
        ? h('span', { class: 'tag hint', style: 'margin-left:6px' }, 'hint · skipped during replay')
        : null
    )
  );
  add(
    'timestamp',
    h(
      'span',
      { title: p.timestamp },
      fmtDate(e.ts),
      ' ',
      h('span', { class: 'muted' }, p.timestamp)
    )
  );
  if (e.attribution && e.attribution.type === 'Entity') {
    const chain = [...(e.attribution.ancestors || []), e.attribution.invocation];
    add(
      'owner',
      h(
        'span',
        null,
        'entity · ',
        chain.map((inv, i) =>
          h(
            'span',
            null,
            i ? ' › ' : '',
            `${inv.entity.kind} ${fieldText(inv.entity.name)} (`,
            indexLink(inv.startIndex),
            `, ${inv.callMode})`
          )
        )
      )
    );
    const op = e.attribution.invocation.operation;
    if (op && op.type === 'Tool' && EXPORT)
      add(
        'tool command',
        h(
          'span',
          null,
          pathText(op.commandPath),
          h(
            'span',
            { class: 'muted' },
            ` · stdin ${fieldText(op.hasStdin)} · stdout ${fieldText(op.hasStdout)} (declared ${fieldText(op.declaresStdout)}) · stderr ${fieldText(op.hasStderr)} (declared ${fieldText(op.declaresStderr)}) · stdio bytes are not recorded`
          )
        )
      );
    else if (op && op.type === 'Tool')
      add(
        'tool command',
        h(
          'span',
          null,
          (op.commandPath || []).join(' '),
          h(
            'span',
            { class: 'muted' },
            ` · stdin ${op.hasStdin ? 'attached' : 'no'} · stdout ${op.hasStdout ? 'attached' : 'no'}${op.declaresStdout ? ' (declared)' : ''} · stderr ${op.hasStderr ? 'attached' : 'no'}${op.declaresStderr ? ' (declared)' : ''} · stdio bytes are not recorded`
          )
        )
      );
  } else if (e.reportAttribution)
    add('owner', h('div', { class: 'tree' }, renderReportNode(null, e.reportAttribution, true)));
  else add('owner', 'agent');
  const el = h('div', { class: 'fields' });
  for (const [k, v] of rows) el.append(h('div', { class: 'k' }, k), h('div', { class: 'v' }, v));
  const tree = h('div', { class: 'tree' });
  if (EXPORT && e.reportBody && e.reportBody.kind === 'record') {
    for (const [i, f] of e.reportBody.fields.entries())
      tree.append(renderReportNode(f.name != null ? f.name : '#' + i, f.value, true));
  } else if (EXPORT && e.reportBody) tree.append(renderReportNode(null, e.reportBody, true));
  else
    for (const k of Object.keys(p))
      if (k !== 'type' && k !== 'timestamp') tree.append(renderJson(k, p[k], true));
  const rawJson = () =>
    JSON.stringify(
      EXPORT && e.report
        ? e.report
        : { index: e.index, attribution: e.attribution, entry: e.entry },
      null,
      2
    );
  const rawSec = h(
    'div',
    { class: 'section' },
    h(
      'div',
      { class: 'sh' },
      h('span', { class: 't' }, 'raw entry JSON'),
      h(
        'button',
        {
          class: 'copy',
          onclick: (ev) => {
            ev.stopPropagation();
            copyText(rawJson());
          },
        },
        'copy'
      )
    ),
    (() => {
      const b = h('div', { class: 'body' });
      const d = h(
        'details',
        null,
        h('summary', { class: 'muted', style: 'cursor:pointer' }, 'show')
      );
      d.addEventListener('toggle', () => {
        if (d.open && !d.dataset.b) {
          d.dataset.b = 1;
          d.append(h('pre', null, rawJson()));
        }
      });
      b.append(d);
      return b;
    })()
  );
  return h(
    'div',
    { class: 'details' },
    el,
    h(
      'div',
      { class: 'section' },
      h('div', { class: 'sh' }, h('span', { class: 't' }, 'fields')),
      h('div', { class: 'body' }, tree)
    ),
    rawSec
  );
}

// ---------------------------------------------------------------------------
// Structure: build a tree of invocations, host calls and entity chains from the flat entry list.
// ---------------------------------------------------------------------------
function buildTree(entries, extraDropped) {
  const root = { kind: 'root', children: [], members: [], parent: null };
  const mk = (kind, e, parent) => {
    const n = { kind, e, children: [], members: [], parent, frames: [] };
    parent.children.push(n);
    return n;
  };
  const leaf = (e, parent) => mk('entry', e, parent);
  // Entries that belong to a host call (its end, stream frames, completion marker) are kept as
  // members of the host node so the merged row can summarize them.
  const member = (e, host) => {
    const m = { kind: 'entry', e, children: [], members: [], parent: host, frames: [] };
    host.members.push(m);
    return m;
  };
  let invocation = null;
  const hosts = new Map();
  const hostNodes = new Map();
  const entities = new Map();
  // An invocation whose result is recorded at the export's return runs background work until its
  // AgentInvocationSettled. The public oplog does not tell which results await settlement, so the
  // entries after AgentInvocationFinished render at the top level until a Settled of the same
  // invocation id arrives before the next AgentInvocationStarted; they then move under the
  // invocation.
  let draining = null;
  const idKey = (v) => (v == null ? null : JSON.stringify(v));
  const errorsByRetry = new Map();
  const nodeOf = new Map();
  const container = () => invocation || root;
  for (const e of entries) {
    const p = e.entry;
    const t = e.type;
    let n = null;
    let target = container();
    if (e.attribution && e.attribution.type === 'Entity') {
      const chain = [...(e.attribution.ancestors || []), e.attribution.invocation];
      let parent = target;
      for (const inv of chain) {
        const key = idxOf(inv.startIndex);
        let g = entities.get(key);
        if (!g) {
          const host = hosts.get(key) || hostNodes.get(key);
          g = {
            kind: 'entity',
            inv,
            children: [],
            members: [],
            parent: host || parent,
            e: null,
            frames: [],
          };
          (host || parent).children.push(g);
          entities.set(key, g);
        }
        parent = g;
      }
      target = parent;
    }
    switch (t) {
      case 'AgentInvocationStarted':
        if (invocation) invocation.unfinished = true;
        draining = null;
        n = mk('invocation', e, root);
        invocation = n;
        break;
      case 'AgentInvocationFinished':
        if (invocation) {
          invocation.end = e;
          n = leaf(e, invocation);
          draining = { node: invocation, from: root.children.length, id: idKey(p.invocationId) };
          invocation = null;
        } else {
          draining = null;
          n = leaf(e, root);
        }
        break;
      case 'AgentInvocationSettled':
        if (draining && draining.id != null && draining.id === idKey(p.invocationId)) {
          const moved = root.children.splice(draining.from);
          for (const c of moved) {
            c.parent = draining.node;
            draining.node.children.push(c);
          }
          draining.node.settled = e;
          n = leaf(e, draining.node);
          draining = null;
        } else n = leaf(e, target);
        break;
      case 'Start': {
        const parent = p.parentStartIndex != null ? hosts.get(idxOf(p.parentStartIndex)) : null;
        n = mk('host', e, parent || target);
        hosts.set(e.index, n);
        hostNodes.set(e.index, n);
        break;
      }
      case 'End':
      case 'Cancelled': {
        const s = hosts.get(idxOf(p.startIndex));
        if (s) {
          s.end = e;
          hosts.delete(idxOf(p.startIndex));
          n = member(e, s);
        } else n = leaf(e, target);
        break;
      }
      case 'CompletionDelivered':
      case 'CompletionDiscarded': {
        const s = hostNodes.get(idxOf(p.startIndex));
        if (s) {
          s.completion = e;
          n = member(e, s);
        } else n = leaf(e, target);
        break;
      }
      case 'FilesystemOrderingPoint': {
        const s = hostNodes.get(idxOf(p.anchor));
        n = s ? member(e, s) : leaf(e, target);
        break;
      }
      case 'HostStreamFrame': {
        const s = hostNodes.get(idxOf(p.parentStartIndex));
        if (s) {
          s.frames.push(e);
          n = member(e, s);
        } else n = leaf(e, target);
        break;
      }
      case 'Error': {
        const k = idxOf(p.retryFrom);
        const c = (errorsByRetry.get(k) || 0) + 1;
        errorsByRetry.set(k, c);
        e.attempt = c;
        n = leaf(e, target);
        break;
      }
      default:
        n = leaf(e, target);
    }
    if (n) nodeOf.set(e.index, n);
  }
  if (invocation) invocation.unfinished = true;
  // Dropped regions from Revert entries, plus the regions the agent metadata reports
  // (needed in live mode, where the Revert entry may lie outside the loaded window).
  const dropped = [...(extraDropped || [])];
  for (const e of entries) {
    const p = e.entry;
    if (e.type === 'Revert' && p.droppedRegion)
      dropped.push([idxOf(p.droppedRegion.start), idxOf(p.droppedRegion.end), e.index]);
  }
  if (dropped.length)
    for (const e of entries)
      for (const [s, en, by] of dropped)
        if (e.index >= s && e.index <= en) {
          e.dropped = by;
          break;
        }
  // Revision dividers.
  let rev = null;
  for (const e of entries) {
    const p = e.entry;
    const r =
      e.type === 'Create'
        ? p.componentRevision
        : e.type === 'SuccessfulUpdate'
          ? p.targetRevision
          : null;
    if (r != null && r !== rev) {
      rev = r;
      e.revision = r;
    }
  }
  return { root, nodeOf };
}

function normalize(doc, opts) {
  const exportMode = !!(opts && opts.exportMode);
  let entries = doc.entries || doc;
  if (!Array.isArray(entries)) entries = [];
  entries = entries
    .filter((x) => x && x.entry && x.entry.type)
    .map((x) => {
      const n = {
        index: Number(idxOf(x.index !== undefined ? x.index : x.oplogIndex)),
        attribution: x.attribution || (exportMode ? null : { type: 'Agent' }),
        entry: x.entry,
        type: x.entry.type,
        ts: Date.parse(x.entry.timestamp),
      };
      if (exportMode) {
        n.report = x.report;
        n.reportBody = x.reportBody;
        n.reportAttribution = x.reportAttribution;
      }
      return n;
    });
  entries.sort((a, b) => a.index - b.index);
  return entries;
}
