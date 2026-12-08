//! Shows the connection, and moves the tab on screen into or out of the Grok Build group.

const element = id => document.querySelector(`#${id}`);
const status = element('status');

async function send(type) {
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  const reply = await chrome.runtime.sendMessage({ type, tabId: tab.id }).catch(error => ({ error: error.message }));
  if ('connected' in reply) {
    element('share').hidden = !reply.connected || reply.shared;
    element('unshare').hidden = !reply.connected || !reply.shared;
    element('take').hidden = !reply.elsewhere;
  }
  status.textContent = reply.error ?? (reply.connected ? `已连接，Grok Build 组里有 ${reply.count} 个标签页` : '正在连接 Grok BYOK…');
}

for (const type of ['share', 'unshare', 'take']) element(type).addEventListener('click', () => void send(type));
void send('status');
