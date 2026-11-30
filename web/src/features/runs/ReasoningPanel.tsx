import { useEffect, useId, useRef, useState } from 'react';
import { api, isTerminal, RunSnapshot } from './api';
import { ChatMarkdown } from '../rendering/ChatMarkdown';
import { CopyText } from '../rendering/CopyText';

export type ReasoningDisclosure = 'open' | 'closed';

export function ReasoningPanel({ run, epoch, disclosure, onToggle, observing }: {
  run: RunSnapshot;
  epoch: string;
  disclosure?: ReasoningDisclosure;
  onToggle: (value: ReasoningDisclosure) => void;
  observing: boolean;
}) {
  const regionId = useId();
  const [loaded, setLoaded] = useState<{ revision: number; text: string }>();
  const [error, setError] = useState(false);
  const [attempt, setAttempt] = useState(0);
  const wasGenerating = useRef(false);
  const reasoning = run.reasoning;
  const terminal = isTerminal(run.state);
  const answerStarted = run.answerStartedAt === undefined ? !!run.text.trim() : run.answerStartedAt !== null;
  const autoOpen = !!reasoning && !answerStarted && (!terminal || (observing && wasGenerating.current));
  const open = disclosure === undefined ? autoOpen : disclosure === 'open';
  const text = reasoning?.text ?? (loaded?.revision === run.revision ? loaded?.text : undefined);
  const hasReasoning = !!reasoning;

  useEffect(() => {
    if (hasReasoning && !terminal) wasGenerating.current = true;
  }, [hasReasoning, terminal]);

  useEffect(() => {
    if (!hasReasoning || !open || text !== undefined) return;
    const controller = new AbortController();
    setError(false);
    void api<RunSnapshot>(`/api/v1/runs/${run.runId}`, epoch, { signal: controller.signal })
      .then((snapshot) => {
        if (controller.signal.aborted) return;
        if (snapshot.runId === run.runId && snapshot.reasoning?.text !== undefined) {
          setLoaded({ revision: snapshot.revision, text: snapshot.reasoning.text });
        } else {
          setError(true);
        }
      }).catch(() => { if (!controller.signal.aborted) setError(true); });
    return () => controller.abort();
  }, [attempt, epoch, hasReasoning, open, run.revision, run.runId, text]);

  if (!reasoning) return null;
  const seconds = reasoning.endedAt == null ? null : (reasoning.endedAt - reasoning.startedAt) / 1000;
  const label = reasoning.kind === 'summary' ? '思考摘要'
    : !terminal && !answerStarted && seconds === null ? '正在思考' : '思考过程';
  return (
    <section className="reasoning-panel">
      <button type="button" className="reasoning-toggle" aria-expanded={open} aria-controls={regionId}
        onClick={() => onToggle(open ? 'closed' : 'open')}>
        <span aria-hidden="true">{open ? '▾' : '▸'}</span>
        <span>{label}</span>
        {seconds !== null && seconds >= 0 && <span className="reasoning-duration">{seconds.toFixed(1)} 秒</span>}
      </button>
      <div id={regionId} hidden={!open} className="reasoning-content">
        {open && <>
          {text !== undefined ? <ChatMarkdown messageId={epoch + '/reasoning/' + run.runId} role="reasoning"
            source={text} streaming={!terminal && reasoning.endedAt == null} />
            : error ? <button type="button" className="text-button" onClick={() => setAttempt((value) => value + 1)}>重新加载思考</button>
              : <span role="status">正在加载思考…</span>}
          {reasoning.truncated && <p className="run-note">思考内容已达到显示上限。</p>}
          {terminal && text && <CopyText text={text} label="复制思考" />}
        </>}
      </div>
    </section>
  );
}
