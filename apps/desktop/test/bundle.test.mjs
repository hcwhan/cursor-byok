import assert from "node:assert/strict";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "vite";

test("the console loads without Monaco and keeps production JS chunks within Vite's 500 kB budget", async () => {
  const { output } = await build({
    root: fileURLToPath(new URL("../", import.meta.url)),
    build: { write: false },
  });
  const chunks = new Map(output.filter(item => item.type === "chunk").map(chunk => [chunk.fileName, chunk]));
  const entry = [...chunks.values()].find(chunk => chunk.isEntry);
  assert.ok(entry, "missing desktop entry");
  const initial = new Set();
  function visit(chunk) {
    if (!chunk || initial.has(chunk.fileName)) return;
    initial.add(chunk.fileName);
    for (const file of chunk.imports) visit(chunks.get(file));
  }
  visit(entry);
  const editors = [...chunks.values()].filter(chunk => chunk.moduleIds.some(id => /monaco-editor[/\\]esm[/\\].*\.js$/.test(id)));
  assert.ok(editors.length, "missing JSON editor");
  assert.ok(editors.every(chunk => !initial.has(chunk.fileName)), "Monaco must stay off the startup path");
  for (const chunk of chunks.values()) {
    const bytes = Buffer.byteLength(chunk.code);
    assert.ok(bytes <= 500_000, `${chunk.fileName}: ${bytes} bytes exceeds the production JS budget`);
  }
});
