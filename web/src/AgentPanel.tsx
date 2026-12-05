import { memo, type ReactNode, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { ArrowUp, Bot, Check, ClipboardList, Pencil, Plus, Settings2, Square, Trash2 } from 'lucide-react';
import { agentLoginCommand, agentName, api, type Agent, type AgentSelection, type Fields, type Kind, message, providerModels, providerSettings, saveProviderSettings, type ProviderSettings } from './api';
import { Dropdown, Field, Modal, Notice } from './components';

type View = { id: string; agent: string; status: string; options: Fields[]; text: string; turnModel?: string; error?: string; authMethods: string[] };
const ended = ['closed', 'error', 'auth_required'];
type Turn = { role:'Ты' | 'Ассистент'; text:string };
export type AssignmentWork = { stage:string; title?:string; detail?:string; photoSearch?:import('./PhotoSearchProgress').PhotoActivity };
type Connection = {id:string;agent:string};
/** Один чат: своя лента, своё задание и своя сессия агента. */
type Chat = {
  id:string; title:string; turns:Turn[]; instruction:string; answer:string;
  provider:string; session?:Connection; updatedAt:number; lastProviderAnswer?:string;
};
type Notebook = { active:string; chats:Chat[] };
const chatLimit = 30;
const newTitle = 'Новый чат';

function assignmentTitle(title: string) {
  return title === newTitle ? 'Новое задание' : title;
}

/** Открыть чат из другого места приложения (например, со вкладки «На проверку»). */
export function switchChatTo(id: string) {
  window.dispatchEvent(new CustomEvent('progulki:chat', { detail: id }));
}

function chatKey() {
  return Math.random().toString(36).slice(2,8) + Date.now().toString(36).slice(-4);
}

function blankChat(provider = ''): Chat {
  return {id:chatKey(),title:newTitle,turns:[],instruction:'',answer:'',provider,updatedAt:Date.now()};
}

function short(text: string, limit = 46) {
  const line = text.split('\n').find((part) => part.trim())?.trim() ?? '';
  return line.length > limit ? line.slice(0,limit).trimEnd() + '…' : line;
}

/** Длинные задания и ответы по умолчанию свёрнуты: место занимает только начало. */
const foldChars = 900;
const foldLines = 18;

/** Длинный ли текст: строки считаем до порога, не разбивая весь ответ. */
function isLong(text: string) {
  if (text.length > foldChars) return true;
  let lines = 1;
  for (let index = text.indexOf('\n'); index !== -1; index = text.indexOf('\n', index + 1)) {
    if (++lines > foldLines) return true;
  }
  return false;
}

// Ленту не перерисовываем на каждое нажатие клавиши в поле задания.
const LongText = memo(function LongText({ text }: { text: string }) {
  const [open, setOpen] = useState(false);
  const long = isLong(text);
  if (!long) return <pre>{text}</pre>;
  return <>
    <pre className={open ? undefined : 'folded'}>{text}</pre>
    <button type="button" className="link fold-toggle" onClick={() => setOpen(!open)}>
      {open ? 'Свернуть' : 'Показать полностью'}
    </button>
  </>;
});

function cleanTurns(value: unknown): Turn[] {
  return Array.isArray(value)
    ? value.filter((item: Turn) => item && ['Ты','Ассистент'].includes(item.role) && typeof item.text === 'string')
    : [];
}

function titleFrom(turns: Turn[]) {
  return short(turns.find((turn) => turn.role === 'Ты')?.text ?? '') || newTitle;
}

function readNotebook(key?: string): Notebook {
  const blank = blankChat();
  if (!key) return {active:blank.id,chats:[blank]};
  let data: Fields | null = null;
  try { data = JSON.parse(localStorage.getItem(key) ?? 'null'); } catch { data = null; }
  if (data && Array.isArray(data.chats)) {
    const chats = (data.chats as Fields[]).flatMap((item): Chat[] => {
      if (!item || typeof item.id !== 'string') return [];
      const turns = cleanTurns(item.turns);
      const session = item.session && typeof item.session.id === 'string' && typeof item.session.agent === 'string'
        ? {id:item.session.id,agent:item.session.agent} : undefined;
      return [{
        id:item.id, title:typeof item.title === 'string' && item.title.trim() ? short(item.title,80) : titleFrom(turns),
        turns, instruction:typeof item.instruction === 'string' ? item.instruction : '',
        answer:typeof item.answer === 'string' ? item.answer : '',
        lastProviderAnswer:typeof item.lastProviderAnswer === 'string' ? item.lastProviderAnswer : undefined,
        provider:typeof item.provider === 'string' ? item.provider : '',
        session, updatedAt:typeof item.updatedAt === 'number' ? item.updatedAt : Date.now(),
      }];
    }).slice(0,chatLimit);
    if (chats.length) {
      return {active:chats.some((item) => item.id === data.active) ? String(data.active) : chats[0].id, chats};
    }
  }
  // Прежний формат: одна лента и одно соединение — переносим в первый чат.
  if (data && Array.isArray(data.turns)) {
    const turns = cleanTurns(data.turns);
    let session: Connection | undefined;
    try {
      const saved = JSON.parse(localStorage.getItem(key + '.session') ?? 'null');
      if (typeof saved?.id === 'string' && typeof saved.agent === 'string') session = {id:saved.id,agent:saved.agent};
    } catch { /* Соединение можно открыть заново. */ }
    const chat: Chat = {...blank, turns, title:titleFrom(turns),
      instruction:typeof data.instruction === 'string' ? data.instruction : '',
      answer:typeof data.answer === 'string' ? data.answer : '', session};
    return {active:chat.id,chats:[chat]};
  }
  return {active:blank.id,chats:[blank]};
}

export function AgentPanel({ kind, context, apply, outputField, instructionSuffix, applyLabel = 'Применить к черновику', prepareTurn, displayAnswer, onAnswer, answerAction, onChatChange, onChatDelete, historyKey, assignmentOptions, assignmentInput, assignmentStatus, onAssignmentWork, chatSidebar, chatHeader, autoConnectCodex = false }: {
  kind: Kind;
  context: () => string;
  apply?: (content: string, model: string | null) => void;
  outputField?: ReactNode;
  instructionSuffix?: string;
  applyLabel?: string;
  prepareTurn?: (input: string, history: Turn[]) => Promise<{kind:string;instruction:string;context:string;freshSession?:boolean} | {answer:string}>;
  historyKey?: string;
  assignmentOptions?: ReactNode;
  assignmentInput?: { defaultText:string; label:string; placeholder:string; submitLabel:string; disabled:boolean };
  assignmentStatus?: ReactNode;
  onAssignmentWork?: (work: AssignmentWork | undefined) => void;
  chatSidebar?: HTMLDivElement | null;
  chatHeader?: HTMLDivElement | null;
  autoConnectCodex?: boolean;
  displayAnswer?: (answer: string) => string;
  onAnswer?: (answer: string, model: string | null, agent: string) => void;
  answerAction?: (answer: string, chatId: string) => ReactNode;
  /** Сообщает, какой чат сейчас открыт: родитель привязывает к нему свои данные. */
  onChatChange?: (chatId: string, title: string, selection?: AgentSelection) => void;
  /** Сообщает об удалённом чате: родитель убирает связанные с ним данные. */
  onChatDelete?: (chatId: string) => void;
}) {
  const [notebook, setNotebook] = useState<Notebook>(() => readNotebook(historyKey));
  const chats = notebook.chats;
  const chat = chats.find((item) => item.id === notebook.active) ?? chats[0];
  const [agents, setAgents] = useState<Agent[]>([]);
  const [view, setView] = useState<View>();
  const [error, setError] = useState('');
  const [pending, setPending] = useState(false);
  const [sending, setSending] = useState(false);
  const [settings, setSettings] = useState<ProviderSettings>();
  const [form, setForm] = useState({ baseUrl:'', model:'', filter:'', token:'' });
  const [saving, setSaving] = useState(false);
  const [renaming, setRenaming] = useState('');
  const [draftTitle, setDraftTitle] = useState('');
  const seenAnswer = useRef(chat.lastProviderAnswer ?? chat.answer);
  const answerHandler = useRef(onAnswer);
  answerHandler.current = onAnswer;
  const chatHandler = useRef(onChatChange);
  chatHandler.current = onChatChange;
  const deleteHandler = useRef(onChatDelete);
  deleteHandler.current = onChatDelete;
  const composer = useRef<HTMLTextAreaElement>(null);
  const settingsButton = useRef<HTMLButtonElement>(null);
  const [optionsOpen, setOptionsOpen] = useState(false);
  const live = useRef<string | null>(null);
  const attached = useRef<string | undefined>(undefined);
  const mounted = useRef(true);
  const autoStarted = useRef(new Set<string>());

  function updateChat(id: string, change: (current: Chat) => Chat) {
    setNotebook((current) => ({...current, chats: current.chats.map((item) => item.id === id ? change(item) : item)}));
  }
  const update = (change: (current: Chat) => Chat) => updateChat(chat.id, change);

  const turns = chat.turns;
  const instruction = chat.instruction;
  const savedAnswer = chat.answer;
  const setTurns = (value: Turn[] | ((current: Turn[]) => Turn[])) =>
    update((item) => ({...item, turns: typeof value === 'function' ? value(item.turns) : value}));
  const setInstruction = (value: string) => update((item) => ({...item, instruction: value}));
  const setSavedAnswer = (value: string) => update((item) => ({...item, answer: value}));

  // Агент выбирается для каждого чата: у нового чата своя модель и своя сессия.
  const provider = agents.some((agent) => agent.id === chat.provider) ? chat.provider : agents[0]?.id ?? '';

  const modelOption = view?.agent === provider ? view.options.find((option) => option.category === 'model' || option.id === 'model') : undefined;
  const selectedModel = modelOption?.currentValue ?? agents.find((agent) => agent.id === provider)?.preferred ?? null;
  useEffect(() => {
    chatHandler.current?.(chat.id, chat.title, provider ? {agent:provider,model:selectedModel} : undefined);
  }, [chat.id, chat.title, provider, selectedModel]);

  // Открыли ассистента или переключили чат — курсор сразу в поле задания,
  // а не в начало страницы: писать хочется сразу.
  useEffect(() => {
    if (typeof window.matchMedia === 'function' && !window.matchMedia('(pointer: fine)').matches) return;
    const active = document.activeElement;
    const idle = !active || active === document.body || active === document.documentElement;
    const fromChatBar = active instanceof HTMLElement && !!active.closest('.chat-bar, .chat-sidebar-slot');
    if (!idle && !fromChatBar) return;
    composer.current?.focus();
  }, [chat.id]);

  // История всех чатов весит много, поэтому пишем её после паузы в наборе,
  // а при уходе со страницы или закрытии панели — сразу.
  const pendingHistory = useRef<Notebook | null>(null);
  const flushHistory = useCallback(() => {
    const value = pendingHistory.current;
    if (!historyKey || !value) return;
    pendingHistory.current = null;
    try {
      localStorage.setItem(historyKey,JSON.stringify({active:value.active,
        chats:value.chats.map((item) => ({...item,turns:item.turns.slice(-80)}))}));
    } catch { if (mounted.current) setError('Не удалось сохранить историю в браузере.'); }
  }, [historyKey]);
  useEffect(() => {
    if (!historyKey) return;
    pendingHistory.current = notebook;
    const timer = window.setTimeout(flushHistory, 400);
    return () => window.clearTimeout(timer);
  }, [historyKey,notebook,flushHistory]);
  useEffect(() => {
    window.addEventListener('pagehide', flushHistory);
    return () => { window.removeEventListener('pagehide', flushHistory); flushHistory(); };
  }, [flushHistory]);

  useEffect(() => {
    if (view?.status !== 'done' || !view.text) return;
    if (seenAnswer.current === view.text) return;
    seenAnswer.current = view.text;
    const owner = chats.find((item) => item.session?.id === view.id);
    if (owner) updateChat(owner.id,(item) => ({...item, answer:view.text,lastProviderAnswer:view.text}));
    answerHandler.current?.(view.text,view.turnModel ?? null,view.agent);
  }, [view?.id,view?.status,view?.text,view?.turnModel]);

  function acceptConnection(id: string, snapshot: View, agent: string) {
    live.current = snapshot.id;
    attached.current = snapshot.id;
    setView(snapshot);
    updateChat(id,(item) => ({...item, session:{id:snapshot.id,agent}, provider:agent}));
  }

  useEffect(() => {
    let active = true;
    mounted.current = true;
    api<Agent[]>('/agents').then((items) => {
      if (!active) return;
      const installed = items.filter((item) => item.available);
      setAgents(installed);
      if (!installed.length) setError('У Прогула пока нет доступных подключений. Проверьте настройки.');
    }).catch((e) => { if (active) setError(message(e)); });
    return () => {
      active = false;
      mounted.current = false;
      if (!historyKey && live.current) void api('/agents/sessions/' + live.current, 'DELETE').catch(() => {});
    };
  }, []);

  // Возвращаемся в чат — поднимаем его сессию, а если сервер её уже закрыл, открываем новую.
  useEffect(() => {
    if (!agents.length) return;
    const session = chat.session;
    if (!session || attached.current === session.id) return;
    if (!agents.some((agent) => agent.id === session.agent)) return;
    let active = true;
    setPending(true);
    const id = chat.id;
    api<View>('/agents/sessions/' + session.id).catch((failure) => {
      // 404 — сессия закрыта сервером, 405 — старый бэкенд без чтения снимка.
      if (![404,405].includes(failure?.status)) throw failure;
      return undefined;
    }).then((snapshot) => {
      if (!active) return;
      if (snapshot && snapshot.status !== 'closed') {
        acceptConnection(id,snapshot,session.agent);
        return;
      }
      return api<View>('/agents/sessions','POST',{agent:session.agent}).then((created) => {
        if (active) { acceptConnection(id,created,session.agent); setPending(false); }
        else void api('/agents/sessions/' + created.id,'DELETE').catch(() => {});
      });
    }).catch((e) => { if (active) setError(message(e)); })
      .finally(() => { if (active) setPending(false); });
    return () => { active = false; };
  }, [chat.id,chat.session?.id,agents.length]);

  const apiMode = provider === 'api';
  useEffect(() => {
    if (!apiMode) return;
    let active = true;
    providerSettings().then((value) => {
      if (!active) return;
      setSettings(value);
      setForm({ baseUrl:value.baseUrl, model:value.model, filter:value.filter, token:'' });
    }).catch((e) => { if (active) setError(message(e)); });
    return () => { active = false; };
  }, [apiMode]);

  const id = view?.id;
  useEffect(() => {
    if (!id) return;
    const source = new EventSource('/api/agents/sessions/' + id + '/events');
    source.onmessage = (event) => {
      const updated = JSON.parse(event.data) as View;
      if (live.current === id) setView(updated);
      if (ended.includes(updated.status)) source.close();
    };
    source.onerror = () => {
      if (live.current === id && source.readyState === EventSource.CLOSED) {
        setView((current) => current ? {...current,status:'closed',error:undefined} : undefined);
      }
    };
    return () => source.close();
  }, [id]);

  const generating = ['generating','stopping'].includes(view?.status ?? '');
  const connecting = view?.status === 'connecting';
  const ready = !!id && !generating && !connecting && !ended.includes(view?.status ?? '');
  const selected = agents.find((agent) => agent.id === provider);
  const available = !!selected && selected.available && (!selected.api || !!selected.configured);
  const canSend = !pending && !generating && !connecting && !assignmentInput?.disabled
    && !!(instruction.trim() || assignmentInput?.defaultText) && (ready || !!prepareTurn);

  useEffect(() => {
    if (!autoConnectCodex || provider !== 'codex' || !available || chat.session || pending
      || autoStarted.current.has(chat.id)) return;
    autoStarted.current.add(chat.id);
    void start(chat.id, provider);
  }, [autoConnectCodex, provider, available, chat.id, chat.session, pending]);

  function detach() {
    live.current = null;
    attached.current = undefined;
    setView(undefined);
    setError('');
  }

  function switchChat(target: string) {
    const next = chats.find((item) => item.id === target);
    if (!next || target === chat.id || generating || pending) return;
    detach();
    seenAnswer.current = next.lastProviderAnswer ?? next.answer;
    setNotebook((current) => ({...current, active:target}));
  }

  // Переключение чата по запросу извне: счётчик и очередь на вкладке «На проверку».
  const switchRef = useRef(switchChat);
  switchRef.current = switchChat;
  useEffect(() => {
    const handler = (event: Event) => {
      const id = (event as CustomEvent<string>).detail;
      if (id) switchRef.current(id);
    };
    window.addEventListener('progulki:chat', handler);
    return () => window.removeEventListener('progulki:chat', handler);
  }, []);

  function createChat() {
    if (generating) return;
    const fresh = blankChat(provider);
    detach();
    seenAnswer.current = '';
    setNotebook((current) => ({active:fresh.id, chats:[fresh,...current.chats].slice(0,chatLimit)}));
    if (available) void start(fresh.id,provider);
  }

  function deleteChat() {
    if (generating) return;
    const target = chat;
    if (target.session) void api('/agents/sessions/' + target.session.id,'DELETE').catch(() => {});
    deleteHandler.current?.(target.id);
    detach();
    seenAnswer.current = '';
    setNotebook((current) => {
      const rest = current.chats.filter((item) => item.id !== target.id);
      if (rest.length) return {active:rest[0].id,chats:rest};
      const fresh = blankChat(provider);
      return {active:fresh.id,chats:[fresh]};
    });
  }

  function saveTitle() {
    update((item) => ({...item, title:short(draftTitle,80) || titleFrom(item.turns)}));
    setRenaming('');
  }

  async function saveProvider() {
    setSaving(true); setError('');
    try {
      const value = await saveProviderSettings({ baseUrl:form.baseUrl.trim(), model:form.model.trim(),
        filter:form.filter.trim(), token:form.token.trim() || undefined });
      setSettings(value);
      setForm({ baseUrl:value.baseUrl, model:value.model, filter:value.filter, token:'' });
      setAgents((current) => current.map((agent) => agent.id === 'api'
        ? {...agent, configured:value.configured, preferred:value.model, baseUrl:value.baseUrl, models:value.models, tokenSource:value.tokenSource}
        : agent));
      if (ready && view?.agent === 'api' && value.configured && value.model) {
        await api('/agents/sessions/' + view.id + '/options','POST',{ id:'model', value:value.model }).catch(() => {});
      }
    } catch (e) { setError(message(e)); }
    finally { setSaving(false); }
  }

  async function loadModels() {
    setSaving(true); setError('');
    try {
      const result = await providerModels();
      setSettings((current) => current ? {...current, models:result.models} : current);
      setForm((current) => ({...current, model:current.model || result.models[0] || ''}));
    } catch (e) { setError(message(e)); }
    finally { setSaving(false); }
  }

  async function forgetToken() {
    setSaving(true); setError('');
    try {
      const value = await saveProviderSettings({ clearToken:true });
      setSettings(value);
      setAgents((current) => current.map((agent) => agent.id === 'api' ? {...agent, configured:value.configured, tokenSource:value.tokenSource} : agent));
    } catch (e) { setError(message(e)); }
    finally { setSaving(false); }
  }

  async function send() {
    const entered = instruction.trim();
    const input = entered || assignmentInput?.defaultText || '';
    if (!canSend) return;
    if (!ready && !available) {
      setError('Подключите Прогула в настройках, чтобы отправить задание.');
      setOptionsOpen(true);
      return;
    }
    update((item) => ({...item, updatedAt:Date.now(), title:item.title === newTitle ? short(input) || newTitle : item.title}));
    if (!prepareTurn) {
      seenAnswer.current = '';
      await command('/prompt', {kind,instruction:instructionSuffix ? input+'\n\n'+instructionSuffix : input,context:context()});
      setInstruction('');
      return;
    }
    setPending(true);
    setError('');
    setSending(true);
    const previous = savedAnswer;
    const prior: Turn[] = previous ? [...turns,{role:'Ассистент',text:displayAnswer?.(previous) ?? previous}] : turns;
    const submittedTurns: Turn[] = [...prior,{role:'Ты',text:input}];
    const clearSubmittedText = (item: Chat) => item.instruction.trim() === entered ? '' : item.instruction;
    try {
      const body = await prepareTurn(input,prior);
      if ('answer' in body && typeof body.answer === 'string') {
        update((item) => ({...item, turns:submittedTurns, instruction:clearSubmittedText(item),
          answer:body.answer, lastProviderAnswer:item.lastProviderAnswer ?? view?.text ?? ''}));
      } else if ('kind' in body) {
        seenAnswer.current = '';
        const {freshSession,...prompt} = body;
        const oldSession = freshSession ? chat.session : undefined;
        const sessionId = ready && !freshSession ? id : undefined;
        if (!sessionId) {
          const created = await api<View>('/agents/sessions','POST',{agent:provider});
          try {
            if (freshSession && ready && modelOption && selectedModel && selectedModel !== selected?.preferred) {
              await api('/agents/sessions/' + created.id + '/options','POST',{id:modelOption.id,value:selectedModel});
            }
            await api('/agents/sessions/' + created.id + '/prompt','POST',prompt);
            acceptConnection(chat.id,created,provider);
          } catch (failure) {
            void api('/agents/sessions/' + created.id,'DELETE').catch(() => {});
            throw failure;
          }
          if (oldSession) void api('/agents/sessions/' + oldSession.id,'DELETE').catch(() => {});
        } else {
          await api('/agents/sessions/' + sessionId + '/prompt','POST',prompt);
        }
        update((item) => ({...item, turns:submittedTurns, instruction:clearSubmittedText(item),
          answer:item.answer === previous ? '' : item.answer}));
      }
    } catch (failure) {
      seenAnswer.current = chat.lastProviderAnswer ?? previous;
      setError(message(failure));
    } finally { setSending(false); setPending(false); }
  }

  async function start(chatId = chat.id, agent = provider) {
    setPending(true);
    setError('');
    try {
      const target = notebook.chats.find((item) => item.id === chatId);
      const old = target?.session?.id;
      if (old) {
        if (old === live.current) live.current = null;
        await api('/agents/sessions/' + old, 'DELETE').catch((failure) => {
          if (failure?.status !== 404) throw failure;
        });
      }
      setView(undefined);
      const created = await api<View>('/agents/sessions', 'POST', { agent });
      if (!mounted.current) { await api('/agents/sessions/' + created.id, 'DELETE'); return; }
      acceptConnection(chatId,created,agent);
    } catch (e) {
      setError(message(e));
    } finally { setPending(false); }
  }

  async function command(path: string, body?: unknown) {
    setPending(true);
    setError('');
    try { await api('/agents/sessions/' + id + path, 'POST', body); }
    catch (e) { setError(message(e)); }
    finally { setPending(false); }
  }

  const outputName = 'Прогул';
  const visibleAnswer = historyKey && !generating ? savedAnswer : view?.text;
  const shownAnswer = useMemo(() => visibleAnswer ? displayAnswer?.(visibleAnswer) ?? visibleAnswer : '', [visibleAnswer, displayAnswer]);
  const lastAssignment = historyKey ? (sending ? instruction || turns.at(-1)?.text : turns.filter((turn) => turn.role === 'Ты').at(-1)?.text) : undefined;
  const assignmentStage = view?.status === 'stopping' ? 'Останавливаю задание…'
    : generating ? 'Прогул обрабатывает задание…' : sending ? 'Готовлю задание к запуску…' : undefined;
  useEffect(() => {
    onAssignmentWork?.(assignmentStage ? {stage:assignmentStage,title:short(lastAssignment ?? '', 100)} : undefined);
  }, [assignmentStage, lastAssignment, onAssignmentWork]);
  const replyName = <small className="chat-author">{outputName}</small>;
  const openOptions = <button ref={settingsButton} type="button" className="button chat-task"
    aria-haspopup="dialog" onClick={() => setOptionsOpen(true)}><Settings2 size={16}/>{historyKey ? 'Настройки агента' : 'Настройки'}</button>;
  const connectionNotice = <>
    <Notice error={error || view?.error || (view?.status === 'closed' ? 'Связь с Прогулом прервалась. Чтобы продолжить, подключите его снова в настройках.' : '')} busy={connecting && !sending} busyText="Подключаю Прогула…"/>
    {['auth_required', 'error'].includes(view?.status ?? '') && agentLoginCommand(selected) && <details open={view?.status === 'auth_required'}>
      <summary>Войти в аккаунт</summary>
      <pre className="login-command">{agentLoginCommand(selected)}</pre>
    </details>}
  </>;

  const input = <textarea ref={composer} id={historyKey ? 'assignment-description' : undefined} aria-label={historyKey ? undefined : 'Что нужно сделать'} value={instruction}
    onChange={(event) => setInstruction(event.target.value)} rows={assignmentInput ? 2 : historyKey ? 4 : 3}
    onKeyDown={(event) => {
      if (!historyKey || event.key !== 'Enter' || event.shiftKey || event.nativeEvent.isComposing) return;
      event.preventDefault();
      if (canSend) void send();
    }}
    placeholder={assignmentInput?.placeholder ?? 'Что подготовить или изменить?'}/>;

  const header = historyKey ? <div className={'chat-bar' + (chatSidebar ? ' with-chat-sidebar' : '')}>
      <div className="row wrap">
        <h1 className="chat-thread-title" title={assignmentTitle(chat.title)}>{assignmentTitle(chat.title)}</h1>
        <div className="chat-picker"><Dropdown aria-label="Задание" value={chat.id}
          choices={chats.map((item) => ({value:item.id,label:assignmentTitle(item.title)}))} disabled={generating || pending}
          onChange={switchChat}/></div>
        <button className="button chat-new-inline" type="button" aria-label="Новое задание" title="Новое задание" disabled={generating || pending} onClick={createChat}><Plus size={15}/><span>Новое задание</span></button>
        <div className="icon-row">
          <button className="icon" type="button" aria-label="Переименовать задание" title="Переименовать задание" disabled={generating || pending}
            onClick={() => { setDraftTitle(assignmentTitle(chat.title)); setRenaming(chat.id); }}><Pencil size={15}/></button>
          <button className="icon danger" type="button" aria-label="Удалить задание" title="Удалить задание" disabled={generating || pending}
            onClick={deleteChat}><Trash2 size={15}/></button>
          {openOptions}
        </div>
      </div>
      {renaming === chat.id && <form className="row wrap" onSubmit={(event) => { event.preventDefault(); saveTitle(); }}>
        <input autoFocus aria-label="Название задания" value={draftTitle} maxLength={80}
          onChange={(event) => setDraftTitle(event.target.value)}
          onKeyDown={(event) => { if (event.key === 'Escape') setRenaming(''); }}/>
        <button className="button compact primary" type="submit">Сохранить</button>
        <button className="button compact" type="button" onClick={() => setRenaming('')}>Отмена</button>
      </form>}
    </div> : null;

  const toolbar = <div className="agent-toolbar">
    <div className="row wrap">
      <button className="button primary compact" disabled={!canSend} onClick={() => void send()}><ArrowUp size={16}/>{assignmentInput?.submitLabel ?? 'Запустить'}</button>
      {generating && <button className="button compact" disabled={pending || view?.status === 'stopping'} onClick={() => void command('/cancel')}><Square size={14}/>Остановить</button>}
    </div>
  </div>;

  return <section className={'panel agent-panel' + (historyKey ? ' progul-chat' : '')}>
    {!historyKey && <div className="section-title row between"><div className="row"><div className="section-icon"><Bot size={19}/></div><h2>Прогул</h2></div>{openOptions}</div>}
    {historyKey && chatSidebar && createPortal(<div className="chat-sidebar">
      <div className="row between">
        <h2>Задания</h2>
        <button className="icon" type="button" aria-label="Новое задание" title="Новое задание"
          disabled={generating || pending} onClick={createChat}><Plus size={16}/></button>
      </div>
      <ul aria-label="Задания Прогула">{chats.map((item) => <li key={item.id}>
        <button type="button" aria-current={item.id === chat.id ? 'true' : undefined} title={assignmentTitle(item.title)}
          disabled={generating || pending} onClick={() => switchChat(item.id)}>
          <ClipboardList size={14} aria-hidden="true"/><span>{assignmentTitle(item.title)}</span>
        </button>
      </li>)}</ul>
    </div>,chatSidebar)}
    {chatHeader && header ? createPortal(header,chatHeader) : header}
    {historyKey ? <div className="assignment-workspace">
      <section className="assignment-sheet" aria-labelledby="assignment-heading">
        <header className="row">
          <span className="section-icon"><ClipboardList size={22} aria-hidden="true"/></span>
          <h2 id="assignment-heading">Что поручим Прогулу?</h2>
        </header>
        {assignmentOptions}
        <div className={'assignment-compose' + (assignmentInput ? ' assignment-compose-optional' : '')}>
          <label htmlFor="assignment-description">{assignmentInput?.label ?? 'Задание'}</label>
          {input}
          {toolbar}
        </div>
      </section>
      <aside className="assignment-progress" aria-label="Ход работы">
        <h3>Ход работы</h3>
        {!optionsOpen && connectionNotice}
        {!pending && view?.status === 'stopped' && <p className="muted" role="status">Задание остановлено.</p>}
        {!pending && !generating && !!visibleAnswer && answerAction?.(visibleAnswer,chat.id)}
        {assignmentStatus}
        {lastAssignment ? <details className="assignment-source" key={chat.id + ':' + turns.length}>
          <summary>Текст последнего задания</summary>
          <pre>{lastAssignment}</pre>
        </details> : <p className="muted">Результаты появятся в разделе «На проверку».</p>}
      </aside>
    </div> : <>
    <div className="chat-log">
    {!optionsOpen && connectionNotice}
    {turns.map((turn,index) => <div className={'agent-output assistant-turn ' + (turn.role === 'Ты' ? 'assistant-user' : '')} key={index}>
      {turn.role === 'Ассистент' ? replyName : !historyKey && <small>{turn.role}</small>}
      <LongText text={turn.text}/>
    </div>)}
    {generating && !view?.text && <p className="muted">Прогул готовит ответ…</p>}
    {!!visibleAnswer && <div className="agent-output">
      {replyName}
      {generating && displayAnswer ? <pre>Готовлю ответ…</pre> : <LongText text={shownAnswer}/>}
      {apply && view?.status === 'done' && <button className="button" disabled={pending}
        onClick={() => apply(visibleAnswer, view.turnModel ?? null)}><Check size={17}/>{applyLabel}</button>}
      {!pending && !generating && answerAction?.(visibleAnswer, chat.id)}
    </div>}
    </div>
    <div className="agent-composer">{input}{toolbar}</div>
    </>}
    {optionsOpen && <Modal title="Настройки агента" close={() => { setOptionsOpen(false); settingsButton.current?.focus(); }}>
      {outputField}
      {connectionNotice}
      <div className="agent-controls">
        <Field label="Подключение"><Dropdown value={provider} disabled={generating || connecting || pending} onChange={(agent) => {
          if (agent === provider) return;
          autoStarted.current.delete(chat.id);
          if (chat.session) void api('/agents/sessions/' + chat.session.id, 'DELETE').catch(() => {});
          detach();
          update((item) => ({...item, provider:agent, session:undefined}));
        }} choices={agents.map((agent) => ({value:agent.id,label:agentName(agent)}))}/></Field>
        {!ready && !generating && !pending && <button className="button" type="button" onClick={() => void start()} disabled={!available || connecting}>Подключить</button>}
        {view?.options.map((option) => {
          const model = option.category === 'model' || option.id === 'model';
          return <Field key={option.id} label={model ? 'Идентификатор модели' : option.name}>
            <Dropdown value={option.currentValue ?? ''} disabled={pending || !ready} search={model} allowCustom={model && apiMode}
              onChange={(value) => { if (value !== option.currentValue) void command('/options',{id:option.id,value}); }}
              choices={option.options.flatMap((choice: Fields) => Array.isArray(choice.options)
                ? choice.options.map((item: Fields) => ({value:item.value,label:item.name,group:choice.name}))
                : [{value:choice.value,label:choice.name}])}/>
          </Field>;
        })}
      </div>
      {apiMode && <details className="provider-settings" open={!settings?.configured}>
        <summary>Настройки API</summary>
        <Field label="Адрес API"><input value={form.baseUrl} disabled={saving} spellCheck={false}
          placeholder="https://routerai.ru/api/v1" onChange={(event) => setForm({...form,baseUrl:event.target.value})}/></Field>
        <Field label="Идентификатор модели"><Dropdown value={form.model} disabled={saving} search allowCustom
          choices={(settings?.models ?? selected?.models ?? []).map((model) => ({value:model,label:model}))}
          onChange={(model) => setForm({...form,model})}/></Field>
        <Field label="Токен" hint={settings?.tokenSource === 'env' ? 'Уже настроен.'
          : settings?.tokenSource === 'stored' ? 'Сохранён.' : undefined}>
          <input type="password" autoComplete="off" spellCheck={false} value={form.token} disabled={saving}
            onChange={(event) => setForm({...form,token:event.target.value})}/></Field>
        <div className="row wrap">
          <button className="button compact" disabled={saving} onClick={() => void saveProvider()}>Сохранить</button>
          <button className="button compact" disabled={saving} onClick={() => void loadModels()}>Загрузить модели</button>
          {settings?.tokenSource === 'stored' && <button className="link" type="button" disabled={saving} onClick={() => void forgetToken()}>Удалить сохранённый токен</button>}
        </div>
      </details>}
    </Modal>}
  </section>;
}
