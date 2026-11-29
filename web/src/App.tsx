function App() {
  return (
    <main className="shell">
      <section className="hero" aria-labelledby="app-title">
        <p className="eyebrow">LOCAL-FIRST AI WORKSPACE</p>
        <h1 id="app-title">AnyChat</h1>
        <p className="intro">
          React 前端工程已就绪。后续阶段将在共享 Runtime 上接入会话、Provider 和流式任务。
        </p>
        <div className="status" role="status">
          <span className="status-dot" aria-hidden="true" />
          DEV-01 工程骨架运行中
        </div>
      </section>
    </main>
  );
}

export default App;
