import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { ArrowDown, ArrowRight, RefreshCw } from 'lucide-react';
import { api, message } from './api';
import { Empty, Notice } from './components';
import { portLabel, runLabel, stepLabel, triggerLabel, type RunSummary } from './scenarioModel';

const PAGE_SIZE = 20;
type HistoryRun = RunSummary & { scenarioName: string; dry?: boolean };
type HistoryStep = {
  seq:number; nodeId:string; kind?:string; title?:string; status:string;
  started:string; finished?:string; error?:string; port?:string; portLabel?:string;
  programId?:number; programName?:string; programKind?:string;
};
type Iteration = { key:number; name:string; program?:string; steps:HistoryStep[] };
type StepDetail = { node?:unknown; input?:unknown; output?:Record<string,unknown> };

function groupSteps(steps: HistoryStep[]): Iteration[] {
  const groups: Iteration[] = [];
  let previousProgram: string | undefined;
  for (const step of steps) {
    const program = step.programId ? step.programKind + '/' + step.programId : undefined;
    const startsIteration = step.kind === 'program_each';
    if (!groups.length || startsIteration || (program && program !== previousProgram)) {
      const loaded = program && (!startsIteration || step.status === 'done') ? program : undefined;
      groups.push({
        key:step.seq,
        name:loaded ? step.programName || loaded : startsIteration ? 'Загрузка программы' : 'Общие шаги',
        program:loaded,
        steps:[],
      });
    }
    groups.at(-1)!.steps.push(step);
    previousProgram = program;
  }
  return groups;
}

function useData<T>(path: string, refresh = 0) {
  const [data,setData] = useState<T>();
  const [error,setError] = useState('');
  useEffect(() => {
    let current = true;
    setError('');
    void api<T>(path).then(value => { if (current) setData(value); })
      .catch(failure => { if (current) setError(message(failure)); });
    return () => { current = false; };
  }, [path,refresh]);
  return {data,error};
}

export function ScenarioHistory({ openId, select, openScenario }: {
  openId?:string; select:(id?:string) => void; openScenario:(scenario:string, run:string) => void;
}) {
  const [page,setPage] = useState(0);
  const [refresh,setRefresh] = useState(0);
  const {data:list,error} = useData<HistoryRun[]>('/runs?limit=' + (PAGE_SIZE + 1) + '&offset=' + page * PAGE_SIZE,refresh);
  const rows = list?.slice(0,PAGE_SIZE) ?? [];
  return <section className="scenario-history">
    <header className="page-head row between wrap">
      <h1>История сценариев</h1>
      <button className="button compact" type="button" onClick={() => setRefresh(value => value + 1)}><RefreshCw size={15}/>Обновить</button>
    </header>
    <Notice busy={!list && !error} error={error}/>
    {openId && list && !rows.some(run => run.id === openId) &&
      <div className="panel"><div className="row between"><strong>Выбранный запуск</strong>
        <button type="button" className="button compact" onClick={() => select(undefined)}>Свернуть</button></div>
        <RunHistory key={openId + ':' + refresh} id={openId}/>
      </div>}
    {list && !rows.length && !openId && <Empty>Запусков пока нет.</Empty>}
    {rows.map(run => <article key={run.id} className="panel scenario-history-run">
      <button type="button" className="scenario-history-toggle" aria-expanded={openId === run.id}
        onClick={() => select(openId === run.id ? undefined : run.id)}>
        {openId === run.id ? <ArrowDown size={16}/> : <ArrowRight size={16}/>}
        <span className="scenario-history-name"><strong>{run.scenarioName}</strong>
          <small>{new Date(run.started).toLocaleString('ru-RU')} · {triggerLabel(run.trigger)}{run.dry ? ' · холостой' : ''}</small>
        </span>
        <span className={'tag ' + (run.status === 'done' ? 'mint' : run.status === 'error' ? 'sand' : '')}>{runLabel(run.status)}</span>
      </button>
      {openId === run.id && <>
        <Notice error={run.error ?? ''}/>
        <button type="button" className="button compact" onClick={() => openScenario(run.scenarioId,run.id)}>Открыть в редакторе</button>
        <RunHistory key={refresh} id={run.id}/>
      </>}
    </article>)}
    <Pages page={page} next={(list?.length ?? 0) > PAGE_SIZE} change={value => { setPage(value); select(undefined); }}/>
  </section>;
}

function RunHistory({ id }: { id:string }) {
  const {data:steps,error} = useData<HistoryStep[]>('/runs/' + encodeURIComponent(id) + '/history');
  const [search,setSearch] = useState('');
  const [errorsOnly,setErrorsOnly] = useState(false);
  const [opened,setOpened] = useState<number>();
  const groups = useMemo(() => {
    let number = 0;
    return groupSteps(steps ?? []).map(group => ({...group,
      number:group.program || group.steps[0]?.kind === 'program_each' ? ++number : undefined,
      failed:group.steps.filter(step => step.status === 'error').length,
      search:(group.name + ' ' + (group.program ?? '')).toLocaleLowerCase('ru'),
    }));
  }, [steps]);
  const query = search.trim().toLocaleLowerCase('ru');
  const filtered = useMemo(() => groups.filter(group => (!errorsOnly || group.failed > 0) && (!query || (query.startsWith('#')
    ? query === '#' + group.number
    : group.search.includes(query)))), [groups, errorsOnly, query]);
  const iterations = useMemo(() => groups.filter(group => group.number !== undefined).length, [groups]);
  const selected = filtered.find(group => group.key === opened) ?? filtered.find(group => group.failed > 0) ?? filtered[0];
  if (!steps) return <Notice busy={!error} error={error}/>;
  if (!steps.length) return <Empty>Шагов пока нет или срок их хранения истёк.</Empty>;
  return <div className="scenario-history-detail">
    <div className="row between wrap">
      <small className="muted">{steps.length} действий{iterations ? ' · ' + iterations + ' итераций' : ''}</small>
      {!!iterations && <div className="row wrap">
        <input aria-label="Поиск по программам или номеру итерации" placeholder="Название, ID или #номер итерации" value={search}
          onChange={event => { setSearch(event.target.value); setOpened(undefined); }}/>
        <label className="row"><input type="checkbox" checked={errorsOnly}
          onChange={event => { setErrorsOnly(event.target.checked); setOpened(undefined); }}/>Только с ошибками</label>
      </div>}
    </div>
    {!filtered.length && <Empty>Подходящих итераций нет.</Empty>}
    {!iterations && <StepList runId={id} steps={steps}/>}
    {!!iterations && selected && <div className="scenario-history-split">
      <IterationList key={query + ':' + errorsOnly} groups={filtered} active={selected.key} select={setOpened}/>
      <section className="scenario-history-actions">
        <strong>{selected.number ? '#' + selected.number + ' · ' : ''}{selected.name}</strong>
        <StepList key={selected.key} runId={id} steps={selected.steps}/>
      </section>
    </div>}
  </div>;
}

const ROW_HEIGHT = 56;
const LIST_HEIGHT = 336;

function IterationList({ groups, active, select }: {
  groups:(Iteration & {number?:number; failed:number})[]; active:number; select:(id:number) => void;
}) {
  const activeIndex = groups.findIndex(group => group.key === active);
  const initialScroll = useRef(Math.min(Math.max(0, activeIndex - 2) * ROW_HEIGHT,
    Math.max(0, groups.length * ROW_HEIGHT - LIST_HEIGHT)));
  const viewport = useRef<HTMLDivElement>(null);
  const [scroll,setScroll] = useState(initialScroll.current);
  useLayoutEffect(() => { if (viewport.current) viewport.current.scrollTop = initialScroll.current; }, []);
  const start = Math.max(0, Math.floor(scroll / ROW_HEIGHT) - 2);
  const end = start + LIST_HEIGHT / ROW_HEIGHT + 5;
  return <div className="scenario-history-iterations" style={{maxHeight:LIST_HEIGHT}}
    aria-label="Итерации" ref={viewport}
    onScroll={event => setScroll(event.currentTarget.scrollTop)}>
    <div style={{height:groups.length * ROW_HEIGHT,position:'relative'}}>
      {groups.slice(start,end).map((group,index) => <button key={group.key} type="button"
        className="scenario-history-toggle" aria-pressed={active === group.key}
        style={{position:'absolute',top:(start + index) * ROW_HEIGHT,height:ROW_HEIGHT}}
        onClick={() => select(group.key)}>
        <span className="muted">{group.number ? '#' + group.number : '—'}</span>
        <span className="scenario-history-name"><strong title={group.name}>{group.name}</strong>
          <small>{group.program ? group.program + ' · ' : ''}{group.steps.length} действий</small></span>
        {group.failed > 0 && <span className="tag sand">Ошибки: {group.failed}</span>}
      </button>)}
    </div>
  </div>;
}

function Pages({ page, next, change }: {page:number; next:boolean; change:(page:number) => void}) {
  if (!page && !next) return null;
  return <nav className="row wrap scenario-history-pages" aria-label="Страницы истории">
    <button className="button compact" type="button" disabled={!page} onClick={() => change(page - 1)}>Назад</button>
    <small>Страница {page + 1}</small>
    <button className="button compact" type="button" disabled={!next} onClick={() => change(page + 1)}>Дальше</button>
  </nav>;
}

function StepList({ runId, steps }: {runId:string; steps:HistoryStep[]}) {
  const [opened,setOpened] = useState<number>();
  return <ol className="scenario-history-steps">
    {steps.map(step => <li key={step.seq}>
      <button type="button" className="scenario-history-toggle" aria-expanded={opened === step.seq}
        onClick={() => setOpened(opened === step.seq ? undefined : step.seq)}>
        <span className="muted">#{step.seq}</span>
        <span className="scenario-history-name"><strong>{step.title || step.nodeId}</strong>
          <small>{new Date(step.started).toLocaleTimeString('ru-RU')}{step.finished
            ? ' · ' + Math.max(0, (Date.parse(step.finished) - Date.parse(step.started)) / 1000).toLocaleString('ru-RU',{maximumFractionDigits:2}) + ' с' : ''}
            {step.port ? ' · ветка «' + (step.portLabel || portLabel(step.port)) + '»' : ''}</small></span>
        <span className={'tag ' + (step.status === 'error' ? 'sand' : '')}>{stepLabel(step.status)}</span>
      </button>
      {step.error && <p className="danger scenario-history-step-error">{step.error}</p>}
      {opened === step.seq && <StepInspection key={step.seq} runId={runId} seq={step.seq}/>}
    </li>)}
  </ol>;
}

function StepInspection({ runId, seq }: {runId:string; seq:number}) {
  const {data:detail,error} = useData<StepDetail>('/runs/' + encodeURIComponent(runId) + '/history/' + seq);
  if (!detail) return <Notice busy={!error} error={error}/>;
  const { stepLogs, log, ...output } = detail.output ?? {};
  const logs = stepLogs ?? log;
  return <div className="scenario-history-inspection">
    {Array.isArray(logs) && logs.length > 0 && <pre>{logs.join('\n')}</pre>}
    {([['Результат',Object.keys(output).length ? output : null],['Настройки шага',detail.node],['Входные данные',detail.input]] as const)
      .filter(([,value]) => value != null).map(([label,value]) => <details key={label} open={label === 'Результат'}>
        <summary>{label}</summary><pre>{JSON.stringify(value,null,2)}</pre>
      </details>)}
  </div>;
}
