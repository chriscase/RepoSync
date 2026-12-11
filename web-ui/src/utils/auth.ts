import { clientSession } from '../session';
export interface StoredUser {
  id: string;
  username: string;
  role: string;
  display_name?: string;
  email?: string;
}

export function getStoredUser(): StoredUser | null {
  try {
    const stored = clientSession().snapshot().user;
    return stored ? JSON.parse(stored) : null;
  } catch {
    return null;
  }
}

/** "Directory": the account signs in with the directory (LDAP) password. */
export function signInSourceLabel(user: { auth_source?: string }): 'Directory' | 'Local' {
  return user.auth_source === 'ldap' ? 'Directory' : 'Local';
}

export function signInSourceHint(user: { auth_source?: string }): string {
  return user.auth_source === 'ldap'
    ? 'Signs in with the directory password. A local password cannot be set.'
    : 'Signs in with the password stored here.';
}
