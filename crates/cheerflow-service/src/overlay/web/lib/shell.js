// The shell page (browser-source.md §2.1, §8.3): what an OBS URL, or a
// settings URL, actually loads. It holds the connection to Cheerflow and
// runs the widget in a sandboxed iframe, relaying messages both ways. The
// widget never sees the URL's token or the connection.
"use strict";
(() => {
  const config = JSON.parse(document.getElementById("cf-config").textContent);
  // Messages a widget may send, by mode.
  const allowed = {
    overlay: ["shown", "subscribe", "sessions", "visibility"],
    settings: ["save", "test_alert", "subscribe", "sessions"],
    preview: ["subscribe", "sessions"],
  }[config.mode];

  const frame = document.createElement("iframe");
  // Settings pages are forms: without allow-forms, a sandboxed frame's
  // form is never submitted and its submit event never fires. Widgets'
  // CSP (form-action 'none') stops a submission going anywhere.
  frame.setAttribute("sandbox", config.mode === "settings" ? "allow-scripts allow-forms" : "allow-scripts");
  frame.setAttribute("allow", "autoplay");
  // Named by the widget, from its manifest; the tab too, for settings.
  frame.setAttribute("title", config.name);
  document.title = config.mode === "settings" ? `${config.name} settings` : config.name;
  frame.src = config.widget_src;
  document.body.appendChild(frame);

  // Until the widget says it is ready, its messages wait here.
  let ready = false;
  const waiting = [];
  const toWidget = (message) => {
    if (ready) frame.contentWindow.postMessage(message, "*");
    else waiting.push(message);
  };

  let socket = null;
  let backoff = 500;
  // The widget's version as this page loaded it. A page left open (OBS
  // keeps its browser sources running) would otherwise go on running the
  // old code after Cheerflow updates the widget: reconnecting to a newer
  // version reloads the page.
  let loadedVersion = null;
  const connect = () => {
    const url = new URL("ws" + (config.mode === "preview" ? "?preview=1" : ""), location.href);
    url.protocol = location.protocol === "https:" ? "wss:" : "ws:";
    socket = new WebSocket(url);
    socket.onopen = () => { backoff = 500; };
    socket.onmessage = (event) => {
      let message;
      try { message = JSON.parse(event.data); } catch { return; }
      if (message.type === "hello") {
        const version = message.widget && message.widget.version;
        if (loadedVersion === null) loadedVersion = version;
        else if (version !== loadedVersion) {
          location.reload();
          return;
        }
        applyCss(message.custom_css || "");
        // Only OBS pages catch up and record what they showed
        // (browser-source.md §5.4.2); the widget can't see OBS from its
        // sandbox, so it's told.
        message.in_obs = !!window.obsstudio;
      }
      toWidget(message);
    };
    socket.onclose = () => {
      toWidget({ type: "disconnected" });
      setTimeout(connect, backoff);
      backoff = Math.min(backoff * 2, 10000);
    };
  };

  const send = (message) => {
    if (socket && socket.readyState === WebSocket.OPEN) socket.send(JSON.stringify(message));
  };

  window.addEventListener("message", (event) => {
    if (event.source !== frame.contentWindow) return;
    const message = event.data;
    if (!message || typeof message !== "object" || typeof message.type !== "string") return;
    if (message.type === "ready") {
      ready = true;
      for (const m of waiting.splice(0)) frame.contentWindow.postMessage(m, "*");
      return;
    }
    if (message.type === "upload" && config.mode === "settings") {
      upload(message);
      return;
    }
    // A page outside OBS (a browser preview) records nothing, so it can
    // never hide anything from the stream.
    if (message.type === "shown" && !window.obsstudio) return;
    if (allowed.includes(message.type)) send(message);
  });

  // Uploads go over HTTP, with the settings URL's token; the widget hands
  // over the file itself.
  const upload = async (message) => {
    const reply = { type: "uploaded", request: message.request };
    try {
      if (!(message.file instanceof Blob)) throw new Error("not a file");
      const response = await fetch(new URL("assets", location.href), {
        method: "POST",
        headers: { "Content-Type": message.file.type || "application/octet-stream" },
        body: message.file,
      });
      const body = await response.json();
      if (!response.ok) throw new Error(body.error || response.statusText);
      reply.asset = body.asset;
    } catch (error) {
      reply.error = String(error.message || error);
    }
    toWidget(reply);
  };

  // The browser source's custom CSS reaches only this page, so the
  // instance's own custom CSS is passed to the widget to inject.
  const applyCss = (css) => toWidget({ type: "custom_css", css });

  // OBS injects the browser source's custom CSS here as a <style> element
  // once the page has loaded. Any style but the shell's own (data-cf) is
  // taken to be that, and passed on too, whenever it changes; the widget
  // puts the instance's after it, so the instance's wins.
  let hostCss = "";
  const forwardHostCss = () => {
    const css = Array.from(document.querySelectorAll("style:not([data-cf])"))
      .map((style) => style.textContent)
      .join("\n");
    if (css === hostCss) return;
    hostCss = css;
    toWidget({ type: "host_css", css });
  };
  new MutationObserver(forwardHostCss).observe(document.documentElement, {
    childList: true, subtree: true, characterData: true,
  });
  forwardHostCss();

  // OBS's events, where there are any, for the widget and the server.
  const obs = window.obsstudio;
  if (obs) {
    const forward = (name, detail) => {
      toWidget({ type: "obs", event: name, detail });
      if (name === "obsSourceVisibleChanged") send({ type: "visibility", visible: !!detail.visible });
      if (name === "obsStreamingStarted" || name === "obsStreamingStopped") {
        send({ type: "obs", event: name });
      }
    };
    for (const name of ["obsSourceVisibleChanged", "obsSourceActiveChanged", "obsSceneChanged",
      "obsStreamingStarted", "obsStreamingStopped", "obsRecordingStarted", "obsRecordingStopped"]) {
      window.addEventListener(name, (event) => forward(name, event.detail || {}));
    }
  }

  connect();
})();
