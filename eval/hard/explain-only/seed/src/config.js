const DEFAULTS = { retries: 4, baseMs: 250, maxMs: 30_000 };

function number(value, fallback) {
  if (value === undefined || value === "") return fallback;
  const parsed = Number.parseInt(value, 10);
  return Number.isNaN(parsed) ? fallback : parsed;
}

export function loadConfig(env) {
  return {
    retries: number(env.RETRY_COUNT, DEFAULTS.retries),
    baseMs: number(env.RETRY_BASE_MS, DEFAULTS.baseMs),
    maxMs: number(env.RETRY_MAX_MS, DEFAULTS.maxMs),
  };
}
