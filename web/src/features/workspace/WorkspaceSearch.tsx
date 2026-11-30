import { FormEvent, useEffect, useRef, useState } from 'react';
import { api, apiResponse, ApiError } from '../runs/api';
import type { Page, WorkspaceScope } from './WorkspaceNavigation';

export type SearchHit = {
  kind: 'title' | 'user' | 'assistant';
  conversationId: string;
  conversationTitle: string;
  turnId: string | null;
  runId: string | null;
  snippet: string;
  highlights: { start: number; end: number }[];
};

function highlightedSnippet(hit: SearchHit) {
  let offset = 0;
  return <>
    {hit.highlights.map(({ start, end }) => {
      const before = hit.snippet.slice(offset, start);
      offset = end;
      return <span key={start}>{before}<mark>{hit.snippet.slice(start, end)}</mark></span>;
    })}
    {hit.snippet.slice(offset)}
  </>;
}

export function WorkspaceSearch({ epoch, scope, folderId, initialArchived, onOpen, onClose }: {
  epoch: string;
  scope: WorkspaceScope;
  folderId: string | null;
  initialArchived: boolean;
  onOpen: (hit: SearchHit) => void;
  onClose: () => void;
}) {
  const [text, setText] = useState('');
  const [searchScope, setSearchScope] = useState<'all' | 'root' | 'folder'>(() => scope === 'folder' && folderId ? 'folder' : scope === 'root' ? 'root' : 'all');
  const [recursive, setRecursive] = useState(true);
  const [archived, setArchived] = useState(initialArchived);
  const [results, setResults] = useState<Page<SearchHit> | null>(null);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const request = useRef<AbortController | null>(null);
  const dialog = useRef<HTMLDialogElement>(null);
  const lastQuery = useRef('');

  useEffect(() => {
    const element = dialog.current;
    if (element && !element.open) element.showModal();
    return () => { request.current?.abort(); element?.close(); };
  }, []);

  async function search(cursor?: string) {
    const query = new URLSearchParams({ q: text.trim(), scope: searchScope, archived: String(archived) });
    if (searchScope === 'folder' && folderId) {
      query.set('folderId', folderId);
      query.set('recursive', String(recursive));
    }
    const filter = query.toString();
    if (cursor && filter !== lastQuery.current) return;
    if (cursor) query.set('cursor', cursor);
    request.current?.abort();
    const controller = new AbortController();
    request.current = controller;
    setBusy(true);
    setError('');
    if (!cursor) setResults(null);
    try {
      const page = await api<Page<SearchHit>>('/api/v1/search?' + query, epoch, { signal: controller.signal });
      if (controller.signal.aborted) return;
      lastQuery.current = filter;
      setResults((previous) => ({ ...page, items: cursor ? [...(previous?.items ?? []), ...page.items] : page.items }));
    } catch (cause) {
      if (controller.signal.aborted) return;
      if (cursor && cause instanceof ApiError && cause.code === 'INVALID_CURSOR') {
        setResults(null);
      }
      setError(cause instanceof Error ? cause.message : '搜索失败');
    } finally {
      if (!controller.signal.aborted) setBusy(false);
    }
  }

  function clearResults() {
    request.current?.abort();
    setBusy(false);
    setResults(null);
    setError('');
  }

  function submit(event: FormEvent) {
    event.preventDefault();
    if (text.trim()) void search();
  }

  const labels = { title: '标题', user: '用户消息', assistant: '助手回答' };
  return <dialog ref={dialog} className="workspace-search" aria-labelledby="workspace-search-title" onCancel={(event) => {
    event.preventDefault();
    onClose();
  }}>
    <header><h2 id="workspace-search-title">搜索对话</h2><button type="button" className="secondary-button" onClick={onClose}>关闭</button></header>
    <form onSubmit={submit}>
      <label className="search-text">关键词<input autoFocus value={text} maxLength={256} onChange={(event) => {
        setText(event.target.value); clearResults();
      }} /></label>
      <label>搜索范围<select value={searchScope} onChange={(event) => {
        setSearchScope(event.target.value as typeof searchScope); clearResults();
      }}>
        <option value="all">全工作区</option><option value="root">根目录</option>
        {folderId && <option value="folder">当前文件夹</option>}
      </select></label>
      {searchScope === 'folder' && <label><input type="checkbox" checked={recursive} onChange={(event) => { setRecursive(event.target.checked); clearResults(); }} />包含子文件夹</label>}
      <label><input type="checkbox" checked={archived} onChange={(event) => { setArchived(event.target.checked); clearResults(); }} />搜索已归档对话</label>
      <button className="primary-button" type="submit" disabled={!text.trim() || busy}>搜索</button>
    </form>
    {error && <p role="alert">{error}</p>}
    {busy && <p role="status">正在搜索…</p>}
    {results && !results.items.length && <p role="status">没有匹配的内容。</p>}
    {results && <ul className="search-results">
      {results.items.map((hit) => <li key={hit.runId ?? hit.turnId ?? hit.conversationId}>
        <button type="button" onClick={() => onOpen(hit)}>
          <strong>{hit.conversationTitle}</strong>
          <span className="search-kind">{labels[hit.kind]}</span>
          <span className="search-snippet">{highlightedSnippet(hit)}</span>
        </button>
      </li>)}
    </ul>}
    {results?.nextCursor && <button type="button" className="secondary-button" disabled={busy} onClick={() => void search(results.nextCursor ?? undefined)}>查看更多结果</button>}
  </dialog>;
}

export async function downloadMarkdown(conversationId: string, epoch: string) {
  const response = await apiResponse('/api/v1/conversations/' + conversationId + '/export', epoch);
  const encoded = response.headers.get('Content-Disposition')?.match(/filename\*=UTF-8''([^;]+)/i)?.[1];
  const anchor = document.createElement('a');
  const url = URL.createObjectURL(await response.blob());
  anchor.href = url;
  anchor.download = encoded ? decodeURIComponent(encoded) : 'conversation-' + conversationId + '.md';
  document.body.append(anchor);
  anchor.click();
  anchor.remove();
  window.setTimeout(() => URL.revokeObjectURL(url), 1000);
}
