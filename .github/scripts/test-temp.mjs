import { mkdirSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

export function testWorkspace(t, prefix) {
  const base = join(tmpdir(), "cursor-byok", "test");
  mkdirSync(base, { recursive: true });
  const root = mkdtempSync(join(base, prefix));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  return root;
}
