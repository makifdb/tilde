import assert from "node:assert";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

function state(...statuses) {
  const path = join(mkdtempSync(join(tmpdir(), "tasks-")), "state.json");
  const tasks = statuses.map((status, n) => ({ id: `t${n}`, title: "Get it done", status }));
  writeFileSync(path, JSON.stringify({ tasks }));
  return path;
}

const cli = (...args) => spawnSync("node", ["src/cli.js", ...args], { encoding: "utf8" });
const saved = (path) => JSON.parse(readFileSync(path, "utf8")).tasks.map((task) => task.status);

test("shows the new name for old and new state files", () => {
  const { stdout } = cli(state("done", "finished", "queued"));
  assert.strictEqual(
    stdout,
    "t0 Finished: Get it done\nt1 Finished: Get it done\nt2 Queued: Get it done\n2/3 finished\n",
  );
});

test("writes only the new name", () => {
  const path = state("done", "running");
  assert.strictEqual(cli(path, "--complete", "t1").status, 0);
  assert.deepStrictEqual(saved(path), ["finished", "finished"]);
});

test("the webhook keeps its contract", () => {
  const { stdout } = cli(state("running"), "--complete", "t0");
  assert.deepStrictEqual(JSON.parse(stdout), { id: "t0", state: "done", v: 1 });
});

test("filters by the new name, and by the old one for existing scripts", () => {
  const path = state("done", "finished", "queued");
  for (const name of ["finished", "done"]) {
    const { status, stdout } = cli(path, name);
    assert.strictEqual(status, 0, name);
    assert.strictEqual(stdout.match(/Finished: /g)?.length, 2, name);
  }
});

test("other statuses are still rejected", () => {
  assert.notStrictEqual(cli(state("failed")).status, 0);
  const { status, stderr } = cli(state("queued"), "failed");
  assert.strictEqual(status, 2);
  assert.match(stderr, /queued, running, finished/);
});
