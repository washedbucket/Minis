// Cascade's own window frame for a page with a `data-window-bar` element: minimize, maximize/restore and close at the right, matching `frame.js`. On macOS the system draws its own traffic lights and the bar only leaves room for them. The bar drags the window. Does nothing outside the desktop runtime. The window runs with `decorations: false`. Change it together with `frame.js`.

(() => {
  const win = window.__TAURI__?.window?.getCurrentWindow?.();
  const bar = document.querySelector("[data-window-bar]");
  if (!win || !bar || typeof win.isMaximized !== "function") return;
  const svg = (d) => `<svg viewBox="0 0 12 12" width="12" height="12" fill="none" stroke="currentColor" stroke-width="1.1">${d}</svg>`;
  const icon = {
    min: svg('<path d="M2 6.5h8"/>'),
    max: svg('<rect x="2.5" y="2.5" width="7" height="7" rx="1"/>'),
    restore: svg('<rect x="2.5" y="4" width="5.5" height="5.5" rx="1"/><path d="M4.5 4V3a.5.5 0 0 1 .5-.5h4a.5.5 0 0 1 .5.5v4a.5.5 0 0 1-.5.5H8"/>'),
    close: svg('<path d="M2.5 2.5l7 7M9.5 2.5l-7 7"/>'),
  };
  const style = document.createElement("style");
  style.textContent = "[data-window-bar]{user-select:none}.wf-controls{display:flex;align-items:center;gap:2px;height:32px;margin-left:6px;padding:0 4px 0 8px;position:relative}.wf-controls::before{content:'';position:absolute;left:0;top:8px;bottom:8px;width:1px;background:var(--line,rgba(127,127,127,.3))}.wf-controls button{width:34px;height:32px;min-height:0;margin:0;padding:0;border-radius:8px;display:grid;place-items:center;border:0;background:none;color:var(--text-2,currentColor);cursor:default;transition:background .12s,color .12s}.wf-controls button:hover{background:var(--hover);color:var(--text)}.wf-controls button.wf-close:hover{background:#e81123;color:#fff}.wf-mac{width:70px;flex:none}";
  document.head.append(style);
  bar.setAttribute("data-tauri-drag-region", "");
  if (/Mac/.test(navigator.platform || navigator.userAgent)) {
    const space = document.createElement("div");
    space.className = "wf-mac";
    bar.prepend(space);
    return;
  }
  const box = document.createElement("div");
  box.className = "wf-controls";
  const label = { min: "Minimize", max: "Maximize", close: "Close" };
  const action = { min: () => win.minimize(), max: () => win.toggleMaximize(), close: () => win.close() };
  for (const name of ["min", "max", "close"]) {
    const b = document.createElement("button");
    b.type = "button";
    b.className = `wf-${name}`;
    b.title = label[name];
    b.setAttribute("aria-label", label[name]);
    b.innerHTML = icon[name];
    b.addEventListener("click", action[name]);
    box.append(b);
  }
  bar.append(box);
  const max = box.querySelector(".wf-max");
  const paint = async () => {
    const full = await win.isMaximized();
    max.innerHTML = full ? icon.restore : icon.max;
    max.title = full ? "Restore" : "Maximize";
  };
  win.onResized && win.onResized(paint);
  paint();
})();
