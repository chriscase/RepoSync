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
