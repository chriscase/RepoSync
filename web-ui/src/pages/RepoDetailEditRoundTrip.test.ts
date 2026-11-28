import { describe, expect, it } from 'vitest';
import { editConfiguration, hasPathRules, repoToForm } from './RepoDetail';
import type { Repository } from '../api';

const repo = (over: Partial<Repository> = {}): Repository => ({
  id: 'r1', name: 'Pair', parent_id: null,
  svn_url: 'https://svn.example/repo', svn_branch: 'trunk', svn_username: 'svc',
  git_provider: 'github', git_api_url: 'https://api.github.com', git_repo: 'org/repo', git_branch: 'main',
  sync_mode: 'direct', poll_interval_secs: 60, lfs_threshold_mb: 0, auto_merge: true, enabled: true,
  created_by: null, created_at: '2026-01-01T00:00:00Z', updated_at: '2026-01-01T00:00:00Z',
  allowed_paths: null, blocked_patterns: null, consecutive_errors: 0,
  ...over,
});

describe('pair edit form round trip', () => {
  it('an untouched save keeps the stored path rules', () => {
    const stored = repo({ allowed_paths: '["src/","docs/my file.md"]', blocked_patterns: '["*.key"]' });
    const sent = editConfiguration(repoToForm(stored));
    expect(JSON.parse(sent.allowed_paths as string)).toEqual(['src/', 'docs/my file.md']);
    expect(JSON.parse(sent.blocked_patterns as string)).toEqual(['*.key']);
  });
  it('sends no rules only when the pair has none', () => {
    const sent = editConfiguration(repoToForm(repo({ allowed_paths: '[]' })));
    expect(sent.allowed_paths).toBeNull();
    expect(sent.blocked_patterns).toBeNull();
  });
  it('does not clear rules it was never shown', () => {
    // A reply without the fields must not turn into an instruction to clear them.
    const { allowed_paths, blocked_patterns, ...partial } = repo();
    void allowed_paths; void blocked_patterns;
    const sent = editConfiguration(repoToForm(partial as Repository));
    expect(sent.allowed_paths).toBeUndefined();
    expect(sent.blocked_patterns).toBeUndefined();
    expect(JSON.parse(JSON.stringify(sent))).not.toHaveProperty('allowed_paths');
    expect(sent).not.toHaveProperty('path_rules_known');
  });
  it('still sends rules typed into a form that was loaded without them', () => {
    const { allowed_paths, blocked_patterns, ...partial } = repo();
    void allowed_paths; void blocked_patterns;
    const form = { ...repoToForm(partial as Repository), allowed_paths: 'src/' };
    expect(editConfiguration(form).allowed_paths).toBe('["src/"]');
  });
  it('keeps the other settings and never sends the secret fields', () => {
    const sent = editConfiguration(repoToForm(repo({ poll_interval_secs: 300, auto_merge: false })));
    expect(sent).toMatchObject({ name: 'Pair', git_branch: 'main', poll_interval_secs: 300, auto_merge: false });
    expect(sent).not.toHaveProperty('svn_password');
    expect(sent).not.toHaveProperty('git_token');
  });
});

describe('path rules present', () => {
  it('is true only for a stored rule, not for an empty list', () => {
    expect(hasPathRules(repo())).toBe(false);
    expect(hasPathRules(repo({ allowed_paths: '[]', blocked_patterns: '[]' }))).toBe(false);
    expect(hasPathRules(repo({ blocked_patterns: '["*.key"]' }))).toBe(true);
    expect(hasPathRules(null)).toBe(false);
    // A stored value that is not a list still counts: the pair page flags it separately.
    expect(hasPathRules(repo({ allowed_paths: 'src/' }))).toBe(true);
  });
});
