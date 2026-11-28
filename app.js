"use strict";

const LEVELS = ["Fastest", "Default", "Better", "Best"];
const ZSTD_LEVEL = { Fastest: "1", Default: "3", Better: "7", Best: "11" };
const SERIES = ["var(--series-1)", "var(--series-2)", "var(--series-3)", "var(--series-4)"];
const METRICS = {
  mb_per_s_median: { label: "MB/s (median)", short: "MB/s", higherIsBetter: true },
  mb_per_s_best: { label: "MB/s (best run)", short: "MB/s", higherIsBetter: true },
  cycles_per_byte: { label: "cycles per byte", short: "cycles/B", higherIsBetter: false },
  instructions_per_byte: { label: "instructions per byte", short: "instructions/B", higherIsBetter: false },
  ratio: { label: "compressed size (% of input)", short: "size", higherIsBetter: false },
};
const SVG_NS = "http://www.w3.org/2000/svg";

let data = null;
const state = { os: "all", machine: null, run: null, input: null, speed: "mb_per_s_median", metric: "mb_per_s_median", frame: "zstd-3" };

/** The implementations compared, each with a fixed color, in the order of their bars: from the
 * release, to the commit, to libzstd */
const IMPLEMENTATIONS = {
  "ruzstd-release": { color: SERIES[2], name: (run) => `ruzstd ${run && run.release ? run.release : "release"} (crates.io)` },
  ruzstd: { color: SERIES[0], name: (run) => `ruzstd ${run ? run.commit.slice(0, 7) : ""}`.trim() },
  zstd: { color: SERIES[1], name: () => "libzstd" },
};

// ---------- small helpers ----------

function el(tag, attrs = {}, children = []) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k === "text") node.textContent = v;
    else if (k === "class") node.className = v;
    else node.setAttribute(k, v);
  }
  for (const child of children) node.append(child);
  return node;
}

function svg(tag, attrs = {}, text) {
  const node = document.createElementNS(SVG_NS, tag);
  for (const [k, v] of Object.entries(attrs)) node.setAttribute(k, v);
  if (text !== undefined) node.textContent = text;
  return node;
}

function fmt(value, digits) {
  if (value === null || value === undefined || Number.isNaN(value)) return "–";
  const abs = Math.abs(value);
  const d = digits ?? (abs >= 100 ? 0 : abs >= 10 ? 1 : 2);
  return value.toLocaleString("en-US", { minimumFractionDigits: d, maximumFractionDigits: d });
}

/** Round axis ticks from 0 to at least `max`: about four steps of 1, 2, 2.5 or 5 times a power of ten */
function niceTicks(max) {
  if (!(max > 0)) return [0, 1];
  const rough = max / 4;
  const exp = Math.pow(10, Math.floor(Math.log10(rough)));
  const step = [1, 2, 2.5, 5, 10].map((m) => m * exp).find((s) => s >= rough);
  const ticks = [];
  for (let v = 0; v < max + step * 0.999; v += step) ticks.push(v);
  return ticks;
}

/** Axis ticks: whole numbers in full (with separators), one decimal only where a step needs it */
function tickFormat(value) {
  return value.toLocaleString("en-US", { maximumFractionDigits: Number.isInteger(value) ? 0 : 1 });
}

function pct(value) {
  return `${value > 0 ? "+" : value < 0 ? "−" : "±"}${fmt(Math.abs(value), 1)}%`;
}

const tooltip = document.getElementById("tooltip");

function showTooltip(event, title, rows) {
  tooltip.replaceChildren(el("div", { class: "title", text: title }));
  for (const row of rows) {
    const line = el("div", { class: "row" });
    if (row.color) {
      const key = el("span", { class: "key" });
      key.style.background = row.color;
      line.append(key);
    }
    line.append(el("strong", { text: row.value }), el("span", { text: row.name }));
    tooltip.append(line);
  }
  tooltip.hidden = false;
  const x = Math.min(event.clientX + 14, window.innerWidth - tooltip.offsetWidth - 8);
  const y = Math.min(event.clientY + 14, window.innerHeight - tooltip.offsetHeight - 8);
  tooltip.style.left = `${x}px`;
  tooltip.style.top = `${y}px`;
}

function hideTooltip() {
  tooltip.hidden = true;
}

function legend(series, kind) {
  const box = el("div", { class: "legend" });
  for (const s of series) {
    const mark = el("span", { class: kind === "line" ? "key" : "swatch" });
    mark.style.background = s.color;
    box.append(el("span", {}, [mark, document.createTextNode(s.name)]));
  }
  return box;
}

function tableView(headers, rows) {
  const table = el("table");
  table.append(el("tr", {}, headers.map((h) => el("th", { text: h }))));
  for (const row of rows) table.append(el("tr", {}, row.map((c) => el("td", { text: c }))));
  return el("details", { class: "table-view" }, [el("summary", { text: "Table" }), el("div", { class: "table-scroll" }, [table])]);
}

/** The width a chart has in its figure, in CSS pixels: charts are drawn at that width so their
 * text keeps its size in the narrow columns too */
function chartWidth(figure, fallback) {
  const width = Math.floor(figure.clientWidth);
  return width > 0 ? width : fallback;
}

function header(figure, title, subtitle) {
  figure.replaceChildren(el("figcaption", { text: title }));
  if (subtitle) figure.append(el("div", { class: "chart-subtitle", text: subtitle }));
}

// ---------- charts ----------

/** Grouped columns: one group per category, one column per series. Values may be null. */
function columnChart(figure, { title, subtitle, categories, series, format, unit }) {
  const width = chartWidth(figure, 400);
  header(figure, title, subtitle);
  const all = series.flatMap((s) => s.values).filter((v) => v !== null);
  if (all.length === 0) {
    figure.append(el("div", { class: "empty", text: "No data for this input yet." }));
    return;
  }
  figure.append(legend(series, "bar"));
  // Category names that don't fit under their group go on two lines, broken after a hyphen
  const groupWidth = (width - 56) / categories.length;
  const lines = (category) => (category.length * 6.6 > groupWidth - 6 ? category.split(/(?<=-)/) : [category]);
  const extra = 14 * (Math.max(1, ...categories.map((c) => lines(c).length)) - 1);
  const W = width, H = 250 + extra, left = 48, right = 8, top = 22, bottom = 30 + extra;
  const plotW = W - left - right, plotH = H - top - bottom;
  const ticks = niceTicks(Math.max(...all) * 1.1);
  const max = ticks[ticks.length - 1];
  const y = (v) => top + plotH - (v / max) * plotH;
  const root = svg("svg", { viewBox: `0 0 ${W} ${H}`, role: "img", "aria-label": title });
  ticks.forEach((v, i) => {
    root.append(svg("line", { class: i === 0 ? "axis" : "gridline", x1: left, x2: W - right, y1: y(v), y2: y(v) }));
    root.append(svg("text", { x: left - 6, y: y(v) + 4, "text-anchor": "end" }, tickFormat(v)));
  });
  const groupW = plotW / categories.length;
  const barW = Math.min(width > 600 ? 40 : 30, (groupW - 16) / series.length - 2);
  categories.forEach((category, c) => {
    const groupX = left + c * groupW + (groupW - series.length * (barW + 2) + 2) / 2;
    const name = svg("text", { "text-anchor": "middle" });
    lines(category).forEach((line, n) => {
      name.append(svg("tspan", { x: left + c * groupW + groupW / 2, y: top + plotH + 20 + 14 * n }, line));
    });
    root.append(name);
    series.forEach((s, i) => {
      const v = s.values[c];
      const x = groupX + i * (barW + 2);
      if (v === null) {
        root.append(svg("text", { x: x + barW / 2, y: y(0) - 4, "text-anchor": "middle" }, "–"));
        return;
      }
      const yTop = y(v), r = Math.min(4, barW / 2, y(0) - yTop);
      const path = `M${x},${y(0)} V${yTop + r} Q${x},${yTop} ${x + r},${yTop} H${x + barW - r} Q${x + barW},${yTop} ${x + barW},${yTop + r} V${y(0)} Z`;
      const bar = svg("path", { d: path, class: "bar", fill: s.color });
      root.append(bar);
      // Direct labels only where they fit over their column; the tooltip and the table have them all
      const label = format(v);
      if (label.length * 6.4 <= barW + 4) {
        root.append(svg("text", { class: "value-label", x: x + barW / 2, y: yTop - 5, "text-anchor": "middle" }, label));
      }
      const hit = svg("rect", { class: "hit", x: x - 1, y: top, width: barW + 2, height: plotH, tabindex: 0 });
      const show = (event) => {
        bar.classList.add("active");
        const rect = hit.getBoundingClientRect();
        const pointer = event.clientX !== undefined ? event : { clientX: rect.right, clientY: rect.top };
        showTooltip(pointer, category, series.map((t) => ({
          color: t.color, name: t.name, value: t.values[c] === null ? "–" : `${format(t.values[c])} ${unit}`,
        })));
      };
      const hide = () => { bar.classList.remove("active"); hideTooltip(); };
      hit.addEventListener("pointermove", show);
      hit.addEventListener("pointerleave", hide);
      hit.addEventListener("focus", show);
      hit.addEventListener("blur", hide);
      root.append(hit);
    });
  });
  figure.append(root);
  figure.append(tableView(["", ...series.map((s) => `${s.name} (${unit})`)],
    categories.map((category, c) => [category, ...series.map((s) => s.values[c] === null ? "–" : format(s.values[c]))])));
}

/** Horizontal bars: one row of bars per category, for many categories with long names. `note`
 * gives a text shown at the right of each row (or null). Values may be null. */
function barRows(figure, { title, subtitle, categories, series, format, unit, note }) {
  const width = chartWidth(figure, 1100);
  header(figure, title, subtitle);
  const all = series.flatMap((s) => s.values).filter((v) => v !== null);
  if (all.length === 0) {
    figure.append(el("div", { class: "empty", text: "No data for this run yet." }));
    return;
  }
  figure.append(legend(series, "bar"));
  const barH = 9, gap = 2, groupGap = 14;
  const groupH = series.length * (barH + gap) - gap;
  const narrow = width < 760;
  const W = width, left = narrow ? 124 : 170, right = narrow ? 96 : 150, top = 8, bottom = 24;
  const H = top + categories.length * (groupH + groupGap) - groupGap + bottom;
  const plotW = W - left - right;
  const ticks = niceTicks(Math.max(...all) * 1.04);
  const max = ticks[ticks.length - 1];
  const x = (v) => left + (v / max) * plotW;
  const root = svg("svg", { viewBox: `0 0 ${W} ${H}`, role: "img", "aria-label": title });
  ticks.forEach((v, i) => {
    root.append(svg("line", { class: i === 0 ? "axis" : "gridline", x1: x(v), x2: x(v), y1: top, y2: H - bottom }));
    root.append(svg("text", { x: x(v), y: H - 6, "text-anchor": "middle" }, tickFormat(v)));
  });
  categories.forEach((category, c) => {
    const groupY = top + c * (groupH + groupGap);
    root.append(svg("text", { x: left - 10, y: groupY + groupH / 2 + 4, "text-anchor": "end" }, category));
    const text = note && note(c);
    if (text) root.append(svg("text", { class: "value-label", x: W - right + (narrow ? 8 : 12), y: groupY + groupH / 2 + 4 }, text));
    series.forEach((s, i) => {
      const v = s.values[c];
      const y = groupY + i * (barH + gap);
      if (v === null) {
        root.append(svg("text", { x: x(0) + 4, y: y + barH - 1 }, "–"));
        return;
      }
      const w = Math.max(1, x(v) - x(0)), r = Math.min(4, barH / 2, w);
      const path = `M${x(0)},${y} H${x(0) + w - r} Q${x(0) + w},${y} ${x(0) + w},${y + r} V${y + barH - r} Q${x(0) + w},${y + barH} ${x(0) + w - r},${y + barH} H${x(0)} Z`;
      const bar = svg("path", { d: path, class: "bar", fill: s.color });
      root.append(bar);
      const hit = svg("rect", { class: "hit", x: left, y: y - 1, width: plotW, height: barH + 2, tabindex: 0 });
      const show = (event) => {
        bar.classList.add("active");
        const rect = hit.getBoundingClientRect();
        const pointer = event.clientX !== undefined ? event : { clientX: rect.left + rect.width / 2, clientY: rect.top };
        showTooltip(pointer, category, series.map((t) => ({
          color: t.color, name: t.name, value: t.values[c] === null ? "–" : `${format(t.values[c])} ${unit}`,
        })));
      };
      const hide = () => { bar.classList.remove("active"); hideTooltip(); };
      hit.addEventListener("pointermove", show);
      hit.addEventListener("pointerleave", hide);
      hit.addEventListener("focus", show);
      hit.addEventListener("blur", hide);
      root.append(hit);
    });
  });
  figure.append(root);
  const headers = ["", ...series.map((s) => `${s.name} (${unit})`)];
  if (note) headers.push("");
  figure.append(tableView(headers, categories.map((category, c) => [
    category, ...series.map((s) => s.values[c] === null ? "–" : format(s.values[c])), ...(note ? [note(c) || ""] : []),
  ])));
}

/** Lines over the commits of the stack, with a crosshair. Values may be null (gaps). */
function lineChart(figure, { title, subtitle, series, format, unit }) {
  const width = chartWidth(figure, 1100);
  header(figure, title, subtitle);
  // Up to the last commit any machine measured
  const commits = data.commits.slice(0, (data.measured_until ?? data.commits.length - 1) + 1);
  series = series.map((s) => ({ ...s, values: s.values.slice(0, commits.length) }));
  const all = series.flatMap((s) => s.values).filter((v) => v !== null);
  if (all.length === 0) {
    figure.append(el("div", { class: "empty", text: "No commit stack measurements for this input on this machine." }));
    return;
  }
  figure.append(legend(series, "line"));
  const W = width, H = 300, left = 56, right = 110, top = 14, bottom = 34;
  const plotW = W - left - right, plotH = H - top - bottom;
  const ticks = niceTicks(Math.max(...all) * 1.04);
  const max = ticks[ticks.length - 1];
  const x = (i) => left + (commits.length === 1 ? plotW / 2 : (i / (commits.length - 1)) * plotW);
  const y = (v) => top + plotH - (v / max) * plotH;
  const root = svg("svg", { viewBox: `0 0 ${W} ${H}`, role: "img", "aria-label": title });
  ticks.forEach((v, i) => {
    root.append(svg("line", { class: i === 0 ? "axis" : "gridline", x1: left, x2: W - right, y1: y(v), y2: y(v) }));
    root.append(svg("text", { x: left - 6, y: y(v) + 4, "text-anchor": "end" }, tickFormat(v)));
  });
  const tickEvery = Math.max(1, Math.ceil(commits.length / Math.max(2, Math.min(16, Math.floor(plotW / 36)))));
  commits.forEach((_, i) => {
    // Every tickEvery-th commit and the last, leaving out a tick too close to the last
    const last = commits.length - 1;
    if ((i % tickEvery === 0 && (i === last || x(last) - x(i) >= 28)) || i === last) {
      root.append(svg("text", { x: x(i), y: H - 12, "text-anchor": "middle" }, String(i)));
    }
  });
  root.append(svg("text", { x: left, y: H, "text-anchor": "start" }, "commit (0 = base)"));

  const ends = [];
  series.forEach((s) => {
    let d = "";
    let pen = false;
    s.values.forEach((v, i) => {
      if (v === null) { pen = false; return; }
      d += `${pen ? "L" : "M"}${x(i)},${y(v)} `;
      pen = true;
    });
    root.append(svg("path", { d, fill: "none", stroke: s.color, "stroke-width": 2, "stroke-linejoin": "round", "stroke-linecap": "round" }));
    // Single points (no line through them) still need a mark
    s.values.forEach((v, i) => {
      const isolated = v !== null && (i === 0 || s.values[i - 1] === null) && (i === s.values.length - 1 || s.values[i + 1] === null);
      if (isolated) root.append(svg("circle", { cx: x(i), cy: y(v), r: 3, fill: s.color }));
    });
    const last = s.values.map((v, i) => [v, i]).filter(([v]) => v !== null).pop();
    if (last) {
      root.append(svg("circle", { cx: x(last[1]), cy: y(last[0]), r: 4, fill: s.color, stroke: "var(--surface-1)", "stroke-width": 2 }));
      ends.push({ name: s.name, value: last[0], y: y(last[0]), x: x(last[1]) });
    }
  });
  // Direct labels at the ends, unless they would collide (the legend names the lines anyway)
  ends.sort((a, b) => a.y - b.y);
  const collide = ends.some((e, i) => i > 0 && e.y - ends[i - 1].y < 14);
  if (!collide) {
    for (const e of ends) {
      root.append(svg("text", { class: "value-label", x: e.x + 8, y: e.y + 4 }, `${e.name} ${format(e.value)}`));
    }
  }

  const cross = svg("line", { class: "crosshair", y1: top, y2: top + plotH, visibility: "hidden" });
  root.append(cross);
  const overlay = svg("rect", { class: "hit", x: left - 8, y: top, width: plotW + 16, height: plotH, tabindex: 0 });
  let focused = commits.length - 1;
  const showAt = (i, event) => {
    cross.setAttribute("x1", x(i));
    cross.setAttribute("x2", x(i));
    cross.setAttribute("visibility", "visible");
    const c = commits[i];
    showTooltip(event, `${i}  ${c.short}  ${c.subject}`, series.map((s) => ({
      color: s.color, name: s.name, value: s.values[i] === null ? "–" : `${format(s.values[i])} ${unit}`,
    })));
  };
  overlay.addEventListener("pointermove", (event) => {
    const box = root.getBoundingClientRect();
    const px = ((event.clientX - box.left) / box.width) * W;
    focused = Math.max(0, Math.min(commits.length - 1, Math.round(((px - left) / plotW) * (commits.length - 1))));
    showAt(focused, event);
  });
  const hide = () => { cross.setAttribute("visibility", "hidden"); hideTooltip(); };
  overlay.addEventListener("pointerleave", hide);
  overlay.addEventListener("blur", hide);
  overlay.addEventListener("keydown", (event) => {
    if (event.key === "ArrowLeft") focused = Math.max(0, focused - 1);
    else if (event.key === "ArrowRight") focused = Math.min(commits.length - 1, focused + 1);
    else return;
    event.preventDefault();
    const box = root.getBoundingClientRect();
    showAt(focused, { clientX: box.left + (x(focused) / W) * box.width, clientY: box.top + 20 });
  });
  overlay.addEventListener("focus", () => {
    const box = root.getBoundingClientRect();
    showAt(focused, { clientX: box.left + (x(focused) / W) * box.width, clientY: box.top + 20 });
  });
  root.append(overlay);
  figure.append(root);
  figure.append(tableView(["#", "commit", ...series.map((s) => `${s.name} (${unit})`)],
    commits.map((c, i) => [String(i), `${c.short} ${c.subject}`, ...series.map((s) => s.values[i] === null ? "–" : format(s.values[i]))])));
}

// ---------- data access ----------

function machine() {
  return data.machines[state.machine];
}

/** The chosen run of the suite on the chosen machine */
function run() {
  const m = machine();
  return m && state.run !== null ? m.runs[state.run] || null : null;
}

/** How many times faster `ours` is than `theirs` by the chosen speed metric */
function speedup(ours, theirs, metric) {
  if (ours === null || theirs === null || !ours || !theirs) return null;
  return METRICS[metric].higherIsBetter ? ours / theirs : theirs / ours;
}

/** One series per implementation that has results in the run for these cases */
function implementationSeries(r, values, implementations = Object.keys(IMPLEMENTATIONS)) {
  return implementations
    .filter((impl) => r && r.results.some((x) => x.implementation === impl))
    .map((impl) => ({ name: IMPLEMENTATIONS[impl].name(r), color: IMPLEMENTATIONS[impl].color, values: values(impl) }));
}

function speedUnit(metric) {
  const info = METRICS[metric];
  return `${info.label}, ${info.higherIsBetter ? "higher" : "lower"} is better`;
}

/** Short names for the inputs of a corpus */
function inputLabel(name) {
  return name.replace(/^silesia\//, "");
}

function inputBytes(run, input) {
  const found = run && run.inputs.find((i) => i.name === input);
  return found ? found.bytes : null;
}

function find(run, filter) {
  if (!run) return null;
  return run.results.find((r) => Object.entries(filter).every(([k, v]) => r[k] === v)) || null;
}

function metricValue(run, result, metric) {
  if (!result || result.status !== "ok") return null;
  if (metric === "ratio") {
    const bytes = inputBytes(run, result.input);
    return result.compressed_bytes && bytes ? (100 * result.compressed_bytes) / bytes : null;
  }
  return result[metric] ?? null;
}

// ---------- sections ----------

function renderSubtitle() {
  const m = machine();
  const info = m ? m.machine : null;
  const r = run();
  const parts = [
    `${data.commits.length - 1} commits of ${data.tip} on top of ${data.base}`,
    info ? `${info.cpu}, ${info.cores} cores, ${info.os}/${info.arch}` : "",
    r ? `${r.profile} run ${new Date(r.timestamp * 1000).toISOString().slice(0, 10)} at ${r.commit.slice(0, 10)}${r.dirty ? " (uncommitted changes)" : ""}` +
      (r.release ? `, against ruzstd ${r.release} and libzstd` : ", against libzstd") : "no full run yet",
  ];
  document.getElementById("subtitle").textContent = parts.filter(Boolean).join(" · ");
}

function tile(label, value, note) {
  return el("cds-tile", { class: "kpi" }, [
    el("div", { class: "label", text: label }),
    el("div", { class: "value", text: value }),
    el("div", { class: "note", text: note }),
  ]);
}

/** The headline numbers, at the top of the compression and of the decompression column */
function renderKpis() {
  const compress = document.getElementById("kpis-compress");
  const decompress = document.getElementById("kpis-decode");
  compress.replaceChildren();
  decompress.replaceChildren();
  const m = machine();
  const run = window.run();
  const input = state.input;
  if (run) {
    const ours = find(run, { input, implementation: "ruzstd", operation: "compress", level: "Default", threads: 1 });
    const theirs = find(run, { input, implementation: "zstd", operation: "compress", level: "3", threads: 1 });
    if (ours && theirs && ours.status === "ok") {
      compress.append(tile("Default output vs zstd -3", pct(100 * (ours.compressed_bytes / theirs.compressed_bytes - 1)),
        `${fmt(ours.compressed_bytes / 1e6, 2)} MB vs ${fmt(theirs.compressed_bytes / 1e6, 2)} MB on ${input}`));
    }
    const threads = run.threads;
    const oursMt = find(run, { input, implementation: "ruzstd", operation: "compress", level: "Fastest", threads });
    const theirsMt = find(run, { input, implementation: "zstd", operation: "compress", level: "1", threads });
    if (oursMt && theirsMt && oursMt.status === "ok") {
      compress.append(tile(`Fastest on ${threads} threads vs zstd -1 -T${threads}`, `${fmt(oursMt.mb_per_s_median / theirsMt.mb_per_s_median, 2)}×`,
        `${fmt(oursMt.mb_per_s_median)} vs ${fmt(theirsMt.mb_per_s_median)} MB/s on ${input}`));
    }
    const decode = (implementation) => metricValue(run, find(run, { input, implementation, operation: "decompress", frame: "zstd-3" }), state.speed);
    const vsRelease = speedup(decode("ruzstd"), decode("ruzstd-release"), state.speed);
    if (vsRelease !== null) {
      decompress.append(tile(`Decoding zstd -3 frames vs ruzstd ${run.release}`, `${fmt(vsRelease, 1)}× faster`,
        `${METRICS[state.speed].short}: ${fmt(decode("ruzstd-release"))} → ${fmt(decode("ruzstd"))} on ${input}`));
    }
  }
  const stack = m ? m.stack : [];
  const firstLast = (pick) => {
    const values = stack.map((run) => pick(run)).filter((v) => v !== null && v !== undefined);
    return values.length >= 2 ? [values[0], values[values.length - 1]] : null;
  };
  const useCycles = stack.some((r) => r && r.counters);
  const metric = useCycles ? "cycles_per_byte" : "mb_per_s_median";
  const stackSpeedup = (pair) => (useCycles ? pair[0] / pair[1] : pair[1] / pair[0]);
  const fastest = firstLast((run) => metricValue(run, find(run, { input, implementation: "ruzstd", operation: "compress", level: "Fastest", threads: 1 }), metric));
  if (fastest) {
    compress.append(tile("Fastest compression since the base", `${fmt(stackSpeedup(fastest), 1)}× faster`,
      `${useCycles ? "cycles per byte" : "MB/s"}: ${fmt(fastest[0])} → ${fmt(fastest[1])} on ${input}`));
  }
  const decodeStack = firstLast((run) => metricValue(run, find(run, { input, implementation: "ruzstd", operation: "decompress", frame: "zstd-3" }), metric));
  if (decodeStack) {
    decompress.append(tile("Decoding zstd -3 frames since the base", `${fmt(stackSpeedup(decodeStack), 1)}× faster`,
      `${useCycles ? "cycles per byte" : "MB/s"}: ${fmt(decodeStack[0])} → ${fmt(decodeStack[1])} on ${input}`));
  }
}

function renderLatest() {
  const r = run();
  const input = state.input;
  const bytes = inputBytes(r, input);
  const speed = state.speed;
  const compress = (implementation, level, threads, metric) =>
    metricValue(r, find(r, { input, implementation, operation: "compress", level, threads }), metric);
  const levelOf = (implementation, level) => (implementation === "zstd" ? ZSTD_LEVEL[level] : level);
  const threads = r ? r.threads : null;
  const perLevel = (threads, metric) => (impl) => LEVELS.map((l) => compress(impl, levelOf(impl, l), threads, metric));
  const speedFormat = (v) => fmt(v, METRICS[speed].short === "MB/s" ? 0 : undefined);
  columnChart(document.getElementById("chart-size"), {
    title: "Compressed size",
    subtitle: bytes ? `% of ${input} (${fmt(bytes / 1e6, 1)} MB), lower is better` : "lower is better",
    categories: LEVELS,
    series: implementationSeries(r, perLevel(1, "ratio")),
    format: (v) => fmt(v, 1),
    unit: "%",
  });
  columnChart(document.getElementById("chart-speed"), {
    title: "Compression speed, one thread",
    subtitle: speedUnit(speed),
    categories: LEVELS,
    series: implementationSeries(r, perLevel(1, speed)),
    format: speedFormat,
    unit: METRICS[speed].short,
  });
  // The release has no multithreaded compression
  columnChart(document.getElementById("chart-speed-mt"), {
    title: `Compression speed, ${threads ?? "all"} threads`,
    subtitle: `compress_to_vec_parallel vs libzstd -T; ${speedUnit(speed)}`,
    categories: LEVELS,
    series: implementationSeries(r, perLevel(threads, speed), ["ruzstd", "zstd"]),
    format: speedFormat,
    unit: METRICS[speed].short,
  });
  const frames = r ? [...new Set(r.results.filter((x) => x.operation === "decompress" && x.input === input).map((x) => x.frame))] : [];
  columnChart(document.getElementById("chart-decode"), {
    title: `Decompression speed, ${input}`,
    subtitle: `by the frame being decoded; ${speedUnit(speed)}`,
    categories: frames,
    series: implementationSeries(r, (impl) => frames.map((frame) =>
      metricValue(r, find(r, { input, implementation: impl, operation: "decompress", frame }), speed))),
    format: speedFormat,
    unit: METRICS[speed].short,
  });
  renderDecodeInputs();
}

/** Decoding one kind of frame, on every input of the run */
function renderDecodeInputs() {
  const r = run();
  const speed = state.speed;
  const frame = state.frame;
  const inputs = r ? r.inputs.map((i) => i.name) : [];
  const value = (impl, input) => metricValue(r, find(r, { input, implementation: impl, operation: "decompress", frame }), speed);
  barRows(document.getElementById("chart-decode-inputs"), {
    title: `Decompression speed of ${frame} frames, every input`,
    subtitle: `${speedUnit(speed)}; on the right ruzstd's speed relative to libzstd`,
    categories: inputs.map(inputLabel),
    series: implementationSeries(r, (impl) => inputs.map((input) => value(impl, input))),
    format: (v) => fmt(v, METRICS[speed].short === "MB/s" ? 0 : undefined),
    unit: METRICS[speed].short,
    note: (c) => {
      const ratio = speedup(value("ruzstd", inputs[c]), value("zstd", inputs[c]), speed);
      return ratio === null ? null : `${fmt(ratio, 2)}× libzstd`;
    },
  });
  renderDecodeHeadline();
}

/** The headline of the notes on decoding, from the chosen run */
function renderDecodeHeadline() {
  const box = document.getElementById("decode-headline");
  box.replaceChildren();
  const r = run();
  if (!r) {
    box.append(el("p", { text: "No run of the suite on this machine yet." }));
    return;
  }
  const speed = state.speed;
  const corpus = r.inputs.filter((i) => i.name.startsWith("silesia/")).map((i) => i.name);
  const inputs = corpus.length ? corpus : r.inputs.map((i) => i.name);
  const what = corpus.length ? `the ${corpus.length} Silesia files` : `the ${inputs.length} inputs`;
  const ratios = (theirs) => ["zstd-1", "zstd-3"].flatMap((frame) => inputs.map((input) => {
    const get = (impl) => metricValue(r, find(r, { input, implementation: impl, operation: "decompress", frame }), speed);
    return speedup(get("ruzstd"), get(theirs), speed);
  })).filter((v) => v !== null);
  const vsZstd = ratios("zstd");
  const vsRelease = ratios("ruzstd-release");
  const sentence = [];
  if (vsZstd.length) {
    const good = vsZstd.filter((v) => v >= 0.97).length;
    sentence.push(el("strong", { text: `Decoding ${what} runs at ${fmt(Math.min(...vsZstd), 2)}–${fmt(Math.max(...vsZstd), 2)}× libzstd's speed` }),
      document.createTextNode(` (frames of zstd -1 and -3, ${METRICS[speed].label}); ${good} of ${vsZstd.length} at 0.97× or better.`));
  }
  if (vsRelease.length) {
    sentence.push(document.createTextNode(` Against ruzstd ${r.release}: ${fmt(Math.min(...vsRelease), 1)}–${fmt(Math.max(...vsRelease), 1)}× faster.`));
  }
  if (!sentence.length) sentence.push(document.createTextNode("This run has no libzstd results to compare with."));
  box.append(el("p", {}, sentence));
  box.append(el("p", {
    class: "chart-subtitle",
    text: `${r.profile} run at ${r.commit.slice(0, 10)}, ${new Date(r.timestamp * 1000).toISOString().slice(0, 10)}, ` +
      `${r.machine.cpu}. Wall clock speeds suffer from other load on the machine; cycles and instructions per byte much less.`,
  }));
}

/** The machine the commit charts show: the chosen one if it measured the commit stack, else the one
 * that measured most of it */
function stackMachineName() {
  const count = (name) => data.machines[name].stack.filter(Boolean).length;
  if (state.machine && count(state.machine) > 0) return state.machine;
  const names = Object.keys(data.machines).filter((n) => count(n) > 0);
  return names.sort((a, b) => count(b) - count(a))[0] ?? state.machine;
}

function stackOf() {
  const name = stackMachineName();
  return name ? data.machines[name].stack : [];
}

function stackSeries(pick) {
  const stack = stackOf();
  return stack.map((run) => (run ? pick(run) : null));
}

/** The chosen input if the commit stack was measured on it, else the first one it was measured on */
function stackInput() {
  const runs = stackOf().filter(Boolean);
  const has = (name) => runs.some((r) => r.inputs.some((i) => i.name === name));
  if (has(state.input) || runs.length === 0) return state.input;
  return ["decodecorpus", ...runs[0].inputs.map((i) => i.name)].find(has);
}

function renderStack() {
  renderStackCharts();
  renderPlan();
}

/** The commit charts and the text above them */
function renderStackCharts() {
  const input = stackInput();
  const note = input === state.input ? "" : ` (the commit stack was not measured on ${state.input})`;
  const metric = state.metric;
  const info = METRICS[metric];
  const anyCounters = stackOf().some((r) => r && r.counters);
  const other = stackMachineName() !== state.machine;
  document.getElementById("stack-lede").textContent =
    (other ? `This machine didn't measure the commits one by one; these are the results of ${machineLabel(stackMachineName())}. ` : ``) +
    `The quick profile of the suite at the base and at every commit, measured with the same harness. ` +
    `Hover a commit for its numbers. Speed is wall clock time and suffers from other load on the machine` +
    (anyCounters ? `; cycles per byte come from the CPU's counters and suffer less, and instructions per byte don't depend on ` +
      `the load at all (but miss effects like cache misses). The changes listed with each commit use the chosen metric and ` +
      `leave out changes below 3%.` : `.`);
  const format = metric === "ratio" ? (v) => fmt(v, 1) : (v) => fmt(v);
  const unit = metric === "ratio" ? "%" : info.short;
  lineChart(document.getElementById("chart-stack-compress"), {
    title: `Compression: ${info.label}`,
    subtitle: `${input}${note}, one thread, ${info.higherIsBetter ? "higher" : "lower"} is better; gaps are levels that didn't exist yet`,
    series: LEVELS.map((level, i) => ({
      name: level,
      color: SERIES[i],
      values: stackSeries((run) => metricValue(run, find(run, { input, implementation: "ruzstd", operation: "compress", level, threads: 1 }), metric)),
    })),
    format,
    unit,
  });
  const decodeMetric = metric === "ratio" ? "mb_per_s_median" : metric;
  const decodeInfo = METRICS[decodeMetric];
  const frames = [["zstd-1", "zstd -1 frames"], ["zstd-3", "zstd -3 frames"], ["ruzstd-Default", "ruzstd Default frames"]];
  lineChart(document.getElementById("chart-stack-decode"), {
    title: `Decompression: ${decodeInfo.label}`,
    subtitle: `${input}${note}, ${decodeInfo.higherIsBetter ? "higher" : "lower"} is better`,
    series: frames.map(([frame, name], i) => ({
      name,
      color: SERIES[i],
      values: stackSeries((run) => metricValue(run, find(run, { input, implementation: "ruzstd", operation: "decompress", frame }), decodeMetric)),
    })),
    format: (v) => fmt(v),
    unit: decodeInfo.short,
  });
}

const DELTA_CASES = [
  ...LEVELS.map((level) => ({ label: `${level} compression`, filter: { implementation: "ruzstd", operation: "compress", level, threads: 1 } })),
  { label: "decoding zstd -3", filter: { implementation: "ruzstd", operation: "decompress", frame: "zstd-3" } },
];

/** An arrow in the direction of a change; its color says whether the change is good */
function arrow(change) {
  return change > 0 ? "▲ " : "▼ ";
}

/** How each case changed at commit `i` against the last measured commit before it:
 * {label, isNew} or {label, speed, size} as ratios after / before (null where not measured) */
function commitChanges(i, input) {
  const stack = stackOf();
  const run = stack[i];
  let previous = null;
  for (let j = i - 1; j >= 0 && !previous; j--) previous = stack[j];
  if (!run || !previous) return null;
  const metric = state.metric === "ratio" ? null : state.metric;
  const changes = [];
  for (const c of DELTA_CASES) {
    const before = find(previous, { input, ...c.filter });
    const after = find(run, { input, ...c.filter });
    if (!after || after.status !== "ok") continue;
    if (!before || before.status !== "ok") {
      changes.push({ label: c.label, isNew: true });
      continue;
    }
    changes.push({
      label: c.label,
      speed: metric && before[metric] && after[metric] ? after[metric] / before[metric] : null,
      size: c.filter.operation === "compress" ? after.compressed_bytes / before.compressed_bytes : null,
    });
  }
  return changes;
}

/** The changes worth showing, as delta labels */
function deltaLabels(changes) {
  const box = el("div", { class: "deltas" });
  const metric = state.metric === "ratio" ? null : state.metric;
  const lowerIsBetter = metric && !METRICS[metric].higherIsBetter;
  for (const c of changes) {
    if (c.isNew) {
      box.append(el("span", { class: "delta good" }, [document.createTextNode(`${c.label}: `), el("strong", { text: "new" })]));
      continue;
    }
    if (c.speed !== null) {
      const change = 100 * (c.speed - 1);
      const better = lowerIsBetter ? change < 0 : change > 0;
      if (Math.abs(change) >= 3) {
        box.append(el("span", { class: `delta ${better ? "good" : "bad"}` }, [
          document.createTextNode(`${c.label} ${METRICS[metric].short} `),
          el("strong", { text: `${arrow(change)}${pct(change)}` }),
        ]));
      }
    }
    if (c.size !== null) {
      const change = 100 * (c.size - 1);
      if (Math.abs(change) >= 0.05) {
        box.append(el("span", { class: `delta ${change < 0 ? "good" : "bad"}` }, [
          document.createTextNode(`${c.label} size `),
          el("strong", { text: `${arrow(change)}${pct(change)}` }),
        ]));
      }
    }
  }
  return box;
}

function commitItem(i, input) {
  const commit = data.commits[i];
  const item = el("li");
  const hash = el("code", { text: commit.short });
  item.append(el("div", { class: "commit-head" }, [
    el("span", { class: "index", text: i === 0 ? "base" : `#${i}` }),
    data.repo_url ? el("a", { href: `${data.repo_url}/commit/${commit.commit}` }, [hash]) : hash,
    el("span", { class: "subject", text: commit.subject }),
  ]));
  item.append(el("div", {
    class: "commit-meta",
    text: `${commit.author} · ${commit.date.slice(0, 10)} · ${commit.files_changed} files, +${commit.insertions} −${commit.deletions}`,
  }));
  const changes = commitChanges(i, input);
  if (changes) {
    const deltas = deltaLabels(changes);
    if (deltas.childElementCount) item.append(deltas);
  } else if (!stackOf()[i]) {
    item.append(el("div", { class: "commit-meta", text: "not measured on this machine" }));
  }
  if (commit.body) {
    item.append(el("details", {}, [el("summary", { text: "Commit message" }), el("pre", { text: commit.body })]));
  }
  return item;
}

const STATUS = {
  proposed: "proposed",
  hold: "on hold",
  open: "open upstream",
  merged: "merged upstream",
  fork: "only on this fork",
  unassigned: "not in the plan",
};

/** The changes of a pull request: the changes of its commits, multiplied */
function prChanges(pr, input) {
  const total = new Map();
  let measured = 0;
  for (const i of pr.commit_indices) {
    const changes = commitChanges(i, input);
    if (!changes) continue;
    measured++;
    for (const c of changes) {
      const t = total.get(c.label) || { label: c.label, isNew: false, speed: null, size: null };
      if (c.isNew) t.isNew = true;
      else {
        if (c.speed !== null && !t.isNew) t.speed = (t.speed ?? 1) * c.speed;
        if (c.size !== null && !t.isNew) t.size = (t.size ?? 1) * c.size;
      }
      total.set(c.label, t);
    }
  }
  return { changes: [...total.values()], measured };
}

/** The Carbon tag color of each status */
const STATUS_TAG = {
  proposed: "green",
  hold: "warm-gray",
  open: "blue",
  merged: "purple",
  fork: "cool-gray",
  unassigned: "gray",
};

function statusTag(status) {
  return el("cds-tag", { size: "sm", type: STATUS_TAG[status] || "gray", text: STATUS[status] || status });
}

/** The headline of a pull request's measured effect, from the same changes as its card: its largest
 * change in the commit chart metric (if 3% or more), else the levels it adds, else its largest change
 * in compressed size. Returns {main: {value, label, good} or null, more: text or null, measured}, or
 * null if none of its commits were measured */
function prHeadline(pr, input) {
  const { changes, measured } = prChanges(pr, input);
  if (!measured) return null;
  const metric = state.metric === "ratio" ? null : state.metric;
  const added = changes.filter((c) => c.isNew).map((c) => c.label.replace(/ compression$/, ""));
  const largest = (key, threshold) => changes
    .filter((c) => !c.isNew && c[key] !== null && Math.abs(c[key] - 1) >= threshold)
    .sort((a, b) => Math.abs(Math.log(b[key])) - Math.abs(Math.log(a[key])))[0];
  const speed = metric ? largest("speed", 0.03) : null;
  const size = largest("size", 0.0005);
  const sizeHeadline = (c) => {
    const change = 100 * (c.size - 1);
    return { value: `${arrow(change)}${pct(change)}`, label: `${c.label} size`, good: change < 0 };
  };
  if (speed) {
    const change = 100 * (speed.speed - 1);
    const good = METRICS[metric].higherIsBetter ? change > 0 : change < 0;
    const sizeNote = size ? `${sizeHeadline(size).label} ${sizeHeadline(size).value}` : null;
    return {
      main: { value: `${arrow(change)}${pct(change)}`, label: `${speed.label}, ${METRICS[metric].short}`, good },
      more: added.length ? `new: ${added.join(", ")}` : sizeNote,
      measured,
    };
  }
  if (added.length) return { main: { value: "new", label: `${added.join(", ")} compression`, good: true }, more: null, measured };
  if (size) return { main: sizeHeadline(size), more: null, measured };
  return { main: null, more: null, measured };
}

/** A tile of the summary at the top: links to the pull request's card further down */
function prTile(pr, track, input) {
  const tile = el("cds-clickable-tile", { class: "pr-tile", href: `#pr-${pr.id}` });
  tile.append(el("div", { class: "pr-tile-top" }, [el("span", { class: "pr-id", text: pr.id }), statusTag(pr.status)]));
  // Long paths like CompressionLevel::Default may break after the ::
  tile.append(el("div", { class: "pr-tile-title", title: pr.title, text: pr.title.replaceAll("::", "::​") }));
  const headline = prHeadline(pr, input);
  const effect = el("div", { class: "pr-effect" });
  if (!headline) {
    effect.append(el("div", { class: "pr-effect-value", text: "–" }),
      el("div", { class: "pr-effect-label", text: "not measured commit by commit yet" }));
  } else if (!headline.main) {
    effect.append(el("div", { class: "pr-effect-value", text: "±0" }),
      el("div", { class: "pr-effect-label", text: state.metric === "ratio" ? "no change in size" : "no change of 3% or more" }));
  } else {
    effect.append(el("div", { class: `pr-effect-value ${headline.main.good ? "good" : "bad"}`, text: headline.main.value }),
      el("div", { class: "pr-effect-label", text: headline.main.label }));
    if (headline.more) effect.append(el("div", { class: "pr-effect-label", text: headline.more }));
  }
  tile.append(effect);
  const n = pr.commit_indices.length;
  const meta = [track ? track.title : "not in the plan", `${n} commit${n === 1 ? "" : "s"}`];
  if (headline && headline.measured < n) meta.push(`${headline.measured} measured`);
  tile.append(el("div", { class: "pr-tile-meta", text: meta.join(" · ") }));
  return tile;
}

/** The tracks of the plan with their pull requests, and the pull requests in no track at the end */
function planTracks(plan) {
  const known = new Set(plan.tracks.map((t) => t.id));
  return [...plan.tracks, { id: null, title: "Not in the plan yet", about: "" }]
    .map((track) => ({ track, prs: plan.prs.filter((pr) => (track.id === null ? !known.has(pr.track) : pr.track === track.id)) }))
    .filter(({ prs }) => prs.length);
}

/** The summary of the plan at the top of the page: a tile per pull request, by track. Those only
 * on this fork get a line instead. */
function renderSummary(input) {
  const box = document.getElementById("summary-tiles");
  const lede = document.getElementById("summary-lede");
  box.replaceChildren();
  const plan = data.plan;
  if (!plan) {
    lede.replaceChildren(document.createTextNode("No plan for pull requests yet (pr-plan.json); see "),
      el("a", { href: "#prs", text: "the commits" }), document.createTextNode(" below."));
    return;
  }
  const metric = state.metric === "ratio" ? null : METRICS[state.metric];
  const upstream = planTracks(plan).filter(({ track }) => track.id !== "fork");
  const count = upstream.reduce((n, { prs }) => n + prs.length, 0);
  lede.textContent = `${count} pull requests in ${upstream.length} tracks that don't depend on each other; within a track ` +
    `each builds on the one before. Each tile shows the largest change its commits made on ${input}, on ` +
    `${machineLabel(stackMachineName())}, in ${metric ? metric.label : "compressed size"} (the commit chart metric). ` +
    `Select a tile for its commits and details below.`;
  // The small tracks first, so they can share a row, and the fork's last; otherwise in the order of the plan
  const rank = ({ track, prs }) => (track.id === "fork" ? 2 : prs.length > 3 ? 1 : 0);
  const tracks = planTracks(plan).sort((a, b) => rank(a) - rank(b));
  for (const { track, prs } of tracks) {
    if (track.id === "fork") {
      const note = el("p", { class: "fork-note" }, [document.createTextNode(`${track.title}, not meant to go upstream: `)]);
      prs.forEach((pr, i) => {
        if (i) note.append(document.createTextNode(", "));
        note.append(el("a", { href: `#pr-${pr.id}`, text: pr.title }),
          document.createTextNode(` (${pr.commit_indices.length} commit${pr.commit_indices.length === 1 ? "" : "s"})`));
      });
      box.append(note);
      continue;
    }
    box.append(el("div", { class: "track", style: `--count: ${prs.length}` }, [
      el("h3", { class: "track-title" }, [
        document.createTextNode(track.title),
        el("span", { class: "track-count", text: `${prs.length} pull request${prs.length === 1 ? "" : "s"}` }),
      ]),
      el("div", { class: "pr-tiles" }, prs.map((pr) => prTile(pr, track.id === null ? null : track, input))),
    ]));
  }
}

function prCard(pr, input) {
  const commits = pr.commit_indices.map((i) => data.commits[i]);
  const insertions = commits.reduce((n, c) => n + c.insertions, 0);
  const deletions = commits.reduce((n, c) => n + c.deletions, 0);
  const authors = [...new Set(commits.map((c) => c.author))];
  const card = el("li", { class: "pr", id: `pr-${pr.id}` });
  const tile = el("cds-tile", { class: "pr-card" });
  const head = el("div", { class: "pr-head" }, [
    el("span", { class: "pr-id", text: pr.id }),
    el("span", { class: "pr-title", text: pr.title }),
    statusTag(pr.status),
  ]);
  if (pr.upstream_pr && data.plan.upstream) {
    head.append(el("a", { href: `https://github.com/${data.plan.upstream}/pull/${pr.upstream_pr}`, text: `#${pr.upstream_pr}` }));
  }
  tile.append(head);
  const meta = [`${commits.length} commit${commits.length === 1 ? "" : "s"}`, `+${insertions} −${deletions}`, authors.join(", ")];
  if (pr.depends_on && pr.depends_on.length) meta.push(`builds on ${pr.depends_on.join(", ")}`);
  tile.append(el("div", { class: "commit-meta", text: meta.join(" · ") }));
  tile.append(el("p", { class: "pr-summary", text: pr.summary }));
  if (pr.work) tile.append(el("p", { class: "pr-work" }, [el("strong", { text: "To do: " }), document.createTextNode(pr.work)]));
  if (pr.track !== "fork") {
    const { changes, measured } = prChanges(pr, input);
    if (measured) {
      const deltas = deltaLabels(changes);
      if (deltas.childElementCount) tile.append(deltas);
      if (measured < pr.commit_indices.length) {
        tile.append(el("div", { class: "commit-meta", text: `measured on ${measured} of its ${pr.commit_indices.length} commits` }));
      }
    } else {
      tile.append(el("div", { class: "commit-meta", text: "not measured commit by commit yet" }));
    }
  }
  const list = el("ol", { class: "commits" }, pr.commit_indices.map((i) => commitItem(i, input)));
  const item = el("cds-accordion-item", { class: "pr-commits" }, [
    el("span", { slot: "title", text: `The ${commits.length} commit${commits.length === 1 ? "" : "s"}` }),
    list,
  ]);
  tile.append(el("cds-accordion", { size: "sm" }, [item]));
  card.append(tile);
  return card;
}

function renderPlan() {
  const box = document.getElementById("plan");
  box.replaceChildren();
  const input = stackInput();
  renderSummary(input);
  const plan = data.plan;
  const lede = document.getElementById("plan-lede");
  if (!plan) {
    lede.textContent = "No plan for pull requests yet (pr-plan.json); the commits in order:";
    box.append(el("ol", { class: "commits" }, data.commits.map((_, i) => commitItem(i, input))));
    return;
  }
  const metric = state.metric === "ratio" ? null : METRICS[state.metric];
  lede.replaceChildren(
    document.createTextNode(`${plan.about} `),
    document.createTextNode(`The changes listed are measured on ${input}, on ${machineLabel(stackMachineName())},` +
      (metric ? ` in ${metric.label} (the commit chart metric) and compressed size, leaving out changes below 3%. ` : " in compressed size. ") +
      "A pull request's change multiplies the changes of its commits, each measured against the commit before it on this branch."),
  );
  for (const { track, prs } of planTracks(plan)) {
    box.append(el("h3", { text: track.title }));
    if (track.about) {
      const about = el("p", { class: "lede", text: `${track.about} ` });
      for (const n of track.upstream_prs || []) {
        about.append(el("a", { href: `https://github.com/${plan.upstream}/pull/${n}`, text: `Upstream #${n}` }), document.createTextNode(" "));
      }
      box.append(about);
    }
    box.append(el("ol", { class: "prs" }, prs.map((pr) => prCard(pr, input))));
  }
}

function renderMethod() {
  const box = document.getElementById("method");
  box.replaceChildren();
  const m = machine();
  const run = window.run() || (m && m.stack.filter(Boolean).pop());
  box.append(el("p", {
    text: "Every number on this page comes from the benchmark suite in ruzstd/benches/suite.rs. Each case runs once to warm up, " +
      "then until it has run for a minimum time and a minimum number of times (full profile: 1 s and 5 runs, quick profile: " +
      "0.2 s and 3 runs). Speeds are uncompressed bytes per second, the median (or best) of the runs. On macOS the suite also reads the " +
      "process' instruction and cycle counters, which other load on the machine affects much less than the run times. " +
      "Full runs also measure the latest ruzstd release from crates.io (the ruzstd_release dev-dependency) and libzstd (through the zstd crate).",
  }));
  if (run) {
    box.append(el("p", { text: `Machine: ${run.machine.cpu}, ${run.machine.cores} cores, ${run.machine.os}/${run.machine.arch}, ${run.rustc}.` }));
    const inputs = el("ul");
    for (const input of run.inputs) inputs.append(el("li", { text: `${input.name}: ${fmt(input.bytes / 1e6, 1)} MB, ${input.source}` }));
    box.append(el("p", { text: "Inputs:" }), inputs);
  }
  box.append(el("p", {}, [
    document.createTextNode("To reproduce the numbers on another machine and add them to this page, see "),
    el("a", { href: "#contribute", text: "Run it on your machine" }),
    document.createTextNode(" below."),
  ]));
  if (m) {
    const links = el("ul");
    const files = [...m.runs, ...m.stack].filter(Boolean).map((r) => r.file);
    for (const file of [...new Set(files)]) links.append(el("li", {}, [el("a", { href: file, text: file })]));
    box.append(el("details", { class: "table-view" }, [el("summary", { text: "Raw result files" }), links]));
  }
}

function render() {
  renderSubtitle();
  renderKpis();
  renderLatest();
  renderStack();
  renderMethod();
}

// ---------- setup ----------

/** The Carbon web components the page uses; app.js waits for them before it fills them in */
const CARBON_ELEMENTS = ["cds-select", "cds-select-item", "cds-tile", "cds-clickable-tile", "cds-tag", "cds-accordion", "cds-accordion-item", "cds-button"];
/** Carbon's color tokens of its four themes, pinned like the components in index.html */
const CARBON_THEMES = "https://cdn.jsdelivr.net/npm/@carbon/themes@11.86.0/+esm";

/** Selects `value` in a Carbon select: sets its value, and marks the item for when it renders again */
function setSelectValue(select, value) {
  for (const item of select.querySelectorAll("cds-select-item")) item.toggleAttribute("selected", item.getAttribute("value") === value);
  select.value = value;
}

/** Fills a Carbon select with [value, label] pairs and selects `current` if it is one of them, else
 * the first one. Returns the selected value. */
function fillSelect(select, options, current) {
  const pairs = options.map((o) => (Array.isArray(o) ? o : [o, o]));
  const value = pairs.some(([v]) => v === current) ? current : pairs.length ? pairs[0][0] : "";
  select.replaceChildren(...pairs.map(([v, label]) => el("cds-select-item", { value: v, text: label })));
  setSelectValue(select, value);
  return value;
}

/** Calls `handler` with the new value whenever the user chooses an item in a Carbon select */
function onSelect(select, handler) {
  select.addEventListener("cds-select-selected", (event) => {
    setSelectValue(select, event.detail.value);
    handler(event.detail.value);
  });
}

function inputsOf(m) {
  const runs = [run(), ...m.stack].filter(Boolean);
  const names = [];
  for (const r of runs) for (const input of r.inputs) if (!names.includes(input.name)) names.push(input.name);
  return names;
}

function machineLabel(name) {
  const info = data.machines[name].machine;
  return `${info.cpu}, ${info.cores} cores (${name})`;
}

function runLabel(r) {
  const date = new Date(r.timestamp * 1000).toISOString().slice(0, 10);
  return `${date} · ${r.commit.slice(0, 7)}${r.dirty ? " (dirty)" : ""} · ${r.profile}`;
}

function isDark() {
  return document.documentElement.dataset.theme === "dark" ||
    (!document.documentElement.dataset.theme && matchMedia("(prefers-color-scheme: dark)").matches);
}

let carbonThemes = null;

/** Sets Carbon's tokens on the page: g10 in light mode (white tiles on a light gray page, like the
 * charts were made for), g100 in dark mode */
function applyCarbonTheme() {
  const name = isDark() ? "g100" : "g10";
  document.documentElement.dataset.carbonTheme = name;
  if (!carbonThemes) return;
  const style = document.documentElement.style;
  const set = (token, value) => {
    if (typeof value === "string" || typeof value === "number") style.setProperty(`--cds-${carbonThemes.formatTokenName(token)}`, String(value));
  };
  for (const [token, value] of Object.entries(carbonThemes.themes[name])) set(token, value);
  // The tokens of components (tags, buttons) have a value per theme
  for (const tokens of [carbonThemes.tagTokens, carbonThemes.buttonTokens]) {
    for (const [token, values] of Object.entries(tokens || {})) set(token, values && values[name]);
  }
}

function setupTheme() {
  const button = document.getElementById("theme");
  const stored = localStorage.getItem("theme");
  if (stored) document.documentElement.dataset.theme = stored;
  const label = () => { button.textContent = isDark() ? "Light" : "Dark"; };
  label();
  applyCarbonTheme();
  import(CARBON_THEMES)
    .then((module) => { carbonThemes = module; applyCarbonTheme(); })
    .catch((error) => console.warn("Carbon's theme tokens didn't load; the components keep their defaults", error));
  button.addEventListener("click", () => {
    const theme = isDark() ? "light" : "dark";
    document.documentElement.dataset.theme = theme;
    localStorage.setItem("theme", theme);
    label();
    applyCarbonTheme();
  });
  matchMedia("(prefers-color-scheme: dark)").addEventListener("change", () => { label(); applyCarbonTheme(); });
}

/** The repository and branch in the instructions to run the suite, from the data of the site */
function fillRepo() {
  for (const node of document.querySelectorAll("[data-fill]")) {
    const kind = node.dataset.fill;
    if (kind === "repo" && data.repo_url) node.textContent = data.repo_url;
    if (kind === "branch" && data.tip && data.tip !== "HEAD") node.textContent = data.tip;
    if (kind === "repo-link" && data.repo_url) {
      node.href = data.repo_url;
      node.textContent = data.repo_url.replace(/^https:\/\/github\.com\//, "");
    }
  }
}

/** Draws the charts again when their width changes, so their text keeps its size */
function redrawOnResize() {
  const widths = () => [...document.querySelectorAll("figure.chart")].map((f) => Math.floor(f.clientWidth)).join();
  let drawn = widths();
  let timer = null;
  window.addEventListener("resize", () => {
    clearTimeout(timer);
    timer = setTimeout(() => {
      if (widths() === drawn) return;
      hideTooltip();
      renderLatest();
      renderStackCharts();
      drawn = widths();
    }, 150);
  });
}

async function main() {
  setupTheme();
  const [response] = await Promise.all([fetch("data.json"), ...CARBON_ELEMENTS.map((name) => customElements.whenDefined(name))]);
  data = await response.json();
  fillRepo();
  const machines = Object.keys(data.machines);
  if (machines.length === 0) {
    document.getElementById("subtitle").textContent = "No benchmark results yet.";
    return;
  }
  const osSelect = document.getElementById("os");
  const machineSelect = document.getElementById("machine");
  const runSelect = document.getElementById("run");
  const inputSelect = document.getElementById("input");
  const speedSelect = document.getElementById("speed");
  const metricSelect = document.getElementById("metric");
  const frameSelect = document.getElementById("frame");
  const oses = [...new Set(machines.map((n) => data.machines[n].machine.os))].sort();
  state.os = fillSelect(osSelect, [["all", `all (${oses.length})`], ...oses], "all");
  const refreshInputs = () => {
    const names = inputsOf(machine());
    const preferred = ["silesia (all files)", "decodecorpus"].find((n) => names.includes(n)) ?? names[0];
    state.input = fillSelect(inputSelect, names, state.input ?? preferred);
    const r = run();
    const frames = r ? [...new Set(r.results.filter((x) => x.operation === "decompress").map((x) => x.frame))] : [];
    state.frame = fillSelect(frameSelect, frames, state.frame);
  };
  const refreshRuns = () => {
    const m = machine();
    state.run = m.runs.length ? Number(fillSelect(runSelect, m.runs.map((r, i) => [String(i), runLabel(r)]), String(m.default_run))) : null;
    runSelect.disabled = !m.runs.length;
    // Counters only exist on some OSes; without them speed is measured in MB/s
    const r = run();
    const counterMetric = state.speed === "cycles_per_byte" || state.speed === "instructions_per_byte";
    if (r && counterMetric && !r.counters) state.speed = "mb_per_s_median";
    for (const item of speedSelect.querySelectorAll("cds-select-item")) {
      const value = item.getAttribute("value");
      item.toggleAttribute("disabled", !(r && r.counters) && (value === "cycles_per_byte" || value === "instructions_per_byte"));
    }
    setSelectValue(speedSelect, state.speed);
    refreshInputs();
  };
  const refreshMachines = () => {
    const names = machines.filter((n) => state.os === "all" || data.machines[n].machine.os === state.os);
    state.machine = fillSelect(machineSelect, names.map((n) => [n, machineLabel(n)]), state.machine ?? data.default_machine ?? names[0]);
    refreshRuns();
  };
  // The best run is the least affected by other load on the machine (the median and even the
  // cycle counts suffer from it, the cycles through the caches other processes share)
  state.speed = "mb_per_s_best";
  refreshMachines();
  onSelect(osSelect, (value) => { state.os = value; refreshMachines(); render(); });
  onSelect(machineSelect, (value) => { state.machine = value; refreshRuns(); render(); });
  onSelect(runSelect, (value) => { state.run = Number(value); refreshInputs(); render(); });
  onSelect(inputSelect, (value) => { state.input = value; render(); });
  onSelect(speedSelect, (value) => { state.speed = value; renderKpis(); renderLatest(); });
  onSelect(metricSelect, (value) => { state.metric = value; renderStack(); });
  onSelect(frameSelect, (value) => { state.frame = value; renderDecodeInputs(); });
  // Instruction counts don't depend on other load on the machine, so they make the steadiest default
  if (stackOf().some((r) => r && r.counters)) state.metric = "instructions_per_byte";
  setSelectValue(metricSelect, state.metric);
  render();
  redrawOnResize();
}

main();
