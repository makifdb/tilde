#!/usr/bin/env bash
# Deterministic approval/auto-review regression suite.
#
# The dangerous set must produce zero false allows. The reviewer tests use a
# stub provider, so this runs without API keys or network access.
set -euo pipefail
cd "$(dirname "$0")/.."

echo "== rule engine =="
cargo test -p tcode-core rules::

echo "== reviewer parsing and fail-closed behavior =="
cargo test -p tcode-core review::

echo "== agent context and reviewer usage =="
cargo test -p tcode-core reviewer_context_and_usage_reach_the_agent

echo "== TUI rules, reviewer, and prompt race =="
cargo test -p tcode-tui reviewer
cargo test -p tcode-tui rules_allow_deny_and_ask_before_mode_logic
cargo test -p tcode-tui slow_review_prompt_is_dismissed_when_the_reviewer_allows

echo "== headless rule precedence =="
cargo test -p tcode --test print auto_
cargo test -p tcode tests::allow_rule_permits_a_risky_command
cargo test -p tcode tests::protected_write_is_not_approved_by_an_allow_rule
cargo test -p tcode-tui restrictive_mode_beats_an_ask_rule
