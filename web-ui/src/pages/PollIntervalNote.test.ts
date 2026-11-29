import { describe, expect, it } from 'vitest';
import { pollIntervalNote } from './pollIntervalNote';

// The project has no Node type declarations, so the module name is not a literal import.
const NODE_FS = 'node:fs';
const readSource = async (path: URL) =>
  ((await import(/* @vite-ignore */ NODE_FS)) as { readFileSync(path: URL, encoding: 'utf8'): string }).readFileSync(path, 'utf8');

describe('poll interval note', () => {
  it('says the interval in the unit a person would use', () => {
    expect(pollIntervalNote(30)).toContain('about every 30 seconds.');
    expect(pollIntervalNote(300)).toContain('about every 5 minutes.');
    expect(pollIntervalNote(90)).toContain('about every 90 seconds.');
    expect(pollIntervalNote(150)).toContain('about every 2.5 minutes.');
    expect(pollIntervalNote(7200)).toContain('about every 2 hours.');
    expect(pollIntervalNote(3599)).toContain('about every 60 minutes.');
    expect(pollIntervalNote(3600)).toContain('about every 1 hour.');
    expect(pollIntervalNote(5400)).toContain('about every 1.5 hours.');
  });
  it('always says what can make a check come sooner or later', () => {
    for (const seconds of [30, 300, 0, Number.NaN]) {
      const note = pollIntervalNote(seconds);
      expect(note).toContain("Never more often than the service's own interval.");
      expect(note).toContain('A webhook or Sync Now does not wait for the interval.');
    }
  });
  it('does not state a number for a value that is not a usable interval', () => {
    expect(pollIntervalNote(0)).not.toMatch(/\d/);
    expect(pollIntervalNote(5)).not.toMatch(/\d/);
    expect(pollIntervalNote(10)).toContain('about every 10 seconds.');
    expect(pollIntervalNote(Number.NaN)).not.toContain('NaN');
  });
  it('is shown and tied to the field on both pages that edit the interval', async () => {
    for (const page of ['RepoDetail.tsx', 'Repositories.tsx']) {
      const source = await readSource(new URL(`./${page}`, import.meta.url));
      expect(source, page).toContain('pollIntervalNote(form.poll_interval_secs)');
      expect(source, page).toMatch(/aria-describedby=\{.*-note/);
    }
  });
});
