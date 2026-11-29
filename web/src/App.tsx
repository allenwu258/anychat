import { useEffect, useState } from 'react';

type RuntimeMeta = {
  runtimeMode: 'desktop' | 'service';
  accessScope: 'local_admin' | 'lan_chat';
  workspaceId: string;
  epoch: string;
};

type BootstrapResponse = {
  sessionToken: string;
};

type SessionState =
  | { status: 'starting' }
  | { status: 'ready'; meta: RuntimeMeta }
  | { status: 'needs-ticket' }
  | { status: 'error'; message: string };

const sessionTokenKey = 'anychat.sessionToken';

function App() {
  const [session, setSession] = useState<SessionState>({ status: 'starting' });

  useEffect(() => {
    const controller = new AbortController();

    async function initialize() {
      try {
        const fragment = new URLSearchParams(window.location.hash.slice(1));
        const ticket = fragment.get('ticket');
        if (ticket) {
          window.history.replaceState(null, '', `${window.location.pathname}${window.location.search}`);
          const response = await fetch('/api/v1/bootstrap', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ ticket }),
            signal: controller.signal,
          });
          if (!response.ok) {
            throw new Error('启动票据已使用、过期或与当前地址不匹配，请重新配对。');
          }
          const bootstrap = (await response.json()) as BootstrapResponse;
          window.sessionStorage.setItem(sessionTokenKey, bootstrap.sessionToken);
        }

        const token = window.sessionStorage.getItem(sessionTokenKey);
        if (!token) {
          setSession({ status: 'needs-ticket' });
          return;
        }

        const response = await fetch('/api/v1/meta', {
          headers: { Authorization: `Bearer ${token}` },
          signal: controller.signal,
        });
        if (response.status === 401) {
          window.sessionStorage.removeItem(sessionTokenKey);
          setSession({ status: 'needs-ticket' });
          return;
        }
        if (!response.ok) {
          throw new Error('无法读取本地运行时状态。');
        }
        const meta = (await response.json()) as RuntimeMeta;
        setSession({ status: 'ready', meta });
      } catch (error) {
        if (controller.signal.aborted) return;
        setSession({
          status: 'error',
          message: error instanceof Error ? error.message : '启动授权失败。',
        });
      }
    }

    void initialize();
    return () => controller.abort();
  }, []);

  const statusText =
    session.status === 'starting'
      ? '正在连接本地运行时…'
      : session.status === 'ready'
        ? `${session.meta.runtimeMode} · ${session.meta.accessScope}`
        : session.status === 'needs-ticket'
          ? '等待启动器配对授权'
          : session.message;

  return (
    <main className="shell">
      <section className="hero" aria-labelledby="app-title">
        <p className="eyebrow">LOCAL-FIRST AI WORKSPACE</p>
        <h1 id="app-title">AnyChat</h1>
        <p className="intro">
          本地 Runtime 已启动。桌面与服务入口通过限时票据授权，并共享同一工作区。
        </p>
        <div className={`status status-${session.status}`} role="status" aria-live="polite">
          <span className="status-dot" aria-hidden="true" />
          {statusText}
        </div>
        {session.status === 'ready' && (
          <p className="workspace-id">工作区 {session.meta.workspaceId}</p>
        )}
      </section>
    </main>
  );
}

export default App;
