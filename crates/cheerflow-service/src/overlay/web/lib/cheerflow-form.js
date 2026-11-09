// cheerflow-form.js: binds a plain HTML form to a widget's settings, for
// simple settings pages. Inputs are matched by name; checkboxes are
// booleans, number and range inputs numbers, everything else strings.
//
//   CheerflowForm.bind(form, page, { status: element, onFill: fn })
"use strict";
(() => {
  const CheerflowForm = {
    bind(form, page, options = {}) {
      const say = (text) => { if (options.status) Cheerflow.text(options.status, text); };
      const fill = (settings) => {
        for (const element of form.elements) {
          if (!element.name || !(element.name in settings)) continue;
          if (element.type === "checkbox") element.checked = !!settings[element.name];
          else element.value = settings[element.name] ?? "";
        }
        if (options.onFill) options.onFill(settings);
      };
      const read = () => {
        const settings = Object.assign({}, page.settings);
        for (const element of form.elements) {
          if (!element.name) continue;
          if (element.type === "checkbox") settings[element.name] = element.checked;
          else if (element.type === "number" || element.type === "range") {
            settings[element.name] = element.value === "" ? null : Number(element.value);
          } else settings[element.name] = element.value;
        }
        return options.onRead ? options.onRead(settings) : settings;
      };
      fill(page.settings);
      page.onChange((settings) => { fill(settings); say("Changed in another window"); });
      form.addEventListener("submit", async (event) => {
        event.preventDefault();
        try {
          await page.save(read());
          say("Saved");
        } catch (error) {
          say(`Not saved: ${error.message}`);
        }
      });
      return { fill, read, save: async (settings) => { await page.save(settings); fill(settings); say("Saved"); } };
    },
  };
  window.CheerflowForm = CheerflowForm;
})();
