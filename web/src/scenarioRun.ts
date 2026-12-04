import type { RunDetail } from './scenarioModel';
import { isRunActive } from './scenarioModel';

/** Слушает прогон через SSE. Возвращает функцию отписки. */
export function watchRun(id: string, onView: (view: RunDetail) => void, onStop: () => void) {
  const source = new EventSource('/api/runs/' + id + '/events');
  source.onmessage = (event) => {
    let view: RunDetail;
    try {
      view = JSON.parse(event.data) as RunDetail;
    } catch {
      return;
    }
    onView(view);
    if (!isRunActive(view.status)) {
      source.close();
      onStop();
    }
  };
  source.onerror = () => {
    source.close();
    onStop();
  };
  return () => source.close();
}
