// cheerflow-form.js: binds a plain HTML form to a widget's settings, for
// simple settings pages. Inputs are matched by name; checkboxes are
// booleans, number and range inputs numbers, everything else strings.
//
//   CheerflowForm.bind(form, page, { status: element, onFill: fn })
//
// A size setting ("48px", "8vmin"; Cheerflow.parseSize) is a number input
// with data-size="<setting>" and no name, beside a unit select with
// data-size-unit="<setting>" offering px and vmin. The number input's
// min, max and step are for px; data-ref is the shorter side of the
// widget's suggested size in px, for converting when the unit changes.
// CheerflowForm.sizes(form) handles them for pages that don't use bind.
"use strict";
(() => {
  // Bounds for units relative to the browser source's size.
  const RELATIVE = { min: "1", max: "50", step: "0.1" };
  const round = (value, places) => Math.round(value * 10 ** places) / 10 ** places;

  const sizes = (form) => {
    const fields = [...form.querySelectorAll("[data-size]")].map((number) => {
      const name = number.dataset.size;
      const unit = form.querySelector(`[data-size-unit="${name}"]`);
      const px = { min: number.min, max: number.max, step: number.step || "1" };
      let shown = unit.value;
      const bound = () => {
        const bounds = unit.value === "px" ? px : RELATIVE;
        number.min = bounds.min;
        number.max = bounds.max;
        number.step = bounds.step;
      };
      // Switching between px and a relative unit keeps the size the same
      // at the widget's suggested browser source size.
      unit.addEventListener("change", () => {
        const ref = Number(number.dataset.ref);
        const value = Number(number.value);
        if (ref > 0 && value > 0 && (shown === "px") !== (unit.value === "px")) {
          number.value = shown === "px" ? round((value * 100) / ref, 1) : Math.round((value * ref) / 100);
        }
        shown = unit.value;
        bound();
      });
      return {
        fill(settings) {
          if (!(name in settings)) return;
          const size = Cheerflow.parseSize(settings[name]);
          // A unit set elsewhere (vh, say) is kept, not lost on save.
          if (size && ![...unit.options].some((option) => option.value === size.unit)) {
            unit.add(new Option(size.unit, size.unit));
          }
          number.value = size ? size.value : "";
          if (size) unit.value = size.unit;
          shown = unit.value;
          bound();
        },
        read(settings) {
          settings[name] = number.value === "" ? null : `${Number(number.value)}${unit.value}`;
        },
      };
    });
    return {
      fill(settings) { for (const field of fields) field.fill(settings); },
      read(settings) { for (const field of fields) field.read(settings); return settings; },
    };
  };

  const CheerflowForm = {
    sizes,

    bind(form, page, options = {}) {
      const say = (text) => { if (options.status) Cheerflow.text(options.status, text); };
      const sizeFields = sizes(form);
      const fill = (settings) => {
        for (const element of form.elements) {
          if (!element.name || !(element.name in settings)) continue;
          if (element.type === "checkbox") element.checked = !!settings[element.name];
          else element.value = settings[element.name] ?? "";
        }
        sizeFields.fill(settings);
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
        sizeFields.read(settings);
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
