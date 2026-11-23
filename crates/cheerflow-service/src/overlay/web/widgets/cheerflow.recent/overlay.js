"use strict";
const defaults = {
  count: 5, layout: "list", show_messages: true, include_below_min: false, amount: "local",
  anonymous: "Someone", font_size: "7vmin", text_color: "#ffffff", accent_color: "#f7931a",
};
const cf = Cheerflow.overlay({ defaults });
const list = document.getElementById("list");
// Each cheer's latest version, by id.
const cheers = new Map();

const lastPaid = (cheer) => Math.max(0, ...cheer.payments.map((p) => p.at));

const render = () => {
  const s = cf.settings;
  document.documentElement.style.setProperty("--size", Cheerflow.cssSize(s.font_size, defaults.font_size));
  document.documentElement.style.setProperty("--text", s.text_color);
  document.documentElement.style.setProperty("--accent", s.accent_color);
  list.className = s.layout === "ticker" ? "ticker" : "";
  const now = cf.now();
  // A cheer is listed once it's paid in full, or expired short but at
  // least the minimum: never a part payment on its own (browser-source.md
  // §5.3). Below the minimum only if the settings say so.
  const shown = [...cheers.values()]
    .map((cheer) => [cheer, Cheerflow.cheerState(cheer, now)])
    .filter(([, state]) => state === "complete" || state === "short"
      || (state === "below_min" && s.include_below_min))
    .sort((a, b) => lastPaid(b[0]) - lastPaid(a[0]))
    .slice(0, Math.max(1, Number(s.count) || 5));
  list.replaceChildren(...shown.map(([cheer, state]) => {
    const item = document.createElement("li");
    // Below min: neither name nor message was paid for.
    const paid = state !== "below_min";
    const name = document.createElement("span");
    name.className = "name";
    Cheerflow.text(name, (paid && (cheer.name || "").trim()) || s.anonymous);
    const amount = document.createElement("span");
    amount.className = "amount";
    Cheerflow.text(amount, Cheerflow.formatAmount(cheer, s.amount));
    item.append(name, amount);
    if (s.show_messages && paid && cheer.message) {
      // The viewer's words, quoted.
      const message = document.createElement("q");
      message.className = "message";
      Cheerflow.text(message, cheer.message);
      item.append(message);
    }
    return item;
  }));
};

cf.onSettings(render);
// The last month is plenty for a short list.
cf.subscribe({ since: Math.floor(Date.now() / 1000) - 30 * 86400 }, (cheer) => {
  cheers.set(cheer.id, cheer);
  render();
});
// Cheers expire: a short one is listed then.
setInterval(render, 10 * 1000);
