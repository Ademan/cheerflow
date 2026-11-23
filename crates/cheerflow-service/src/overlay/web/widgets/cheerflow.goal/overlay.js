"use strict";
const defaults = {
  title: "Stream goal", target: 100, unit: "local", period: "since", week_start: 1, since: 0,
  include_below_min: true, celebrate: true, celebration: "Goal reached!", font_size: "23.3vmin",
  text_color: "#ffffff", bar_color: "#f7931a", track_color: "#00000080",
};
const cf = Cheerflow.overlay({ defaults });
// Each cheer's latest version, by id.
const cheers = new Map();
const celebration = document.getElementById("celebration");
let celebrating = false;

const start = () => Cheerflow.periodStart(cf.settings.period, {
  timezone: cf.hello && cf.hello.timezone, weekStart: Number(cf.settings.week_start), since: cf.settings.since,
});

// Without a currency set (or before any rate), count sats.
const unit = () => (cf.settings.unit === "sats"
  || ![...cheers.values()].some((c) => c.local) ? "sats" : "local");

// What a payment adds: counted payments only, and below-min cheers only if
// the settings say so (browser-source.md §5.3).
const amountOf = (u) => (payment, cheer) => {
  if (!payment.counted) return 0;
  if (!cf.settings.include_below_min && Cheerflow.cheerState(cheer, cf.now()) === "below_min") return 0;
  if (u === "sats") return Number(payment.sats) || 0;
  // Without an amount in my currency (no rate then), it can't be added up.
  return payment.local ? Number(payment.local.value) || 0 : 0;
};

const render = () => {
  const s = cf.settings;
  const root = document.documentElement.style;
  root.setProperty("--size", Cheerflow.cssSize(s.font_size, defaults.font_size));
  root.setProperty("--text", s.text_color);
  root.setProperty("--bar", s.bar_color);
  root.setProperty("--track", s.track_color);
  const from = start();
  const u = unit();
  const add = amountOf(u);
  let total = 0;
  let currency = null;
  for (const cheer of cheers.values()) {
    for (const payment of cheer.payments) {
      if (payment.at < from) continue;
      total += add(payment, cheer);
      if (payment.local) currency = payment.local.currency;
    }
  }
  const target = Math.max(0, Number(s.target) || 0);
  const format = (n) => {
    if (u === "sats" || !currency) return `${Math.round(n).toLocaleString()} sats`;
    try {
      return new Intl.NumberFormat(undefined, { style: "currency", currency }).format(n);
    } catch {
      return `${n.toFixed(2)} ${currency}`;
    }
  };
  Cheerflow.text(document.getElementById("title"), s.title);
  Cheerflow.text(document.getElementById("numbers"), `${format(total)} / ${format(target)}`);
  const share = target > 0 ? Math.min(1, total / target) : 0;
  document.getElementById("bar").style.width = `${(share * 100).toFixed(2)}%`;
  celebrate(from, target, add);
};

// Once per crossing, on every page live, and caught up by OBS after a
// reload (browser-source.md §5.4.2): the payment that crossed the target,
// added up in seq order, is what's recorded.
const celebrate = async (from, target, add) => {
  if (!cf.settings.celebrate || celebrating || target <= 0) return;
  const crossed = Cheerflow.crossing([...cheers.values()], from, target, add);
  if (!crossed || !cf.due("goal/reached", crossed.seq, crossed.at)) return;
  celebrating = true;
  cf.shown("goal/reached", crossed.seq, crossed.at, null);
  Cheerflow.text(celebration, cf.settings.celebration);
  celebration.hidden = false;
  await new Promise((resolve) => setTimeout(resolve, 30));
  celebration.classList.add("visible");
  await new Promise((resolve) => setTimeout(resolve, 6000));
  celebration.classList.remove("visible");
  await new Promise((resolve) => setTimeout(resolve, 450));
  celebration.hidden = true;
  celebrating = false;
};

let subscribedFrom = null;
const subscribe = () => {
  const from = start();
  if (subscribedFrom !== null && from >= subscribedFrom) return;
  subscribedFrom = from;
  cf.subscribe({ since: from }, (cheer) => { cheers.set(cheer.id, cheer); render(); });
};

cf.onSettings(() => { subscribe(); render(); });
// Periods roll over, and cheers expire.
setInterval(render, 30 * 1000);
