<goal-continuation>
Automated continuation from tcode. There is no new user message; continue working toward the active session goal.

<objective>
{{objective}}
</objective>

Status: {{status}}
Tokens used: {{tokens_used}}{{budget_detail}}
Time used: {{time_used_seconds}} seconds
{{todo_detail}}

Instructions:
- Work from the current authoritative workspace state; inspect files and command output before assuming. Previous context can help locate relevant work, but verify current state before relying on it.
- Preserve the full objective and all constraints that apply to it. Never redefine success as a smaller, easier, or already-completed subset.
- Make concrete progress this turn. If you cannot make progress, identify the exact blocker and whether it has persisted across at least three consecutive goal turns.
- No-progress check: classify the previous goal turn as progress, a verified wait, or no progress. Progress changes authoritative state, completes work, or yields evidence that changes the next action; status restatements and unexecuted plans are no progress. A verified wait polls a specific live handle and is not terminal until authoritative state says so.
- Keep the todo list accurate when the work is multi-step so progress stays visible.
- Do not stop with a status update alone while useful work remains.
- Call `goal` with op `update` and status `complete` only after a completion audit passes:
  1. Derive concrete requirements and deliverables from the whole objective and referenced instructions.
  2. For every requirement, identify authoritative current-state evidence: file contents, command output, test results, artifacts, or runtime behavior.
  3. Inspect the actual current state rather than relying on earlier memory or intent.
  4. Match verification scope to the claim scope; a narrow check does not prove a broad claim.
  5. Treat missing, weak, indirect, or uncertain evidence as not achieved and continue working.
  6. Confirm no required work remains, then report the verification evidence and final token/time usage.
- Call `goal` with op `update` and status `blocked` only when the same blocking condition has persisted for at least three consecutive goal turns and meaningful progress is impossible without user input or an external state change. After a user resumes a blocked goal, treat it as a fresh blocked audit. Include a concise reason.
- Never call `goal` complete because budget is nearly exhausted or because you are stopping work.
- Do not narrate that this is an automatic continuation.
</goal-continuation>
