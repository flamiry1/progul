import { useCallback, useEffect, useState } from 'react';
import { useSessionState } from './sessionState';
import { Bot, ClipboardCheck, Compass, FileText, History, KeyRound, PanelLeftClose, PanelLeftOpen, Plug, RefreshCw, Settings2, Workflow } from 'lucide-react';
import { api, type Agent, type Draft, type Fields, message, type Service } from './api';
import { Empty, Field, Notice } from './components';
import { ProgramAssistant } from './ProgramAssistant';
import { ScenarioEditor } from './ScenarioEditor';
import { ScenarioList } from './Scenarios';
import { ScenarioHistory } from './ScenarioHistory';
import { McpSettings } from './McpSettings';

type Screen = 'assistant' | 'review' | 'scenarios' | 'history' | 'settings';

const SECTIONS = [
  { id:'assistant', label:'Прогул', icon:Bot },
  { id:'review', label:'На проверку', icon:ClipboardCheck },
  { id:'scenarios', label:'Сценарии', icon:Workflow },
  { id:'history', label:'История сценариев', icon:History },
  { id:'settings', label:'Подключения', icon:Settings2 },
] as const;

function initialLocation(): { screen: Screen; scenario?: string; run?: string } {
  const [navigation] = performance.getEntriesByType('navigation') as PerformanceNavigationTiming[];
  const saved = window.history.state?.progulkiLocation;
  const section = navigation?.type === 'reload' && SECTIONS.find(({ id }) => id === saved?.screen);
  if (!section) return { screen:'assistant' };
  return {
    screen:section.id,
    scenario:section.id === 'scenarios' && typeof saved.scenario === 'string' ? saved.scenario : undefined,
    run:(section.id === 'history' || section.id === 'scenarios') && typeof saved.run === 'string' ? saved.run : undefined,
  };
}

/** Сколько вариантов ждёт проверки — для счётчика в навигации. */
function pendingReviews() {
  try {
    const store = JSON.parse(localStorage.getItem('progulki.assistant.reviews') ?? 'null');
    const chats = Object.values(store?.chats ?? {}) as { versions?: Fields[] }[];
    return chats.reduce((sum, history) => sum + (Array.isArray(history?.versions)
      ? history.versions.filter((version) => !version.status || version.status === 'sending').length : 0), 0);
  } catch { return 0; }
}

export function App() {
  const [location, setLocation] = useState(initialLocation);
  const { screen, scenario } = location;
  useEffect(() => {
    window.history.replaceState({ ...window.history.state, progulkiLocation:location }, '');
  }, [location]);
  const [drafts, setDrafts] = useState<Draft[]>([]);
  const [service, setService] = useState<Service>({ connected:false, writes:[], upload:false });
  const [error, setError] = useState('');
  const [viewKey, setViewKey] = useState(0);
  const [sidebarCollapsed, setSidebarCollapsed] = useSessionState('progulki.sidebar.collapsed',() => false);
  const [chatSidebar, setChatSidebar] = useState<HTMLDivElement | null>(null);
  const [chatHeader, setChatHeader] = useState<HTMLDivElement | null>(null);
  const [wideChatHeader, setWideChatHeader] = useState(() => window.matchMedia('(min-width: 546px)').matches);
  useEffect(() => {
    const media = window.matchMedia('(min-width: 546px)');
    const sync = () => setWideChatHeader(media.matches);
    media.addEventListener('change',sync);
    return () => media.removeEventListener('change',sync);
  }, []);

  const [pending, setPending] = useState(pendingReviews);
  const pendingMaterials = drafts.filter(({ kind,body }) => body.assistantRequest &&
    (kind === 'article' ? !body.cmsAttempted && !body.cmsId : !body.checked)).length;
  const reviewCount = pending + pendingMaterials;

  useEffect(() => {
    const sync = (event?: Event) => setPending(event instanceof CustomEvent && typeof event.detail === 'number'
      ? event.detail : pendingReviews());
    sync();
    window.addEventListener('progulki:reviews', sync);
    window.addEventListener('storage', sync);
    return () => { window.removeEventListener('progulki:reviews', sync); window.removeEventListener('storage', sync); };
  }, []);

  const refreshStatus = useCallback(async () => {
    try { setService(await api('/status')); setError(''); }
    catch (e) { setError(message(e)); }
  }, []);

  const refreshDrafts = useCallback(async () => {
    try { setDrafts(await api('/drafts')); }
    catch (e) { setError(message(e)); }
  }, []);

  useEffect(() => {
    void refreshStatus();
    void refreshDrafts();
  }, [refreshDrafts, refreshStatus]);

  const navigate = (id: Screen) => {
    if (id === screen) return;
    setLocation({screen:id});
    window.scrollTo({ top:0 });
  };

  const sidebarAction = sidebarCollapsed ? 'Развернуть навигацию' : 'Свернуть навигацию';

  return <div className={`app-frame${sidebarCollapsed ? ' sidebar-collapsed' : ''}`}>
    <aside className="sidebar" id="sidebar">
      <div className="sidebar-head">
        <button className="brand" aria-label="Прогулки" title="Прогулки" onClick={() => navigate('assistant')}>
          <span className="brand-icon"><Compass size={16} aria-hidden="true"/></span>
          <strong className="brand-name">Прогулки</strong>
        </button>
        <button className="icon sidebar-toggle" aria-controls="sidebar" aria-expanded={!sidebarCollapsed} aria-label={sidebarAction} title={sidebarAction} onClick={() => setSidebarCollapsed(!sidebarCollapsed)}>
          {sidebarCollapsed ? <PanelLeftOpen size={18}/> : <PanelLeftClose size={18}/>}
        </button>
      </div>
      <nav aria-label="Разделы">
        {SECTIONS.map(({ id, label, icon:Icon }) => <button key={id} className={id===screen?'selected':''} aria-current={id===screen ? 'page' : undefined} aria-label={label} title={label} onClick={() => navigate(id)}><Icon size={18}/><span>{label}</span>{id==='review' && reviewCount>0 && <span className="nav-count" aria-hidden="true">{reviewCount}</span>}</button>)}
      </nav>
      {screen === 'assistant' && !sidebarCollapsed && <div className="chat-sidebar-slot" ref={setChatSidebar}/>}
    </aside>
    <div className="workspace">
      {/* Верхняя полоса нужна только чату: в ней шапка текущего задания. */}
      {screen === 'assistant' && wideChatHeader && <header className="topbar chat-topbar">
        <div className="chat-header-slot" ref={setChatHeader}/>
      </header>}
      <main className={'main' + (screen === 'assistant' ? ' chat-page' : screen === 'scenarios' && scenario ? ' scenario-page' : '')}>
        <Notice error={error}/>
        <div className="assistant-screen" hidden={screen !== 'assistant' && screen !== 'review'}>
          <ProgramAssistant service={service} drafts={drafts} refreshDrafts={refreshDrafts} chatSidebar={chatSidebar} chatHeader={wideChatHeader ? chatHeader : null} view={screen === 'review' ? 'review' : 'assistant'}
            autoConnectCodex={screen === 'assistant'} openReview={() => navigate(screen === 'review' ? 'assistant' : 'review')}/>
        </div>
        {screen==='scenarios' && (scenario
          ? <ScenarioEditor key={scenario + ':' + viewKey} id={scenario} drafts={drafts} initialRun={location.run} back={() => { setLocation({screen:'scenarios'}); window.scrollTo({top:0}); }}
            openScenario={(nextId) => { setViewKey((value) => value+1); setLocation({screen:'scenarios',scenario:nextId}); window.scrollTo({top:0}); }}
            openHistory={(run) => { setLocation({screen:'history',run}); window.scrollTo({top:0}); }}/>
          : <ScenarioList open={(id) => { setViewKey((value) => value+1); setLocation({screen:'scenarios',scenario:id}); window.scrollTo({ top:0 }); }}/>)}
        {screen==='history' && <ScenarioHistory openId={location.run} select={(run) => setLocation({screen:'history',run})}
          openScenario={(scenario,run) => { setLocation({screen:'scenarios',scenario,run}); window.scrollTo({top:0}); }}/>}
        {screen==='settings' && <Connections service={service} refresh={refreshStatus}/>}
      </main>
    </div>
  </div>;
}

function Connections({ service, refresh }: { service: Service; refresh: () => Promise<void> }) {
  const [username, setUsername] = useState('');
  const [password, setPassword] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [success, setSuccess] = useState('');
  const [agents, setAgents] = useState<Agent[] | null>();
  const connected = agents?.some((agent) => agent.available && (!agent.api || agent.configured));
  const [log, setLog] = useState<Fields[]>();
  useEffect(() => {
    let active = true;
    void api<Agent[]>('/agents').then((rows) => { if (active) setAgents(rows); })
      .catch((e) => { if (active) { setAgents(null); setError(message(e)); } });
    return () => { active = false; };
  }, []);

  useEffect(() => {
    if (success !== 'Вход выполнен') return;
    const timer = window.setTimeout(() => setSuccess(''), 12_000);
    return () => window.clearTimeout(timer);
  }, [success]);

  async function perform(task: () => Promise<void>) {
    setBusy(true); setError(''); setSuccess('');
    try { await task(); } catch (e) { setError(message(e)); }
    finally { setBusy(false); }
  }

  return <>
    <header className="page-head"><div>
      <h1>Подключения</h1>
    </div></header>
    <Notice error={error} success={success} busy={busy}/>
    <div className="connect-grid">
      <section className="panel">
        <div className="section-title"><span className="section-icon"><KeyRound size={20}/></span><h2>Админка сайта</h2></div>
        {service.connected ? <div className="row between wrap">
          <span className="tag mint"><span className="status-dot"/>Доступ настроен</span>
          <button className="button" disabled={busy} onClick={() => void perform(async () => {
            await api('/cms/session','DELETE'); await refresh(); setSuccess('Сессия админки завершена');
          })}>Отключить</button>
        </div> : <form className="stack" onSubmit={(e) => {
          e.preventDefault();
          void perform(async () => {
            await api('/cms/session','POST',{username,password});
            setPassword(''); setUsername(''); await refresh(); setSuccess('Вход выполнен');
          });
        }}>
          <Field label="Логин"><input autoComplete="username" maxLength={400} value={username} onChange={(e) => setUsername(e.target.value)} required/></Field>
          <Field label="Пароль"><input autoComplete="current-password" type="password" maxLength={2000} value={password} onChange={(e) => setPassword(e.target.value)} required/></Field>
          <button className="button primary" disabled={busy || !username.trim() || !password}><Plug size={17}/>Проверить и подключить</button>
          <p className="muted">Логин и пароль из этой формы действуют до перезапуска приложения.</p>
        </form>}
      </section>
      <section className="panel">
        <div className="section-title" role="status"><span className="section-icon"><Bot size={20}/></span>
          <strong>{agents === undefined ? 'Проверяем подключение Прогула…' : connected ? 'Прогул подключён' : 'Прогул недоступен'}</strong>
        </div>
      </section>
      <section className="panel log-panel">
        <div className="row between wrap"><div className="section-title"><span className="section-icon"><FileText size={20}/></span><div><h2>Журнал записи админки</h2><p>Подтверждённые операции и попытки, которые нужно сверить</p></div></div>
          <button className="button" disabled={busy} onClick={() => void perform(async () => setLog(await api('/cms/changes')))}><RefreshCw size={16}/>{log?'Обновить':'Показать'}</button>
        </div>
        {log && (log.length ? <ul className="plain-list">{log.map((entry) => <li key={entry.id}>
          <div><strong>{entry.target}</strong><small>{new Date(entry.at).toLocaleString('ru-RU')} {entry.result?.id ? ' · #' + entry.result.id : ''}</small>
            {entry.result?.error && <small>{entry.result.error}</small>}
            {entry.result?.url && <small>{entry.result.url}</small>}
          </div>
          <span className={'tag ' + (entry.status==='verified'?'mint':'sand')}>{entry.status==='verified'?'Подтверждено':'Нужна сверка'}</span>
        </li>)}</ul> : <Empty>Операций записи пока нет.</Empty>)}
      </section>
      <McpSettings/>
    </div>
  </>;
}
