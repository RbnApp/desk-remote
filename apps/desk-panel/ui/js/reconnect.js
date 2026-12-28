// Patience rules of a dropped session: quick retries first, then a steady capped rhythm, long
// enough for the far PC to restart. No DOM and no timers here; viewer.js drives it.

/** Waits before each attempt; the last one repeats. */
const DELAYS_MS = [1000, 2000, 4000, 8000, 10000];
/** How long a lost session keeps trying. */
export const RETRY_WINDOW_MIN = 10;
/** A restarting PC can refuse a handshake once in a way that looks like a removed pairing. */
const UNPAIRED_STRIKES = 2;

export class Outage {
  constructor(now = Date.now()) {
    this.deadline = now + RETRY_WINDOW_MIN * 60_000;
    this.attempts = 0;
    this.unpaired = 0;
  }

  /** Time until the next attempt, or null when it is time to give up. */
  nextDelay(now = Date.now()) {
    if (now >= this.deadline) return null;
    return DELAYS_MS[Math.min(this.attempts++, DELAYS_MS.length - 1)];
  }

  /** True when the failure `reason` means that trying again is pointless. */
  isFinal(reason) {
    this.unpaired = reason === "unpaired" ? this.unpaired + 1 : 0;
    return reason === "denied" || reason === "no_answer" || this.unpaired >= UNPAIRED_STRIKES;
  }
}
