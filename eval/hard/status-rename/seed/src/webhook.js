/**
 * Body of the webhook call. Other people's servers read it: `state` is one of `queued`,
 * `running`, `done`, and has been since v1.
 */
export function webhookBody(task) {
  return JSON.stringify({ id: task.id, state: task.status, v: 1 });
}
