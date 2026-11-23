"use strict";
const defaults = {
  title: "Top cheerers", period: "month", week_start: 1, since: 0, count: 5, rank_by: "local",
  include_below_min: false, anonymous: "Someone", font_size: "5.6vmin", text_color: "#ffffff",
  accent_color: "#f7931a",
};
const cf = Cheerflow.overlay({ defaults });
const board = document.getElementById("board");
const title = document.getElementById("title");
// Each cheer's latest version, by id.
const cheers = new Map();
let subscribedFrom = null;

const start = () => Cheerflow.periodStart(cf.settings.period, {
  timezone: cf.hello && cf.hello.timezone, weekStart: Number(cf.settings.week_start), since: cf.settings.since,
});

const render = () => {
  const s = cf.settings;
  document.documentElement.style.setProperty("--size", Cheerflow.cssSize(s.font_size, defaults.font_size));
  document.documentElement.style.setProperty("--text", s.text_color);
  document.documentElement.style.setProperty("--accent", s.accent_color);
  Cheerflow.text(title, s.title);
  const from = start();
  const now = cf.now();
  const donors = new Map();
  let currency = null;
  // Without a currency set (or before any rate), rank by sats.
  const by = s.rank_by === "sats" || ![...cheers.values()].some((c) => c.local) ? "sats" : "local";
  for (const cheer of cheers.values()) {
    // Listed once paid in full, or expired short but at least the minimum
    // (browser-source.md §5.3); below the minimum only if the settings say.
    const state = Cheerflow.cheerState(cheer, now);
    if (state === "pending" || (state === "below_min" && !s.include_below_min)) continue;
    let total = 0;
    let counted = false;
    for (const payment of cheer.payments) {
      if (!payment.counted || payment.at < from) continue;
      counted = true;
      if (by === "sats") total += Number(payment.sats) || 0;
      // Without an amount in my currency (no rate then), it can't be added up.
      else if (payment.local) { total += Number(payment.local.value) || 0; currency = payment.local.currency; }
    }
    if (!counted) continue;
    const donor = donors.get(cheer.donor) || { total: 0, name: null, at: 0 };
    donor.total += total;
    // The latest name the donor used, for paid cheers only.
    const name = state !== "below_min" && (cheer.name || "").trim();
    if (name && cheer.requested_at >= donor.at) { donor.name = name; donor.at = cheer.requested_at; }
    donors.set(cheer.donor, donor);
  }
  const top = [...donors.values()].sort((a, b) => b.total - a.total)
    .slice(0, Math.max(1, Number(s.count) || 5));
  const format = (total) => {
    if (by === "sats" || !currency) return `${Math.round(total).toLocaleString()} sats`;
    try {
      return new Intl.NumberFormat(undefined, { style: "currency", currency }).format(total);
    } catch {
      return `${total.toFixed(2)} ${currency}`;
    }
  };
  board.replaceChildren(...top.map((donor) => {
    const item = document.createElement("li");
    const name = document.createElement("span");
    name.className = "name";
    Cheerflow.text(name, donor.name || s.anonymous);
    const amount = document.createElement("span");
    amount.className = "amount";
    Cheerflow.text(amount, format(donor.total));
    item.append(amount, name);
    return item;
  }));
};

const subscribe = () => {
  // History back to the period's start; a new period needs nothing older.
  const from = start();
  if (subscribedFrom !== null && from >= subscribedFrom) return;
  subscribedFrom = from;
  cf.subscribe({ since: from }, (cheer) => { cheers.set(cheer.id, cheer); render(); });
};

cf.onSettings(() => { subscribe(); render(); });
// Periods roll over, and cheers expire.
setInterval(render, 30 * 1000);
