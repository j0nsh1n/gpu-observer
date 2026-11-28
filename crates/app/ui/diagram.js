"use strict";

/* Live lit-die SVG diagram adapted verbatim from a-refined (dark) and
   a-light-halo (light, soft dark halo). Driven by real ObserverFrame data
   and driver AMDGPU_INFO_DEV_INFO ChipLayout. Zero network, zero <filter>. */
(function initDiagramModule(global) {
  const TOP_KEYS = [
    "gui", "cpg", "cpc", "mec1", "mec2", "cpf", "cp_coh", "rlc",
    "spi", "sx", "ge", "pa", "sc", "bci", "db", "cb", "ta", "tcp",
    "ea", "ea_link", "utcl2", "umc", "sdma0", "sdma1", "vcn",
  ];
  const SE_KEYS = [
    "cb", "db", "sc", "spi", "sx", "ta", "pa", "bci",
    "pc", "gl1xcc", "gl1cc", "tcp", "utcl1",
  ];
  const NOTE_LAST = {
    dark: "from other shader work on this card. Brightness is busy share, not heat.",
    light: "from other shader work on this card. Darker means busier, not hotter.",
  };

  function buildChipConfig(chipLayout, appInfo, telemetry) {
    const hasDriver = !!(chipLayout && chipLayout.num_shader_engines > 0);
    const shaderEngines = hasDriver
      ? Math.max(1, Math.min(4, Math.round(chipLayout.num_shader_engines)))
      : 4;
    const shaderArraysPerEngine = hasDriver
      ? (chipLayout.num_shader_arrays_per_engine > 0 ? chipLayout.num_shader_arrays_per_engine : null)
      : 2;
    const totalCus = hasDriver && chipLayout.cu_active_number > 0
      ? chipLayout.cu_active_number
      : shaderEngines * 16;
    const cusPerWgp = 2;
    const cusPerEngine = Math.max(2, Math.round(totalCus / shaderEngines));
    const wgpsPerEngine = Math.max(1, Math.round(cusPerEngine / cusPerWgp));
    const rbPipesTotal = hasDriver && chipLayout.num_rb_pipes > 0
      ? chipLayout.num_rb_pipes
      : shaderEngines * 4;
    // The driver reports gl2c_cache_size in KiB (8192 on the RX 9070 XT) but mall_size in bytes.
    const l2CacheBytes = hasDriver && chipLayout.gl2c_cache_size > 0
      ? chipLayout.gl2c_cache_size * 1024
      : 8 * 1024 * 1024;
    const mallSizeBytes = hasDriver && chipLayout.mall_size > 0
      ? chipLayout.mall_size
      : 64 * 1024 * 1024;

    const vramBytes = (telemetry && Number.isFinite(telemetry.vram_total_bytes) && telemetry.vram_total_bytes > 0)
      ? telemetry.vram_total_bytes
      : (appInfo && Number.isFinite(appInfo.vram_total_bytes) && appInfo.vram_total_bytes > 0)
        ? appInfo.vram_total_bytes
        : 16 * 1024 * 1024 * 1024;
    const totalVramGB = Math.max(1, Math.round(vramBytes / (1024 * 1024 * 1024)));
    const vramChips = totalVramGB >= 16 ? 8 : Math.max(2, Math.min(8, Math.round(totalVramGB / 2)));
    const vramChipGB = Math.max(1, Math.round(totalVramGB / vramChips));

    const modelName = (appInfo && appInfo.model) || "AMD Radeon GPU";
    const gcVer = (appInfo && appInfo.gc_version) || "12.x";
    const chip = {
      fromDriver: hasDriver,
      dieName: gcVer ? `GFX12 (GC ${gcVer})` : "GFX12",
      cardName: modelName,
      shaderEngines,
      shaderArraysPerEngine,
      wgpsPerEngine,
      cusPerWgp,
      rbPipesTotal,
      l2CacheBytes,
      mallSizeBytes,
      infinityCacheSections: 4,
      vramBitWidth: vramChips * 32,
      memoryControllers: 4,
      vramType: "GDDR6",
      vramChips,
      vramChipGB,
      pcieGen: 5,
      pcieLanes: 16,
      powerConnectors: 2,
    };
    const derived = {
      cusPerEngine: chip.wgpsPerEngine * chip.cusPerWgp,
      totalCus: chip.shaderEngines * chip.wgpsPerEngine * chip.cusPerWgp,
      rbsPerEngine: Math.max(1, Math.round(chip.rbPipesTotal / chip.shaderEngines)),
      l2CacheMB: Math.round(chip.l2CacheBytes / (1024 * 1024)),
      mallSizeMB: Math.round(chip.mallSizeBytes / (1024 * 1024)),
      totalVramGB: chip.vramChips * chip.vramChipGB,
    };
    return { chip, derived };
  }

  function layoutSignature(cfg) {
    const c = cfg.chip;
    return [
      c.fromDriver ? 1 : 0,
      c.dieName,
      c.shaderEngines,
      c.shaderArraysPerEngine,
      c.wgpsPerEngine,
      c.rbPipesTotal,
      c.l2CacheBytes,
      c.mallSizeBytes,
      c.vramChips,
      c.vramChipGB,
    ].join("|");
  }

  function ratePct(rate) {
    if (!rate || typeof rate !== "object") return null;
    if (rate.state === "ok" && Number.isFinite(rate.percent)) return Math.round(rate.percent);
    return null;
  }

  function frameToScene(liveData, frame, appInfo, seCount) {
    const count = seCount || 4;
    const mmrActive = !!(frame && frame.mmr_state === "active" && frame.units);
    const units = mmrActive ? frame.units : null;
    const tel = (frame && frame.telemetry) || {};

    const top = {};
    for (const k of TOP_KEYS) {
      if (k === "umc") {
        top.umc = Number.isFinite(tel.umc_busy_percent) ? tel.umc_busy_percent : null;
      } else if (k === "vcn") {
        top.vcn = Number.isFinite(tel.vcn_busy_percent) ? tel.vcn_busy_percent : null;
      } else {
        top[k] = units && Number.isFinite(units[k]) ? units[k] : null;
      }
    }

    const se = [];
    for (let n = 0; n < count; n++) {
      const src = mmrActive && Array.isArray(frame.se) && frame.se[n] ? frame.se[n] : null;
      const obj = {};
      for (const k of SE_KEYS) {
        obj[k] = src && Number.isFinite(src[k]) ? src[k] : null;
      }
      se.push(obj);
    }

    const vramUsedGiB = Number.isFinite(tel.vram_used_bytes)
      ? tel.vram_used_bytes / (1024 * 1024 * 1024)
      : null;
    const vramTotalBytes = Number.isFinite(tel.vram_total_bytes) && tel.vram_total_bytes > 0
      ? tel.vram_total_bytes
      : (appInfo && Number.isFinite(appInfo.vram_total_bytes) ? appInfo.vram_total_bytes : null);
    const vramTotalGiB = vramTotalBytes ? vramTotalBytes / (1024 * 1024 * 1024) : null;

    const pcieText = Number.isFinite(tel.pcie_width) && Number.isFinite(tel.pcie_speed_gts)
      ? `x${tel.pcie_width} at ${tel.pcie_speed_gts.toFixed(1)} GT/s`
      : "link N/A";

    const programs = liveData && Array.isArray(liveData.programs) ? liveData.programs : [];
    const progs = programs.slice(0, 3).map((p) => [
      p.name || "?",
      ratePct(p.gfx),
      ratePct(p.compute),
      null,
      Number.isFinite(p.resident_bytes) ? p.resident_bytes / (1024 * 1024 * 1024) : 0,
    ]);

    const counters = liveData && liveData.counters && typeof liveData.counters === "object"
      ? liveData.counters
      : null;
    const isCounting = !!(counters && counters.state === "counting");
    const ic = isCounting && counters.ic_estimate && typeof counters.ic_estimate === "object"
      ? counters.ic_estimate
      : null;
    const pcieRx = isCounting && Number.isFinite(counters.pcie_shader_rd_gbps)
      ? counters.pcie_shader_rd_gbps
      : null;
    const pcieTx = isCounting && Number.isFinite(counters.pcie_shader_wr_gbps)
      ? counters.pcie_shader_wr_gbps
      : null;

    return {
      live: mmrActive,
      mmrState: frame ? frame.mmr_state : null,
      mode: (liveData && liveData.mode) || "auto",
      counters,
      ic,
      pcie_rx: pcieRx,
      pcie_tx: pcieTx,
      top,
      se,
      st: {
        power: Number.isFinite(tel.reported_power_w) ? tel.reported_power_w : null,
        gfxclk: Number.isFinite(tel.gfxclk_mhz) ? tel.gfxclk_mhz : null,
        socclk: Number.isFinite(tel.socclk_mhz) ? tel.socclk_mhz : null,
        uclk: Number.isFinite(tel.uclk_mhz) ? tel.uclk_mhz : null,
        hot: Number.isFinite(tel.temp_hotspot_c) ? tel.temp_hotspot_c : null,
        edge: Number.isFinite(tel.temp_edge_c) ? tel.temp_edge_c : null,
        mem: Number.isFinite(tel.temp_mem_c) ? tel.temp_mem_c : null,
        vrgfx: Number.isFinite(tel.temp_vrgfx_c) ? tel.temp_vrgfx_c : null,
        vrsoc: Number.isFinite(tel.temp_vrsoc_c) ? tel.temp_vrsoc_c : null,
        vrmem: Number.isFinite(tel.temp_vrmem_c) ? tel.temp_vrmem_c : null,
        vgfx: Number.isFinite(tel.voltage_gfx_mv) ? tel.voltage_gfx_mv : null,
        vsoc: Number.isFinite(tel.voltage_soc_mv) ? tel.voltage_soc_mv : null,
        vmem: Number.isFinite(tel.voltage_mem_mv) ? tel.voltage_mem_mv : null,
        fan: Number.isFinite(tel.fan_rpm) ? tel.fan_rpm : null,
        vram: vramUsedGiB,
        vramTotal: vramTotalGiB,
        throttle: Array.isArray(tel.throttle_names) ? tel.throttle_names : [],
        pcie: pcieText,
        pcieWidth: Number.isFinite(tel.pcie_width) ? tel.pcie_width : null,
        pcieSpeedGts: Number.isFinite(tel.pcie_speed_gts) ? tel.pcie_speed_gts : null,
      },
      progs,
    };
  }

  // Monotonic-luminance 101-entry ramp LUTs (exact a-refined dark + a-light-halo light).
  const parseHex = (h) => [1, 3, 5].map((i) => parseInt(h.slice(i, i + 2), 16));
  function relLum(rgb) {
    let lum = 0;
    const w = [0.2126, 0.7152, 0.0722];
    for (let i = 0; i < 3; i++) {
      const c = rgb[i] / 255;
      lum += w[i] * (c <= 0.04045 ? c / 12.92 : Math.pow((c + 0.055) / 1.055, 2.4));
    }
    return lum;
  }
  function buildRampLut(rawStops, offInk, darkTextHex, traceIdleRgb) {
    const stops = rawStops.map(([p, h]) => [p, parseHex(h)]);
    const css = new Array(101);
    const darkText = new Array(101);
    const traceCss = new Array(101);
    const sample = (v) => {
      let i = 1;
      while (i < stops.length - 1 && v > stops[i][0]) i++;
      const [p0, a] = stops[i - 1];
      const [p1, b] = stops[i];
      const f = Math.max(0, Math.min(1, (v - p0) / (p1 - p0)));
      return [
        Math.round(a[0] + (b[0] - a[0]) * f),
        Math.round(a[1] + (b[1] - a[1]) * f),
        Math.round(a[2] + (b[2] - a[2]) * f),
      ];
    };
    for (let v = 0; v <= 100; v++) {
      const rgb = sample(v);
      css[v] = `rgb(${rgb[0]},${rgb[1]},${rgb[2]})`;
      darkText[v] = relLum(rgb) >= 0.181;
      if (traceIdleRgb && v < 40) {
        const t = v / 40;
        const tr = [
          Math.round(traceIdleRgb[0] + (rgb[0] - traceIdleRgb[0]) * t),
          Math.round(traceIdleRgb[1] + (rgb[1] - traceIdleRgb[1]) * t),
          Math.round(traceIdleRgb[2] + (rgb[2] - traceIdleRgb[2]) * t),
        ];
        traceCss[v] = `rgb(${tr[0]},${tr[1]},${tr[2]})`;
      } else {
        traceCss[v] = css[v];
      }
    }
    return { stops, css, darkText, traceCss, offInk, darkTextHex };
  }

  const RAMPS = {
    dark: buildRampLut(
      [
        [0, "#1b1833"], [20, "#3b1c63"], [45, "#82247c"], [58, "#b8336e"],
        [64, "#e86150"], [82, "#fb9442"], [100, "#ffe8a3"],
      ],
      "#c8d6cf",
      "#08030c",
      null
    ),
    light: buildRampLut(
      [
        [0, "#f5f2eb"], [20, "#f3d79e"], [38, "#e89e52"], [48, "#db7743"],
        [51, "#b33750"], [68, "#7c1f57"], [85, "#46134a"], [100, "#1c092d"],
      ],
      "#334155",
      "#08040e",
      [148, 166, 188]
    ),
  };

  function makeUnitDict(derived) {
    return {
      gui: ["Whole graphics pipeline (GUI)", "Any active graphics or compute work anywhere on the die."],
      cpg: ["Graphics command processor (CPG)", "Reads draw calls and feeds the graphics pipeline."],
      cpc: ["Async compute command processor (CPC)", "Dispatches compute queues alongside or without graphics."],
      mec1: ["Compute queue engine 1 (MEC1)", "Primary micro-engine running async compute queues."],
      mec2: ["Compute queue engine 2 (MEC2)", "Secondary micro-engine for async compute queues."],
      cpf: ["Command fetch (CPF)", "Fetches command packets from memory for the processors."],
      cp_coh: ["Command processor sync (CP_COH)", "Synchronizes caches and memory barriers between commands."],
      rlc: ["Run-list controller (RLC)", "Manages power states and context switching on the die."],
      spi: ["Shader input (SPI)", "Launches shader waves onto this engine's compute units."],
      sx: ["Shader export (SX)", "Sends finished pixel and position data out of shaders."],
      ge: ["Geometry engine (GE)", "Processes vertices, tessellation, and mesh geometry."],
      pa: ["Primitive assembly (PA)", "Groups vertices into triangles and clips off-screen ones."],
      sc: ["Rasterizer (SC)", "Turns triangles into pixel fragments for shading."],
      bci: ["Interpolator (BCI)", "Interpolates vertex attributes across each triangle."],
      db: ["Depth & stencil (DB)", "Tests and updates depth/stencil values for rendered pixels."],
      cb: ["Colour output (CB)", "Blends and writes final pixel colours to render targets."],
      ta: ["Texture addressing (TA)", "Computes texture coordinates and sample addresses."],
      tcp: ["L0 vector cache (TCP)", "Per-CU fast cache serving shader vector memory requests."],
      ea: [`L2 cache (${derived.l2CacheMB} MB) & memory fabric (EA)`, "Shared L2 cache and fabric routing traffic toward VRAM."],
      ea_link: ["Memory fabric link (EA Link)", "Interconnect carrying traffic between L2 and memory controllers."],
      utcl2: ["L2 address lookup (UTCL2)", "Translates GPU virtual memory addresses at the L2 level."],
      umc: ["Memory controllers (UMC)", "Drive reads and writes across the GDDR6 memory chips."],
      sdma0: ["Copy engine 0 (SDMA0)", "Moves buffers between system RAM and VRAM without shaders."],
      sdma1: ["Copy engine 1 (SDMA1)", "Second DMA engine for asynchronous memory copies."],
      vcn: ["Video engine (VCN)", "Hardware video decode and encode (AV1, HEVC, H.264)."],
      pc: ["Primitive cache (PC)", "Caches assembled primitives inside the shader engine."],
      gl1xcc: ["L1 cross-bar cache (GL1XCC)", "Coordinates L1 cache traffic across shader arrays."],
      gl1cc: ["L1 cache (GL1CC)", "Mid-level shader-engine cache feeding the L0 vector caches."],
      utcl1: ["L1 address lookup (UTCL1)", "Translates virtual memory addresses inside this shader engine."],
    };
  }

  function createDiagram(svg, tip) {
    const NS = svg && svg.namespaceURI ? svg.namespaceURI : null;
    const defs = document.getElementById("svgDefs");
    const rampGradEl = document.getElementById("rampG");

    const E = (tag, attrs, parent, text) => {
      const n = NS && document.createElementNS
        ? document.createElementNS(NS, tag)
        : document.createElement(tag);
      for (const k in attrs) n.setAttribute(k, attrs[k]);
      if (text != null) n.textContent = text;
      (parent || svg).appendChild(n);
      return n;
    };

    const GLOW_PAD = 18;
    const LIGHT_HALO_PAD = 14;
    const LIGHT_HALO_BLUR = 4.2;
    const LIGHT_HALO_OUTSET = 1.0;
    const LIGHT_HALO_INTERIOR_CUT = 1.0;

    const glowSpriteCache = new Map();
    const lightHaloSpriteCache = new Map();

    function ensureGlowSprite(w, h, tone) {
      const key = `${Math.round(w)}x${Math.round(h)}-${tone}`;
      if (glowSpriteCache.has(key)) return glowSpriteCache.get(key);
      const id = "gs-" + key;
      const tw = Math.ceil(w + GLOW_PAD * 2);
      const th = Math.ceil(h + GLOW_PAD * 2);
      const scale = 0.5;
      if (typeof document.createElement === "function" && defs) {
        const cv = document.createElement("canvas");
        if (cv && typeof cv.getContext === "function") {
          cv.width = Math.max(16, Math.ceil(tw * scale));
          cv.height = Math.max(16, Math.ceil(th * scale));
          const ctx = cv.getContext("2d");
          if (ctx) {
            ctx.scale(scale, scale);
            ctx.filter = "blur(9px)";
            ctx.fillStyle = tone === "hot" ? "#ffbe68" : "#d94170";
            ctx.beginPath();
            if (typeof ctx.roundRect === "function") {
              ctx.roundRect(GLOW_PAD - 2, GLOW_PAD - 2, w + 4, h + 4, 6);
            } else {
              ctx.rect(GLOW_PAD - 2, GLOW_PAD - 2, w + 4, h + 4);
            }
            ctx.fill();
            E("image", { id, width: tw, height: th, href: cv.toDataURL("image/png") }, defs);
          }
        }
      }
      glowSpriteCache.set(key, id);
      return id;
    }

    function ensureLightHaloSprite(w, h, tone) {
      const key = `${Math.round(w)}x${Math.round(h)}-${tone}`;
      if (lightHaloSpriteCache.has(key)) return lightHaloSpriteCache.get(key);
      const id = "lhs-" + key;
      const tw = Math.ceil(w + LIGHT_HALO_PAD * 2);
      const th = Math.ceil(h + LIGHT_HALO_PAD * 2);
      if (typeof document.createElement === "function" && defs) {
        const cv = document.createElement("canvas");
        if (cv && typeof cv.getContext === "function") {
          cv.width = Math.max(16, tw);
          cv.height = Math.max(16, th);
          const ctx = cv.getContext("2d");
          if (ctx) {
            ctx.filter = `blur(${LIGHT_HALO_BLUR}px)`;
            ctx.fillStyle = tone === "hot" ? "#240a3a" : "#781d52";
            ctx.beginPath();
            if (typeof ctx.roundRect === "function") {
              ctx.roundRect(
                LIGHT_HALO_PAD - LIGHT_HALO_OUTSET,
                LIGHT_HALO_PAD - LIGHT_HALO_OUTSET,
                w + LIGHT_HALO_OUTSET * 2,
                h + LIGHT_HALO_OUTSET * 2,
                3.5
              );
            } else {
              ctx.rect(
                LIGHT_HALO_PAD - LIGHT_HALO_OUTSET,
                LIGHT_HALO_PAD - LIGHT_HALO_OUTSET,
                w + LIGHT_HALO_OUTSET * 2,
                h + LIGHT_HALO_OUTSET * 2
              );
            }
            ctx.fill();
            ctx.filter = "none";
            ctx.globalCompositeOperation = "destination-out";
            ctx.globalAlpha = LIGHT_HALO_INTERIOR_CUT;
            ctx.fillStyle = "#000000";
            ctx.beginPath();
            if (typeof ctx.roundRect === "function") {
              ctx.roundRect(LIGHT_HALO_PAD, LIGHT_HALO_PAD, w, h, 3);
            } else {
              ctx.rect(LIGHT_HALO_PAD, LIGHT_HALO_PAD, w, h);
            }
            ctx.fill();
            E("image", { id, width: tw, height: th, href: cv.toDataURL("image/png") }, defs);
          }
        }
      }
      lightHaloSpriteCache.set(key, id);
      return id;
    }

    let currentTheme = "dark";
    let activeRamp = RAMPS.dark;
    let glowOn = true;
    let reducedMotion = false;
    let paused = false;
    let rpm = 0;
    let spin = 0;
    let rafId = null;
    let rafCount = 0;
    let drawCount = 0;
    let lastTraceUmc = -1;
    let lastDieEdge = null;
    let lastScene = null;

    let cfg = buildChipConfig(null, null, null);
    let currentSig = "";
    let unitsDict = makeUnitDict(cfg.derived);
    let L = {};
    let cells = [];
    let mallCells = [];
    let pcieCell = null;
    let glows = [];
    let traces = [];
    let R = {};
    let dieEdge = null;

    const ramp = (v) => activeRamp.css[Math.max(0, Math.min(100, Math.round(v)))];
    const traceRamp = (v) => activeRamp.traceCss[Math.max(0, Math.min(100, Math.round(v)))];
    const textInk = (v) => (
      v == null
        ? activeRamp.offInk
        : activeRamp.darkText[Math.max(0, Math.min(100, Math.round(v)))]
          ? activeRamp.darkTextHex
          : "#ffffff"
    );

    function syncRampGradient() {
      if (!rampGradEl) return;
      rampGradEl.textContent = "";
      for (const [p] of activeRamp.stops) {
        E("stop", { offset: p + "%", "stop-color": ramp(p) }, rampGradEl);
      }
    }

    function pcieBusyPct(s) {
      if (s.pcie_rx == null || s.pcie_tx == null) return null;
      const total = Math.max(0, s.pcie_rx) + Math.max(0, s.pcie_tx);
      const width = s.st && Number.isFinite(s.st.pcieWidth) && s.st.pcieWidth > 0 ? s.st.pcieWidth : cfg.chip.pcieLanes;
      const gts = s.st && Number.isFinite(s.st.pcieSpeedGts) && s.st.pcieSpeedGts > 0 ? s.st.pcieSpeedGts : 32.0;
      // Approximate unidirectional payload ceiling (~0.12 GB/s per GT/s per lane); floor at 1 GB/s.
      const ceiling = Math.max(1, width * gts * 0.12);
      return Math.max(0, Math.min(100, (total / ceiling) * 100));
    }

    function valueOf(s, k, n) {
      if (k === "mall") {
        return s.ic && s.ic.status === "estimate" && Number.isFinite(s.ic.hit_est_pct)
          ? s.ic.hit_est_pct
          : null;
      }
      if (k === "pcie") return pcieBusyPct(s);
      if (k === "cu") return s.se[n] ? s.se[n].spi : null;
      if (k === "gddr" || k === "mc") return s.top.umc;
      if (n == null) return s.top[k];
      return s.se[n] ? s.se[n][k] : null;
    }

    const pctText = (v) => (v == null ? "–" : Math.round(v) + " %");
    const fmtGbps = (v) => (Number.isFinite(v) ? (v >= 100 ? v.toFixed(0) : v >= 10 ? v.toFixed(1) : v.toFixed(2)) : "N/A");
    const IC_CAVEATS = "Caveats: UMC busy share is not bytes; display, copy engines and video also use memory; compression can inflate logical bytes; write-backs arrive later.";

    function unitInfo(s, k, n) {
      const CHIP = cfg.chip;
      const DERIVED = cfg.derived;
      if (k === "mall") {
        const name = `Infinity Cache (${DERIVED.mallSizeMB} MB, ${CHIP.infinityCacheSections} sections)`;
        if (s.ic) {
          const l2Out = fmtGbps(s.ic.l2_out_gbps);
          const l2Rd = fmtGbps(s.ic.l2_rd_gbps);
          const l2Wr = fmtGbps(s.ic.l2_wr_gbps);
          const dramEst = Number.isFinite(s.ic.dram_est_gbps) ? `${fmtGbps(s.ic.dram_est_gbps)} GB/s` : "N/A";
          const lbTxt = Number.isFinite(s.ic.lower_bound_pct) ? `${s.ic.lower_bound_pct.toFixed(1)} %` : "N/A";
          if (s.ic.status === "estimate" && Number.isFinite(s.ic.hit_est_pct)) {
            return {
              name,
              val: `~${s.ic.hit_est_pct.toFixed(1)} % hit share (≥ ${lbTxt} lower bound)`,
              scope: "ESTIMATE",
              note: `L2→fabric ${l2Out} GB/s (RD ${l2Rd}, WR ${l2Wr}) vs DRAM est ${dramEst}. Always an ESTIMATE, never a measured hit rate. ${IC_CAVEATS}`,
            };
          }
          if (s.ic.status === "too_little_traffic") {
            return {
              name,
              val: "Too little traffic (< 5 GB/s)",
              scope: "ESTIMATE",
              note: `L2→fabric ${l2Out} GB/s (RD ${l2Rd}, WR ${l2Wr}), DRAM est ${dramEst}, lower bound ${lbTxt}. Too little L2 traffic to estimate hit share. ${IC_CAVEATS}`,
            };
          }
          return {
            name,
            val: "Waiting for UMC/UCLK telemetry",
            scope: "ESTIMATE",
            note: `L2→fabric ${l2Out} GB/s (RD ${l2Rd}, WR ${l2Wr}); gpu_metrics UMC/UCLK unavailable. ${IC_CAVEATS}`,
          };
        }
        if (s.counters && s.counters.state === "conflict") {
          return {
            name,
            val: "Counter conflict",
            scope: "Not measured",
            note: `Root counter service paused due to conflict${s.counters.note ? `: ${s.counters.note}` : ""}.`,
          };
        }
        if (s.counters && s.counters.state === "starting") {
          return {
            name,
            val: "Starting…",
            scope: "Not measured",
            note: "Root counter service is starting; waiting for first L2 fabric window.",
          };
        }
        return {
          name,
          val: "No activity counter",
          scope: "Not measured",
          note: "Drawn for orientation. Infinity Cache traffic is not measured (root counter service not running).",
        };
      }
      if (k === "pcie") {
        const name = `PCIe ${CHIP.pcieGen}.0 x${CHIP.pcieLanes} link`;
        if (s.pcie_rx != null && s.pcie_tx != null) {
          return {
            name,
            val: `RD ${fmtGbps(s.pcie_rx)} GB/s · WR ${fmtGbps(s.pcie_tx)} GB/s`,
            scope: "Shader traffic only",
            note: `Card supports PCIe ${CHIP.pcieGen}.0 x${CHIP.pcieLanes}; currently negotiated at ${s.st.pcie}. Shader traffic only (copy engines not included): counts GPU shader reads from (RD) and writes to (WR) host memory via GC_EA_SE; SDMA copy engines and CPU BAR transfers are not counted.`,
          };
        }
        if (s.counters && s.counters.state === "conflict") {
          return {
            name,
            val: "Counter conflict",
            scope: "Not measured",
            note: `Root counter service paused due to conflict${s.counters.note ? `: ${s.counters.note}` : ""}.`,
          };
        }
        if (s.counters && s.counters.state === "starting") {
          return {
            name,
            val: "Starting…",
            scope: "Not measured",
            note: "Root counter service is starting; waiting for first PCIe shader window.",
          };
        }
        return {
          name,
          val: "No traffic counter",
          scope: "Not measured",
          note: `Card supports PCIe ${CHIP.pcieGen}.0 x${CHIP.pcieLanes}; currently negotiated at ${s.st.pcie}. Link traffic is not measured.`,
        };
      }
      const v = valueOf(s, k, n);
      let name, scope, note;
      if (k === "cu") {
        const saText = CHIP.shaderArraysPerEngine
          ? ` across ${CHIP.shaderArraysPerEngine} shader array${CHIP.shaderArraysPerEngine > 1 ? "s" : ""}`
          : "";
        name = `Compute units — Shader engine ${n}`;
        scope = "Per engine · shared";
        note = `${DERIVED.cusPerEngine} compute units (${CHIP.wgpsPerEngine} work-group processors${saText}) shown at this engine's shader-input busy share. Not measured per unit.`;
      } else if (k === "gddr") {
        name = `${CHIP.vramType} memory (${DERIVED.totalVramGB} GB, ${CHIP.vramChips} × ${CHIP.vramChipGB} GB)`;
        scope = "Per card · shared";
        note = `All ${CHIP.vramChips} chips show the single whole-card memory controller busy share from the card's telemetry table.`;
      } else if (k === "mc") {
        name = `Memory controllers (${CHIP.memoryControllers} × 4×16-bit, ${CHIP.vramBitWidth}-bit)`;
        scope = "Per card · shared";
        note = `One whole-card busy share for all ${CHIP.memoryControllers} controller groups, from the card's telemetry table (stays readable while idle).`;
      } else if (n != null) {
        const [uName, uDesc] = unitsDict[k] || [k.toUpperCase(), ""];
        name = `${uName} — Shader engine ${n}`;
        if (k === "cb" || k === "db") {
          scope = "Per engine · shared";
          note = `${uDesc} Measured once for shader engine ${n}; its ${DERIVED.rbsPerEngine} render backends share this figure.`;
        } else {
          scope = "Per engine";
          note = `${uDesc} Measured for shader engine ${n} only.`;
        }
      } else {
        const [uName, uDesc] = unitsDict[k] || [k.toUpperCase(), ""];
        name = uName;
        scope = "Per card";
        note = `${uDesc} Measured once for the whole card${k === "vcn" ? " (stays readable while idle)" : ""}.`;
      }
      if (v == null) {
        const reason = s.mode === "off"
          ? "Register polling is off (sysfs only). "
          : "The card is idle, so die registers are paused to avoid waking GFXOFF. ";
        return { name, val: "Resting — not read", scope, note: reason + note };
      }
      return { name, val: Math.round(v) + " % of time busy", scope, note };
    }

    function refreshTooltip(el) {
      if (!tip || !lastScene || !el) return;
      const n = el.dataset.se == null ? null : +el.dataset.se;
      const i = unitInfo(lastScene, el.dataset.k, n);
      tip.textContent = "";
      const dn = document.createElement("div");
      dn.className = "tn";
      dn.textContent = i.name;
      tip.appendChild(dn);
      const vr = document.createElement("div");
      vr.className = "tv-row";
      const dv = document.createElement("span");
      dv.className = "tv";
      dv.textContent = i.val;
      vr.appendChild(dv);
      const ds = document.createElement("span");
      ds.className = "ts";
      ds.textContent = i.scope;
      vr.appendChild(ds);
      tip.appendChild(vr);
      const dt = document.createElement("div");
      dt.className = "tt";
      dt.textContent = i.note;
      tip.appendChild(dt);
      tip.hidden = false;
      if (typeof el.getBoundingClientRect !== "function") return;
      const r = el.getBoundingClientRect();
      const w = tip.offsetWidth || 260;
      const h = tip.offsetHeight || 110;
      const vw = typeof global.innerWidth === "number" ? global.innerWidth : 1600;
      const vh = typeof global.innerHeight === "number" ? global.innerHeight : 900;
      const left = r.left + r.width / 2 - w / 2;
      let top;
      if (el.dataset.k === "gui") {
        top = r.top - h - 10;
        if (top < 8) top = r.top + 12;
      } else {
        top = r.top - h - 10 > 8 ? r.top - h - 10 : r.bottom + 10;
      }
      tip.style.left = Math.max(8, Math.min(vw - w - 8, left)) + "px";
      tip.style.top = Math.max(8, Math.min(vh - h - 8, top)) + "px";
    }

    let hoveredEl = null;
    let kbEl = null;
    function wireTooltipEvents() {
      if (!svg || typeof svg.addEventListener !== "function") return;
      const clearKb = () => {
        if (kbEl) {
          kbEl.classList.remove("kb-focus");
          kbEl = null;
        }
      };
      const show = (el, fromKey) => {
        clearKb();
        if (fromKey) {
          kbEl = el;
          kbEl.classList.add("kb-focus");
        }
        hoveredEl = el;
        refreshTooltip(el);
      };
      const hide = () => {
        clearKb();
        hoveredEl = null;
        if (tip) tip.hidden = true;
      };
      const pick = (t) => (t && t.closest ? t.closest("[data-k]") : null);
      svg.addEventListener("pointerover", (e) => {
        const el = pick(e.target);
        if (el) show(el, false);
        else hide();
      });
      svg.addEventListener("pointerleave", hide);
      svg.addEventListener("focus", (e) => {
        const el = pick(e.target);
        if (el) show(el, true);
      }, true);
      svg.addEventListener("blur", (e) => {
        if (!e.relatedTarget || !svg.contains(e.relatedTarget)) hide();
      }, true);
      if (typeof document.addEventListener === "function") {
        document.addEventListener("keyup", (e) => {
          if (e.key === "Tab") {
            const el = pick(document.activeElement);
            if (el) show(el, true);
            else hide();
          }
        });
        document.addEventListener("keydown", (e) => {
          if (e.key === "Escape") hide();
        });
      }
    }

    function syncGlowLayers() {
      if (!L.glow) return;
      L.glow.style.display = glowOn ? "" : "none";
      if (L.glowDark) L.glowDark.style.display = currentTheme === "dark" ? "" : "none";
      if (L.glowLightHalo) L.glowLightHalo.style.display = currentTheme === "light" ? "" : "none";
    }

    function buildSvg(nextCfg) {
      cfg = nextCfg;
      currentSig = layoutSignature(cfg);
      unitsDict = makeUnitDict(cfg.derived);
      const CHIP = cfg.chip;
      const DERIVED = cfg.derived;

      // Clear previous layers while keeping <defs id="svgDefs">.
      if (svg) {
        const children = Array.from(svg.children || []);
        for (const child of children) {
          if (child.id !== "svgDefs") child.remove();
        }
      }

      L = {};
      for (const id of ["board", "glow", "blocks", "tex", "labels"]) L[id] = E("g", {});
      L.glowDark = E("g", {}, L.glow);
      L.glowLightHalo = E("g", {}, L.glow);
      L.glow.setAttribute("pointer-events", "none");
      L.tex.setAttribute("pointer-events", "none");
      L.labels.setAttribute("pointer-events", "none");
      const txt = (x, y, s, a, p) => E("text", { x, y, ...a }, p || L.labels, s);

      cells = [];
      mallCells = [];
      pcieCell = null;
      glows = [];
      traces = [];
      R = {};
      lastTraceUmc = -1;
      lastDieEdge = null;

      function unit(x, y, w, h, k, n, l1, l2, parentGroup) {
        const a = { x, y, width: w, height: h, rx: 2, class: "u" };
        if (!parentGroup) {
          a["data-k"] = k;
          a.tabindex = 0;
          if (n != null) a["data-se"] = n;
        }
        const lab = [];
        if (l1 && l2 && h >= 30) {
          lab.push(
            txt(x + w / 2, y + h / 2 - 2, l1, { class: "ul in-lbl", "text-anchor": "middle" }),
            txt(x + w / 2, y + h / 2 + 11.5, l2, { class: "ul ul2 in-lbl", "text-anchor": "middle" })
          );
        } else if (l1) {
          lab.push(txt(x + w / 2, y + h / 2 + 3.8, l1, { class: "ul in-lbl", "text-anchor": "middle" }));
        }
        cells.push({ el: E("rect", a, parentGroup || L.blocks), k, n, lab, lastKey: -2 });
      }

      function addGlow(x, y, w, h, k, n) {
        const midId = ensureGlowSprite(w, h, "mid");
        const hotId = ensureGlowSprite(w, h, "hot");
        const midEl = E("use", { href: "#" + midId, x: x - GLOW_PAD, y: y - GLOW_PAD, opacity: 0 }, L.glowDark);
        const hotEl = E("use", { href: "#" + hotId, x: x - GLOW_PAD, y: y - GLOW_PAD, opacity: 0 }, L.glowDark);
        const lightHaloMidId = ensureLightHaloSprite(w, h, "mid");
        const lightHaloHotId = ensureLightHaloSprite(w, h, "hot");
        const lightHaloMidEl = E("use", { href: "#" + lightHaloMidId, x: x - LIGHT_HALO_PAD, y: y - LIGHT_HALO_PAD, opacity: 0 }, L.glowLightHalo);
        const lightHaloHotEl = E("use", { href: "#" + lightHaloHotId, x: x - LIGHT_HALO_PAD, y: y - LIGHT_HALO_PAD, opacity: 0 }, L.glowLightHalo);
        glows.push({
          midEl, hotEl, lightHaloMidEl, lightHaloHotEl, k, n,
          lastMid: -1, lastHot: -1, lastHaloMid: -1, lastHaloHot: -1,
        });
      }

      const DX = 436, DY = 96, DW = 728, DH = 566;
      E("rect", { width: 1600, height: 900, fill: "var(--board)" }, L.board);
      E("rect", { x: 396, y: 56, width: 808, height: 646, rx: 10, fill: "var(--pkg)", stroke: "var(--line)" }, L.board);
      E("path", { d: "M396 78V66a10 10 0 0 1 10-10h12z", fill: "var(--gold)" }, L.board);
      E("rect", { x: DX, y: DY, width: DW, height: DH, rx: 3, fill: "var(--silicon)" }, L.board);
      E("rect", { x: DX, y: DY, width: DW, height: DH, fill: "url(#grid)" }, L.board);
      dieEdge = E("rect", {
        x: DX, y: DY, width: DW, height: DH, rx: 3, fill: "none", "stroke-width": 2.5,
        class: "die-edge", "data-k": "gui", tabindex: 0, "pointer-events": "stroke",
      }, L.blocks);

      const saHeaderNote = CHIP.shaderArraysPerEngine
        ? ` (${CHIP.shaderArraysPerEngine} array${CHIP.shaderArraysPerEngine > 1 ? "s" : ""}/engine)`
        : "";
      const driverSuffix = CHIP.fromDriver ? " · driver layout" : "";
      R.pkgSub = txt(
        424, 83,
        `${CHIP.dieName}: ${DERIVED.totalCus} CUs in ${CHIP.shaderEngines} shader engines${saHeaderNote}${driverSuffix}. Logical layout, not floorplan.`,
        { class: "t2 pkg-sub" }
      );
      R.temps = txt(1176, 83, "", { class: "t", "text-anchor": "end" });

      function shaderEngine(n, x, y) {
        E("rect", { x, y, width: 260, height: 214, rx: 4, class: "seBox" }, L.board);
        txt(x + 8, y + 17, "Shader engine " + n, { class: "seName" });
        R["se" + n] = txt(x + 252, y + 17, "", { class: "seNum", "text-anchor": "end" });
        const ix = x + 8;
        let cx = ix;
        for (const [k, w, l] of [["pa", 70, "PA prims"], ["pc", 42, "PC"], ["sc", 80, "SC raster"], ["bci", 34, "BCI"]]) {
          unit(cx, y + 23, w, 20, k, n, l);
          cx += w + 6;
        }
        unit(ix, y + 48, 244, 15, "spi", n, "SPI shader input");

        const cuX = ix, cuY = y + 67, cuW = 244, cuH = 64;
        const cuGrp = E("g", { class: "ug", "data-k": "cu", "data-se": n, tabindex: 0 }, L.blocks);
        E("rect", { x: cuX, y: cuY, width: cuW, height: cuH, rx: 3, class: "hit" }, cuGrp);

        const saCount = CHIP.shaderArraysPerEngine;
        const wgps = CHIP.wgpsPerEngine;
        const perWgp = CHIP.cusPerWgp;
        if (saCount === 2 && wgps % 2 === 0) {
          const saGap = 8, saW = (cuW - saGap) / 2, pad = 3;
          const wgpsPerSa = wgps / 2, cols = Math.ceil(wgpsPerSa / 2), rows = Math.ceil(wgpsPerSa / cols);
          const colGap = 4, rowGap = 4, cuGap = 2;
          const innerW = saW - pad * 2, innerH = cuH - pad * 2;
          const wgpW = (innerW - (cols - 1) * colGap) / cols;
          const cellW = (wgpW - (perWgp - 1) * cuGap) / perWgp;
          const cellH = (innerH - (rows - 1) * rowGap) / rows;
          for (let sa = 0; sa < 2; sa++) {
            const sx = cuX + sa * (saW + saGap);
            for (let w = 0; w < wgpsPerSa; w++) {
              const r = Math.floor(w / cols), c = w % cols;
              for (let u = 0; u < perWgp; u++) {
                unit(
                  sx + pad + c * (wgpW + colGap) + u * (cellW + cuGap),
                  cuY + pad + r * (cellH + rowGap),
                  cellW, cellH, "cu", n, null, null, cuGrp
                );
              }
            }
            E("rect", { x: sx, y: cuY, width: saW, height: cuH, rx: 3, class: "saBox" }, L.tex);
          }
        } else {
          const pad = saCount === 1 ? 3 : 0;
          const cols = Math.min(4, wgps), rows = Math.ceil(wgps / cols);
          const colGap = 5, rowGap = 5, cuGap = 2;
          const innerW = cuW - pad * 2, innerH = cuH - pad * 2;
          const wgpW = (innerW - (cols - 1) * colGap) / cols;
          const cellW = (wgpW - (perWgp - 1) * cuGap) / perWgp;
          const cellH = (innerH - (rows - 1) * rowGap) / rows;
          for (let w = 0; w < wgps; w++) {
            const r = Math.floor(w / cols), c = w % cols;
            for (let u = 0; u < perWgp; u++) {
              unit(
                cuX + pad + c * (wgpW + colGap) + u * (cellW + cuGap),
                cuY + pad + r * (cellH + rowGap),
                cellW, cellH, "cu", n, null, null, cuGrp
              );
            }
          }
          if (saCount === 1) E("rect", { x: cuX, y: cuY, width: cuW, height: cuH, rx: 3, class: "saBox" }, L.tex);
        }
        E("rect", { x: cuX - 1, y: cuY - 1, width: cuW + 2, height: cuH + 2, rx: 3, class: "uf" }, cuGrp);
        E("rect", { x: cuX, y: cuY, width: cuW, height: cuH, fill: "url(#cuTex)" }, L.tex);
        addGlow(cuX, cuY, cuW, cuH, "cu", n);

        cx = ix;
        for (const [k, w, l] of [["ta", 40, "TA"], ["tcp", 52, "TCP L0"], ["gl1cc", 52, "GL1 L1"], ["gl1xcc", 46, "GL1X"], ["utcl1", 30, "TLB"]]) {
          unit(cx, y + 135, w, 20, k, n, l);
          cx += w + 6;
        }
        unit(ix, y + 160, 244, 15, "sx", n, "SX shader export");

        const rbs = DERIVED.rbsPerEngine, rbGap = 6, rbW = (244 - (rbs - 1) * rbGap) / rbs;
        for (const [k, ry, label] of [["cb", y + 179, "CB colour"], ["db", y + 194, "DB depth"]]) {
          const grp = E("g", { class: "ug", "data-k": k, "data-se": n, tabindex: 0 }, L.blocks);
          E("rect", { x: ix, y: ry, width: 244, height: 13.5, rx: 2, class: "hit" }, grp);
          for (let i = 0; i < rbs; i++) {
            unit(ix + i * (rbW + rbGap), ry, rbW, 13.5, k, n, i === 0 ? label : null, null, grp);
          }
          E("rect", { x: ix - 1, y: ry - 1, width: 246, height: 15.5, rx: 2.5, class: "uf" }, grp);
        }
      }

      for (let n = 0; n < CHIP.shaderEngines; n++) {
        const col = n % 2, row = Math.floor(n / 2);
        shaderEngine(n, DX + 98 + col * 272, DY + 16 + row * 266);
      }

      // Center spine
      {
        const y = DY + 238;
        let x = DX + 98;
        for (const [k, w, l1] of [
          ["ge", 122, "GE geometry"],
          ["ea", 224, `L2 cache, ${DERIVED.l2CacheMB} MB & fabric`],
          ["utcl2", 80, "L2 TLB"],
          ["ea_link", 82, "Memory link"],
        ]) {
          unit(x, y, w, 36, k, null, l1);
          addGlow(x, y, w, 36, k, null);
          x += w + 8;
        }
      }

      // Outer edges: memory controllers + Infinity Cache (hatched when service absent; lit by estimate when active)
      {
        const mcPerSide = Math.ceil(CHIP.memoryControllers / 2);
        const icPerSide = Math.ceil(CHIP.infinityCacheSections / 2);
        for (let side = 0; side < 2; side++) {
          const x = side === 0 ? DX + 16 : DX + 642;
          const mcBase = side * mcPerSide;
          for (let i = 0; i < mcPerSide && mcBase + i < CHIP.memoryControllers; i++) {
            const y = i === 0 ? DY + 16 : DY + 400;
            unit(x, y, 70, 96, "mc", null, "Memory", "ctrl " + (mcBase + i));
            addGlow(x, y, 70, 96, "mc", null);
          }
          for (let i = 0; i < icPerSide && side * icPerSide + i < CHIP.infinityCacheSections; i++) {
            const y = i === 0 ? DY + 120 : DY + 282;
            const el = E("rect", { x, y, width: 70, height: 110, rx: 2, class: "nm", "data-k": "mall", tabindex: 0 }, L.blocks);
            addGlow(x, y, 70, 110, "mall", null);
            const tag = txt(x + 35, y + 16, "", { class: "ul est-tag in-lbl", "text-anchor": "middle" });
            const l1 = txt(x + 35, y + 53, "Infinity", { class: "ul nmL in-lbl", "text-anchor": "middle" });
            const l2 = txt(x + 35, y + 66.5, "Cache", { class: "ul ul2 nmL in-lbl", "text-anchor": "middle" });
            const val = txt(x + 35, y + 84, "", { class: "ul in-lbl", "text-anchor": "middle" });
            const lb = txt(x + 35, y + 98, "", { class: "ul ul2 in-lbl", "text-anchor": "middle" });
            mallCells.push({ el, tag, l1, l2, val, lb, baseY: y });
          }
        }
      }

      // Bottom strip: PCIe (hatched when service absent; shader traffic when active), command processors, copy and video engines
      {
        const y = DY + 506;
        let x = DX + 16;
        const pcieRect = E("rect", { x, y, width: 80, height: 44, rx: 2, class: "nm", "data-k": "pcie", tabindex: 0 }, L.blocks);
        addGlow(x, y, 80, 44, "pcie", null);
        const pcieL1 = txt(x + 40, y + 20, `PCIe ${CHIP.pcieGen}.0`, { class: "ul nmL in-lbl", "text-anchor": "middle" });
        const pcieL2 = txt(x + 40, y + 33.5, `x${CHIP.pcieLanes} link`, { class: "ul ul2 nmL in-lbl", "text-anchor": "middle" });
        pcieCell = {
          el: pcieRect,
          l1: pcieL1,
          l2: pcieL2,
          defaultL1: `PCIe ${CHIP.pcieGen}.0`,
          defaultL2: `x${CHIP.pcieLanes} link`,
        };
        x += 86;
        for (const [k, w, l1, l2] of [
          ["cpf", 52, "CPF", "fetch"],
          ["cpg", 92, "CPG", "graphics"],
          ["cpc", 56, "CPC", "compute"],
          ["mec1", 46, "MEC1", "queue 1"],
          ["mec2", 46, "MEC2", "queue 2"],
          ["cp_coh", 52, "SYNC", "CP sync"],
          ["rlc", 48, "RLC", "run list"],
          ["sdma0", 48, "SDMA0", "copy 0"],
          ["sdma1", 48, "SDMA1", "copy 1"],
          ["vcn", 68, "VCN", "video"],
        ]) {
          unit(x, y, w, 44, k, null, l1, l2);
          addGlow(x, y, w, 44, k, null);
          x += w + 6;
        }
      }

      R.rest = txt(
        DX + DW / 2, 688,
        "Resting: card is idle — die registers paused (memory & video still read from telemetry)",
        { class: "rest", "text-anchor": "middle", hidden: "" }
      );
      txt(
        DX + DW / 2, 724,
        "Compact view: hover or Tab any block for its name, value, and scope",
        { class: "compact-hint", "text-anchor": "middle" }
      );

      // GDDR6 chips + bus traces
      function bus(x0, y0, bx, y1, x1) {
        const dir = Math.sign(x1 - x0);
        const turn = Math.sign(y1 - y0) || 1;
        for (const o of [-4.5, -1.5, 1.5, 4.5]) {
          traces.push(E("path", {
            d: `M${x0} ${y0 + o}H${bx - dir * turn * o}V${y1 + o}H${x1}`,
            fill: "none", "stroke-width": 1.4,
          }, L.board));
        }
      }
      {
        const perSide = Math.ceil(CHIP.vramChips / 2);
        for (let i = 0; i < CHIP.vramChips; i++) {
          const left = i < perSide, row = i % perSide;
          const x = left ? 226 : 1244, y = 76 + row * 160;
          E("rect", { x, y, width: 130, height: 110, rx: 4, class: "chip-pkg" }, L.board);
          unit(x + 10, y + 10, 110, 90, "gddr", null, CHIP.vramType, `${CHIP.vramChipGB} GB`);
          E("circle", { cx: x + 6, cy: y + 6, r: 2, fill: "var(--silk2)" }, L.board);
          const mcY = (row < 2 ? DY + 16 : DY + 400) + (row % 2 ? 68 : 28);
          const edge = left ? DX + 16 : DX + 712;
          bus(edge, mcY, left ? (row % 2 ? 376 : 392) : (row % 2 ? 1224 : 1208), y + 55, left ? 356 : 1244);
        }
      }

      // Peripheral power, fans, clocks, VRAM, limits
      function stage(x, y, title, coils) {
        txt(x, y, title, { class: "hd" });
        for (let i = 0; i < coils; i++) {
          E("rect", {
            x: x + i * 26, y: y + 10, width: 20, height: 20, rx: 3,
            fill: "var(--part-fill)", stroke: "var(--part-stroke)",
          }, L.board);
        }
        return [txt(x, y + 58, "—", { class: "big" }), txt(x, y + 78, "", { class: "t" })];
      }
      R.vgfx = stage(30, 90, "Core supply", 6);
      R.vsoc = stage(30, 226, "SoC supply", 2);
      txt(30, 362, "Fans", { class: "hd" });
      R.rotor = E("g", { transform: "translate(54 400)" }, L.board);
      for (let i = 0; i < 7; i++) {
        E("path", {
          d: "M0 0C6 -10 16 -14 22 -10C14 -8 8 -4 0 0Z",
          fill: "var(--fan-blade)",
          transform: `rotate(${i * 360 / 7})`,
        }, R.rotor);
      }
      E("circle", { cx: 54, cy: 400, r: 25, fill: "none", stroke: "var(--fan-ring)" }, L.board);
      R.fan = txt(90, 408, "—", { class: "big" });
      txt(30, 470, "Clocks", { class: "hd" });
      R.clk = [0, 1, 2].map((i) => txt(30, 494 + i * 24, "", { class: "t" }));

      txt(1404, 90, "Power in", { class: "hd" });
      for (let i = 0; i < CHIP.powerConnectors; i++) {
        E("rect", {
          x: 1404 + i * 62, y: 100, width: 54, height: 20, rx: 3,
          fill: "var(--part-fill)", stroke: "var(--part-stroke)",
        }, L.board);
        for (let p = 0; p < 4; p++) {
          E("rect", { x: 1410 + i * 62 + p * 11.5, y: 106, width: 7, height: 8, fill: "var(--gold)" }, L.board);
        }
      }
      R.power = txt(1404, 148, "—", { class: "big" });
      txt(1404, 168, "as the card reports it", { class: "t2" });
      R.vmem = stage(1404, 226, "Memory supply", 3);
      txt(1404, 362, "VRAM in use", { class: "hd" });
      E("rect", { x: 1404, y: 372, width: 166, height: 8, rx: 2, fill: "var(--track-bg)" }, L.board);
      R.vramBar = E("rect", { x: 1404, y: 372, width: 0, height: 8, rx: 2, fill: "var(--silk)" }, L.board);
      R.vram = txt(1404, 402, "—", { class: "t" });
      txt(1404, 446, "Memory chips", { class: "hd" });
      R.memT = txt(1404, 472, "—", { class: "big" });
      txt(1404, 520, "Limits", { class: "hd" });
      R.thr = [txt(1404, 542, "", { class: "t" }), txt(1404, 562, "", { class: "t" })];

      // Bottom band: top programs, PCIe fingers, scale legend, honest limits notes
      txt(30, 752, "Using the card now", { class: "hd" });
      for (const [x, s] of [[254, "graphics"], [328, "compute"], [388, "copy"], [472, "VRAM"]]) {
        txt(x, 752, s, { class: "hd", "text-anchor": "end" });
      }
      R.progs = [0, 1, 2].map((i) => [
        txt(30, 778 + i * 24, "", { class: "t" }),
        ...[254, 328, 388, 472].map((x) => txt(x, 778 + i * 24, "", { class: "t", "text-anchor": "end" })),
      ]);

      for (let i = 0; i < 40; i++) {
        if (i !== 6) E("rect", { x: 560 + i * 12, y: 862, width: 8, height: 38, class: "fin" }, L.board);
      }
      for (const o of [-6, -2, 2, 6]) {
        E("path", {
          d: `M${DX + 56 + o} ${DY + 550}V${818 - o}H${608 + o}V862`,
          fill: "none", stroke: "var(--pcie-trace)", "stroke-width": 1.2, "stroke-dasharray": "3 3",
        }, L.board);
      }
      R.pcie = txt(800, 846, "", { class: "t pcie-line", "text-anchor": "middle" });
      R.pcieSub = txt(800, 855, "", { class: "t2 pcie-sub", "text-anchor": "middle" });
      E("rect", { x: 1080, y: 742, width: 292, height: 10, rx: 2, fill: "url(#rampG)", class: "ramp-bar" }, L.board);
      txt(1080, 768, "idle", { class: "t2" });
      txt(1226, 768, "share of time busy", { class: "t2", "text-anchor": "middle" });
      txt(1372, 768, "100 %", { class: "t2", "text-anchor": "end" });
      E("rect", { x: 1404, y: 740, width: 22, height: 14, class: "nm" }, L.board);
      txt(1434, 751, "drawn, not measured", { class: "t2" });
      R.noteLines = [
        `The ${DERIVED.cusPerEngine} compute units in a shader engine light together: the card reports`,
        "activity per engine, not per unit. Matrix (WMMA) work cannot be told apart",
        NOTE_LAST[currentTheme],
      ].map((s, i) => txt(1080, 800 + i * 19, s, { class: "t note-line" }));

      syncRampGradient();
      syncGlowLayers();
    }

    function updateGlows(s) {
      if (currentTheme === "dark") {
        for (let i = 0; i < glows.length; i++) {
          const g = glows[i];
          const v = valueOf(s, g.k, g.n);
          let midOp = 0, hotOp = 0;
          if (v != null && v > 8) {
            const f = v / 100;
            const strength = Math.pow(f, 1.75) * 0.88;
            const hotMix = Math.max(0, Math.min(1, (v - 52) / 30));
            midOp = Math.round(strength * (1 - hotMix) * 100) / 100;
            hotOp = Math.round(strength * hotMix * 100) / 100;
          }
          if (midOp !== g.lastMid) { g.midEl.setAttribute("opacity", midOp); g.lastMid = midOp; }
          if (hotOp !== g.lastHot) { g.hotEl.setAttribute("opacity", hotOp); g.lastHot = hotOp; }
        }
        return;
      }
      for (let i = 0; i < glows.length; i++) {
        const g = glows[i];
        const v = valueOf(s, g.k, g.n);
        let midOp = 0, hotOp = 0;
        if (v != null && v > 28) {
          const f = (v - 28) / 72;
          const strength = Math.pow(f, 1.15) * 0.74;
          const hotMix = Math.max(0, Math.min(1, (v - 58) / 28));
          midOp = Math.round(strength * (1 - hotMix) * 100) / 100;
          hotOp = Math.round(strength * hotMix * 100) / 100;
        }
        if (midOp !== g.lastHaloMid) { g.lightHaloMidEl.setAttribute("opacity", midOp); g.lastHaloMid = midOp; }
        if (hotOp !== g.lastHaloHot) { g.lightHaloHotEl.setAttribute("opacity", hotOp); g.lastHaloHot = hotOp; }
      }
    }

    function syncFanLoop() {
      const shouldSpin = !reducedMotion && !paused && rpm >= 30;
      if (!shouldSpin) {
        if (rafId != null && typeof global.cancelAnimationFrame === "function") {
          global.cancelAnimationFrame(rafId);
        }
        rafId = null;
        return;
      }
      if (rafId != null || typeof global.requestAnimationFrame !== "function") return;
      let prev = 0;
      const stepFan = (now) => {
        rafCount++;
        if (reducedMotion || paused || rpm < 30) { rafId = null; return; }
        if (prev) spin = (spin + rpm * 6 * (now - prev) / 1000 / 20) % 360;
        prev = now;
        if (R.rotor) R.rotor.setAttribute("transform", `translate(54 400) rotate(${spin.toFixed(1)})`);
        rafId = global.requestAnimationFrame(stepFan);
      };
      rafId = global.requestAnimationFrame(stepFan);
    }

    function render(s, reduced) {
      lastScene = s;
      drawCount++;
      reducedMotion = !!reduced;
      rpm = Number.isFinite(s.st.fan) ? s.st.fan : 0;

      for (let i = 0; i < cells.length; i++) {
        const c = cells[i];
        const v = valueOf(s, c.k, c.n);
        const key = v == null ? -1 : Math.max(0, Math.min(100, Math.round(v)));
        if (key !== c.lastKey) {
          c.lastKey = key;
          c.el.style.fill = key < 0 ? "var(--off-fill)" : activeRamp.css[key];
          c.el.classList.toggle("off", key < 0);
          const ink = textInk(key < 0 ? null : key);
          for (let j = 0; j < c.lab.length; j++) c.lab[j].style.fill = ink;
        }
      }

      // Dynamic Infinity Cache blocks (ESTIMATE when counter service streams L2->fabric, else unmeasured hatch).
      for (let i = 0; i < mallCells.length; i++) {
        const m = mallCells[i];
        if (!s.ic) {
          m.el.setAttribute("class", "nm");
          m.el.style.fill = "";
          m.tag.textContent = "";
          m.l1.setAttribute("y", m.baseY + 53);
          m.l2.setAttribute("y", m.baseY + 66.5);
          m.l1.setAttribute("class", "ul nmL in-lbl");
          m.l2.setAttribute("class", "ul ul2 nmL in-lbl");
          m.l1.style.fill = "";
          m.l2.style.fill = "";
          m.val.textContent = "";
          m.lb.textContent = "";
        } else if (s.ic.status === "estimate" && Number.isFinite(s.ic.hit_est_pct)) {
          const key = Math.max(0, Math.min(100, Math.round(s.ic.hit_est_pct)));
          const ink = textInk(key);
          m.el.setAttribute("class", "u est-block");
          m.el.style.fill = activeRamp.css[key];
          m.tag.textContent = "ESTIMATE";
          m.l1.setAttribute("y", m.baseY + 42);
          m.l2.setAttribute("y", m.baseY + 55);
          m.l1.setAttribute("class", "ul in-lbl");
          m.l2.setAttribute("class", "ul ul2 in-lbl");
          m.val.textContent = `~${Math.round(s.ic.hit_est_pct)} %`;
          m.lb.textContent = Number.isFinite(s.ic.lower_bound_pct)
            ? `≥${Math.round(s.ic.lower_bound_pct)} %`
            : "";
          for (const tEl of [m.tag, m.l1, m.l2, m.val, m.lb]) tEl.style.fill = ink;
        } else {
          const ink = textInk(null);
          m.el.setAttribute("class", "u off est-block");
          m.el.style.fill = "var(--off-fill)";
          m.tag.textContent = "ESTIMATE";
          m.l1.setAttribute("y", m.baseY + 44);
          m.l2.setAttribute("y", m.baseY + 57);
          m.l1.setAttribute("class", "ul in-lbl");
          m.l2.setAttribute("class", "ul ul2 in-lbl");
          m.val.textContent = s.ic.status === "too_little_traffic" ? "low traffic" : "no tel.";
          m.lb.textContent = `${fmtGbps(s.ic.l2_out_gbps)} GB/s`;
          for (const tEl of [m.tag, m.l1, m.l2, m.val, m.lb]) tEl.style.fill = ink;
        }
      }

      // Dynamic PCIe die block (measured shader traffic when counter service streams PCIe, else unmeasured hatch).
      if (pcieCell) {
        const pciePct = pcieBusyPct(s);
        if (pciePct == null) {
          pcieCell.el.setAttribute("class", "nm");
          pcieCell.el.style.fill = "";
          pcieCell.l1.textContent = pcieCell.defaultL1;
          pcieCell.l2.textContent = pcieCell.defaultL2;
          pcieCell.l1.setAttribute("class", "ul nmL in-lbl");
          pcieCell.l2.setAttribute("class", "ul ul2 nmL in-lbl");
          pcieCell.l1.style.fill = "";
          pcieCell.l2.style.fill = "";
        } else {
          const key = Math.max(0, Math.min(100, Math.round(pciePct)));
          const ink = textInk(key);
          const totalGbps = Math.max(0, s.pcie_rx) + Math.max(0, s.pcie_tx);
          pcieCell.el.setAttribute("class", "u");
          pcieCell.el.style.fill = activeRamp.css[key];
          pcieCell.l1.textContent = "PCIe shader";
          pcieCell.l2.textContent = `${fmtGbps(totalGbps)} GB/s`;
          pcieCell.l1.setAttribute("class", "ul in-lbl");
          pcieCell.l2.setAttribute("class", "ul ul2 in-lbl");
          pcieCell.l1.style.fill = ink;
          pcieCell.l2.style.fill = ink;
        }
      }

      if (glowOn) updateGlows(s);

      const umc = Math.max(0, Math.min(100, Math.round(s.top.umc || 0)));
      if (umc !== lastTraceUmc) {
        lastTraceUmc = umc;
        const stroke = traceRamp(umc);
        const op = currentTheme === "light"
          ? (0.65 + 0.35 * umc / 100).toFixed(2)
          : (0.3 + 0.7 * umc / 100).toFixed(2);
        for (let i = 0; i < traces.length; i++) {
          traces[i].style.stroke = stroke;
          traces[i].style.opacity = op;
        }
      }
      const edgeCol = s.top.gui == null ? "var(--off-stroke)" : traceRamp(s.top.gui);
      if (dieEdge && edgeCol !== lastDieEdge) {
        lastDieEdge = edgeCol;
        dieEdge.style.stroke = edgeCol;
      }

      if (R.rest) {
        if (s.live) {
          R.rest.setAttribute("hidden", "");
          R.rest.hidden = true;
        } else {
          if (typeof R.rest.removeAttribute === "function") R.rest.removeAttribute("hidden");
          R.rest.hidden = false;
          R.rest.textContent = s.mode === "off"
            ? "Register polling is off — die registers paused (memory & video still read from telemetry)"
            : "Resting: card is idle — die registers paused (memory & video still read from telemetry)";
        }
      }

      for (let n = 0; n < cfg.chip.shaderEngines; n++) {
        if (R["se" + n]) R["se" + n].textContent = pctText(s.se[n] ? s.se[n].spi : null);
      }

      const st = s.st;
      const r = Math.round;
      if (R.temps) {
        const hot = st.hot != null ? `${r(st.hot)} °C` : "N/A";
        const edge = st.edge != null ? `${r(st.edge)} °C` : "N/A";
        R.temps.textContent = `Hotspot ${hot}, edge ${edge}`;
      }
      for (const [k, t] of [["vgfx", st.vrgfx], ["vsoc", st.vrsoc], ["vmem", st.vrmem]]) {
        if (!R[k]) continue;
        R[k][0].textContent = st[k] != null ? (st[k] / 1000).toFixed(3) + " V" : "N/A";
        R[k][1].textContent = t != null ? `${r(t)} °C at the power stage` : "VR temp N/A";
      }
      if (R.fan) {
        R.fan.textContent = st.fan == null
          ? "N/A"
          : st.fan < 30
            ? "stopped"
            : `${r(st.fan / 10) * 10} rpm`;
      }
      if (R.clk) {
        [["Core", st.gfxclk], ["SoC", st.socclk], ["Memory", st.uclk]].forEach(([label, val], i) => {
          R.clk[i].textContent = val != null ? `${label} ${r(val)} MHz` : `${label} N/A`;
        });
      }
      if (R.power) R.power.textContent = st.power != null ? `${r(st.power)} W` : "N/A";
      if (R.vramBar && R.vram) {
        if (st.vram != null && st.vramTotal != null && st.vramTotal > 0) {
          const frac = Math.max(0, Math.min(1, st.vram / st.vramTotal));
          R.vramBar.setAttribute("width", (166 * frac).toFixed(1));
          R.vram.textContent = `${st.vram.toFixed(1)} of ${st.vramTotal.toFixed(1)} GiB`;
        } else {
          R.vramBar.setAttribute("width", "0");
          R.vram.textContent = "VRAM N/A";
        }
      }
      if (R.memT) R.memT.textContent = st.mem != null ? `${r(st.mem)} °C` : "N/A";
      if (R.thr) {
        const hasThr = st.throttle && st.throttle.length > 0;
        R.thr[0].textContent = hasThr ? "Slowed down by:" : "Not being slowed down";
        R.thr[1].textContent = hasThr ? st.throttle.join(", ") : "";
        for (const tEl of R.thr) tEl.style.fill = hasThr ? "var(--alert)" : "";
      }
      if (R.pcie) {
        if (s.pcie_rx != null && s.pcie_tx != null) {
          R.pcie.setAttribute("y", 838);
          R.pcie.textContent = `PCIe ${cfg.chip.pcieGen}.0 · ${st.pcie} · RD ${fmtGbps(s.pcie_rx)} / WR ${fmtGbps(s.pcie_tx)} GB/s`;
          if (R.pcieSub) R.pcieSub.textContent = "shader traffic only (copy engines not included)";
        } else {
          R.pcie.setAttribute("y", 846);
          R.pcie.textContent = `PCIe ${cfg.chip.pcieGen}.0 capable · link ${st.pcie} · traffic not measured`;
          if (R.pcieSub) R.pcieSub.textContent = "";
        }
      }
      if (R.progs) {
        R.progs.forEach((row, i) => {
          const p = s.progs[i];
          if (!p) {
            row.forEach((cell, j) => {
              cell.textContent = i === 0 && j === 0 && s.progs.length === 0 ? "No readable GPU programs" : "";
            });
            return;
          }
          row[0].textContent = p[0].length > 22 ? p[0].slice(0, 21) + "…" : p[0];
          row[1].textContent = p[1] == null ? "–" : `${p[1]} %`;
          row[2].textContent = p[2] == null ? "–" : `${p[2]} %`;
          row[3].textContent = p[3] == null ? "–" : `${p[3]} %`;
          row[4].textContent = p[4] >= 0.1
            ? `${p[4].toFixed(1)} GiB`
            : `${Math.round(p[4] * 1024)} MiB`;
        });
      }
      syncFanLoop();
      if (hoveredEl) refreshTooltip(hoveredEl);
    }

    function setTheme(theme) {
      currentTheme = theme === "light" ? "light" : "dark";
      activeRamp = RAMPS[currentTheme];
      syncRampGradient();
      if (R.noteLines && R.noteLines[2]) R.noteLines[2].textContent = NOTE_LAST[currentTheme];
      syncGlowLayers();
      for (let i = 0; i < cells.length; i++) cells[i].lastKey = -2;
      for (let i = 0; i < glows.length; i++) {
        glows[i].lastMid = -1;
        glows[i].lastHot = -1;
        glows[i].lastHaloMid = -1;
        glows[i].lastHaloHot = -1;
      }
      lastTraceUmc = -1;
      lastDieEdge = null;
      if (lastScene) render(lastScene, reducedMotion);
    }

    function setGlow(on) {
      glowOn = !!on;
      syncGlowLayers();
      if (glowOn && lastScene) updateGlows(lastScene);
    }

    function setPaused(p) {
      paused = !!p;
      syncFanLoop();
    }

    function applyLayout(chipLayout, appInfo, telemetry) {
      const next = buildChipConfig(chipLayout, appInfo, telemetry);
      const sig = layoutSignature(next);
      if (sig !== currentSig) {
        buildSvg(next);
        if (lastScene) render(lastScene, reducedMotion);
      }
    }

    buildSvg(cfg);
    wireTooltipEvents();

    return {
      render,
      setTheme,
      setGlow,
      setPaused,
      applyLayout,
      getChipConfig: () => cfg,
      getTheme: () => currentTheme,
      isGlowOn: () => glowOn,
      getRafCount: () => rafCount,
      getDrawCount: () => drawCount,
      getNoteLast: () => (R.noteLines && R.noteLines[2] ? R.noteLines[2].textContent : ""),
      unitInfo: (k, n) => (lastScene ? unitInfo(lastScene, k, n) : null),
    };
  }

  global.GpuDiagram = {
    TOP_KEYS,
    SE_KEYS,
    NOTE_LAST,
    RAMPS,
    buildChipConfig,
    frameToScene,
    createDiagram,
  };
})(typeof window !== "undefined" ? window : globalThis);
