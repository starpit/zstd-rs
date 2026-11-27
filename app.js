"use strict";

const LEVELS = ["Fastest", "Default", "Better", "Best"];
const ZSTD_LEVEL = { Fastest: "1", Default: "3", Better: "7", Best: "11" };
const SERIES = ["var(--series-1)", "var(--series-2)", "var(--series-3)", "var(--series-4)"];
const METRICS = {
  mb_per_s_median: { label: "MB/s (median)", short: "MB/s", higherIsBetter: true },
  cycles_per_byte: { label: "cycles per byte", short: "cycles/B", higherIsBetter: false },
  instructions_per_byte: { label: "instructions per byte", short: "instructions/B", higherIsBetter: false },
  ratio: { label: "compressed size (% of input)", short: "size", higherIsBetter: false },
};
const SVG_NS = "http://www.w3.org/2000/svg";

let data = null;
const state = { machine: null, input: null, metric: "mb_per_s_median" };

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
  return el("details", { class: "table-view" }, [el("summary", { text: "Table" }), table]);
}

function header(figure, title, subtitle) {
  figure.replaceChildren(el("figcaption", { text: title }));
  if (subtitle) figure.append(el("div", { class: "chart-subtitle", text: subtitle }));
}

// ---------- charts ----------

/** Grouped columns: one group per category, one column per series. Values may be null. */
function columnChart(figure, { title, subtitle, categories, series, format, unit, width = 400 }) {
  header(figure, title, subtitle);
  const all = series.flatMap((s) => s.values).filter((v) => v !== null);
  if (all.length === 0) {
    figure.append(el("div", { class: "empty", text: "No data for this input yet." }));
    return;
  }
  figure.append(legend(series, "bar"));
  const W = width, H = 250, left = 48, right = 8, top = 22, bottom = 30;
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
    root.append(svg("text", { x: left + c * groupW + groupW / 2, y: H - 10, "text-anchor": "middle" }, category));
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

/** Lines over the commits of the stack, with a crosshair. Values may be null (gaps). */
function lineChart(figure, { title, subtitle, series, format, unit }) {
  header(figure, title, subtitle);
  const commits = data.commits;
  const all = series.flatMap((s) => s.values).filter((v) => v !== null);
  if (all.length === 0) {
    figure.append(el("div", { class: "empty", text: "No commit stack measurements for this input on this machine." }));
    return;
  }
  figure.append(legend(series, "line"));
  const W = 1100, H = 300, left = 56, right = 110, top = 14, bottom = 34;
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
  const tickEvery = Math.max(1, Math.ceil(commits.length / 16));
  commits.forEach((_, i) => {
    if (i % tickEvery === 0 || i === commits.length - 1) {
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
  const latest = m && m.latest;
  const parts = [
    `${data.commits.length - 1} commits of ${data.tip} on top of ${data.base}`,
    info ? `${info.cpu}, ${info.cores} cores, ${info.os}` : "",
    latest ? `newest full run ${new Date(latest.timestamp * 1000).toISOString().slice(0, 10)} at ${latest.commit.slice(0, 10)}${latest.dirty ? " (uncommitted changes)" : ""}` : "no full run yet",
  ];
  document.getElementById("subtitle").textContent = parts.filter(Boolean).join(" · ");
}

function tile(label, value, note) {
  return el("div", { class: "tile" }, [
    el("div", { class: "label", text: label }),
    el("div", { class: "value", text: value }),
    el("div", { class: "note", text: note }),
  ]);
}

function renderKpis() {
  const box = document.getElementById("kpis");
  box.replaceChildren();
  const m = machine();
  const run = m && m.latest;
  const input = state.input;
  if (run) {
    const ours = find(run, { input, implementation: "ruzstd", operation: "compress", level: "Default", threads: 1 });
    const theirs = find(run, { input, implementation: "zstd", operation: "compress", level: "3", threads: 1 });
    if (ours && theirs && ours.status === "ok") {
      box.append(tile("Default output vs zstd -3", pct(100 * (ours.compressed_bytes / theirs.compressed_bytes - 1)),
        `${fmt(ours.compressed_bytes / 1e6, 2)} MB vs ${fmt(theirs.compressed_bytes / 1e6, 2)} MB on ${input}`));
    }
    const threads = run.threads;
    const oursMt = find(run, { input, implementation: "ruzstd", operation: "compress", level: "Fastest", threads });
    const theirsMt = find(run, { input, implementation: "zstd", operation: "compress", level: "1", threads });
    if (oursMt && theirsMt && oursMt.status === "ok") {
      box.append(tile(`Fastest on ${threads} threads vs zstd -1 -T${threads}`, `${fmt(oursMt.mb_per_s_median / theirsMt.mb_per_s_median, 2)}×`,
        `${fmt(oursMt.mb_per_s_median)} vs ${fmt(theirsMt.mb_per_s_median)} MB/s on ${input}`));
    }
  }
  const stack = m ? m.stack : [];
  const firstLast = (pick) => {
    const values = stack.map((run) => pick(run)).filter((v) => v !== null && v !== undefined);
    return values.length >= 2 ? [values[0], values[values.length - 1]] : null;
  };
  const useCycles = stack.some((r) => r && r.counters);
  const metric = useCycles ? "cycles_per_byte" : "mb_per_s_median";
  const speedup = (pair) => (useCycles ? pair[0] / pair[1] : pair[1] / pair[0]);
  const fastest = firstLast((run) => metricValue(run, find(run, { input, implementation: "ruzstd", operation: "compress", level: "Fastest", threads: 1 }), metric));
  if (fastest) {
    box.append(tile("Fastest compression since the base", `${fmt(speedup(fastest), 1)}× faster`,
      `${useCycles ? "cycles per byte" : "MB/s"}: ${fmt(fastest[0])} → ${fmt(fastest[1])} on ${input}`));
  }
  const decode = firstLast((run) => metricValue(run, find(run, { input, implementation: "ruzstd", operation: "decompress", frame: "zstd-3" }), metric));
  if (decode) {
    box.append(tile("Decoding zstd -3 frames since the base", `${fmt(speedup(decode), 1)}× faster`,
      `${useCycles ? "cycles per byte" : "MB/s"}: ${fmt(decode[0])} → ${fmt(decode[1])} on ${input}`));
  }
}

function renderLatest() {
  const m = machine();
  const run = m && m.latest;
  const input = state.input;
  const bytes = inputBytes(run, input);
  const compress = (implementation, level, threads, metric) =>
    metricValue(run, find(run, { input, implementation, operation: "compress", level, threads }), metric);
  const two = (values) => [
    { name: "ruzstd", color: SERIES[0], values: values("ruzstd") },
    { name: "libzstd", color: SERIES[1], values: values("zstd") },
  ];
  const levelOf = (implementation, level) => (implementation === "zstd" ? ZSTD_LEVEL[level] : level);
  const threads = run ? run.threads : null;
  columnChart(document.getElementById("chart-size"), {
    title: "Compressed size",
    subtitle: bytes ? `% of ${input} (${fmt(bytes / 1e6, 1)} MB), lower is better` : "lower is better",
    categories: LEVELS,
    series: two((impl) => LEVELS.map((l) => compress(impl, levelOf(impl, l), 1, "ratio"))),
    format: (v) => fmt(v, 1),
    unit: "%",
  });
  columnChart(document.getElementById("chart-speed"), {
    title: "Compression speed, one thread",
    subtitle: "MB of input per second (median), higher is better",
    categories: LEVELS,
    series: two((impl) => LEVELS.map((l) => compress(impl, levelOf(impl, l), 1, "mb_per_s_median"))),
    format: (v) => fmt(v, 0),
    unit: "MB/s",
  });
  columnChart(document.getElementById("chart-speed-mt"), {
    title: `Compression speed, ${threads ?? "all"} threads`,
    subtitle: "compress_to_vec_parallel vs libzstd -T, higher is better",
    categories: LEVELS,
    series: two((impl) => LEVELS.map((l) => compress(impl, levelOf(impl, l), threads, "mb_per_s_median"))),
    format: (v) => fmt(v, 0),
    unit: "MB/s",
  });
  const frames = run ? [...new Set(run.results.filter((r) => r.operation === "decompress" && r.input === input).map((r) => r.frame))] : [];
  columnChart(document.getElementById("chart-decode"), {
    title: "Decompression speed",
    subtitle: "MB of output per second (median) by the frame being decoded, higher is better",
    categories: frames,
    series: two((impl) => frames.map((frame) =>
      metricValue(run, find(run, { input, implementation: impl, operation: "decompress", frame }), "mb_per_s_median"))),
    format: (v) => fmt(v, 0),
    unit: "MB/s",
    width: 1100,
  });
}

function stackSeries(pick) {
  const stack = machine() ? machine().stack : [];
  return stack.map((run) => (run ? pick(run) : null));
}

/** The chosen input if the commit stack was measured on it, else the first one it was measured on */
function stackInput() {
  const runs = (machine() ? machine().stack : []).filter(Boolean);
  const has = (name) => runs.some((r) => r.inputs.some((i) => i.name === name));
  if (has(state.input) || runs.length === 0) return state.input;
  return ["decodecorpus", ...runs[0].inputs.map((i) => i.name)].find(has);
}

function renderStack() {
  const input = stackInput();
  const note = input === state.input ? "" : ` (the commit stack was not measured on ${state.input})`;
  const metric = state.metric;
  const info = METRICS[metric];
  const anyCounters = (machine() ? machine().stack : []).some((r) => r && r.counters);
  document.getElementById("stack-lede").textContent =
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
  renderCommits();
}

function renderCommits() {
  const list = document.getElementById("commits");
  list.replaceChildren();
  const input = stackInput();
  const stack = machine() ? machine().stack : [];
  // The deltas follow the metric chosen for the commit charts
  const speedMetric = state.metric === "ratio" ? null : state.metric;
  const lowerIsBetter = speedMetric && !METRICS[speedMetric].higherIsBetter;
  const cases = [
    ...LEVELS.map((level) => ({ label: `${level} compression`, filter: { implementation: "ruzstd", operation: "compress", level, threads: 1 } })),
    { label: "decoding zstd -3", filter: { implementation: "ruzstd", operation: "decompress", frame: "zstd-3" } },
  ];
  let previous = null;
  data.commits.forEach((commit, i) => {
    const run = stack[i];
    const item = el("li");
    const hash = el("code", { text: commit.short });
    const head = el("div", { class: "commit-head" }, [
      el("span", { class: "index", text: i === 0 ? "base" : `#${i}` }),
      data.repo_url ? el("a", { href: `${data.repo_url}/commit/${commit.commit}` }, [hash]) : hash,
      el("span", { class: "subject", text: commit.subject }),
    ]);
    item.append(head);
    item.append(el("div", {
      class: "commit-meta",
      text: `${commit.author} · ${commit.date.slice(0, 10)} · ${commit.files_changed} files, +${commit.insertions} −${commit.deletions}`,
    }));
    if (run && previous) {
      const deltas = el("div", { class: "deltas" });
      for (const c of cases) {
        const before = find(previous, { input, ...c.filter });
        const after = find(run, { input, ...c.filter });
        if (!after || after.status !== "ok") continue;
        if (!before || before.status !== "ok") {
          deltas.append(el("span", { class: "delta good" }, [document.createTextNode(`${c.label}: `), el("strong", { text: "new" })]));
          continue;
        }
        const change = speedMetric && before[speedMetric] ? 100 * (after[speedMetric] / before[speedMetric] - 1) : 0;
        const better = lowerIsBetter ? change < 0 : change > 0;
        if (Math.abs(change) >= 3) {
          deltas.append(el("span", { class: `delta ${better ? "good" : "bad"}` }, [
            document.createTextNode(`${c.label} ${METRICS[speedMetric].short} `),
            el("strong", { text: `${better ? "▲ " : "▼ "}${pct(change)}` }),
          ]));
        }
        if (c.filter.operation === "compress" && after.compressed_bytes !== before.compressed_bytes) {
          const sizeChange = 100 * (after.compressed_bytes / before.compressed_bytes - 1);
          if (Math.abs(sizeChange) >= 0.05) {
            deltas.append(el("span", { class: `delta ${sizeChange < 0 ? "good" : "bad"}` }, [
              document.createTextNode(`${c.label} size `),
              el("strong", { text: `${sizeChange < 0 ? "▲ " : "▼ "}${pct(sizeChange)}` }),
            ]));
          }
        }
      }
      if (deltas.childElementCount) item.append(deltas);
    } else if (!run) {
      item.append(el("div", { class: "commit-meta", text: "not measured on this machine" }));
    }
    if (commit.body) {
      item.append(el("details", {}, [el("summary", { text: "Commit message" }), el("pre", { text: commit.body })]));
    }
    list.append(item);
    if (run) previous = run;
  });
}

function renderMethod() {
  const box = document.getElementById("method");
  box.replaceChildren();
  const m = machine();
  const run = m && (m.latest || m.stack.filter(Boolean).pop());
  box.append(el("p", {
    text: "Every number on this page comes from the benchmark suite in ruzstd/benches/suite.rs. Each case runs once to warm up, " +
      "then until it has run for a minimum time and a minimum number of times (full profile: 1 s and 5 runs, quick profile: " +
      "0.2 s and 3 runs). Speeds are uncompressed bytes per second, the median of the runs. On macOS the suite also reads the " +
      "process' instruction and cycle counters, which other load on the machine affects much less than the run times.",
  }));
  if (run) {
    box.append(el("p", { text: `Machine: ${run.machine.cpu}, ${run.machine.cores} cores, ${run.machine.os}/${run.machine.arch}, ${run.rustc}.` }));
    const inputs = el("ul");
    for (const input of run.inputs) inputs.append(el("li", { text: `${input.name}: ${fmt(input.bytes / 1e6, 1)} MB, ${input.source}` }));
    box.append(el("p", { text: "Inputs:" }), inputs);
  }
  box.append(el("p", {
    text: "To reproduce: RUZSTD_BENCH_MACHINE=<name> cargo bench --bench suite for a full run (scripts/fetch-corpus.sh adds the " +
      "Silesia corpus), and scripts/bench-stack.sh master HEAD for the commit stack. scripts/build-site.py turns bench-data/ into this page.",
  }));
  if (m) {
    const links = el("ul");
    const files = [m.latest, ...m.stack].filter(Boolean).map((r) => r.file);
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

function fillSelect(select, values, current) {
  select.replaceChildren(...values.map((v) => el("option", { value: v, text: v })));
  if (values.includes(current)) select.value = current;
  return select.value;
}

function inputsOf(m) {
  const runs = [m.latest, ...m.stack].filter(Boolean);
  const names = [];
  for (const run of runs) for (const input of run.inputs) if (!names.includes(input.name)) names.push(input.name);
  return names;
}

function setupTheme() {
  const button = document.getElementById("theme");
  const stored = localStorage.getItem("theme");
  if (stored) document.documentElement.dataset.theme = stored;
  const dark = () => document.documentElement.dataset.theme === "dark" ||
    (!document.documentElement.dataset.theme && matchMedia("(prefers-color-scheme: dark)").matches);
  const label = () => { button.textContent = dark() ? "Light" : "Dark"; };
  label();
  button.addEventListener("click", () => {
    const theme = dark() ? "light" : "dark";
    document.documentElement.dataset.theme = theme;
    localStorage.setItem("theme", theme);
    label();
  });
}

async function main() {
  setupTheme();
  data = await (await fetch("data.json")).json();
  const machines = Object.keys(data.machines);
  if (machines.length === 0) {
    document.getElementById("subtitle").textContent = "No benchmark results yet.";
    return;
  }
  const machineSelect = document.getElementById("machine");
  const inputSelect = document.getElementById("input");
  const metricSelect = document.getElementById("metric");
  state.machine = fillSelect(machineSelect, machines, machines[0]);
  const refreshInputs = () => {
    const names = inputsOf(machine());
    const preferred = ["silesia (all files)", "decodecorpus"].find((n) => names.includes(n)) ?? names[0];
    state.input = fillSelect(inputSelect, names, state.input ?? preferred);
  };
  refreshInputs();
  machineSelect.addEventListener("change", () => { state.machine = machineSelect.value; refreshInputs(); render(); });
  inputSelect.addEventListener("change", () => { state.input = inputSelect.value; render(); });
  metricSelect.addEventListener("change", () => { state.metric = metricSelect.value; renderStack(); });
  // Instruction counts don't depend on other load on the machine, so they make the steadiest default
  if (machine().stack.some((r) => r && r.counters)) {
    state.metric = "instructions_per_byte";
    metricSelect.value = state.metric;
  }
  render();
}

main();
