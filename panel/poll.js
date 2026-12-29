export function createPoller({ tick, intervalMs = 5000, doc = document, win = window } = {}) {
  let timer = null;
  let stopped = true;
  let inFlight = false;
  let again = false;

  async function run() {
    if (stopped) return;
    if (doc.visibilityState !== 'visible') { timer = null; return; }
    if (inFlight) { again = true; return; }
    inFlight = true;
    try {
      await tick();
    } catch {
    } finally {
      inFlight = false;
    }
    if (stopped) { again = false; return; }
    if (doc.visibilityState !== 'visible') { again = false; return; }
    if (again) { again = false; run(); return; }
    schedule();
  }

  function schedule() {
    clearTimeout(timer);
    timer = setTimeout(() => { timer = null; run(); }, intervalMs);
  }

  function onVisibility() {
    if (stopped) return;
    if (doc.visibilityState === 'visible') run();
    else { clearTimeout(timer); timer = null; }
  }

  return {
    start() {
      if (!stopped) return;
      stopped = false;
      win.addEventListener('visibilitychange', onVisibility);
      run();
    },
    stop() {
      stopped = true;
      again = false;
      clearTimeout(timer);
      timer = null;
      win.removeEventListener('visibilitychange', onVisibility);
    },
    get running() { return !stopped; },
  };
}
