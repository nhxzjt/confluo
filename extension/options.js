const api = globalThis.browser ?? globalThis.chrome;
const $ = (id) => document.getElementById(id);

function show(text, kind) {
  const el = $("state");
  el.textContent = text;
  el.className = kind ?? "";
}

async function check() {
  const reply = await api.runtime.sendMessage({ type: "ping" });
  const { token } = await api.storage.local.get({ token: "" });
  if (!reply?.found) show("Confluo is not running on this computer. Open it, then come back here.", "bad");
  else if (!token) show("Confluo is running. Paste the pairing code from Confluo: Setup, then Browser.", "bad");
  else if (!reply.paired) show("Confluo is running, but this pairing code is not its code. Copy it again from Confluo: Setup, then Browser.", "bad");
  else show(`Connected to Confluo ${reply.version}.`, "ok");
}

async function videos() {
  const [tab] = await api.tabs.query({ active: true, currentWindow: true });
  const found = tab && (await api.runtime.sendMessage({ type: "videos", tab: tab.id }));
  if (!found?.urls.length) return;
  const title = Object.assign(document.createElement("h2"), { textContent: found.urls.length === 1 ? "A video on this page" : "Videos on this page" });
  $("videos").replaceChildren(title, ...found.urls.map((url, n) => {
    const row = Object.assign(document.createElement("div"), { className: "video" });
    const name = (tab.title || new URL(url).hostname) + (n ? ` (${n + 1})` : "");
    const save = Object.assign(document.createElement("button"), { type: "button", textContent: "Save" });
    save.addEventListener("click", async () => {
      save.disabled = true;
      const { ok } = await api.runtime.sendMessage({ type: "save", url, title: name, page: found.page });
      save.disabled = false;
      save.textContent = ok ? "Sent" : "Save";
      show(ok ? "Confluo is fetching it." : "Confluo did not take it. Is it open, and is the pairing code right?", ok ? "ok" : "bad");
    });
    row.append(Object.assign(document.createElement("span"), { textContent: name }), save);
    return row;
  }));
}

async function load() {
  const s = await api.storage.local.get({ token: "", capture: true, cookies: false, videos: false });
  $("token").value = s.token;
  $("capture").checked = s.capture;
  $("cookies").checked = s.cookies;
  $("watch").checked = s.videos;
  await Promise.all([check(), videos()]);
}

$("save").addEventListener("click", async () => {
  let cookies = $("cookies").checked;
  let watch = $("watch").checked;
  if (cookies || watch) {
    const permissions = [cookies && "cookies", watch && "webRequest"].filter(Boolean);
    const given = await api.permissions.request({ permissions, origins: ["<all_urls>"] });
    cookies &&= given;
    watch &&= given;
    $("cookies").checked = cookies;
    $("watch").checked = watch;
  }
  if (!watch) await api.permissions.remove({ permissions: ["webRequest"] }).catch(() => {});
  await api.storage.local.set({ token: $("token").value.trim(), capture: $("capture").checked, cookies, videos: watch });
  await check();
});

load();
