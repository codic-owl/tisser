// Tisser's progressive fragments consume trusted app-owned HTML via GET.
// Script tags are discarded; this is not an HTML sanitizer.
(() => {
  const selector = "[data-tisser-deferred]";
  const started = new WeakSet();
  const pending = [];
  const active = new Map();
  const MAX_ACTIVE = 4;
  const MAX_BYTES = 8 * 1024 * 1024;
  const TIMEOUT_MS = 30000;
  async function text(response) {
    const reader = response.body?.getReader();
    if (!reader) throw Error("Missing fragment body");
    const decoder = new TextDecoder("utf-8", { fatal: true });
    let bytes = 0, html = "";
    try {
      for (;;) {
        const { value, done } = await reader.read();
        if (done) break;
        bytes += value.byteLength;
        if (bytes > MAX_BYTES) {
          await reader.cancel();
          throw Error("Fragment exceeds size limit");
        }
        html += decoder.decode(value, { stream: true });
      }
      return html + decoder.decode();
    } finally { reader.releaseLock(); }
  }
  async function load(node, controller) {
    const timer = setTimeout(() => controller.abort(), TIMEOUT_MS);
    try {
      const url = new URL(node.dataset.tisserDeferred, location.origin);
      if (url.origin !== location.origin || !url.pathname.startsWith("/")) throw Error("Invalid fragment");
      const response = await fetch(url, { credentials: "same-origin", redirect: "error",
        signal: controller.signal, headers: { Accept: "text/html" } });
      if ((!response.ok && !response.headers.has("X-Tisser-Fragment-Fallback")) ||
          !/^text\/html(?:\s*;|$)/i.test(response.headers.get("Content-Type") || "")) {
        await response.body?.cancel().catch(() => {});
        throw Error("Fragment unavailable");
      }
      const html = await text(response);
      if (!node.isConnected || controller.signal.aborted) return;
      const template = document.createElement("template");
      template.innerHTML = html;
      template.content.querySelectorAll("script").forEach(script => script.remove());
      node.replaceChildren(template.content);
      window.htmx?.process(node);
    } catch (_) {
      if (node.isConnected) {
        const fallback = node.querySelector("template[data-tisser-error]");
        if (fallback) node.replaceChildren(fallback.content.cloneNode(true));
        else node.textContent = "Unable to load this section.";
      }
    } finally {
      clearTimeout(timer);
      active.delete(node);
      if (node.isConnected) node.removeAttribute("aria-busy");
      else started.delete(node);
      drain();
    }
  }
  function drain() {
    while (active.size < MAX_ACTIVE && pending.length) {
      const node = pending.shift();
      if (!node.isConnected) { started.delete(node); continue; }
      const controller = new AbortController();
      active.set(node, controller);
      load(node, controller);
    }
  }
  function schedule(node) {
    if (started.has(node)) return;
    started.add(node);
    pending.push(node);
  }
  function scan(root) {
    if (root.nodeType !== 1) return;
    if (root.matches(selector)) schedule(root);
    root.querySelectorAll(selector).forEach(schedule);
  }
  scan(document.documentElement);
  drain();
  new MutationObserver(records => {
    for (const [node, controller] of active) if (!node.isConnected) controller.abort();
    for (let i = pending.length - 1; i >= 0; --i) {
      if (!pending[i].isConnected) { started.delete(pending[i]); pending.splice(i, 1); }
    }
    records.forEach(record => record.addedNodes.forEach(scan));
    drain();
  }).observe(document.documentElement, { childList: true, subtree: true });
})();
