"use strict";

/* Main controller for the GPU Observer desktop page.
   Talks exclusively to the five Tauri commands (or a test-injected invoke stub):
   observer_live, observer_mode, observer_log, app_info, counters_enable. */
(function initApp(global) {
  const POLL_MS = 100;
  const PAUSED_POLL_MS = 500;
  const KEY_THEME = "gpu-observer-theme";
  const KEY_GLOW = "gpu-observer-glow";
  const KEY_VIEW = "gpu-observer-view";

  function safeGet(key) {
    try { return global.localStorage ? global.localStorage.getItem(key) : null; } catch (_) { return null; }
  }
  function safeSet(key, value) {
    try { if (global.localStorage) global.localStorage.setItem(key, String(value)); } catch (_) {}
  }

  function resolveInvoke() {
    if (typeof global.__GPU_OBSERVER_INVOKE__ === "function") return global.__GPU_OBSERVER_INVOKE__;
    if (global.__TAURI__ && global.__TAURI__.core && typeof global.__TAURI__.core.invoke === "function") {
      return (cmd, args) => global.__TAURI__.core.invoke(cmd, args || {});
    }
    if (global.__TAURI_INTERNALS__ && typeof global.__TAURI_INTERNALS__.invoke === "function") {
      return (cmd, args) => global.__TAURI_INTERNALS__.invoke(cmd, args || {});
    }
    return null;
  }

  function createController() {
    const svg = document.getElementById("chip");
    const tip = document.getElementById("tip");
    const diagram = global.GpuDiagram.createDiagram(svg, tip);
    const panels = global.GpuObserverPanels.createPanels();
    panels.ensureObserverDom();

    let invokeFn = resolveInvoke();
    let appInfo = null;
    let pollTimer = null;
    let polling = false;
    let pollReq = 0;
    let reducedStep = 0;
    let busy = false;
    let countersPending = false;

    // Theme: system (default) | light | dark
    const themeMq = typeof global.matchMedia === "function"
      ? global.matchMedia("(prefers-color-scheme: light)")
      : { matches: false, addEventListener() {} };
    const storedTheme = safeGet(KEY_THEME);
    let themeChoice = storedTheme === "light" || storedTheme === "dark" ? storedTheme : "system";

    function effectiveTheme() {
      if (themeChoice === "light" || themeChoice === "dark") return themeChoice;
      return themeMq.matches ? "light" : "dark";
    }

    function applyTheme(nextChoice) {
      if (nextChoice === "system" || nextChoice === "light" || nextChoice === "dark") {
        themeChoice = nextChoice;
        safeSet(KEY_THEME, themeChoice);
      }
      const eff = effectiveTheme();
      document.documentElement.dataset.theme = eff;
      diagram.setTheme(eff);
      const btn = document.getElementById("theme-btn");
      if (btn) {
        const label = themeChoice === "system"
          ? `Theme: System (${eff === "light" ? "Light" : "Dark"})`
          : themeChoice === "light" ? "Theme: Light" : "Theme: Dark";
        btn.textContent = label;
      }
    }

    if (typeof themeMq.addEventListener === "function") {
      themeMq.addEventListener("change", () => {
        if (themeChoice === "system") applyTheme("system");
      });
    }

    // Reduced motion: 1 Hz visual updates, no fan rAF, no CSS transitions; sampling stays 10 Hz.
    const motionMq = typeof global.matchMedia === "function"
      ? global.matchMedia("(prefers-reduced-motion: reduce)")
      : { matches: false, addEventListener() {} };
    let forcedReduced = false;
    function isReducedMotion() { return forcedReduced || !!motionMq.matches; }
    function applyMotion() {
      const reduced = isReducedMotion();
      document.documentElement.dataset.motion = reduced ? "reduced" : "full";
      const tag = document.getElementById("motion-tag");
      if (tag) tag.hidden = !reduced;
      diagram.setPaused(panels.isPaused());
    }
    if (typeof motionMq.addEventListener === "function") {
      motionMq.addEventListener("change", applyMotion);
    }

    // Glow toggle (default on)
    const storedGlow = safeGet(KEY_GLOW);
    let glowOn = storedGlow !== "off";
    function applyGlow(on) {
      glowOn = !!on;
      safeSet(KEY_GLOW, glowOn ? "on" : "off");
      diagram.setGlow(glowOn);
      const btn = document.getElementById("glow-btn");
      if (btn) {
        btn.setAttribute("aria-pressed", String(glowOn));
        btn.textContent = glowOn ? "Glow: On" : "Glow: Off";
      }
    }

    // View selector: diagram | details | both (default both)
    const storedView = safeGet(KEY_VIEW);
    let viewMode = storedView === "diagram" || storedView === "details" ? storedView : "both";
    function applyView(nextView) {
      if (nextView === "diagram" || nextView === "details" || nextView === "both") {
        viewMode = nextView;
        safeSet(KEY_VIEW, viewMode);
      }
      const diagSec = document.getElementById("section-diagram");
      const detSec = document.getElementById("section-details");
      if (diagSec) diagSec.hidden = viewMode === "details";
      if (detSec) detSec.hidden = viewMode === "diagram";
      const seg = document.getElementById("view-seg");
      if (seg) {
        seg.querySelectorAll("button").forEach((b) => {
          b.setAttribute("aria-pressed", String(b.dataset.view === viewMode));
        });
      }
    }

    function updateHeaderMeta() {
      const titleEl = document.getElementById("app-title");
      const metaEl = document.getElementById("app-card-meta");
      const data = panels.getData();
      const model = (data && data.model) || (appInfo && appInfo.model) || null;
      const slot = (data && data.slot) || (appInfo && appInfo.slot) || null;
      const pci = appInfo && appInfo.pci_id ? appInfo.pci_id : null;
      if (titleEl) titleEl.textContent = model ? `GPU Observer · ${model}` : "GPU Observer";
      if (metaEl) {
        const parts = [slot, pci ? `PCI ${pci}` : null].filter(Boolean);
        metaEl.textContent = parts.length ? parts.join(" · ") : "No AMD GPU detected";
      }
    }

    function renderAll(forceDraw) {
      const data = panels.getData();
      const frame = panels.getLatestFrame();
      updateHeaderMeta();

      const mmrSupported = data && typeof data.mmr_supported === "boolean"
        ? data.mmr_supported
        : (appInfo ? appInfo.mmr_supported : true);
      const hasCard = !!(
        (data && (data.slot || data.card)) ||
        (appInfo && (appInfo.slot || appInfo.card)) ||
        frame
      );
      const unsupportedEl = document.getElementById("diagram-unsupported");
      if (unsupportedEl && svg) {
        if (!hasCard && data && !data.paused) {
          svg.hidden = true;
          unsupportedEl.hidden = false;
          unsupportedEl.textContent = "No AMD GPU card found under sysfs. Telemetry and chip diagram are unavailable.";
        } else if (hasCard && mmrSupported === false) {
          svg.hidden = true;
          unsupportedEl.hidden = false;
          const gc = (data && data.gc_version) || (appInfo && appInfo.gc_version) || "unknown";
          unsupportedEl.textContent = `Chip diagram is unavailable for this card (GFX12 / GC 12.x only; this card is GC ${gc}). Telemetry panels remain active below.`;
        } else {
          svg.hidden = false;
          unsupportedEl.hidden = true;
        }
      }

      const layout = (data && data.chip_layout) || (appInfo && appInfo.chip_layout) || null;
      if (layout) diagram.applyLayout(layout, appInfo || data, frame ? frame.telemetry : null);

      const reduced = isReducedMotion();
      if (!forceDraw && reduced && (++reducedStep % 10 !== 0)) {
        return;
      }

      panels.renderObserver(Date.now());
      diagram.setPaused(panels.isPaused());
      if (svg && !svg.hidden) {
        const seCount = diagram.getChipConfig().chip.shaderEngines;
        const scene = global.GpuDiagram.frameToScene(data, frame, appInfo, seCount);
        diagram.render(scene, reduced);
      }
    }

    async function loadAppInfo() {
      if (!invokeFn) return;
      try {
        const info = await invokeFn("app_info", {});
        if (info && typeof info === "object") {
          appInfo = info;
          if (info.chip_layout) diagram.applyLayout(info.chip_layout, info, null);
          updateHeaderMeta();
        }
      } catch (err) {
        panels.setError(err && err.message ? err.message : String(err));
        panels.renderObserver(Date.now());
      }
    }

    async function pollOnce() {
      if (!invokeFn) return null;
      const req = ++pollReq;
      const after = panels.getLastSeq() > 0 ? panels.getLastSeq() : null;
      try {
        const reply = await invokeFn("observer_live", after === null ? {} : { after });
        if (req !== pollReq) return null;
        if (!panels.applyObserverPayload(reply)) {
          panels.setError("Observer response was malformed.");
        }
        renderAll(false);
        return reply;
      } catch (err) {
        if (req !== pollReq) return null;
        panels.setError(err && err.message ? err.message : String(err));
        renderAll(true);
        return null;
      }
    }

    async function pollLoop() {
      if (!polling || !invokeFn || (typeof document !== "undefined" && document.hidden)) {
        stopPolling();
        return;
      }
      const reply = await pollOnce();
      if (!polling) return;
      if (typeof document !== "undefined" && document.hidden) {
        stopPolling();
        return;
      }
      const delay = reply && reply.paused ? PAUSED_POLL_MS : POLL_MS;
      if (typeof global.setTimeout === "function") {
        pollTimer = global.setTimeout(pollLoop, delay);
      }
    }

    function startPolling() {
      if (!invokeFn) return;
      if (typeof document !== "undefined" && document.hidden) return;
      if (polling) return;
      polling = true;
      pollLoop();
    }

    function stopPolling() {
      polling = false;
      pollReq += 1;
      if (pollTimer !== null && typeof global.clearTimeout === "function") {
        global.clearTimeout(pollTimer);
      }
      pollTimer = null;
      diagram.setPaused(true);
    }

    async function setMode(mode) {
      if (busy || !invokeFn) return;
      busy = true;
      panels.setBusy(true);
      panels.setError("");
      renderAll(true);
      try {
        const res = await invokeFn("observer_mode", { mode });
        const cur = panels.getData();
        if (cur && res && typeof res.mode === "string") cur.mode = res.mode;
      } catch (err) {
        panels.setError(err && err.message ? err.message : String(err));
      } finally {
        busy = false;
        panels.setBusy(false);
        renderAll(true);
      }
    }

    async function toggleLog() {
      if (busy || !invokeFn) return;
      const action = panels.isRecording() ? "stop" : "start";
      busy = true;
      panels.setBusy(true);
      panels.setError("");
      renderAll(true);
      try {
        const status = await invokeFn("observer_log", { action });
        const cur = panels.getData();
        if (cur && status && typeof status === "object") cur.logging = status;
      } catch (err) {
        panels.setError(err && err.message ? err.message : String(err));
      } finally {
        busy = false;
        panels.setBusy(false);
        renderAll(true);
      }
    }

    async function enableCounters() {
      if (!invokeFn || countersPending) return null;
      const cur = panels.getData();
      const hasLiveCounters = !!(cur && cur.counters && cur.counters.state !== "stopped");
      const curStatus = panels.getCountersStatus();
      if (hasLiveCounters || (curStatus && (curStatus.state === "starting" || curStatus.state === "running"))) {
        return curStatus;
      }

      countersPending = true;
      pollReq += 1;
      panels.setCountersStatus({ state: "starting", message: null });
      renderAll(true);
      try {
        const status = await invokeFn("counters_enable", {});
        if (status && typeof status === "object" && typeof status.state === "string") {
          panels.setCountersStatus(status);
        }
        return status;
      } catch (err) {
        const failed = {
          state: "failed",
          message: err && err.message ? err.message : String(err),
        };
        panels.setCountersStatus(failed);
        return failed;
      } finally {
        countersPending = false;
        renderAll(true);
      }
    }

    // Wire UI controls
    const countersEnableBtn = document.getElementById("obs-counters-enable-btn");
    if (countersEnableBtn && typeof countersEnableBtn.addEventListener === "function") {
      countersEnableBtn.addEventListener("click", () => enableCounters());
    }
    const modeSeg = document.getElementById("obs-mode-seg");
    if (modeSeg && typeof modeSeg.addEventListener === "function") {
      modeSeg.addEventListener("click", (e) => {
        const btn = e.target && e.target.closest ? e.target.closest("button[data-obs-mode]") : null;
        if (btn && btn.dataset.obsMode) setMode(btn.dataset.obsMode);
      });
    }
    const logBtn = document.getElementById("obs-log-btn");
    if (logBtn && typeof logBtn.addEventListener === "function") {
      logBtn.addEventListener("click", () => toggleLog());
    }
    const viewSeg = document.getElementById("view-seg");
    if (viewSeg && typeof viewSeg.addEventListener === "function") {
      viewSeg.addEventListener("click", (e) => {
        const btn = e.target && e.target.closest ? e.target.closest("button[data-view]") : null;
        if (btn && btn.dataset.view) applyView(btn.dataset.view);
      });
    }
    const glowBtn = document.getElementById("glow-btn");
    if (glowBtn && typeof glowBtn.addEventListener === "function") {
      glowBtn.addEventListener("click", () => applyGlow(!glowOn));
    }
    const themeBtn = document.getElementById("theme-btn");
    if (themeBtn && typeof themeBtn.addEventListener === "function") {
      themeBtn.addEventListener("click", () => {
        const next = themeChoice === "system" ? "light" : themeChoice === "light" ? "dark" : "system";
        applyTheme(next);
      });
    }
    const progToggle = document.getElementById("obs-prog-toggle");
    if (progToggle && typeof progToggle.addEventListener === "function") {
      progToggle.addEventListener("click", () => panels.toggleProgramsOpen());
    }

    if (typeof document.addEventListener === "function") {
      document.addEventListener("visibilitychange", () => {
        if (document.hidden) {
          stopPolling();
        } else {
          diagram.setPaused(false);
          startPolling();
        }
      });
    }

    applyTheme(themeChoice);
    applyMotion();
    applyGlow(glowOn);
    applyView(viewMode);
    renderAll(true);

    if (invokeFn) {
      loadAppInfo().then(() => startPolling());
    }

    return {
      connect(fn, autoPoll = true) {
        invokeFn = fn;
        stopPolling();
        panels.resetBuffer();
        return loadAppInfo().then(() => {
          if (autoPoll) startPolling();
          else return pollOnce().then(() => renderAll(true));
        });
      },
      pollOnce,
      startPolling,
      stopPolling,
      isPolling: () => polling,
      setMode,
      toggleLog,
      enableCounters,
      applyTheme,
      getEffectiveTheme: effectiveTheme,
      getThemeChoice: () => themeChoice,
      applyGlow,
      isGlowOn: () => glowOn,
      applyView,
      getViewMode: () => viewMode,
      setForcedReducedMotion(v) { forcedReduced = !!v; applyMotion(); renderAll(true); },
      renderNow: () => renderAll(true),
      diagram,
      panels,
    };
  }

  function boot() {
    global.__GPU_OBSERVER_APP__ = createController();
  }

  if (typeof document !== "undefined" && document.readyState === "loading" && typeof document.addEventListener === "function") {
    document.addEventListener("DOMContentLoaded", boot);
  } else {
    boot();
  }
})(typeof window !== "undefined" ? window : globalThis);
