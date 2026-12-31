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
| `opencode` | Responses, Messages or Chat Completions (per model) | `https://opencode.ai/inference` | `OPENCODE_API_KEY` |
| `fireworks` | Chat Completions | `https://api.fireworks.ai/inference/v1` | `FIREWORKS_API_KEY` |
| `anthropic` | Messages API (`/messages`) | `https://api.anthropic.com/v1` | `ANTHROPIC_API_KEY` |
| `gemini` | `streamGenerateContent` | `https://generativelanguage.googleapis.com/v1beta` | `GEMINI_API_KEY` |
| `mock` | deterministic local response | — | — |

All providers stream text, reasoning, tool-call deltas and usage. Anthropic and
Gemini support images/documents inline; OpenAI-compatible providers use the
existing multimodal lowering. `openai-responses` uses the OpenAI catalog
(`catalog_provider` maps it).

### OpenGateway

Create a key at <https://opengateway.ai/api-keys>, then
`tilde auth login opengateway` (verified against `/credits`, since `/models` is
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
`tilde auth login flyrouter` (verified against `/models`, which rejects an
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

### Fireworks

Create a Nexus key at <https://nexus.fireworks.ai/settings/api-keys>, then
`tilde auth login fireworks` (verified against `/verifyApiKey` at the gateway
origin). The default model is `auto`; pass a specific id such as
`glm-latest`, `kimi-latest`, or a pinned model id with `--model`. Full paths
such as `accounts/fireworks/routers/auto` work too.

- `auto` routes each turn to a Fireworks open model or to a Claude/OpenAI
  model your account has credentials for. Closed-model turns need a Provider
  Key connected in Nexus settings. Fireworks open models need only the
  `fw_...` key.
- Requests use Chat Completions, which every Nexus model supports, and carry
  the session key as `x-fireworks-session-id`. Reported `usage.cost` wins over
  the catalog estimate.
- The authenticated serverless catalog
  (`/v1/serverless/models?use_cases=coding`) supplies the open-model ids,
  aliases, limits, modalities and prices. Aliases (`-latest`) and mode routers
  (`-fast`) are listed when the account can use them; `auto` is always listed.
  See [Catalog refresh](#catalog-refresh-and-overrides) for the key handling.
- For an account with US data residency, pass
  `--base-url https://us.api.fireworks.ai/inference/v1`; the catalog still
  reads from `api.fireworks.ai`.

### OpenCode

In the [Console](https://opencode.ai/console), open **API keys** in the account
menu and create a key ("Models only" is enough), then `tilde auth login opencode`
(verified against `/v1/models`, which rejects an invalid key). OpenCode's own
browser sign-in is not used.

One key covers both plans. `<model>` is billed to the workspace balance and
`go/<model>` uses the Go subscription, so `kimi-k3` and `go/kimi-k3` are separate
catalog entries.

- Each model uses the API its catalog entry recommends. Gemini models go through
  Chat Completions, which OpenCode translates. Without a cached catalog,
  `claude-*` uses Messages, `gpt-*` Responses and the rest Chat Completions.
- The session's cache key is sent as `x-opencode-session`, which Go requires.
  Requests without a session share one id per process.
- Reported `usage.cost` wins over the catalog estimate. It is zero for Go usage
  within the plan's limits.
- Free pay-as-you-go models answer `403` outside OpenCode, so they are left out of
  the catalog. Go's free models are listed.
- Cache reads and writes come from the billed token counts in
  `usage.opencode.tokens` on every wire.
- With a `go/` model, `/usage` also shows the 5-hour, weekly and monthly limits.
- `off` sends an explicit switch to DeepSeek and to Messages models that have
  one, and `none` to models that list it. Other models keep their own default.

## Reasoning replay

Signed thinking (Messages) and encrypted reasoning (Responses) are stored in the
session and sent back in place, so the model keeps its reasoning across tool
calls and turns. This applies to `anthropic`, `openai-responses`, `opengateway`,
`flyrouter` and `opencode`; on Responses only to models the catalog lists with
effort levels.

Providers bind these items to the exact request that produced them. Each item is
stored with a digest of its provider, model, system prompt, tools and earlier
messages, and is left out when any of them changed: after a model switch, a
different tool set, pruned tool output or compaction. Later reasoning is replayed
again.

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

1. Disk cache (`$XDG_CACHE_HOME/tilde/models.json`).
2. Bundled DeepSeek snapshot.
3. Online refresh: models.dev v2 `index.json` + provider shards
   (`deepseek`, `openai`, `anthropic`, `google` → local `gemini`) and
   the public `/models` lists of OpenRouter, OpenGateway and OpenCode, and
   FlyRouter's public `/api/pricing`.

Shards are verified against the index size and SHA-256 prefix. Conditional
requests use `ETag`/`If-None-Match`; transient failures retry. The merged
catalog is cached atomically and can be overridden by local JSON files:

- `$XDG_CONFIG_HOME/tilde/models.json`
- `.tilde/models.json`
- `--model-catalog-file FILE`

An override entry can add or patch a model, or disable one with
`"disabled": true`.

CLI controls: `--list-models` refreshes unless offline, `--offline`,
`--model-catalog-url`, `--model-catalog-file`. TUI controls: `/models`,
`/models refresh`, `/doctor`, `/usage`. Catalog source, age, staleness, cache
path, override files and warnings are surfaced in `/doctor`.

Environment: `TILDE_OFFLINE=1`, `TILDE_MODEL_CATALOG_URL`,
`TILDE_MODEL_CATALOG_TTL_SECS`, `TILDE_MODEL_CATALOG_CACHE`.

## Capability checks

Catalog capabilities gate attachments before a provider call
(`supports_modality` for image/PDF) and expose thinking variants
(`off` + model effort levels). Unknown models are allowed through and left for
the provider to validate. `thinking = false` (or `--thinking off`) maps to the
`off` variant everywhere, including sessions, TUI startup and subagents, while
the selected effort level is kept for re-enabling thinking.

## DeepSeek thinking replay

DeepSeek thinking mode replays `reasoning_content` on every assistant turn
(an empty string when a turn has none) and omits it when thinking is disabled,
so multi-turn tool calls stay valid while history bytes remain cache-stable.

## Provider selection and cost

`--provider` selects the wire preset: `mock`, `openai`, `openai-responses`,
`deepseek`, `openrouter`, `opengateway`, `flyrouter`, `opencode`, `fireworks`,
`anthropic`, or `gemini`. The OpenAI-compatible
presets (`openai`, `deepseek`, `openrouter`) speak Chat Completions, so
`--base-url` reaches any compatible endpoint; `fireworks` also speaks Chat
Completions and defaults to `auto`; `openai-responses` speaks the
Responses API, while `anthropic` and `gemini` use their native APIs.
`opengateway`, `flyrouter` and `opencode` pick Responses, Messages or Chat Completions per
model (see [docs/providers.md](providers.md)).
`--api-key-env` names the variable that holds the key. Defaults:
`OPENAI_API_KEY`, `DEEPSEEK_API_KEY`, `OPENROUTER_API_KEY`, `ANTHROPIC_API_KEY`,
`GEMINI_API_KEY`, `OPENGATEWAY_API_KEY`, `FLYROUTER_API_KEY`, `OPENCODE_API_KEY`,
`FIREWORKS_API_KEY`; OpenRouter defaults to
`https://openrouter.ai/api/v1`, OpenGateway to `https://apis.opengateway.ai/v1`,
FlyRouter to `https://api.flyrouter.ai/v1`, OpenCode to
`https://opencode.ai/inference`, Fireworks to
`https://api.fireworks.ai/inference/v1`. OpenRouter, OpenGateway, OpenCode and
Fireworks require an explicit `--model` except Fireworks, which defaults to
`auto`. OpenRouter, OpenGateway, OpenCode and Fireworks report the actual per-turn
cost (`usage.cost`); that number wins over the local per-request
catalog estimate at the peak/off-peak tier active for each call, which is
recorded when the provider returns no cost. Both feed `/usage`, the budget
check, and `--max-cost-usd`.

## Stored credentials

Provider credentials can be stored once instead of exported in every shell:

```bash
tilde auth login deepseek          # opens the key page, hidden paste, verifies, saves
tilde auth login openai --with-api-key < key.txt   # stdin, no prompt
tilde auth login openrouter --no-browser --no-verify
tilde auth status                  # or --json; never prints the full key
tilde auth logout deepseek         # or --all
```

A non-empty environment variable still wins over the stored key. The credential
backend is selected by `--auth-store`, `TILDE_AUTH_STORE`, or `auth_store` in
config: `auto` (default) uses the OS keyring when available and falls back to
`$XDG_CONFIG_HOME/tilde/auth.json` (falling back to
`~/.config/tilde/auth.json`, mode 0600); `file` uses `auth.json` only;
`keyring` requires the OS store (macOS Keychain, Linux `secret-tool`) and fails
closed if unavailable; `ephemeral` keeps keys in memory for the process only.
Legacy v1 `auth.json` files migrate on read. Multiple accounts per provider can
be saved with `--label`, listed with `auth accounts`, activated with
`auth use <provider> <label>`, and removed with `auth logout <provider> --label
<label>`. Verification is best-effort: 401/403 rejects without saving;
network/5xx/`--no-verify` saves with a warning. Inside the TUI, `/auth` opens the
provider list modal (authenticated providers first), `/auth login [provider]`
and `/auth logout [provider]` manage keys; for the active provider a saved key
takes effect on the next turn.

## Catalog refresh and overrides

The online model catalog is fetched with conditional requests (`ETag`/304),
retries transient failures, verifies each models.dev shard's size and SHA-256
prefix, and caches the merged result under
`$XDG_CACHE_HOME/tilde/models.json` (fallback `~/.cache/tilde/models.json`).
Several providers are merged into one cache; a failed or missing provider keeps
the previous/bundled models. Refresh runs in the background on TUI startup when
the cache is stale, on `/models refresh`, and on `--list-models` unless
`--offline`/`TILDE_OFFLINE=1`/`catalog.offline` is set. Public lists
(OpenRouter, OpenGateway, FlyRouter, OpenCode) are fetched without API keys;
Fireworks' account-scoped serverless list is the exception and sends its key
only to `api.fireworks.ai` when the provider is active or a Fireworks
credential is configured. Override files add, patch or disable models
(`disabled: true`) and can live at
`$XDG_CONFIG_HOME/tilde/models.json`, `.tilde/models.json` in the project, or
be passed with `--model-catalog-file`:

```json
{
  "models": [
    {
      "provider": "deepseek",
      "id": "deepseek-flash",
      "context_window": 1048576,
      "supports_pdf": false
    },
    {
      "provider": "openrouter",
      "id": "vendor/model",
      "name": "Custom model",
      "off_peak": {"input": 1.0, "cached_input": 0.1, "output": 2.0}
    },
    {"provider": "deepseek", "id": "old-model", "disabled": true}
  ]
}
```

Environment overrides: `TILDE_MODEL_CATALOG_URL`,
`TILDE_MODEL_CATALOG_TTL_SECS`, `TILDE_MODEL_CATALOG_CACHE`,
`TILDE_OFFLINE`. CLI flags: `--model-catalog-url`, `--model-catalog-file`,
`--offline`, `--auth-store`. When `--max-tokens` is omitted, each request uses
the catalog's output limit clamped to the remaining context window (models
outside the catalog keep the provider default). `/doctor` reports the catalog
source, fetch age, staleness, cache path, override files and warnings; `/usage`
shows cost recorded per request (provider-reported when available, otherwise
the catalog estimate at that call's peak/off-peak tier); older sessions without
recorded costs still fall back to an estimate labeled with the catalog source
and age.
