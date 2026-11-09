"use strict";
Cheerflow.settingsPage().then((page) => {
  const since = document.getElementById("since");
  const showSince = (settings) => Cheerflow.text(since, settings.since
    ? `Last reset ${new Date(settings.since * 1000).toLocaleString()}` : "Never reset");
  const form = CheerflowForm.bind(document.getElementById("form"), page, {
    status: document.getElementById("status"),
    onFill: showSince,
    onRead: (settings) => Object.assign(settings, { week_start: Number(settings.week_start) }),
  });
  document.getElementById("reset").addEventListener("click", async () => {
    // Resetting means counting from now: the "since" period.
    const settings = Object.assign(form.read(), { since: Math.floor(Date.now() / 1000), period: "since" });
    await form.save(settings);
  });
});
