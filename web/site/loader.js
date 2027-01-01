// The only JavaScript in the dashboard. It knows no page, endpoint or element class: it starts the
// Blood module, runs the requests and timers it asks for, patches the HTML it returns into the
// page, and forwards events from elements that name an action in a data attribute.
(() => {
  "use strict";
  // Before the stylesheet loads, so a saved dark theme never flashes light. The page names the
  // storage key; the module owns the theme from then on.
  const root = document.documentElement;
  const themeKey = document.currentScript.dataset.theme;
  if (themeKey) {
    let mode = "system";
    try {
      mode = localStorage.getItem(themeKey) || mode;
    } catch {}
    if (!["system", "light", "dark"].includes(mode)) mode = "system";
    const dark = mode === "dark" || (mode === "system" && matchMedia("(prefers-color-scheme: dark)").matches);
    root.dataset.theme = dark ? "dark" : "light";
    root.dataset.themeMode = mode;
    root.style.colorScheme = root.dataset.theme;
  }
  const decoder = new TextDecoder(), encoder = new TextEncoder();
  let wasm, handle = 0n;
  const read = (at, len) => decoder.decode(new Uint8Array(wasm.memory.buffer, at, len));
  // Writes a string into a buffer the module lent, and returns the bytes it needs.
  const write = (text, at, cap) => {
    const data = encoder.encode(text);
    if (data.length <= cap) new Uint8Array(wasm.memory.buffer, at, data.length).set(data);
    return data.length;
  };
  // Calls an export, passing each string argument as a pointer and a length.
  const call = (name, ...args) => {
    const held = [];
    const flat = args.flatMap((arg) => {
      if (typeof arg !== "string") return [arg];
      const data = encoder.encode(arg);
      const at = data.length ? wasm.blood_alloc(data.length, 1) >>> 0 : 0;
      if (data.length) new Uint8Array(wasm.memory.buffer, at, data.length).set(data);
      if (at) held.push([at, data.length]);
      return [at, data.length];
    });
    try {
      return wasm[name](handle, ...flat);
    } catch (error) {
      // A trap leaves the module unusable. Loading the page again starts a fresh one; the session is a cookie,
      // so the person stays signed in. Once a minute at most, so a page that traps at once does not spin.
      if (!(error instanceof WebAssembly.RuntimeError)) throw error;
      console.error(error);
      const last = Number(sessionStorage.getItem("proxi.restarted") || 0);
      if (Date.now() - last > 60000) {
        sessionStorage.setItem("proxi.restarted", String(Date.now()));
        location.reload();
      }
      return 0;
    } finally {
      for (const [at, len] of held) if (wasm.memory.buffer.byteLength) wasm.blood_free(at, len);
    }
  };

  // Patching. `old` becomes equal to `next`, touching only what differs, so focus, typed text and
  // scroll survive. Children that carry data-key are matched by key and moved.
  const setControl = (node) => {
    if (node.type === "checkbox" || node.type === "radio") node.checked = node.hasAttribute("checked");
    else if (node.tagName === "SELECT") {
      const chosen = node.querySelector("option[selected]");
      node.value = chosen ? chosen.value : node.options[0]?.value ?? "";
    } else if ("value" in node) node.value = node.getAttribute("value") ?? "";
  };
  const adopt = (node) => {
    if (node.nodeType !== 1) return;
    for (const styled of [node, ...node.querySelectorAll("[data-style]")])
      if (styled.dataset.style !== undefined) styled.style.cssText = styled.dataset.style;
  };
  const keyOf = (node) => (node.nodeType === 1 ? node.dataset.key : undefined);
  const sync = (old, next, top) => {
    // data-rev says the control's value is the module's to set again; otherwise what the person typed stays.
    const reset = old.dataset.rev !== next.dataset.rev;
    // A node reused for an element without a style must not keep the one it had.
    if (old.dataset.style !== undefined && next.dataset.style === undefined) old.style.cssText = "";
    for (const { name } of [...old.attributes])
      if (name !== "style" && name !== "open" && !next.hasAttribute(name)) old.removeAttribute(name);
    for (const { name, value } of next.attributes) if (old.getAttribute(name) !== value) old.setAttribute(name, value);
    if (next.dataset.style !== undefined && old.style.cssText !== next.dataset.style) old.style.cssText = next.dataset.style;
    // A region belongs to its own patch. An outer patch only keeps its attributes current.
    if (!top && next.hasAttribute("data-region")) {
      if (reset) setControl(old);
      return;
    }
    const before = [...old.childNodes];
    const keyed = new Map();
    for (const node of before) if (keyOf(node) !== undefined) keyed.set(keyOf(node), node);
    const loose = before.filter((node) => keyOf(node) === undefined);
    let at = 0;
    const result = [];
    for (const want of [...next.childNodes]) {
      const key = keyOf(want);
      const have = key === undefined ? loose[at++] : keyed.get(key);
      if (key !== undefined) keyed.delete(key);
      if (have && have.nodeType === want.nodeType && have.nodeName === want.nodeName) {
        if (have.nodeType === 1) sync(have, want, false);
        else if (have.data !== want.data) have.data = want.data;
        result.push(have);
      } else {
        adopt(want);
        result.push(want);
      }
    }
    const keep = new Set(result);
    for (const node of before) if (!keep.has(node)) node.remove();
    let cursor = old.firstChild;
    for (const node of result) {
      if (node === cursor) cursor = cursor.nextSibling;
      else old.insertBefore(node, cursor);
    }
    // After the children, since a select takes its value from its options.
    if (reset) setControl(old);
  };
  // A scrolling list marked data-anchor keeps its first visible keyed row where it was on screen.
  const patch = (target, html) => {
    const next = target.cloneNode(false);
    next.innerHTML = html;
    const boxes = new Set([target.closest("[data-anchor]"), ...target.querySelectorAll("[data-anchor]")]);
    const anchors = [];
    for (const box of boxes) {
      if (!box) continue;
      const top = box.getBoundingClientRect().top + (box.querySelector("thead")?.offsetHeight || 0);
      const node = [...box.querySelectorAll("[data-key]")].find((row) => row.getBoundingClientRect().bottom > top);
      if (node) anchors.push({ box, node, offset: node.getBoundingClientRect().top - box.getBoundingClientRect().top });
    }
    for (const { name, value } of target.attributes) next.setAttribute(name, value);
    if (target.hasAttribute("data-replace")) {
      // A region that is drawn anew each time: nothing in it is kept, so nothing in it keeps focus or state.
      for (const node of next.childNodes) adopt(node);
      target.replaceChildren(...next.childNodes);
    } else sync(target, next, true);
    for (const { box, node, offset } of anchors)
      if (node.isConnected) box.scrollTop += node.getBoundingClientRect().top - box.getBoundingClientRect().top - offset;
  };

  const element = (at, len) => document.getElementById(read(at, len));
  const timers = new Map();
  const formats = new Map();
  const requests = new Map();
  const env = {
    dash_patch(id, idLen, html, htmlLen) {
      const target = element(id, idLen);
      if (target) patch(target, read(html, htmlLen));
    },
    dash_fetch(token, method, methodLen, url, urlLen, admin, adminLen, body, bodyLen) {
      const headers = { Accept: "application/json" };
      if (adminLen) headers["X-Proxi-Admin"] = read(admin, adminLen);
      if (bodyLen) headers["Content-Type"] = "application/json";
      const control = new AbortController();
      requests.set(token, control);
      fetch(read(url, urlLen), {
        method: read(method, methodLen),
        headers,
        body: bodyLen ? read(body, bodyLen) : undefined,
        cache: "no-store",
        credentials: "same-origin",
        signal: control.signal,
      })
        .then(async (response) => [response.status, await response.text()], () => [0, ""])
        .then(([status, text]) => {
          if (requests.get(token) !== control) return;
          requests.delete(token);
          call("dash_on_fetch", token, status, text);
        });
    },
    dash_abort(token) {
      requests.get(token)?.abort();
      requests.delete(token);
    },
    dash_after(ms, token) {
      clearTimeout(timers.get(token));
      timers.set(token, setTimeout(() => call("dash_on_timer", token), ms));
    },
    dash_every(ms, token) {
      clearInterval(timers.get(token));
      timers.set(token, setInterval(() => call("dash_on_timer", token), ms));
    },
    dash_cancel(token) {
      clearTimeout(timers.get(token));
      clearInterval(timers.get(token));
      timers.delete(token);
    },
    dash_now: () => Date.now(),
    dash_zone: (at) => -new Date(at).getTimezoneOffset(),
    // 0 clientWidth, 1 scrollTop, 2 distance from the bottom edge.
    dash_metric(id, len, which) {
      const node = element(id, len);
      if (!node) return 0;
      return which === 0 ? node.clientWidth : which === 1 ? node.scrollTop : node.scrollHeight - node.scrollTop - node.clientHeight;
    },
    dash_media: (query, len) => (matchMedia(read(query, len)).matches ? 1 : 0),
    dash_hidden: () => (document.hidden ? 1 : 0),
    dash_store_get(key, keyLen, out, cap) {
      try {
        return write(localStorage.getItem(read(key, keyLen)) || "", out, cap);
      } catch {
        return 0;
      }
    },
    dash_store_set(key, keyLen, value, valueLen) {
      try {
        localStorage.setItem(read(key, keyLen), read(value, valueLen));
      } catch {}
    },
    dash_path: (out, cap) => write(location.pathname, out, cap),
    dash_push(path, len) {
      history.pushState(null, "", read(path, len));
    },
    dash_top: () => window.scrollTo(0, 0),
    // The effective theme, on the root element, for the stylesheet and the browser's own controls.
    dash_theme(mode, modeLen, dark) {
      const effective = dark ? "dark" : "light";
      root.dataset.theme = effective;
      root.dataset.themeMode = read(mode, modeLen);
      root.style.colorScheme = effective;
      const scheme = document.querySelector('meta[name="color-scheme"]');
      if (scheme) scheme.content = effective;
      const tint = document.querySelector('meta[name="theme-color"]');
      if (tint) tint.content = dark ? tint.dataset.dark : tint.dataset.light;
    },
    dash_dialog(id, len, open) {
      const dialog = element(id, len);
      if (!dialog) return;
      if (open && !dialog.open) dialog.showModal();
      if (!open && dialog.open) dialog.close();
    },
    dash_focus(selector, len) {
      document.querySelector(read(selector, len))?.focus();
    },
    dash_reveal(selector, len) {
      document.querySelector(read(selector, len))?.scrollIntoView({ block: "nearest", inline: "nearest" });
    },
    dash_scroll(id, len, bottom) {
      const node = element(id, len);
      if (node) node.scrollTop = bottom ? node.scrollHeight : 0;
    },
    dash_confirm: (message, len) => (confirm(read(message, len)) ? 1 : 0),
    // Numbers and the order of text in the browser's language.
    dash_number(x, fraction, compact, out, cap) {
      const key = compact ? -1 : fraction;
      if (!formats.has(key)) formats.set(key, new Intl.NumberFormat(undefined, compact ? { notation: "compact", maximumFractionDigits: 1 } : { maximumFractionDigits: fraction }));
      return write(formats.get(key).format(x), out, cap);
    },
    dash_compare: (a, aLen, b, bLen) => read(a, aLen).localeCompare(read(b, bLen)),
  };

  // An import that threw would leave the module in the middle of an event, so none does.
  for (const [name, run] of Object.entries(env))
    env[name] = (...args) => {
      try {
        return run(...args);
      } catch (error) {
        console.error(name, error);
        return 0;
      }
    };

  // The fields of a form as one JSON object. A checked box is true, a repeated name becomes a list.
  const fields = (form) => {
    const out = {};
    for (const control of form.elements) {
      if (!control.name || control.disabled || control.tagName === "BUTTON") continue;
      if ((control.type === "checkbox" || control.type === "radio") && !control.checked) continue;
      const value = control.type === "checkbox" ? true : control.value;
      if (!(control.name in out)) out[control.name] = value;
      else if (Array.isArray(out[control.name])) out[control.name].push(value);
      else out[control.name] = [out[control.name], value];
    }
    return JSON.stringify(out);
  };
  const share = (event, node) => {
    const box = node.getBoundingClientRect();
    return [box.width ? (event.clientX - box.left) / box.width : 0, box.height ? (event.clientY - box.top) / box.height : 0];
  };
  const send = (event, kind, attr, value) => {
    const node = event.target.closest?.(`[${attr}]`);
    if (!node) return;
    const [x, y] = event.clientX === undefined ? [0, 0] : share(event, node);
    if (call("dash_on_event", kind, node.getAttribute(attr), value ?? "", x, y)) event.preventDefault();
  };
  const plain = (event) => !(event.defaultPrevented || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey);
  const frames = new Map();
  const throttled = (key, run) => {
    if (frames.has(key)) return frames.set(key, run);
    frames.set(key, run);
    requestAnimationFrame(() => {
      const last = frames.get(key);
      frames.delete(key);
      last();
    });
  };
  const start = () => {
    document.addEventListener("click", (event) => {
      // A link the module handles switches in place. Opening it in a new tab or window stays with the browser.
      const link = event.target.closest?.("a[data-act]");
      if (link && !plain(event)) return;
      send(event, "click", "data-act");
    });
    const typed = (event) => (event.target.type === "checkbox" ? String(event.target.checked) : event.target.value ?? "");
    document.addEventListener("input", (event) => send(event, "input", "data-input", typed(event)));
    document.addEventListener("change", (event) => send(event, "change", "data-change", typed(event)));
    document.addEventListener("submit", (event) => {
      const form = event.target.closest("form[data-submit]");
      if (!form) return;
      event.preventDefault();
      call("dash_on_event", "submit", form.dataset.submit, fields(form), 0, 0);
    });
    document.addEventListener("keydown", (event) => {
      if (event.altKey || event.ctrlKey || event.metaKey) return;
      const focused = event.target.closest?.("[data-act]")?.getAttribute("data-act") || "";
      send(event, "keydown", "data-keys", `${event.key}\n${focused}`);
    });
    for (const kind of ["pointermove", "pointerdown"])
      document.addEventListener(kind, (event) => throttled("move", () => send(event, "move", "data-move")));
    document.addEventListener("pointerout", (event) => {
      const node = event.target.closest?.("[data-move]");
      if (node && !node.contains(event.relatedTarget)) throttled("move", () => send(event, "leave", "data-move"));
    });
    document.addEventListener(
      "scroll",
      (event) => {
        const node = event.target;
        if (node.dataset?.scroll === undefined) return;
        throttled(node.id, () => call("dash_on_event", "scroll", node.dataset.scroll, "", node.scrollTop, node.scrollHeight - node.scrollTop - node.clientHeight));
      },
      { capture: true, passive: true },
    );
    for (const kind of ["cancel", "close"])
      document.addEventListener(
        kind,
        (event) => {
          const dialog = event.target;
          if (dialog.dataset?.dialog === undefined) return;
          if (call("dash_on_event", kind, dialog.dataset.dialog, "", 0, 0)) event.preventDefault();
        },
        { capture: true },
      );
    const world = (what) => () => call("dash_on_world", what);
    window.addEventListener("popstate", world("popstate"));
    window.addEventListener("resize", () => throttled("resize", world("resize")));
    window.addEventListener("beforeunload", world("unload"));
    document.addEventListener("visibilitychange", () => call("dash_on_world", document.hidden ? "hidden" : "visible"));
    window.addEventListener("storage", (event) => {
      if (event.key === themeKey || event.key === null) call("dash_on_world", "storage");
    });
    matchMedia("(prefers-color-scheme: dark)").addEventListener("change", world("scheme"));
    handle = wasm.dash_start();
  };
  const source = document.currentScript.dataset.module;
  const ready = new Promise((done) => (document.readyState === "loading" ? document.addEventListener("DOMContentLoaded", done) : done()));
  Promise.all([WebAssembly.instantiateStreaming(fetch(source), { env }), ready]).then(([{ instance }]) => {
    wasm = instance.exports;
    wasm.__wasm_call_ctors?.();
    start();
  });
})();
