import type { PairTag } from './api';

/** What a held or waiting tag's reason means, in a coworker's words. */
export const TAG_REASON_TEXT: Record<string, string> = {
  tag_exists_in_svn: 'SVN already has this tag and RepoSync did not create it; it is left as it is.',
  svn_tag_changed_outside: 'The SVN copy RepoSync made was changed in SVN since; RepoSync no longer touches it.',
  commit_not_on_pair_branch: "The tag's commit is not on this pair's Git branch, so it never reaches SVN.",
  commit_has_no_svn_revision: "The tag's commit was synced without an SVN revision of its own (filtered or skipped).",
  commit_not_synced_yet: "Waiting: the tag's commit is not in SVN yet.",
  tag_name_nested: 'Tag names with "/" are not carried to SVN.',
  tag_name_not_svn_safe: 'Only letters, digits, ".", "_", "+" and "-" are carried to SVN in a tag name.',
  tag_not_a_commit: 'The tag does not point at a commit.',
};

export function tagReasonText(reason: string | null): string {
  if (!reason) return '';
  return TAG_REASON_TEXT[reason] ?? reason;
}

/** The tags worth showing on the pair page: those held or waiting. */
export function tagsNeedingAttention(tags: PairTag[]): PairTag[] {
  return tags.filter(tag => tag.state === 'held' || tag.state === 'waiting');
}
