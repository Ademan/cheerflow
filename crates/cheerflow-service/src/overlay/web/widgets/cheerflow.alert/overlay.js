"use strict";
const defaults = {
  template: "{name} cheered {amount}!", anonymous: "Someone", amount: "local", duration: 8,
  show_message: true, follow_suggestion: true, image: null, sound: null, volume: 0.8,
  font_size: "8vmin", text_color: "#ffffff", accent_color: "#f7931a", position: "bottom",
};
const cf = Cheerflow.overlay({ defaults });
const stage = document.getElementById("stage");
const box = document.getElementById("alert");
const image = document.getElementById("image");
const headline = document.getElementById("headline");
const message = document.getElementById("message");

cf.onSettings((settings) => {
  stage.className = settings.position;
  document.documentElement.style.setProperty("--size", Cheerflow.cssSize(settings.font_size, defaults.font_size));
  document.documentElement.style.setProperty("--text", settings.text_color);
  document.documentElement.style.setProperty("--accent", settings.accent_color);
});

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// The headline from the template, with the name and amount highlighted,
// built from text nodes only.
const renderHeadline = (template, name, amount) => {
  headline.replaceChildren();
  for (const part of String(template).split(/(\{name\}|\{amount\})/)) {
    if (part === "{name}" || part === "{amount}") {
      const span = document.createElement("span");
      span.className = "accent";
      Cheerflow.text(span, part === "{name}" ? name : amount);
      headline.appendChild(span);
    } else if (part) {
      headline.appendChild(document.createTextNode(part));
    }
  }
};

cf.onAlert(
  async (alert, settings) => {
    const cheer = alert.cheer;
    // Follow the service's suggestion: a top-up that didn't pay for a
    // message shows the name only (browser-source.md §5.3).
    const withMessage = settings.show_message && cheer.message &&
      (!settings.follow_suggestion || alert.suggest === "alert");
    const name = (cheer.name || "").trim() || settings.anonymous;
    renderHeadline(settings.template, name, Cheerflow.formatAmount(cheer, settings.amount));
    Cheerflow.text(message, withMessage ? cheer.message : "");
    message.hidden = !withMessage;
    const src = Cheerflow.assetUrl(settings.image);
    image.hidden = !src;
    if (src) image.src = src;
    const sound = Cheerflow.assetUrl(settings.sound);
    if (sound) {
      const audio = new Audio(sound);
      audio.volume = Math.max(0, Math.min(1, Number(settings.volume)));
      audio.play().catch(() => {});
    }
    box.hidden = false;
    await sleep(30);
    box.classList.add("visible");
    await sleep(Math.max(1, Number(settings.duration) || 8) * 1000);
    box.classList.remove("visible");
    await sleep(450);
    box.hidden = true;
  },
  // Below min never alerts unless the streamer turned suggestions off.
  (alert, settings) => !settings.follow_suggestion || alert.suggest !== "none",
);
