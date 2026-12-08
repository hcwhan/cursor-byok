//! The blue Grok Build tab group: the tabs in it, and only those, are Grok Build's to use.

const GROUP = { title: 'Grok Build', color: 'blue' };

/** Recognised by how it looks, so it is the same group after Chrome restarts. */
const groups = () => chrome.tabGroups.query(GROUP);

export async function groupedTabs() {
  const ids = new Set((await groups()).map(group => group.id));
  return (await chrome.tabs.query({})).filter(tab => ids.has(tab.groupId));
}

/** Those of the user's own windows, whatever group they are in. */
export async function openTabs() {
  return (await chrome.tabs.query({ windowType: 'normal' })).filter(tab => !tab.incognito);
}

export async function addToGroup(tabId) {
  const { windowId } = await chrome.tabs.get(tabId);
  const group = (await groups()).find(group => group.windowId === windowId);
  if (group) {
    await chrome.tabs.group({ tabIds: [tabId], groupId: group.id });
    return;
  }
  const groupId = await chrome.tabs.group({ tabIds: [tabId], createProperties: { windowId } });
  await chrome.tabGroups.update(groupId, GROUP);
}

export async function newGroupedTab() {
  const [group] = await groups();
  const windows = (await chrome.windows.getAll({ windowTypes: ['normal'] })).filter(window => !window.incognito);
  const windowId = group?.windowId ?? (windows.find(window => window.focused) ?? windows[0])?.id;
  const tab = windowId === undefined ? (await chrome.windows.create({ url: 'about:blank' })).tabs[0]
    : await chrome.tabs.create({ windowId, url: 'about:blank', active: true });
  await addToGroup(tab.id);
  return tab.id;
}
