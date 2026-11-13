"use strict";
const defaults = {
  title: "Stream goal", target: 100, unit: "local", period: "since", week_start: 1, since: 0,
  include_below_min: true, font_size: "23.3vmin", text_color: "#ffffff", bar_color: "#f7931a",
  track_color: "#00000080",
};
const cf = Cheerflow.overlay({ defaults });
const cheers = new Map();
let subscribedFrom = null;

const start = () => Cheerflow.periodStart(cf.settings.period, {
  timezone: cf.hello && cf.hello.timezone, weekStart: Number(cf.settings.week_start), since: cf.settings.since,
});

const render = () => {
  const s = cf.settings;
  const root = document.documentElement.style;
  root.setProperty("--size", Cheerflow.cssSize(s.font_size, defaults.font_size));
  root.setProperty("--text", s.text_color);
  root.setProperty("--bar", s.bar_color);
  root.setProperty("--track", s.track_color);
  const from = start();
  let total = 0;
  let currency = null;
  // Without a currency set (or before any rate), count sats.
  const unit = s.unit === "sats" || ![...cheers.values()].some((c) => c.local) ? "sats" : "local";
  for (const cheer of cheers.values()) {
    if (cheer.at < from) continue;
    if (cheer.kind === "below_min" && !s.include_below_min) continue;
    if (unit === "sats") total += Number(cheer.sats) || 0;
    // Without an amount in my currency (no rate then), it can't be added up.
    else if (cheer.local) { total += Number(cheer.local.value) || 0; currency = cheer.local.currency; }
  }
  const target = Math.max(0, Number(s.target) || 0);
  const format = (n) => {
    if (unit === "sats" || !currency) return `${Math.round(n).toLocaleString()} sats`;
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
};

const subscribe = () => {
  const from = start();
  if (subscribedFrom !== null && from >= subscribedFrom) return;
  subscribedFrom = from;
  cf.subscribe({ since: from }, (cheer) => { cheers.set(cheer.id, cheer); render(); });
};

cf.onSettings(() => { subscribe(); render(); });
setInterval(render, 60 * 1000);
