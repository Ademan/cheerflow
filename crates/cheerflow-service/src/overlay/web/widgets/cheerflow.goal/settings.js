"use strict";
Cheerflow.settingsPage().then((page) => {
  const since = document.getElementById("since");
  const showSince = (settings) => Cheerflow.text(since, settings.since
    ? `Counting since ${new Date(settings.since * 1000).toLocaleString()}` : "Counting all cheers");
  const formElement = document.getElementById("form");
  const target = formElement.elements.target;
  const unit = formElement.elements.unit;
  const hint = document.getElementById("target-hint");
  // The target takes the places of what the goal counts in: the streamer's
  // currency's, or whole sats.
  const places = () => {
    const currency = Cheerflow.totalIn(unit.value, page.streamer);
    return currency ? Number(currency.places) : 0;
  };
  // Shown with those places once filled in; what the streamer is typing
  // is left alone, and the browser points out places that don't fit.
  const fitTarget = (reshow) => {
    const currency = Cheerflow.totalIn(unit.value, page.streamer);
    const p = places();
    target.step = p ? (1 / 10 ** p).toFixed(p) : "1";
    if (reshow && target.value !== "") target.value = Number(target.value).toFixed(p);
    Cheerflow.text(hint, currency ? `The target is in ${currency.code}.`
      : unit.value === "sats" ? "The target is in sats."
        : "No currency is set in Cheerflow's settings, so the target is in sats.");
  };
  const form = CheerflowForm.bind(formElement, page, {
    status: document.getElementById("status"),
    onFill: (settings) => { showSince(settings); fitTarget(true); },
    onRead: (settings) => Object.assign(settings, {
      week_start: Number(settings.week_start),
      target: settings.target === null ? null : Number(settings.target.toFixed(places())),
    }),
  });
  unit.addEventListener("change", () => fitTarget(false));
  page.onStreamer(() => fitTarget(true));
  document.getElementById("reset").addEventListener("click", async () => {
    const settings = Object.assign(form.read(), { since: Math.floor(Date.now() / 1000), period: "since" });
    await form.save(settings);
  });
});
