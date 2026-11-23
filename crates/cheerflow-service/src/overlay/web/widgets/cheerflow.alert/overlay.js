"use strict";
const defaults = {
  template: "{name} cheered {amount}!", topup_template: "{name} added {amount}!",
  anonymous: "Someone", amount: "local", duration: 8, show_message: true,
  short_cheers: false, replays: true, cooldown: 60, image: null, sound: null, volume: 0.8,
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

// What to show, and when, is the rules' (browser-source.md §5.4.1): a
// cheer once paid in full, short cheers and top-ups as the settings say,
// and whatever the streamer shows. Each paid for its message.
cf.onAlert(async (alert, settings, control) => {
  const cheer = alert.cheer;
  const withMessage = settings.show_message && cheer.message;
  const name = (cheer.name || "").trim() || settings.anonymous;
  // The amount this alert is for: a top-up's own, else the cheer's.
  const amount = Cheerflow.formatAmount(Object.assign({ requested: cheer.requested }, alert.amount), settings.amount);
  const template = alert.kind === "replay" ? settings.topup_template : settings.template;
  renderHeadline(template, name, amount);
  Cheerflow.text(message, withMessage ? cheer.message : "");
  message.hidden = !withMessage;
  const src = Cheerflow.assetUrl(settings.image);
  image.hidden = !src;
  if (src) image.src = src;
  const sound = Cheerflow.assetUrl(settings.sound);
  let audio = null;
  if (sound) {
    audio = new Audio(sound);
    audio.volume = Math.max(0, Math.min(1, Number(settings.volume)));
    audio.play().catch(() => {});
  }
  box.hidden = false;
  await sleep(30);
  box.classList.add("visible");
  await control.wait(Math.max(1, Number(settings.duration) || 8) * 1000);
  if (audio) audio.pause();
  box.classList.remove("visible");
  await sleep(450);
  box.hidden = true;
});
