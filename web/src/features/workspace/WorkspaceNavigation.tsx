import { useEffect, useState } from 'react';
import { api, ApiError, ConversationSummary } from '../runs/api';

export type Page<T> = { items: T[]; nextCursor: string | null };
type Folder = { id: string; name: string; parentId: string | null; version: number };
type FolderDetails = { folder: Folder; breadcrumbs: Folder[] };
type DeletePreview = { version: number; parentId: string | null; childFolderCount: number; conversationCount: number; confirmationToken: string };
export type WorkspaceScope = 'all' | 'root' | 'folder' | 'archive';

type Props = {
  epoch: string;
  scope: WorkspaceScope;
  folderId: string | null;
  archived: boolean;
  onNavigate: (scope: WorkspaceScope, id?: string) => void;
  onArchived: (archived: boolean) => void;
  admin: boolean;
  reloadKey: number;
  selected: ConversationSummary | null;
  onConversationChanged: (value: ConversationSummary | null) => void;
};

function queryFor(parent: string | null, cursor?: string) {
  const query = new URLSearchParams();
  if (parent) query.set('parentId', parent);
  if (cursor) query.set('cursor', cursor);
  return '/api/v1/folders?' + query;
}

function FolderDestination({ epoch, excluding, onChoose }: {
  epoch: string;
  excluding?: string;
  onChoose: (parent: string | null) => void;
}) {
  const [ancestors, setAncestors] = useState<Folder[]>([]);
  const [page, setPage] = useState<Page<Folder>>({ items: [], nextCursor: null });
  const [error, setError] = useState('');
  const [loading, setLoading] = useState(true);
  const parent = ancestors.at(-1)?.id ?? null;
  useEffect(() => {
    const controller = new AbortController();
    setLoading(true);
    setError('');
    void api<Page<Folder>>(queryFor(parent), epoch, { signal: controller.signal }).then((value) => {
      if (!controller.signal.aborted) setPage(value);
    }).catch((cause: Error) => {
      if (!controller.signal.aborted) setError(cause.message);
    }).finally(() => {
      if (!controller.signal.aborted) setLoading(false);
    });
    return () => controller.abort();
  }, [epoch, parent]);
  async function more() {
    if (!page.nextCursor) return;
    setLoading(true);
    try {
      const result = await api<Page<Folder>>(queryFor(parent, page.nextCursor), epoch);
      setPage({ items: [...page.items, ...result.items], nextCursor: result.nextCursor });
    } catch (cause) {
      setError((cause as Error).message);
    } finally {
      setLoading(false);
    }
  }
  return <div className="workspace-destination">
    <p>{['工作区根目录', ...ancestors.map((folder) => folder.name)].join(' / ')}</p>
    {error && <p role="alert">{error}</p>}
    {ancestors.length > 0 && <button type="button" disabled={loading} onClick={() => setAncestors((items) => items.slice(0, -1))}>上一级</button>}
    {!loading && page.items.filter((folder) => folder.id !== excluding).map((folder) =>
      <button type="button" key={folder.id} onClick={() => setAncestors((items) => [...items, folder])}>{folder.name} ›</button>)}
    {page.nextCursor && <button type="button" disabled={loading} onClick={() => void more()}>更多目标</button>}
    <button type="button" disabled={loading} onClick={() => onChoose(parent)}>移动到这里</button>
  </div>;
}

export function WorkspaceNavigation(props: Props) {
  const { epoch, scope, folderId, archived, admin, reloadKey, selected, onNavigate, onArchived, onConversationChanged } = props;
  const [folder, setFolder] = useState<FolderDetails | null>(null);
  const [page, setPage] = useState<Page<Folder>>({ items: [], nextCursor: null });
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const [moving, setMoving] = useState<'folder' | 'conversation' | null>(null);
  const [revision, setRevision] = useState(0);
  const parent = scope === 'folder' ? folderId : null;

  useEffect(() => {
    const controller = new AbortController();
    void Promise.all([
      api<Page<Folder>>(queryFor(parent), epoch, { signal: controller.signal }),
      parent ? api<FolderDetails>('/api/v1/folders/' + parent, epoch, { signal: controller.signal }) : Promise.resolve(null),
    ]).then(([items, detail]) => {
      if (controller.signal.aborted) return;
      setPage(items);
      setFolder(detail);
    }).catch((cause: Error) => {
      if (controller.signal.aborted) return;
      if (parent && cause instanceof ApiError && cause.status === 404) onNavigate('root');
      else setError(cause.message);
    });
    return () => controller.abort();
  }, [epoch, parent, reloadKey, revision, onNavigate]);

  async function act(work: () => Promise<void>) {
    setBusy(true);
    setError('');
    try { await work(); }
    catch (cause) { setError((cause as Error).message); }
    finally { setBusy(false); }
  }

  async function patchFolder(values: { name: string } | { parentId: string | null }) {
    if (!folder || folder.folder.id !== parent) return;
    await api('/api/v1/folders/' + folder.folder.id, epoch, {
      method: 'PATCH', body: JSON.stringify({ expectedVersion: folder.folder.version, ...values }),
    });
    setRevision((value) => value + 1);
  }

  async function patchConversation(values: { title: string } | { folderId: string | null } | { pinned: boolean } | { archived: boolean }) {
    if (!selected) return;
    const value = await api<ConversationSummary>('/api/v1/conversations/' + selected.id, epoch, {
      method: 'PATCH', body: JSON.stringify({ expectedVersion: selected.version, ...values }),
    });
    onConversationChanged(value);
  }

  const currentFolder = folder?.folder.id === parent ? folder.folder : null;
  return <section className="workspace-navigation" aria-label="工作区目录">
    <nav className="workspace-tabs">
      <button type="button" aria-pressed={scope === 'all'} onClick={() => onNavigate('all')}>全部对话</button>
      <button type="button" aria-pressed={scope === 'root' || scope === 'folder'} onClick={() => onNavigate('root')}>文件夹</button>
      <button type="button" aria-pressed={scope === 'archive'} onClick={() => onNavigate('archive')}>归档</button>
    </nav>
    {(scope === 'root' || scope === 'folder') && <>
      <nav className="workspace-breadcrumbs" aria-label="目录路径">
        <button type="button" onClick={() => onNavigate('root')}>根目录</button>
        {currentFolder && folder?.breadcrumbs.map((item) =>
          <button type="button" key={item.id} onClick={() => onNavigate('folder', item.id)}>{item.name}</button>)}
      </nav>
      {page.items.map((item) => <button type="button" className="conversation-item" key={item.id} onClick={() => onNavigate('folder', item.id)}>
        <span className="conversation-title">{item.name}</span><span aria-hidden="true">›</span>
      </button>)}
      {page.nextCursor && <button className="workspace-action" type="button" disabled={busy} onClick={() => void act(async () => {
        const result = await api<Page<Folder>>(queryFor(parent, page.nextCursor ?? undefined), epoch);
        setPage({ items: [...page.items, ...result.items.filter((item) => !page.items.some((entry) => entry.id === item.id))], nextCursor: result.nextCursor });
      })}>更多文件夹</button>}
      <label className="workspace-archive-filter"><input type="checkbox" checked={archived} onChange={(event) => onArchived(event.target.checked)} />显示本目录已归档对话</label>
      {admin && <div className="workspace-actions">
        <button type="button" disabled={busy} onClick={() => {
          const name = window.prompt('文件夹名称');
          if (!name?.trim()) return;
          void act(async () => {
            await api('/api/v1/folders', epoch, { method: 'POST', body: JSON.stringify({ name, parentId: parent }) });
            setRevision((value) => value + 1);
          });
        }}>新建文件夹</button>
        {currentFolder && <>
          <button type="button" disabled={busy} onClick={() => {
            const name = window.prompt('文件夹名称', currentFolder.name);
            if (name?.trim()) void act(() => patchFolder({ name }));
          }}>重命名</button>
          <button type="button" disabled={busy} onClick={() => setMoving('folder')}>移动文件夹</button>
          <button type="button" disabled={busy} onClick={() => void act(async () => {
            const path = '/api/v1/folders/' + currentFolder.id;
            const preview = await api<DeletePreview>(path + '/delete-preview', epoch);
            if (!window.confirm('删除「' + currentFolder.name + '」？直属 ' + preview.childFolderCount + ' 个文件夹和 ' + preview.conversationCount + ' 个对话将移至上一级。')) return;
            await api(path, epoch, { method: 'DELETE', body: JSON.stringify({ expectedVersion: preview.version, confirmationToken: preview.confirmationToken }) });
            onNavigate(preview.parentId ? 'folder' : 'root', preview.parentId ?? undefined);
          })}>删除文件夹</button>
        </>}
      </div>}
    </>}
    {selected && <details className="workspace-conversation-actions" key={selected.id}>
      <summary>管理当前对话</summary>
      <div className="workspace-actions">
        <button type="button" disabled={busy} onClick={() => {
          const title = window.prompt('对话标题', selected.title);
          if (title?.trim()) void act(() => patchConversation({ title }));
        }}>重命名对话</button>
        {admin && <>
          <button type="button" disabled={busy} onClick={() => setMoving('conversation')}>移动对话</button>
          <button type="button" disabled={busy} onClick={() => void act(() => patchConversation({ pinned: !selected.pinned }))}>{selected.pinned ? '取消置顶' : '置顶'}</button>
          <button type="button" disabled={busy || !!selected.activeRun} onClick={() => void act(() => patchConversation({ archived: !selected.archived }))}>{selected.archived ? '恢复对话' : '归档对话'}</button>
          <button type="button" disabled={busy || !!selected.activeRun} onClick={() => {
            if (!window.confirm('永久删除「' + selected.title + '」及其全部历史？')) return;
            void act(async () => {
              await api('/api/v1/conversations/' + selected.id, epoch, { method: 'DELETE', body: JSON.stringify({ expectedVersion: selected.version }) });
              onConversationChanged(null);
            });
          }}>删除对话</button>
        </>}
      </div>
    </details>}
    {moving && <div className="workspace-move" key={moving + ':' + parent + ':' + selected?.id}>
      <FolderDestination epoch={epoch} excluding={moving === 'folder' ? parent ?? undefined : undefined} onChoose={(id) => {
        if (busy) return;
        void act(async () => {
          if (moving === 'folder') await patchFolder({ parentId: id });
          else await patchConversation({ folderId: id });
          setMoving(null);
        });
      }} />
      <button type="button" disabled={busy} onClick={() => setMoving(null)}>取消移动</button>
    </div>}
    {error && <p role="alert" className="workspace-operation-error">{error}</p>}
  </section>;
}
