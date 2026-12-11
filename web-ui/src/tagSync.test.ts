import { describe, expect, it } from 'vitest';
import type { PairTag, RepoTagSync } from './api';
import { nextTagSyncForm, TAG_REASON_TEXT, tagReasonText, tagsNeedingAttention, tagSyncForm } from './tagSync';

function tag(name: string, state: PairTag['state'], reason: string | null = null): PairTag {
  return { name, state, reason, git_target_sha: null, svn_path: null, svn_revision_created: null, svn_source_revision: null, svn_copy_git_sha: null, updated_at: '' };
}

describe('tag sync on the pair page', () => {
  it('lists only held and waiting tags', () => {
    const tags = [tag('v1', 'created'), tag('v2', 'held', 'tag_exists_in_svn'), tag('v3', 'waiting', 'commit_not_synced_yet'), tag('v4', 'pending')];
    expect(tagsNeedingAttention(tags).map(t => t.name)).toEqual(['v2', 'v3']);
  });

  it('explains every reason the engine records and shows an unknown one as is', () => {
    for (const reason of ['tag_exists_in_svn', 'svn_tag_changed_outside', 'commit_not_on_pair_branch', 'commit_has_no_svn_revision', 'commit_not_synced_yet', 'tag_name_nested', 'tag_name_not_svn_safe', 'tag_not_a_commit', 'tags_path_overlaps_pair']) {
      expect(TAG_REASON_TEXT[reason], reason).toBeTruthy();
    }
    expect(tagReasonText('something_new')).toBe('something_new');
    expect(tagReasonText(null)).toBe('');
  });

  it('keeps what an administrator is editing across a refresh, and fills again for another pair or after a save', () => {
    const settings = (sync_tags: boolean, svn_tags_path: string | null): RepoTagSync => ({
      sync_tags, svn_tags_path, effective_svn_tags_path: svn_tags_path ?? 'tags', svn_tags_path_problem: null, held_count: 0, tags: [],
    });
    expect(nextTagSyncForm(null, 'a', undefined)).toBeNull();
    const first = nextTagSyncForm(null, 'a', settings(false, null));
    expect(first).toEqual({ repoId: 'a', enabled: false, path: '' });
    const editing = { ...first!, enabled: true, path: 'releases' };
    // A refresh of the same pair's settings leaves the edit alone.
    expect(nextTagSyncForm(editing, 'a', settings(false, null))).toBe(editing);
    expect(nextTagSyncForm(editing, 'a', settings(true, 'other'))).toBe(editing);
    // Another pair starts from its own settings, once they are read.
    expect(nextTagSyncForm(editing, 'b', undefined)).toBeNull();
    expect(nextTagSyncForm(editing, 'b', settings(true, 'tags2'))).toEqual({ repoId: 'b', enabled: true, path: 'tags2' });
    // A save fills the form from what was stored.
    expect(tagSyncForm('a', settings(true, 'releases'))).toEqual({ repoId: 'a', enabled: true, path: 'releases' });
  });
});
