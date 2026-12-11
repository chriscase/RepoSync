import { afterEach, describe, expect, it, vi } from 'vitest';
import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { MemoryRouter } from 'react-router-dom';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import AdminUsers, { EditUserModal } from './AdminUsers';
import UserSettings from './UserSettings';
import type { User } from '../api';
import { signInSourceChange, signInSourceHint, signInSourceLabel } from '../utils/auth';

const clients: QueryClient[] = [];
afterEach(() => { for (const client of clients.splice(0)) client.clear(); vi.unstubAllGlobals(); });

function account(username: string, auth_source?: 'local' | 'ldap'): User {
  return { id: `id-${username}`, username, display_name: username, email: `${username}@fixture.invalid`, role: 'user', enabled: true, created_at: '2026-01-01T00:00:00+00:00', auth_source };
}

function session(user: User) {
  const entries = new Map([['session_token', 'synthetic-only'], ['user', JSON.stringify({ id: user.id, username: user.username, role: user.role })]]);
  vi.stubGlobal('localStorage', { getItem: (key: string) => entries.get(key) ?? null, setItem: (key: string, value: string) => entries.set(key, value), removeItem: (key: string) => entries.delete(key) });
  vi.stubGlobal('fetch', vi.fn());
  const client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: Infinity } } });
  clients.push(client);
  return client;
}

describe('sign-in source of an account', () => {
  it('names a directory account "Directory" and every other account "Local"', () => {
    expect(signInSourceLabel(account('alice', 'ldap'))).toBe('Directory');
    expect(signInSourceLabel(account('admin', 'local'))).toBe('Local');
    // A server from before the field existed sends none.
    expect(signInSourceLabel(account('old'))).toBe('Local');
    expect(signInSourceHint(account('alice', 'ldap'))).toContain('A local password cannot be set');
    expect(signInSourceHint(account('admin', 'local'))).not.toContain('directory');
  });

  it('shows the source of each account in the users table', () => {
    const client = session({ ...account('admin', 'local'), role: 'admin' });
    client.setQueryData(['admin-users'], [{ ...account('admin', 'local'), role: 'admin' }, account('alice', 'ldap')]);
    const html = renderToStaticMarkup(createElement(QueryClientProvider, { client }, createElement(MemoryRouter, null, createElement(AdminUsers))));
    expect(html).toContain('Sign-in</th>');
    const rows = html.split('<tr').filter(row => row.includes('@fixture.invalid'));
    expect(rows).toHaveLength(2);
    expect(rows.find(row => row.includes('>admin</td>'))).toContain('>Local</td>');
    expect(rows.find(row => row.includes('>alice</td>'))).toContain('>Directory</td>');
    expect(rows.find(row => row.includes('>alice</td>'))).not.toContain('>Local</td>');
  });
});

describe('account page', () => {
  function page(user: User) {
    const client = session(user);
    client.setQueryData(['me'], user);
    client.setQueryData(['credentials', user.id], []);
    return renderToStaticMarkup(createElement(QueryClientProvider, { client }, createElement(MemoryRouter, null, createElement(UserSettings))));
  }

  it('offers no password change to a directory account and says where to change it', () => {
    const html = page(account('alice', 'ldap'));
    expect(html).toContain('>Directory Password</h3>');
    expect(html).toContain('This account signs in with the directory password.');
    expect(html).not.toContain('New Password');
  });

  it('offers the password change to a local account', () => {
    const html = page(account('carol', 'local'));
    expect(html).toContain('New Password');
    expect(html).not.toContain('This account signs in with the directory password.');
  });
});

describe('changing the sign-in source of an account', () => {
  it('sends nothing about the source when it stays', () => {
    expect(signInSourceChange(account('alice', 'ldap'), 'ldap', '')).toEqual({ ok: true, change: {} });
    expect(signInSourceChange(account('carol', 'local'), 'local', 'ignored')).toEqual({ ok: true, change: {} });
    expect(signInSourceChange(account('old'), 'local', '')).toEqual({ ok: true, change: {} });
  });

  it('makes a local account a directory one without a password', () => {
    expect(signInSourceChange(account('carol', 'local'), 'ldap', 'typed-anyway')).toEqual({ ok: true, change: { auth_source: 'ldap' } });
  });

  it('makes a directory account local only with a new local password', () => {
    const missing = signInSourceChange(account('alice', 'ldap'), 'local', '');
    expect(missing.ok).toBe(false);
    expect(signInSourceChange(account('alice', 'ldap'), 'local', 'new-local')).toEqual({ ok: true, change: { auth_source: 'local', password: 'new-local' } });
  });

  it('offers the choice in the edit dialog, with the current source selected', () => {
    const render = (user: User) => {
      const client = session({ ...account('admin', 'local'), role: 'admin' });
      return renderToStaticMarkup(createElement(QueryClientProvider, { client }, createElement(EditUserModal, { user, onClose: () => {}, onUpdated: () => {} })));
    };
    const local = render(account('carol', 'local'));
    expect(local).toContain('>Sign-in</label>');
    expect(local).toMatch(/<option value="local" selected="">Local<\/option>/);
    expect(local).toContain('<option value="ldap">Directory</option>');
    expect(local).toContain('also while the directory is unreachable');
    const directory = render(account('alice', 'ldap'));
    expect(directory).toMatch(/<option value="ldap" selected="">Directory<\/option>/);
    expect(directory).toContain('directory password only');
    // The password field appears only once the administrator chooses Local.
    expect(directory).not.toContain('New local password');
  });
});
