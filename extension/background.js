// Hands downloads from the browser to Confluo on this computer.
//
// A download is taken away from the browser only after Confluo has accepted it;
// if Confluo is not running or not paired, the browser simply downloads as usual.
const api = globalThis.browser ?? globalThis.chrome;
const PORTS = [47610, 47611, 47612];
let knownPort = null;

async function settings() {
  return api.storage.local.get({ token: "", capture: true, cookies: false });
}

const text = new TextEncoder();

function hex(bytes) {
  return [...new Uint8Array(bytes)].map((b) => b.toString(16).padStart(2, "0")).join("");
}

// HMAC-SHA256 with the pairing code as the key. The code itself never leaves the
// browser: both sides only show each other what they can compute with it.
async function sign(token, message) {
  const key = await crypto.subtle.importKey("raw", text.encode(token), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  return hex(await crypto.subtle.sign("HMAC", key, text.encode(message)));
}

// Looks for Confluo on the three ports. A listener only counts as Confluo's paired
// bridge when it can sign a fresh random number with the pairing code, so
// another program sitting on the port learns nothing and receives no downloads.
async function find(token) {
  const order = knownPort ? [knownPort, ...PORTS.filter((p) => p !== knownPort)] : PORTS;
  let unpaired = null;
  for (const port of order) {
    try {
      const nonce = hex(crypto.getRandomValues(new Uint8Array(16)));
      const res = await fetch(`http://127.0.0.1:${port}/v1/ping?nonce=${nonce}`, { signal: AbortSignal.timeout(1500) });
      const body = await res.json().catch(() => ({}));
      if (body.app !== "confluo") continue;
      if (token && body.proof === (await sign(token, `confluo-ping\n${nonce}`))) {
        knownPort = port;
        return { port, paired: true, version: body.version };
      }
      unpaired ??= { port, paired: false, version: body.version };
    } catch {
      // Nothing listening on this port; try the next.
    }
  }
  knownPort = null;
  return unpaired;
}

async function ping() {
  const { token } = await settings();
  const r = await find(token);
  return r ? { found: true, paired: r.paired, version: r.version } : { found: false };
}

async function cookieHeader(url) {
  const { cookies } = await settings();
  if (!cookies || !api.cookies) return undefined;
  try {
    const list = await api.cookies.getAll({ url });
    return list.length ? list.map((c) => `${c.name}=${c.value}`).join("; ") : undefined;
  } catch {
    return undefined;
  }
}

async function offer(url, extra = {}) {
  if (!/^(https?:\/\/|magnet:\?)/i.test(url)) return false;
  const { token } = await settings();
  if (!token) return false;
  const bridge = await find(token);
  if (!bridge?.paired) return false;
  const body = JSON.stringify({ url, cookie: await cookieHeader(url), user_agent: navigator.userAgent, ...extra, ts: Date.now() });
  try {
    const res = await fetch(`http://127.0.0.1:${bridge.port}/v1/offer`, {
      method: "POST",
      headers: { "Content-Type": "application/json", Authorization: `Confluo-HMAC ${await sign(token, `confluo-offer\n${body}`)}` },
      body,
      signal: AbortSignal.timeout(3000),
    });
    return res.ok;
  } catch {
    return false;
  }
}

api.runtime.onInstalled.addListener(() => {
  api.contextMenus.create({ id: "confluo-link", title: "Download with Confluo", contexts: ["link"] });
});

api.contextMenus.onClicked.addListener(async (info) => {
  if (info.menuItemId === "confluo-link" && info.linkUrl) {
    if (await offer(info.linkUrl, { referrer: info.pageUrl })) return;
    if (info.linkUrl.startsWith("magnet:")) {
      await api.tabs.update({ url: info.linkUrl });
      return;
    }
    own.add(info.linkUrl);
    await api.downloads.download({ url: info.linkUrl });
  }
});

const IS_FIREFOX = typeof browser !== "undefined" && typeof browser.runtime?.getBrowserInfo === "function";

// Downloads this extension started itself, which it must not take over again.
const own = new Set();
const pause = (ms) => new Promise((r) => setTimeout(r, ms));

// Gives a held download back to the browser. If it will not resume, this asks again for
// a few seconds and then starts it afresh rather than leaving it stuck.
async function giveBack(id, url) {
  for (let i = 0; i < 12; i++) {
    try {
      await api.downloads.resume(id);
    } catch {
      // asked again below
    }
    await pause(250);
    const [now] = await api.downloads.search({ id });
    if (!now || now.state !== "in_progress" || !now.paused) return;
  }
  own.add(url);
  try {
    await api.downloads.cancel(id);
    await api.downloads.erase({ id });
  } catch {
    // already gone
  }
  await api.downloads.download({ url });
}

api.downloads.onCreated.addListener(async (item) => {
  const { capture, token } = await settings();
  const url = item.finalUrl || item.url;
  if (own.delete(item.url) || own.delete(url)) return;
  // Without a pairing code nothing can be handed over, so the download is left alone.
  if (!capture || !token || !/^https?:\/\//i.test(url) || item.state !== "in_progress") return;
  // Chromium can hold a download while the app is asked, so nothing is fetched twice.
  // Firefox cannot resume a download that was paused before its first bytes arrived, so
  // there the download keeps running for the few milliseconds the question takes.
  let held = false;
  if (!IS_FIREFOX) {
    try {
      await api.downloads.pause(item.id);
      held = true;
    } catch {
      return;
    }
  }
  const name = item.filename ? item.filename.split(/[\\/]/).pop() : undefined;
  const taken = await offer(url, { file_name: name || undefined, referrer: item.referrer || undefined });
  if (!taken) {
    if (held) await giveBack(item.id, url);
    return;
  }
  try {
    await api.downloads.cancel(item.id);
  } catch {
    // It finished before it could be cancelled; the browser's copy is removed below.
  }
  try {
    const [now] = await api.downloads.search({ id: item.id });
    if (now?.state === "complete") await api.downloads.removeFile(item.id);
  } catch {
    // nothing on disk to remove
  }
  try {
    await api.downloads.erase({ id: item.id });
  } catch {
    // already gone from the list
  }
});

const LIST_TYPES = /^(application\/(vnd\.apple\.|x-)mpegurl|audio\/(x-)?mpegurl)/i;
const MOST_VIDEOS = 12;
let turn = Promise.resolve();

function inTurn(work) {
  turn = turn.then(work, work);
  return turn;
}

async function videosOf(tab) {
  const key = `tab${tab}`;
  return (await api.storage.session.get({ [key]: { page: "", lists: [] } }))[key];
}

async function keepVideos(tab, seen) {
  await api.storage.session.set({ [`tab${tab}`]: seen });
  const shown = seen.lists.filter((l) => !l.part).length;
  await api.action.setBadgeText({ tabId: tab, text: shown ? String(shown) : "" }).catch(() => {});
}

async function partsOf(url) {
  try {
    const res = await fetch(url, { credentials: "include", signal: AbortSignal.timeout(4000) });
    const list = await res.text();
    if (!list.includes("#EXT-X-STREAM-INF")) return [];
    const named = [...list.matchAll(/URI="([^"]+)"/g)].map((m) => m[1]);
    const lines = list.split(/\r?\n/).filter((l) => l && !l.startsWith("#"));
    return [...named, ...lines].map((l) => new URL(l, res.url).href);
  } catch {
    return [];
  }
}

function onAnswer(d) {
  if (d.tabId < 0 || d.statusCode >= 400) return;
  if (d.type === "main_frame") {
    void inTurn(() => keepVideos(d.tabId, { page: d.url, lists: [] }));
    return;
  }
  const kind = d.responseHeaders?.find((h) => h.name.toLowerCase() === "content-type")?.value ?? "";
  if (!LIST_TYPES.test(kind) && !/\.m3u8$/i.test(new URL(d.url).pathname)) return;
  if (d.initiator?.startsWith("chrome-extension:") || d.originUrl?.startsWith("moz-extension:")) return;
  void inTurn(async () => {
    const { videos } = await api.storage.local.get({ videos: false });
    if (!videos) return;
    const seen = await videosOf(d.tabId);
    if (seen.lists.some((l) => l.url === d.url) || seen.lists.length >= MOST_VIDEOS * 4) return;
    const part = seen.lists.some((l) => l.parts.includes(d.url));
    const parts = part ? [] : await partsOf(d.url);
    for (const l of seen.lists) l.part ||= parts.includes(l.url);
    seen.lists.push({ url: d.url, part, parts });
    await keepVideos(d.tabId, seen);
  });
}

function watchPages() {
  if (!api.webRequest || api.webRequest.onHeadersReceived.hasListener(onAnswer)) return;
  const what = { urls: ["http://*/*", "https://*/*"], types: ["main_frame", "xmlhttprequest", "media", "other"] };
  api.webRequest.onHeadersReceived.addListener(onAnswer, what, ["responseHeaders"]);
}

watchPages();
api.permissions.onAdded.addListener(watchPages);
api.tabs.onRemoved.addListener((tab) => void api.storage.session.remove(`tab${tab}`));

async function saveVideo({ url, title, page }) {
  return { ok: await offer(url, { file_name: title ? `${title}.mp4` : undefined, referrer: page }) };
}

api.runtime.onMessage.addListener((msg, _sender, respond) => {
  if (msg?.type === "videos") {
    videosOf(msg.tab).then((s) => respond({ page: s.page, urls: s.lists.filter((l) => !l.part).slice(0, MOST_VIDEOS).map((l) => l.url) }));
    return true;
  }
  if (msg?.type === "save") {
    saveVideo(msg).then(respond);
    return true;
  }
  if (msg?.type === "ping") {
    ping().then(respond);
    return true;
  }
  return false;
});
