import { useEffect, useRef, useState } from 'react';
import { AssistantSummary, ModelRoute } from '../runs/api';

export function AssistantModelPicker({ assistant, models, disabled, allowClear, onChange }: {
  assistant: AssistantSummary;
  models: ModelRoute[];
  disabled: boolean;
  allowClear: boolean;
  onChange: (modelId: string | null) => Promise<void>;
}) {
  const [query, setQuery] = useState('');
  const dialog = useRef<HTMLDialogElement>(null);
  const selected = models.find((model) => model.id === assistant.modelId);
  const text = query.trim().toLocaleLowerCase();
  const groups = new Map<string, ModelRoute[]>();
  for (const model of models) {
    if (!(model.displayName + ' ' + model.providerName).toLocaleLowerCase().includes(text)) continue;
    const group = groups.get(model.providerName) ?? [];
    group.push(model);
    groups.set(model.providerName, group);
  }

  useEffect(() => {
    const element = dialog.current;
    return () => element?.close();
  }, []);

  function choose(modelId: string | null) {
    dialog.current?.close();
    if (modelId !== assistant.modelId) void onChange(modelId);
  }

  return <div className="assistant-model-picker">
    <button className="secondary-button assistant-model-trigger" type="button" aria-label="选择模型" aria-haspopup="dialog"
      disabled={disabled} onClick={() => { setQuery(''); dialog.current?.showModal(); }}>
      {assistant.name} · {selected ? selected.displayName : assistant.modelId ? '模型当前不可用' : '选择模型'}
    </button>
    <dialog ref={dialog} className="workspace-search assistant-model-dialog" aria-labelledby="assistant-model-title">
      <header><h2 id="assistant-model-title">{assistant.name}的模型</h2>
        <button type="button" className="secondary-button" onClick={() => dialog.current?.close()}>关闭</button></header>
      <p>新选择用于此助手下会话的后续生成。</p>
      <label>搜索模型<input autoFocus type="search" value={query} onChange={(event) => setQuery(event.target.value)} /></label>
      <div className="assistant-model-options">
        {Array.from(groups, ([provider, options]) => <section key={provider} aria-label={provider}>
          <h3>{provider}</h3>
          {options.map((model) => <button key={model.id} type="button" className="conversation-item"
            aria-pressed={model.id === assistant.modelId} onClick={() => choose(model.id)}>
            <span className="conversation-title">{model.displayName}</span>
            <span className="assistant-default-mark">{model.connectionKind === 'remote' ? '远程' : '本地'}</span>
          </button>)}
        </section>)}
        {!groups.size && <p>没有匹配的模型。</p>}
      </div>
      {allowClear && assistant.modelId && <button className="secondary-button" type="button" onClick={() => choose(null)}>清空模型</button>}
    </dialog>
  </div>;
}
