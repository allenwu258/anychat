import { useEffect, useRef, useState } from 'react';
import { api, apiResponse, saveDownload } from '../runs/api';

const countLabels = {
  providers: 'Provider', models: '模型', assistantPresets: '助手预设', assistants: '助手', migratedFolders: '升级的文件夹', migratedRootConversations: '迁入默认助手的会话',
  conversations: '对话', drafts: '草稿', turns: '轮次', runs: '回答版本', runContextItems: '上下文引用',
};
const maxBackupBytes = 128 * 1024 * 1024;

type RestorePreview = {
  restoreId: string;
  formatVersion: number;
  counts: Record<keyof typeof countLabels, number>;
  workspaceDataVersion: number;
  expiresAt: number;
};

export type RestoreResult = {
  epoch: string;
  dataVersion: number;
  counts: RestorePreview['counts'];
};

export function WorkspaceBackup({ epoch, onClose, onRestored }: {
  epoch: string;
  onClose: () => void;
  onRestored: (result: RestoreResult) => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [file, setFile] = useState<File | null>(null);
  const [preview, setPreview] = useState<RestorePreview | null>(null);
  const [confirmed, setConfirmed] = useState(false);
  const [busy, setBusy] = useState<'download' | 'preview' | 'restore' | null>(null);
  const [error, setError] = useState('');

  useEffect(() => {
    const element = dialog.current;
    if (element && !element.open) element.showModal();
    return () => element?.close();
  }, []);

  async function download() {
    setError('');
    setBusy('download');
    try {
      await saveDownload(await apiResponse('/api/v1/backup', epoch), 'anychat-workspace-v3.json');
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : '无法下载工作区备份。');
    } finally {
      setBusy(null);
    }
  }

  async function checkFile() {
    if (!file) return;
    setPreview(null);
    setConfirmed(false);
    setError('');
    if (file.size > maxBackupBytes) {
      setError('备份文件超过 128 MiB。');
      return;
    }
    setBusy('preview');
    try {
      setPreview(await api<RestorePreview>('/api/v1/restore/preview', epoch, {
        method: 'POST',
        body: file,
      }));
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : '无法读取备份预览。');
    } finally {
      setBusy(null);
    }
  }

  async function restore() {
    if (!preview || !confirmed) return;
    setError('');
    setBusy('restore');
    try {
      const result = await api<RestoreResult>('/api/v1/restore/commit', epoch, {
        method: 'POST',
        body: JSON.stringify({
          restoreId: preview.restoreId,
          expectedWorkspaceDataVersion: preview.workspaceDataVersion,
        }),
      });
      onRestored(result);
    } catch (cause) {
      setPreview(null);
      setConfirmed(false);
      setError(cause instanceof Error ? cause.message : '无法完成覆盖恢复，请重新连接以确认结果。');
    } finally {
      setBusy(null);
    }
  }

  return (
    <dialog ref={dialog} className="workspace-backup" aria-labelledby="backup-title"
      onCancel={(event) => {
        event.preventDefault();
        if (!busy) onClose();
      }}>
      <header>
        <h2 id="backup-title">备份与恢复</h2>
        <button type="button" className="secondary-button" disabled={busy !== null} onClick={onClose}>关闭</button>
      </header>
      {error && <p role="alert" className="provider-alert error">{error}</p>}
      <section aria-labelledby="backup-download-title">
        <h3 id="backup-download-title">导出工作区</h3>
        <p>下载 JSON 备份，最高 128 MiB。备份排除 API Key 和访问授权。</p>
        <button type="button" className="secondary-button" disabled={busy !== null} onClick={() => void download()}>
          {busy === 'download' ? '正在生成备份…' : '下载 JSON 备份'}
        </button>
      </section>
      <section aria-labelledby="backup-restore-title">
        <h3 id="backup-restore-title">从备份恢复</h3>
        <label className="backup-file">
          <span>备份文件</span>
          <input type="file" accept=".json,application/json" disabled={busy !== null} onChange={(event) => {
            setFile(event.target.files?.[0] ?? null);
            setPreview(null);
            setConfirmed(false);
            setError('');
          }} />
        </label>
        <button type="button" className="secondary-button" disabled={!file || busy !== null} onClick={() => void checkFile()}>
          {busy === 'preview' ? '正在验证备份…' : '预览恢复'}
        </button>
        {preview && <div className="backup-preview">
          <p>格式 v{preview.formatVersion} · 预览有效至 {new Date(preview.expiresAt).toLocaleTimeString()}</p>
          <dl>
            {(Object.keys(countLabels) as (keyof typeof countLabels)[]).map((key) => (
              <div key={key}><dt>{countLabels[key]}</dt><dd>{preview.counts[key].toLocaleString()}</dd></div>
            ))}
          </dl>
          <p>覆盖会替换当前工作区的目录、对话、全部回答版本、草稿、预设和 Provider 配置。恢复后需重新授权并配置所需的 API Key。</p>
          <label className="backup-confirm">
            <input type="checkbox" checked={confirmed} disabled={busy !== null}
              onChange={(event) => setConfirmed(event.target.checked)} />
            确认覆盖当前工作区
          </label>
          <button type="button" className="primary-button backup-restore" disabled={!confirmed || busy !== null} onClick={() => void restore()}>
            {busy === 'restore' ? '正在恢复…' : '覆盖并恢复'}
          </button>
        </div>}
      </section>
    </dialog>
  );
}
