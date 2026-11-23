"use strict";
const defaults = {
  template: "{name} cheered {amount}!", topup_template: "{name} added {amount}!",
  anonymous: "Someone", amount: "local", duration: 8, show_message: true,
  short_cheers: false, replays: true, cooldown: 60, image: null, sound: null, volume: 0.8,
  font_size: "8vmin", text_color: "#ffffff", accent_color: "#f7931a", position: "bottom",
};
const form = document.getElementById("form");
const status = document.getElementById("status");
const say = (text) => Cheerflow.text(status, text);

Cheerflow.settingsPage({ defaults }).then((page) => {
  let assets = { image: page.settings.image, sound: page.settings.sound };
  const sizes = CheerflowForm.sizes(form);
  const fill = (settings) => {
    for (const element of form.elements) {
      if (!element.name || !(element.name in settings)) continue;
      if (element.type === "checkbox") element.checked = !!settings[element.name];
      else element.value = settings[element.name];
    }
    sizes.fill(settings);
    assets = { image: settings.image, sound: settings.sound };
    Cheerflow.text(document.getElementById("image-state"), assets.image ? "Image set" : "No image");
    Cheerflow.text(document.getElementById("sound-state"), assets.sound ? "Sound set" : "No sound");
  };
  const read = () => {
    const settings = Object.assign({}, page.settings);
    for (const element of form.elements) {
      if (!element.name) continue;
      if (element.type === "checkbox") settings[element.name] = element.checked;
      else if (element.type === "number" || element.type === "range") settings[element.name] = Number(element.value);
      else settings[element.name] = element.value;
    }
    return Object.assign(sizes.read(settings), assets);
  };
  fill(page.settings);
  page.onChange((settings) => { fill(settings); say("Changed in another window"); });

  for (const kind of ["image", "sound"]) {
    document.getElementById(`${kind}-file`).addEventListener("change", async (event) => {
      const file = event.target.files[0];
      if (!file) return;
      say("Uploading…");
      try {
        assets[kind] = await page.upload(file);
        Cheerflow.text(document.getElementById(`${kind}-state`), `${file.name}, not saved yet`);
        say("");
      } catch (error) {
        say(`Upload failed: ${error.message}`);
      }
    });
    document.getElementById(`${kind}-clear`).addEventListener("click", () => {
      assets[kind] = null;
      Cheerflow.text(document.getElementById(`${kind}-state`), `No ${kind}, not saved yet`);
    });
  }

  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    try {
      await page.save(read());
      say("Saved");
    } catch (error) {
      say(`Not saved: ${error.message}`);
    }
  });
  document.getElementById("test").addEventListener("click", async () => {
    try {
      await page.testAlert({ name: "Satoshi", message: "This is a test cheer." });
      say("Test sent to OBS");
    } catch (error) {
      say(`No test: ${error.message}`);
    }
  });
});
