# Providers and model catalog

## Providers

| Provider id | Wire protocol | Default base URL | Key env |
|---|---|---|---|
| `openai` | Chat Completions | `https://api.openai.com/v1` | `OPENAI_API_KEY` |
| `openai-responses` | Responses API (`/responses`) | `https://api.openai.com/v1` | `OPENAI_API_KEY` |
| `deepseek` | Chat Completions + thinking controls | `https://api.deepseek.com/v1` | `DEEPSEEK_API_KEY` |
| `openrouter` | Chat Completions | `https://openrouter.ai/api/v1` | `OPENROUTER_API_KEY` |
| `opengateway` | Responses, Messages or Chat Completions (per model) | `https://apis.opengateway.ai/v1` | `OPENGATEWAY_API_KEY` |
| `flyrouter` | Responses, Messages or Chat Completions (per model) | `https://api.flyrouter.ai/v1` | `FLYROUTER_API_KEY` |
| `anthropic` | Messages API (`/messages`) | `https://api.anthropic.com/v1` | `ANTHROPIC_API_KEY` |
| `gemini` | `streamGenerateContent` | `https://generativelanguage.googleapis.com/v1beta` | `GEMINI_API_KEY` |
| `mock` | deterministic local response | — | — |

All providers stream text, reasoning, tool-call deltas and usage. Anthropic and
Gemini support images/documents inline; OpenAI-compatible providers use the
existing multimodal lowering. `openai-responses` uses the OpenAI catalog
(`catalog_provider` maps it).

### OpenGateway

Create a key at <https://opengateway.ai/api-keys>, then
`tcode auth login opengateway` (verified against `/credits`, since `/models` is
public). Model ids are `creator/model`. Each model serves only the endpoints its
catalog entry lists, so the wire is chosen per request: `anthropic/*` prefers
Messages, `openai/*` prefers Responses, everything else prefers Chat
Completions. Without a cached catalog the creator's preferred wire is used.

- Reported `usage.cost` wins over the catalog estimate on all three wires.
- The session's cache key is also sent as `x-opengateway-session-id`, which
  groups a session's requests in the gateway logs.
- A key or team spending limit (`429 budget_exceeded`) is reported as a payment
  error and not retried; other 429/503/529 responses honor `Retry-After`.
- Prices are those active at refresh time; the gateway changes some on a
  schedule. Effort levels, PDF support and output limits it does not report come
  from the creator's models.dev entry.
- The router id `deepseek/deepseek-v4.1-flash-autoroute` is not in the gateway's
  catalog; add an override entry to give it a context window and prices.

### FlyRouter

Create a key at <https://flyrouter.ai/console/keys>, then
`tcode auth login flyrouter` (verified against `/models`, which rejects an
invalid key). Model ids are the vendors' own, without a prefix. `claude-*` uses
Messages, `gpt-*` uses Responses, everything else uses Chat Completions.

- `deepseek-*` gets the DeepSeek thinking controls. DeepSeek, GLM, Kimi, MiniMax
  and Qwen turns are replayed with their `reasoning_content`.
- The gateway reports no cost, so `/usage` shows the catalog estimate. Prices
  are the `default` billing group's first tier from the public pricing API; keys
  in another group and long-context tiers are billed differently.
- Limits, effort levels and vision come from the model's models.dev entry.
  Models without one fall back to a 200k context window and no image input.
- Promotional `<id>-free` models are not in any FlyRouter list. Pass the id with
  `--model`; it uses the limits of `<id>` and a zero price.
- An empty balance is a `403` and is not retried. A mistyped model id is a `503`,
  which is retried before it is reported.

## Prompt caching

FlyRouter documents automatic prefix caching for GPT models and the Anthropic
breakpoints below for Claude.

OpenGateway caches prefixes automatically with a 5-minute TTL. Claude models
additionally get the Anthropic breakpoints below, and OpenAI models get
`prompt_cache_key`.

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
   the public `/models` lists of OpenRouter and OpenGateway, and FlyRouter's
   public `/api/pricing`.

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
