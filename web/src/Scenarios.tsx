import { useEffect, useState } from 'react';
import { AlertTriangle, FilePlus2, Plus, Sparkles, Upload, Workflow } from 'lucide-react';
import { api, message } from './api';
import { Empty, Modal, Notice } from './components';
import { defaultLimits, nextRunLabel, readScenarioGraph, runLabel, stepsLabel, type Graph, type Scenario, type ScenarioSummary, type ScenarioTemplate } from './scenarioModel';

export function ScenarioList({ open }: { open: (id: string) => void }) {
  const [rows, setRows] = useState<ScenarioSummary[]>([]);
  const [templates, setTemplates] = useState<ScenarioTemplate[]>([]);
  const [templateOpen, setTemplateOpen] = useState(false);
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  useEffect(() => {
    let active = true;
    void (async () => {
      try {
        const [list, presets] = await Promise.all([
          api<ScenarioSummary[]>('/scenarios'),
          api<ScenarioTemplate[]>('/scenarios/templates').catch(() => [] as ScenarioTemplate[]),
        ]);
        if (!active) return;
        setRows(list);
        setTemplates(presets);
      } catch (failure) {
        if (active) setError(message(failure));
      } finally {
        if (active) setLoading(false);
      }
    })();
    return () => {
      active = false;
    };
  }, []);

  async function create(file?: File, preset?: { name: string; graph: Graph }) {
    setBusy(true);
    setError('');
    setTemplateOpen(false);
    try {
      const imported = file ? await readScenarioGraph(file) : undefined;
      const name = preset?.name || imported?.name || file?.name.replace(/\.json$/i,'') || 'Новый сценарий';
      const scenario = await api<Scenario>('/scenarios', 'POST', {
        name: [...name].slice(0,120).join(''),
        graph: preset?.graph ?? imported?.graph ?? { nodes: [], edges: [], limits: defaultLimits },
      });
      open(scenario.id);
    } catch (failure) {
      setError(message(failure));
    } finally {
      setBusy(false);
    }
  }

  const failed = rows.filter((row) => row.lastRun?.status === 'error');

  return (
    <>
      <header className="page-head">
        <div>
          <h1>Сценарии</h1>
          <p>Цепочки шагов для повторяющихся задач: соберите один раз и запускайте когда нужно.</p>
        </div>
        <div className="row wrap">
          <label className="button file-button"><Upload size={17}/>Импорт JSON
            <input type="file" accept=".json,application/json" aria-label="Импорт JSON" disabled={busy || loading}
              onChange={(event) => {
                const file = event.target.files?.[0];
                event.target.value = '';
                if (file) void create(file);
              }}/>
          </label>
          <button className="button primary" disabled={busy || loading}
            onClick={() => templates.length ? setTemplateOpen(true) : void create()}>
            <Plus size={17} />Новый сценарий
          </button>
        </div>
      </header>
      <Notice error={error} busy={busy} />
      {failed.length > 0 && (
        <div className="scenario-alert" role="alert">
          <AlertTriangle size={18} />
          <div>
            <strong>Не удался последний прогон</strong>
            <ul>
              {failed.map((row) => (
                <li key={row.id}>
                  <button type="button" className="link" onClick={() => open(row.id)}>{row.name}</button>
                  {row.lastRun?.error ? ' — ' + row.lastRun.error : ''}
                </li>
              ))}
            </ul>
          </div>
        </div>
      )}
      {loading ? (
        <p className="muted">Загружаем сценарии…</p>
      ) : rows.length ? (
        <div className="scenario-grid">
          {rows.map((row) => (
            <button key={row.id} className={'scenario-card' + (row.lastRun?.status === 'error' ? ' failed' : '')} onClick={() => open(row.id)}>
              <div className="section-title">
                <span className="section-icon"><Workflow size={20} /></span>
                <div>
                  <strong>{row.name}</strong>
                  <small>{stepsLabel(row.nodes)} · изменён {new Date(row.updated).toLocaleString('ru-RU')}</small>
                </div>
              </div>
              <div className="scenario-card-foot">
                <span className="scenario-card-schedule">
                  {row.nextRun ? 'Следующий запуск · ' + nextRunLabel(row.nextRun) : row.enabled ? 'Автозапуск ждёт расписание' : 'Автозапуск выключен'}
                  {row.schedule && <small>Расписание · {row.schedule}</small>}
                </span>
                {row.lastRun && (
                  <span className={'tag ' + (row.lastRun.status === 'done' ? 'mint' : row.lastRun.status === 'error' ? 'danger' : '')}>
                    {runLabel(row.lastRun.status)}
                  </span>
                )}
              </div>
            </button>
          ))}
        </div>
      ) : (
        <Empty>Сценариев пока нет.</Empty>
      )}
      {templateOpen && (
        <Modal title="Новый сценарий" close={() => setTemplateOpen(false)}>
          <div className="stack">
            <button type="button" className="palette-item" disabled={busy} onClick={() => void create()}>
              <span className="palette-icon"><FilePlus2 size={17} /></span>
              <span>
                <strong>Пустой сценарий</strong>
                <small>Начать с чистого холста и добавить нужные шаги вручную.</small>
              </span>
            </button>
            <section className="palette-group">
              <h3>Готовые шаблоны</h3>
              <div className="palette-items">
                {templates.map((template) => (
                  <button key={template.id} type="button" className="palette-item" disabled={busy}
                    onClick={() => void create(undefined, { name: template.name, graph: template.graph })}>
                    <span className="palette-icon"><Sparkles size={17} /></span>
                    <span>
                      <strong>{template.name}</strong>
                      <small>{template.description} · {stepsLabel(template.graph.nodes.length)}</small>
                    </span>
                  </button>
                ))}
              </div>
            </section>
          </div>
        </Modal>
      )}
    </>
  );
}
