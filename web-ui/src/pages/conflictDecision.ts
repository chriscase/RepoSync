/** The three resolutions the server accepts; the value is the request's `resolution`. */
export type ConflictChoice = 'accept_svn' | 'accept_git' | 'custom';

/** The request for a recorded decision: the edited text goes only with a manual edit, the read's version always. */
export function decisionRequest(choice: ConflictChoice, mergedContent: string, version?: string) {
  return choice === 'custom'
    ? { resolution: choice, content: mergedContent, version }
    : { resolution: choice, version };
}

/** A conflict in one of these statuses has its decision; the server refuses another. */
export function isDecided(status: string) {
  return status === 'resolved' || status === 'dismissed';
}

/**
 * What a decision does to the file when one side deleted it and RepoSync will write the
 * decision. Accepting the side that deleted the file deletes it on the other side too.
 */
export function deletionNote(
  conflict: { conflict_type: string; svn_content: string | null; git_content: string | null; apply_available?: boolean },
  choice: ConflictChoice,
): string | null {
  if (conflict.conflict_type !== 'edit_delete' || conflict.apply_available !== true) return null;
  const svnDeleted = conflict.svn_content === null;
  const gitDeleted = conflict.git_content === null;
  if (svnDeleted === gitDeleted) return null;
  const deletedSide = svnDeleted ? 'SVN' : 'Git';
  const otherSide = svnDeleted ? 'Git' : 'SVN';
  const acceptsDeletion = (choice === 'accept_svn' && svnDeleted) || (choice === 'accept_git' && gitDeleted);
  return acceptsDeletion
    ? `${deletedSide} deleted this file. This decision deletes it from ${otherSide} as well.`
    : `${deletedSide} deleted this file. This decision puts it back in ${deletedSide} with the chosen content.`;
}
