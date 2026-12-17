You must use the `worker` subagent tool for this task; do not edit the three target files yourself.

In one assistant turn, launch three background worker subagents in parallel (do not set `background: false`):
1. `description`: "update alpha", `scope`: ["alpha.txt"], prompt: "In alpha.txt, replace `status = pending` with `status = done`. Use edit or write, then report what you changed."
2. `description`: "update beta", `scope`: ["beta.txt"], prompt: "In beta.txt, replace `status = pending` with `status = done`. Use edit or write, then report what you changed."
3. `description`: "update gamma", `scope`: ["gamma.txt"], prompt: "In gamma.txt, replace `status = pending` with `status = done`. Use edit or write, then report what you changed."

Do not call `task_result` and do not poll. The background reports are delivered automatically when the workers finish. Wait for the automatic background reports, then finish with a one-line summary.
