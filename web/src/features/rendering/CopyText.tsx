import { useState } from 'react';

export function CopyText({ text, label = '复制消息' }: { text: string; label?: string }) {
  const [feedback, setFeedback] = useState<{ text: string; status: string }>();

  async function copy() {
    try {
      await navigator.clipboard.writeText(text);
      setFeedback({ text, status: '已复制' });
    } catch {
      setFeedback({ text, status: '复制失败，请选中文本后手动复制' });
    }
  }

  return <>
    <button type="button" className="text-button" onClick={() => void copy()}>{label}</button>
    {feedback?.text === text && <span role="status" className="copy-feedback">{feedback.status}</span>}
  </>;
}
