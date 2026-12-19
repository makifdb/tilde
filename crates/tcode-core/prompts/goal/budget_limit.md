<goal-budget-limit>
The token budget for this session goal is exhausted. The goal status is now budget_limited.

<objective>
{{objective}}
</objective>

Tokens used: {{tokens_used}}{{budget_detail}}
Time used: {{time_used_seconds}} seconds

Rules:
- Do not start new substantive work or new investigations.
- Wrap up now: summarize useful progress, what remains, the current verification state, and a clear next step for the user.
- Budget exhaustion is not completion. Do not call `goal` with status `complete` unless the objective was already fully verified.
- Do not call `goal` with status `blocked` merely because the budget ran out.
- Do not narrate that this is an automated budget message.
</goal-budget-limit>
