"use strict";
const defaults = {
  count: 5, layout: "list", show_messages: true, include_below_min: false, amount: "local",
  anonymous: "Someone", font_size: "7vmin", text_color: "#ffffff", accent_color: "#f7931a",
};
const cf = Cheerflow.overlay({ defaults });
const list = document.getElementById("list");
let cheers = [];

const render = () => {
  const s = cf.settings;
  document.documentElement.style.setProperty("--size", Cheerflow.cssSize(s.font_size, defaults.font_size));
  document.documentElement.style.setProperty("--text", s.text_color);
  document.documentElement.style.setProperty("--accent", s.accent_color);
  list.className = s.layout === "ticker" ? "ticker" : "";
  const shown = cheers
    .filter((c) => s.include_below_min || c.kind !== "below_min")
    .slice(-Math.max(1, Number(s.count) || 5))
    .reverse();
  list.replaceChildren(...shown.map((cheer) => {
    const item = document.createElement("li");
    // Below min: neither name nor message was paid for.
    const paid = cheer.kind !== "below_min";
    const name = document.createElement("span");
    name.className = "name";
    Cheerflow.text(name, (paid && (cheer.name || "").trim()) || s.anonymous);
    const amount = document.createElement("span");
    amount.className = "amount";
    Cheerflow.text(amount, Cheerflow.formatAmount(cheer, s.amount));
    item.append(name, amount);
    // A message only where it was paid for: the cheer, or a top-up that
    // meets min on its own.
    if (s.show_messages && paid && cheer.meets_min && cheer.message) {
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
  cheers.push(cheer);
  if (cheers.length > 200) cheers = cheers.slice(-100);
  render();
});
