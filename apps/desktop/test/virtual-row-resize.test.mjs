import assert from "node:assert/strict";
import test from "node:test";
import { observeRowResize } from "../src/shared/virtual/observeRowResize.ts";

test("a resized row updates its parent spacer after observer delivery, at most once per frame", (t) => {
  const frames = new Map();
  let notified, disconnected = false, ticks = 0, id = 0;
  class Observer {
    constructor(callback) {
      notified = callback;
    }
    observe() {}
    disconnect() {
      disconnected = true;
    }
  }
  globalThis.ResizeObserver = Observer;
  globalThis.requestAnimationFrame = (fn) => {
    frames.set(++id, fn);
    return id;
  };
  globalThis.cancelAnimationFrame = (key) => frames.delete(key);
  t.after(() => {
    delete globalThis.ResizeObserver;
    delete globalThis.requestAnimationFrame;
    delete globalThis.cancelAnimationFrame;
  });
  const stop = observeRowResize({}, () => ticks++);
  notified();
  notified();
  assert.equal(ticks, 0);
  assert.equal(frames.size, 1);
  const fn = [...frames.values()][0];
  frames.clear();
  fn();
  assert.equal(ticks, 1);
  notified();
  stop();
  assert.equal(disconnected, true);
  assert.equal(frames.size, 0);
});
