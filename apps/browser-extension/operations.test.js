import assert from 'node:assert/strict';
import test from 'node:test';
import { captureEvent, createTab } from './operations.js';

const sent = (requestId, url) => ({ requestId, type: 'Fetch', wallTime: 0, request: { url, method: 'GET', headers: {} } });

test('requests to every website a page talks to are listed, without their secrets', () => {
  const tab = createTab(1);
  captureEvent(tab, 'Network.requestWillBeSent', sent('1', 'https://api.example.org/a?token=x'));
  captureEvent(tab, 'Network.requestWillBeSent', sent('2', 'https://cdn.example.net/b'));
  captureEvent(tab, 'Network.requestWillBeSent', sent('3', 'data:text/plain,hello'));
  assert.deepEqual([...tab.requests.values()].map(request => request.url),
    ['https://api.example.org/a?token=%5Bredacted%5D', 'https://cdn.example.net/b']);
  captureEvent(tab, 'Network.webSocketCreated', { requestId: '4', url: 'wss://live.example.org/s' });
  assert.equal(tab.frames[0].url, 'wss://live.example.org/s');
});

test('scripts are listed whatever site they come from, and unnamed or made-up names are skipped', () => {
  const tab = createTab(1);
  for (const [scriptId, url] of Object.entries({ 1: 'https://cdn.example.net/a.js', 2: '', 3: 'injected.js', 4: 'chrome-extension://abc/x.js' })) {
    captureEvent(tab, 'Debugger.scriptParsed', { scriptId, url });
  }
  assert.deepEqual([...tab.scripts.keys()], ['1']);
});
