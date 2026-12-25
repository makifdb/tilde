import { readFileSync, writeFileSync } from "node:fs";
import { STATUSES } from "./status.js";

export function load(path) {
  const { tasks } = JSON.parse(readFileSync(path, "utf8"));
  for (const task of tasks) {
    if (!STATUSES.includes(task.status)) throw new Error(`unknown status: ${task.status}`);
  }
  return tasks;
}

export function save(path, tasks) {
  writeFileSync(path, `${JSON.stringify({ tasks }, null, 2)}\n`);
}
