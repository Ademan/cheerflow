// The helper library's alert queue (browser-source.md §5.4.2–§5.4.4),
// driven as the shell page would drive it: what's live shows on every page,
// an OBS page catches up from the shown record and records what it starts,
// a browser preview neither catches up nor records.
//
//   node --test crates/cheerflow-service/tests/widget-helper.test.js
"use strict";
const test = require("node:test");
const assert = require("node:assert");
const path = require("node:path");

// Just enough of a browser for the library.
const handlers = [];
const posted = [];
const parent = { postMessage: (message) => posted.push(message) };
global.window = {
  parent,
  addEventListener: (type, fn) => { if (type === "message") handlers.push(fn); },
};
global.document = { querySelector: () => null, documentElement: {} };
global.getComputedStyle = () => ({ colorScheme: "" });
// Time-driven re-evaluation is exercised by the rules' own tests.
global.setInterval = () => 0;
require(path.join(__dirname, "../src/overlay/web/lib/cheerflow-widget.js"));
const { Cheerflow } = global.window;

const deliver = (message) => { for (const fn of handlers) fn({ source: parent, data: message }); };
const settle = () => new Promise((resolve) => setImmediate(resolve));

const T0 = Math.floor(Date.now() / 1000);
const cheer = (id, seq, at, extra = {}) => ({
  id, version: 1, requested_at: at - 10, expires_at: at + 600, name: id, message: "hi",
  invoiced_sats: 1000, min_sats: 0, sats: 1000, local: null, credited: null,
  payments: [{ seq, at, sats: 1000, counted: true }], ...extra,
});
const hello = (extra) => ({
  type: "hello", server_time: T0, alert_age: 3600, settings: {}, shown: {}, commands: [],
  in_obs: true, preview: false, ...extra,
});

const shownPosts = () => posted.filter((m) => m.type === "shown").splice(0);
const takeShown = () => {
  const found = posted.filter((m) => m.type === "shown");
  posted.length = 0;
  return found.map((m) => m.key);
};

test("live, catch-up, previews, shows and pause", async () => {
  const cf = Cheerflow.overlay({});
  const seen = [];
  cf.onAlert(async (alert) => { seen.push(`${alert.kind}:${alert.cheer.id}`); });

  // An OBS page connects. r_a was shown before; r_b fell due while it was
  // away; r_old is past the alert age.
  deliver(hello({ shown: { "r_a/alert": { seq: 2, at: T0 - 100, cheer: "r_a" } } }));
  deliver({ type: "status", server_time: T0, alerts: { paused: false, cleared_at: null } });
  deliver({ type: "cheers", cursor: 3, more: false, cheers: [
    cheer("r_a", 2, T0 - 100), cheer("r_b", 3, T0 - 50), cheer("r_old", 1, T0 - 5000),
  ] });
  await settle();
  assert.deepStrictEqual(seen.splice(0), ["alert:r_b"]);
  assert.deepStrictEqual(takeShown(), ["r_b/alert"]);
  // A newer version of r_b doesn't show it again.
  deliver({ type: "cheer", cursor: 4, cheer: { ...cheer("r_b", 3, T0 - 50), version: 2 } });
  await settle();
  assert.deepStrictEqual(seen.splice(0), []);

  // Live: a cheer completed now shows, and is recorded.
  deliver({ type: "cheer", cursor: 5, cheer: cheer("r_c", 5, T0 + 1) });
  await settle();
  assert.deepStrictEqual(seen.splice(0), ["alert:r_c"]);
  assert.deepStrictEqual(takeShown(), ["r_c/alert"]);

  // The streamer shows r_a again, and sends a test: both show; the test
  // isn't recorded.
  deliver({ type: "command", command: { id: "k_9", seq: 9, kind: "show", issued_at: T0 + 2, cheer: cheer("r_a", 2, T0 - 100) } });
  deliver({ type: "command", command: { id: "t_1", kind: "test", issued_at: T0 + 2, cheer: cheer("test_1", 0, T0, { test: true }) } });
  await settle();
  await settle();
  assert.deepStrictEqual(seen.splice(0), ["show:r_a", "test:test_1"]);
  assert.deepStrictEqual(takeShown(), ["cmd/9"]);

  // Paused: what falls due waits, and plays on resume.
  deliver({ type: "status", server_time: T0, alerts: { paused: true, cleared_at: null } });
  deliver({ type: "cheer", cursor: 6, cheer: cheer("r_d", 6, T0 + 3) });
  await settle();
  assert.deepStrictEqual(seen.splice(0), []);
  deliver({ type: "status", server_time: T0, alerts: { paused: false, cleared_at: null } });
  await settle();
  assert.deepStrictEqual(seen.splice(0), ["alert:r_d"]);
  takeShown();

  // Reconnected as a browser preview: r_e fell due before it connected, so
  // it isn't caught up, and nothing is recorded; a live one still shows.
  deliver(hello({ in_obs: false, server_time: T0 + 10 }));
  deliver({ type: "cheer", cursor: 7, cheer: cheer("r_e", 7, T0 + 5) });
  deliver({ type: "cheer", cursor: 8, cheer: cheer("r_f", 8, T0 + 11) });
  await settle();
  assert.deepStrictEqual(seen.splice(0), ["alert:r_f"]);
  assert.deepStrictEqual(takeShown(), []);

  // A goal-style occurrence: live once, and not again on the same page.
  assert.strictEqual(cf.due("goal/reached", 8, T0 + 11), true);
  cf.shown("goal/reached", 8, T0 + 11);
  assert.strictEqual(cf.due("goal/reached", 8, T0 + 11), false);
  // A later crossing of the same key shows again.
  assert.strictEqual(cf.due("goal/reached", 9, T0 + 12), true);
  assert.deepStrictEqual(shownPosts(), []);
});

test("the streamer's currency, from hello and as it changes", async () => {
  const cf = Cheerflow.overlay({});
  // The bus is the module's, and the test above left its overlay on it, so
  // what's checked is the latest heard, not how often.
  let heard;
  cf.onStreamer((streamer) => { heard = streamer.currency && streamer.currency.code; });
  assert.deepStrictEqual(cf.streamer, { currency: null });
  deliver(hello({ streamer: { currency: { code: "USD", places: 2 } } }));
  assert.strictEqual(heard, "USD");
  assert.deepStrictEqual(cf.streamer.currency, { code: "USD", places: 2 });
  deliver({ type: "streamer", streamer: { currency: { code: "JPY", places: 0 } } });
  assert.strictEqual(heard, "JPY");
  deliver({ type: "streamer", streamer: { currency: null } });
  assert.strictEqual(heard, null);
  assert.deepStrictEqual(cf.streamer, { currency: null });
});

test("totals are in the streamer's currency, even at zero", () => {
  const usd = { currency: { code: "USD", places: 2 } };
  assert.deepStrictEqual(Cheerflow.totalIn("local", usd), usd.currency);
  assert.strictEqual(Cheerflow.totalIn("sats", usd), null);
  assert.strictEqual(Cheerflow.totalIn("local", { currency: null }), null);
  // The locale is the machine's; the places are the currency's.
  assert.match(Cheerflow.formatTotal(0, usd.currency), /0\.00/);
  assert.match(Cheerflow.formatTotal(3.5, usd.currency), /3\.50/);
  assert.doesNotMatch(Cheerflow.formatTotal(1200, { code: "JPY", places: 0 }), /[.,]00/);
  assert.match(Cheerflow.formatTotal(1.5, { code: "KWD", places: 3 }), /1\.500/);
  assert.strictEqual(Cheerflow.formatTotal(3.5, null), `${(4).toLocaleString()} sats`);
});

test("this stream: the open session, else the last, else nothing yet", async () => {
  const cf = Cheerflow.overlay({});
  let heard = null;
  cf.onStream((stream) => { heard = stream; });
  posted.length = 0;

  // No session open: the page asks for the last one. (Overlays of the
  // tests above share the bus, so each asks.)
  deliver(hello({ session: null }));
  const asked = posted.filter((m) => m.type === "sessions");
  assert.ok(asked.length >= 1);
  for (const ask of asked) assert.deepStrictEqual(ask, { type: "sessions", limit: 1 });
  const none = Cheerflow.periodRange("session", { stream: cf.stream, now: T0 * 1000 });
  assert.deepStrictEqual(none, { start: T0, end: T0 - 1 }, "empty before any stream");
  assert.strictEqual(Cheerflow.inRange(T0, none), false);

  const last = { id: 1, started_at: T0 - 7200, ended_at: T0 - 3600 };
  deliver({ type: "sessions", sessions: [last] });
  assert.deepStrictEqual(cf.stream, { current: null, last });
  const between = Cheerflow.periodRange("session", { stream: cf.stream });
  assert.deepStrictEqual(between, { start: T0 - 7200, end: T0 - 3600 });
  assert.strictEqual(Cheerflow.inRange(T0 - 3600, between), true);
  assert.strictEqual(Cheerflow.inRange(T0 - 3599, between), false);

  // A stream starts: from its start, open-ended.
  heard = null;
  deliver({ type: "status", server_time: T0, session: { id: 2, started_at: T0 - 60 } });
  assert.strictEqual(heard.current.id, 2);
  assert.deepStrictEqual(Cheerflow.periodRange("session", { stream: cf.stream }), { start: T0 - 60, end: null });
  assert.strictEqual(Cheerflow.periodStart("session", { stream: cf.stream }), T0 - 60);
  // The same session again changes nothing.
  heard = null;
  deliver({ type: "status", server_time: T0, session: { id: 2, started_at: T0 - 60 } });
  assert.strictEqual(heard, null);

  // Other periods are unchanged: open-ended from their start.
  assert.deepStrictEqual(Cheerflow.periodRange("since", { since: 5 }), { start: 5, end: null });

  // A goal crossed after the stream ended isn't this stream's.
  const add = (payment) => payment.sats;
  const cheers = [cheer("in", 1, T0 - 7000), cheer("after", 2, T0 - 100)];
  assert.strictEqual(Cheerflow.crossing(cheers, between.start, 2000, add, between.end), null);
  assert.strictEqual(Cheerflow.crossing(cheers, between.start, 2000, add).cheer, "after");
});

test("the shell passes on every message the helper sends", () => {
  const fs = require("node:fs");
  const lib = path.join(__dirname, "../src/overlay/web/lib");
  const helper = fs.readFileSync(path.join(lib, "cheerflow-widget.js"), "utf8");
  const shell = fs.readFileSync(path.join(lib, "shell.js"), "utf8");
  const sent = new Set([...helper.matchAll(/post\(\{ type: "(\w+)"/g)].map((m) => m[1]));
  // `ready` and `upload` the shell handles itself.
  for (const own of ["ready", "upload"]) sent.delete(own);
  const overlay = /overlay: \[([^\]]*)\]/.exec(shell)[1];
  for (const type of sent) assert.ok(overlay.includes(`"${type}"`), `the shell drops "${type}" from overlay pages`);
  assert.ok(sent.has("sessions"));
});
