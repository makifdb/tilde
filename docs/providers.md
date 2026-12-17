# Providers and model catalog

## Providers

| Provider id | Wire protocol | Default base URL | Key env |
|---|---|---|---|
| `openai` | Chat Completions | `https://api.openai.com/v1` | `OPENAI_API_KEY` |
| `openai-responses` | Responses API (`/responses`) | `https://api.openai.com/v1` | `OPENAI_API_KEY` |
| `deepseek` | Chat Completions + thinking controls | `https://api.deepseek.com/v1` | `DEEPSEEK_API_KEY` |
| `openrouter` | Chat Completions | `https://openrouter.ai/api/v1` | `OPENROUTER_API_KEY` |
| `anthropic` | Messages API (`/messages`) | `https://api.anthropic.com/v1` | `ANTHROPIC_API_KEY` |
| `gemini` | `streamGenerateContent` | `https://generativelanguage.googleapis.com/v1beta` | `GEMINI_API_KEY` |
| `mock` | deterministic local response | — | — |

All providers stream text, reasoning, tool-call deltas and usage. Anthropic and
Gemini support images/documents inline; OpenAI-compatible providers use the
existing multimodal lowering. `openai-responses` uses the OpenAI catalog
(`catalog_provider` maps it).

## Prompt caching

Anthropic Messages requests mark ephemeral `cache_control` breakpoints on the
system prompt block, the last tool definition, and the last user/tool-result
block. Stable prompt sections and cache-stable tool specs keep the prefix
cacheable across turns; mid-session prompt updates append to the system block
without reordering earlier sections. `cache_read_input_tokens` and
`cache_creation_input_tokens` map to `Usage.cache_read` / `cache_write` and
appear in `/usage` and `/cache`.

Authentication resolution order for a provider: environment variable (or
`--api-key-env`), `api_key_helper`, then stored credentials. `auth login`
verifies with a cheap GET: bearer auth for OpenAI-compatible providers,
`x-api-key` + `anthropic-version` for Anthropic, `x-goog-api-key` for Gemini.

## Model catalog

The catalog is loaded at process start from, in priority order:

1. Disk cache (`$XDG_CACHE_HOME/tcode/models.json`).
2. Bundled DeepSeek snapshot.
3. Online refresh: models.dev v2 `index.json` + provider shards
   (`deepseek`, `openai`, `anthropic`, `google` → local `gemini`) and
   OpenRouter's public `/models` for the OpenRouter provider.

Shards are verified against the index size and SHA-256 prefix. Conditional
requests use `ETag`/`If-None-Match`; transient failures retry. The merged
catalog is cached atomically and can be overridden by local JSON files:

- `$XDG_CONFIG_HOME/tcode/models.json`
- `.tcode/models.json`
- `--model-catalog-file FILE`

An override entry can add or patch a model, or disable one with
`"disabled": true`.

CLI controls: `--list-models` refreshes unless offline, `--offline`,
`--model-catalog-url`, `--model-catalog-file`. TUI controls: `/models`,
`/models refresh`, `/doctor`, `/usage`. Catalog source, age, staleness, cache
path, override files and warnings are surfaced in `/doctor`.

Environment: `TCODE_OFFLINE=1`, `TCODE_MODEL_CATALOG_URL`,
`TCODE_MODEL_CATALOG_TTL_SECS`, `TCODE_MODEL_CATALOG_CACHE`.

## Capability checks

Catalog capabilities gate attachments before a provider call
(`supports_modality` for image/PDF) and expose thinking variants
(`off` + model effort levels). Unknown models are allowed through and left for
the provider to validate. `thinking = false` (or `--thinking off`) maps to the
`off` variant everywhere, including sessions, TUI startup and subagents, while
the selected effort level is kept for re-enabling thinking.
