// The alert rules' shared cases (alert-rules.json) against the helper
// library's implementation; overlay::rules runs the same cases in Rust.
//
//   node --test crates/cheerflow-service/tests/alert-rules.test.js
"use strict";
const test = require("node:test");
const assert = require("node:assert");
const path = require("node:path");
const rules = require(path.join(__dirname, "../src/overlay/web/lib/cheerflow-widget.js"));
const { cases } = require(path.join(__dirname, "alert-rules.json"));

for (const c of cases) {
  test(c.name, () => {
    assert.strictEqual(rules.cheerState(c.cheer, c.now), c.state, "state");
    const { due, next } = rules.alertsDue(c.cheer, c.settings, c.alert_age, c.now);
    const got = due.map(({ cheer, ...rest }) => {
      assert.strictEqual(cheer, c.cheer.id);
      return rest;
    });
    assert.deepStrictEqual(got, c.due, "due");
    assert.strictEqual(next, c.next, "next");
  });
}

test("sums amounts exactly", () => {
  const eur = (value) => ({ value, currency: "EUR" });
  assert.deepStrictEqual(rules.sumMoney([eur("2.10"), eur("2.90")]), eur("5.00"));
  assert.deepStrictEqual(rules.sumMoney([eur("2.10"), eur("0.5")]), eur("2.60"));
  assert.strictEqual(rules.sumMoney([eur("2.10"), null]), null);
  assert.deepStrictEqual(rules.sumMoney([{ value: "500", currency: "JPY" }, { value: "500", currency: "JPY" }]),
    { value: "1000", currency: "JPY" });
  assert.strictEqual(rules.sumMoney([eur("1.00"), { value: "500", currency: "JPY" }]), null);
});

test("a goal is crossed at the payment that reaches it, in seq order", () => {
  // The user's case: 19,000 so far; a 2,000-sat cheer paid as two 1,000s.
  const earlier = { id: "r_x", payments: [{ seq: 899, at: 900, sats: 19000, counted: true }] };
  const cheer = { id: "r_a", payments: [
    { seq: 901, at: 1011, sats: 1000, counted: true },
    { seq: 900, at: 1010, sats: 1000, counted: true },
  ] };
  const sats = (p) => (p.counted ? p.sats : 0);
  assert.deepStrictEqual(rules.crossing([earlier, cheer], 0, 20000, sats), { seq: 900, at: 1010, cheer: "r_a" });
  assert.strictEqual(rules.crossing([earlier, cheer], 0, 25000, sats), null);
  // A period starting later leaves the earlier cheer out.
  assert.strictEqual(rules.crossing([earlier, cheer], 1000, 20000, sats), null);
  assert.deepStrictEqual(rules.crossing([earlier, cheer], 1000, 2000, sats), { seq: 901, at: 1011, cheer: "r_a" });
});
