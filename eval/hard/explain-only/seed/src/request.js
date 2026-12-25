import { delayFor } from "./backoff.js";

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

export async function withRetry(send, config) {
  for (let attempt = 0; ; attempt++) {
    const response = await send();
    if (response.status < 500 || attempt >= config.retries) return response;
    const hinted = Number(response.headers?.["retry-after"]) * 1000;
    await sleep(Math.min(hinted || delayFor(attempt, config), config.maxMs));
  }
}
