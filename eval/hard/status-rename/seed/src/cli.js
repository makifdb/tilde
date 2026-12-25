import { LABELS, STATUSES, isOver } from "./status.js";
import { load, save } from "./store.js";
import { webhookBody } from "./webhook.js";

const [path, command, id] = process.argv.slice(2);
const tasks = load(path);

if (command === "--complete") {
  const task = tasks.find((entry) => entry.id === id);
  if (!task) {
    console.error(`no task ${id}`);
    process.exit(1);
  }
  task.status = "done";
  save(path, tasks);
  console.log(webhookBody(task));
} else {
  if (command && !STATUSES.includes(command)) {
    console.error(`status must be one of: ${STATUSES.join(", ")}`);
    process.exit(2);
  }
  for (const task of tasks) {
    if (!command || task.status === command) console.log(`${task.id} ${LABELS[task.status]}: ${task.title}`);
  }
  console.log(`${tasks.filter(isOver).length}/${tasks.length} done`);
}
