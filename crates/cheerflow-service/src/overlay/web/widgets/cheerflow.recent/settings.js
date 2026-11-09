"use strict";
Cheerflow.settingsPage().then((page) => {
  CheerflowForm.bind(document.getElementById("form"), page, { status: document.getElementById("status") });
});
