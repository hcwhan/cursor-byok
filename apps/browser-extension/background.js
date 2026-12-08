//! Keeps the connection to BYOK on this computer and Chrome's debugger on the tabs of the Grok Build group.

import { connectionOf, isByok, isWeb, safeUrl, webUrl } from './policy.js';
import { addToGroup, groupedTabs, newGroupedTab, openTabs } from './group.js';
import { append, captureEvent, createTab, currentEntry, onPausedRequest, run, vitalsScript } from './operations.js';

/** BYOK registers itself with Chrome under this name, for this extension alone. */
const HOST = 'dev.cursor_byok.browser';
const NO_TAB = 'No page is in use. Open one with browser_nav open, or list the open pages and select one.';

const tabs = new Map();
/** Tabs being let go of; dragging one within the group takes it out and puts it back. */
const leaving = new Map();
/** Tabs the user took out of the group; only they put them back. */
const withheld = new Set();
let active;
let connection;
let polling;
/** Settles once BYOK let this browser in, or did not. */
let entering;
let lastError;
/** Whether another browser is the one Grok Build uses. */
let elsewhere = false;

const restored = Promise.all([chrome.storage.session.get('withheld'), chrome.storage.local.get('browser')]).then(async ([session, local]) => {
  for (const id of session.withheld ?? []) withheld.add(id);
  if (local.browser) return local.browser;
  const browser = crypto.randomUUID();
  await chrome.storage.local.set({ browser });
  return browser;
});

const inBackground = work => void work().catch(error => { lastError = error.message; });

async function wake() {
  await restored;
  if (!polling) connect();
  await entering;
  await reconcile();
}

chrome.runtime.onMessage.addListener((message, sender, respond) => {
  if (sender.url !== chrome.runtime.getURL('popup.html')) return false;
  handlePopup(message).then(respond, error => respond({ error: error.message }));
  return true;
});

async function handlePopup({ type, tabId }) {
  await restored;
  if (type === 'take') {
    polling?.abort();
    await connect(true);
  } else await wake();
  if (type === 'share') {
    withheld.delete(tabId);
    await adopt(tabId);
  }
  if (type === 'unshare') await chrome.tabs.ungroup(tabId);
  if (type !== 'status') await reconcile();
  return { connected: Boolean(connection), elsewhere, shared: tabs.has(tabId), count: tabs.size, error: connection ? undefined : lastError };
}

/** The connection lives on by itself after `entering`. */
function connect(take = false) {
  const controller = new AbortController();
  polling = controller;
  entering = new Promise(settled => inBackground(async () => {
    let restarted = false;
    try {
      restarted = await live(controller.signal, take, settled);
    } catch (error) {
      if (!controller.signal.aborted) lastError = error.message;
    } finally {
      if (polling === controller) {
        polling = undefined;
        connection = undefined;
        // Chrome's debugging notice is there only while Grok Build can do something.
        await reconcile();
      }
      settled();
    }
    if (restarted && !polling) void connect();
  }));
  return entering;
}

/** Returns once BYOK was started anew, with another token. */
async function live(signal, take, settled) {
  elsewhere = false;
  const place = await chrome.runtime.sendNativeMessage(HOST, {}).catch(() => {
    throw new Error('没有找到 Grok BYOK，请先安装并打开一次。');
  });
  if (place.closed) throw new Error('Grok BYOK 没有打开，打开后会自动连接。');
  const found = connectionOf(place);
  const browser = await restored;
  // Asked first: a browser that is not the one in use touches no tab.
  const entered = await ask(found, `enter?browser=${browser}&take=${take}`, { method: 'POST', signal });
  if (!entered.ok) throw new Error(`Grok BYOK 没有正常应答 (${entered.status})。`);
  connection = found;
  lastError = undefined;
  await reconcile();
  settled();
  await poll(found, browser, signal);
  return true;
}

async function ask({ origin, token }, path, { signal, ...options }) {
  const reply = await fetch(`${origin}/__byok-api__/api/browser-devtools/${path}`, {
    ...options, signal, cache: 'no-store', redirect: 'error', headers: { ...options.headers, Authorization: `Bearer ${token}` },
  }).catch(() => { throw new Error('没有连上 Grok BYOK，打开后会自动连接。'); });
  if (reply.status === 409) {
    elsewhere = true;
    throw new Error('Grok Build 正在用另一个浏览器。');
  }
  return reply;
}

/** Makes the debugger's tabs those of the group, whatever happened to either meanwhile. */
async function reconcile() {
  const grouped = await groupedTabs();
  const ours = connection ? grouped.filter(usable) : [];
  const ids = new Set(ours.map(tab => tab.id));
  const inGroup = new Set(grouped.map(tab => tab.id));
  const before = withheld.size;
  for (const id of tabs.keys()) if (!ids.has(id)) {
    if (!inGroup.has(id)) withheld.add(id);
    letGo(id);
  }
  for (const { id } of ours) if (!tabs.has(id)) attach(id);
  // Back in the group by the user's own hand.
  for (const id of inGroup) withheld.delete(id);
  if (before || withheld.size) await chrome.storage.session.set({ withheld: [...withheld] });
  if (!tabs.has(active)) active = (ours.find(tab => tab.active) ?? ours[0])?.id;
}

const usable = ({ url }) => url === 'about:blank' || isWeb(url) && !isByok(url, connection.origin);

async function adopt(id) {
  const tab = await chrome.tabs.get(id);
  if (!connection) throw new Error(lastError);
  if (!isWeb(tab.url) || !usable(tab)) throw new Error('这个页面不能交给 Grok Build，请选择一个网站。');
  // Chrome may have put it to sleep, where the debugger does not reach.
  await chrome.tabs.update(id, { active: true });
  await addToGroup(id);
  await reconcile();
  await attached(id);
  active = id;
}

function attach(id) {
  const tab = createTab(id, connection.origin);
  tabs.set(id, tab);
  tab.ready = begin(tab).catch(error => {
    lastError = error.message;
    if (tabs.get(id) === tab) tabs.delete(id);
    throw error;
  });
  // Whoever uses the tab is told; until then nobody is waiting.
  tab.ready.catch(() => {});
}

async function begin(tab) {
  await leaving.get(tab.target.tabId);
  try {
    await chrome.debugger.attach(tab.target, '1.3');
  } catch (error) {
    if (!/already attached/i.test(error.message)) throw error;
    // Held by this extension's service worker before Chrome stopped it.
    await chrome.debugger.detach(tab.target);
    await chrome.debugger.attach(tab.target, '1.3');
  }
  for (const name of ['Page', 'Runtime', 'Network', 'DOM', 'CSS', 'Debugger']) await tab.send(`${name}.enable`);
  await tab.send('Page.addScriptToEvaluateOnNewDocument', { source: vitalsScript, runImmediately: true });
}

async function attached(id) {
  const tab = tabs.get(id);
  if (!tab) throw new Error(NO_TAB);
  await tab.ready;
  return tab;
}

function letGo(id) {
  const tab = tabs.get(id);
  tabs.delete(id);
  const gone = tab.ready.then(() => chrome.debugger.detach(tab.target))
    .catch(error => { lastError = error.message; })
    .finally(() => { if (leaving.get(id) === gone) leaving.delete(id); });
  leaving.set(id, gone);
}

chrome.debugger.onDetach.addListener(({ tabId }, reason) => {
  tabs.delete(tabId);
  // "Cancel" on Chrome's debugging notice: the user takes the tab back.
  if (reason === 'canceled_by_user') {
    withheld.add(tabId);
    inBackground(() => chrome.tabs.ungroup(tabId));
  }
});

chrome.debugger.onEvent.addListener(({ tabId }, method, params) => {
  const tab = tabs.get(tabId);
  if (!tab) return;
  if (method === 'Fetch.requestPaused') {
    inBackground(() => onPausedRequest(tab, params));
  } else if (method === 'Page.frameNavigated' && !params.frame.parentId) {
    if (isWeb(params.frame.url)) append(tab.history, { kind: 'page', time: Date.now(), url: safeUrl(params.frame.url) });
  } else captureEvent(tab, method, params);
});

chrome.tabs.onUpdated.addListener((id, change) => {
  if ('groupId' in change || 'url' in change) inBackground(wake);
});
chrome.tabGroups.onUpdated.addListener(() => inBackground(wake));
chrome.runtime.onStartup.addListener(() => inBackground(wake));
chrome.runtime.onInstalled.addListener(() => inBackground(wake));

// Chrome stops an idle service worker, and BYOK may be started later than Chrome.
chrome.alarms.onAlarm.addListener(() => inBackground(wake));
inBackground(async () => {
  if (!await chrome.alarms.get('wake')) await chrome.alarms.create('wake', { periodInMinutes: 0.5 });
});

async function poll(found, browser, signal) {
  while (!signal.aborted) {
    const next = await ask(found, `next?browser=${browser}`, { signal });
    if (next.status === 401) return;
    if (!next.ok) throw new Error(`Grok BYOK 没有正常应答 (${next.status})。`);
    // Each of these also tells Chrome that the service worker is not idle.
    await reconcile();
    if (next.status === 204) continue;
    const request = await next.json();
    const reply = { id: request.id };
    try {
      if (Date.now() >= request.expires_ms || signal.aborted) throw new Error('Browser request expired.');
      reply.result = await answer(request);
      if (new TextEncoder().encode(JSON.stringify(reply.result)).length > 7 * 1024 * 1024) {
        delete reply.result;
        throw new Error('DevTools response exceeds the 7 MiB bridge limit.');
      }
    } catch (error) { reply.error = error.message; }
    const result = await ask(found, 'reply', {
      method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(reply), signal,
    });
    if (!result.ok && result.status !== 404) throw new Error(`Grok BYOK 拒绝了工具回复 (${result.status})。`);
  }
}

async function answer({ method, arguments: args }) {
  if (method === 'browser_nav') return navigate(args);
  return await run(await attached(active), method, args) ?? {};
}

async function navigate({ action, url, tabId }) {
  if (action === 'list') return (await openTabs()).filter(tab => tabs.has(tab.id) || isWeb(tab.url) && usable(tab))
    .map(({ id, url, title }) => ({ id, inGroup: tabs.has(id), selected: id === active, url: safeUrl(url), title }));
  if (action === 'select') {
    if (withheld.has(tabId)) throw new Error('The user took this page out of the Grok Build group. Leave it unless they ask for it; then they drag it back.');
    if (!tabs.has(tabId)) await adopt(tabId);
    else await chrome.tabs.update(tabId, { active: true });
    active = tabId;
    return { tabId, action };
  }
  if (action === 'close') {
    if (!tabs.has(tabId)) throw new Error('Only pages in the Grok Build group can be closed.');
    await chrome.tabs.remove(tabId);
    return { tabId, action };
  }
  if (action === 'open') {
    const target = webUrl(url, connection.origin);
    const id = await newGroupedTab();
    await reconcile();
    const tab = await attached(id);
    active = id;
    await go(tab, target);
    return { tabId: id };
  }
  const tab = await attached(active);
  if (action === 'navigate') return go(tab, webUrl(url, connection.origin, (await currentEntry(tab)).url));
  if (action === 'reload') return tab.send('Page.reload');
  if (action !== 'back' && action !== 'forward') throw new Error('Unknown navigation action.');
  const { entries, currentIndex } = await tab.send('Page.getNavigationHistory');
  const entry = entries[currentIndex + (action === 'back' ? -1 : 1)];
  if (!entry) throw new Error(`Nothing to navigate ${action} to.`);
  return tab.send('Page.navigateToHistoryEntry', { entryId: entry.id });
}

async function go(tab, url) {
  const result = await tab.send('Page.navigate', { url });
  if (result.errorText) throw new Error(result.errorText);
  return result;
}
