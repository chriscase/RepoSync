import { afterEach, describe, expect, it, vi } from 'vitest';
import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { MemoryRouter } from 'react-router-dom';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import AdminUsers from './AdminUsers';
import UserSettings from './UserSettings';
import type { User } from '../api';
import { signInSourceHint, signInSourceLabel } from '../utils/auth';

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
    expect(html).toContain('This account signs in with the directory password.');
    expect(html).not.toContain('New Password');
  });

  it('offers the password change to a local account', () => {
    const html = page(account('carol', 'local'));
    expect(html).toContain('New Password');
    expect(html).not.toContain('This account signs in with the directory password.');
  });
});
