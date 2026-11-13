// cheerflow-widget.js: the helper library for Cheerflow overlay widgets
// (browser-source.md §2.1, §5). A widget runs in a sandboxed iframe; this
// library speaks to the shell page around it, which holds the connection.
//
//   const cf = Cheerflow.overlay({ defaults: { ... } });
//   cf.onSettings((settings) => ...);
//   cf.onAlert(async (alert) => { ...show it...; });   // handled and done for you
//   cf.subscribe({ since: 0 }, (cheer) => ...);        // history, then live cheers
//
//   const page = await Cheerflow.settingsPage({ defaults: { ... } });
//   page.settings; await page.save(next); await page.upload(file); page.testAlert({...});
//
// Names and messages are whatever viewers typed: insert them as text
// (Cheerflow.text), never as HTML.
"use strict";
(() => {
  const listeners = {};
  const on = (type, fn) => { (listeners[type] = listeners[type] || []).push(fn); };
  const emit = (type, message) => { for (const fn of listeners[type] || []) fn(message); };
  const post = (message) => window.parent.postMessage(message, "*");

  window.addEventListener("message", (event) => {
    if (event.source !== window.parent) return;
    const message = event.data;
    if (message && typeof message.type === "string") emit(message.type, message);
  });

  // Custom CSS, each kind replacing its last: the browser source's (OBS's
  // field, forwarded by the shell), then the instance's, which wins.
  let styles = null;
  const setStyle = (which, css) => {
    if (!styles) {
      styles = { host_css: document.createElement("style"), custom_css: document.createElement("style") };
      document.head.append(styles.host_css, styles.custom_css);
    }
    styles[which].textContent = css;
  };
  on("host_css", ({ css }) => setStyle("host_css", css));
  on("custom_css", ({ css }) => setStyle("custom_css", css));

  const merge = (defaults, settings) => Object.assign({}, defaults || {}, settings || {});

  // Pages must not declare a dark colour scheme: Chromium would paint the
  // iframe opaque (browser-source.md §8.3).
  const checkScheme = () => {
    const meta = document.querySelector('meta[name="color-scheme"]');
    const scheme = (meta && meta.content) || getComputedStyle(document.documentElement).colorScheme;
    if (scheme && scheme.includes("dark")) {
      console.warn("Cheerflow: a dark color-scheme makes the overlay opaque in OBS");
    }
  };

  const Cheerflow = {
    /// Sets an element's text, safely.
    text(element, value) {
      element.textContent = value == null ? "" : String(value);
      return element;
    },

    /// An uploaded asset's URL, from its "asset:<sha256>" reference.
    assetUrl(reference) {
      const match = /^asset:([0-9a-f]{64})$/.exec(reference || "");
      return match ? `/a/${match[1]}` : null;
    },

    /// A size setting as { value, unit }, or null if it isn't one: a
    /// positive number with a unit of px or one relative to the browser
    /// source's size (vmin, vmax, vh, vw). A bare number is px. Units
    /// relative to the font (%, em, rem) are refused: they don't follow
    /// the source's size.
    parseSize(setting) {
      if (typeof setting === "number") {
        return Number.isFinite(setting) && setting > 0 ? { value: setting, unit: "px" } : null;
      }
      if (typeof setting !== "string") return null;
      const match = /^\s*(\d+(?:\.\d*)?|\.\d+)\s*(px|vmin|vmax|vh|vw)?\s*$/i.exec(setting);
      if (!match || !(Number(match[1]) > 0)) return null;
      return { value: Number(match[1]), unit: (match[2] || "px").toLowerCase() };
    },

    /// A size setting as a CSS length, for a custom property; `fallback`
    /// (the default) where the setting isn't a size. "" if neither is,
    /// which removes the property.
    cssSize(setting, fallback) {
      const size = Cheerflow.parseSize(setting) || Cheerflow.parseSize(fallback);
      return size ? `${size.value}${size.unit}` : "";
    },

    /// An amount for display. `which`: "local" (the streamer's currency),
    /// "credited" or "requested" (the viewer's), or "sats". Falls back to
    /// sats when the chosen amount is missing.
    formatAmount(cheer, which = "local") {
      const amount = which === "sats" ? null : cheer[which];
      if (amount && amount.currency !== "BTC") {
        try {
          return new Intl.NumberFormat(undefined, { style: "currency", currency: amount.currency })
            .format(Number(amount.value));
        } catch {
          return `${amount.value} ${amount.currency}`;
        }
      }
      return `${Number(cheer.sats).toLocaleString()} sats`;
    },

    /// Fills `{name}`, `{amount}` and `{message}` in a template, as text.
    fill(template, values) {
      return String(template).replace(/\{(\w+)\}/g, (all, key) => (key in values ? values[key] : all));
    },

    /// When a period starts, in Unix seconds (browser-source.md §5.5):
    /// "day", "week", "month" (calendar, in `timezone`, IANA), "rolling7",
    /// "rolling30", "since" (from `since`) or "all" (0). `weekStart`: 0 for
    /// Sunday, 1 for Monday.
    periodStart(period, { timezone, weekStart = 1, since = 0, now = Date.now() } = {}) {
      const day = 86400;
      if (period === "all") return 0;
      if (period === "since") return Number(since) || 0;
      if (period === "rolling7") return Math.floor(now / 1000) - 7 * day;
      if (period === "rolling30") return Math.floor(now / 1000) - 30 * day;
      // The wall clock in the time zone, as if it were UTC.
      const wall = (t) => {
        let parts;
        try {
          parts = new Intl.DateTimeFormat("en-US", {
            timeZone: timezone || undefined, hourCycle: "h23",
            year: "numeric", month: "numeric", day: "numeric",
            hour: "numeric", minute: "numeric", second: "numeric",
          }).formatToParts(new Date(t));
        } catch {
          parts = new Intl.DateTimeFormat("en-US", {
            hourCycle: "h23", year: "numeric", month: "numeric", day: "numeric",
            hour: "numeric", minute: "numeric", second: "numeric",
          }).formatToParts(new Date(t));
        }
        const get = (type) => Number(parts.find((p) => p.type === type).value);
        return { y: get("year"), m: get("month") - 1, d: get("day"),
          ms: Date.UTC(get("year"), get("month") - 1, get("day"), get("hour"), get("minute"), get("second")) };
      };
      const today = wall(now);
      let start = Date.UTC(today.y, today.m, today.d);
      if (period === "week") {
        const weekday = new Date(start).getUTCDay();
        start -= ((weekday - weekStart + 7) % 7) * day * 1000;
      } else if (period === "month") {
        start = Date.UTC(today.y, today.m, 1);
      }
      // From wall-clock midnight to the instant: subtract the zone's offset
      // there (checked twice, for days when it changes).
      let instant = start - (wall(start).ms - start);
      instant = start - (wall(instant).ms - instant);
      return Math.floor(instant / 1000);
    },

    /// For an overlay page (OBS).
    overlay(options = {}) {
      checkScheme();
      const state = { hello: null, settings: merge(options.defaults, {}), status: null };
      const alertHandlers = [];
      const queue = [];
      let showing = false;
      const shown = new Set();

      on("hello", (message) => {
        state.hello = message;
        state.settings = merge(options.defaults, message.settings);
        emit("cf_settings", state.settings);
      });
      on("settings", (message) => {
        state.settings = merge(options.defaults, message.settings);
        emit("cf_settings", state.settings);
      });

      const next = async () => {
        if (showing || queue.length === 0 || alertHandlers.length === 0) return;
        const alert = queue.shift();
        showing = true;
        let skipped = null;
        const control = { skip: (reason) => { skipped = reason || "widget"; } };
        try {
          // Asked before showing anything, so a skip costs nothing.
          if (alertHandlers[0].accepts && !alertHandlers[0].accepts(alert, state.settings)) {
            skipped = "widget";
          } else {
            post({ type: "alert_started", id: alert.id });
            await alertHandlers[0].show(alert, state.settings, control);
          }
        } catch (error) {
          console.error("Cheerflow alert failed", error);
        }
        post(skipped ? { type: "alert_skipped", id: alert.id, reason: skipped }
          : { type: "alert_done", id: alert.id });
        showing = false;
        next();
      };
      on("alert", (message) => {
        // A resend of one already taken in this page's life.
        if (shown.has(message.id)) return;
        shown.add(message.id);
        queue.push(message);
        next();
      });

      const api = {
        get settings() { return state.settings; },
        get hello() { return state.hello; },
        onSettings(fn) { on("cf_settings", fn); if (state.hello) fn(state.settings); },
        onStatus(fn) { on("status", fn); },
        onObs(fn) { on("obs", fn); },
        /// `show(alert, settings, control)` returns a promise that settles
        /// when the alert is over; `accepts(alert, settings)`, optional,
        /// says whether to show it at all.
        onAlert(show, accepts) { alertHandlers.push({ show, accepts }); next(); },
        /// History from `since` (Unix seconds) or after `cursor`, then live
        /// cheers; `fn` gets each cheer once, by id.
        subscribe(query, fn) {
          const seen = new Set();
          const deliver = (cheer) => { if (!seen.has(cheer.id)) { seen.add(cheer.id); fn(cheer); } };
          let cursor = query.cursor || null;
          const ask = () => post({ type: "subscribe", since: query.since ?? null, cursor, limit: 1000 });
          on("cheers", (message) => {
            for (const cheer of message.cheers) deliver(cheer);
            cursor = message.cursor;
            if (message.more) post({ type: "subscribe", since: query.since ?? null, cursor, limit: 1000 });
          });
          on("cheer", (message) => { deliver(message.cheer); cursor = message.cursor; });
          // Ask again on every (re)connection, from where it got to.
          on("hello", ask);
          if (state.hello) ask();
        },
        sendVisibility(visible) { post({ type: "visibility", visible: !!visible }); },
      };
      post({ type: "ready" });
      return api;
    },

    /// For a settings page.
    settingsPage(options = {}) {
      checkScheme();
      return new Promise((resolve) => {
        let current = null;
        let pending = new Map();
        let counter = 0;
        const changeHandlers = [];
        const request = (message) => new Promise((ok, fail) => {
          const id = ++counter;
          pending.set(id, { ok, fail });
          post(Object.assign({ request: id }, message));
        });
        const settle = (message) => {
          const waiting = pending.get(message.request);
          if (!waiting) return;
          pending.delete(message.request);
          if (message.error) waiting.fail(new Error(message.error));
          else waiting.ok(message);
        };
        on("saved", settle);
        on("uploaded", settle);
        on("test_sent", settle);
        on("error", settle);
        on("hello", (message) => {
          const first = current === null;
          current = message;
          const page = {
            get settings() { return merge(options.defaults, current.settings); },
            get revision() { return current.revision; },
            get hello() { return current; },
            previewUrl: message.preview_url,
            async save(settings) {
              const reply = await request({ type: "save", settings, revision: current.revision });
              current = Object.assign({}, current, { settings, revision: reply.revision });
              return reply.revision;
            },
            async upload(file) { return (await request({ type: "upload", file })).asset; },
            async testAlert(sample = {}) { await request({ type: "test_alert", sample }); },
            onChange(fn) { changeHandlers.push(fn); },
          };
          if (first) resolve(page);
        });
        on("settings", (message) => {
          if (!current) return;
          current = Object.assign({}, current, { settings: message.settings, revision: message.revision });
          for (const fn of changeHandlers) fn(merge(options.defaults, message.settings));
        });
        post({ type: "ready" });
      });
    },
  };
  window.Cheerflow = Cheerflow;
})();
