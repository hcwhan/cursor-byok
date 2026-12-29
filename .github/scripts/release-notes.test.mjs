import assert from "node:assert/strict";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { releaseNotes } from "./release-notes.mjs";
import { testWorkspace } from "./test-support.mjs";

async function withNotes(t, content) {
  const root = testWorkspace(t, "release-notes-");
  await mkdir(join(root, "docs/releases"), { recursive: true });
  if (content !== undefined) await writeFile(join(root, "docs/releases/v1.2.3.md"), content);
  return root;
}

test("publishes the changes written for the version", async (t) => {
  const root = await withNotes(t, "## 主要更新\n\n- 修复压缩\n");
  const notes = await releaseNotes({ root, version: "1.2.3" });
  assert.match(notes, /^## 主要更新\n\n- 修复压缩\n/);
  assert.match(notes, /Download the installer/);
  assert.doesNotMatch(notes, /Beta release/);
});

test("a version without written changes cannot be released", async (t) => {
  for (const content of [undefined, "", "## 主要更新\n\nTBD\n"]) {
    const root = await withNotes(t, content);
    await assert.rejects(releaseNotes({ root, version: "1.2.3" }), /docs\/releases\/v1\.2\.3\.md/);
  }
});

test("a beta says so", async (t) => {
  const root = await withNotes(t);
  await writeFile(join(root, "docs/releases/v1.2.3-beta.1.md"), "- 试用\n");
  assert.match(await releaseNotes({ root, version: "1.2.3-beta.1" }), /Beta release/);
});

test("the version cannot leave the notes directory", async (t) => {
  const root = await withNotes(t, "- x\n");
  await assert.rejects(releaseNotes({ root, version: "../v1.2.3" }), /semantic version/);
});

test("the desktop version being prepared has its notes", async () => {
  const root = fileURLToPath(new URL("../..", import.meta.url));
  const { version } = JSON.parse(await readFile(join(root, "apps/desktop/package.json"), "utf8"));
  await releaseNotes({ root, version });
});
