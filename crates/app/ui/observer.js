"use strict";

/* Observer tiles, hardware-unit bars, 60-second sparklines, SE0-SE3 grid,
   and Using-the-card-now programs table, adapted from home-server-dashboard. */
(function initObserverModule(global) {
  const OBS_UNIT_COLUMNS = [
    {
      title: "Command & Scheduling",
      items: [
        { key: "gui", label: "GPU Pipeline (GUI)", src: "mmr" },
        { key: "cpg", label: "Graphics CP (CPG)", src: "mmr" },
        { key: "cpc", label: "Async Compute (CPC)", src: "mmr" },
        { key: "mec1", label: "Compute MEC1", src: "mmr" },
        { key: "mec2", label: "Compute MEC2", src: "mmr" },
        { key: "cpf", label: "Command Fetch (CPF)", src: "mmr" },
        { key: "cp_coh", label: "CP Coherency", src: "mmr" },
        { key: "rlc", label: "RunList Ctrl (RLC)", src: "mmr" },
      ],
    },
    {
      title: "Geometry, Shaders & Raster",
      items: [
        { key: "spi", label: "Shader Input (SPI)", src: "mmr" },
        { key: "sx", label: "Shader Export (SX)", src: "mmr" },
        { key: "ge", label: "Geometry Engine (GE)", src: "mmr" },
        { key: "pa", label: "Prim Assembly (PA)", src: "mmr" },
        { key: "sc", label: "Rasterizer (SC)", src: "mmr" },
        { key: "bci", label: "Interpolator (BCI)", src: "mmr" },
        { key: "db", label: "Depth Block (DB)", src: "mmr" },
        { key: "cb", label: "Color Block (CB)", src: "mmr" },
      ],
    },
    {
      title: "Texture, Cache, Fabric & I/O",
      items: [
        { key: "ta", label: "Texture Addr (TA)", src: "mmr" },
        { key: "tcp", label: "L0 Vector Cache (TCP)", src: "mmr" },
        { key: "ea", label: "L2 Fabric (EA)", src: "mmr" },
        { key: "ea_link", label: "Memory Link (EA Link)", src: "mmr" },
        { key: "utcl2", label: "L2 MMU/TLB (UTCL2)", src: "mmr" },
        { key: "umc", label: "VRAM Ctrl (UMC)", src: "tel" },
        { key: "sdma", label: "System DMA (SDMA)", src: "sdma" },
        { key: "vcn", label: "Media Engine (VCN)", src: "tel" },
      ],
    },
  ];

  const OBS_SE_UNITS = [
    ["spi", "SPI"],
    ["ta", "TA"],
    ["tcp", "TCP"],
    ["gl1cc", "GL1"],
    ["sc", "SC"],
    ["pa", "PA"],
    ["bci", "BCI"],
    ["sx", "SX"],
    ["db", "DB"],
    ["cb", "CB"],
    ["pc", "PC"],
    ["gl1xcc", "GL1X"],
    ["utcl1", "UTCL1"],
  ];

  const OBS_MAX_FRAMES = 600;
  const PROG_TOP = 8;

  function memAmount(bytes) {
    if (!Number.isFinite(bytes) || bytes < 0) return "0 MiB";
    const gib = bytes / (1024 * 1024 * 1024);
    if (gib >= 1) return `${gib.toFixed(1)} GiB`;
    const mib = bytes / (1024 * 1024);
    if (mib >= 1) return `${Math.round(mib)} MiB`;
    return `${Math.round(bytes / 1024)} KiB`;
  }

  function formatObsDuration(ms) {
    const totalSec = Math.max(0, Math.floor(ms / 1000));
    const m = Math.floor(totalSec / 60);
    const s = totalSec % 60;
    return `${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}`;
  }

  function formatObsBytes(bytes) {
    if (!Number.isFinite(bytes) || bytes < 1024) return `${Math.max(0, Math.round(bytes || 0))} B`;
    if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
    return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
  }

  function formatProgramRate(rate) {
    if (!rate || typeof rate !== "object") return "—";
    if (rate.state === "ok" && Number.isFinite(rate.percent)) {
      return `${Math.round(rate.percent)}%`;
    }
    if (rate.state === "pending") return "…";
    return "N/A";
  }

  function obsSparkPath(frames, getValue, hi) {
    if (!frames.length || hi <= 0) return { d: "", peak: null };
    const n = frames.length;
    const step = n > 300 ? Math.ceil(n / 300) : 1;
    const tEnd = frames[n - 1].t;
    const tStart = tEnd - 60000;
    const segments = [];
    let current = [];
    let peak = null;
    for (let i = 0; i < n; i += step) {
      const f = frames[i];
      const v = getValue(f);
      if (!Number.isFinite(v)) {
        if (current.length) { segments.push(current); current = []; }
        continue;
      }
      if (peak === null || v > peak) peak = v;
      const x = Math.max(0, Math.min(300, ((f.t - tStart) / 60000) * 300));
      const y = 62 - (Math.max(0, Math.min(hi, v)) / hi) * 56;
      current.push(`${current.length ? "L" : "M"}${x.toFixed(1)} ${y.toFixed(1)}`);
    }
    if (current.length) segments.push(current);
    const d = segments.map((seg) => (seg.length === 1 ? `${seg[0]} l0.01 0` : seg.join(" "))).join(" ");
    return { d, peak };
  }

  function formatGbps(v) {
    if (!Number.isFinite(v)) return "N/A";
    if (v >= 100) return v.toFixed(0);
    if (v >= 10) return v.toFixed(1);
    return v.toFixed(2);
  }

  function formatAge(ageMs) {
    if (!Number.isFinite(ageMs) || ageMs < 0) return "";
    if (ageMs < 1000) return `${Math.round(ageMs)} ms ago`;
    return `${(ageMs / 1000).toFixed(1)} s ago`;
  }

  const IC_CAVEATS_TEXT = "Estimate only — busy share is not bytes; display, copy engines and video also use memory; compression and write-backs can skew the ratio.";
  const COUNTERS_ENABLE_LABEL = "Enable Infinity Cache & PCIe";

  function renderCounterEnableBar(counters, countersStatus, supported) {
    const bar = document.getElementById("obs-counters-bar");
    const btn = document.getElementById("obs-counters-enable-btn");
    const statusEl = document.getElementById("obs-counters-status");
    if (!bar || !btn || !statusEl) return;

    if (!supported) {
      bar.hidden = true;
      btn.hidden = true;
      btn.disabled = true;
      statusEl.textContent = "";
      statusEl.className = "counters-status";
      return;
    }

    const hasLiveSocket = !!(counters && typeof counters === "object" && counters.state !== "stopped");
    const st = countersStatus && typeof countersStatus === "object" && typeof countersStatus.state === "string"
      ? countersStatus.state
      : "absent";
    const msg = countersStatus && typeof countersStatus.message === "string" ? countersStatus.message : "";

    if (hasLiveSocket || st === "running") {
      bar.hidden = true;
      btn.hidden = true;
      btn.disabled = true;
      statusEl.textContent = "";
      statusEl.className = "counters-status";
      return;
    }

    bar.hidden = false;
    // Rewriting the label every 100 ms frame replaces the node under the pointer, and WebKitGTK then drops the click.
    if (btn.textContent !== COUNTERS_ENABLE_LABEL) btn.textContent = COUNTERS_ENABLE_LABEL;

    if (st === "starting") {
      btn.hidden = true;
      btn.disabled = true;
      statusEl.textContent = "Waiting for password…";
      statusEl.className = "counters-status";
      return;
    }

    btn.hidden = false;
    btn.disabled = false;
    if (st === "cancelled") {
      statusEl.textContent = msg || "Password prompt cancelled.";
      statusEl.className = "counters-status is-warn";
    } else if (st === "denied") {
      statusEl.textContent = msg || "Authentication failed or not authorised.";
      statusEl.className = "counters-status is-bad";
    } else if (st === "failed") {
      statusEl.textContent = msg || "Could not start the counter service.";
      statusEl.className = "counters-status is-bad";
    } else {
      statusEl.textContent = "Asks for your password once; stops 15 minutes after you close the app.";
      statusEl.className = "counters-status";
    }
  }

  function renderCounterTiles(counters) {
    const icBox = document.getElementById("obs-t-ic");
    const icBadge = document.getElementById("obs-ic-badge");
    const icCaveats = document.getElementById("obs-ic-caveats");
    const pcieBox = document.getElementById("obs-t-pcie");
    const pcieBadge = document.getElementById("obs-pcie-badge");
    const pcieScope = document.getElementById("obs-pcie-scope");

    const setCounterTile = (box, value, unit, note, has) => {
      if (!box) return;
      const vEl = box.querySelector(".value");
      const uEl = box.querySelector(".unit");
      const nEl = box.querySelector(".note");
      if (vEl) {
        vEl.textContent = value;
        vEl.classList.toggle("muted-value", !has);
      }
      if (uEl) uEl.textContent = has ? unit : "";
      if (nEl) nEl.textContent = note;
    };

    if (!counters || typeof counters !== "object") {
      setCounterTile(icBox, "Not measured", "", "Root counter service not running.", false);
      if (icBadge) icBadge.hidden = true;
      if (icCaveats) { icCaveats.hidden = true; icCaveats.textContent = ""; }
      setCounterTile(pcieBox, "Not measured", "", "Root counter service not running.", false);
      if (pcieBadge) pcieBadge.hidden = true;
      if (pcieScope) { pcieScope.hidden = true; pcieScope.textContent = ""; }
      return;
    }

    if (counters.state === "conflict") {
      const reason = counters.note ? `Conflict: ${counters.note}` : "Counter conflict detected.";
      setCounterTile(icBox, "Not measured", "", reason, false);
      if (icBadge) icBadge.hidden = true;
      if (icCaveats) { icCaveats.hidden = true; icCaveats.textContent = ""; }
      setCounterTile(pcieBox, "Not measured", "", reason, false);
      if (pcieBadge) pcieBadge.hidden = true;
      if (pcieScope) { pcieScope.hidden = true; pcieScope.textContent = ""; }
      return;
    }

    if (counters.state === "starting") {
      setCounterTile(icBox, "Starting…", "", "Root counter service is starting.", false);
      if (icBadge) icBadge.hidden = true;
      if (icCaveats) { icCaveats.hidden = true; icCaveats.textContent = ""; }
      setCounterTile(pcieBox, "Starting…", "", "Root counter service is starting.", false);
      if (pcieBadge) pcieBadge.hidden = true;
      if (pcieScope) { pcieScope.hidden = true; pcieScope.textContent = ""; }
      return;
    }

    const ic = counters.ic_estimate;
    if (ic && typeof ic === "object") {
      if (icBadge) icBadge.hidden = false;
      const l2Out = formatGbps(ic.l2_out_gbps);
      const l2Rd = formatGbps(ic.l2_rd_gbps);
      const l2Wr = formatGbps(ic.l2_wr_gbps);
      const dramEst = Number.isFinite(ic.dram_est_gbps) ? `${formatGbps(ic.dram_est_gbps)} GB/s` : "N/A";
      const lbTxt = Number.isFinite(ic.lower_bound_pct) ? `${ic.lower_bound_pct.toFixed(1)}%` : "N/A";
      const ageTxt = Number.isFinite(counters.l2_fabric_age_ms) ? ` · ${formatAge(counters.l2_fabric_age_ms)}` : "";

      if (ic.status === "estimate" && Number.isFinite(ic.hit_est_pct)) {
        setCounterTile(
          icBox,
          `~${ic.hit_est_pct.toFixed(1)}`,
          "% hit share",
          `Lower bound ≥ ${lbTxt} · L2→fabric ${l2Out} GB/s (RD ${l2Rd} / WR ${l2Wr}) · DRAM est ${dramEst}${ageTxt}`,
          true
        );
      } else if (ic.status === "too_little_traffic") {
        setCounterTile(
          icBox,
          "Too little traffic",
          "",
          `L2→fabric ${l2Out} GB/s (< 5 GB/s threshold) · DRAM est ${dramEst} · lower bound ≥ ${lbTxt}${ageTxt}`,
          false
        );
      } else {
        setCounterTile(
          icBox,
          "No UMC/UCLK",
          "",
          `L2→fabric ${l2Out} GB/s · waiting for gpu_metrics UMC/UCLK${ageTxt}`,
          false
        );
      }
      if (icCaveats) {
        icCaveats.hidden = false;
        icCaveats.textContent = IC_CAVEATS_TEXT;
      }
    } else {
      setCounterTile(icBox, "Waiting…", "", "Waiting for first multiplexed L2 fabric window.", false);
      if (icBadge) icBadge.hidden = false;
      if (icCaveats) { icCaveats.hidden = true; icCaveats.textContent = ""; }
    }

    if (Number.isFinite(counters.pcie_shader_rd_gbps) && Number.isFinite(counters.pcie_shader_wr_gbps)) {
      if (pcieBadge) pcieBadge.hidden = false;
      const ageTxt = Number.isFinite(counters.pcie_shader_age_ms) ? ` · ${formatAge(counters.pcie_shader_age_ms)}` : "";
      setCounterTile(
        pcieBox,
        `RD ${formatGbps(counters.pcie_shader_rd_gbps)} / WR ${formatGbps(counters.pcie_shader_wr_gbps)}`,
        " GB/s",
        `Shader traffic only (copy engines not included)${ageTxt}`,
        true
      );
      if (pcieScope) {
        pcieScope.hidden = false;
        pcieScope.textContent = "Counts GPU shader reads from and writes to host memory (GC_EA_SE). SDMA copy engines and CPU BAR transfers are not counted.";
      }
    } else {
      if (pcieBadge) pcieBadge.hidden = false;
      setCounterTile(
        pcieBox,
        "Waiting…",
        "",
        "Shader traffic only (copy engines not included) · waiting for multiplexed window.",
        false
      );
      if (pcieScope) { pcieScope.hidden = true; pcieScope.textContent = ""; }
    }
  }

  function createPanels() {
    let obsDom = null;
    let obsData = null;
    let obsFrames = [];
    let obsLastSeq = 0;
    let obsSlot = null;
    let obsError = "";
    let obsBusy = false;
    let obsPaused = false;
    let obsCountersStatus = null;
    let programsOpen = false;
    let lastPrograms = [];

    function resetBuffer() {
      obsData = null;
      obsFrames = [];
      obsLastSeq = 0;
      obsSlot = null;
      obsError = "";
      obsPaused = false;
      obsCountersStatus = null;
      lastPrograms = [];
    }

    function ensureObserverDom() {
      if (obsDom) return obsDom;
      const colsBox = document.getElementById("obs-unit-cols");
      const seGrid = document.getElementById("obs-se-grid");
      if (!colsBox || !seGrid) return null;

      const units = {};
      colsBox.textContent = "";
      for (const col of OBS_UNIT_COLUMNS) {
        const section = document.createElement("div");
        section.className = "obs-col";
        const h3 = document.createElement("h3");
        h3.textContent = col.title;
        section.appendChild(h3);
        for (const item of col.items) {
          const row = document.createElement("div");
          row.className = "obs-urow";
          row.setAttribute("data-obs-unit", item.key);
          const label = document.createElement("span");
          label.className = "obs-ulabel";
          label.textContent = item.label;
          let sub = null;
          if (item.src === "sdma") {
            sub = document.createElement("span");
            sub.className = "obs-usub";
            label.appendChild(sub);
          }
          const val = document.createElement("span");
          val.className = "obs-uval is-muted";
          val.textContent = "—";
          const track = document.createElement("span");
          track.className = "obs-track";
          const fill = document.createElement("i");
          fill.className = "obs-fill is-muted";
          track.appendChild(fill);
          row.appendChild(label);
          row.appendChild(val);
          row.appendChild(track);
          section.appendChild(row);
          units[item.key] = { row, fill, val, sub, src: item.src };
        }
        colsBox.appendChild(section);
      }

      const se = [];
      seGrid.textContent = "";
      for (let i = 0; i < 4; i++) {
        const card = document.createElement("div");
        card.className = "obs-se-card";
        card.setAttribute("data-obs-se", String(i));
        const h3 = document.createElement("h3");
        const title = document.createElement("span");
        title.textContent = `SE ${i}`;
        const summary = document.createElement("span");
        summary.className = "meta";
        summary.textContent = "—";
        h3.appendChild(title);
        h3.appendChild(summary);
        const list = document.createElement("div");
        list.className = "obs-se-list";
        const items = {};
        for (const [key, shortLabel] of OBS_SE_UNITS) {
          const row = document.createElement("div");
          row.className = "obs-se-row";
          row.setAttribute("data-obs-se-unit", key);
          const name = document.createElement("span");
          name.className = "obs-se-name";
          name.textContent = shortLabel;
          const val = document.createElement("span");
          val.className = "obs-se-val is-muted";
          val.textContent = "—";
          const track = document.createElement("span");
          track.className = "obs-track";
          const fill = document.createElement("i");
          fill.className = "obs-fill is-muted";
          track.appendChild(fill);
          row.appendChild(name);
          row.appendChild(val);
          row.appendChild(track);
          list.appendChild(row);
          items[key] = { fill, val };
        }
        card.appendChild(h3);
        card.appendChild(list);
        seGrid.appendChild(card);
        se.push({ card, summary, items });
      }

      const spark = (id) => {
        const svg = document.getElementById(id);
        return svg
          ? {
              svg,
              lineA: svg.querySelector(".obs-line-a"),
              lineB: svg.querySelector(".obs-line-b"),
              foot: document.getElementById(id + "-foot"),
              peak: document.getElementById(id + "-peak"),
            }
          : null;
      };

      obsDom = {
        units,
        se,
        sparks: {
          gui: spark("obs-spark-gui"),
          mem: spark("obs-spark-mem"),
          clk: spark("obs-spark-clk"),
        },
      };
      return obsDom;
    }

    function setObsBar(fill, valEl, pct) {
      if (!Number.isFinite(pct)) {
        fill.style.transform = "scaleX(0)";
        fill.className = "obs-fill is-muted";
        valEl.textContent = "—";
        valEl.classList.add("is-muted");
        return;
      }
      const clamped = Math.max(0, Math.min(100, pct));
      fill.style.transform = `scaleX(${(clamped / 100).toFixed(4)})`;
      fill.className = "obs-fill" + (clamped >= 90 ? " is-high" : clamped >= 70 ? " is-mid" : "");
      valEl.textContent = `${Math.round(clamped)}%`;
      valEl.classList.remove("is-muted");
    }

    function applyObserverPayload(data) {
      if (!data || typeof data !== "object") return false;
      if (data.paused === true) {
        obsPaused = true;
        if (obsData) {
          obsData = {
            ...obsData,
            mode: typeof data.mode === "string" ? data.mode : obsData.mode,
            logging: data.logging || obsData.logging,
            server_time: Number.isFinite(data.server_time) ? data.server_time : obsData.server_time,
          };
        } else {
          obsData = {
            schema_version: 1,
            mode: typeof data.mode === "string" ? data.mode : "auto",
            controllable: true,
            logging: data.logging || { active: false },
            frames: [],
            programs: [],
          };
        }
        return true;
      }
      if (data.schema_version !== 1 || !Array.isArray(data.frames)) return false;
      obsPaused = false;
      if (data.slot && obsSlot && data.slot !== obsSlot) {
        obsFrames = [];
        obsLastSeq = 0;
      }
      if (data.slot) obsSlot = data.slot;
      obsData = data;
      obsCountersStatus = data.counters_status && typeof data.counters_status === "object"
        ? data.counters_status
        : null;
      obsError = "";
      if (Array.isArray(data.programs)) lastPrograms = data.programs;
      for (const frame of data.frames) {
        if (!frame || typeof frame !== "object" || !Number.isFinite(frame.seq)) continue;
        if (frame.seq <= obsLastSeq) continue;
        obsFrames.push(frame);
        obsLastSeq = frame.seq;
      }
      if (obsFrames.length > OBS_MAX_FRAMES) {
        obsFrames.splice(0, obsFrames.length - OBS_MAX_FRAMES);
      }
      return true;
    }

    function renderObserverSparklines(dom) {
      if (!dom || !dom.sparks) return;
      const frames = obsFrames;
      if (dom.sparks.gui) {
        const a = obsSparkPath(frames, (f) => (f.units ? f.units.gui : null), 100);
        const b = obsSparkPath(frames, (f) => (f.units ? f.units.cpc : null), 100);
        dom.sparks.gui.lineA.setAttribute("d", a.d);
        dom.sparks.gui.lineB.setAttribute("d", b.d);
        dom.sparks.gui.peak.textContent = a.peak !== null || b.peak !== null
          ? `Peak GUI ${a.peak !== null ? Math.round(a.peak) + "%" : "—"} · CPC ${b.peak !== null ? Math.round(b.peak) + "%" : "—"}`
          : "No register samples";
      }
      if (dom.sparks.mem) {
        const a = obsSparkPath(frames, (f) => (f.units ? f.units.ea : null), 100);
        const b = obsSparkPath(frames, (f) => (f.telemetry ? f.telemetry.umc_busy_percent : null), 100);
        dom.sparks.mem.lineA.setAttribute("d", a.d);
        dom.sparks.mem.lineB.setAttribute("d", b.d);
        dom.sparks.mem.peak.textContent = a.peak !== null || b.peak !== null
          ? `Peak EA ${a.peak !== null ? Math.round(a.peak) + "%" : "—"} · UMC ${b.peak !== null ? Math.round(b.peak) + "%" : "—"}`
          : "No memory samples";
      }
      if (dom.sparks.clk) {
        let maxClk = 500, maxPow = 50;
        for (const f of frames) {
          if (f.telemetry && Number.isFinite(f.telemetry.gfxclk_mhz) && f.telemetry.gfxclk_mhz > maxClk) {
            maxClk = f.telemetry.gfxclk_mhz;
          }
          if (f.telemetry && Number.isFinite(f.telemetry.reported_power_w) && f.telemetry.reported_power_w > maxPow) {
            maxPow = f.telemetry.reported_power_w;
          }
        }
        const clkHi = Math.ceil(maxClk / 100) * 100;
        const powHi = Math.ceil(maxPow / 25) * 25;
        const a = obsSparkPath(frames, (f) => (f.telemetry ? f.telemetry.gfxclk_mhz : null), clkHi);
        const b = obsSparkPath(frames, (f) => (f.telemetry ? f.telemetry.reported_power_w : null), powHi);
        dom.sparks.clk.lineA.setAttribute("d", a.d);
        dom.sparks.clk.lineB.setAttribute("d", b.d);
        dom.sparks.clk.peak.textContent = a.peak !== null || b.peak !== null
          ? `Peak ${a.peak !== null ? Math.round(a.peak) + " MHz" : "—"} · ${b.peak !== null ? Math.round(b.peak) + " W" : "—"}`
          : "Waiting…";
      }
    }

    function renderObserverLogging(logging, serverTime) {
      const btn = document.getElementById("obs-log-btn");
      const btnLabel = document.getElementById("obs-log-btn-label");
      const meta = document.getElementById("obs-log-meta");
      if (!btn || !btnLabel || !meta) return;
      const active = !!(logging && logging.active);
      btn.classList.toggle("is-recording", active);
      btn.setAttribute("aria-pressed", String(active));
      // Same click-loss guard as the Enable button: only replace the label when it changes.
      const logLabel = active ? "Stop CSV" : "Record CSV";
      if (btnLabel.textContent !== logLabel) btnLabel.textContent = logLabel;
      btn.disabled = obsBusy;
      btn.setAttribute("title", active ? "Stop recording CSV" : "Record 100 ms readings to CSV");

      if (active) {
        const elapsed = Number.isFinite(logging.started_at) && Number.isFinite(serverTime)
          ? formatObsDuration(serverTime - logging.started_at)
          : "00:00";
        meta.textContent = `${elapsed} · ${logging.rows || 0} rows · ${formatObsBytes(logging.bytes || 0)}`;
      } else if (logging && logging.filename) {
        const reason = logging.stopped_reason ? ` (${logging.stopped_reason})` : "";
        meta.textContent = `Saved ${logging.filename} · ${logging.rows || 0} rows · ${formatObsBytes(logging.bytes || 0)}${reason}`;
      } else {
        meta.textContent = "";
      }
    }

    function renderPrograms(programs) {
      const listEl = document.getElementById("obs-prog-list");
      const emptyEl = document.getElementById("obs-prog-empty");
      const metaEl = document.getElementById("obs-prog-meta");
      const toggleEl = document.getElementById("obs-prog-toggle");
      if (!listEl) return;

      const items = Array.isArray(programs) ? programs : [];
      listEl.textContent = "";
      items.forEach((proc, idx) => {
        const li = document.createElement("li");
        li.className = "gv-prow";
        li.hidden = idx >= PROG_TOP && !programsOpen;

        const nameSpan = document.createElement("span");
        nameSpan.className = "gv-pname";
        nameSpan.textContent = proc.name || "?";

        const makeCell = (cls, label, val) => {
          const cell = document.createElement("span");
          cell.className = "gv-cell " + cls;
          const lab = document.createElement("span");
          lab.className = "gv-lab";
          lab.textContent = label + " ";
          const v = document.createElement("span");
          v.className = "gv-v";
          v.textContent = val;
          cell.appendChild(lab);
          cell.appendChild(v);
          return cell;
        };

        li.appendChild(nameSpan);
        li.appendChild(makeCell("gv-ppid", "PID", String(proc.pid ?? "—")));
        li.appendChild(makeCell("gv-pgfx", "Graphics", formatProgramRate(proc.gfx)));
        li.appendChild(makeCell("gv-pcomp", "Compute", formatProgramRate(proc.compute)));
        li.appendChild(makeCell("gv-pmem", "Video memory", memAmount(proc.resident_bytes || 0)));
        listEl.appendChild(li);
      });

      if (emptyEl) emptyEl.hidden = items.length > 0;
      if (metaEl) {
        metaEl.textContent = items.length
          ? `${items.length} ${items.length === 1 ? "program uses" : "programs use"} this card`
          : "";
      }
      if (toggleEl) {
        const many = items.length > PROG_TOP;
        toggleEl.hidden = !many;
        toggleEl.setAttribute("aria-expanded", String(many && programsOpen));
        const toggleLabel = programsOpen ? `Show top ${PROG_TOP} only` : `Show all ${items.length}`;
        if (toggleEl.textContent !== toggleLabel) toggleEl.textContent = toggleLabel;
      }
    }

    function renderObserver(nowMs) {
      const dom = ensureObserverDom();
      const data = obsData;
      const frame = obsFrames.length ? obsFrames[obsFrames.length - 1] : null;
      const mode = data && typeof data.mode === "string" ? data.mode : "auto";
      const recording = !!(data && data.logging && data.logging.active);
      const mmrState = frame
        ? frame.mmr_state
        : (data && data.mmr_supported === false ? "unsupported" : null);

      const pill = document.getElementById("obs-status-pill");
      const pillText = document.getElementById("obs-status-text");
      if (pill && pillText) {
        let cls = "pill";
        let text = "Waiting…";
        if (obsError) {
          cls = "pill is-bad";
          text = "Observer error";
        } else if (obsPaused) {
          cls = recording ? "pill live is-bad" : "pill";
          text = recording ? "Recording · window hidden" : "Paused · window hidden";
        } else if (mmrState === "unsupported") {
          cls = "pill";
          text = `Unsupported · GC ${(data && data.gc_version) || "unknown"}`;
        } else if (mmrState === "error") {
          cls = "pill is-bad";
          text = "Register read error";
        } else if (recording) {
          cls = "pill live is-bad";
          text = mmrState === "active"
            ? "Recording · Sampling"
            : "Recording · Idle, register counters not read";
        } else if (mode === "force_on") {
          cls = "pill live is-warn";
          text = "Always on · Sampling";
        } else if (mode === "off") {
          cls = "pill";
          text = "Off · sysfs only";
        } else if (mmrState === "active") {
          cls = "pill live";
          text = `Sampling · ${(data && data.sample_period_ms) || 100} ms`;
        } else if (mmrState === "idle_gated") {
          cls = "pill";
          text = "Idle · register counters not read";
        }
        pill.className = cls;
        pillText.textContent = text;
      }

      const modeSeg = document.getElementById("obs-mode-seg");
      if (modeSeg) {
        modeSeg.querySelectorAll("button").forEach((button) => {
          button.setAttribute("aria-pressed", String(button.dataset.obsMode === mode));
          button.disabled = obsBusy;
        });
      }

      renderObserverLogging(data ? data.logging : null, data && data.server_time ? data.server_time : nowMs);

      const banner = document.getElementById("obs-banner");
      if (banner) {
        let msg = "";
        if (obsError) msg = obsError;
        else if (mmrState === "error" && frame && frame.mmr_note) msg = frame.mmr_note;
        else if (mmrState === "unsupported") {
          msg = `N/A — ${(frame && frame.mmr_note) || `GFX12 (GC 12.x) only; this card is GC ${(data && data.gc_version) || "unknown"}`}`;
        } else if (mode === "force_on") {
          msg = "Always-on register polling wakes GFXOFF while the window is visible. Auto-reverts to Auto after 15 minutes with no viewer.";
        }
        banner.hidden = !msg;
        banner.textContent = msg;
      }

      const matrixNote = document.getElementById("obs-matrix-note");
      if (matrixNote && data && typeof data.matrix_note === "string" && data.matrix_note) {
        matrixNote.textContent = data.matrix_note;
      }

      const tel = frame ? frame.telemetry : null;
      const setTile = (id, value, unit, note, has = true) => {
        const box = document.getElementById(id);
        if (!box) return;
        const vEl = box.querySelector(".value");
        const uEl = box.querySelector(".unit");
        const nEl = box.querySelector(".note");
        if (vEl) {
          vEl.textContent = value;
          vEl.classList.toggle("muted-value", !has);
        }
        if (uEl) uEl.textContent = has ? unit : "";
        if (nEl) nEl.textContent = note;
      };

      if (tel) {
        const hasCore = Number.isFinite(tel.gfxclk_mhz);
        setTile(
          "obs-t-core",
          hasCore ? String(tel.gfxclk_mhz) : "N/A",
          " MHz",
          Number.isFinite(tel.socclk_mhz) ? `SoC ${tel.socclk_mhz} MHz` : "SoC N/A",
          hasCore
        );
        const hasMem = Number.isFinite(tel.uclk_mhz);
        const umcTxt = Number.isFinite(tel.umc_busy_percent) ? `UMC ${tel.umc_busy_percent}%` : "UMC N/A";
        const vcnTxt = Number.isFinite(tel.vcn_busy_percent) ? `VCN ${tel.vcn_busy_percent}%` : "VCN N/A";
        setTile("obs-t-mem", hasMem ? String(tel.uclk_mhz) : "N/A", " MHz", `${umcTxt} · ${vcnTxt}`, hasMem);

        const hasPow = Number.isFinite(tel.reported_power_w);
        setTile("obs-t-power", hasPow ? String(tel.reported_power_w) : "N/A", " W", "As the card reports it", hasPow);

        const hasHot = Number.isFinite(tel.temp_hotspot_c);
        const hasEdge = Number.isFinite(tel.temp_edge_c);
        const mainTemp = hasHot ? tel.temp_hotspot_c : hasEdge ? tel.temp_edge_c : null;
        const tempParts = [];
        if (hasHot && hasEdge) tempParts.push(`Edge ${tel.temp_edge_c} °C`);
        if (Number.isFinite(tel.temp_mem_c)) tempParts.push(`Mem ${tel.temp_mem_c} °C`);
        const vrs = [tel.temp_vrgfx_c, tel.temp_vrsoc_c, tel.temp_vrmem_c].filter(Number.isFinite);
        if (vrs.length) tempParts.push(`VR ${vrs.join("/")}`);
        setTile(
          "obs-t-temp",
          mainTemp !== null ? String(mainTemp) : "N/A",
          " °C",
          (hasHot ? "Hotspot" : hasEdge ? "Edge" : "") + (tempParts.length ? ` · ${tempParts.join(" · ")}` : ""),
          mainTemp !== null
        );

        const hasVgfx = Number.isFinite(tel.voltage_gfx_mv);
        const voltParts = [];
        if (Number.isFinite(tel.voltage_soc_mv)) voltParts.push(`SoC ${tel.voltage_soc_mv} mV`);
        if (Number.isFinite(tel.voltage_mem_mv)) voltParts.push(`Mem ${tel.voltage_mem_mv} mV`);
        if (Number.isFinite(tel.fan_rpm)) voltParts.push(`${tel.fan_rpm} rpm`);
        setTile(
          "obs-t-volt",
          hasVgfx ? String(tel.voltage_gfx_mv) : "N/A",
          " mV",
          voltParts.join(" · ") || "No voltage / fan data",
          hasVgfx
        );

        const hasVram = Number.isFinite(tel.vram_used_bytes) && Number.isFinite(tel.vram_total_bytes) && tel.vram_total_bytes > 0;
        const linkTxt = Number.isFinite(tel.pcie_width) && Number.isFinite(tel.pcie_speed_gts)
          ? `PCIe x${tel.pcie_width} @ ${tel.pcie_speed_gts.toFixed(1)} GT/s`
          : "PCIe link N/A";
        setTile(
          "obs-t-vram",
          hasVram ? memAmount(tel.vram_used_bytes) : "N/A",
          hasVram ? ` / ${memAmount(tel.vram_total_bytes)}` : "",
          linkTxt,
          hasVram
        );

        const throttleBadge = document.getElementById("obs-throttle-badge");
        if (throttleBadge) {
          const names = Array.isArray(tel.throttle_names) ? tel.throttle_names : [];
          const activeThrottle = names.length > 0 || (Number.isFinite(tel.throttle_raw) && tel.throttle_raw !== 0);
          throttleBadge.hidden = !activeThrottle;
          throttleBadge.textContent = names.length
            ? `Throttling: ${names.join(", ")}`
            : activeThrottle
              ? `Throttle 0x${tel.throttle_raw.toString(16)}`
              : "";
        }
      } else {
        setTile("obs-t-core", "—", "", "Waiting…", false);
        setTile("obs-t-mem", "—", "", "Waiting…", false);
        setTile("obs-t-power", "—", "", "As the card reports it", false);
        setTile("obs-t-temp", "—", "", "Waiting…", false);
        setTile("obs-t-volt", "—", "", "Waiting…", false);
        setTile("obs-t-vram", "—", "", "Waiting…", false);
        const throttleBadge = document.getElementById("obs-throttle-badge");
        if (throttleBadge) throttleBadge.hidden = true;
      }

      renderCounterTiles(data ? data.counters : null);
      renderCounterEnableBar(
        data ? data.counters : null,
        obsCountersStatus,
        mmrState !== "unsupported" && (!data || data.mmr_supported !== false)
      );

      const unitsMeta = document.getElementById("obs-units-meta");
      if (unitsMeta) {
        if (mmrState === "active" && frame) {
          unitsMeta.textContent = `100 ms · ${frame.mmr_samples} register samples`;
        } else if (mmrState === "idle_gated") {
          unitsMeta.textContent = "Paused while idle (GFXOFF preserved)";
        } else if (mmrState === "unsupported") {
          unitsMeta.textContent = "Register counters N/A on this card";
        } else {
          unitsMeta.textContent = "100 ms · 50 samples";
        }
      }

      if (dom) {
        const units = frame && frame.units ? frame.units : null;
        for (const [key, ref] of Object.entries(dom.units)) {
          if (ref.src === "tel") {
            const val = tel ? (key === "umc" ? tel.umc_busy_percent : tel.vcn_busy_percent) : null;
            setObsBar(ref.fill, ref.val, val);
          } else if (ref.src === "sdma") {
            const val = units ? units.sdma : null;
            setObsBar(ref.fill, ref.val, val);
            if (ref.sub) {
              ref.sub.textContent = units ? ` (0: ${Math.round(units.sdma0)}% · 1: ${Math.round(units.sdma1)}%)` : "";
            }
          } else {
            setObsBar(ref.fill, ref.val, units ? units[key] : null);
          }
        }

        const seArr = frame && Array.isArray(frame.se) && frame.se.length === 4 ? frame.se : null;
        for (let i = 0; i < 4; i++) {
          const seRef = dom.se[i];
          const seData = seArr ? seArr[i] : null;
          if (seData) {
            const peak = Math.max(seData.spi, seData.ta, seData.tcp, seData.cb, seData.db, seData.sc);
            seRef.summary.textContent = `peak ${Math.round(peak)}%`;
          } else {
            seRef.summary.textContent = "—";
          }
          for (const [key] of OBS_SE_UNITS) {
            const itemRef = seRef.items[key];
            setObsBar(itemRef.fill, itemRef.val, seData ? seData[key] : null);
          }
        }

        renderObserverSparklines(dom);
      }

      renderPrograms(lastPrograms);
    }

    return {
      ensureObserverDom,
      applyObserverPayload,
      renderObserver,
      renderPrograms,
      resetBuffer,
      setError(msg) { obsError = msg || ""; },
      setBusy(b) { obsBusy = !!b; },
      setPaused(p) { obsPaused = !!p; },
      setCountersStatus(st) { obsCountersStatus = st && typeof st === "object" ? st : null; },
      getCountersStatus: () => obsCountersStatus,
      toggleProgramsOpen() { programsOpen = !programsOpen; renderPrograms(lastPrograms); },
      getData: () => obsData,
      getFrames: () => obsFrames,
      getLastSeq: () => obsLastSeq,
      getLatestFrame: () => (obsFrames.length ? obsFrames[obsFrames.length - 1] : null),
      isPaused: () => obsPaused,
      isRecording: () => !!(obsData && obsData.logging && obsData.logging.active),
      getPrograms: () => lastPrograms,
    };
  }

  global.GpuObserverPanels = {
    OBS_UNIT_COLUMNS,
    OBS_SE_UNITS,
    OBS_MAX_FRAMES,
    memAmount,
    formatObsDuration,
    formatObsBytes,
    formatProgramRate,
    obsSparkPath,
    createPanels,
  };
})(typeof window !== "undefined" ? window : globalThis);
