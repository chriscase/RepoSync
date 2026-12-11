import { describe, expect, it } from 'vitest';
import type { PairTag } from './api';
import { TAG_REASON_TEXT, tagReasonText, tagsNeedingAttention } from './tagSync';

function tag(name: string, state: PairTag['state'], reason: string | null = null): PairTag {
  return { name, state, reason, git_target_sha: null, svn_path: null, svn_revision_created: null, svn_source_revision: null, svn_copy_git_sha: null, updated_at: '' };
}

describe('tag sync on the pair page', () => {
  it('lists only held and waiting tags', () => {
    const tags = [tag('v1', 'created'), tag('v2', 'held', 'tag_exists_in_svn'), tag('v3', 'waiting', 'commit_not_synced_yet'), tag('v4', 'pending')];
    expect(tagsNeedingAttention(tags).map(t => t.name)).toEqual(['v2', 'v3']);
  });

  it('explains every reason the engine records and shows an unknown one as is', () => {
    for (const reason of ['tag_exists_in_svn', 'svn_tag_changed_outside', 'commit_not_on_pair_branch', 'commit_has_no_svn_revision', 'commit_not_synced_yet', 'tag_name_nested', 'tag_name_not_svn_safe', 'tag_not_a_commit']) {
      expect(TAG_REASON_TEXT[reason], reason).toBeTruthy();
    }
    expect(tagReasonText('something_new')).toBe('something_new');
    expect(tagReasonText(null)).toBe('');
  });
});
