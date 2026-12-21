// The whole behaviour of the page, in plain JavaScript. It calls the commands in `src/ipc.rs` with
// `window.__TAURI__.core.invoke` and keeps one object, `S`, with the last overview, the busy label and the refresh
// timer.

const invoke = window.__TAURI__.core.invoke;
const $ = id => document.getElementById(id);
const S = { data: null, busy: "", timer: 0, previewing: false };

const esc = s => String(s == null ? "" : s).replace(/[&<>"']/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);
const errText = e => String(e && e.message || e);
const ago = s => { if (!s) return ""; const d = Math.max(0, Date.now() / 1000 - s); return d < 60 ? `${d | 0}s` : d < 3600 ? `${(d / 60) | 0}m` : d < 86400 ? `${(d / 3600) | 0}h` : `${(d / 86400) | 0}d`; };
const bytes = n => !n ? "no limit" : n >= 1 << 30 ? `${(n / (1 << 30)).toFixed(1)} GB` : `${Math.round(n / (1 << 20))} MB`;

function toast(text) {
  const t = document.createElement("div");
  t.className = "toast";
  t.textContent = text;
  document.body.appendChild(t);
  setTimeout(() => t.remove(), 3200);
}

// Splits the "Run once" command into arguments on spaces, keeping `"double"` and `'single'` quoted parts together.
function splitArgs(text) {
  const out = [];
  const re = /"([^"]*)"|'([^']*)'|(\S+)/g;
  let m;
  while ((m = re.exec(text))) out.push(m[1] != null ? m[1] : m[2] != null ? m[2] : m[3]);
  return out;
}

// The service dependency graph, as in Cascade's sandbox view. Services are laid out left to right in a column
// per start step (a service sits one column after the deepest service it waits on with `after`; a cycle is cut
// instead of looping), with a curve for each `after` edge. Each box shows the name, image, number of copies, restart
// policy, `health` when set and the memory limit, and one dot per copy (up to 12): filled while running, grey when
// exited, an outline when failed or lost, faint when not started. Copies are matched to containers named
// `<service>-<n>` (or the single container of a one-copy service). The preview uses the same function with no
// containers, so every dot is faint.
function graph(services, containers) {
  if (!services || !services.length) return "";
  const depth = {}, byName = Object.fromEntries(services.map(s => [s.name, s]));
  const level = (n, seen = []) => {
    if (depth[n] != null) return depth[n];
    if (seen.includes(n)) return 0;
    const after = (byName[n] ? byName[n].after : []).filter(a => byName[a]);
    return (depth[n] = Math.max(0, ...after.map(a => level(a, [...seen, n]) + 1)));
  };
  services.forEach(s => level(s.name));
  const cols = [];
  services.forEach(s => (cols[depth[s.name]] = cols[depth[s.name]] || []).push(s));
  const W = 210, H = 78, GX = 70, GY = 18, pos = {};
  cols.forEach((col, x) => col.forEach((s, y) => (pos[s.name] = { x: 12 + x * (W + GX), y: 12 + y * (H + GY) })));
  const width = 24 + cols.length * (W + GX) - GX, height = 24 + Math.max(...cols.map(c => c.length)) * (H + GY) - GY;
  const seenOf = name => (containers || []).filter(c => c.name === name || c.name.startsWith(name + "-"));
  let edges = "", nodes = "";
  services.forEach(s => s.after.filter(a => pos[a]).forEach(a => {
    const p = pos[a], q = pos[s.name], x1 = p.x + W, y1 = p.y + H / 2, x2 = q.x, y2 = q.y + H / 2;
    edges += `<path d="M${x1} ${y1}C${x1 + GX / 2} ${y1} ${x2 - GX / 2} ${y2} ${x2} ${y2}" />`;
  }));
  services.forEach(s => {
    const p = pos[s.name], copies = Math.max(1, s.replicas || 1), seen = seenOf(s.name);
    const dots = Array.from({ length: Math.min(copies, 12) }, (_, i) => {
      const c = seen.find(x => x.name === `${s.name}-${i}`) || (copies === 1 ? seen[0] : null);
      return `<circle cx="${p.x + 14 + i * 13}" cy="${p.y + H - 14}" r="4.5" class="dot ${c ? esc(c.status) : "idle"}"><title>${esc(`${s.name}-${i}: ${c ? c.status : "not started"}`)}</title></circle>`;
    }).join("");
    const lim = s.container.limits || {};
    nodes += `<g><rect x="${p.x}" y="${p.y}" width="${W}" height="${H}" rx="12" class="node" />
<text x="${p.x + 12}" y="${p.y + 22}" class="t">${esc(s.name.length > 24 ? s.name.slice(0, 23) + "…" : s.name)}</text>
<text x="${p.x + 12}" y="${p.y + 40}" class="s">${esc((s.container.image || "").slice(0, 28))}</text>
<text x="${p.x + W - 12}" y="${p.y + 22}" text-anchor="end" class="s">${copies}×</text>
<text x="${p.x + W - 12}" y="${p.y + H - 10}" text-anchor="end" class="s">${esc(s.restart)}${s.health ? " · health" : ""}${lim.memory ? " · " + bytes(lim.memory) : ""}</text>${dots}</g>`;
  });
  return `<div class="graph"><svg width="${width}" height="${height}" viewBox="0 0 ${width} ${height}"><g class="edges">${edges}</g>${nodes}</svg></div>`;
}

const chip = (label, value, ok) => `<span class="chip${ok === false ? " bad" : ""}"><b>${esc(value)}</b>${esc(label)}</span>`;

function card(c) {
  const lim = c.limits || {};
  return `<div class="card"><div class="line"><i class="led ${esc(c.status)}"></i><b title="${esc(c.name)}">${esc(c.name)}</b><span class="st">${esc(c.status)}${c.status !== "running" && c.exitCode != null ? ` · exit ${c.exitCode}` : ""}</span></div>
<div class="meta"><code>${esc(c.image)}</code> · ${c.status === "running" ? `up ${ago(c.started)}` : c.finished ? `${ago(c.finished)} ago` : ""}${c.runs ? ` · ${c.runs} restart${c.runs === 1 ? "" : "s"}` : ""}</div>
<div class="cmd" title="${esc((c.command || []).join(" "))}">${esc((c.command || []).join(" ") || "default command")}</div>
<div class="tags"><span>${bytes(lim.memory)}</span><span>${lim.cpus ? lim.cpus + " CPU" : "any CPU"}</span><span>${lim.pids ? lim.pids + " processes" : "any processes"}</span><span>${c.network === "host" ? "host network" : "no network"}</span>${c.readOnly ? "<span>read-only</span>" : ""}</div>${c.error ? `<div class="err">${esc(c.error)}</div>` : ""}</div>`;
}

function stackBox(s, containers) {
  return `<div class="stack"><div class="line"><i class="led ${s.running ? "running" : "exited"}"></i><b>${esc(s.name)}</b><span class="st">${s.running ? "kept running" : "stopped"} · ${s.services.length} service${s.services.length === 1 ? "" : "s"}</span>${s.running ? `<button class="btn sm" data-stop="${esc(s.id)}">Stop</button>` : ""}</div>${s.skipped && s.skipped.length ? `<p class="hint">Skipped: ${esc(s.skipped.join(", "))}</p>` : ""}${s.log ? `<p class="hint">Log: <code>${esc(s.log)}</code></p>` : ""}${graph(s.services, containers)}</div>`;
}

function notice(d, m) {
  const box = $("notice");
  const texts = {
    unsupported: ["MiniS needs Linux", "Containers run on Linux namespaces and cgroups, so they cannot start here. On Windows, install WSL (wsl --install) and build minis inside it. Images already in the store and manifest previews still work."],
    missing: ["minis is not installed", "Build it with cargo install --path minis (inside WSL on Windows), or put the minis program next to this app or on the PATH."],
  };
  const t = texts[d.mode];
  box.hidden = !t && !m.error;
  box.innerHTML = t ? `<b>${t[0]}</b><p>${t[1]}</p>` : m.error ? `<b>MiniS did not answer</b><p>${esc(m.error)}</p>` : "";
}

function paint() {
  const d = S.data;
  if (!d) return;
  const m = d.minis || {}, containers = m.containers || [], images = m.images || [], stacks = d.stacks || [];
  const running = containers.filter(c => c.status === "running").length;
  const canRun = d.mode === "native" || d.mode === "wsl";
  notice(d, m);
  $("chips").innerHTML = chip("runtime", d.mode === "unsupported" ? "needs Linux" : d.mode === "missing" ? "not installed" : m.error ? "unavailable" : d.mode === "wsl" ? "MiniS in WSL" : "MiniS", canRun && !m.error) + chip("running", running) + chip("containers", containers.length) + chip("images", images.length) + chip("stacks", stacks.length);
  $("containers").innerHTML = containers.length ? `<div class="grid">${containers.map(card).join("")}</div>` : `<p class="hint">Nothing has run yet. Apply a manifest or run a command.</p>`;
  $("stacks-head").hidden = !stacks.length;
  $("stacks").innerHTML = stacks.map(s => stackBox(s, containers)).join("");
  $("images").innerHTML = images.map(i => `<div class="file"><code>${esc(i.name)}</code><span class="hint">${esc((i.digest || "").slice(0, 12))}</span></div>`).join("") || `<p class="hint">No images yet.</p>`;
  const busy = !!S.busy;
  $("busy").hidden = !busy;
  $("busy").textContent = `${S.busy}…`;
  for (const id of ["apply", "pull-go", "run-go"]) $(id).disabled = busy || !canRun;
  $("prune").disabled = busy;
}

// `load` asks for `overview` and repaints; it re-arms a 3 second timer unless a command is running. `paint` only
// rewrites the dynamic areas. `mode` decides the notice and which buttons work: Apply, Pull and Run need
// `native` or `wsl`; Preview, Refresh and the image list work in every mode.
async function load() {
  clearTimeout(S.timer);
  try { S.data = await invoke("overview"); } catch (e) { S.data = { mode: "unsupported", minis: { error: errText(e) }, stacks: [] }; }
  paint();
  S.timer = setTimeout(() => { if (!S.busy) load(); }, 3000);
}

// Runs a command with a busy label, shows its failure as a toast, and always reloads afterwards.
async function work(label, fn) {
  S.busy = label;
  paint();
  try { await fn(); } catch (e) { toast(errText(e)); } finally { S.busy = ""; load(); }
}

$("refresh").onclick = load;
$("prune").onclick = () => work("Forgetting finished containers", async () => toast(String(await invoke("prune"))));
$("preview").onclick = async () => {
  const out = $("preview-out");
  try {
    const p = await invoke("convert", { manifest: $("manifest").value });
    out.innerHTML = `${p.skipped && p.skipped.length ? `<p class="hint">Skipped: ${esc(p.skipped.join(", "))}</p>` : ""}${graph(p.stack.services, [])}`;
  } catch (e) { out.innerHTML = `<p class="err">${esc(errText(e))}</p>`; }
};
$("apply").onclick = () => work("Starting the stack", async () => { await invoke("apply", { manifest: $("manifest").value }); $("preview-out").innerHTML = ""; toast("Stack started"); });
$("pull-go").onclick = () => {
  const reference = $("pull").value.trim();
  if (reference) work(`Pulling ${reference}`, async () => { const p = await invoke("pull", { reference }); toast(`${p.name}: ${p.layers} layers`); $("pull").value = ""; });
};
$("pull").onkeydown = e => { if (e.key === "Enter") $("pull-go").click(); };
$("run-go").onclick = () => {
  const image = $("run-image").value.trim(), argv = splitArgs($("run-command").value);
  if (!image) return;
  work(`Running ${image}`, async () => {
    const o = await invoke("run_once", { image, argv, seconds: 120, network: $("run-network").checked, memoryMb: Number($("run-memory").value) || 256, folder: $("run-folder").value, writable: $("run-writable").checked });
    const out = $("run-out");
    out.hidden = false;
    out.textContent = `${o.timedOut ? "timed out" : "exit " + o.code}\n${o.stdout}${o.stderr ? "\n" + o.stderr : ""}`;
  });
};
document.addEventListener("click", e => {
  const t = e.target.closest("[data-stop]");
  if (t) work("Stopping", () => invoke("stop", { id: t.dataset.stop }));
});

load();
