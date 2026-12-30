globalThis.t = (source) => source;

import assert from 'node:assert/strict';
import test from 'node:test';
import { callErrorLabel, callStatusLabel } from '../src/features/calls/callDiagnostics.ts';

test('cancelled calls read as client cancellation without changing other outcomes', () => {
  assert.equal(callStatusLabel('cancelled'), '客户端已取消');
  assert.equal(callErrorLabel('cancelled'), '客户端已取消');
  assert.equal(callStatusLabel('interrupted'), '已中断');
  assert.equal(callErrorLabel('interrupted'), '已中断');
  assert.equal(callErrorLabel('cursor_official'), '官方上游错误');
});
