You must use the `worker` subagent tool for this task; do not write answer.txt yourself.

First launch a background worker (do not set `background: false`) with `max_turns: 1` and prompt: "Read facts.txt and write answer.txt containing the sum of alpha and beta as a single integer." Because max_turns is 1, the worker will stop early and return a partial result with a task id.

Wait for that completion report. Then resume that same worker by calling the `worker` tool with:
- `resume`: the task id from the partial report,
- `prompt`: "Continue the task: read facts.txt and write the final integer sum to answer.txt.",
- `background`: false.

Do not poll; use the automatic report or task_result only if necessary. After the resumed worker finishes, reply briefly with the result.
