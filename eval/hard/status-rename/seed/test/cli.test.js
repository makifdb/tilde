import assert from "node:assert";
import { spawnSync } from "node:child_process";
import { mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

test("lists tasks", () => {
  const path = join(mkdtempSync(join(tmpdir(), "tasks-")), "state.json");
  const tasks = [
    { id: "a", title: "Get it done", status: "done" },
    { id: "b", title: "Ship", status: "queued" },
  ];
  writeFileSync(path, JSON.stringify({ tasks }));
  const { stdout } = spawnSync("node", ["src/cli.js", path], { encoding: "utf8" });
  assert.strictEqual(stdout, "a Done: Get it done\nb Queued: Ship\n1/2 done\n");
});
