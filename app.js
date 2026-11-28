"use strict";

const LEVELS = ["Fastest", "Default", "Better", "Best"];
const ZSTD_LEVEL = { Fastest: "1", Default: "3", Better: "7", Best: "11" };
const METRICS = {
  mb_per_s_median: { label: "MB/s (median)", short: "MB/s", higherIsBetter: true },
  mb_per_s_best: { label: "MB/s (best run)", short: "MB/s", higherIsBetter: true },
  cycles_per_byte: { label: "cycles per byte", short: "cycles/B", higherIsBetter: false },
  instructions_per_byte: { label: "instructions per byte", short: "instructions/B", higherIsBetter: false },
  ratio: { label: "compressed size (% of input)", short: "size", higherIsBetter: false },
};

/** Carbon Charts, pinned like the components in index.html (loaded by main) */
const CARBON_CHARTS = "https://cdn.jsdelivr.net/npm/@carbon/charts@1.27.27/+esm";
let Charts = null;

/** The series colors: the first hues of Carbon's categorical palette (purple, cyan, teal,
 * yellow), at the steps that pass the palette checks (lightness band, chroma, color vision
 * deficiency and normal vision separation of every pair, contrast) on the light and on the dark
 * chart surfaces. A series keeps its slot whatever else is shown: color follows the entity. */
const PALETTE = {
  light: ["#8a3ffc", "#0072c3", "#009d9a", "#b28600"], // purple 60, cyan 60, teal 50, yellow 50
  dark: ["#a56eff", "#0072c3", "#009d9a", "#b28600"], // purple 50, cyan 60, teal 50, yellow 50
};

function seriesColor(slot) {
  return PALETTE[isDark() ? "dark" : "light"][slot];
}

let data = null;
const state = {
  os: "all", machine: null, run: null, input: null, speed: "mb_per_s_median", metric: "mb_per_s_median", frame: "zstd-3",
  // "values" or "relative": the run charts as multiples of libzstd, the commit charts of the base commit
  scale: "values", stackScale: "values",
};

/** The implementations compared, each with a fixed color slot, in the order of their bars: from
 * the release, to the commit, to libzstd */
const IMPLEMENTATIONS = {
  "ruzstd-release": { slot: 0, name: (run) => `ruzstd ${run && run.release ? run.release : "release"} (crates.io)` },
  ruzstd: { slot: 1, name: (run) => `ruzstd ${run ? run.commit.slice(0, 7) : ""}`.trim() },
  zstd: { slot: 2, name: () => "libzstd" },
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

function fmt(value, digits) {
  if (value === null || value === undefined || Number.isNaN(value)) return "–";
  const abs = Math.abs(value);
  const d = digits ?? (abs >= 100 ? 0 : abs >= 10 ? 1 : 2);
  return value.toLocaleString("en-US", { minimumFractionDigits: d, maximumFractionDigits: d });
}

function pct(value) {
  return `${value > 0 ? "+" : value < 0 ? "−" : "±"}${fmt(Math.abs(value), 1)}%`;
}

function escapeHtml(text) {
  return String(text).replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);
}

/** A Carbon link */
function link(href, text) {
  return el("cds-link", { href, text });
}

/** A Carbon accordion with one item, folded */
function fold(title, content, size = "sm") {
  return el("cds-accordion", { size }, [
    el("cds-accordion-item", {}, [el("span", { slot: "title", text: title }), content]),
  ]);
}

// ---------- charts ----------

/** The Carbon charts on the page, by the id of their figure */
const charts = new Map();

/** The heading of a chart (its title and what it shows) above the chart's holder */
function chartFrame(figure, title, subtitle) {
  let head = figure.querySelector(":scope > .chart-head");
  let holder = figure.querySelector(":scope > .chart-holder");
  let notes = figure.querySelector(":scope > .chart-notes");
  if (!holder) {
    head = el("div", { class: "chart-head" });
    holder = el("div", { class: "chart-holder" });
    notes = el("div", { class: "chart-notes" });
    figure.replaceChildren(head, holder, notes);
  }
  head.replaceChildren(el("figcaption", { text: title }));
  if (subtitle) head.append(el("p", { class: "chart-subtitle", text: subtitle }));
  notes.replaceChildren();
  return { holder, notes };
}

/** Draws (or updates) a Carbon chart of type `Type` in a figure; with no data, says so instead */
function drawChart(figure, Type, rows, options, empty) {
  // A new chart each time: updating one in place (model.setOptions, setData) leaves the line
  // charts without their tooltips. Destroying a chart removes its holder; chartFrame makes another.
  const old = charts.get(figure.id);
  if (old) old.destroy();
  charts.delete(figure.id);
  const { holder, notes } = chartFrame(figure, options.title, options.subtitle);
  if (!rows.length) {
    holder.replaceChildren(el("p", { class: "empty", text: empty }));
    return notes;
  }
  const full = {
    ...options,
    title: undefined,
    subtitle: undefined,
    // The theme whose background is the tile the chart sits in (layer 1 of g10 and of g100)
    theme: isDark() ? "g90" : "white",
    animations: false,
    resizable: true,
    legend: { position: "top", alignment: "left", clickable: true, truncation: { type: "none" }, ...(options.legend || {}) },
    toolbar: {
      enabled: true,
      numberOfIcons: 2,
      controls: [{ type: "Show as data-table" }, { type: "Make fullscreen" }, { type: "Export as CSV" }, { type: "Export as PNG" }],
    },
    accessibility: { svgAriaLabel: options.title },
    tooltip: { truncation: { type: "none" }, showTotal: false, ...(options.tooltip || {}) },
    // Carbon reads the label of the series in tooltips and the table from here before tooltip.groupLabel
    locale: { translations: { group: (options.tooltip && options.tooltip.groupLabel) || "Group" } },
  };
  holder.replaceChildren();
  charts.set(figure.id, new Type(holder, { data: rows, options: full }));
  return notes;
}

/** The tooltip of a chart: Carbon's own, with lines of text added below it */
function tooltipWith(extra) {
  return (items, html) => {
    const lines = extra(items).filter(Boolean);
    return lines.length ? html + lines.map((l) => `<div class="tooltip-note">${escapeHtml(l)}</div>`).join("") : html;
  };
}

/** Rows for Carbon Charts from series (each {name, slot, values}) over categories; values may be null */
function chartRows(categories, series) {
  return series.flatMap((s) => categories.flatMap((key, i) => (s.values[i] === null ? [] : [{ group: s.name, key, value: s.values[i] }])));
}

/** Carbon's colors for the series, by their slot */
function colorScale(series) {
  return { scale: Object.fromEntries(series.map((s) => [s.name, seriesColor(s.slot)])) };
}

/** A note for the categories a series has no value for */
function missingNote(categories, series) {
  return series.map((s) => {
    const missing = categories.filter((_, i) => s.values[i] === null);
    return missing.length && missing.length < categories.length ? `${s.name} has no ${missing.join(", ")}.` : null;
  }).filter(Boolean);
}

/** A reference line on the value axis, like libzstd's 1× in the relative charts: {value, label}
 * and a color slot, or no slot for a neutral gray (where the series are levels, whose colors would
 * clash with the implementations') */
function thresholds(reference) {
  if (!reference) return undefined;
  const color = reference.slot === undefined ? (isDark() ? "#8d8d8d" : "#6f6f6f") : seriesColor(reference.slot); // gray 50 / gray 60
  return [{ value: reference.value, label: reference.label, fillColor: color }];
}

/** Ticks of a value axis: multiples (a reference at 1) with two digits */
function tickFormatter(reference) {
  return reference && reference.value === 1 ? (v) => fmt(v, 2) : (v) => fmt(v, Number.isInteger(v) ? 0 : 1);
}

/** Grouped columns: one group per category, one column per series. `note(category)` gives a line
 * for the tooltip (or null). `reference` draws a line on the value axis (see thresholds). */
function barChart(figure, { title, subtitle, categories, categoryName, groupName, series, format, unit, reference, height = "320px", note, empty = "No data for this input yet." }) {
  const notes = drawChart(figure, Charts.GroupedBarChart, chartRows(categories, series), {
    title,
    subtitle,
    height,
    axes: {
      left: { mapsTo: "value", title: unit, includeZero: true, ticks: { formatter: tickFormatter(reference) }, thresholds: thresholds(reference) },
      bottom: { mapsTo: "key", scaleType: Charts.ScaleTypes.LABELS, title: categoryName, domain: categories, truncation: { type: "none" } },
    },
    bars: { maxWidth: 40 },
    color: colorScale(series),
    tooltip: {
      groupLabel: groupName,
      valueFormatter: (v) => (typeof v === "number" ? format(v) : v),
      customHTML: note ? tooltipWith((items) => [note(items[0] && items[0].key)]) : undefined,
    },
  }, empty);
  for (const text of missingNote(categories, series)) notes.append(el("p", { text }));
}

/** Horizontal grouped bars: one group per category (many, with long names) */
function horizontalBarChart(figure, { title, subtitle, categories, categoryName, groupName, series, format, unit, reference, note, empty = "No data for this run yet." }) {
  const notes = drawChart(figure, Charts.GroupedBarChart, chartRows(categories, series), {
    title,
    subtitle,
    height: `${Math.max(320, 100 + categories.length * (series.length * 12 + 26))}px`,
    axes: {
      // The first category on top
      left: { mapsTo: "key", scaleType: Charts.ScaleTypes.LABELS, title: categoryName, domain: [...categories].reverse(), truncation: { type: "none" } },
      bottom: { mapsTo: "value", title: unit, includeZero: true, ticks: { formatter: tickFormatter(reference) }, thresholds: thresholds(reference) },
    },
    color: colorScale(series),
    tooltip: {
      groupLabel: groupName,
      valueFormatter: (v) => (typeof v === "number" ? format(v) : v),
      customHTML: note ? tooltipWith((items) => [note(items[0] && items[0].key)]) : undefined,
    },
  }, empty);
  for (const text of missingNote(categories, series)) notes.append(el("p", { text }));
}

/** Lines over the commits of the stack, with gaps where there is no value */
function lineChart(figure, { title, subtitle, groupName, series, format, unit, reference }) {
  // Up to the last commit any machine measured
  const commits = data.commits.slice(0, (data.measured_until ?? data.commits.length - 1) + 1);
  const rows = series.flatMap((s) => commits.map((_, i) => ({ group: s.name, key: i, value: s.values[i] ?? null })));
  const hasValues = rows.some((r) => r.value !== null);
  drawChart(figure, Charts.LineChart, hasValues ? rows : [], {
    title,
    subtitle,
    height: "360px",
    axes: {
      bottom: { mapsTo: "key", scaleType: Charts.ScaleTypes.LINEAR, title: "commit (0 = base)", domain: [0, commits.length - 1] },
      left: { mapsTo: "value", title: unit, includeZero: true, ticks: { formatter: tickFormatter(reference) }, thresholds: thresholds(reference) },
    },
    points: { radius: 2.5 },
    color: colorScale(series),
    tooltip: {
      groupLabel: groupName,
      valueFormatter: (v, label) => (typeof v === "number" && label !== "commit (0 = base)" ? format(v) : v),
      customHTML: (items, html) => {
        const i = items[0] && items[0].key;
        const c = commits[i];
        const head = c ? `<div class="tooltip-commit"><strong>${i === 0 ? "base" : `#${i}`}</strong> <code>${escapeHtml(c.short)}</code> ${escapeHtml(c.subject)}</div>` : "";
        return head + html;
      },
    },
  }, "No commit stack measurements for this input on this machine.");
}

/** Redraws the charts in the colors of the theme */
function rethemeCharts() {
  if (!data || !Charts) return;
  renderLatest();
  renderStackCharts();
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
    .map((impl) => ({ name: IMPLEMENTATIONS[impl].name(r), slot: IMPLEMENTATIONS[impl].slot, values: values(impl) }));
}

/** The series of a chart of the chosen run: the measured values of each implementation, or (in
 * relative mode) each one's as a multiple of libzstd's, with libzstd as the line at 1×. `values(impl)`
 * gives an implementation's values over the categories; `measured` is how the chart shows them
 * otherwise ({format, unit, subtitle}). */
function compared(r, values, metric, measured, implementations = Object.keys(IMPLEMENTATIONS)) {
  const hasZstd = r && r.results.some((x) => x.implementation === "zstd");
  if (state.scale !== "relative" || !hasZstd) return { series: implementationSeries(r, values, implementations), ...measured };
  const zstd = values("zstd");
  const others = implementations.filter((impl) => impl !== "zstd");
  if (metric === "ratio") {
    // Sizes differ by percents, which bars of multiples starting at 0 wouldn't show: the difference
    const larger = (impl) => values(impl).map((v, i) => (v === null || zstd[i] === null ? null : 100 * (v / zstd[i] - 1)));
    return {
      series: implementationSeries(r, larger, others),
      format: (v) => pct(v),
      unit: "% larger than libzstd's output",
      subtitle: "how much larger than libzstd's output, lower is better; libzstd is the line at 0",
      reference: { value: 0, label: "libzstd", slot: IMPLEMENTATIONS.zstd.slot },
    };
  }
  const relative = (impl) => values(impl).map((v, i) => (v === null || zstd[i] === null ? null : speedup(v, zstd[i], metric)));
  return {
    series: implementationSeries(r, relative, others),
    format: (v) => `${fmt(v, 2)}×`,
    unit: "× libzstd's speed",
    subtitle: `speed as a multiple of libzstd's (by ${METRICS[metric].label}), higher is better; libzstd is the line at 1×`,
    reference: { value: 1, label: "libzstd", slot: IMPLEMENTATIONS.zstd.slot },
  };
}

function geomean(values) {
  const v = values.filter((x) => x !== null && x > 0);
  return v.length ? Math.exp(v.reduce((sum, x) => sum + Math.log(x), 0) / v.length) : null;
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
  barChart(document.getElementById("chart-size"), {
    title: "Compressed size",
    categories: LEVELS,
    categoryName: "level",
    groupName: "implementation",
    ...compared(r, perLevel(1, "ratio"), "ratio", {
      subtitle: bytes ? `% of ${input} (${fmt(bytes / 1e6, 1)} MB), lower is better` : "lower is better",
      format: (v) => fmt(v, 1),
      unit: "%",
    }),
  });
  barChart(document.getElementById("chart-speed"), {
    title: "Compression speed, one thread",
    categories: LEVELS,
    categoryName: "level",
    groupName: "implementation",
    ...compared(r, perLevel(1, speed), speed, { subtitle: speedUnit(speed), format: speedFormat, unit: METRICS[speed].short }),
  });
  // The release has no multithreaded compression
  const mt = compared(r, perLevel(threads, speed), speed, { subtitle: speedUnit(speed), format: speedFormat, unit: METRICS[speed].short }, ["ruzstd", "zstd"]);
  barChart(document.getElementById("chart-speed-mt"), {
    title: `Compression speed, ${threads ?? "all"} threads`,
    categories: LEVELS,
    categoryName: "level",
    groupName: "implementation",
    ...mt,
    subtitle: `compress_to_vec_parallel vs libzstd -T; ${mt.subtitle}`,
  });
  const frames = r ? [...new Set(r.results.filter((x) => x.operation === "decompress" && x.input === input).map((x) => x.frame))] : [];
  const decoded = (impl, frame) => metricValue(r, find(r, { input, implementation: impl, operation: "decompress", frame }), speed);
  barChart(document.getElementById("chart-decode"), {
    title: `Decompression speed, ${input}`,
    categories: frames,
    categoryName: "frame being decoded",
    groupName: "implementation",
    ...compared(r, (impl) => frames.map((frame) => decoded(impl, frame)), speed, {
      subtitle: `by the frame being decoded; ${speedUnit(speed)}`,
      format: speedFormat,
      unit: METRICS[speed].short,
    }),
    note: (frame) => {
      const vsZstd = speedup(decoded("ruzstd", frame), decoded("zstd", frame), speed);
      const vsRelease = speedup(decoded("ruzstd", frame), decoded("ruzstd-release", frame), speed);
      return [vsZstd !== null ? `${fmt(vsZstd, 2)}× libzstd's speed` : null, vsRelease !== null ? `${fmt(vsRelease, 1)}× the release's` : null]
        .filter(Boolean).join(", ") || null;
    },
  });
  renderDecodeInputs();
  renderHistory();
}

/** The clean full runs of the chosen machine at commits of the stack, by commit (the newest run
 * of a commit): [{i, run}], oldest commit first */
function runsByCommit() {
  const m = machine();
  if (!m) return [];
  const index = new Map(data.commits.map((c, i) => [c.commit, i]));
  const newest = new Map();
  for (const r of m.runs) {
    const i = index.get(r.commit);
    if (i === undefined || r.dirty || r.profile !== "full") continue;
    if (!newest.has(i) || r.timestamp > newest.get(i).timestamp) newest.set(i, r);
  }
  return [...newest.entries()].sort((a, b) => a[0] - b[0]).map(([i, run]) => ({ i, run }));
}

/** Lines over the full runs of the machine, at the commits they measured: each series has
 * {name, slot, values} with a value per run of `runs` */
function historyChart(figure, { title, subtitle, groupName, runs, series, unit, reference, empty }) {
  const rows = series.flatMap((s) => runs.flatMap(({ i }, k) => (s.values[k] === null ? [] : [{ group: s.name, key: i, value: s.values[k] }])));
  const first = runs.length ? runs[0].i : 0;
  const last = runs.length ? runs[runs.length - 1].i : 1;
  const notes = drawChart(figure, Charts.LineChart, runs.length >= 2 ? rows : [], {
    title,
    subtitle,
    height: "360px",
    axes: {
      bottom: { mapsTo: "key", scaleType: Charts.ScaleTypes.LINEAR, title: "commit of the stack (0 = base)", domain: [Math.max(0, first - 2), last + 2] },
      left: { mapsTo: "value", title: unit, includeZero: false, ticks: { formatter: (v) => fmt(v, 2) }, thresholds: thresholds(reference) },
    },
    points: { radius: 4 },
    color: colorScale(series),
    tooltip: {
      groupLabel: groupName,
      valueFormatter: (v, label) => (typeof v === "number" && label !== "commit of the stack (0 = base)" ? `${fmt(v, 2)}×` : v),
      customHTML: (items, html) => {
        const i = items[0] && items[0].key;
        const found = runs.find((x) => x.i === i);
        const c = data.commits[i];
        if (!c || !found) return html;
        const date = new Date(found.run.timestamp * 1000).toISOString().slice(0, 10);
        return `<div class="tooltip-commit"><strong>#${i}</strong> <code>${escapeHtml(c.short)}</code> ${escapeHtml(c.subject)}<br>run of ${date}</div>` + html;
      },
    },
  }, empty);
  if (runs.length === 1) notes.append(el("p", { text: "Only one full run on this machine so far." }));
}

/** ruzstd against libzstd in every full run of the machine: the ratios cancel out how fast the
 * machine was that day */
function renderHistory() {
  const runs = runsByCommit();
  const speed = state.speed;
  const input = state.input;
  const libzstd = { value: 1, label: "libzstd", slot: IMPLEMENTATIONS.zstd.slot };
  const decodeRatio = (r, impl) => {
    const frames = [...new Set(r.results.filter((x) => x.operation === "decompress" && x.input === input).map((x) => x.frame))];
    return geomean(frames.map((frame) => {
      const get = (who) => metricValue(r, find(r, { input, implementation: who, operation: "decompress", frame }), speed);
      return speedup(get(impl), get("zstd"), speed);
    }));
  };
  historyChart(document.getElementById("chart-decode-history"), {
    title: "Decompression against libzstd, run by run",
    subtitle: `${input}, geometric mean over the frames of each run, speed as a multiple of libzstd's in the same run ` +
      `(by ${METRICS[speed].label}), higher is better`,
    groupName: "implementation",
    runs,
    // Not the release: its code is the same in every run, so its line would only show the machine
    series: [{ name: "ruzstd at the commit", slot: IMPLEMENTATIONS.ruzstd.slot, values: runs.map(({ run }) => decodeRatio(run, "ruzstd")) }]
      .filter((s) => s.values.some((v) => v !== null)),
    unit: "× libzstd's speed",
    reference: libzstd,
    empty: "This machine has fewer than two full runs at commits of the stack.",
  });
  const compressRatio = (r, level) => speedup(
    metricValue(r, find(r, { input, implementation: "ruzstd", operation: "compress", level, threads: 1 }), speed),
    metricValue(r, find(r, { input, implementation: "zstd", operation: "compress", level: ZSTD_LEVEL[level], threads: 1 }), speed),
    speed);
  historyChart(document.getElementById("chart-compress-history"), {
    title: "Compression speed against libzstd, run by run",
    subtitle: `${input}, one thread, each level as a multiple of libzstd's level in the same run ` +
      `(by ${METRICS[speed].label}), higher is better; gaps are levels that didn't exist yet`,
    groupName: "level",
    runs,
    series: LEVELS.map((level, k) => ({ name: `${level} vs zstd -${ZSTD_LEVEL[level]}`, slot: k, values: runs.map(({ run }) => compressRatio(run, level)) })),
    unit: "× libzstd's speed",
    reference: { value: 1, label: "libzstd" },
    empty: "This machine has fewer than two full runs at commits of the stack.",
  });
}

/** Decoding one kind of frame, on every input of the run */
function renderDecodeInputs() {
  const r = run();
  const speed = state.speed;
  const frame = state.frame;
  const inputs = r ? r.inputs.map((i) => i.name) : [];
  const value = (impl, input) => metricValue(r, find(r, { input, implementation: impl, operation: "decompress", frame }), speed);
  const ratio = (input) => speedup(value("ruzstd", input), value("zstd", input), speed);
  // Each input's name says how fast ruzstd decodes it relative to libzstd
  const labels = inputs.map((input) => (ratio(input) === null ? inputLabel(input) : `${inputLabel(input)} · ${fmt(ratio(input), 2)}×`));
  horizontalBarChart(document.getElementById("chart-decode-inputs"), {
    title: `Decompression speed of ${frame} frames, every input`,
    categories: labels,
    categoryName: "input · ruzstd's speed relative to libzstd",
    groupName: "implementation",
    ...compared(r, (impl) => inputs.map((input) => value(impl, input)), speed, {
      subtitle: `${speedUnit(speed)}; after each input's name ruzstd's speed relative to libzstd`,
      format: (v) => fmt(v, METRICS[speed].short === "MB/s" ? 0 : undefined),
      unit: METRICS[speed].short,
    }),
    note: (label) => {
      const input = inputs[labels.indexOf(label)];
      const x = input === undefined ? null : ratio(input);
      return x === null ? null : `ruzstd at ${fmt(x, 2)}× libzstd's speed`;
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
  // Which machine and input the tab shows, when they aren't the ones chosen under the other tabs
  const other = stackMachineName() !== state.machine;
  const stackNote = document.getElementById("stack-note");
  stackNote.replaceChildren();
  if (other || note) {
    stackNote.append(el("cds-inline-notification", {
      kind: "info", "low-contrast": "", "hide-close-button": "",
      title: `Measured on ${machineLabel(stackMachineName())}, ${input}`,
      subtitle: [other ? "The chosen machine didn't measure the commits one by one." : "", note ? `The commit stack was not measured on ${state.input}.` : ""].filter(Boolean).join(" "),
    }));
  }
  document.getElementById("stack-lede").textContent =
    `The quick profile of the suite at the base and at every commit, measured with the same harness. ` +
    `Hover a commit for its numbers. Speed is wall clock time and suffers from other load on the machine` +
    (anyCounters ? `; cycles per byte come from the CPU's counters and suffer less, and instructions per byte don't depend on ` +
      `the load at all (but miss effects like cache misses). The changes listed with each commit use the chosen metric and ` +
      `leave out changes below 3%.` : `.`);
  const relative = state.stackScale === "relative";
  // Relative to the base commit (or a case's first commit): speeds so that higher is better, sizes
  // as they are (lower is better)
  const toBase = (values, m) => {
    if (!relative) return values;
    const base = values.find((v) => v !== null && v !== undefined);
    return values.map((v) => (v === null || v === undefined || !base ? null : m === "ratio" ? v / base : speedup(v, base, m)));
  };
  const baseLine = relative ? { value: 1, label: "base" } : undefined;
  // Against the base, or the first commit that has the case (the levels added later)
  const relativeNote = (m) => (m === "ratio"
    ? "size as a multiple of the base's (or of the first commit with the level), lower is better"
    : `relative to the base (or the first commit with the case) by ${METRICS[m].label}, higher is better`);
  const format = relative ? (v) => `${fmt(v, 2)}×` : metric === "ratio" ? (v) => fmt(v, 1) : (v) => fmt(v);
  const unit = relative ? (metric === "ratio" ? "× the base's size" : "× the base") : metric === "ratio" ? "%" : info.short;
  lineChart(document.getElementById("chart-stack-compress"), {
    groupName: "level",
    title: `Compression: ${info.label}`,
    subtitle: `${input}${note}, one thread, ${relative ? relativeNote(metric) : `${info.higherIsBetter ? "higher" : "lower"} is better`}; ` +
      `gaps are levels that didn't exist yet`,
    series: LEVELS.map((level, i) => ({
      name: level,
      slot: i,
      values: toBase(stackSeries((run) => metricValue(run, find(run, { input, implementation: "ruzstd", operation: "compress", level, threads: 1 }), metric)), metric),
    })),
    format,
    unit,
    reference: baseLine,
  });
  const decodeMetric = metric === "ratio" ? "mb_per_s_median" : metric;
  const decodeInfo = METRICS[decodeMetric];
  const frames = [["zstd-1", "zstd -1 frames"], ["zstd-3", "zstd -3 frames"], ["ruzstd-Default", "ruzstd Default frames"]];
  lineChart(document.getElementById("chart-stack-decode"), {
    groupName: "frames",
    title: `Decompression: ${decodeInfo.label}`,
    subtitle: `${input}${note}, ${relative ? relativeNote(decodeMetric) : `${decodeInfo.higherIsBetter ? "higher" : "lower"} is better`}`,
    series: frames.map(([frame, name], i) => ({
      name,
      slot: i,
      values: toBase(stackSeries((run) => metricValue(run, find(run, { input, implementation: "ruzstd", operation: "decompress", frame }), decodeMetric)), decodeMetric),
    })),
    format: relative ? (v) => `${fmt(v, 2)}×` : (v) => fmt(v),
    unit: relative ? "× the base" : decodeInfo.short,
    reference: baseLine,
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
    data.repo_url ? el("cds-link", { href: `${data.repo_url}/commit/${commit.commit}` }, [hash]) : hash,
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
    item.append(fold("Commit message", el("pre", { text: commit.body })));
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
      link("#pr-details", "the commits"), document.createTextNode(" below."));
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
        note.append(link(`#pr-${pr.id}`, pr.title),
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
    head.append(link(`https://github.com/${data.plan.upstream}/pull/${pr.upstream_pr}`, `#${pr.upstream_pr}`));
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
        about.append(link(`https://github.com/${plan.upstream}/pull/${n}`, `Upstream #${n}`), document.createTextNode(" "));
      }
      box.append(about);
    }
    box.append(el("ol", { class: "prs" }, prs.map((pr) => prCard(pr, input))));
  }
}

function renderMethod() {
  const box = document.getElementById("method-body");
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
    link("#contribute", "Run it on your machine"),
    document.createTextNode(" below."),
  ]));
  if (m) {
    const links = el("ul");
    const files = [...m.runs, ...m.stack].filter(Boolean).map((r) => r.file);
    for (const file of [...new Set(files)]) links.append(el("li", {}, [link(file, file)]));
    box.append(fold("Raw result files", links));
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
const CARBON_ELEMENTS = [
  "cds-header", "cds-header-global-action", "cds-content-switcher", "cds-content-switcher-item", "cds-select", "cds-select-item",
  "cds-tile", "cds-clickable-tile", "cds-tag", "cds-accordion", "cds-accordion-item", "cds-link", "cds-inline-notification", "cds-code-snippet",
];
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
  // The tokens of components (tags, buttons, notifications, ...) have a value per theme
  const componentTokens = [carbonThemes.tagTokens, carbonThemes.buttonTokens, carbonThemes.notificationTokens,
    carbonThemes.contentSwitcherTokens, carbonThemes.statusTokens];
  for (const tokens of componentTokens) {
    for (const [token, values] of Object.entries(tokens || {})) set(token, values && values[name]);
  }
}

function setupTheme() {
  const button = document.getElementById("theme");
  const stored = localStorage.getItem("theme");
  if (stored) document.documentElement.dataset.theme = stored;
  // The button shows the icon of the mode it switches to (CSS picks it by the data-theme-now attribute)
  const label = () => {
    const text = isDark() ? "Switch to light mode" : "Switch to dark mode";
    button.setAttribute("aria-label", text);
    button.setAttribute("tooltip-text", text);
    document.documentElement.dataset.themeNow = isDark() ? "dark" : "light";
  };
  const changed = () => { label(); applyCarbonTheme(); rethemeCharts(); };
  label();
  applyCarbonTheme();
  import(CARBON_THEMES)
    .then((module) => { carbonThemes = module; applyCarbonTheme(); })
    .catch((error) => console.warn("Carbon's theme tokens didn't load; the components keep their defaults", error));
  button.addEventListener("click", () => {
    const theme = isDark() ? "light" : "dark";
    document.documentElement.dataset.theme = theme;
    localStorage.setItem("theme", theme);
    changed();
  });
  matchMedia("(prefers-color-scheme: dark)").addEventListener("change", changed);
}

// ---------- tabs ----------

const TABS = ["decompression", "compression", "prs"];

/** The tab a location hash asks for: a tab's name, or a pull request's card (on the PRs tab) */
function tabOfHash(hash) {
  const name = hash.replace(/^#/, "");
  if (TABS.includes(name)) return name;
  if (name.startsWith("pr-") || ["summary", "pr-details", "stack"].includes(name)) return "prs";
  return null;
}

/** Shows a tab: the content switcher shows its panel; the filters belong to the two benchmark tabs */
function showTab(name) {
  const tabs = document.getElementById("tabs");
  if (tabs.value !== name) tabs.value = name;
  for (const tab of TABS) document.getElementById(`panel-${tab}`).hidden = tab !== name;
  document.getElementById("filters-bar").hidden = name === "prs";
}

function setupTabs() {
  const tabs = document.getElementById("tabs");
  const fromHash = () => {
    const hash = location.hash;
    const tab = tabOfHash(hash);
    if (!tab) return;
    showTab(tab);
    // A card or section of the tab: scroll to it once its panel is shown
    if (hash.length > 1 && !TABS.includes(hash.slice(1))) {
      requestAnimationFrame(() => document.getElementById(hash.slice(1))?.scrollIntoView());
    }
  };
  tabs.addEventListener("cds-content-switcher-selected", (event) => {
    const name = event.detail.item.value;
    showTab(name);
    // Remembered in the URL without scrolling to anything
    history.replaceState(null, "", `#${name}`);
  });
  window.addEventListener("hashchange", fromHash);
  if (tabOfHash(location.hash)) fromHash();
  else showTab("decompression");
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

async function main() {
  setupTheme();
  const [response, charts] = await Promise.all([
    fetch("data.json"),
    import(CARBON_CHARTS),
    ...CARBON_ELEMENTS.map((name) => customElements.whenDefined(name)),
  ]);
  Charts = charts;
  data = await response.json();
  fillRepo();
  setupTabs();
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
  const scaleSelect = document.getElementById("scale");
  const stackScaleSelect = document.getElementById("stack-scale");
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
  setSelectValue(scaleSelect, state.scale);
  setSelectValue(stackScaleSelect, state.stackScale);
  onSelect(scaleSelect, (value) => { state.scale = value; renderLatest(); });
  onSelect(stackScaleSelect, (value) => { state.stackScale = value; renderStackCharts(); });
  // Instruction counts don't depend on other load on the machine, so they make the steadiest default
  if (stackOf().some((r) => r && r.counters)) state.metric = "instructions_per_byte";
  setSelectValue(metricSelect, state.metric);
  render();
  // A link to a pull request's card: its card exists now
  if (location.hash.startsWith("#pr-")) document.getElementById(location.hash.slice(1))?.scrollIntoView();
}

main();
