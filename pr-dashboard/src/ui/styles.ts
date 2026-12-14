// The prototype dashboard's stylesheet, inlined into every page.
export const styles = `
:root{--background:#fff;--foreground:#18181b;--muted-foreground:#6b6b73;--border:#e4e4e7;--grid:#f0f0f2;--card:#fafafa;--muted:#f1f1f3;--chart-1:#2563eb;--success:#16a34a;--warning:#c2410c;--destructive:#dc2626;--link:#2563eb;--radius:8px;--font-sans:system-ui,-apple-system,"Segoe UI",sans-serif;--font-mono:ui-monospace,SFMono-Regular,Menlo,monospace;color-scheme:light dark}
@media (prefers-color-scheme: dark){:root{--background:#111113;--foreground:#ededef;--muted-foreground:#9a9aa3;--border:#2c2c31;--grid:#1d1d21;--card:#17171a;--muted:#222226;--chart-1:#60a5fa;--success:#4ade80;--warning:#fb923c;--destructive:#f87171;--link:#60a5fa}}
body{margin:0;padding:24px clamp(12px,3vw,40px);background:var(--background);color:var(--foreground);font:13px/20px var(--font-sans)}
.ui-title{font-size:15px;font-weight:500;text-wrap:balance}.ui-sub,.ui-label,.ui-muted{color:var(--muted-foreground);font-size:12px}.ui-header{margin-bottom:16px}.ui-caption{font-size:11px;color:var(--muted-foreground)}
.ui-section{font:11px var(--font-mono);text-transform:uppercase;color:var(--muted-foreground)}.ui-stack{display:grid;gap:12px}
.ui-chip{display:inline-block;padding:0 6px;border-radius:4px;background:var(--muted);line-height:18px}.ui-mono{font-family:var(--font-mono)}
.ui-status::before{content:"";display:inline-block;width:7px;height:7px;border-radius:50%;background:currentColor;margin-right:5px;vertical-align:1px}
.ui-status[data-tone=success]{color:var(--success)}.ui-status[data-tone=warning]{color:var(--warning)}.ui-status[data-tone=info]{color:var(--link)}.ui-status[data-tone=danger]{color:var(--destructive)}
.dash { display: grid; gap: 20px; padding: 4px 0 12px; }
  .dash * { min-width: 0; }
  .num { font-variant-numeric: tabular-nums; }
  .tracks { display: grid; grid-template-columns: minmax(0, 15rem) minmax(0, 1fr) 3.5rem 4.5rem; gap: 4px 12px; align-items: center; }
  .tracks .h { color: var(--muted-foreground); font-size: 12px; }
  .bar { height: 8px; background: var(--muted); border-radius: 2px; position: relative; overflow: hidden; }
  .bar > i { position: absolute; inset: 0 auto 0 0; background: var(--chart-1); }
  .controls { display: flex; flex-wrap: wrap; gap: 8px; align-items: center; }
  .list { display: grid; }
  .filters { display: flex; flex-wrap: wrap; gap: 6px; }
  .filters button { font: inherit; font-size: 12px; color: var(--muted-foreground); background: none; border: 0; box-shadow: 0 0 0 1px var(--border) inset; border-radius: 6px; padding: 2px 8px; cursor: pointer; }
  .filters button .num { color: var(--foreground); margin-left: 4px; }
  .filters button[aria-pressed="true"] { background: var(--muted); color: var(--foreground); box-shadow: 0 0 0 1px var(--foreground) inset; }
  @media (hover: hover) { .filters button:hover { color: var(--foreground); } }
  .filters button:focus-visible { outline: 2px solid var(--link); outline-offset: 1px; }
  .dash [hidden] { display: none !important; }
  .signed-in { justify-self: end; font-size: 12px; color: var(--muted-foreground); display: flex; gap: 8px; align-items: center; margin-bottom: -12px; }
  .link-form { display: inline; }
  .link-form button { font: inherit; font-size: 12px; padding: 0 8px; border: 1px solid var(--border); border-radius: 6px; background: none; color: inherit; cursor: pointer; }
  .signed-in button { font: inherit; padding: 2px 8px; border: 1px solid var(--border); border-radius: 6px; background: none; color: inherit; cursor: pointer; }
  .views button { font-size: 13px; padding: 3px 10px; }
  .fbar { display: flex; flex-wrap: wrap; gap: 6px 10px; align-items: center; font-size: 12px; }
  .fbar label { display: inline-flex; gap: 4px; align-items: center; color: var(--muted-foreground); }
  .fbar select, .fbar input { font: inherit; font-size: 12px; color: var(--foreground); background: var(--background); border: 0; box-shadow: 0 0 0 1px var(--border) inset; border-radius: 6px; padding: 2px 6px; max-width: 12rem; }
  .fbar select.on, .fbar input.on { box-shadow: 0 0 0 1px var(--foreground) inset; }
  .fbar select:focus-visible, .fbar input:focus-visible { outline: 2px solid var(--link); outline-offset: 1px; }
  .fbar .clear { font: inherit; font-size: 12px; color: var(--link); background: none; border: 0; cursor: pointer; padding: 0; }
  .work-intro { font-size: 12px; color: var(--muted-foreground); }
  .grp { display: flex; flex-wrap: wrap; gap: 0 8px; align-items: baseline; padding: 16px 4px 6px; font-size: 12px; color: var(--muted-foreground); }
  .grp b { font-weight: 500; color: var(--foreground); }
  .more summary { cursor: pointer; color: var(--muted-foreground); font-size: 12px; }
  .more summary:focus-visible { outline: 2px solid var(--link); outline-offset: 1px; }
  .pr { display: grid; grid-template-columns: 2rem minmax(0, 1fr) 12rem 13rem 11rem; gap: 4px 12px; padding: 8px 4px; border-top: 1px solid var(--border); align-items: start; cursor: pointer; }
  .pr:focus-visible { outline: 2px solid var(--link); outline-offset: 1px; }
  @media (hover: hover) { .pr:hover { background: var(--muted); } }
  .pr.open { background: var(--card); }
  .rank { color: var(--muted-foreground); font-size: 12px; padding-top: 1px; }
  .title { display: flex; flex-wrap: wrap; gap: 4px 6px; align-items: baseline; }
  .title a.prn { color: var(--link); text-decoration: none; }
  .gh { display: inline-flex; align-items: center; gap: 3px; font-size: 11px; line-height: 18px; color: var(--link); text-decoration: none; padding: 0 6px; border-radius: 4px; box-shadow: 0 0 0 1px var(--border) inset; white-space: nowrap; }
  .ui-chip.repo { font-family: var(--font-mono); font-size: 11px; box-shadow: 0 0 0 1px var(--border) inset; background: none; }
  .gh svg { width: 10px; height: 10px; }
  @media (hover: hover) { .title a.prn:hover, .gh:hover { text-decoration: underline; } .gh:hover { box-shadow: 0 0 0 1px var(--link) inset; } }
  .gh:focus-visible, .title a.prn:focus-visible { outline: 2px solid var(--link); outline-offset: 1px; }
  .meta { color: var(--muted-foreground); font-size: 12px; display: flex; flex-wrap: wrap; gap: 2px 8px; margin-top: 2px; }
  .chips { display: flex; flex-wrap: wrap; gap: 4px; }
  .ui-chip { font-size: 11px; }
  .chip-strong { box-shadow: 0 0 0 1px var(--chart-1) inset; }
  .pr-head { display: grid; grid-template-columns: 2rem minmax(0, 1fr) 12rem 13rem 11rem; gap: 4px 12px; padding: 4px 4px 0; font-size: 12px; font-weight: 500; }
  .pr-head span { display: block; font-weight: 400; font-size: 11px; line-height: 15px; color: var(--muted-foreground); text-wrap: pretty; }
  .cell-label { display: none; color: var(--muted-foreground); font-size: 11px; }
  .detail { grid-column: 2 / -1; display: grid; grid-template-columns: repeat(auto-fit, minmax(240px, 1fr)); gap: 12px 24px; padding: 8px 0 4px; font-size: 12px; cursor: default; }
  .detail .wide-sec { grid-column: 1 / -1; }
  .trk { display: grid; grid-template-columns: repeat(auto-fill, minmax(16rem, 1fr)); gap: 2px 24px; }
  .trk-row { display: grid; grid-template-columns: minmax(0, 1fr) 4rem 2rem; gap: 8px; align-items: center; padding: 1px 0; border-bottom: 1px solid var(--grid); }
  .trk-name { line-height: 16px; padding: 2px 0; }
  .trk-bar { height: 6px; background: var(--muted); border-radius: 2px; position: relative; overflow: hidden; }
  .trk-bar > i { position: absolute; inset: 0 auto 0 0; background: var(--chart-1); }
  .trk-bar > i.other { background: var(--muted-foreground); opacity: .55; }
  .trk-n { text-align: right; }
  .detail h4 { margin: 0 0 4px; font-size: 12px; font-weight: 500; color: var(--muted-foreground); }
  .detail ul { margin: 0; padding-left: 16px; }
  .detail li { margin: 2px 0; }
  .detail a, .caption a, .tracks a { color: var(--link); text-decoration: none; }
  .need { color: var(--chart-1); }
  .warn { color: var(--warning); }
  .caption { color: var(--muted-foreground); font-size: 11px; line-height: 16px; max-width: 80ch; text-wrap: pretty; }
  .load a { color: var(--link); text-decoration: none; }
  .load { display: grid; grid-template-columns: minmax(0, 9rem) repeat(4, minmax(0, 1fr)); gap: 4px 12px; font-size: 12px; }
  .load .h { color: var(--muted-foreground); }
  .req { font-size: 12px; margin-top: 2px; }
  .empty { color: var(--muted-foreground); padding: 12px 4px; border-top: 1px solid var(--border); }
  @media (max-width: 760px) {
    .pr { grid-template-columns: 1.6rem minmax(0, 1fr); }
    .pr-head { display: none; }
    .pr > .c { grid-column: 2; }
    .cell-label { display: inline; margin-right: 4px; }
    .detail { grid-column: 1 / -1; }
    .tracks { grid-template-columns: minmax(0, 1fr) 5rem 2.5rem; }
    .tracks .pct, .tracks .h.pct { display: none; }
    .load { grid-template-columns: 6.5rem minmax(0, 1fr) minmax(0, 1fr); }
    .load .wide { display: none; }
  }
  @media print { .filters { display: none; } }
.pr .tog{cursor:pointer}
.title-btn{font:inherit;color:inherit;background:none;border:0;padding:0;text-align:left;cursor:pointer}
.title-btn:focus-visible{outline:2px solid var(--link);outline-offset:1px}
.pr{cursor:default}
/* Effect UI Kit parts (src/ui/Kit.ts). State comes from the data attributes the kit writes. */
.filters button[data-pressed]{background:var(--muted);color:var(--foreground);box-shadow:0 0 0 1px var(--foreground) inset}
.picker{display:inline-flex;gap:4px;align-items:center;font-size:12px}
.picker-label{color:var(--muted-foreground)}
.picker-trigger{font:inherit;font-size:12px;color:var(--foreground);background:var(--background);border:0;box-shadow:0 0 0 1px var(--border) inset;border-radius:6px;padding:2px 6px;display:inline-flex;gap:6px;align-items:center;max-width:14rem;cursor:pointer}
.picker-trigger.on{box-shadow:0 0 0 1px var(--foreground) inset}
.picker-trigger:focus-visible{outline:2px solid var(--link);outline-offset:1px}
.picker-trigger > span:first-child{overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.picker-icon{color:var(--muted-foreground);font-size:10px}
.picker-positioner{margin:0;padding:0;border:0;background:none;overflow:visible}
.picker-popup{background:var(--background);border:1px solid var(--border);border-radius:8px;box-shadow:0 6px 24px rgb(0 0 0/.12);padding:4px;max-height:min(20rem,var(--available-height));overflow:auto;min-width:var(--anchor-width)}
.picker-item{display:flex;gap:6px;align-items:center;padding:3px 8px;border-radius:4px;cursor:pointer;font-size:12px}
.picker-item[data-highlighted]{background:var(--muted)}
.picker-check{width:10px;color:var(--link)}
.fold-trigger{font:inherit;font-size:12px;color:var(--muted-foreground);background:none;border:0;padding:0;cursor:pointer;display:inline-flex;gap:6px;align-items:baseline;text-align:left}
.fold-trigger:focus-visible{outline:2px solid var(--link);outline-offset:1px}
.fold-icon{width:10px}
.action{font:inherit;font-size:12px;padding:3px 10px;border-radius:6px;border:1px solid var(--border);background:none;color:inherit;cursor:pointer}
.action.primary{background:var(--foreground);color:var(--background);border-color:var(--foreground)}
.action.danger{color:var(--destructive)}
.action[data-disabled]{opacity:.5;cursor:default}
.text-field{display:grid;gap:2px}
.text-field-label{font-size:12px;color:var(--muted-foreground)}
.text-field-input{font:inherit;color:var(--foreground);background:var(--background);border:0;box-shadow:0 0 0 1px var(--border) inset;border-radius:6px;padding:4px 8px}
.text-field-input:focus-visible{outline:2px solid var(--link);outline-offset:1px}
.text-field[data-invalid] .text-field-input{box-shadow:0 0 0 1px var(--destructive) inset}
.text-field-hint{margin:0;font-size:11px;color:var(--muted-foreground)}
.text-field-error{margin:0;font-size:11px;color:var(--destructive)}
.settings{max-width:60rem}
.settings a{color:var(--link)}
.settings h2{font-size:13px;font-weight:600;margin:0 0 8px}
.settings-section{display:grid;gap:10px;justify-items:start}
.settings-row{display:grid;grid-template-columns:minmax(10rem,14rem) minmax(12rem,1fr) auto;gap:12px;align-items:start;width:100%}
.settings-rule{width:100%;border-top:1px solid var(--border);padding-top:8px}
.settings-rule .fold-trigger{color:var(--foreground);font-size:13px}
.settings-grid{display:grid;align-items:start;grid-template-columns:repeat(auto-fill,minmax(16rem,1fr));gap:10px 16px;margin:10px 0}
.settings-save{display:flex;flex-wrap:wrap;gap:10px;align-items:center}
.settings-problems{color:var(--destructive);margin:0;flex-basis:100%}
.signed-in a{margin-right:8px}
`
