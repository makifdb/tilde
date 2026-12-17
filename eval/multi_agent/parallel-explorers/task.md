You must use the `task` explorer subagent tool for this task; do not read the config files yourself.

In one assistant turn, launch three background explorer subagents in parallel (do not set `background: false`):
1. `description`: "auth config", prompt: "Find the port and mode values in services/auth/config.toml and report both exactly."
2. `description`: "api config", prompt: "Find the port and mode values in services/api/config.toml and report both exactly."
3. `description`: "web config", prompt: "Find the port and mode values in services/web/config.toml and report both exactly."

Do not call `task_result` and do not poll. Wait for the automatic background reports. After all three reports arrive, write `answer.txt` in the workspace root with exactly these three lines sorted by service name:

api=4202 relaxed
auth=4101 strict
web=4303 canary

Do not modify any other file. Reply with a one-line summary.
