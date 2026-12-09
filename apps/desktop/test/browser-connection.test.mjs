import assert from 'node:assert/strict';
import test from 'node:test';
import { watchBrowserConnection } from '../src/features/settings/browserConnection.ts';

function pollingClock(t) {
  t.mock.timers.enable({ apis: ['setTimeout', 'setInterval'] });
  return () => t.mock.timers.tick(3000);
}

test('a slow browser status request finishes before the next poll starts', async (t) => {
  const tick = pollingClock(t);
  const requests = [];
  const status = [];
  const stop = watchBrowserConnection(() => new Promise(resolve => requests.push(resolve)), value => status.push(value), 3000);
  t.after(stop);
  tick();
  tick();
  assert.equal(requests.length, 1);

  requests[0]({ connected: true });
  await Promise.resolve();
  assert.deepEqual(status, [true]);
  tick();
  assert.equal(requests.length, 2);
});

test('leaving settings aborts the status request and ignores a late response', async (t) => {
  const tick = pollingClock(t);
  const status = [];
  let resolve, signal;
  let loads = 0;
  const stop = watchBrowserConnection((receivedSignal) => {
    loads++;
    signal = receivedSignal;
    return new Promise(done => { resolve = done; });
  }, value => status.push(value), 3000);

  stop();
  assert.equal(signal?.aborted, true);
  resolve({ connected: true });
  await Promise.resolve();
  assert.deepEqual(status, []);
  tick();
  assert.equal(loads, 1);
});

test('browser status polling recovers after a failed request', async (t) => {
  const tick = pollingClock(t);
  const status = [];
  let loads = 0;
  const stop = watchBrowserConnection(async () => {
    if (++loads === 1) throw new Error('offline');
    return { connected: true };
  }, value => status.push(value), 3000);
  t.after(stop);

  await Promise.resolve();
  tick();
  await Promise.resolve();
  assert.deepEqual(status, [null, true]);
});
