/** Exponential backoff with jitter: between half of the delay and the whole delay. */
export function delayFor(attempt, config, random = Math.random) {
  const delay = Math.min(config.maxMs, config.baseMs * 2 ** attempt);
  return Math.floor(delay / 2 + random() * (delay / 2));
}
