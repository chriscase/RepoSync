import { afterEach, describe, expect, it, vi } from 'vitest';
import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { RecordedResolution } from './ConflictDetail';
import { decisionRequest, deletionNote, isDecided } from './conflictDecision';
import { api } from '../api';

afterEach(() => { vi.unstubAllGlobals(); });

describe('#73 the decision request', () => {
  it('sends the edited text only with a manual edit, and the version of the read with every decision', () => {
    expect(decisionRequest('custom', '', 'v1')).toEqual({ resolution: 'custom', content: '', version: 'v1' });
    expect(decisionRequest('custom', 'merged\n', 'v1')).toEqual({ resolution: 'custom', content: 'merged\n', version: 'v1' });
    expect(decisionRequest('accept_svn', 'left in the editor', 'v1')).toEqual({ resolution: 'accept_svn', version: 'v1' });
    expect(decisionRequest('accept_git', '', undefined)).toEqual({ resolution: 'accept_git', version: undefined });
  });

  it('posts an empty manual edit as an empty string, with the version it was decided on', async () => {
    const entries = new Map([['session_token', 'fixture-token']]);
    vi.stubGlobal('localStorage', { getItem: (key: string) => entries.get(key) ?? null, setItem: () => {}, removeItem: () => {} });
    const sent: unknown[] = [];
    vi.stubGlobal('fetch', async (...request: [string, RequestInit?]) => {
      sent.push(JSON.parse(String(request[1]?.body)));
      return new Response('{"ok":true}', { status: 200, headers: { 'content-type': 'application/json' } });
    });
    await api.resolveConflict('c1', 'custom', '', 'v1');
    await api.resolveConflict('c1', 'accept_svn', undefined, 'v1');
    expect(sent[0]).toEqual({ resolution: 'custom', merged_content: '', expected_version: 'v1' });
    expect(sent[1]).toEqual({ resolution: 'accept_svn', expected_version: 'v1' });
  });
});

describe('#73 a resolved conflict', () => {
  it('treats resolved and dismissed as decided, and every other status as open', () => {
    expect(['resolved', 'dismissed'].map(isDecided)).toEqual([true, true]);
    expect(['detected', 'deferred', 'queued', 'resolving', ''].map(isDecided)).toEqual([false, false, false, false, false]);
  });

  it('says the record changed neither repository, and shows the stored text when there is one', () => {
    const none = renderToStaticMarkup(createElement(RecordedResolution, { content: null }));
    expect(none).toContain('This is a record only. RepoSync did not write the resolution to SVN or Git.');
    expect(none).not.toContain('Recorded text');
    const text = renderToStaticMarkup(createElement(RecordedResolution, { content: 'a <b>\n' }));
    expect(text).toContain('Recorded text</summary>');
    expect(text).toContain('a &lt;b&gt;\n</pre>');
    expect(renderToStaticMarkup(createElement(RecordedResolution, { content: '' }))).toContain('Recorded text (empty file)</summary>');
  });
});

describe('#73 a decision the engine was asked to write', () => {
  it('says what happened to it by the server state, never more', () => {
    const render = (applyState?: string, applyDetail?: string) =>
      renderToStaticMarkup(createElement(RecordedResolution, { content: null, applyState, applyDetail }));
    expect(render('requested')).toContain('Not written yet. RepoSync writes it to SVN and Git when a sync cycle sees this same conflict.');
    expect(render('applying')).toContain('It is confirmed on a later sync cycle, after both are read back.');
    expect(render('applied', 'Read back from SVN r9 and Git abc.')).toContain('Written to SVN and Git, and read back from both. Read back from SVN r9 and Git abc.');
    expect(render('failed', 'SVN does not hold the decided content.')).toMatch(/<p role="alert"[^>]*>RepoSync did not get this onto both SVN and Git\. SVN does not hold the decided content\.<\/p>/);
    expect(render('superseded', 'The conflict changed.')).toMatch(/<p role="alert"[^>]*>Not applied\. The conflict changed\.<\/p>/);
    expect(render('unverified', 'The file was changed again.')).toContain('RepoSync finished its part; not verified. The file was changed again.');
    expect(render('something-new')).toContain('Apply state: something-new.');
    for (const state of ['requested', 'applying', 'failed', 'unverified', 'superseded', 'something-new', undefined]) {
      expect(render(state)).not.toContain('Written to SVN and Git');
    }
    expect(render()).toContain('This is a record only.');
  });
});

describe('#73 a decision on an edit against a delete', () => {
  const svnDeleted = { conflict_type: 'edit_delete', svn_content: null, git_content: 'kept\n', apply_available: true };
  const gitDeleted = { conflict_type: 'edit_delete', svn_content: 'kept\n', git_content: null, apply_available: true };
  it('says when the decision deletes the file on the other side', () => {
    expect(deletionNote(svnDeleted, 'accept_svn')).toBe('SVN deleted this file. This decision deletes it from Git as well.');
    expect(deletionNote(gitDeleted, 'accept_git')).toBe('Git deleted this file. This decision deletes it from SVN as well.');
  });
  it('says when the decision puts the file back', () => {
    expect(deletionNote(svnDeleted, 'accept_git')).toBe('SVN deleted this file. This decision puts it back in SVN with the chosen content.');
    expect(deletionNote(gitDeleted, 'custom')).toBe('Git deleted this file. This decision puts it back in Git with the chosen content.');
  });
  it('says nothing when RepoSync will not write the decision, or the conflict is another kind', () => {
    expect(deletionNote({ ...svnDeleted, apply_available: false }, 'accept_svn')).toBeNull();
    expect(deletionNote({ ...svnDeleted, conflict_type: 'content' }, 'accept_svn')).toBeNull();
    expect(deletionNote({ ...svnDeleted, git_content: null }, 'accept_svn')).toBeNull();
  });
});
