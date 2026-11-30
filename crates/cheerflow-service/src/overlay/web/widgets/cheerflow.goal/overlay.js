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

// The period's { start, end }; end null while it runs.
const range = () => Cheerflow.periodRange(cf.settings.period, {
  timezone: cf.hello && cf.hello.timezone, weekStart: Number(cf.settings.week_start), since: cf.settings.since,
  stream: cf.stream,
});

// What a payment adds, in `currency` (null for sats): counted payments
// only, and below-min cheers only if the settings say so
// (browser-source.md §5.3).
const amountOf = (currency) => (payment, cheer) => {
  if (!payment.counted) return 0;
  if (!cf.settings.include_below_min && Cheerflow.cheerState(cheer, cf.now()) === "below_min") return 0;
  if (!currency) return Number(payment.sats) || 0;
  // Without an amount in my currency (no rate then, or another currency
  // then), it can't be added up.
  const local = payment.local;
  return local && local.currency === currency.code ? Number(local.value) || 0 : 0;
};

const render = () => {
  const s = cf.settings;
  const root = document.documentElement.style;
  root.setProperty("--size", Cheerflow.cssSize(s.font_size, defaults.font_size));
  root.setProperty("--text", s.text_color);
  root.setProperty("--bar", s.bar_color);
  root.setProperty("--track", s.track_color);
  const period = range();
  // In the streamer's currency, even with nothing counted yet; in sats if
  // set so, or with no currency set.
  const currency = Cheerflow.totalIn(s.unit, cf.streamer);
  const add = amountOf(currency);
  let total = 0;
  for (const cheer of cheers.values()) {
    for (const payment of cheer.payments) {
      if (!Cheerflow.inRange(payment.at, period)) continue;
      total += add(payment, cheer);
    }
  }
  const target = Math.max(0, Number(s.target) || 0);
  const format = (n) => Cheerflow.formatTotal(n, currency);
  Cheerflow.text(document.getElementById("title"), s.title);
  Cheerflow.text(document.getElementById("numbers"), `${format(total)} / ${format(target)}`);
  const share = target > 0 ? Math.min(1, total / target) : 0;
  document.getElementById("bar").style.width = `${(share * 100).toFixed(2)}%`;
  celebrate(period, target, add);
};

// Once per crossing, on every page live, and caught up by OBS after a
// reload (browser-source.md §5.4.2): the payment that crossed the target,
// added up in seq order, is what's recorded.
const celebrate = async (period, target, add) => {
  if (!cf.settings.celebrate || celebrating || target <= 0) return;
  const crossed = Cheerflow.crossing([...cheers.values()], period.start, target, add, period.end);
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
  const from = range().start;
  if (subscribedFrom !== null && from >= subscribedFrom) return;
  subscribedFrom = from;
  cf.subscribe({ since: from }, (cheer) => { cheers.set(cheer.id, cheer); render(); });
};

cf.onSettings(() => { subscribe(); render(); });
cf.onStreamer(() => render());
// A stream starting or ending moves "this stream".
cf.onStream(() => { subscribe(); render(); });
// Periods roll over, and cheers expire.
setInterval(render, 30 * 1000);
