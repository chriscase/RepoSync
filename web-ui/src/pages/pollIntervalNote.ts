/**
 * What a pair's poll interval means, shown under the field where it is edited.
 *
 * The scheduler wakes on the service's own timer, so a pair is never checked more often
 * than that; a webhook or Sync Now does not wait for either interval.
 */
export function pollIntervalNote(seconds: number): string {
  const rest =
    "Never more often than the service's own interval. A webhook or Sync Now checks it right away.";
  if (!Number.isFinite(seconds) || seconds <= 0) {
    return `How often RepoSync checks this pair on its own. ${rest}`;
  }
  return `RepoSync checks this pair on its own about every ${spokenDuration(seconds)}. ${rest}`;
}

function spokenDuration(seconds: number): string {
  const whole = Math.round(seconds);
  if (whole < 120) return `${whole} seconds`;
  const minutes = whole / 60;
  if (minutes < 120) return `${trim(minutes)} minutes`;
  return `${trim(minutes / 60)} hours`;
}

/** One decimal at most, and none when it would be ".0". */
function trim(value: number): string {
  return String(Math.round(value * 10) / 10);
}
