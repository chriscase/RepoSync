import { useEffect, useId, useState } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { Tag } from 'lucide-react';
import { api, type RepoTagSync } from '../api';
import { nextTagSyncForm, tagReasonText, tagsNeedingAttention, tagSyncForm, type TagSyncForm } from '../tagSync';
import { useViewMutation as useMutation } from '../useViewMutation';

/**
 * Git→SVN tag sync for one pair (#416): off by default; an administrator
 * turns it on and may set the SVN tags path. Tags held with a reason are
 * listed. SVN tags are never sent to Git.
 */
export default function TagSyncPanel({ repoId, isAdmin }: { repoId: string; isAdmin: boolean }) {
  const queryClient = useQueryClient();
  const fieldId = useId();
  const query = useQuery<RepoTagSync>({
    queryKey: ['repo-tags', repoId],
    queryFn: () => api.getRepoTags(repoId),
    refetchInterval: 30_000,
  });
  // Filled from the settings when they are first read for this pair and
  // after a save; a periodic refresh never overwrites what is being edited.
  const [form, setForm] = useState<TagSyncForm | null>(null);
  useEffect(() => {
    setForm(current => nextTagSyncForm(current, repoId, query.data));
  }, [repoId, query.data]);
  const shown = nextTagSyncForm(form, repoId, query.data);
  const enabled = shown?.enabled ?? false;
  const path = shown?.path ?? '';
  const edit = (change: Partial<Pick<TagSyncForm, 'enabled' | 'path'>>) => {
    if (shown) setForm({ ...shown, ...change });
  };
  const save = useMutation({
    mutationFn: () => api.updateRepoTags(repoId, { sync_tags: enabled, svn_tags_path: path.trim() || null }),
    onSuccess: (data: RepoTagSync) => {
      queryClient.setQueryData(['repo-tags', repoId], data);
      setForm(tagSyncForm(repoId, data));
    },
  });
  const data = query.data;
  const attention = data ? tagsNeedingAttention(data.tags) : [];
  const created = data ? data.tags.filter(tag => tag.state === 'created').length : 0;

  return (
    <section className="rs-sec bg-gray-800/60 border border-gray-700 rounded-lg p-5" aria-labelledby={`${fieldId}-heading`} data-testid="tag-sync">
      <div className="flex items-center gap-2 mb-3">
        <Tag className="w-5 h-5 text-amber-400" aria-hidden="true" />
        <h2 id={`${fieldId}-heading`} className="rs-heading text-lg font-semibold text-gray-100">Git tags to SVN</h2>
      </div>
      {query.isError && <p className="text-sm text-red-300">Tag sync settings could not be read.</p>}
      {data && (
        <div className="space-y-3 text-sm text-gray-300">
          <p>
            {data.sync_tags ? 'On' : 'Off'}
            {data.effective_svn_tags_path
              ? <> &middot; SVN tags path <code className="font-mono text-gray-100">{data.effective_svn_tags_path}</code></>
              : data.svn_tags_path_problem && <> &middot; {data.svn_tags_path_problem}</>}
            {data.sync_tags && <> &middot; {created} tag{created === 1 ? '' : 's'} in SVN, {data.held_count} held</>}
          </p>
          <p className="text-xs text-gray-400">
            When on, a Git tag on a synced commit becomes an SVN copy of the branch at that commit&apos;s revision; moving or
            deleting the tag in Git moves or deletes the copy RepoSync made. SVN tags are not sent to Git.
          </p>
          {isAdmin && (
            <form
              className="flex flex-wrap items-end gap-3"
              onSubmit={event => { event.preventDefault(); save.mutate(); }}
            >
              <label className="flex items-center gap-2" htmlFor={`${fieldId}-on`}>
                <input id={`${fieldId}-on`} type="checkbox" checked={enabled} onChange={event => edit({ enabled: event.target.checked })} />
                Sync Git tags to SVN
              </label>
              <div>
                <label className="block text-xs text-gray-400 mb-1" htmlFor={`${fieldId}-path`}>SVN tags path (empty: derived)</label>
                <input
                  id={`${fieldId}-path`}
                  className="bg-gray-700 border border-gray-600 rounded-md px-3 py-1.5 text-sm text-gray-100 font-mono"
                  value={path}
                  placeholder={data.effective_svn_tags_path ?? 'tags'}
                  onChange={event => edit({ path: event.target.value })}
                />
              </div>
              <button type="submit" className="rs-btn rs-btn--primary px-3 py-1.5 rounded-md bg-blue-600 hover:bg-blue-700 rs-text-on-accent text-sm disabled:opacity-50" disabled={save.isPending}>
                Save tag settings
              </button>
              {save.isError && <p role="alert" className="w-full text-sm text-red-300">{String((save.error as Error).message)}</p>}
            </form>
          )}
          {attention.length > 0 && (
            <ul className="divide-y divide-gray-700" aria-label="Held and waiting tags">
              {attention.map(tag => (
                <li key={tag.name} className="py-1.5">
                  <span className="font-mono text-gray-100">{tag.name}</span>{' '}
                  <span className={tag.state === 'held' ? 'text-amber-300' : 'text-gray-400'}>{tag.state}</span>{' '}
                  <span className="text-gray-400">{tagReasonText(tag.reason)}</span>
                </li>
              ))}
            </ul>
          )}
        </div>
      )}
    </section>
  );
}
