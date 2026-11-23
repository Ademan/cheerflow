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
//
// The alert rules (browser-source.md §5.4.1) are here too, and run under
// Node for their tests (tests/alert-rules.test.js): the same cases as the
// service's own implementation (overlay::rules), so the two can't drift.
"use strict";
(() => {
  // A top-up group closes once this long passes with no further payment.
  const GROUP_WINDOW = 20;

  // The sum of amounts in one currency, exactly, with as many places as
  // the most precise; null if any is missing or they differ in currency.
  const sumMoney = (amounts) => {
    let currency = null;
    let places = 0;
    const parts = [];
    for (const amount of amounts) {
      if (!amount) return null;
      if (currency === null) currency = amount.currency;
      if (amount.currency !== currency) return null;
      const [whole, fraction = ""] = String(amount.value).split(".");
      places = Math.max(places, fraction.length);
      parts.push([whole, fraction]);
    }
    if (currency === null) return null;
    let total = 0n;
    for (const [whole, fraction] of parts) total += BigInt(whole + fraction.padEnd(places, "0"));
    const text = total.toString().padStart(places + 1, "0");
    const value = places === 0 ? text : `${text.slice(0, -places)}.${text.slice(-places)}`;
    return { value, currency };
  };

  const counted = (cheer) => cheer.payments.filter((p) => p.counted).reduce((sum, p) => sum + p.sats, 0);

  // Where a cheer stands at `now` (the service's time, Unix seconds):
  // "pending", "complete", "short" or "below_min".
  const cheerState = (cheer, now) => {
    const total = counted(cheer);
    if (total >= cheer.invoiced_sats && total >= cheer.min_sats && total > 0) return "complete";
    if (now < cheer.expires_at) return "pending";
    if (total >= cheer.min_sats && total > 0) return "short";
    return "below_min";
  };

  // The alerts due for a cheer by `now` (rules 1, 2, 4 and 5), oldest
  // first, each an occurrence: { key, kind ("alert", "short", "replay"),
  // seq, at, cheer, sats, credited, local }; and `next`, the next time
  // something could fall due without a new payment, or null. A pure
  // function of its arguments, so every page decides the same way.
  // `settings`: { short_cheers, replays, cooldown }.
  const alertsDue = (cheer, settings, alertAge, now) => {
    const deadline = cheer.requested_at + alertAge;
    const list = cheer.payments.map((p, index) => [index, p]).filter(([, p]) => p.counted)
      .sort((a, b) => a[1].seq - b[1].seq);
    const min = cheer.min_sats;
    const due = [];
    let next = null;
    const wake = (at) => { if (at < deadline) next = next === null ? at : Math.min(next, at); };
    const occurrence = (key, kind, seq, at, payments) => ({
      key: `${cheer.id}/${key}`, kind, seq, at, cheer: cheer.id,
      sats: payments.reduce((sum, p) => sum + p.sats, 0),
      credited: sumMoney(payments.map((p) => p.credited)),
      local: sumMoney(payments.map((p) => p.local)),
    });

    // Rule 1: the payment at which the total first reaches the invoiced
    // amount (and min).
    let total = 0;
    let completion = null;
    for (let n = 0; n < list.length; n++) {
      total += list[n][1].sats;
      if (total >= cheer.invoiced_sats && total >= min && total > 0) { completion = n; break; }
    }
    // Rule 2: short at expiry, if allowed.
    let short = null;
    if (settings.short_cheers) {
      if (now >= cheer.expires_at) {
        const before = list.map((_, n) => n).filter((n) => list[n][1].at <= cheer.expires_at);
        const paid = before.reduce((sum, n) => sum + list[n][1].sats, 0);
        if (paid > 0 && paid >= min && paid < cheer.invoiced_sats) short = { last: before[before.length - 1], before };
      } else if (completion === null) {
        wake(cheer.expires_at);
      }
    }
    // The first alert. A short cheer was short at expiry, so if it was
    // completed at all, that was later, by a late payment: short comes first.
    let first = null;
    if (short) first = { kind: "short", last: short.last, at: cheer.expires_at, covered: short.before };
    else if (completion !== null) {
      first = { kind: "alert", last: completion, at: list[completion][1].at,
        covered: list.slice(0, completion + 1).map((_, n) => n) };
    }
    if (!first) return { due, next };
    if (first.at >= deadline) return { due, next: null };
    due.push(occurrence("alert", first.kind, list[first.last][1].seq, first.at,
      first.covered.map((n) => list[n][1])));

    // Rule 4: top-ups, before expiry, in groups.
    const firstSeq = list[first.last][1].seq;
    const groups = [];
    for (const entry of list) {
      const p = entry[1];
      if (p.seq <= firstSeq || p.at > cheer.expires_at) continue;
      const group = groups[groups.length - 1];
      if (group && p.at < group[group.length - 1][1].at + GROUP_WINDOW) group.push(entry);
      else groups.push([entry]);
    }
    let previous = first.at;
    for (const group of groups) {
      const close = group[group.length - 1][1].at + GROUP_WINDOW;
      if (close > now) { wake(close); break; }
      const sats = group.reduce((sum, [, p]) => sum + p.sats, 0);
      if (!settings.replays || sats < min || close - previous < settings.cooldown || close >= deadline) continue;
      due.push(occurrence(`topup/${group[0][0]}`, "replay", group[group.length - 1][1].seq, close,
        group.map(([, p]) => p)));
      previous = close;
    }
    return { due, next };
  };

  // Where a goal's target was crossed: adding up payments in `seq` order,
  // across `cheers`, from Unix time `from`, with `amountOf(payment, cheer)`
  // (a number; 0 to leave one out), the payment at which the total first
  // reaches `target`, as { seq, at, cheer }; null if it hasn't.
  const crossing = (cheers, from, target, amountOf) => {
    const payments = [];
    for (const cheer of cheers) {
      for (const payment of cheer.payments) {
        if (payment.at >= from) payments.push([payment, cheer]);
      }
    }
    payments.sort((a, b) => a[0].seq - b[0].seq);
    let total = 0;
    for (const [payment, cheer] of payments) {
      total += Number(amountOf(payment, cheer)) || 0;
      if (total >= target && target > 0) return { seq: payment.seq, at: payment.at, cheer: cheer.id };
    }
    return null;
  };

  const rules = { GROUP_WINDOW, sumMoney, cheerState, alertsDue, crossing };
  if (typeof window === "undefined") {
    module.exports = rules;
    return;
  }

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
    ...rules,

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
