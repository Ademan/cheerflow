"use strict";
Cheerflow.settingsPage().then((page) => {
  const since = document.getElementById("since");
  const showSince = (settings) => Cheerflow.text(since, settings.since
    ? `Counting since ${new Date(settings.since * 1000).toLocaleString()}` : "Counting all cheers");
  const form = CheerflowForm.bind(document.getElementById("form"), page, {
    status: document.getElementById("status"),
    onFill: showSince,
    onRead: (settings) => Object.assign(settings, { week_start: Number(settings.week_start) }),
  });
  document.getElementById("reset").addEventListener("click", async () => {
    const settings = Object.assign(form.read(), { since: Math.floor(Date.now() / 1000), period: "since" });
    await form.save(settings);
  });
});
