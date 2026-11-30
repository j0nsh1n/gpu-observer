"use strict";

// Node page fixture for crates/app/ui/ (zero external packages).
// Builds a lightweight DOM from the real index.html markup and exercises
// diagram.js, observer.js, and app.js against stubbed Tauri IPC replies.

const fs = require("fs");
const path = require("path");
const vm = require("vm");

const repoRoot = path.resolve(__dirname, "..");
const uiDir = path.join(repoRoot, "crates", "app", "ui");
const htmlPath = path.join(uiDir, "index.html");
const html = fs.readFileSync(htmlPath, "utf8");
const diagramSrc = fs.readFileSync(path.join(uiDir, "diagram.js"), "utf8");
const observerSrc = fs.readFileSync(path.join(uiDir, "observer.js"), "utf8");
const appSrc = fs.readFileSync(path.join(uiDir, "app.js"), "utf8");

function collection(list) {
  const out = Object.create({
    item(index) { return list[index] ?? null; },
    [Symbol.iterator]() { return list[Symbol.iterator](); },
  });
  list.forEach((value, index) => { out[index] = value; });
  Object.defineProperty(out, "length", { value: list.length });
  return Object.freeze(out);
}
function nodeList(list) {
  const out = collection(list);
  return Object.freeze(Object.create(out, { forEach: { value: (fn) => list.forEach(fn) } }));
}

function camel(name) {
  return name.replace(/-([a-z])/g, (_, c) => c.toUpperCase());
}

function textNode(text, parent) {
  const node = { nodeType: 3, textContent: String(text), parentNode: parent || null };
  node.remove = () => {
    if (node.parentNode) node.parentNode.childNodes = node.parentNode.childNodes.filter((n) => n !== node);
    node.parentNode = null;
  };
  return node;
}

function el(tag) {
  const node = {
    tag,
    nodeType: 1,
    id: "",
    childNodes: [],
    dataset: {},
    style: {},
    hidden: false,
    disabled: false,
    attributes: {},
    parentNode: null,
    listeners: {},
  };
  const classes = new Set();
  node.classList = {
    add(...names) { for (const name of names) classes.add(name); },
    remove(...names) { for (const name of names) classes.delete(name); },
    toggle(name, force) {
      const on = force === undefined ? !classes.has(name) : !!force;
      if (on) classes.add(name);
      else classes.delete(name);
      return on;
    },
    contains(name) { return classes.has(name); },
  };
  Object.defineProperty(node, "className", {
    get() { return [...classes].join(" "); },
    set(value) {
      classes.clear();
      for (const name of String(value).split(/\s+/)) if (name) classes.add(name);
    },
  });
  Object.defineProperty(node, "children", {
    get() { return collection(node.childNodes.filter((c) => c.nodeType === 1)); },
    set(list) { node.childNodes = list; },
  });
  Object.defineProperty(node, "textContent", {
    get() { return node.childNodes.map((c) => (typeof c === "string" ? c : c.textContent)).join(""); },
    set(value) { node.childNodes = value ? [textNode(value, node)] : []; },
  });
  node.appendChild = (child) => {
    const item = typeof child === "string" ? textNode(child, node) : child;
    item.parentNode = node;
    node.childNodes.push(item);
    return item;
  };
  node.append = (...items) => { for (const i of items) node.appendChild(i); };
  node.remove = () => {
    if (node.parentNode) node.parentNode.childNodes = node.parentNode.childNodes.filter((n) => n !== node);
    node.parentNode = null;
  };
  node.setAttribute = (key, value) => {
    const str = String(value);
    node.attributes[key] = str;
    if (key === "id") node.id = str;
    if (key === "class") node.className = str;
    if (key === "hidden") node.hidden = true;
    if (key.startsWith("data-")) node.dataset[camel(key.slice(5))] = str;
  };
  node.removeAttribute = (key) => {
    delete node.attributes[key];
    if (key === "hidden") node.hidden = false;
  };
  node.getAttribute = (key) => (key in node.attributes ? node.attributes[key] : null);
  node.contains = (other) => {
    for (let n = other; n; n = n.parentNode) if (n === node) return true;
    return false;
  };
  node.addEventListener = (type, fn) => {
    if (!node.listeners[type]) node.listeners[type] = [];
    node.listeners[type].push(fn);
  };
  node.dispatch = (type, event = {}) => {
    const ev = { target: node, ...event };
    for (const fn of node.listeners[type] || []) fn(ev);
  };
  node.closest = (selector) => {
    for (let cur = node; cur; cur = cur.parentNode) {
      if (cur.nodeType === 1 && matches(cur, selector)) return cur;
    }
    return null;
  };
  node.querySelector = (selector) => queryAll(node, selector)[0] || null;
  node.querySelectorAll = (selector) => queryAll(node, selector);
  return node;
}

const VOID = new Set(["input", "br", "img", "hr", "meta", "link"]);

function applyAttributes(node, text) {
  const pattern = /([a-zA-Z_:][\w:.-]*)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'))?/g;
  for (let m = pattern.exec(text); m; m = pattern.exec(text)) {
    const name = m[1];
    const value = m[2] !== undefined ? m[2] : m[3] !== undefined ? m[3] : "";
    if (name === "class") node.className = value;
    else if (name === "hidden") { node.hidden = true; node.attributes.hidden = ""; }
    else node.setAttribute(name, value);
  }
}

function parseHTML(htmlText, parent) {
  const root = el("fragment");
  const stack = [root];
  const pattern = /<\/([a-zA-Z0-9]+)>|<([a-zA-Z0-9]+)((?:[^>"']|"[^"]*"|'[^']*')*)>|([^<]+)/g;
  for (let match = pattern.exec(htmlText); match; match = pattern.exec(htmlText)) {
    if (match[1]) {
      if (stack.length > 1) stack.pop();
    } else if (match[2]) {
      const node = el(match[2]);
      applyAttributes(node, (match[3] || "").replace(/\/\s*$/, ""));
      node.parentNode = stack[stack.length - 1];
      stack[stack.length - 1].childNodes.push(node);
      if (!/\/\s*$/.test(match[3] || "") && !VOID.has(match[2])) stack.push(node);
    } else if (match[4] && match[4].trim()) {
      stack[stack.length - 1].childNodes.push(textNode(match[4], stack[stack.length - 1]));
    }
  }
  for (const child of root.childNodes) child.parentNode = parent || null;
  return root.childNodes;
}

function matches(node, selector) {
  const m = /^([a-zA-Z0-9]*)((?:[#.][\w-]+|\[[\w-]+(?:="[^"]*")?\])*)$/.exec(selector);
  if (!m) throw new Error("selector not supported by fixture: " + selector);
  if (m[1] && node.tag !== m[1]) return false;
  for (const part of m[2].match(/[#.][\w-]+|\[[^\]]+\]/g) || []) {
    if (part[0] === "#") { if (node.id !== part.slice(1)) return false; }
    else if (part[0] === ".") { if (!node.classList.contains(part.slice(1))) return false; }
    else {
      const [, name, value] = /^\[([\w-]+)(?:="([^"]*)")?\]$/.exec(part);
      if (!(name in node.attributes)) return false;
      if (value !== undefined && node.attributes[name] !== value) return false;
    }
  }
  return true;
}

function ancestorsMatch(node, parts, root) {
  let index = parts.length - 1;
  for (let cur = node.parentNode; index >= 0 && cur && cur !== root; cur = cur.parentNode) {
    if (matches(cur, parts[index])) index -= 1;
  }
  return index < 0;
}

function queryAll(root, selector) {
  const parts = selector.trim().split(/\s+/);
  const found = [];
  (function walk(cur) {
    for (const child of cur.children || []) {
      if (!child || typeof child === "string" || child.nodeType !== 1) continue;
      if (matches(child, parts[parts.length - 1]) && ancestorsMatch(child, parts.slice(0, -1), root)) {
        found.push(child);
      }
      walk(child);
    }
  })(root);
  return nodeList(found);
}

function hasTag(node, tag) {
  if (!node || typeof node === "string") return false;
  if (node.tag === tag) return true;
  return Array.from(node.children || []).some((child) => hasTag(child, tag));
}

const body = el("body");
const bodyMatch = html.match(/<body>([\s\S]*)<\/body>/);
if (!bodyMatch) throw new Error("index.html missing <body>");
body.children = parseHTML(bodyMatch[1], body);
const htmlEl = el("html");
const byId = (id) => queryAll(body, "#" + id)[0] || null;
const docListeners = {};

const storage = {
  data: new Map(),
  broken: false,
  getItem(k) { if (this.broken) throw new Error("storage blocked"); return this.data.has(k) ? this.data.get(k) : null; },
  setItem(k, v) { if (this.broken) throw new Error("storage blocked"); this.data.set(k, String(v)); },
};

const mediaMap = {
  "(prefers-color-scheme: light)": { matches: false, listeners: [], addEventListener(_, fn) { this.listeners.push(fn); } },
  "(prefers-reduced-motion: reduce)": { matches: false, listeners: [], addEventListener(_, fn) { this.listeners.push(fn); } },
};

const timers = [];
let nextTimerId = 1;

const sandbox = {
  console,
  Date,
  JSON,
  Math,
  Object,
  Array,
  String,
  Number,
  Map,
  Set,
  Promise,
  innerWidth: 1600,
  innerHeight: 900,
  localStorage: storage,
  matchMedia: (q) => mediaMap[q] || { matches: false, addEventListener() {} },
  setTimeout: (fn, ms) => { const id = nextTimerId++; timers.push({ id, fn, ms, cleared: false }); return id; },
  clearTimeout: (id) => { const t = timers.find((x) => x.id === id); if (t) t.cleared = true; },
  document: {
    readyState: "complete",
    hidden: false,
    documentElement: htmlEl,
    activeElement: null,
    body,
    getElementById: byId,
    querySelector: (sel) => queryAll(body, sel)[0] || null,
    querySelectorAll: (sel) => queryAll(body, sel),
    createElement: (tag) => el(tag),
    createElementNS: (_ns, tag) => el(tag),
    addEventListener(type, fn) {
      if (!docListeners[type]) docListeners[type] = [];
      docListeners[type].push(fn);
    },
  },
};
sandbox.window = sandbox;
sandbox.globalThis = sandbox;

vm.createContext(sandbox);
vm.runInContext(diagramSrc, sandbox, { filename: "diagram.js" });
vm.runInContext(observerSrc, sandbox, { filename: "observer.js" });
vm.runInContext(appSrc, sandbox, { filename: "app.js" });

const app = sandbox.__GPU_OBSERVER_APP__;
const failures = [];
let totalChecks = 0;
function check(name, cond) {
  totalChecks += 1;
  let ok = false;
  try { ok = typeof cond === "function" ? !!cond() : !!cond; } catch (_) { ok = false; }
  if (!ok) failures.push(name);
}

const now = 1_700_000_000_000;
const layout4x2 = {
  num_shader_engines: 4,
  num_shader_arrays_per_engine: 2,
  cu_active_number: 64,
  num_rb_pipes: 16,
  gl2c_cache_size: 8192, // KiB, as the driver reports it
  mall_size: 64 * 1024 * 1024,
};

function makeBusyFrame(seq, t) {
  return {
    seq,
    t,
    mmr_state: "active",
    mmr_note: null,
    mmr_samples: 50,
    units: {
      gui: 96, cpg: 92, cpc: 12, mec1: 10, mec2: 0, cpf: 84, cp_coh: 24, rlc: 4,
      spi: 94, sx: 78, ge: 68, pa: 62, sc: 84, bci: 76, db: 82, cb: 88,
      ta: 86, tcp: 90, ea: 72, ea_link: 58, utcl2: 50, sdma: 6, sdma0: 6, sdma1: 0,
    },
    se: [
      { cb: 90, db: 84, sc: 86, spi: 94, sx: 80, ta: 88, pa: 62, bci: 78, pc: 44, gl1xcc: 32, gl1cc: 74, tcp: 92, utcl1: 48 },
      { cb: 86, db: 80, sc: 82, spi: 90, sx: 76, ta: 84, pa: 60, bci: 74, pc: 42, gl1xcc: 30, gl1cc: 70, tcp: 88, utcl1: 46 },
      { cb: 88, db: 82, sc: 84, spi: 92, sx: 78, ta: 86, pa: 60, bci: 76, pc: 40, gl1xcc: 28, gl1cc: 72, tcp: 90, utcl1: 44 },
      { cb: 84, db: 78, sc: 80, spi: 88, sx: 74, ta: 82, pa: 58, bci: 72, pc: 38, gl1xcc: 26, gl1cc: 68, tcp: 86, utcl1: 42 },
    ],
    telemetry: {
      gpu_busy_percent: 96,
      umc_busy_percent: 58,
      vcn_busy_percent: 0,
      gfxclk_mhz: 2980,
      uclk_mhz: 1258,
      socclk_mhz: 1200,
      vclk0_mhz: 0,
      dclk0_mhz: 0,
      reported_power_w: 304,
      energy_accumulator: 123456,
      temp_edge_c: 63,
      temp_hotspot_c: 86,
      temp_mem_c: 82,
      temp_vrgfx_c: 68,
      temp_vrsoc_c: 61,
      temp_vrmem_c: 66,
      voltage_gfx_mv: 1020,
      voltage_soc_mv: 880,
      voltage_mem_mv: 1350,
      fan_rpm: 1680,
      pcie_width: 16,
      pcie_speed_gts: 16.0,
      vram_used_bytes: Math.round(11.3 * 1024 ** 3),
      vram_total_bytes: 16 * 1024 ** 3,
      throttle_names: ["Hotspot temperature"],
      throttle_raw: 4,
    },
  };
}

function makeIdleFrame(seq, t) {
  return {
    seq,
    t,
    mmr_state: "idle_gated",
    mmr_note: "GPU idle; render node closed to preserve GFXOFF.",
    mmr_samples: 0,
    units: null,
    se: null,
    telemetry: {
      gpu_busy_percent: 0,
      umc_busy_percent: 2,
      vcn_busy_percent: 0,
      gfxclk_mhz: 420,
      uclk_mhz: 96,
      socclk_mhz: 600,
      reported_power_w: 34,
      temp_edge_c: 41,
      temp_hotspot_c: 44,
      temp_mem_c: 48,
      temp_vrgfx_c: 42,
      temp_vrsoc_c: 41,
      temp_vrmem_c: 43,
      voltage_gfx_mv: 720,
      voltage_soc_mv: 880,
      voltage_mem_mv: 1350,
      fan_rpm: 0,
      pcie_width: 16,
      pcie_speed_gts: 2.5,
      vram_used_bytes: Math.round(1.4 * 1024 ** 3),
      vram_total_bytes: 16 * 1024 ** 3,
      throttle_names: [],
      throttle_raw: 0,
    },
  };
}

(async function runTests() {
  const calls = [];
  let mode = "auto";
  let logging = { active: false, filename: null, path: null, rows: 0, bytes: 0, max_bytes: 104857600, started_at: null, stopped_reason: null };
  let nextLiveReply = null;
  let stubAppInfo = {
    version: "0.1.0",
    card: "card1",
    slot: "0000:03:00.0",
    model: "Radeon RX 9070 XT",
    pci_id: "1002:7550",
    gc_version: "12.0.1",
    mmr_supported: true,
    chip_layout: layout4x2,
    vram_total_bytes: 16 * 1024 ** 3,
    log_dir: "/home/user/.local/state/gpu-observer/gpu-logs",
  };

  async function stubInvoke(cmd, args) {
    calls.push({ cmd, args });
    if (cmd === "app_info") return stubAppInfo;
    if (cmd === "observer_mode") {
      mode = args.mode;
      return { mode, slot: "0000:03:00.0", controllable: true };
    }
    if (cmd === "observer_log") {
      if (args.action === "start") {
        logging = {
          active: true,
          filename: "gpu-observer-0000-03-00.0-20261127-210000.csv",
          path: "/home/user/.local/state/gpu-observer/gpu-logs/gpu-observer-0000-03-00.0-20261127-210000.csv",
          rows: 12,
          bytes: 4096,
          max_bytes: 104857600,
          started_at: now - 12000,
          stopped_reason: null,
        };
      } else {
        logging = { ...logging, active: false, stopped_reason: null };
      }
      return logging;
    }
    if (cmd === "observer_live") return nextLiveReply;
    if (cmd === "counters_enable") return { state: "starting", message: null };
    throw new Error("unexpected command: " + cmd);
  }

  // 1. Active busy frame + programs list + adapter mapping + unmeasured cells
  const busyFrame = makeBusyFrame(1, now);
  nextLiveReply = {
    paused: false,
    schema_version: 1,
    server_time: now,
    slot: "0000:03:00.0",
    card: "card1",
    model: "Radeon RX 9070 XT",
    gc_version: "12.0.1",
    mmr_supported: true,
    chip_layout: layout4x2,
    mode: "auto",
    controllable: true,
    sample_period_ms: 100,
    mmr_samples_per_frame: 50,
    matrix_note: "RX 9070 XT (gfx1201) has no hardware WMMA/matrix counter.",
    logging,
    frames: [busyFrame],
    programs: [
      { pid: 4200, name: "game.exe", resident_bytes: Math.round(10.1 * 1024 ** 3), gfx: { state: "ok", percent: 94.2 }, compute: { state: "ok", percent: 4.1 } },
      { pid: 1001, name: "<img src=x onerror=alert(1)>", resident_bytes: 512 * 1024 ** 2, gfx: { state: "ok", percent: 2.0 }, compute: { state: "na", percent: null } },
    ],
    programs_error: null,
  };

  await app.connect(stubInvoke, false);

  check("header title shows card model", byId("app-title").textContent === "GPU Observer · Radeon RX 9070 XT");
  check("header meta shows slot and PCI id", byId("app-card-meta").textContent === "0000:03:00.0 · PCI 1002:7550");
  check("status pill shows Sampling", byId("obs-status-text").textContent.includes("Sampling"));

  // Adapter mapping verification
  const scene = sandbox.GpuDiagram.frameToScene(nextLiveReply, busyFrame, stubAppInfo, 4);
  check("adapter maps top gui", scene.top.gui === 96);
  check("adapter maps top umc from telemetry", scene.top.umc === 58);
  check("adapter maps se0 spi", scene.se[0].spi === 94);
  check("adapter reserves null ic and pcie traffic", scene.ic === null && scene.pcie_rx === null && scene.pcie_tx === null);
  check("adapter formats pcie link text", scene.st.pcie === "x16 at 16.0 GT/s");
  check("adapter maps programs to diagram rows", scene.progs.length === 2 && scene.progs[0][0] === "game.exe" && scene.progs[0][1] === 94);

  // Diagram unmeasured cells (absent root counter service)
  const mallEl = queryAll(byId("chip"), '[data-k="mall"]')[0];
  const pcieEl = queryAll(byId("chip"), '[data-k="pcie"]')[0];
  check("Infinity Cache rendered as unmeasured hatch", !!mallEl && mallEl.classList.contains("nm"));
  check("PCIe rendered as unmeasured hatch", !!pcieEl && pcieEl.classList.contains("nm"));
  check("L2 size from the driver (KiB) shows as 8 MB", app.diagram.unitInfo("ea", null).name.includes("(8 MB)"));
  check("Infinity Cache info says Not measured", app.diagram.unitInfo("mall", null).scope === "Not measured");
  check("PCIe info says Not measured", app.diagram.unitInfo("pcie", null).scope === "Not measured");
  check("Details IC tile shows Not measured when absent", byId("obs-t-ic").querySelector(".value").textContent === "Not measured" && byId("obs-ic-badge").hidden === true);
  check("Details PCIe tile shows Not measured when absent", byId("obs-t-pcie").querySelector(".value").textContent === "Not measured" && byId("obs-pcie-badge").hidden === true);
  check("Enable button shown when counter service is absent",
    !byId("obs-counters-bar").hidden &&
    !byId("obs-counters-enable-btn").hidden &&
    !byId("obs-counters-enable-btn").disabled &&
    byId("obs-counters-enable-btn").textContent === "Enable Infinity Cache & PCIe"
  );
  check("dark theme note mentions brightness", app.diagram.getNoteLast().includes("Brightness is busy share, not heat."));

  // WebKitGTK drops a click when the node pressed is replaced before release, so a 100 ms
  // redraw must keep the button's label node (owner saw the button need several clicks).
  const labelBefore = byId("obs-counters-enable-btn").childNodes[0];
  const logLabelBefore = byId("obs-log-btn-label").childNodes[0];
  await app.pollOnce();
  await app.pollOnce();
  check("Enable button label node survives live redraws",
    byId("obs-counters-enable-btn").childNodes[0] === labelBefore &&
    byId("obs-counters-enable-btn").textContent === "Enable Infinity Cache & PCIe"
  );
  check("Record CSV label node survives live redraws",
    !!logLabelBefore &&
    byId("obs-log-btn-label").childNodes[0] === logLabelBefore &&
    byId("obs-log-btn-label").textContent === "Record CSV"
  );

  // 1a. Enable flow: starting -> second click ignored -> running -> cancelled -> denied
  const enableCallsBefore = calls.filter((c) => c.cmd === "counters_enable").length;
  await app.enableCounters();
  check("counters_enable command invoked on button action", calls.filter((c) => c.cmd === "counters_enable").length === enableCallsBefore + 1);
  check("starting state hides button and shows Waiting for password",
    !byId("obs-counters-bar").hidden &&
    byId("obs-counters-enable-btn").hidden &&
    byId("obs-counters-status").textContent === "Waiting for password…"
  );
  // Second click while starting does nothing.
  await app.enableCounters();
  check("second click while starting does not re-invoke counters_enable", calls.filter((c) => c.cmd === "counters_enable").length === enableCallsBefore + 1);

  nextLiveReply = {
    ...nextLiveReply,
    server_time: now + 20,
    counters: null,
    counters_status: { state: "starting", message: null },
  };
  await app.pollOnce();
  check("observer_live starting status keeps Waiting for password",
    !byId("obs-counters-bar").hidden &&
    byId("obs-counters-enable-btn").hidden &&
    byId("obs-counters-status").textContent === "Waiting for password…"
  );

  // Cancelled (exit 126) shows short message and the button again while app keeps working.
  nextLiveReply = {
    ...nextLiveReply,
    server_time: now + 30,
    counters: null,
    counters_status: { state: "cancelled", message: "Password prompt cancelled." },
  };
  await app.pollOnce();
  check("cancelled state shows short message and button again",
    !byId("obs-counters-bar").hidden &&
    !byId("obs-counters-enable-btn").hidden &&
    !byId("obs-counters-enable-btn").disabled &&
    byId("obs-counters-status").textContent.includes("cancelled") &&
    byId("obs-t-ic").querySelector(".value").textContent === "Not measured"
  );

  // Denied (exit 127) shows short message and the button again.
  nextLiveReply = {
    ...nextLiveReply,
    server_time: now + 40,
    counters: null,
    counters_status: { state: "denied", message: "Authentication failed or not authorised." },
  };
  await app.pollOnce();
  check("denied state shows short message and button again",
    !byId("obs-counters-bar").hidden &&
    !byId("obs-counters-enable-btn").hidden &&
    !byId("obs-counters-enable-btn").disabled &&
    byId("obs-counters-status").textContent.includes("Authentication failed")
  );

  // 1b. Root counter service active: Infinity Cache (ESTIMATE) + PCIe (measured shader traffic)
  const busyFrameWithCounters = makeBusyFrame(2, now + 50);
  nextLiveReply = {
    ...nextLiveReply,
    server_time: now + 50,
    frames: [busyFrameWithCounters],
    counters_status: { state: "running", message: null },
    counters: {
      state: "counting",
      slot: "0000:03:00.0",
      multiplexed: true,
      age_ms: 120,
      note: null,
      l2_fabric_rd_gbps: 1000.0,
      l2_fabric_wr_gbps: 524.0,
      l2_fabric_age_ms: 120,
      pcie_shader_rd_gbps: 14.5,
      pcie_shader_wr_gbps: 3.25,
      pcie_shader_age_ms: 350,
      ic_estimate: {
        status: "estimate",
        hit_est_pct: 75.5,
        lower_bound_pct: 57.7,
        l2_out_gbps: 1524.0,
        l2_rd_gbps: 1000.0,
        l2_wr_gbps: 524.0,
        dram_est_gbps: 373.6,
        peak_dram_gbps: 644.1,
      },
    },
  };
  await app.pollOnce();
  check("running state hides enable bar and button", byId("obs-counters-bar").hidden && byId("obs-counters-enable-btn").hidden);
  const callsWhileRunning = calls.filter((c) => c.cmd === "counters_enable").length;
  await app.enableCounters();
  check("clicking enable while running does nothing", calls.filter((c) => c.cmd === "counters_enable").length === callsWhileRunning);
  check("Infinity Cache lit as estimate block", mallEl.classList.contains("u") && mallEl.classList.contains("est-block") && !mallEl.classList.contains("nm"));
  check("Infinity Cache fill uses ramp colour", !!mallEl.style.fill && mallEl.style.fill.startsWith("rgb("));
  const icInfo = app.diagram.unitInfo("mall", null);
  check("Infinity Cache tooltip scope is ESTIMATE", icInfo.scope === "ESTIMATE");
  check("Infinity Cache tooltip shows hit_est and lower bound", icInfo.val.includes("75.5") && icInfo.val.includes("57.7"));
  check("Infinity Cache tooltip shows L2out, DRAM_est, and all caveats",
    icInfo.note.includes("1524") &&
    icInfo.note.includes("374") &&
    icInfo.note.includes("busy share is not bytes") &&
    icInfo.note.includes("copy engines") &&
    icInfo.note.includes("compression") &&
    icInfo.note.includes("write-backs")
  );
  check("PCIe block switches from unmeasured hatch to measured", pcieEl.classList.contains("u") && !pcieEl.classList.contains("nm"));
  const pcieInfo = app.diagram.unitInfo("pcie", null);
  check("PCIe tooltip scope says Shader traffic only", pcieInfo.scope === "Shader traffic only");
  check("PCIe tooltip shows RD/WR GB/s and copy-engine caveat", pcieInfo.val.includes("14.5") && pcieInfo.val.includes("3.25") && pcieInfo.note.includes("copy engines not included"));
  const pcieSlotLine = queryAll(byId("chip"), ".pcie-line")[0];
  const pcieSubLine = queryAll(byId("chip"), ".pcie-sub")[0];
  check("PCIe slot line shows RD/WR GB/s", pcieSlotLine && pcieSlotLine.textContent.includes("14.5") && pcieSlotLine.textContent.includes("3.25"));
  check("PCIe slot sub-line labels shader traffic only", pcieSubLine && pcieSubLine.textContent.includes("shader traffic only (copy engines not included)"));
  check("Details IC tile shows ESTIMATE badge, hit_est, lower bound, and caveats",
    !byId("obs-ic-badge").hidden &&
    byId("obs-ic-badge").textContent === "ESTIMATE" &&
    byId("obs-t-ic").querySelector(".value").textContent.includes("75.5") &&
    byId("obs-t-ic").querySelector(".note").textContent.includes("57.7") &&
    !byId("obs-ic-caveats").hidden &&
    byId("obs-ic-caveats").textContent.includes("busy share is not bytes")
  );
  check("Details PCIe tile shows RD/WR GB/s and shader-only label",
    !byId("obs-pcie-badge").hidden &&
    byId("obs-t-pcie").querySelector(".value").textContent.includes("14.5") &&
    byId("obs-t-pcie").querySelector(".value").textContent.includes("3.25") &&
    byId("obs-t-pcie").querySelector(".note").textContent.includes("copy engines not included")
  );

  // 1c. Too little traffic (< 5 GB/s) keeps ESTIMATE marker and unlit hollow block
  nextLiveReply = {
    ...nextLiveReply,
    server_time: now + 75,
    frames: [makeBusyFrame(3, now + 75)],
    counters: {
      ...nextLiveReply.counters,
      ic_estimate: {
        status: "too_little_traffic",
        hit_est_pct: null,
        lower_bound_pct: 0.0,
        l2_out_gbps: 1.8,
        l2_rd_gbps: 1.2,
        l2_wr_gbps: 0.6,
        dram_est_gbps: 12.9,
        peak_dram_gbps: 644.1,
      },
    },
  };
  await app.pollOnce();
  check("IC < 5 GB/s block is hollow est-block", mallEl.classList.contains("off") && mallEl.classList.contains("est-block"));
  check("IC < 5 GB/s tooltip says Too little traffic", app.diagram.unitInfo("mall", null).val.includes("Too little traffic"));
  check("Details IC tile says Too little traffic", byId("obs-t-ic").querySelector(".value").textContent === "Too little traffic");

  // 1d. Counter service absent again: both revert to Not measured hatch and button returns
  nextLiveReply = {
    ...nextLiveReply,
    server_time: now + 90,
    frames: [makeBusyFrame(4, now + 90)],
    counters: null,
    counters_status: { state: "absent", message: null },
  };
  await app.pollOnce();
  check("IC reverts to unmeasured hatch when service absent", mallEl.classList.contains("nm"));
  check("PCIe reverts to unmeasured hatch when service absent", pcieEl.classList.contains("nm"));
  check("PCIe slot line reverts to traffic not measured", pcieSlotLine.textContent.includes("traffic not measured") && pcieSubLine.textContent === "");
  check("Details tiles revert to Not measured", byId("obs-t-ic").querySelector(".value").textContent === "Not measured" && byId("obs-t-pcie").querySelector(".value").textContent === "Not measured");
  check("Enable button returns when service stops", !byId("obs-counters-bar").hidden && !byId("obs-counters-enable-btn").hidden);

  // Observer tiles, bars, sparklines, SE grid, programs table
  check("core tile shows 2980 MHz", byId("obs-t-core").querySelector(".value").textContent === "2980");
  check("power tile shows 304 W", byId("obs-t-power").querySelector(".value").textContent === "304");
  check("temp tile shows 86 hotspot", byId("obs-t-temp").querySelector(".value").textContent === "86");
  check("throttle badge shown", !byId("obs-throttle-badge").hidden && byId("obs-throttle-badge").textContent.includes("Hotspot temperature"));
  const guiBar = queryAll(byId("obs-unit-cols"), '[data-obs-unit="gui"]')[0];
  check("GUI unit bar shows 96%", guiBar && guiBar.querySelector(".obs-uval").textContent === "96%");
  const se0Spi = queryAll(byId("obs-se-grid"), '[data-obs-se="0"] [data-obs-se-unit="spi"]')[0];
  check("SE0 SPI bar shows 94%", se0Spi && se0Spi.querySelector(".obs-se-val").textContent === "94%");
  check("sparkline GUI path populated", byId("obs-spark-gui").querySelector(".obs-line-a").getAttribute("d").length > 0);
  check("programs list renders 2 entries", byId("obs-prog-list").children.length === 2);
  check("programs list escapes malicious name as text", byId("obs-prog-list").textContent.includes("<img src=x onerror=alert(1)>") && !hasTag(byId("obs-prog-list"), "img"));

  // 2. Idle-gated frame: die cells hollow, umc stays filled, resting banner shown
  const idleFrame = makeIdleFrame(5, now + 100);
  nextLiveReply = { ...nextLiveReply, frames: [idleFrame], server_time: now + 100 };
  await app.pollOnce();
  const cpgRect = queryAll(byId("chip"), '[data-k="cpg"]')[0];
  const mcRect = queryAll(byId("chip"), '[data-k="mc"]')[0];
  check("idle die cell goes hollow (.off)", cpgRect && cpgRect.classList.contains("off"));
  check("idle memory controller stays filled", mcRect && !mcRect.classList.contains("off"));
  check("idle status pill says register counters not read", byId("obs-status-text").textContent.includes("register counters not read"));
  check("idle GUI bar shows dash", guiBar.querySelector(".obs-uval").textContent === "—");

  // 3. Mode switch and Record CSV commands
  await app.setMode("force_on");
  check("observer_mode called with force_on", calls.some((c) => c.cmd === "observer_mode" && c.args.mode === "force_on"));
  check("force_on button pressed", queryAll(byId("obs-mode-seg"), '[data-obs-mode="force_on"]')[0].getAttribute("aria-pressed") === "true");
  check("force_on banner visible", !byId("obs-banner").hidden && byId("obs-banner").textContent.includes("15 minutes"));

  await app.toggleLog();
  check("observer_log start called", calls.some((c) => c.cmd === "observer_log" && c.args.action === "start"));
  check("record button active and says Stop CSV", byId("obs-log-btn").classList.contains("is-recording") && byId("obs-log-btn-label").textContent === "Stop CSV");
  check("record meta shows size and rows", byId("obs-log-meta").textContent.includes("12 rows") && byId("obs-log-meta").textContent.includes("4.0 KiB"));

  // 4. Paused reply (window hidden/minimised) while recording
  nextLiveReply = { paused: true, mode: "force_on", logging };
  await app.pollOnce();
  check("paused while recording shows Recording · window hidden", byId("obs-status-text").textContent === "Recording · window hidden");
  check("app marks panels paused", app.panels.isPaused() === true);

  await app.toggleLog();
  check("observer_log stop called", calls.some((c) => c.cmd === "observer_log" && c.args.action === "stop"));
  nextLiveReply = { paused: true, mode: "auto", logging };
  await app.pollOnce();
  check("paused when not recording shows Paused · window hidden", byId("obs-status-text").textContent === "Paused · window hidden");

  // 5. visibilitychange stops and resumes polling
  app.startPolling();
  check("polling starts when visible", app.isPolling() === true);
  sandbox.document.hidden = true;
  for (const fn of docListeners.visibilitychange || []) fn();
  check("visibilitychange hidden stops polling", app.isPolling() === false);
  sandbox.document.hidden = false;
  for (const fn of docListeners.visibilitychange || []) fn();
  check("visibilitychange visible resumes polling", app.isPolling() === true);
  app.stopPolling();

  // 6. Theme, Glow, View selector, and localStorage failure resilience
  storage.broken = true;
  app.applyTheme("light");
  check("light theme sets data-theme=light even with blocked storage", htmlEl.dataset.theme === "light");
  check("light theme uses owner note wording", app.diagram.getNoteLast().includes("Darker means busier, not hotter."));
  app.applyTheme("dark");
  check("dark theme sets data-theme=dark", htmlEl.dataset.theme === "dark");
  check("dark theme restores brightness wording", app.diagram.getNoteLast().includes("Brightness is busy share, not heat."));

  app.applyGlow(false);
  check("glow toggle updates button state", byId("glow-btn").textContent === "Glow: Off" && byId("glow-btn").getAttribute("aria-pressed") === "false");
  app.applyGlow(true);

  app.applyView("diagram");
  check("view=diagram hides details", !byId("section-diagram").hidden && byId("section-details").hidden);
  app.applyView("details");
  check("view=details hides diagram", byId("section-diagram").hidden && !byId("section-details").hidden);
  app.applyView("both");
  check("view=both shows both sections", !byId("section-diagram").hidden && !byId("section-details").hidden);

  // 7. Driver ChipLayout dynamic rebuild (e.g. 1 shader array per engine, 48 CUs)
  app.diagram.applyLayout({ ...layout4x2, num_shader_arrays_per_engine: 1, cu_active_number: 48 }, stubAppInfo, null);
  check("dynamic chip layout updates derived CU count", app.diagram.getChipConfig().derived.totalCus === 48);

  // 8. Unsupported card hides chip diagram and explains why while keeping telemetry
  stubAppInfo = { ...stubAppInfo, mmr_supported: false, gc_version: "10.3.6", chip_layout: null };
  nextLiveReply = {
    ...nextLiveReply,
    paused: false,
    schema_version: 1,
    server_time: now + 200,
    slot: "0000:08:00.0",
    card: "card0",
    model: "Radeon Graphics (610M)",
    gc_version: "10.3.6",
    mmr_supported: false,
    chip_layout: null,
    mode: "auto",
    controllable: true,
    sample_period_ms: 100,
    mmr_samples_per_frame: 50,
    matrix_note: "",
    logging,
    frames: [{ ...idleFrame, seq: 6, mmr_state: "unsupported", mmr_note: "GC 10.3.6 is not GFX12" }],
    programs: [],
    programs_error: null,
  };
  await app.connect(stubInvoke, false);
  check("unsupported card hides chip SVG and shows reason", byId("chip").hidden === true && !byId("diagram-unsupported").hidden && byId("diagram-unsupported").textContent.includes("10.3.6"));

  // 9. Static source hygiene: no http, fetch(, or import( anywhere in crates/app/ui/
  for (const fname of fs.readdirSync(uiDir)) {
    const text = fs.readFileSync(path.join(uiDir, fname), "utf8");
    check(`ui/${fname} has no http`, !/http/i.test(text));
    check(`ui/${fname} has no fetch(`, !/\bfetch\(/.test(text));
    check(`ui/${fname} has no import(`, !/\bimport\(/.test(text));
  }

  if (failures.length) {
    console.error("FAILURES (" + failures.length + "):\n- " + failures.join("\n- "));
    process.exit(1);
  }
  console.log(`OK: all ${totalChecks} page fixture checks passed`);
})();
