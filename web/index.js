(() => {
  "use strict";
  const themeModes = ["system", "light", "dark"];
  const systemTheme = matchMedia("(prefers-color-scheme: dark)");
  let themeMode = "system";
  try {
    const saved = localStorage.getItem("proxi.theme");
    if (themeModes.includes(saved)) themeMode = saved;
  } catch {}
  function applyTheme() {
    const effective =
      themeMode === "system"
        ? systemTheme.matches
          ? "dark"
          : "light"
        : themeMode;
    document.documentElement.dataset.theme = effective;
    document.documentElement.dataset.themeMode = themeMode;
    document.documentElement.style.colorScheme = effective;
    const schemeMeta = document.querySelector('meta[name="color-scheme"]');
    if (schemeMeta) schemeMeta.content = effective;
    document.querySelector('meta[name="theme-color"]').content =
      effective === "dark" ? "#242628" : "#f4f5f7";
    const button = document.getElementById("theme-toggle");
    if (button) {
      const next =
        themeModes[(themeModes.indexOf(themeMode) + 1) % themeModes.length];
      const title = `Theme: ${themeMode[0].toUpperCase() + themeMode.slice(1)}. Switch to ${next[0].toUpperCase() + next.slice(1)}.`;
      button.title = title;
      button.setAttribute("aria-label", title);
    }
  }
  // Apply before the stylesheet and body load, so saved dark mode never flashes light.
  applyTheme();
  systemTheme.addEventListener("change", () => {
    if (themeMode === "system") applyTheme();
  });
  window.addEventListener("storage", (event) => {
    if (event.key !== "proxi.theme" && event.key !== null) return;
    themeMode = themeModes.includes(event.newValue) ? event.newValue : "system";
    applyTheme();
  });
  document.addEventListener("DOMContentLoaded", () => {
    applyTheme();
    document.getElementById("theme-toggle").addEventListener("click", () => {
      themeMode =
        themeModes[(themeModes.indexOf(themeMode) + 1) % themeModes.length];
      try {
        localStorage.setItem("proxi.theme", themeMode);
      } catch {}
      applyTheme();
    });
    const $ = (selector, root = document) => root.querySelector(selector);
    const $$ = (selector, root = document) => [
      ...root.querySelectorAll(selector),
    ];
    const state = {
      token: "",
      tab: "",
      booted: false,
      overviewTimer: 0,
      overviewLoading: false,
      quotaHistory: null,
      quotaHistoryWindow: "week",
      quotaHistoryHours: 24,
      quotaHistoryWeeks: 0,
      quotaHistoryGen: 0,
      quotaHistoryCtrl: null,
      overview: null,
      // Providers whose chart was closed by hand, and the chart point under the pointer.
      closedPools: new Set(),
      poolHover: null,
      checks: null,
      checksAt: null,
      checksLoading: false,
      server: null,
      doctorRunning: false,
      quota: null,
      config: null,
      wizard: null,
      authGen: 0,
      logView: "requests",
    };
    const tabs = ["dashboard", "providers", "logs", "settings"];
    const el = (tag, attrs = {}, children = []) => {
      const node = document.createElement(tag);
      for (const [key, value] of Object.entries(attrs)) {
        if (key === "class") node.className = value;
        else if (key === "text") node.textContent = value;
        else if (value !== null && value !== undefined)
          node.setAttribute(key, String(value));
      }
      for (const child of children) node.append(child);
      return node;
    };
    const text = (tag, value, attrs = {}) =>
      el(tag, {
        ...attrs,
        text: value == null || value === "" ? "—" : String(value),
      });
    const setFeedback = (node, message, kind = "") => {
      node.textContent = message;
      node.className = `feedback${kind ? ` ${kind}` : ""}`;
    };
    const errorText = async (response) => {
      try {
        const body = await response.json();
        return body.error || `Request failed (${response.status})`;
      } catch {
        return `Request failed (${response.status})`;
      }
    };
    async function api(path, options = {}) {
      if (!state.token)
        throw new Error("The local management connection is not ready.");
      const generation = state.authGen;
      const headers = new Headers(options.headers || {});
      headers.set("X-Proxi-Admin", state.token);
      headers.set("Accept", "application/json");
      if (options.body !== undefined) {
        headers.set("Content-Type", "application/json");
        options.body = JSON.stringify(options.body);
      }
      const response = await fetch(`/admin${path}`, {
        ...options,
        headers,
        cache: "no-store",
        credentials: "same-origin",
      });
      if (generation !== state.authGen)
        throw new DOMException("The dashboard session changed.", "AbortError");
      if (response.status === 401) {
        requireSignIn("Your session ended. Sign in again.");
        const error = new Error("Sign in to the dashboard");
        error.status = 401;
        throw error;
      }
      if (!response.ok) {
        const message = await errorText(response);
        const error = new Error(message);
        error.status = response.status;
        throw error;
      }
      if (response.status === 204) return null;
      const data = await response.json();
      if (generation !== state.authGen)
        throw new DOMException("The dashboard session changed.", "AbortError");
      return data;
    }
    const clearError = () => {
      $("#page-error").hidden = true;
      $("#page-error").textContent = "";
    };
    function showError(error) {
      if (!state.booted) return;
      const box = $("#page-error");
      box.textContent = error.message || String(error);
      box.hidden = false;
    }
    // A titled block of the page. `meta` sits beside the title, `action` at the
    // right end of the heading row.
    function section(title, content, { meta = "", action = null } = {}) {
      const node = el("section", { class: "section" });
      const head = el("div", { class: "section-head" }, [
        el("h2", { text: title }),
      ]);
      if (meta !== "")
        head.append(el("span", { class: "section-meta", text: meta }));
      if (action) head.append(action);
      node.append(head, content);
      return node;
    }
    // A card of related settings.
    function settings(title, ...children) {
      return el("section", { class: "settings-card" }, [
        el("h2", { text: title }),
        ...children,
      ]);
    }
    // One setting: what it is and does on the left, its control on the right.
    function setting(label, hint, control, unit = "") {
      const id = control.id || `f-${Math.random().toString(36).slice(2)}`;
      control.id = id;
      control.setAttribute("aria-describedby", `${id}-hint`);
      return el("div", { class: "setting" }, [
        el("div", { class: "setting-text" }, [
          el("label", { for: id, text: label }),
          el("p", { class: "hint", id: `${id}-hint`, text: hint }),
        ]),
        el("div", { class: "setting-control" }, [
          control,
          ...(unit ? [text("span", unit, { class: "muted" })] : []),
        ]),
      ]);
    }
    function toggle(name, checked, id) {
      const control = input(name, "", "checkbox", {
        class: "account-switch",
        role: "switch",
        id,
      });
      control.checked = !!checked;
      return control;
    }
    function field(label, control, hint = "") {
      const wrap = el("div", { class: "field" });
      const id = control.id || `f-${Math.random().toString(36).slice(2)}`;
      control.id = id;
      wrap.append(el("label", { for: id, text: label }), control);
      if (hint) wrap.append(el("p", { class: "hint", text: hint }));
      return wrap;
    }
    function input(name, value = "", type = "text", attrs = {}) {
      const node = el("input", { name, type, ...attrs });
      if (value !== undefined && value !== null) node.value = value;
      return node;
    }
    function select(name, value, options) {
      const node = el("select", { name });
      for (const [v, label] of options) {
        const option = el("option", { value: v, text: label });
        if (v === value) option.selected = true;
        node.append(option);
      }
      return node;
    }
    // Headers are labels, or [label, "num"] for right-aligned numeric columns.
    function table(headers, rows, empty = "No data available.") {
      const tableNode = el("table", { class: "data-table" });
      const head = el("tr");
      for (const header of headers) {
        const [label, kind, title] = Array.isArray(header)
          ? header
          : [header, "", null];
        head.append(
          el("th", { scope: "col", class: kind || null, title, text: label }),
        );
      }
      const tbody = el("tbody");
      if (!rows.length)
        tbody.append(
          el("tr", {}, [
            el("td", {
              class: "empty-row",
              colspan: String(headers.length),
              text: empty,
            }),
          ]),
        );
      else tbody.append(...rows);
      tableNode.append(el("thead", {}, [head]), tbody);
      return el("div", { class: "table-wrap" }, [tableNode]);
    }
    function tr(cells) {
      const row = el("tr");
      for (const cell of cells)
        row.append(cell instanceof Node ? cell : text("td", cell));
      return row;
    }
    // A cell with a main value and an optional muted note after it.
    function cell(primary, secondary = "", attrs = {}) {
      const node = el("td", attrs, [
        primary instanceof Node
          ? primary
          : text("span", primary, { class: "primary" }),
      ]);
      if (secondary instanceof Node) node.append(secondary);
      else if (secondary)
        node.append(el("span", { class: "sub", text: secondary }));
      return node;
    }
    // A status word with a tone marker: ok, warn, or bad.
    const statusText = (label, tone) =>
      el("span", { class: `status ${tone}`, text: label });
    function metric(label, value, { note = "", title = "" } = {}) {
      return el("div", { class: "metric", title: title || null }, [
        text("dt", label),
        el("dd", {}, [
          value,
          ...(note ? [text("span", note, { class: "metric-note" })] : []),
        ]),
      ]);
    }
    // Timestamps arrive as RFC 3339 strings, epoch seconds, or epoch milliseconds.
    const toMs = (value) => {
      if (value == null || value === "") return NaN;
      if (typeof value === "number") return value < 1e12 ? value * 1000 : value;
      return Date.parse(value);
    };
    const pad = (n) => String(n).padStart(2, "0");
    // DD/MM/YYYY HH:mm:ss in local time, 24-hour.
    const fmtDate = (value, seconds = true) => {
      const ms = toMs(value);
      if (Number.isNaN(ms))
        return value == null || value === "" ? "—" : String(value);
      const d = new Date(ms);
      const time = `${pad(d.getHours())}:${pad(d.getMinutes())}${seconds ? `:${pad(d.getSeconds())}` : ""}`;
      return `${pad(d.getDate())}/${pad(d.getMonth() + 1)}/${d.getFullYear()} ${time}`;
    };
    const fmtSpan = (ms) => {
      const minutes = Math.round(Math.abs(ms) / 60000);
      return minutes < 1
        ? "now"
        : minutes < 60
          ? `${minutes} min`
          : minutes < 2880
            ? `${Math.floor(minutes / 60)} h${minutes % 60 && minutes < 600 ? ` ${minutes % 60} min` : ""}`
            : `${Math.floor(minutes / 1440)} d${Math.floor((minutes % 1440) / 60) ? ` ${Math.floor((minutes % 1440) / 60)} h` : ""}`;
    };
    const fmtRelative = (value) => {
      const ms = toMs(value);
      if (Number.isNaN(ms)) return "";
      const diff = ms - Date.now();
      const span = fmtSpan(diff);
      if (span === "now") return "now";
      return diff > 0 ? `in ${span}` : `${span} ago`;
    };
    const fmtMoney = (value) =>
      value == null || !Number.isFinite(Number(value))
        ? "—"
        : Number(value).toLocaleString("en-US", {
            style: "currency",
            currency: "USD",
          });
    // One request often costs less than a cent.
    const fmtRequestCost = (value) =>
      value == null || !Number.isFinite(Number(value))
        ? "—"
        : `$${Number(value).toFixed(4)}`;
    const fmtCount = (value) =>
      value == null || !Number.isFinite(Number(value))
        ? "—"
        : Number(value).toLocaleString();
    const fmtPercent = (value) =>
      value == null || !Number.isFinite(Number(value))
        ? "—"
        : `${Math.round(Number(value) * 100)}%`;
    const fmtCompact = (value) =>
      value == null || !Number.isFinite(Number(value))
        ? "—"
        : Number(value).toLocaleString(undefined, {
            notation: "compact",
            maximumFractionDigits: 1,
          });
    // Every duration in the dashboard goes through here, in milliseconds.
    const fmtMs = (value) => {
      if (value == null || !Number.isFinite(Number(value))) return "—";
      const ms = Number(value);
      if (ms < 1000) return `${Math.round(ms)} ms`;
      if (ms < 60000) return `${(ms / 1000).toFixed(ms % 1000 ? 2 : 0)} s`;
      const m = Math.floor(ms / 60000);
      if (m < 60) return `${m} min`;
      const h = Math.floor(m / 60);
      if (h < 24) return `${h} hr ${m % 60} min`;
      const d = Math.floor(h / 24);
      return `${d} ${d === 1 ? "day" : "days"} ${h % 24} hr`;
    };
    // Request outcomes are snake_case enum names from the request log.
    const outcomeNames = {
      in_progress: "Running",
      connect_error: "Connection error",
      http_fallback: "HTTP fallback",
      upgraded: "Upgraded to WebSocket",
    };
    const outcomeName = (outcome) => {
      if (!outcome) return "Unknown";
      const name = outcomeNames[outcome] || outcome.replaceAll("_", " ");
      return name[0].toUpperCase() + name.slice(1);
    };
    const outcomeTone = (outcome, status) =>
      outcome === "in_progress"
        ? "warn"
        : status >= 400 ||
            /error|refused|rejected|interrupted|cancelled|disconnected/.test(
              outcome || "",
            )
          ? "bad"
          : "ok";
    // Provider labels come from /providers. Until they load, the raw ID shows.
    const providerNames = new Map();
    const providerKinds = new Map();
    function rememberProviders(list) {
      for (const p of list || []) {
        providerNames.set(p.id, p.label);
        providerKinds.set(p.id, p.kind);
      }
    }
    const providerName = (id) => providerNames.get(id) || id || "—";
    let providerLoad = null;
    function loadProviderNames() {
      if (providerNames.size) return Promise.resolve();
      providerLoad ??= api("/providers")
        .then((data) => rememberProviders(data.providers))
        .catch(() => {})
        .finally(() => {
          providerLoad = null;
        });
      return providerLoad;
    }
    // The dashboard is at the root and every other tab at its own name. The server answers each with this page.
    const tabPath = (tab) => (tab === "dashboard" ? "/" : `/${tab}`);
    function openTab(tab) {
      if (state.tab === tab) return window.scrollTo(0, 0);
      history.pushState(null, "", tabPath(tab));
      navigate();
    }
    // Links between tabs switch in place. Opening one in a new tab or window stays with the browser.
    document.addEventListener("click", (event) => {
      if (
        event.defaultPrevented ||
        event.metaKey ||
        event.ctrlKey ||
        event.shiftKey ||
        event.altKey
      )
        return;
      const href = event.target.closest("a")?.getAttribute("href");
      const tab = tabs.find((name) => tabPath(name) === href);
      if (!tab) return;
      event.preventDefault();
      openTab(tab);
    });
    function navigate() {
      if (!state.booted) return;
      const tab =
        tabs.find((name) => tabPath(name) === location.pathname) || "dashboard";
      if (state.tab === tab) return;
      state.tab = tab;
      window.scrollTo(0, 0);
      clearError();
      for (const name of tabs) {
        const page = document.getElementById(name);
        page.hidden = name !== tab;
        const link = $(`[data-tab="${name}"]`);
        if (name === tab) {
          link.setAttribute("aria-current", "page");
          link.scrollIntoView({ block: "nearest", inline: "nearest" });
        } else link.removeAttribute("aria-current");
      }
      stopLogs();
      stopRequests();
      clearInterval(state.overviewTimer);
      if (tab !== "dashboard") {
        state.quotaHistoryGen++;
        state.quotaHistoryCtrl?.abort();
        state.quotaHistoryCtrl = null;
      }
      if (tab === "dashboard") {
        loadOverview();
        state.overviewTimer = setInterval(() => {
          if (!document.hidden) loadOverview(true);
        }, 30000);
      }
      if (tab === "providers") loadProviders();
      if (tab === "logs") startLogView();
      if (tab === "settings") {
        loadConfig();
        renderConfigChecks();
        loadChecks();
        // Signing in runs the checks. A page reload keeps the session, so the first visit runs them instead.
        if (!state.checks) runChecks();
      }
    }
    let overviewRequest = null;
    function fetchOverview() {
      overviewRequest ??= api("/overview?since=24h").finally(() => {
        overviewRequest = null;
      });
      return overviewRequest;
    }
    async function loadOverview(silent = false) {
      if (state.overviewLoading) return;
      if (state.tab === "dashboard") loadQuotaHistory();
      if (!silent && !$("#overview-content").childElementCount)
        $("#overview-content").append(
          text("p", "Loading gateway overview…", { class: "muted" }),
        );
      state.overviewLoading = true;
      try {
        const data = await fetchOverview();
        state.server = serverFacts(data);
        state.overview = data;
        renderOverview(data);
      } catch (e) {
        if (!silent) showError(e);
      } finally {
        state.overviewLoading = false;
      }
    }
    async function loadChecks() {
      if (state.checksLoading) return;
      state.checksLoading = true;
      renderConfigChecks();
      try {
        const data = await fetchOverview();
        state.server = serverFacts(data);
        renderConfigChecks();
      } catch (error) {
        if (error.name !== "AbortError") showError(error);
      } finally {
        state.checksLoading = false;
      }
    }
    // Sums a stats column over all model groups. Unknown when no group knows it.
    function total(groups, key) {
      const known = groups.filter((g) => g[key] != null);
      return known.length
        ? known.reduce((n, g) => n + Number(g[key]), 0)
        : null;
    }
    async function loadQuotaHistory() {
      if (state.tab !== "dashboard" || state.quotaHistoryCtrl) return;
      const gen = ++state.quotaHistoryGen;
      const ctrl = new AbortController();
      state.quotaHistoryCtrl = ctrl;
      // The charts show two weeks. The newest range ends a week from now, where the forecast ends.
      const params = new URLSearchParams({
        window: state.quotaHistoryWindow,
        hours: String(state.quotaHistoryHours),
        from: String(Date.now() - (state.quotaHistoryWeeks + 1) * 7 * DAY_MS),
      });
      try {
        const history = await api(`/quota/history?${params}`, {
          signal: ctrl.signal,
        });
        if (gen !== state.quotaHistoryGen || state.tab !== "dashboard") return;
        state.quotaHistory = history;
        const root = $("#quota-pools");
        if (root) root.replaceChildren(renderQuotaPools(history));
      } catch (error) {
        if (gen === state.quotaHistoryGen && error.name !== "AbortError") {
          state.quotaHistory = { available: false, groups: [] };
          const root = $("#quota-pools");
          if (root) root.replaceChildren(renderQuotaPools(state.quotaHistory));
        }
      } finally {
        if (gen === state.quotaHistoryGen) state.quotaHistoryCtrl = null;
      }
    }
    function reloadQuotaHistory() {
      state.quotaHistoryGen++;
      state.quotaHistoryCtrl?.abort();
      state.quotaHistoryCtrl = null;
      loadQuotaHistory();
    }
    const svgElement = (tag, attrs = {}, children = []) => {
      const node = document.createElementNS("http://www.w3.org/2000/svg", tag);
      for (const [key, value] of Object.entries(attrs))
        if (value != null) node.setAttribute(key, String(value));
      for (const child of children) node.append(child);
      return node;
    };
    const quotaValue = (value) =>
      value == null || !Number.isFinite(Number(value))
        ? "—"
        : Number(value).toLocaleString(undefined, { maximumFractionDigits: 1 });
    const quotaPercent = (value) => `${quotaValue(value)}%`;
    const weekdays = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const fmtDay = (at) => {
      const date = new Date(at);
      return `${weekdays[date.getDay()]} ${pad(date.getDate())}/${pad(date.getMonth() + 1)}`;
    };
    const fmtDayMonth = (at) => {
      const date = new Date(at);
      return `${pad(date.getDate())}/${pad(date.getMonth() + 1)}`;
    };
    const fmtDayTime = (at) => {
      const date = new Date(at);
      return `${fmtDay(at)} ${pad(date.getHours())}:${pad(date.getMinutes())}`;
    };
    const HOUR_MS = 3600000;
    const DAY_MS = 24 * HOUR_MS;
    // Provider ids carry the vendor as a prefix, for example "openai-oauth".
    const poolTone = (provider) =>
      ["anthropic", "openai", "gemini"].find((vendor) =>
        String(provider).startsWith(vendor),
      ) || "other";
    // Splits points into runs of known values. A null reading ends a run.
    function quotaRuns(points) {
      const runs = [];
      let run = [];
      for (const point of points || []) {
        if (
          point.remaining == null ||
          !Number.isFinite(Number(point.remaining))
        ) {
          if (run.length) runs.push(run);
          run = [];
        } else run.push({ at: toMs(point.at), value: Number(point.remaining) });
      }
      if (run.length) runs.push(run);
      return runs;
    }
    const POOL_RANGE_MS = 14 * DAY_MS;
    // Axis ticks on local boundaries: hours for short ranges, midnights for long ones.
    function quotaTicks(start, end, max) {
      const steps = [1, 2, 3, 6, 12, 24, 48, 96].map(
        (hours) => hours * HOUR_MS,
      );
      const step =
        steps.find((candidate) => (end - start) / candidate <= max) ||
        steps[steps.length - 1];
      const ticks = [];
      const date = new Date(start);
      date.setMinutes(0, 0, 0);
      if (step >= DAY_MS) date.setHours(0);
      for (; date.getTime() <= end; date.setHours(date.getHours() + 1)) {
        const at = date.getTime();
        if (at < start) continue;
        const aligned =
          step >= DAY_MS
            ? date.getHours() === 0 &&
              Math.round((at - new Date(start).setHours(0, 0, 0, 0)) / DAY_MS) %
                (step / DAY_MS) ===
                0
            : date.getHours() % (step / HOUR_MS) === 0;
        if (aligned) ticks.push({ at, midnight: date.getHours() === 0 });
      }
      return ticks;
    }
    // Cuts out the stretches at zero, and keeps the fall to it and the rise from it.
    function quotaAboveZero(run) {
      const parts = [[]];
      run.forEach((point, index) => {
        if (point.value <= 0 && run[index - 1]?.value <= 0) parts.push([]);
        parts[parts.length - 1].push(point);
      });
      return parts.filter((part) => part.some((point) => point.value > 0));
    }
    // Resets show as upward jumps. A jump of a single millisecond is the
    // projection's reset step.
    function quotaJumps(runs, min, exact) {
      const jumps = [];
      for (const run of runs)
        for (let i = 1; i < run.length; i++) {
          const rise = run[i].value - run[i - 1].value;
          if (rise >= min && (!exact || run[i].at - run[i - 1].at <= 1))
            jumps.push({
              at: run[i].at,
              from: run[i - 1].value,
              to: run[i].value,
            });
        }
      return jumps;
    }
    // A date range with previous, today, and next buttons. Charts disable a
    // direction that has nothing to show.
    function rangeNav(kind, label, { older, newer, today }) {
      const button = (nav, label, disabled, aria, hidden = false) =>
        el("button", {
          type: "button",
          class: "button secondary",
          [`data-${kind}-nav`]: nav,
          "aria-label": aria,
          disabled: disabled ? "" : null,
          hidden: hidden ? "" : null,
          text: label,
        });
      return el(
        "div",
        { class: "range-nav", role: "group", "aria-label": "Date range" },
        [
          el("span", { class: "range-label", text: label }),
          button("previous", "←", !older, "Previous period"),
          button("today", "Today", false, null, today),
          button("next", "→", !newer, "Next period"),
        ],
      );
    }
    let quotaChartSeq = 0;
    function quotaChart(group, history) {
      const now = toMs(history.generated_at);
      const capacity = Number(group.capacity);
      const recorded = quotaRuns(group.recorded);
      const projected = quotaRuns(group.projected);
      const known = recorded.length > 0;
      const readings = recorded.reduce((n, run) => n + run.length, 0);
      const mobile = window.matchMedia("(max-width: 760px)").matches;
      const tile = dashboardWide()
        ? (dashboardWidth() - DASHBOARD_GAP) / 2
        : dashboardWidth();
      const width = Math.max(260, tile - (mobile ? 32 : 48));
      const height = mobile ? 170 : 210;
      const axis = Math.max(2, quotaPercent(capacity).length) * 6.6 + 14;
      const left = Math.round(axis);
      const right = width - 10;
      const top = 26;
      const bottom = height - 26;
      const from = toMs(history.from);
      const end = from + POOL_RANGE_MS;
      const inRange = now >= from && now <= end;
      // Days before the first reading would be blank, so the current week starts there.
      const start =
        inRange && known
          ? Math.max(from, Math.min(recorded[0][0].at, now - DAY_MS))
          : from;
      const x = (at) => left + ((at - start) / (end - start)) * (right - left);
      const y = (value) =>
        bottom -
        Math.max(0, Math.min(1, capacity > 0 ? value / capacity : 0)) *
          (bottom - top);
      const clip = `pool-clip-${quotaChartSeq++}`;
      const svg = svgElement("svg", {
        class: "pool-chart",
        viewBox: `0 0 ${width} ${height}`,
        role: "img",
        "aria-label": `${group.label} quota remaining over time`,
      });
      const label = (cls, textValue, attrs) =>
        svgElement("text", { class: cls, ...attrs }, [
          document.createTextNode(textValue),
        ]);
      svg.append(
        svgElement("defs", {}, [
          svgElement(
            "pattern",
            {
              id: `${clip}-dry`,
              width: 7,
              height: 7,
              patternUnits: "userSpaceOnUse",
              patternTransform: "rotate(45)",
            },
            [
              svgElement("line", {
                x1: 0,
                y1: 0,
                x2: 0,
                y2: 7,
                class: "pool-dry-line",
              }),
            ],
          ),
          svgElement("clipPath", { id: clip }, [
            svgElement("rect", {
              x: left,
              y: 0,
              width: right - left,
              height: bottom,
            }),
          ]),
        ]),
      );
      for (const ratio of [1, 0.5, 0]) {
        const yy = y(capacity * ratio);
        svg.append(
          svgElement("line", {
            x1: left,
            y1: yy,
            x2: right,
            y2: yy,
            class: ratio ? "pool-grid" : "pool-grid base",
          }),
          label("pool-axis", quotaPercent(capacity * ratio), {
            x: left - 8,
            y: yy + 4,
            "text-anchor": "end",
          }),
        );
      }
      const ticks = quotaTicks(start, end, mobile ? 5 : 15);
      let labelled = -Infinity;
      for (const tick of ticks) {
        const xx = x(tick.at);
        const date = new Date(tick.at);
        const text = tick.midnight
          ? fmtDay(tick.at)
          : `${pad(date.getHours())}:00`;
        if (xx - labelled < (tick.midnight ? 84 : 60) || xx > right - 22)
          continue;
        labelled = xx;
        svg.append(
          label("pool-axis", text, {
            x: xx,
            y: height - 8,
            "text-anchor": "middle",
          }),
        );
      }
      const path = (run) =>
        run
          .map(
            (point, index) =>
              `${index ? "L" : "M"}${x(point.at).toFixed(1)},${y(point.value).toFixed(1)}`,
          )
          .join(" ");
      const plot = svgElement("g", { "clip-path": `url(#${clip})` });
      svg.append(plot);
      const draw = (runs, cls) => {
        for (const run of runs) {
          if (run.length < 2) {
            if (run.length)
              plot.append(
                svgElement("circle", {
                  cx: x(run[0].at),
                  cy: y(run[0].value),
                  r: 2.5,
                  class: `pool-dot ${cls}`,
                }),
              );
            continue;
          }
          // Only measured quota is filled, so a forecast never looks like a reading.
          if (cls === "recorded")
            plot.append(
              svgElement("path", {
                d: `${path(run)} L${x(run[run.length - 1].at).toFixed(1)},${bottom} L${x(run[0].at).toFixed(1)},${bottom}Z`,
                class: "pool-area",
              }),
            );
          plot.append(
            svgElement("path", { d: path(run), class: `pool-line ${cls}` }),
          );
        }
      };
      draw(recorded, "recorded");
      const empty = toMs(group.empty_at);
      const reset = toMs(group.next_reset);
      // The time without quota is hatched, so the forecast line stops where it runs out.
      const dryTo = Math.min(end, reset > empty ? reset : end);
      const dry = empty >= start && empty < end;
      if (dry) {
        const wide = x(dryTo) - x(empty);
        plot.append(
          svgElement("rect", {
            x: x(empty),
            y: top,
            width: wide,
            height: bottom - top,
            fill: `url(#${clip}-dry)`,
          }),
        );
        if (wide > 120)
          svg.append(
            label(
              "pool-dry-label",
              reset > empty && reset <= end
                ? `No quota for ${fmtSpan(reset - empty)}`
                : "No quota",
              {
                x: (x(empty) + x(dryTo)) / 2,
                y: (top + bottom) / 2 + 4,
                "text-anchor": "middle",
              },
            ),
          );
      }
      draw(projected.flatMap(quotaAboveZero), "projected");
      // Annotated jumps: the projection's reported resets, and recorded rises.
      const marks = [
        ...quotaJumps(recorded, capacity * 0.1, false),
        ...quotaJumps(projected, capacity * 0.05, true),
      ]
        .filter((jump) => jump.at >= start && jump.at <= end)
        .sort((a, b) => a.at - b.at);
      if (
        Number.isFinite(reset) &&
        reset >= start &&
        reset <= end &&
        !marks.some((jump) => Math.abs(jump.at - reset) < 5 * 60000)
      ) {
        const xx = x(reset);
        svg.append(
          svgElement("line", {
            x1: xx,
            y1: top,
            x2: xx,
            y2: bottom,
            class: "pool-reset",
          }),
        );
        if (!marks.some((jump) => Math.abs(x(jump.at) - xx) < 110))
          svg.append(
            label("pool-note", `Reset ${fmtDayTime(reset).slice(4)}`, {
              x: xx > right - 100 ? xx - 6 : xx + 6,
              y: top + 12,
              "text-anchor": xx > right - 100 ? "end" : "start",
            }),
          );
      }
      let lastMark = -Infinity;
      const nowX = x(now);
      for (const jump of marks) {
        const xx = x(jump.at);
        if (xx - lastMark < 46 || Math.abs(xx - nowX) < 26) continue;
        lastMark = xx;
        svg.append(
          label("pool-note", `+${quotaValue(jump.to - jump.from)}%`, {
            x: xx,
            y: Math.max(top - 6, y(jump.to) - 6),
            "text-anchor": "middle",
          }),
        );
      }
      if (dry) {
        const xx = x(empty);
        svg.append(
          svgElement("circle", {
            cx: xx,
            cy: bottom,
            r: 4.5,
            class: "pool-empty-point",
          }),
        );
      }
      if (inRange) {
        svg.append(
          svgElement("line", {
            x1: nowX,
            y1: top - 6,
            x2: nowX,
            y2: bottom,
            class: "pool-now",
          }),
          label("pool-axis", "Now", {
            x: nowX,
            y: top - 12,
            "text-anchor": "middle",
          }),
        );
        if (group.remaining != null)
          svg.append(
            svgElement("circle", {
              cx: nowX,
              cy: y(Number(group.remaining)),
              r: 5,
              class: "pool-now-point",
            }),
          );
      }
      const shown = recorded
        .flat()
        .some((point) => point.at >= start && point.at <= end);
      if (
        (!shown && !inRange) ||
        (inRange && (!known || (!projected.length && group.remaining != null)))
      ) {
        const message = !inRange
          ? "No readings in this range"
          : !known
            ? group.missing_accounts
              ? `${fmtCount(group.missing_accounts)} of ${fmtCount(group.accounts.length)} accounts have no recent reading`
              : "No readings yet"
            : "Forecast needs more readings";
        const placed = known && inRange;
        const anchorRight = nowX > (left + right) / 2;
        svg.append(
          label("pool-note", message, {
            x: placed ? nowX + (anchorRight ? -12 : 12) : (left + right) / 2,
            y: placed ? y(Number(group.remaining)) - 14 : (top + bottom) / 2,
            "text-anchor": placed ? (anchorRight ? "end" : "start") : "middle",
          }),
        );
      }
      return poolReadout(svg, group, {
        recorded,
        projected,
        start,
        end,
        width,
        x,
        y,
        top,
        bottom,
      });
    }
    // The value at a time, between the two points around it. Null inside a gap.
    function quotaAt(runs, at) {
      for (const run of runs) {
        if (at < run[0].at || at > run[run.length - 1].at) continue;
        const next = run.findIndex((point) => point.at >= at);
        const to = run[next];
        const from = run[Math.max(0, next - 1)];
        const share = to.at > from.at ? (at - from.at) / (to.at - from.at) : 1;
        return from.value + (to.value - from.value) * share;
      }
      return null;
    }
    const READOUT_HOURS = 3;
    // Use per hour over the hours before a time. Rises are resets, not use.
    function quotaBurnAt(runs, at) {
      const run = runs.find(
        (run) => at >= run[0].at && at <= run[run.length - 1].at,
      );
      if (!run) return null;
      const since = Math.max(run[0].at, at - READOUT_HOURS * HOUR_MS);
      if (at - since < HOUR_MS / 2) return null;
      let used = 0;
      let last = quotaAt([run], since);
      for (const point of run) {
        if (point.at <= since || point.at > at) continue;
        used += Math.max(0, last - point.value);
        last = point.value;
      }
      used += Math.max(0, last - quotaAt([run], at));
      return used / ((at - since) / HOUR_MS);
    }
    function hideReadout(wrap) {
      $(".pool-marker", wrap).setAttribute("visibility", "hidden");
      $(".pool-tip", wrap).hidden = true;
    }
    // A chart redrawn under a still pointer gets no pointerleave, so leaving it
    // is also noticed here.
    document.addEventListener("pointermove", (event) => {
      if (!state.poolHover || event.target.closest?.(".pool-chart")) return;
      state.poolHover = null;
      $$(".pool-plot").forEach(hideReadout);
    });
    // Shows the reading under the pointer. The point is kept in state, so the
    // readout survives the redraw that follows each poll.
    function poolReadout(svg, group, chart) {
      const { recorded, projected, start, end, width, x, y, top, bottom } =
        chart;
      const line = svgElement("line", {
        y1: top,
        y2: bottom,
        class: "pool-cursor",
      });
      const dot = svgElement("circle", { r: 4, class: "pool-now-point" });
      const marker = svgElement(
        "g",
        { class: "pool-marker", visibility: "hidden" },
        [line, dot],
      );
      svg.append(marker);
      const tip = el("div", { class: "pool-tip", hidden: "" });
      const wrap = el("div", { class: "pool-plot" }, [svg, tip]);
      const hide = () => hideReadout(wrap);
      const show = (at) => {
        const measured = quotaAt(recorded, at);
        const value = measured ?? quotaAt(projected, at);
        if (value == null) return hide();
        const xx = x(at);
        line.setAttribute("x1", xx);
        line.setAttribute("x2", xx);
        dot.setAttribute("cx", xx);
        dot.setAttribute("cy", y(value));
        marker.setAttribute("visibility", "visible");
        const burn = measured == null ? null : quotaBurnAt(recorded, at);
        tip.replaceChildren(
          text("span", fmtDayTime(at)),
          text("strong", `${quotaPercent(value)} left`),
          ...(measured == null
            ? [text("span", "Forecast")]
            : burn == null
              ? []
              : [
                  text(
                    "span",
                    `${quotaValue(burn)}%/h over ${READOUT_HOURS} h`,
                  ),
                ]),
        );
        tip.hidden = false;
        // The readout sits beside the cursor, on the side with more room.
        tip.classList.toggle("before", xx > width / 2);
        tip.style.left = `${(xx / width) * 100}%`;
      };
      const move = (event) => {
        const box = svg.getBoundingClientRect();
        const from = x(start);
        const at =
          start +
          ((((event.clientX - box.left) / box.width) * width - from) /
            (x(end) - from)) *
            (end - start);
        if (at < start || at > end) {
          state.poolHover = null;
          return hide();
        }
        state.poolHover = { provider: group.provider, at };
        show(at);
      };
      svg.addEventListener("pointermove", move);
      svg.addEventListener("pointerdown", move);
      svg.addEventListener("pointerleave", () => {
        state.poolHover = null;
        hide();
      });
      if (state.poolHover?.provider === group.provider)
        show(state.poolHover.at);
      return wrap;
    }
    // Each account's own quota, so a full pool does not hide an empty account.
    function poolMembers(group) {
      return el(
        "ul",
        { class: "pool-members", "aria-label": "Accounts" },
        // The account closest to running out comes first.
        [...group.accounts]
          .sort((a, b) => (a.remaining ?? 101) - (b.remaining ?? 101))
          .map((account) => {
            const left = account.remaining;
            const fill = el("span", { class: "meter-fill" });
            fill.style.width = `${left ?? 0}%`;
            return el("li", { title: account.id }, [
              text("span", account.name, { class: "pool-member-name" }),
              el(
                "span",
                {
                  class: `meter ${left == null || left >= 30 ? "" : left >= 15 ? "warn" : "bad"}`,
                  "aria-hidden": "true",
                },
                [fill],
              ),
              text("strong", left == null ? "—" : quotaPercent(left)),
              text(
                "span",
                account.resets_at == null
                  ? "No recent reading"
                  : `resets ${fmtRelative(account.resets_at)}`,
                {
                  class: "pool-member-reset",
                  title:
                    account.resets_at == null
                      ? null
                      : fmtDayTime(toMs(account.resets_at)),
                },
              ),
            ]);
          }),
      );
    }
    const poolOpen = (group) => !state.closedPools.has(group.provider);
    const DASHBOARD_GAP = 16;
    const dashboardWidth = () => $("#overview-content").clientWidth || 1000;
    // Two charts fit side by side from here on.
    const dashboardWide = () => dashboardWidth() >= 1140;
    function renderPoolGroup(group, history) {
      const count = group.accounts.length;
      const open = poolOpen(group);
      const stat = (name, value, title = "", bad = false) =>
        el("div", { class: "pool-stat", title: title || null }, [
          text("dt", name),
          text("dd", value, { class: bad ? "problem" : null }),
        ]);
      const empty = toMs(group.empty_at);
      // Only running out before quota comes back is a problem.
      const early = toMs(group.next_reset) > empty;
      const last = quotaRuns(group.projected).flat().pop();
      const cumulative = el("p", { class: "pool-total" }, [
        text(
          "strong",
          group.remaining == null ? "—" : quotaPercent(group.remaining),
        ),
        text("span", `of ${quotaPercent(Number(group.capacity))}`),
      ]);
      const stats = el("dl", { class: "pool-stats" }, [
        ...(open || early
          ? [
              stat(
                "Pool empty",
                Number.isFinite(empty)
                  ? group.remaining > 0
                    ? fmtRelative(empty)
                    : "now"
                  : last
                    ? `Not by ${fmtDayMonth(last.at)}`
                    : "—",
                Number.isFinite(empty) ? fmtDayTime(empty) : "",
                early,
              ),
            ]
          : []),
        ...(open
          ? [
              stat(
                `Burn over ${history.hours} h`,
                group.burn_per_hour == null
                  ? "—"
                  : `${quotaValue(group.burn_per_hour)}%/h`,
              ),
            ]
          : []),
        stat(
          "Next reset",
          group.next_reset == null ? "—" : fmtRelative(group.next_reset),
          group.next_reset == null ? "" : fmtDayTime(toMs(group.next_reset)),
        ),
      ]);
      const name = el("div", { class: "pool-title" }, [
        el("h3", { text: group.label }),
        text(
          "span",
          `${fmtCount(count)} ${count === 1 ? "account" : "accounts"}`,
          { class: "pool-accounts" },
        ),
      ]);
      if (group.missing_accounts)
        name.append(
          text("span", `${fmtCount(group.missing_accounts)} without readings`, {
            class: "pool-missing",
          }),
        );
      const head = el("div", { class: "pool-head" }, [
        el("div", { class: "pool-lead" }, [
          name,
          ...(open ? [cumulative] : []),
        ]),
        ...(open ? [] : [cumulative]),
        stats,
      ]);
      const toggle = el("button", {
        type: "button",
        class: "icon-button pool-toggle",
        "aria-expanded": String(open),
        "aria-label": `${open ? "Hide" : "Show"} ${group.label} chart`,
      });
      toggle.append(
        svgElement("svg", { viewBox: "0 0 16 16", "aria-hidden": "true" }, [
          svgElement("path", { d: "m4 6 4 4 4-4" }),
        ]),
      );
      toggle.addEventListener("click", () => {
        if (open) state.closedPools.add(group.provider);
        else state.closedPools.delete(group.provider);
        // Opening or closing a chart can move every tile, so all of them are drawn again.
        $("#quota-pools").replaceChildren(renderQuotaPools(history));
        $(`[data-pool="${CSS.escape(group.provider)}"] .pool-toggle`).focus();
      });
      head.append(toggle);
      return el(
        "article",
        {
          "data-pool": group.provider,
          class: `pool pool-${poolTone(group.provider)}${open ? "" : " closed"}`,
        },
        [
          head,
          ...(open ? [quotaChart(group, history)] : []),
          ...(open ? [poolMembers(group)] : []),
        ],
      );
    }
    function renderQuotaPools(history) {
      const choice = (name, key, attr, options) =>
        el(
          "div",
          { class: "segmented", role: "group", "aria-label": name },
          options.map(([value, label]) =>
            el("button", {
              type: "button",
              class: state[key] === value ? "selected" : null,
              "aria-pressed": String(state[key] === value),
              [attr]: value,
              text: label,
            }),
          ),
        );
      const controls = el("div", { class: "pool-controls" }, [
        choice("Quota window", "quotaHistoryWindow", "data-quota-window", [
          ["week", "Weekly"],
          ["session", "Session"],
        ]),
        text("span", "Burn over", { class: "pool-control-label" }),
        choice("Burn rate window", "quotaHistoryHours", "data-quota-hours", [
          [1, "1 h"],
          [3, "3 h"],
          [6, "6 h"],
          [24, "24 h"],
        ]),
        rangeNav(
          "quota",
          history?.from == null
            ? ""
            : `${fmtDayMonth(toMs(history.from))} – ${fmtDayMonth(toMs(history.from) + POOL_RANGE_MS - 1)}`,
          {
            older:
              history?.earliest != null &&
              history.earliest < toMs(history.from),
            newer: state.quotaHistoryWeeks > 0,
            today: state.quotaHistoryWeeks === 0,
          },
        ),
      ]);
      const content = el("div", { class: "pool-groups" });
      if (!history)
        content.append(text("p", "Loading quota history…", { class: "muted" }));
      else if (!history.available)
        content.append(
          text("p", "Quota history is not available.", { class: "muted" }),
        );
      else if (!(history.groups || []).length)
        content.append(
          text("p", "No enabled subscription quota pools.", { class: "muted" }),
        );
      const pools = history?.groups || [];
      for (const group of pools)
        content.append(renderPoolGroup(group, history));
      // With an odd number of charts, the cost tile takes the place beside the last one.
      const closed = $$(".pool.closed", content);
      if (closed.length % 2) closed.at(-1).classList.add("last-odd");
      const root = $("#overview-content");
      root.classList.toggle("wide", dashboardWide());
      root.classList.toggle("paired", pools.filter(poolOpen).length % 2 === 1);
      const wrapper = section("Quota", content, {
        action: controls,
      });
      wrapper.addEventListener("click", (event) => {
        const button = event.target.closest(
          "[data-quota-window], [data-quota-hours], [data-quota-nav]",
        );
        if (!button) return;
        if (button.dataset.quotaNav) {
          const nav = button.dataset.quotaNav;
          state.quotaHistoryWeeks =
            nav === "today"
              ? 0
              : Math.max(
                  0,
                  state.quotaHistoryWeeks + (nav === "previous" ? 1 : -1),
                );
          reloadQuotaHistory();
          return;
        }
        if (button.dataset.quotaWindow)
          state.quotaHistoryWindow = button.dataset.quotaWindow;
        else state.quotaHistoryHours = Number(button.dataset.quotaHours);
        for (const peer of button.parentElement.children) {
          peer.classList.toggle("selected", peer === button);
          peer.setAttribute("aria-pressed", String(peer === button));
        }
        reloadQuotaHistory();
      });
      return wrapper;
    }
    let quotaChartResize = 0;
    window.addEventListener("resize", () => {
      if (quotaChartResize) return;
      quotaChartResize = requestAnimationFrame(() => {
        quotaChartResize = 0;
        const root = $("#quota-pools");
        if (state.tab === "dashboard" && state.quotaHistory && root)
          root.replaceChildren(renderQuotaPools(state.quotaHistory));
      });
    });
    // What needs someone now, above everything else. Each pool already says when it
    // runs out.
    function renderAlerts() {
      const root = $("#dashboard-alerts");
      if (!root) return;
      const alerts = (state.overview?.signed_out || []).map((name) =>
        el("p", { class: "warning" }, [
          `${name} is signed out and serves no requests. `,
          el("a", { href: "/providers", text: "Sign in again" }),
        ]),
      );
      root.replaceChildren(...alerts);
    }
    function showFailedRequests() {
      $("#requests-status").value = "failed";
      $("#requests-search").value = "";
      state.logView = "requests";
      openTab("logs");
    }
    // Where the money went: the models that cost the most, as bars against the first.
    function spendByModel(groups) {
      const paid = groups
        .filter((group) => group.cost_usd > 0)
        .sort((a, b) => b.cost_usd - a.cost_usd);
      const rows = paid
        .slice(0, paid.length > 8 ? 7 : 8)
        .map((group) => [group.group ?? "Unknown model", group.cost_usd]);
      const rest = paid.slice(rows.length);
      if (rest.length)
        rows.push([`${rest.length} other models`, total(rest, "cost_usd")]);
      const most = Math.max(...rows.map(([, cost]) => cost));
      const list = el(
        "ul",
        { class: "spend-models" },
        rows.map(([name, cost]) => {
          const fill = el("span");
          fill.style.width = `${(cost / most) * 100}%`;
          return el("li", {}, [
            text("span", name, { class: "spend-name", title: name }),
            el("span", { class: "spend-bar", "aria-hidden": "true" }, [fill]),
            text("strong", fmtMoney(cost)),
          ]);
        }),
      );
      return el("section", { class: "spend" }, [
        el("div", { class: "pool-title" }, [
          el("h2", { text: "Cost by model" }),
          text("span", "Last 24 hours", { class: "pool-accounts" }),
        ]),
        rows.length
          ? list
          : text("p", "Nothing spent yet.", { class: "muted" }),
      ]);
    }
    function renderOverview(data) {
      const root = $("#overview-content");
      const groups = data.stats?.groups || [];
      const requests = total(groups, "requests");
      const failed = total(groups, "failed");
      const input = total(groups, "input_tokens");
      const output = total(groups, "output_tokens");
      const failedLink = el("a", {
        href: "/logs",
        "aria-label": `${fmtCount(failed)} failed, show them in Logs`,
        text: fmtCount(failed),
      });
      failedLink.addEventListener("click", (event) => {
        if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey)
          return;
        event.preventDefault();
        showFailedRequests();
      });
      const metrics = el("dl", { class: "metrics" }, [
        metric("Est. cost", fmtMoney(total(groups, "cost_usd"))),
        metric("Requests", fmtCount(requests ?? 0)),
        metric("Failed", failed ? failedLink : "0", {
          note: failed ? `${((failed / requests) * 100).toFixed(1)}%` : "",
        }),
        metric("Input tokens", fmtCompact(input), {
          title: input == null ? "" : fmtCount(input),
        }),
        metric("Output tokens", fmtCompact(output), {
          title: output == null ? "" : fmtCount(output),
        }),
      ]);
      const tokens = (count) =>
        text("td", fmtCompact(count), {
          class: "num",
          title: count == null ? null : fmtCount(count),
        });
      const usage = groups.map((g) =>
        tr([
          g.group == null ? cell("Unknown model") : cell(g.group),
          text("td", fmtCount(g.requests), { class: "num" }),
          el("td", { class: "num" }, [
            // A few failures are normal, so only a real share of them is marked.
            g.failed > g.requests * 0.02
              ? el("span", { class: "problem", text: fmtCount(g.failed) })
              : text("span", fmtCount(g.failed)),
          ]),
          tokens(g.input_tokens),
          tokens(g.output_tokens),
          tokens(g.cache_read_tokens),
          tokens(g.cache_write_tokens),
          text("td", fmtPercent(g.cache_hit_rate), { class: "num" }),
          text("td", fmtMs(g.p50_duration_ms), { class: "num" }),
          text("td", fmtMoney(g.cost_usd), { class: "num" }),
        ]),
      );
      root.replaceChildren(
        el("div", { id: "dashboard-alerts" }),
        section("Last 24 hours", metrics, {
          meta:
            data.enabled_count < data.account_count
              ? `${fmtCount(data.enabled_count)} of ${fmtCount(data.account_count)} accounts enabled`
              : "",
        }),
        // loadQuotaHistory refreshes the charts itself. Keep them between polls.
        $("#quota-pools") ??
          el("div", { id: "quota-pools" }, [
            renderQuotaPools(state.quotaHistory),
          ]),
        spendByModel(groups),
        section(
          "Models",
          table(
            [
              "Model",
              ["Requests", "num"],
              ["Failed", "num"],
              ["Input tokens", "num"],
              ["Output tokens", "num"],
              ["Cache reads", "num"],
              ["Cache writes", "num"],
              [
                "Cache hit rate",
                "num",
                "Cache reads divided by input tokens, using attempts where both counts are known",
              ],
              ["p50 duration", "num"],
              ["Est. cost", "num"],
            ],
            usage,
            "No requests in the last 24 hours.",
          ),
        ),
      );
      renderAlerts();
    }
    // What the running server reports about itself, as opposed to the saved config.
    function serverFacts(data) {
      return { uptime: data.uptime_seconds, listen: data.listen };
    }
    function renderConfigChecks() {
      const nodes = [];
      if (state.server)
        nodes.push(
          el("dl", { class: "metrics" }, [
            metric("Uptime", fmtMs(state.server.uptime * 1000)),
            metric("Listening on", state.server.listen || "Unavailable"),
          ]),
        );
      nodes.push(checksCard());
      $("#config-checks").replaceChildren(...nodes);
    }
    function checksCard() {
      const checks = state.checks || [];
      const problems = checks.filter((c) => c.problem).length;
      const summary = state.doctorRunning
        ? "Checking the server and every account…"
        : checks.length
          ? `${problems ? `${problems} of ${checks.length} need attention` : `All ${checks.length} OK`} · checked ${fmtDate(state.checksAt, false)}`
          : "The checks could not run.";
      return el("section", { class: "settings-card checks" }, [
        el("div", { class: "checks-head" }, [
          el("div", {}, [
            el("h2", { text: "System checks" }),
            text("p", summary, { class: "hint", role: "status" }),
          ]),
          checkButton(),
        ]),
        ...checks.map((c) =>
          el("div", { class: "setting" }, [
            el("div", { class: "setting-text" }, [
              el("div", { class: "check-name" }, [
                text("strong", c.name),
                ...(c.label ? [text("span", c.label)] : []),
              ]),
              c.problem
                ? text("p", c.problem, { class: "problem-text" })
                : text("p", (c.lines || []).join(" · "), { class: "hint" }),
            ]),
            statusText(
              c.problem ? "Needs attention" : "OK",
              c.problem ? "bad" : "ok",
            ),
          ]),
        ),
      ]);
    }
    async function runChecks() {
      if (state.doctorRunning) return;
      const session = state.authGen;
      state.doctorRunning = true;
      renderConfigChecks();
      try {
        const report = await api("/doctor", { method: "POST" });
        state.checks = report.checks || [];
        state.checksAt = Date.now();
      } catch (error) {
        if (state.tab === "settings" && error.name !== "AbortError")
          showError(error);
      } finally {
        // A session that ended meanwhile has already cleared its checks.
        if (session === state.authGen) {
          state.doctorRunning = false;
          renderConfigChecks();
        }
      }
    }
    // One action for "is everything fine right now": system checks and fresh
    // account usage, which Providers shows.
    async function checkNow() {
      const refreshUsage = async () => {
        try {
          renderQuota(await api("/quota/refresh", { method: "POST" }));
        } catch (error) {
          if (error.name !== "AbortError") showError(error);
        }
      };
      await Promise.all([runChecks(), refreshUsage()]);
    }
    function checkButton() {
      const button = el("button", {
        type: "button",
        class: "button secondary",
        title: "Run system checks and read account usage",
        text: state.doctorRunning ? "Checking…" : "Check now",
      });
      button.disabled = state.doctorRunning;
      button.addEventListener("click", checkNow);
      return button;
    }
    async function loadProviders() {
      if (!$("#providers-content").childElementCount)
        $("#providers-content").append(
          text("p", "Loading accounts and providers…", { class: "muted" }),
        );
      const accounts = async () => {
        try {
          renderProviders(await api("/providers"));
        } catch (e) {
          showError(e);
        }
      };
      await Promise.all([accounts(), loadQuota()]);
    }
    function renderProviders(data) {
      const root = $("#providers-content");
      rememberProviders(data.providers);
      const accounts = [...(data.accounts || [])].sort(
        (a, b) =>
          providerName(a.provider).localeCompare(providerName(b.provider)) ||
          String(a.email || a.id).localeCompare(String(b.email || b.id)),
      );
      const kindNames = { subscription: "Subscription", "api-key": "API key" };
      const updateMeta = () => {
        $("#accounts-meta").textContent = accounts.length
          ? `${accounts.length} total · ${accounts.filter((a) => !a.disabled).length} enabled`
          : "";
      };
      const rows = accounts.map((account) => {
        const who = account.email || account.id;
        const remove = el("button", {
          class: "button danger secondary small",
          type: "button",
          text: "Remove",
          "aria-label": `Remove ${who}`,
        });
        remove.addEventListener("click", () => removeAccount(account));
        const expires = el("td", { class: "nowrap" }, [
          text(
            "span",
            account.expires_at ? fmtDate(account.expires_at, false) : "—",
            {
              class: "primary tabular",
            },
          ),
        ]);
        if (account.expires_at)
          expires.append(
            text("span", fmtRelative(account.expires_at), { class: "sub" }),
          );
        const enabled = input(`account.${account.id}.enabled`, "", "checkbox", {
          class: "account-switch",
          role: "switch",
          "aria-label": `Enable ${who}`,
        });
        enabled.checked = !account.disabled;
        enabled.addEventListener("change", async () => {
          const wasEnabled = !account.disabled;
          const nextEnabled = enabled.checked;
          enabled.disabled = true;
          try {
            const result = await api(
              `/accounts/${encodeURIComponent(account.id)}`,
              {
                method: "PATCH",
                body: { disabled: !nextEnabled },
              },
            );
            account.disabled = result.disabled;
            enabled.checked = !result.disabled;
            const quotaAccount = state.quota?.accounts?.find(
              (item) => item.id === account.id,
            );
            if (quotaAccount) quotaAccount.disabled = result.disabled;
            renderTimeline();
            // Unsaved settings stay valid, since this switch is not one of them.
            if (
              configForm.dataset.dirty === "true" &&
              state.config?.revision === result.previous_revision
            )
              state.config.revision = result.revision;
            updateMeta();
          } catch (error) {
            enabled.checked = wasEnabled;
            showError(error);
          } finally {
            enabled.disabled = false;
          }
        });
        return tr([
          cell(who, who === account.id ? "" : account.id),
          cell(
            providerName(account.provider),
            kindNames[providerKinds.get(account.provider)] || "",
          ),
          el("td", { class: "center" }, [enabled]),
          text("td", account.shared_with),
          expires,
          el("td", { class: "actions" }, [remove]),
        ]);
      });
      root.replaceChildren(
        table(
          [
            "Account",
            "Provider",
            ["Enabled", "center"],
            "Shared login",
            "Token expires",
            "",
          ],
          rows,
          "No accounts. Add a provider to get started.",
        ),
      );
      updateMeta();
    }
    const removingAccounts = new Set();
    async function removeAccount(account) {
      if (removingAccounts.has(account.id)) return;
      if (!confirm(`Remove ${account.email || account.id} from proxi?`)) return;
      removingAccounts.add(account.id);
      try {
        const result = await api(
          `/accounts/${encodeURIComponent(account.id)}`,
          {
            method: "DELETE",
          },
        );
        await loadProviders();
        if (result.config?.error)
          showError(new Error(`Account removed. ${result.config.error}`));
      } catch (e) {
        showError(e);
      } finally {
        removingAccounts.delete(account.id);
      }
    }
    // Add-provider wizard. It covers what `proxi login` does: connection type,
    // provider, then the account name with the sign-in, key, or import details.
    // `state.wizard` is null while the dialog is closed; every async step
    // re-checks it so a closed or replaced wizard ignores late responses.
    const wizardDialog = $("#wizard-dialog");
    const wizardTitle = $("#wizard-title");
    const wizardBack = $("#wizard-back");
    const wizardBody = $("#wizard-body");
    const wizardActions = $("#wizard-actions");
    const wizardFeedback = $("#wizard-feedback");
    const terminalStatus = ["complete", "failed", "cancelled"];
    const kinds = [
      [
        "account",
        "Sign in with an account",
        "Use a Claude, ChatGPT, or Gemini account",
      ],
      ["key", "Use an API key", "Pay per request with a provider key"],
      [
        "import",
        "Import an existing login",
        "Reuse a login from Codex, Claude Code, or a file",
      ],
    ];
    const methods = {
      browser: ["Browser", "Opens on this machine"],
      manual: [
        "Redirect URL",
        "Sign in on another machine, then paste the URL",
      ],
      device: ["Device code", "Enter a code on another device"],
    };
    const sources = [
      ["codex", "Codex", "Login on this machine"],
      ["claude", "Claude Code", "Login on this machine"],
      ["file", "Credential file", "A login file at a path on this machine"],
    ];
    const savedCount = (w, id) =>
      w.accounts.filter((account) => account.provider === id).length;
    const providerLabel = (w, id) =>
      w.providers.find((p) => p.id === id)?.label || id;
    const wizardFeedbackSet = (message, kind = "") =>
      setFeedback(wizardFeedback, message, kind);

    function choice(label, detail, meta, onClick) {
      const button = el("button", { type: "button", class: "choice" }, [
        el("span", { class: "choice-text" }, [
          el("span", { class: "choice-label", text: label }),
          ...(detail
            ? [el("span", { class: "choice-detail", text: detail })]
            : []),
        ]),
      ]);
      if (meta) button.append(el("span", { class: "choice-meta", text: meta }));
      button.addEventListener("click", onClick);
      return button;
    }
    // Arrow keys move between choices, like a menu.
    wizardBody.addEventListener("keydown", (event) => {
      if (event.key !== "ArrowDown" && event.key !== "ArrowUp") return;
      const list = event.target.closest?.(".choice-list");
      if (!list || event.altKey || event.ctrlKey || event.metaKey) return;
      const enabled = $$(".choice", list).filter((c) => !c.disabled);
      if (!enabled.length) return;
      event.preventDefault();
      const at = enabled.indexOf(document.activeElement);
      const step = event.key === "ArrowDown" ? 1 : -1;
      enabled[(at + step + enabled.length) % enabled.length].focus();
    });
    function nameField(w) {
      return field(
        "Account name (optional)",
        input("name", w.name, "text", {
          autocomplete: "off",
          maxlength: "128",
          pattern: "[A-Za-z0-9_\\-]+",
          title: "Letters, numbers, hyphens, or underscores",
          placeholder: "Generated if blank",
        }),
      );
    }
    function methodField(w) {
      const available = [
        ...(w.provider.oauth ? ["browser", "manual"] : []),
        ...(w.provider.device ? ["device"] : []),
      ];
      if (!available.includes(w.method)) w.method = available[0];
      return el("fieldset", { class: "option-list" }, [
        el("legend", { text: "Sign in with" }),
        ...available.map((method) => {
          const radio = input("method", method, "radio");
          radio.checked = method === w.method;
          return el("label", { class: "option" }, [
            radio,
            el("span", { class: "choice-text" }, [
              el("span", { class: "choice-label", text: methods[method][0] }),
              el("span", { class: "choice-detail", text: methods[method][1] }),
            ]),
          ]);
        }),
      ]);
    }
    // Keeps what the user typed when they step back.
    const remember = (w) => {
      const value = (selector) => $(selector, wizardBody)?.value;
      w.name = value('input[name="name"]')?.trim() ?? w.name;
      w.path = value('input[name="path"]')?.trim() ?? w.path;
      w.importProvider = value('select[name="provider"]') ?? w.importProvider;
      w.method = value('input[name="method"]:checked') ?? w.method;
    };

    function setBusy(busy) {
      const w = state.wizard;
      if (!w) return;
      w.busy = busy;
      applyBusy();
    }
    function applyBusy() {
      const w = state.wizard;
      if (!w) return;
      for (const control of $$("button, input, select", $("#wizard-form"))) {
        if (w.busy) control.disabled = true;
        else if (control.dataset.locked !== "true") control.disabled = false;
      }
    }
    // A control that cannot be used keeps `data-locked` so applyBusy leaves it off.
    function lock(button) {
      button.dataset.locked = "true";
      button.disabled = true;
      return button;
    }

    function titleFor(w) {
      const label = w.provider?.label;
      if (w.step === "provider")
        return w.kind === "key" ? "Add an API key" : "Sign in with an account";
      if (w.step === "details") return `${label} API key`;
      if (w.step === "source") return "Import an existing login";
      if (w.step === "path") return "Import a credential file";
      if (w.step === "name" && w.kind === "import")
        return `Import from ${sources.find(([id]) => id === w.source)[1]}`;
      if (w.step === "name" || w.step === "login") return `Sign in to ${label}`;
      if (w.step === "done") return w.result.verb;
      return "Add provider";
    }

    function render() {
      const w = state.wizard;
      wizardTitle.textContent = titleFor(w);
      wizardBack.hidden = !w.history.length;
      delete wizardBack.dataset.locked;
      if (w.step === "login" && w.login.cancellable === false) lock(wizardBack);
      wizardBody.replaceChildren(...bodyFor(w));
      renderActions();
      wizardFeedbackSet("");
      wizardBody
        .querySelector(
          "input:not([type=radio]), select, input:checked, .choice:not(:disabled)",
        )
        ?.focus();
    }

    function bodyFor(w) {
      if (w.step === "kind") {
        const available = {
          account: w.providers.some((p) => p.oauth || p.device),
          key: w.providers.some((p) => p.kind === "api-key"),
          import: w.providers.length > 0,
        };
        return [
          el(
            "div",
            { class: "choice-list" },
            kinds.map(([kind, label, detail]) => {
              const button = choice(
                label,
                detail,
                available[kind] ? "" : "No providers",
                () => chooseKind(kind),
              );
              return available[kind] ? button : lock(button);
            }),
          ),
        ];
      }
      if (w.step === "provider") {
        const providers = w.providers
          .filter((p) =>
            w.kind === "key" ? p.kind === "api-key" : p.oauth || p.device,
          )
          .sort((a, b) => a.label.localeCompare(b.label));
        return [
          el(
            "div",
            { class: "choice-list" },
            providers.map((p) => {
              const count = savedCount(w, p.id);
              return choice(p.label, "", count ? `${count} saved` : "", () => {
                if (w.provider?.id !== p.id)
                  Object.assign(w, { name: "", method: "" });
                w.provider = p;
                go(w.kind === "key" ? "details" : "name");
              });
            }),
          ),
        ];
      }
      if (w.step === "name") {
        if (w.kind === "import") return [nameField(w)];
        return [
          el("div", { class: "wizard-fields" }, [nameField(w), methodField(w)]),
        ];
      }
      if (w.step === "details") {
        return [
          el("div", { class: "wizard-fields" }, [
            nameField(w),
            field(
              "API key",
              input("key", "", "password", {
                autocomplete: "new-password",
                required: "",
              }),
              "Saved only in the proxi credential store. It is never shown again.",
            ),
          ]),
        ];
      }
      if (w.step === "source") {
        return [
          el(
            "div",
            { class: "choice-list" },
            sources.map(([source, label, detail]) =>
              choice(label, detail, "", () => chooseSource(source)),
            ),
          ),
        ];
      }
      if (w.step === "path") {
        const provider = select("provider", w.importProvider, [
          ["", "Detect from file"],
          ...w.providers.map((p) => [p.id, p.label]),
        ]);
        return [
          el("div", { class: "wizard-fields" }, [
            field(
              "File path",
              input("path", w.path, "text", {
                autocomplete: "off",
                required: "",
                placeholder: "/path/to/login.json",
              }),
            ),
            field("Provider", provider),
            nameField(w),
          ]),
        ];
      }
      if (w.step === "login") return loginBody(w);
      return doneBody(w);
    }

    function loginBody(w) {
      const login = w.login;
      const box = el("div", { class: "login-status" });
      if (login.status === "pending") {
        if (login.method === "manual") {
          box.append(
            text(
              "p",
              "Open the sign-in page, then paste the full redirect URL.",
            ),
            signInLink(login),
            field(
              "Redirect URL",
              input("redirect", "", "text", {
                autocomplete: "off",
                required: "",
                placeholder: "http://localhost/…?code=…",
              }),
            ),
          );
        } else {
          box.append(
            text(
              "p",
              login.method === "device"
                ? "Open the sign-in page and enter this code."
                : "Continue sign-in in your browser.",
            ),
            signInLink(login),
          );
          if (login.user_code)
            box.append(
              el("code", { class: "user-code", text: login.user_code }),
            );
          box.append(
            text(
              "p",
              login.cancellable === false
                ? "Saving the account…"
                : "Waiting for provider sign-in…",
              { class: "muted" },
            ),
          );
        }
      } else if (login.status === "failed") {
        box.append(
          el("strong", { class: "problem", text: "Sign-in failed" }),
          text("p", login.error || "The provider did not complete sign-in."),
        );
      } else box.append(text("p", "Sign-in cancelled."));
      return [box];
    }
    const signInLink = (login) =>
      el("a", {
        href: login.url,
        target: "_blank",
        rel: "noopener noreferrer",
        text: "Open sign-in page",
      });

    function doneBody(w) {
      const { account, config, error } = w.result;
      const box = el("div", { class: "login-status" });
      box.append(
        el("dl", { class: "detail-list" }, [
          el("dt", { text: "Account" }),
          el("dd", { text: account.id || "—" }),
          ...(account.email
            ? [el("dt", { text: "Email" }), el("dd", { text: account.email })]
            : []),
          el("dt", { text: "Provider" }),
          el("dd", { text: providerLabel(w, account.provider) }),
          ...(account.shared_with
            ? [
                el("dt", { text: "Shared with" }),
                el("dd", { text: account.shared_with }),
              ]
            : []),
        ]),
      );
      // The account is saved; this only reports that the config or reload failed.
      const warning = error || config?.error;
      if (warning)
        box.append(
          el("p", { class: "warning", text: `Account saved. ${warning}` }),
        );
      return [box];
    }

    function renderActions() {
      const w = state.wizard;
      wizardActions.replaceChildren();
      let secondary = "";
      let primary = {
        name: w.kind === "import" ? "Import" : "Continue",
        details: "Add key",
        path: "Import",
        done: "Done",
      }[w.step];
      if (w.step === "login") {
        const login = w.login;
        if (login.status === "pending") {
          secondary = "Cancel sign-in";
          primary = login.method === "manual" ? "Submit redirect" : "";
        } else primary = "Try again";
      }
      if (secondary) {
        const button = el("button", {
          type: "button",
          class: "button secondary",
          text: secondary,
        });
        button.addEventListener("click", back);
        if (w.login?.cancellable === false) lock(button);
        wizardActions.append(button);
      }
      if (primary)
        wizardActions.append(
          el("button", { type: "submit", class: "button", text: primary }),
        );
      applyBusy();
    }

    function go(step) {
      const w = state.wizard;
      w.history.push(w.step);
      w.step = step;
      render();
    }
    function chooseKind(kind) {
      const w = state.wizard;
      if (w.kind !== kind) {
        // Switching branch drops everything entered for the previous one.
        Object.assign(w, {
          provider: null,
          name: "",
          method: "",
          source: "",
          path: "",
          importProvider: "",
        });
      }
      w.kind = kind;
      go(kind === "import" ? "source" : "provider");
    }
    function chooseSource(source) {
      const w = state.wizard;
      if (w.source !== source)
        Object.assign(w, { path: "", importProvider: "" });
      w.source = source;
      go(source === "file" ? "path" : "name");
    }

    async function back() {
      const w = state.wizard;
      if (!w || w.busy || !w.history.length) return;
      if (w.step === "login") {
        if (!(await cancelLogin(w))) return;
        // A login that finished while cancelling stays on its result.
        if (state.wizard !== w || w.step !== "login") return;
        w.login = null;
      }
      remember(w);
      w.step = w.history.pop();
      render();
    }

    async function requestClose() {
      const w = state.wizard;
      if (!w) return wizardDialog.close();
      if (w.busy) return;
      if (w.step === "login") {
        if (!(await cancelLogin(w))) return;
        if (state.wizard !== w || w.step !== "login") return;
      }
      wizardDialog.close();
    }

    function stopPolling(w) {
      clearInterval(w.timer);
      w.timer = 0;
    }

    async function startLogin(method) {
      const w = state.wizard;
      if (w.busy) return;
      setBusy(true);
      wizardFeedbackSet("Starting sign-in…");
      try {
        const login = await api("/logins", {
          method: "POST",
          body: { provider: w.provider.id, name: w.name || undefined, method },
        });
        if (state.wizard !== w) return;
        w.login = login;
        w.settled = false;
        go("login");
        w.timer = setInterval(() => pollLogin(w), 1400);
      } catch (error) {
        if (state.wizard === w) wizardFeedbackSet(error.message, "error");
      } finally {
        if (state.wizard === w) setBusy(false);
      }
    }

    // Merges a server status into the wizard. Only a change in what the user sees
    // re-renders the body, so a typed redirect URL survives polling.
    function applyLogin(w, next) {
      const before = w.login;
      w.login = { ...before, ...next };
      if (terminalStatus.includes(w.login.status)) stopPolling(w);
      if (w.login.status === "complete") {
        settleLogin(w);
        return;
      }
      if (
        w.login.status !== before.status ||
        w.login.error !== before.error ||
        w.login.cancellable !== before.cancellable
      ) {
        const redirect = $('input[name="redirect"]', wizardBody)?.value;
        render();
        const restored = $('input[name="redirect"]', wizardBody);
        if (restored && redirect) restored.value = redirect;
      }
    }
    function settleLogin(w) {
      if (w.settled) return;
      w.settled = true;
      loadProviders();
      w.result = {
        account: w.login.account || {},
        error: w.login.error,
        verb: "Signed in",
      };
      w.history = [];
      w.step = "done";
      render();
    }

    async function pollLogin(w) {
      const id = w.login?.id;
      if (state.wizard !== w || w.polling || w.login?.status !== "pending")
        return;
      w.polling = true;
      try {
        const next = await api(`/logins/${encodeURIComponent(id)}`);
        if (state.wizard === w && w.login?.id === id && w.step === "login")
          applyLogin(w, next);
      } catch (error) {
        if (state.wizard === w && w.login?.id === id) {
          // The server drops a sign-in after 15 minutes and on restart.
          if (error.status === 404) applyLogin(w, { status: "cancelled" });
          wizardFeedbackSet(error.message, "error");
        }
      } finally {
        w.polling = false;
      }
    }

    // Returns true when the login is no longer pending. The server answers with
    // the real outcome: a login that finished first stays finished.
    async function cancelLogin(w) {
      const login = w.login;
      if (!login || login.status !== "pending") return true;
      if (login.cancellable === false) {
        wizardFeedbackSet(
          "The account is being saved. Try again in a moment.",
          "error",
        );
        return false;
      }
      const path = `/logins/${encodeURIComponent(login.id)}`;
      setBusy(true);
      try {
        let result = await api(path, { method: "DELETE" });
        if (result.status === "complete" || result.status === "failed")
          result = { ...result, ...(await api(path)) };
        if (state.wizard !== w || w.login?.id !== login.id) return false;
        applyLogin(w, result);
        return result.status !== "pending";
      } catch (error) {
        if (error.status === 404) {
          // The server no longer knows this sign-in, so nothing is left to cancel.
          if (state.wizard === w && w.login?.id === login.id)
            applyLogin(w, { status: "cancelled" });
          return true;
        }
        if (state.wizard === w)
          wizardFeedbackSet(
            error.status === 409
              ? "The account is being saved. Try again in a moment."
              : error.message,
            "error",
          );
        return false;
      } finally {
        if (state.wizard === w) setBusy(false);
      }
    }

    async function submitRedirect(w) {
      const input = $('input[name="redirect"]', wizardBody);
      const redirect = input.value.trim();
      if (!redirect) {
        wizardFeedbackSet("Paste the full redirect URL first.", "error");
        return;
      }
      setBusy(true);
      try {
        await api(`/logins/${encodeURIComponent(w.login.id)}/complete`, {
          method: "POST",
          body: { redirect },
        });
        if (state.wizard === w) {
          input.value = "";
          wizardFeedbackSet("Redirect submitted. Waiting for account…");
        }
      } catch (error) {
        if (state.wizard === w) wizardFeedbackSet(error.message, "error");
      } finally {
        if (state.wizard === w) setBusy(false);
      }
    }

    async function saveAccount(w) {
      const body = { provider: w.provider?.id, name: w.name || undefined };
      let path = "/accounts";
      let verb = "API key saved";
      if (w.kind === "key") {
        body.key = $('input[name="key"]', wizardBody).value;
      } else {
        path = "/accounts/import";
        verb = "Imported";
        if (w.source === "file") {
          body.path = w.path;
          body.provider = w.importProvider || undefined;
        } else body.source = w.source;
      }
      setBusy(true);
      wizardFeedbackSet("Saving…");
      try {
        const result = await api(path, { method: "POST", body });
        loadProviders();
        if (state.wizard !== w) return;
        w.result = { account: result.account, config: result.config, verb };
        w.history = [];
        w.step = "done";
        render();
      } catch (error) {
        if (state.wizard === w) wizardFeedbackSet(error.message, "error");
      } finally {
        if (state.wizard === w) setBusy(false);
      }
    }

    $("#wizard-form").addEventListener("submit", (event) => {
      event.preventDefault();
      const w = state.wizard;
      if (!w || w.busy) return;
      if (w.step === "done") return wizardDialog.close();
      if (w.step === "login") {
        if (w.login.status === "pending") {
          if (w.login.method === "manual") submitRedirect(w);
        } else back();
        return;
      }
      remember(w);
      if (w.step === "path") {
        if (!w.path) return wizardFeedbackSet("Enter a file path.", "error");
        return saveAccount(w);
      }
      if (w.step === "name")
        return w.kind === "import" ? saveAccount(w) : startLogin(w.method);
      if (w.step === "details") {
        if (!$('input[name="key"]', wizardBody).value.trim())
          return wizardFeedbackSet("Enter an API key.", "error");
        saveAccount(w);
      }
    });
    $$("[data-close-wizard]").forEach((button) =>
      button.addEventListener("click", requestClose),
    );
    wizardBack.addEventListener("click", back);
    wizardDialog.addEventListener("cancel", (event) => {
      event.preventDefault();
      requestClose();
    });
    // Dropping the wizard also drops any typed key or redirect from the DOM.
    wizardDialog.addEventListener("close", () => {
      if (state.wizard) stopPolling(state.wizard);
      state.wizard = null;
      wizardBody.replaceChildren();
      wizardActions.replaceChildren();
      wizardFeedbackSet("");
    });
    $("#provider-add").addEventListener("click", async (event) => {
      const button = event.currentTarget;
      if (state.wizard || button.disabled) return;
      button.disabled = true;
      try {
        const data = await api("/providers");
        if (state.wizard) return;
        rememberProviders(data.providers);
        state.wizard = {
          step: "kind",
          history: [],
          providers: data.providers || [],
          accounts: data.accounts || [],
          kind: "",
          provider: null,
          name: "",
          method: "",
          source: "",
          path: "",
          importProvider: "",
          login: null,
          result: null,
          busy: false,
          polling: false,
          settled: false,
          timer: 0,
        };
        wizardDialog.showModal();
        render();
      } catch (error) {
        showError(error);
      } finally {
        button.disabled = false;
      }
    });
    async function loadQuota() {
      try {
        // Windows may have ended since the last visit.
        timelineState.historyKey = "";
        const [data] = await Promise.all([api("/quota"), loadProviderNames()]);
        renderQuota(data);
      } catch (e) {
        showError(e);
      }
    }
    // Window labels are "session", "week", or a length such as "5h" or "2d".
    const windowName = (label) =>
      label ? label[0].toUpperCase() + label.slice(1) : "Window";
    const timelineDefaults = {
      scale: "week",
      measure: "used",
      view: "timeline",
      offset: 0,
      history: null,
      historyKey: "",
      historyCtrl: null,
    };
    const timelineState = { ...timelineDefaults };
    const timelineOutput = $("#quota-timeline-output");
    // Weekly shows two weeks with today in the middle. 5-hour shows a day with now in the middle.
    function timelineRange(now) {
      if (timelineState.scale === "hours") {
        const hour = new Date(now);
        hour.setMinutes(0, 0, 0);
        const start =
          hour.getTime() + (timelineState.offset * 24 - 12) * HOUR_MS;
        return { start, end: start + DAY_MS };
      }
      const start = new Date(now.getFullYear(), now.getMonth(), now.getDate());
      start.setDate(start.getDate() - 7 + timelineState.offset * 14);
      const end = new Date(start);
      end.setDate(end.getDate() + 14);
      return { start: start.getTime(), end: end.getTime() };
    }
    // Ended windows come from recorded readings, so they need the quota history.
    async function loadTimelineHistory(start) {
      const window = timelineState.scale === "hours" ? "session" : "week";
      const key = `${window}:${start}`;
      if (timelineState.historyKey === key) return;
      timelineState.historyKey = key;
      timelineState.historyCtrl?.abort();
      const ctrl = new AbortController();
      timelineState.historyCtrl = ctrl;
      try {
        const data = await api(
          `/quota/history?${new URLSearchParams({ window, from: String(start) })}`,
          { signal: ctrl.signal },
        );
        if (timelineState.historyKey !== key) return;
        timelineState.history = { window, data };
        renderTimeline();
      } catch (error) {
        if (error.name !== "AbortError" && timelineState.historyKey === key)
          timelineState.historyKey = "";
      }
    }
    function renderTimeline(data = state.quota) {
      const root = $("#quota-timeline");
      if (!data) return;
      // Before the first subscription there is nothing to show, only accounts to add.
      root.hidden = !data.accounts.length;
      root.querySelectorAll("[data-account-view]").forEach((button) => {
        const selected = button.dataset.accountView === timelineState.view;
        button.classList.toggle("selected", selected);
        button.setAttribute("aria-pressed", String(selected));
      });
      timelineOutput.hidden = timelineState.view !== "timeline";
      root.querySelectorAll("[data-timeline-only]").forEach((node) => {
        node.hidden = timelineState.view !== "timeline";
      });
      $("#quota-table").hidden = timelineState.view !== "table";
      if (timelineState.view !== "timeline") return;
      const hours = timelineState.scale === "hours";
      const now = new Date();
      const { start, end } = timelineRange(now);
      const span = end - start;
      const position = (at) => ((at - start) / span) * 100;
      loadTimelineHistory(start);
      const history =
        timelineState.history?.window === (hours ? "session" : "week")
          ? timelineState.history.data
          : null;
      const output = el("div", {
        class: `timeline-grid ${hours ? "hours" : "week"}`,
      });
      const axis = el("div", { class: "timeline-axis", "aria-hidden": "true" });
      axis.append(
        el("div", { class: "timeline-identity-head", text: "Account" }),
      );
      const plotHead = el("div", { class: "timeline-plot timeline-axis-plot" });
      // Gridlines sit on day or three-hour boundaries.
      const lines = [];
      for (let i = 0; i <= (hours ? 8 : 14); i++) {
        const date = new Date(start);
        if (hours) date.setHours(date.getHours() + i * 3);
        else date.setDate(date.getDate() + i);
        lines.push(date.getTime());
      }
      const nowAt = now.getTime();
      const nowPosition = position(nowAt);
      const nowShown = nowPosition >= 0 && nowPosition <= 100;
      const todayIndex = hours
        ? -1
        : lines.findIndex((at, i) => at <= nowAt && nowAt < lines[i + 1]);
      const band = (cls) => {
        const node = el("span", { class: cls, "aria-hidden": "true" });
        node.style.left = `${position(lines[todayIndex])}%`;
        node.style.width = `${position(lines[todayIndex + 1]) - position(lines[todayIndex])}%`;
        return node;
      };
      if (todayIndex >= 0) plotHead.append(band("timeline-today"));
      if (hours) {
        lines.forEach((at, i) => {
          // The now marker owns its spot on the axis.
          if (nowShown && Math.abs(position(at) - nowPosition) < 4) return;
          const date = new Date(at);
          const edge =
            i === 0 ? " start" : i === lines.length - 1 ? " end" : "";
          const tick = el("span", {
            class: `timeline-tick-label${edge}`,
            text: `${pad(date.getHours())}:00`,
          });
          tick.style.left = `${position(at)}%`;
          plotHead.append(tick);
        });
        if (nowShown) {
          const marker = el("span", { class: "timeline-now" }, [
            el("span", { text: "Now" }),
          ]);
          marker.style.left = `${nowPosition}%`;
          plotHead.append(marker);
        }
      } else
        lines.slice(0, -1).forEach((at, i) => {
          const date = new Date(at);
          const day = el(
            "span",
            { class: `timeline-day${i === todayIndex ? " today" : ""}` },
            [
              el("span", { text: weekdays[date.getDay()] }),
              el("span", { text: fmtDayMonth(at) }),
            ],
          );
          day.style.left = `${position(at)}%`;
          day.style.width = `${position(lines[i + 1]) - position(at)}%`;
          plotHead.append(day);
        });
      axis.append(plotHead);
      output.append(axis);

      const inScale = (window) =>
        hours
          ? Number(window.length_seconds) <= 5 * 60 * 60 ||
            window.label === "session"
          : Number(window.length_seconds) > 5 * 60 * 60 &&
            window.label !== "session";
      const fmtWhen = (at) =>
        hours
          ? `${pad(new Date(at).getHours())}:${pad(new Date(at).getMinutes())}`
          : fmtDayMonth(at);
      // `remaining` is the server's figure, which the table also shows.
      const measure = (used, remaining = (1 - used) * 100) =>
        timelineState.measure === "used"
          ? `${Math.round(used * 100)}% used`
          : `${Math.round(remaining)}% left`;
      // Bars clipped to the range. Returns null for a window outside it.
      let earliest = Infinity;
      let latest = -Infinity;
      const bar = (from, to, cls, label, detail, used) => {
        earliest = Math.min(earliest, from);
        latest = Math.max(latest, to);
        const clippedStart = Math.max(from, start);
        const clippedEnd = Math.min(to, end);
        if (clippedEnd <= clippedStart) return null;
        const node = el("div", {
          class: `timeline-bar ${cls}`,
          title: detail,
          role: "img",
          "aria-label": detail,
        });
        node.style.left = `${position(clippedStart)}%`;
        node.style.width = `${((clippedEnd - clippedStart) / span) * 100}%`;
        const amount = timelineState.measure === "used" ? used : 1 - used;
        if (Number.isFinite(amount)) {
          const fill = el("span", { class: "timeline-bar-fill" });
          fill.style.width = `${Math.min(1, Math.max(0, amount)) * 100}%`;
          node.append(fill);
        }
        node.append(text("span", label, { class: "timeline-bar-label" }));
        return node;
      };

      const accounts = data.accounts || [];
      const groups = new Map();
      for (const account of accounts) {
        const provider = providerName(account.provider);
        if (!groups.has(provider)) groups.set(provider, []);
        groups.get(provider).push(account);
      }
      for (const [provider, members] of groups) {
        output.append(
          el("div", { class: "timeline-provider", text: provider }),
        );
        for (const account of members) {
          const who = account.email || account.id;
          const usage = account.usage;
          const windows = (usage?.observed ? usage.windows || [] : [])
            .map((window) => ({ ...window, reset: toMs(window.resets_at) }))
            .filter(
              (window) =>
                Number.isFinite(window.reset) &&
                window.reset > nowAt &&
                Number(window.length_seconds) > 0 &&
                inScale(window),
            )
            .sort((a, b) => a.length_seconds - b.length_seconds);
          const ended = (history?.ended || []).filter(
            (window) => window.account === account.id && inScale(window),
          );
          const rows = [];
          if (!usage?.observed) {
            rows.push({ label: "No current quota reading" });
          } else if (
            !windows.length &&
            account.provider === "anthropic-oauth" &&
            hours
          ) {
            rows.push({ label: "No active session" });
          } else if (!windows.length && !hours) {
            rows.push({ label: "No active weekly window" });
          } else if (!windows.length) {
            rows.push({ label: "No active quota window" });
          } else {
            rows.push(...windows);
          }
          // Ended windows belong to the row with the same length.
          const endedRow = Math.max(
            0,
            rows.findIndex((window) =>
              ended.some(
                (past) => past.length_seconds === window.length_seconds,
              ),
            ),
          );
          rows.forEach((window, index) => {
            const row = el("div", {
              class: `timeline-row${account.disabled ? " disabled" : ""}`,
            });
            row.append(
              el(
                "div",
                { class: "timeline-identity" },
                [
                  text("span", who, {
                    class: "timeline-account-name",
                    title: `${who} · ${account.id}`,
                  }),
                  account.disabled
                    ? text("span", "Disabled", { class: "timeline-disabled" })
                    : null,
                ].filter(Boolean),
              ),
            );
            const plot = el("div", { class: "timeline-plot" });
            if (todayIndex >= 0) plot.append(band("timeline-today"));
            for (const at of lines) {
              const line = el("span", {
                class: "timeline-gridline",
                "aria-hidden": "true",
              });
              line.style.left = `${position(at)}%`;
              plot.append(line);
            }
            if (nowShown) {
              const marker = el("span", {
                class: "timeline-now",
                "aria-hidden": "true",
              });
              marker.style.left = `${nowPosition}%`;
              plot.append(marker);
            }
            const bars = [];
            if (index === endedRow)
              for (const past of ended) {
                const length = Number(past.length_seconds) * 1000;
                bars.push(
                  bar(
                    past.resets_at - length,
                    past.resets_at,
                    "ended",
                    `Ended ${fmtWhen(past.resets_at)} · ${measure(past.used)}`,
                    `${windowName(hours ? "session" : "week")} · ${measure(past.used)} · ended ${fmtDate(past.resets_at, false)}`,
                    Number(past.used),
                  ),
                );
              }
            let note = window.label;
            if (typeof window.reset === "number") {
              const length = Number(window.length_seconds) * 1000;
              const used = Number(window.used);
              const remaining = Number(window.remaining_percent);
              const severity =
                remaining >= 70 ? "high" : remaining >= 30 ? "mid" : "low";
              const detail = `${windowName(window.label)} · ${measure(used, remaining)} · resets ${fmtDate(window.resets_at, false)} · updated ${fmtDate(usage.observed, false)}`;
              const current = bar(
                window.reset - length,
                window.reset,
                severity,
                `${measure(used, remaining)} · resets ${hours ? fmtWhen(window.reset) : fmtDayTime(window.reset)}`,
                detail,
                used,
              );
              bars.push(current);
              // The next window can start at the reset. Some vendors start it at the first request after that.
              bars.push(
                bar(
                  window.reset,
                  window.reset + length,
                  "next",
                  `Next · resets ${fmtWhen(window.reset + length)}`,
                  `${windowName(window.label)} · next window from ${fmtDate(window.resets_at, false)}, resets by ${fmtDate(window.reset + length, false)} at the earliest`,
                  NaN,
                ),
              );
              note =
                current &&
                (Math.min(window.reset, end) -
                  Math.max(window.reset - length, start)) /
                  span <
                  0.18
                  ? detail
                  : null;
            } else if (window.label === "No active session")
              plot.append(
                el("span", { class: "timeline-idle", "aria-hidden": "true" }),
              );
            plot.append(...bars.filter(Boolean));
            row.append(plot);
            if (note)
              row.append(
                text("span", note, {
                  class: "timeline-window-label",
                  title: note,
                }),
              );
            output.append(row);
          });
        }
      }
      timelineOutput.replaceChildren(output);
      $("#timeline-range").replaceChildren(
        rangeNav(
          "timeline",
          hours
            ? `${fmtDayTime(start).slice(4)} – ${fmtDayTime(end).slice(4)}`
            : `${fmtDayMonth(start)} – ${fmtDayMonth(end - 1)}`,
          {
            older:
              earliest < start ||
              (history?.earliest != null && history.earliest < start),
            newer: latest > end,
            today: timelineState.offset === 0,
          },
        ),
      );
      root.querySelectorAll("[data-timeline-scale]").forEach((button) => {
        const selected = button.dataset.timelineScale === timelineState.scale;
        button.classList.toggle("selected", selected);
        button.setAttribute("aria-pressed", String(selected));
      });
      root.querySelectorAll("[data-timeline-measure]").forEach((button) => {
        const selected =
          button.dataset.timelineMeasure === timelineState.measure;
        button.classList.toggle("selected", selected);
        button.setAttribute("aria-pressed", String(selected));
      });
    }
    $("#quota-timeline").addEventListener("click", (event) => {
      const button = event.target.closest("button");
      if (!button) return;
      if (button.dataset.timelineScale) {
        timelineState.scale = button.dataset.timelineScale;
        timelineState.offset = 0;
      } else if (button.dataset.timelineMeasure)
        timelineState.measure = button.dataset.timelineMeasure;
      else if (button.dataset.accountView)
        timelineState.view = button.dataset.accountView;
      else if (button.dataset.timelineNav === "today") timelineState.offset = 0;
      else if (button.dataset.timelineNav === "previous")
        timelineState.offset -= 1;
      else if (button.dataset.timelineNav === "next") timelineState.offset += 1;
      renderTimeline();
    });
    function renderUsageCell(cell, usage, provider) {
      const windows = (usage?.windows || [])
        .filter((window) => Date.parse(window.resets_at) > Date.now())
        .sort((a, b) => a.length_seconds - b.length_seconds);
      const list = el("div", { class: "usage-list" });
      const inactiveSession =
        usage?.observed &&
        provider === "anthropic-oauth" &&
        !windows.some((window) => window.label === "session");
      if (!usage?.observed)
        list.append(
          text("span", "No usage reading available", { class: "muted" }),
        );
      else if (!windows.length && !inactiveSession)
        list.append(
          text("span", "No active quota windows", { class: "muted" }),
        );
      if (inactiveSession)
        list.append(
          el("div", { class: "usage-row" }, [
            text("span", "Session", { class: "usage-label" }),
            el("span", { class: "meter", "aria-hidden": "true" }),
            text("span", "No active session", { class: "usage-reset" }),
          ]),
        );
      for (const window of usage?.observed ? windows : []) {
        const left = Number(window.remaining_percent);
        const fill = el("span", { class: "meter-fill" });
        fill.style.width = `${Math.min(100, Math.max(0, left))}%`;
        list.append(
          el("div", { class: "usage-row" }, [
            text("span", windowName(window.label), { class: "usage-label" }),
            el(
              "span",
              {
                class: `meter ${left >= 70 ? "high" : left >= 30 ? "mid" : "low"}`,
                "aria-hidden": "true",
              },
              [fill],
            ),
            text("span", `${window.remaining_percent}% left`, {
              class: "usage-left",
            }),
            text(
              "span",
              `resets ${fmtDate(window.resets_at, false)} · ${fmtRelative(window.resets_at)}`,
              { class: "usage-reset" },
            ),
          ]),
        );
      }
      const stamp = usage?.observed
        ? `Updated ${fmtDate(usage.observed)}`
        : usage?.polled
          ? `Last checked ${fmtDate(usage.polled)}`
          : "";
      if (stamp) list.append(text("span", stamp, { class: "usage-stamp" }));
      cell.replaceChildren(list);
    }
    function renderResetCell(cell, value) {
      cell.replaceChildren(
        text("span", value ? fmtDate(value, false) : "—", {
          class: "primary tabular",
        }),
      );
      if (value)
        cell.append(text("span", fmtRelative(value), { class: "sub" }));
    }
    function renderQuota(data) {
      state.quota = data;
      const rows = data.accounts.map((account) => {
        const usage = account.usage;
        const usageCell = el("td", { class: "usage-cell" });
        renderUsageCell(usageCell, usage, account.provider);
        const resetCell = el("td", { class: "quota-reset" });
        renderResetCell(resetCell, usage?.reset_expires_at);
        return tr([
          cell(account.email || account.id, providerName(account.provider), {
            class: "quota-account",
          }),
          usageCell,
          text("td", usage?.banked_resets ?? "—", { class: "num" }),
          resetCell,
        ]);
      });
      $("#quota-table").replaceChildren(
        table(
          [
            "Account",
            "Usage windows",
            ["Banked resets", "num"],
            "Reset expires",
          ],
          rows,
        ),
      );
      renderTimeline();
    }
    const configForm = $("#config-form");
    async function loadConfig() {
      if (!$("#config-content").childElementCount)
        $("#config-content").append(
          text("p", "Loading settings…", { class: "muted" }),
        );
      try {
        const config = await api("/config");
        // Edits keep the revision they started from, so saving over a newer file is refused.
        if (configForm.dataset.dirty === "true") return;
        state.config = config;
        renderConfig(config);
      } catch (e) {
        showError(e);
      }
    }
    function renderConfig(data) {
      const root = $("#config-content");
      const routing = data.routing || {};
      const banked = data.banked_resets || {};
      const accounts = data.accounts || [];
      // Shown unrounded so saving does not rewrite a setting such as 87.5.
      const percent = (value) => Number(((value ?? 0) * 100).toFixed(4));
      const server = data.server || {};
      const obs = data.observability || {};
      const keys = el("div", { class: "config-key-list" });
      (data.keys || []).forEach((k) => keys.append(keyRow(k.name, true)));
      const addKey = el("button", {
        type: "button",
        class: "button secondary small",
        text: "Add key",
      });
      addKey.addEventListener("click", () => {
        const row = keyRow("", false);
        keys.append(row);
        $("input", row).focus();
      });
      const levels = ["off", "error", "warn", "info", "debug", "trace"];
      // The file also accepts a full filter, which is kept as its own choice.
      if (server.log && !levels.includes(server.log)) levels.push(server.log);
      root.replaceChildren(
        el("div", { class: "settings-grid" }, [
          settings(
            "Routing",
            setting(
              "Strategy",
              "How a new session picks an account. Expiring first uses quota that would soon be lost at a reset.",
              select("routing.strategy", routing.strategy, [
                ["use-expiring", "Expiring first"],
                ["balanced", "Most room left"],
                ["fill-first", "One at a time, in order"],
                ["round-robin", "Take turns"],
              ]),
            ),
            setting(
              "Avoid busy accounts",
              "New sessions skip an account used past this, while another has room.",
              input(
                "routing.avoid_above",
                percent(routing.avoid_above),
                "number",
                { min: "0", max: "100", step: "any", required: "" },
              ),
              "%",
            ),
            setting(
              "Weekly pacing",
              "Prefer accounts that are not using their week faster than it passes.",
              toggle(
                "routing.weekly_pacing",
                routing.weekly_pacing,
                "routing-weekly-pacing",
              ),
            ),
            setting(
              "Attempts",
              "How many subscriptions one request tries, and then how many API keys.",
              input("routing.max_attempts", routing.max_attempts, "number", {
                min: "1",
                step: "1",
                required: "",
              }),
            ),
            setting(
              "Paid extra usage",
              "Claude extra usage or ChatGPT credits, once a plan limit is used up.",
              select("routing.extra_usage", routing.extra_usage, [
                ["never", "Never"],
                ["fallback", "When no plan has room"],
              ]),
            ),
            setting(
              "API keys",
              "Whether API keys serve requests when subscriptions cannot.",
              select("routing.api_keys", routing.api_keys, [
                ["fallback", "As a fallback"],
                ["off", "Never"],
              ]),
            ),
          ),
          settings(
            "Banked resets",
            setting(
              "Spend when quota runs out",
              "When an account reaches 100% and no other subscription has room.",
              toggle(
                "banked_resets.when_usage_exhausted",
                banked.when_usage_exhausted,
                "banked-when-exhausted",
              ),
            ),
            setting(
              "Only if the reset is farther than",
              "Otherwise proxi waits for the normal reset. For example 24h or 1d.",
              input(
                "banked_resets.redeem_if_reset_farther_than",
                banked.redeem_if_reset_farther_than,
                "text",
                { placeholder: "24h" },
              ),
            ),
            setting(
              "Spend before it expires",
              "In the last minutes before a banked reset would be lost.",
              toggle(
                "banked_resets.when_reset_expiring",
                banked.when_reset_expiring,
                "banked-when-expiring",
              ),
            ),
            setting(
              "Only if usage is at least",
              "0 spends it as soon as any quota has been used.",
              input(
                "banked_resets.before_expiry_above",
                percent(banked.before_expiry_above),
                "number",
                { min: "0", max: "100", step: "any", required: "" },
              ),
              "%",
            ),
            text("p", "A banked reset cannot be taken back once it is spent.", {
              class: "warning",
            }),
          ),
          settings(
            "Server",
            setting(
              "Listen address",
              "Where clients connect. A change needs a restart.",
              input("server.listen", server.listen),
            ),
            setting(
              "Log level",
              "How much the server log records.",
              select(
                "server.log",
                server.log,
                levels.map((level) => [level, level]),
              ),
            ),
            setting(
              "Trusted proxies",
              "Reverse proxies allowed to report the client address, as IPs or CIDRs separated by commas.",
              input(
                "observability.trusted_proxies",
                (obs.trusted_proxies || []).join(", "),
                "text",
                { placeholder: "None" },
              ),
            ),
          ),
          settings(
            "Request history",
            setting(
              "Keep for",
              "Older requests are deleted.",
              input(
                "observability.retention_days",
                obs.retention_days,
                "number",
                { min: "1", step: "1", required: "" },
              ),
              "days",
            ),
            setting(
              "Keep at most",
              "The oldest go first when there are more.",
              input("observability.max_requests", obs.max_requests, "number", {
                min: "1",
                step: "1",
                required: "",
              }),
              "requests",
            ),
            setting(
              "Capture content",
              "Also store what each request sent and received.",
              toggle(
                "observability.capture_content",
                obs.capture_content,
                "capture-content",
              ),
            ),
          ),
          ...(accounts.length
            ? [
                settings(
                  "Account priority",
                  el("p", {
                    class: "hint",
                    text: "Weight is the relative plan size, such as 4 for Max 20x next to 1 for Max 5x. Order is the position when accounts are used one at a time.",
                  }),
                  ...accounts.map(accountRow),
                ),
              ]
            : []),
          settings(
            "Client keys",
            el("p", {
              class: "hint",
              text: "What clients use to sign in to proxi. Saved keys stay hidden, and typing a new value replaces one.",
            }),
            keys,
            addKey,
          ),
        ]),
      );
      $("#config-feedback").textContent = "";
      $("#config-feedback").className = "feedback";
      configForm.dataset.dirty = "false";
    }
    function accountRow(account) {
      const who = account.email || account.id;
      const number = (key, label, attrs) =>
        el("label", {}, [
          text("span", label, { class: "muted" }),
          input(`account.${account.id}.${key}`, account[key], "number", {
            ...attrs,
            "aria-label": `${label} for ${who}`,
          }),
        ]);
      return el("div", { class: "setting" }, [
        el("div", { class: "setting-text" }, [
          text("p", who, { class: "setting-account" }),
          text("p", providerName(account.provider), { class: "hint" }),
        ]),
        el("div", { class: "setting-control" }, [
          number("weight", "Weight", { min: "0.1", step: "any", required: "" }),
          number("order", "Order", { step: "1", placeholder: "Auto" }),
        ]),
      ]);
    }
    function keyRow(name, existing) {
      const row = el("div", { class: "key-row" });
      const nameField = input("client-key-name", name, "text", {
        placeholder: "Key name",
        autocomplete: "off",
        "aria-label": "Key name",
      });
      const keyField = input("client-key-value", "", "password", {
        placeholder: existing ? "••••••••••••••••" : "Key value",
        autocomplete: "new-password",
        "aria-label": existing ? `New value for ${name}` : "Key value",
      });
      const remove = el("button", {
        type: "button",
        class: "icon-button",
        text: "×",
        title: "Remove",
        "aria-label": name ? `Remove key ${name}` : "Remove key row",
      });
      remove.addEventListener("click", () => {
        row.remove();
        configForm.dataset.dirty = "true";
      });
      row.append(nameField, keyField, remove);
      return row;
    }
    configForm.addEventListener("input", () => {
      configForm.dataset.dirty = "true";
      setFeedback($("#config-feedback"), "");
    });
    configForm.addEventListener("change", () => {
      configForm.dataset.dirty = "true";
    });
    let savingConfig = false;
    configForm.addEventListener("submit", async (event) => {
      event.preventDefault();
      if (savingConfig || !state.config) return;
      const f = new FormData(configForm);
      const current = state.config;
      const enablingExhausted =
        f.has("banked_resets.when_usage_exhausted") &&
        !current.banked_resets?.when_usage_exhausted;
      const enablingExpiring =
        f.has("banked_resets.when_reset_expiring") &&
        !current.banked_resets?.when_reset_expiring;
      if (
        (enablingExhausted || enablingExpiring) &&
        !confirm(
          "Automatic banked reset spending is irreversible once used. Save this setting?",
        )
      )
        return;
      const routing = {};
      for (const key of [
        "strategy",
        "avoid_above",
        "weekly_pacing",
        "extra_usage",
        "api_keys",
        "max_attempts",
      ])
        routing[key] =
          key === "max_attempts"
            ? Number(f.get(`routing.${key}`))
            : key === "avoid_above"
              ? Number(f.get(`routing.${key}`)) / 100
              : key === "weekly_pacing"
                ? f.has(`routing.${key}`)
                : f.get(`routing.${key}`);
      const banked_resets = {};
      for (const key of [
        "when_usage_exhausted",
        "redeem_if_reset_farther_than",
        "when_reset_expiring",
        "before_expiry_above",
      ])
        banked_resets[key] =
          key === "before_expiry_above"
            ? Number(f.get(`banked_resets.${key}`)) / 100
            : key === "when_usage_exhausted" || key === "when_reset_expiring"
              ? f.has(`banked_resets.${key}`)
              : f.get(`banked_resets.${key}`);
      const accounts = (current.accounts || []).map((a) => ({
        id: a.id,
        weight: Number(f.get(`account.${a.id}.weight`)),
        order:
          f.get(`account.${a.id}.order`) === ""
            ? null
            : Number(f.get(`account.${a.id}.order`)),
      }));
      const keyRows = $$(".key-row", configForm);
      const keys = [];
      for (const row of keyRows) {
        const name = $('input[name="client-key-name"]', row).value.trim();
        const key = $('input[name="client-key-value"]', row).value;
        if (!name && !key) continue;
        keys.push({ name, key: key || undefined });
      }
      const observability = {
        capture_content: f.has("observability.capture_content"),
        retention_days: Number(f.get("observability.retention_days")),
        max_requests: Number(f.get("observability.max_requests")),
        trusted_proxies: String(f.get("observability.trusted_proxies") || "")
          .split(",")
          .map((x) => x.trim())
          .filter(Boolean),
      };
      const body = {
        revision: current.revision,
        routing,
        banked_resets,
        accounts,
        server: { listen: f.get("server.listen"), log: f.get("server.log") },
        keys,
        observability,
      };
      savingConfig = true;
      const submit = $('button[type="submit"]', configForm);
      if (submit) submit.disabled = true;
      try {
        state.config = await api("/config", { method: "PUT", body });
        configForm.dataset.dirty = "false";
        renderConfig(state.config);
        const restart = state.config.restart_required || [];
        setFeedback(
          $("#config-feedback"),
          restart.length
            ? `Settings saved. Restart required: ${restart.join(", ")}.`
            : "Settings saved.",
          "success",
        );
      } catch (e) {
        if (e.status === 409)
          setFeedback(
            $("#config-feedback"),
            "Settings changed elsewhere. Reload this page to load the latest revision.",
            "error",
          );
        else setFeedback($("#config-feedback"), e.message, "error");
      } finally {
        savingConfig = false;
        const btn = $('button[type="submit"]', configForm);
        if (btn) btn.disabled = false;
      }
    });
    const REQUEST_PAGE = 50;
    const REQUEST_MAX = 500;
    const requests = {
      gen: 0,
      ctrl: null,
      busy: false,
      loaded: false,
      available: true,
      rows: [],
      older: false,
      head: true,
      search: "",
      failed: false,
      burst: 0,
      timer: 0,
      detailTimer: 0,
      debounce: 0,
      frame: 0,
      error: "",
    };
    const requestOutput = $("#requests-output");
    const requestBody = $("#requests-rows");
    const requestGap = () =>
      requestOutput.scrollHeight -
      requestOutput.scrollTop -
      requestOutput.clientHeight;
    // One line per request. Values that do not fit are cut and keep their full
    // text in the title; the details dialog shows every field and attempt.
    function requestCells(data) {
      const plain = (value, attrs = {}) =>
        text("td", value, {
          ...attrs,
          title: value == null || value === "" || value === "—" ? null : value,
        });
      const status = el(
        "td",
        { title: data.status == null ? null : `HTTP ${data.status}` },
        [
          statusText(
            outcomeName(data.outcome),
            outcomeTone(data.outcome, data.status),
          ),
        ],
      );
      // Only failures repeat the HTTP code; it is the useful part of an error.
      if (data.status >= 400)
        status.append(text("span", data.status, { class: "sub tabular" }));
      const device = plain(data.device);
      if (data.tailscale_user)
        device.title = [data.device, data.tailscale_user]
          .filter(Boolean)
          .join(" · ");
      const client = plain(data.client);
      if (data.user_agent) client.title = data.user_agent;
      const attempts = data.attempts || [];
      const last = attempts[attempts.length - 1];
      const provider = plain(last && providerName(last.provider));
      if (last) provider.title = last.provider;
      const account = plain(last?.account);
      if (attempts.length > 1) {
        account.append(
          text("span", `×${attempts.length}`, { class: "sub tabular" }),
        );
        account.title = `${last.account || "—"} · ${attempts.length} attempts`;
      }
      const tokens =
        data.input_tokens == null && data.output_tokens == null
          ? "—"
          : `${fmtCount(data.input_tokens)} / ${fmtCount(data.output_tokens)}`;
      const id = el("td", {}, [
        el("button", {
          type: "button",
          class: "link-button request-id",
          "data-detail": data.id,
          title: data.id,
          "aria-label": `Details for request ${data.id}`,
          text: data.id,
        }),
      ]);
      return [
        plain(fmtDate(data.started_at), { class: "tabular" }),
        status,
        device,
        plain(data.client_ip, { class: "mono" }),
        client,
        plain(data.model),
        provider,
        account,
        plain(fmtMs(data.duration_ms), { class: "num" }),
        plain(fmtMs(data.first_output_ms), { class: "num" }),
        plain(tokens, { class: "num" }),
        plain(fmtRequestCost(data.estimated_usd), { class: "num" }),
        id,
      ];
    }
    // The details dialog shows every field of one request and follows its live
    // updates while it stays open.
    const requestDialog = $("#request-dialog");
    let requestDetailId = "";
    let requestDetailGen = 0;
    let requestDetailCtrl = null;
    let requestDetailSnapshot = "";
    function clearRequestDetail() {
      clearInterval(requests.detailTimer);
      requestDetailGen++;
      requestDetailCtrl?.abort();
      requestDetailCtrl = null;
      requestDetailId = "";
      requestDetailSnapshot = "";
      $("#request-detail").replaceChildren();
    }
    function requestDetailError(message) {
      if (!requestDialog.open) return;
      const box = $("#request-detail");
      let error = $("#request-detail-error");
      if (!error) {
        error = el("p", {
          id: "request-detail-error",
          class: "feedback error",
          role: "status",
        });
        box.append(error);
      }
      error.textContent = message;
    }
    async function loadRequestDetail() {
      const id = requestDetailId;
      if (!id || !requestDialog.open || requestDetailCtrl || document.hidden)
        return;
      const gen = requestDetailGen;
      const ctrl = new AbortController();
      requestDetailCtrl = ctrl;
      try {
        const result = await api(`/requests/${encodeURIComponent(id)}`, {
          signal: ctrl.signal,
        });
        if (
          gen !== requestDetailGen ||
          id !== requestDetailId ||
          !requestDialog.open
        )
          return;
        $("#request-detail-error")?.remove();
        const snapshot = JSON.stringify(result);
        if (snapshot !== requestDetailSnapshot) {
          requestDetailSnapshot = snapshot;
          renderRequestDetail(result.request, result);
        } else if (result.request.outcome !== "in_progress") {
          // A finished request that read the same twice has no more log lines to come.
          clearInterval(requests.detailTimer);
        }
      } catch (error) {
        if (
          gen !== requestDetailGen ||
          id !== requestDetailId ||
          !requestDialog.open ||
          error.name === "AbortError"
        )
          return;
        requestDetailError(error.message);
      } finally {
        if (requestDetailCtrl === ctrl) requestDetailCtrl = null;
      }
    }
    function renderRequestDetail(data, detail = {}) {
      const yesNo = (value) => (value == null ? "—" : value ? "Yes" : "No");
      const reasons = {
        new_session: "New session",
        reused: "Same account",
        billing_tier: "Subscription available",
        unavailable: "Previous account unavailable",
        failover: "Switched after failure",
        attempt_limit: "Attempt limit reached",
        cooldown: "Account cooling down",
        quota: "Quota exhausted",
        disabled: "Account disabled",
        token_refresh: "Credentials refreshed",
        server_error: "Upstream server error",
        repair: "Request adjusted for upstream",
      };
      const fields = [
        ["Request ID", data.id, "mono select"],
        ["Started", fmtDate(data.started_at)],
        ["Status", outcomeName(data.outcome)],
        ["HTTP status", data.status],
        ["Device", data.device],
        ["IP address", data.client_ip, "mono"],
        ["Client key", data.client],
        ["Session hash", data.session_id, "mono"],
        ["Session routing", reasons[data.affinity?.reason]],
        ["Previous account", data.affinity?.previous_account],
        ["Tailscale user", data.tailscale_user],
        ["User agent", data.user_agent, "mono"],
        ["Model", data.model],
        ["Endpoint", data.path, "mono"],
        ["Transport", data.transport],
        ["Operation", data.operation],
        ["Streaming", yesNo(data.stream)],
        ["Duration", fmtMs(data.duration_ms)],
        ["First token", fmtMs(data.first_output_ms)],
        ["Input tokens", fmtCount(data.input_tokens)],
        ["Output tokens", fmtCount(data.output_tokens)],
        ["Cache read tokens", fmtCount(data.cache_read_tokens)],
        ["Cache write tokens", fmtCount(data.cache_write_tokens)],
        ["Estimated cost", fmtRequestCost(data.estimated_usd)],
      ];
      const list = el("dl", { class: "detail-list" });
      for (const [label, value, kind] of fields)
        list.append(
          text("dt", label),
          text("dd", value, { class: kind || null }),
        );
      const attempts = (data.attempts || []).map((a) =>
        tr([
          text("td", a.number, { class: "num" }),
          cell(
            providerName(a.provider),
            a.provider === providerName(a.provider) ? "" : a.provider,
          ),
          text("td", a.account),
          text("td", a.model),
          el("td", { class: "nowrap" }, [
            statusText(
              outcomeName(a.outcome),
              outcomeTone(a.outcome, a.status),
            ),
          ]),
          text("td", a.status, { class: "num" }),
          text("td", fmtMs(a.duration_ms), { class: "num" }),
          text("td", fmtCount(a.cache_write_tokens), { class: "num" }),
          text(
            "td",
            a.prefix_reused == null ? "—" : `${a.prefix_reused} segments`,
            { class: "num" },
          ),
          cell(a.prefix_changed),
        ]),
      );
      const safeValue = (value) => {
        if (value == null) return "";
        return typeof value === "string" ? value : JSON.stringify(value);
      };
      const words = (value) =>
        String(value || "")
          .replaceAll("_", " ")
          .replace(/([a-z])([A-Z])/g, "$1 $2");
      const timelineItems = [];
      const addTimeline = (at, label, detailText, tone = "", extra = null) =>
        timelineItems.push({
          at: Number(at) || 0,
          label,
          detailText,
          tone,
          extra,
        });
      addTimeline(0, "Request started", fmtDate(data.started_at));
      for (const event of detail.events || []) {
        const info = event.data || {};
        if (event.kind === "routing") {
          const ranking = (info.ranking || []).map((candidate) =>
            tr([
              text("td", candidate.account),
              text(
                "td",
                candidate.priority === 0
                  ? "Subscription"
                  : candidate.priority === 1
                    ? "API key"
                    : "—",
              ),
              text(
                "td",
                ["Available", "Near limit", "Extra usage"][candidate.bucket] ||
                  "—",
              ),
              text(
                "td",
                candidate.score == null
                  ? "—"
                  : Number(candidate.score).toFixed(4),
                { class: "num" },
              ),
              text("td", info.strategy === "FillFirst" ? "—" : candidate.busy, {
                class: "num",
              }),
            ]),
          );
          const skipped = (info.skipped || []).map(
            (candidate) =>
              `${candidate.account}: ${reasons[candidate.reason] || words(candidate.reason)}${candidate.retry_after_seconds != null ? ` · retry in ${fmtMs(candidate.retry_after_seconds * 1000)}` : ""}`,
          );
          addTimeline(
            event.elapsed_ms,
            "Accounts ranked",
            [
              words(info.strategy),
              (info.candidates || []).join(" → "),
              ...skipped,
            ]
              .filter(Boolean)
              .join(" · "),
            "",
            ranking.length
              ? table(
                  [
                    "Account",
                    "Tier",
                    "Usage",
                    ["Score", "num"],
                    ["In flight", "num"],
                  ],
                  ranking,
                  "",
                )
              : null,
          );
          continue;
        }
        const labels = {
          affinity: "Session routing",
          retry: "Retry",
          failover: "Failover",
          account_skipped: "Account skipped",
          cooldown_probe: "Checking cooldown",
        };
        const description = [
          info.account,
          info.previous_account && `Previous: ${info.previous_account}`,
          reasons[info.reason] || words(info.reason),
          info.status && `HTTP ${info.status}`,
          info.retry_after_seconds != null &&
            `Retry in ${fmtMs(info.retry_after_seconds * 1000)}`,
        ]
          .filter(Boolean)
          .join(" · ");
        addTimeline(
          event.elapsed_ms,
          labels[event.kind] || words(event.kind),
          description,
        );
      }
      for (const attempt of data.attempts || []) {
        const elapsed = attempt.started_at
          ? new Date(attempt.started_at).getTime() -
            new Date(data.started_at).getTime()
          : 0;
        addTimeline(
          elapsed,
          `Attempt ${attempt.number} started`,
          `${providerName(attempt.provider)} · ${attempt.account || "—"} · ${attempt.model || "—"}${attempt.upstream_request_id ? ` · ${attempt.upstream_request_id}` : ""}`,
        );
        if (attempt.first_output_ms != null)
          addTimeline(
            elapsed + attempt.first_output_ms,
            `Attempt ${attempt.number} first token`,
            fmtMs(attempt.first_output_ms),
          );
        if (attempt.duration_ms != null)
          addTimeline(
            elapsed + attempt.duration_ms,
            `Attempt ${attempt.number} ended`,
            `${outcomeName(attempt.outcome)}${attempt.status ? ` · HTTP ${attempt.status}` : ""}${attempt.error ? ` · ${attempt.error}` : ""}`,
            outcomeTone(attempt.outcome, attempt.status),
          );
      }
      if (data.first_output_ms != null)
        addTimeline(
          data.first_output_ms,
          "First token",
          fmtMs(data.first_output_ms),
        );
      if (data.duration_ms != null)
        addTimeline(
          data.duration_ms,
          "Request ended",
          `${outcomeName(data.outcome)} · ${fmtMs(data.duration_ms)}`,
          outcomeTone(data.outcome, data.status),
        );
      const logKeys = new Set([
        "provider",
        "account",
        "status",
        "outcome",
        "attempt",
      ]);
      for (const line of detail.logs || []) {
        const fields = Object.entries(line.fields || {})
          .filter(([key]) => logKeys.has(key))
          .map(([key, value]) => `${key}=${safeValue(value)}`)
          .join(" · ");
        const elapsed =
          new Date(line.at).getTime() - new Date(data.started_at).getTime();
        addTimeline(
          elapsed,
          `Server ${String(line.level || "info").toUpperCase()}`,
          [safeValue(line.fields?.message), fields, line.target]
            .filter(Boolean)
            .join(" · "),
          String(line.level).toLowerCase() === "error"
            ? "bad"
            : String(line.level).toLowerCase() === "warn"
              ? "warn"
              : "",
        );
      }
      timelineItems.sort((a, b) => a.at - b.at);
      const timeline = el("ol", { class: "request-timeline" });
      for (const item of timelineItems)
        timeline.append(
          el("li", { class: item.tone }, [
            text("time", fmtMs(item.at), { class: "tabular" }),
            el("strong", { text: item.label }),
            el("div", { class: "timeline-detail" }, [
              text("span", item.detailText),
              ...(item.extra ? [item.extra] : []),
            ]),
          ]),
        );
      if (detail.logs_truncated)
        timeline.append(
          text("li", "Showing the first 500 linked server log entries.", {
            class: "muted",
          }),
        );
      $("#request-detail").replaceChildren(
        list,
        el("h3", { text: "Upstream attempts" }),
        table(
          [
            ["#", "num"],
            "Provider",
            "Account",
            "Model",
            "Outcome",
            ["HTTP", "num"],
            ["Duration", "num"],
            ["Cache write", "num"],
            ["Prefix reused", "num"],
            "Prefix changed at",
          ],
          attempts,
          "No upstream attempt yet.",
        ),
        el("h3", { text: "Timeline" }),
        timeline,
      );
    }
    requestBody.addEventListener("click", (event) => {
      const id = event.target.closest("[data-detail]")?.dataset.detail;
      const row = id && requests.rows.find((r) => r.id === id);
      if (!row) return;
      clearRequestDetail();
      requestDetailId = id;
      requestDialog.showModal();
      renderRequestDetail(row.data);
      // The timer follows the request until it finishes.
      clearInterval(requests.detailTimer);
      requests.detailTimer = setInterval(loadRequestDetail, 2000);
      loadRequestDetail();
    });
    requestDialog.addEventListener("close", () => {
      if (!requestDialog.open) clearRequestDetail();
    });
    requestDialog.addEventListener("cancel", clearRequestDetail);
    $("[data-close-request]").addEventListener("click", () => {
      clearRequestDetail();
      requestDialog.close();
    });
    function requestRow(data) {
      return {
        id: data.id,
        cursor: data.cursor,
        data,
        node: el("tr", {}, requestCells(data)),
      };
    }
    function requestAnchor() {
      const { rows } = requests;
      if (!rows.length) return null;
      const top = requestOutput.getBoundingClientRect().top;
      const threshold = top + $("thead", requestOutput).offsetHeight;
      let lo = 0;
      let hi = rows.length;
      while (lo < hi) {
        const mid = (lo + hi) >> 1;
        if (rows[mid].node.getBoundingClientRect().bottom > threshold) hi = mid;
        else lo = mid + 1;
      }
      const row = rows[lo];
      return (
        row && {
          node: row.node,
          offset: row.node.getBoundingClientRect().top - top,
        }
      );
    }
    function restoreRequestAnchor(anchor) {
      if (anchor?.node.isConnected)
        requestOutput.scrollTop +=
          anchor.node.getBoundingClientRect().top -
          requestOutput.getBoundingClientRect().top -
          anchor.offset;
    }
    function requestState() {
      let message;
      if (requests.error) message = requests.error;
      else if (!requests.loaded) message = "Loading requests…";
      else if (!requests.available) message = "Request log is not available.";
      else if (!requests.rows.length) message = "No matching requests.";
      else {
        const running = requests.rows.filter(
          ({ data }) => data.outcome === "in_progress",
        ).length;
        message = `${requests.rows.length} loaded${running ? ` · ${running} running` : ""}${requests.head ? " · live" : " · more above"}${requests.older ? " · more below" : ""}`;
      }
      $("#requests-state").textContent = message;
      $("#requests-state").dataset.live = String(
        requests.loaded &&
          requests.available &&
          !requests.error &&
          requests.head,
      );
    }
    // Rows are newest first. Both edges remain reachable after trimming the
    // window; only readers at the top follow new arrivals.
    function requestWanted(live) {
      if (!requests.loaded) return live ? "initial" : null;
      if (!requests.available) return null;
      const top = requestOutput.scrollTop <= 80;
      if (top && !requests.head) return "after";
      if (requestGap() <= 80 && requests.older) return "before";
      if (
        live &&
        requests.head &&
        (top || requests.rows.length + REQUEST_PAGE <= REQUEST_MAX)
      )
        // A request fails after it starts, so a new failure can belong below the newest row.
        return requests.failed ? "refresh" : "after";
      return null;
    }
    function pumpRequests(live) {
      if (
        state.tab !== "logs" ||
        state.logView !== "requests" ||
        requests.busy ||
        document.hidden ||
        requests.burst >= 5
      )
        return;
      const kind = requestWanted(live);
      if (kind) {
        requests.burst++;
        fetchRequests(kind);
      }
    }
    async function fetchRequests(kind) {
      const { gen, rows } = requests;
      if (!rows.length) kind = "initial";
      const params = new URLSearchParams({ limit: String(REQUEST_PAGE) });
      if (requests.search) params.set("search", requests.search);
      if (requests.failed) params.set("status", "failed");
      if (kind === "before") params.set("before", rows[rows.length - 1].cursor);
      if (kind === "after") params.set("after", rows[0].cursor);
      requests.busy = true;
      requests.ctrl = new AbortController();
      try {
        const data = await api(`/requests?${params}`, {
          signal: requests.ctrl.signal,
        });
        if (gen !== requests.gen) return;
        requests.error = "";
        applyRequests(kind, data);
      } catch (e) {
        if (gen !== requests.gen || e.name === "AbortError") return;
        requests.error = e.message;
        requestState();
        requests.busy = false;
        return;
      }
      if (gen !== requests.gen) return;
      requests.busy = false;
      pumpRequests(false);
    }
    function applyRequests(kind, page) {
      const { rows } = requests;
      const stick =
        !requests.loaded || (kind !== "before" && requestOutput.scrollTop <= 8);
      const anchor = stick ? null : requestAnchor();
      requests.loaded = true;
      requests.available = !!page.available;
      const ids = new Set(rows.map((row) => row.id));
      const fresh = (page.requests || [])
        .filter((data) => !ids.has(data.id))
        .map(requestRow);
      const fragment = document.createDocumentFragment();
      for (const row of fresh) fragment.append(row.node);
      if (kind === "before") {
        requestBody.append(fragment);
        rows.push(...fresh);
        requests.older = !!page.has_older;
        if (rows.length > REQUEST_MAX) {
          for (const row of rows.splice(0, rows.length - REQUEST_MAX))
            row.node.remove();
          requests.head = false;
        }
      } else {
        if (kind === "refresh") {
          // A full page of new rows does not reach the loaded ones, so they would leave a gap.
          if (page.has_older && fresh.length === page.requests.length) {
            for (const row of rows.splice(0)) row.node.remove();
            requests.older = true;
          }
          rows.push(...fresh);
          rows.sort(
            (a, b) =>
              toMs(b.data.started_at) - toMs(a.data.started_at) ||
              (a.id < b.id ? 1 : -1),
          );
          if (fresh.length) requestBody.append(...rows.map((row) => row.node));
        } else {
          requestBody.prepend(fragment);
          rows.unshift(...fresh);
        }
        requests.head = !page.has_more;
        if (kind === "initial") requests.older = !!page.has_older;
        if (rows.length > REQUEST_MAX) {
          for (const row of rows.splice(REQUEST_MAX)) row.node.remove();
          requests.older = true;
        }
      }
      if (stick) requestOutput.scrollTop = 0;
      else restoreRequestAnchor(anchor);
      requestState();
    }
    async function requestTick() {
      if (
        state.tab !== "logs" ||
        state.logView !== "requests" ||
        requests.busy ||
        document.hidden
      )
        return;
      requests.burst = 0;
      const { gen } = requests;
      const ids = requests.rows
        .filter(({ data }) => data.outcome === "in_progress")
        .map(({ id }) => id);
      // A long-running request can be older than every page we just loaded.
      // Refresh its ID directly instead of expecting it in the newest page.
      if (ids.length) {
        requests.busy = true;
        requests.ctrl = new AbortController();
        requests.burst++;
        try {
          const result = await api("/requests/updates", {
            method: "POST",
            body: { ids },
            signal: requests.ctrl.signal,
          });
          if (gen !== requests.gen) return;
          const anchor = requestAnchor();
          const updates = new Map(
            result.requests.map((data) => [data.id, data]),
          );
          for (const row of requests.rows) {
            const data = updates.get(row.id);
            if (data && JSON.stringify(data) !== JSON.stringify(row.data)) {
              row.data = data;
              row.node.replaceChildren(...requestCells(data));
            }
          }
          restoreRequestAnchor(anchor);
          requests.error = "";
          requestState();
        } catch (e) {
          if (gen !== requests.gen || e.name === "AbortError") return;
          requests.error = e.message;
          requestState();
        }
        if (gen !== requests.gen) return;
        requests.busy = false;
      }
      pumpRequests(true);
    }
    function resetRequests() {
      requests.gen++;
      requests.ctrl?.abort();
      requests.busy = false;
      requests.loaded = false;
      requests.available = true;
      requests.rows = [];
      requests.older = false;
      requests.head = true;
      requests.error = "";
      requests.burst = 0;
      requests.search = $("#requests-search").value.trim();
      requests.failed = $("#requests-status").value === "failed";
      requestBody.replaceChildren();
      requestOutput.scrollTop = 0;
      requestState();
    }
    function startRequests() {
      resetRequests();
      requests.timer = setInterval(requestTick, 2000);
      pumpRequests(true);
      // Rows drawn before provider labels arrive show raw provider IDs.
      if (!providerNames.size)
        loadProviderNames().then(() => {
          if (
            state.tab !== "logs" ||
            state.logView !== "requests" ||
            !providerNames.size
          )
            return;
          const anchor = requestAnchor();
          for (const row of requests.rows)
            row.node.replaceChildren(...requestCells(row.data));
          restoreRequestAnchor(anchor);
        });
    }
    function stopRequests() {
      clearRequestDetail();
      if (requestDialog.open) requestDialog.close();
      clearInterval(requests.timer);
      clearInterval(requests.detailTimer);
      clearTimeout(requests.debounce);
      cancelAnimationFrame(requests.frame);
      requests.frame = 0;
      resetRequests();
    }
    requestOutput.addEventListener(
      "scroll",
      () => {
        if (requests.frame) return;
        requests.frame = requestAnimationFrame(() => {
          requests.frame = 0;
          pumpRequests(false);
        });
      },
      { passive: true },
    );
    $("#requests-search").addEventListener("input", () => {
      clearTimeout(requests.debounce);
      requests.debounce = setTimeout(() => {
        if ($("#requests-search").value.trim() === requests.search) return;
        resetRequests();
        pumpRequests(true);
      }, 300);
    });
    $("#requests-status").addEventListener("change", () => {
      resetRequests();
      pumpRequests(true);
    });
    // Log viewer. `rows` is a window of at most LOG_MAX consecutive log lines.
    // Scrolling near the top loads older pages and near the bottom loads newer
    // ones; rows pushed out of the window stay reachable through the cursors of
    // the rows that remain. `tail` is true while the last row is the newest line
    // seen, and only then does the view follow new lines at the bottom.
    const LOG_PAGE = 200;
    const LOG_MAX = 1000;
    const LOG_EDGE = 80;
    const LOG_BURST = 5;
    const logs = {
      gen: 0,
      ctrl: null,
      busy: false,
      loaded: false,
      available: true,
      rows: [],
      older: false,
      tail: true,
      level: "",
      search: "",
      burst: 0,
      timer: 0,
      debounce: 0,
      frame: 0,
      error: "",
    };
    const logOutput = $("#logs-output");
    const logGap = () =>
      logOutput.scrollHeight - logOutput.scrollTop - logOutput.clientHeight;
    function logRow(line) {
      const level = String(line.level || "info").toUpperCase();
      const row = el("div", {
        class: "log-line",
        "data-level": level.toLowerCase(),
      });
      const timestamp = line.at ? fmtDate(line.at) : "";
      // The message leads; the other fields follow as key=value pairs.
      const { message, ...rest } = line.fields || {};
      const fields = Object.entries(rest)
        .map(
          ([k, v]) => `${k}=${typeof v === "string" ? v : JSON.stringify(v)}`,
        )
        .join(" ");
      const body = el("span", { class: "log-body" });
      if (line.request_id)
        body.append(
          el("span", { class: "log-request", text: `[${line.request_id}] ` }),
        );
      if (message != null)
        body.append(
          el("span", {
            class: "log-message",
            text:
              typeof message === "string" ? message : JSON.stringify(message),
          }),
        );
      if (fields)
        body.append(
          el("span", {
            class: "log-fields",
            text: `${message != null ? " " : ""}${fields}`,
          }),
        );
      row.append(
        el("span", { class: "log-time", text: `${timestamp} ` }),
        el("span", { class: "level", text: level }),
        " ",
        body,
      );
      return { id: line.id, node: row };
    }
    // The first row that is at least partly visible, with its offset from the
    // top edge. Restoring that offset keeps the reader's place when rows change
    // above it.
    function logAnchor() {
      const { rows } = logs;
      let lo = 0;
      let hi = rows.length - 1;
      while (lo < hi) {
        const mid = (lo + hi) >> 1;
        const { node } = rows[mid];
        if (node.offsetTop + node.offsetHeight > logOutput.scrollTop) hi = mid;
        else lo = mid + 1;
      }
      const node = rows[lo]?.node;
      return node && { node, offset: node.offsetTop - logOutput.scrollTop };
    }
    function restoreLogAnchor(anchor) {
      if (anchor?.node.isConnected)
        logOutput.scrollTop = anchor.node.offsetTop - anchor.offset;
    }
    function logState() {
      const box = $("#logs-state");
      if (logs.error) box.textContent = logs.error;
      else if (!logs.loaded) box.textContent = "Loading server log…";
      else if (!logs.available)
        box.textContent = "Server log is not available.";
      else if (!logs.rows.length) box.textContent = "No matching log lines.";
      else
        box.textContent = `${logs.rows.length} loaded${logs.older ? " · more above" : ""}${logs.tail ? " · live" : " · more below"}`;
      box.dataset.live = String(
        logs.loaded && logs.available && !logs.error && logs.tail,
      );
    }
    function logParams(cursor) {
      const params = new URLSearchParams({
        limit: String(LOG_PAGE),
        ...cursor,
      });
      if (logs.level) params.set("level", logs.level);
      if (logs.search) params.set("search", logs.search);
      return params;
    }
    // Which page the view needs now, if any. `live` also allows polling for new
    // lines while the reader sits at the end of the log.
    function logWanted(live) {
      if (!logs.available) return null;
      const { rows } = logs;
      if (!logs.loaded) return live ? "initial" : null;
      const top = logOutput.scrollTop <= LOG_EDGE;
      const bottom = logGap() <= LOG_EDGE;
      if (top && logs.older) return "before";
      if (bottom && !logs.tail) return "after";
      if (live && logs.tail && (bottom || rows.length + LOG_PAGE <= LOG_MAX))
        return "after";
      return null;
    }
    function pumpLogs(live) {
      if (
        state.tab !== "logs" ||
        state.logView !== "server" ||
        logs.busy ||
        document.hidden ||
        logs.burst >= LOG_BURST
      )
        return;
      const kind = logWanted(live);
      if (kind) {
        logs.burst++;
        fetchLogs(kind);
      }
    }
    async function fetchLogs(kind) {
      const { gen, rows } = logs;
      // Without rows there is no cursor, so the newest lines are the answer.
      if (!rows.length) kind = "initial";
      const cursor =
        kind === "before"
          ? { before: rows[0].id }
          : kind === "after"
            ? { after: rows[rows.length - 1].id }
            : {};
      logs.busy = true;
      logs.ctrl = new AbortController();
      try {
        const data = await api(`/logs?${logParams(cursor)}`, {
          signal: logs.ctrl.signal,
        });
        if (gen !== logs.gen) return;
        logs.error = "";
        applyLogs(kind, data);
      } catch (e) {
        if (gen !== logs.gen || e.name === "AbortError") return;
        logs.error = e.message;
        logState();
        logs.busy = false;
        return;
      }
      logs.busy = false;
      pumpLogs(false);
    }
    function applyLogs(kind, data) {
      logs.available = !!data.available;
      const { rows } = logs;
      const lines = data.lines || [];
      const wasLoaded = logs.loaded;
      logs.loaded = true;
      if (kind === "before") {
        const first = rows[0]?.id ?? Infinity;
        const fresh = lines.filter((line) => line.id < first).map(logRow);
        const anchor = logAnchor();
        const frag = document.createDocumentFragment();
        for (const row of fresh) frag.append(row.node);
        logOutput.prepend(frag);
        rows.unshift(...fresh);
        logs.older = !!data.has_older;
        // Dropped newest rows come back when the reader scrolls down again.
        if (rows.length > LOG_MAX) {
          for (const row of rows.splice(LOG_MAX)) row.node.remove();
          logs.tail = false;
        }
        restoreLogAnchor(anchor);
      } else {
        const last = rows.length ? rows[rows.length - 1].id : -Infinity;
        const fresh = lines.filter((line) => line.id > last).map(logRow);
        const stick = !wasLoaded || logGap() <= 8;
        const anchor = stick ? null : logAnchor();
        const frag = document.createDocumentFragment();
        for (const row of fresh) frag.append(row.node);
        logOutput.append(frag);
        rows.push(...fresh);
        if (kind === "initial") logs.older = !!data.has_older;
        logs.tail = !data.has_more;
        if (rows.length > LOG_MAX) {
          for (const row of rows.splice(0, rows.length - LOG_MAX))
            row.node.remove();
          logs.older = true;
        }
        if (stick) logOutput.scrollTop = logOutput.scrollHeight;
        else restoreLogAnchor(anchor);
      }
      logState();
    }
    function resetLogs() {
      logs.gen++;
      logs.ctrl?.abort();
      logs.busy = false;
      logs.loaded = false;
      logs.available = true;
      logs.rows = [];
      logs.older = false;
      logs.tail = true;
      logs.error = "";
      logs.burst = 0;
      const level = $("#logs-level").value;
      logs.level = level === "all" ? "" : level;
      logs.search = $("#logs-search").value.trim();
      logOutput.replaceChildren();
      logState();
    }
    function startLogs() {
      resetLogs();
      logOutput.classList.toggle("wrap", $("#logs-wrap").checked);
      logs.timer = setInterval(() => {
        logs.burst = 0;
        pumpLogs(true);
      }, 2000);
      pumpLogs(true);
    }
    function stopLogs() {
      clearInterval(logs.timer);
      clearTimeout(logs.debounce);
      cancelAnimationFrame(logs.frame);
      logs.frame = 0;
      resetLogs();
    }
    function startLogView() {
      $("#requests-view").hidden = state.logView !== "requests";
      $("#server-view").hidden = state.logView !== "server";
      for (const button of $$("[data-log-view]")) {
        const selected = button.dataset.logView === state.logView;
        button.classList.toggle("selected", selected);
        button.setAttribute("aria-pressed", String(selected));
      }
      if (state.logView === "requests") startRequests();
      else startLogs();
    }
    $$("[data-log-view]").forEach((button) =>
      button.addEventListener("click", () => {
        const view = button.dataset.logView;
        if (view === state.logView) return;
        stopLogs();
        stopRequests();
        state.logView = view;
        startLogView();
      }),
    );
    function applyLogFilters() {
      const level = $("#logs-level").value;
      const search = $("#logs-search").value.trim();
      if (
        (level === "all" ? "" : level) === logs.level &&
        search === logs.search
      )
        return;
      resetLogs();
      pumpLogs(true);
    }
    logOutput.addEventListener(
      "scroll",
      () => {
        if (logs.frame) return;
        logs.frame = requestAnimationFrame(() => {
          logs.frame = 0;
          pumpLogs(false);
        });
      },
      { passive: true },
    );
    $("#logs-level").addEventListener("change", applyLogFilters);
    $("#logs-search").addEventListener("input", () => {
      clearTimeout(logs.debounce);
      logs.debounce = setTimeout(applyLogFilters, 300);
    });
    $("#logs-wrap").addEventListener("change", (e) => {
      const anchor = logAnchor();
      logOutput.classList.toggle("wrap", e.currentTarget.checked);
      restoreLogAnchor(anchor);
    });
    function requireSignIn(message = "", configured = true) {
      state.authGen++;
      state.token = "";
      state.booted = false;
      state.tab = "";
      stopLogs();
      stopRequests();
      clearInterval(state.overviewTimer);
      state.overviewLoading = false;
      state.quotaHistoryGen++;
      state.quotaHistoryCtrl?.abort();
      state.quotaHistoryCtrl = null;
      state.quotaHistory = null;
      state.checks = null;
      state.checksAt = null;
      state.checksLoading = false;
      state.server = null;
      state.doctorRunning = false;
      if (state.wizard) stopPolling(state.wizard);
      state.wizard = null;
      wizardBody.replaceChildren();
      wizardActions.replaceChildren();
      wizardFeedbackSet("");
      if (wizardDialog.open) wizardDialog.close();
      requestDetailId = "";
      $("#request-detail").replaceChildren();
      state.quota = null;
      state.config = null;
      providerNames.clear();
      providerKinds.clear();
      for (const id of [
        "overview-content",
        "providers-content",
        "accounts-meta",
        "quota-table",
        "quota-timeline-output",
        "config-checks",
        "config-content",
      ])
        document.getElementById(id).replaceChildren();
      configForm.dataset.dirty = "false";
      clearError();
      timelineState.historyCtrl?.abort();
      Object.assign(timelineState, timelineDefaults);
      $("#timeline-range").replaceChildren();
      $("#dashboard-header").hidden = true;
      $("#dashboard-workspace").hidden = true;
      $("#logout-button").hidden = true;
      $("#signin").hidden = false;
      $("#dashboard-password").value = "";
      $("#dashboard-password").disabled = !configured;
      $("#signin-submit").disabled = !configured;
      setFeedback($("#signin-feedback"), message, message ? "error" : "");
      if (configured) $("#dashboard-password").focus();
    }
    function enterDashboard(data) {
      state.authGen++;
      state.token = data.token;
      state.booted = true;
      state.tab = "";
      $("#dashboard-password").value = "";
      $("#signin").hidden = true;
      $("#dashboard-header").hidden = false;
      $("#dashboard-workspace").hidden = false;
      $("#logout-button").hidden = false;
      navigate();
    }
    let signingIn = false;
    $("#signin-form").addEventListener("submit", async (event) => {
      event.preventDefault();
      if (signingIn || $("#dashboard-password").disabled) return;
      signingIn = true;
      $("#signin-submit").disabled = true;
      const password = $("#dashboard-password").value;
      $("#dashboard-password").value = "";
      $("#dashboard-password").disabled = true;
      setFeedback($("#signin-feedback"), "Signing in…");
      let configured = true;
      try {
        const response = await fetch("/admin/session", {
          method: "POST",
          credentials: "same-origin",
          cache: "no-store",
          headers: {
            "Content-Type": "application/json",
            Accept: "application/json",
          },
          body: JSON.stringify({ password }),
        });
        if (!response.ok) {
          configured = response.status !== 503;
          throw new Error(await errorText(response));
        }
        enterDashboard(await response.json());
        runChecks();
      } catch (error) {
        setFeedback($("#signin-feedback"), error.message, "error");
      } finally {
        signingIn = false;
        $("#signin-submit").disabled = !configured;
        $("#dashboard-password").disabled = !configured;
        if (!state.booted && configured) $("#dashboard-password").focus();
      }
    });
    $("#logout-button").addEventListener("click", async (event) => {
      const button = event.currentTarget;
      button.disabled = true;
      try {
        await api("/session", { method: "DELETE" });
        requireSignIn();
      } catch (error) {
        showError(error);
      } finally {
        button.disabled = false;
      }
    });
    async function boot() {
      try {
        const response = await fetch("/admin/bootstrap", {
          cache: "no-store",
          headers: { Accept: "application/json" },
          credentials: "same-origin",
        });
        if (response.status === 401) {
          const data = await response.json();
          const configured = data.password_configured !== false;
          requireSignIn(
            configured
              ? ""
              : "Set password under [dashboard] in config.toml to enable dashboard sign-in.",
            configured,
          );
          return;
        }
        if (!response.ok) throw new Error(await errorText(response));
        enterDashboard(await response.json());
      } catch (error) {
        requireSignIn(
          `Could not connect to the local dashboard. ${error.message}`,
          false,
        );
      }
    }
    window.addEventListener("popstate", navigate);
    document.addEventListener("visibilitychange", () => {
      if (!document.hidden && state.booted && state.tab === "dashboard")
        loadOverview(true);
    });
    window.addEventListener("beforeunload", () => {
      stopLogs();
      stopRequests();
      clearInterval(state.overviewTimer);
      if (state.wizard) clearInterval(state.wizard.timer);
    });
    boot();
  });
})();
