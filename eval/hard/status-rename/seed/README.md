# tasks

    node src/cli.js state.json                 list all tasks
    node src/cli.js state.json done            list tasks with a status
    node src/cli.js state.json --complete ID   mark a task as done

A task is `queued`, `running` or `done`. State files live in user projects and are kept
across upgrades.
