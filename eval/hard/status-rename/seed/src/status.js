export const STATUSES = ["queued", "running", "done"];

export const LABELS = { queued: "Queued", running: "Running", done: "Done" };

export const isOver = (task) => task.status === "done";
