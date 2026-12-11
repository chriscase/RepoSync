import type { UpdateUserRequest, User } from '../api';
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

/**
 * The sign-in part of an administrator's edit: nothing when the source stays, the new source
 * otherwise. A directory account made local needs its new local password; a local account made a
 * directory one keeps no usable local password.
 */
export function signInSourceChange(
  user: Pick<User, 'auth_source'>,
  source: 'local' | 'ldap',
  newPassword: string,
): { ok: true; change: Pick<UpdateUserRequest, 'auth_source' | 'password'> } | { ok: false; error: string } {
  const current = user.auth_source === 'ldap' ? 'ldap' : 'local';
  if (source === current) return { ok: true, change: {} };
  if (source === 'ldap') return { ok: true, change: { auth_source: 'ldap' } };
  if (newPassword === '') return { ok: false, error: 'A new local password is required to make a directory account local' };
  return { ok: true, change: { auth_source: 'local', password: newPassword } };
}
