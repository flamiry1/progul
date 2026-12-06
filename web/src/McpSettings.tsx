import { useEffect, useState } from 'react';
import { Pencil, Plug, Plus, Trash2 } from 'lucide-react';
import { api, message } from './api';
import { Empty, Field, Modal, Notice } from './components';

type Transport = 'http' | 'sse' | 'stdio';
/** Заголовок или переменная окружения. Без value сервер оставляет сохранённое значение. */
type Pair = { name: string; set?: boolean; value?: string };
type Server = {
  id: string; name: string; transport: Transport; enabled: boolean;
  url: string; command: string; args: string[]; headers: Pair[]; env: Pair[];
};
type Settings = { builtin: boolean; servers: Server[]; tools: { name: string; title: string }[] };

/** Так в форме показано сохранённое значение секрета: строку можно оставить как есть. */
const MASK = '••••••';
const transports: { value: Transport; label: string }[] = [
  { value: 'http', label: 'HTTP' },
  { value: 'sse', label: 'SSE' },
  { value: 'stdio', label: 'Команда (stdio)' },
];

const blank: Server = { id: '', name: '', transport: 'http', enabled: true, url: '', command: '', args: [], headers: [], env: [] };

/** Секреты уходят на сервер только именем, если их не меняли. */
function payload(servers: Server[]) {
  return servers.map((server) => ({
    ...server,
    headers: server.headers.map(({ name, value }) => value === undefined ? { name } : { name, value }),
    env: server.env.map(({ name, value }) => value === undefined ? { name } : { name, value }),
  }));
}

function pairsText(pairs: Pair[], separator: string) {
  return pairs.map((pair) => pair.name + separator + (pair.value ?? (pair.set ? MASK : ''))).join('\n');
}

function parsePairs(text: string, separator: string): Pair[] {
  return text.split('\n').map((line) => line.trim()).filter(Boolean).map((line) => {
    const index = line.indexOf(separator);
    const name = (index === -1 ? line : line.slice(0, index)).trim();
    const value = index === -1 ? '' : line.slice(index + separator.length).trim();
    return value === MASK ? { name } : { name, value };
  });
}

export function McpSettings() {
  const [settings, setSettings] = useState<Settings>();
  const [editing, setEditing] = useState<Server>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [success, setSuccess] = useState('');

  useEffect(() => {
    let active = true;
    void api<Settings>('/mcp/settings').then((value) => { if (active) setSettings(value); })
      .catch((failure) => { if (active) setError(message(failure)); });
    return () => { active = false; };
  }, []);

  async function store(next: { builtin: boolean; servers: Server[] }, done?: string) {
    setBusy(true); setError(''); setSuccess('');
    try {
      setSettings(await api<Settings>('/mcp/settings', 'PUT', { builtin: next.builtin, servers: payload(next.servers) }));
      if (done) setSuccess(done);
      return true;
    } catch (failure) {
      setError(message(failure));
      return false;
    } finally {
      setBusy(false);
    }
  }

  const servers = settings?.servers ?? [];

  return <section className="panel log-panel mcp-panel">
    <div className="row between wrap">
      <div className="section-title"><span className="section-icon"><Plug size={20}/></span><div>
        <h2>MCP-серверы Прогула</h2>
        <p>Инструменты, которые Прогул может вызывать сам. Изменения применяются к новым чатам и прогонам сценариев.</p>
      </div></div>
      <button className="button" disabled={busy || !settings} onClick={() => setEditing({ ...blank })}><Plus size={16}/>Добавить сервер</button>
    </div>
    <Notice error={error} success={success} busy={!settings && !error}/>
    {settings && <>
      <label className="mcp-row mcp-builtin">
        <input type="checkbox" checked={settings.builtin} disabled={busy}
          onChange={(event) => void store({ ...settings, builtin: event.target.checked })}/>
        <span className="mcp-row-body">
          <strong>Инструменты приложения</strong>
          <small>Только чтение. Пароль от админки агенту не передаётся.</small>
          <span className="mcp-tools">{settings.tools.map((tool) => <span key={tool.name} className="tag" title={tool.name}>{tool.title}</span>)}</span>
        </span>
      </label>
      {servers.length ? <ul className="plain-list mcp-list">{servers.map((server) => <li key={server.id} className="mcp-row">
        <input type="checkbox" checked={server.enabled} disabled={busy} aria-label={'Включить ' + server.name}
          onChange={(event) => void store({ ...settings, servers: servers.map((item) => item.id === server.id ? { ...item, enabled: event.target.checked } : item) })}/>
        <span className="mcp-row-body">
          <strong>{server.name} <span className="tag">{transports.find((item) => item.value === server.transport)?.label}</span></strong>
          <small>{server.transport === 'stdio' ? [server.command, ...server.args].join(' ') : server.url}</small>
        </span>
        <span className="icon-row">
          <button className="icon" title="Изменить" aria-label={'Изменить ' + server.name} disabled={busy} onClick={() => setEditing(server)}><Pencil size={16}/></button>
          <button className="icon danger" title="Удалить" aria-label={'Удалить ' + server.name} disabled={busy}
            onClick={() => void store({ ...settings, servers: servers.filter((item) => item.id !== server.id) }, 'Сервер удалён')}><Trash2 size={16}/></button>
        </span>
      </li>)}</ul> : <Empty>Внешних MCP-серверов пока нет. Добавьте, например, SE Ranking или Roistat по их MCP-адресу.</Empty>}
      <p className="muted">HTTP и SSE работают, только если агент их поддерживает, иначе такой сервер пропускается. Для Codex на Mac и подключения по API-токену MCP недоступен.</p>
    </>}
    {editing && settings && <ServerForm server={editing} busy={busy} close={() => setEditing(undefined)}
      save={async (server) => {
        const next = server.id ? servers.map((item) => item.id === server.id ? server : item) : [...servers, server];
        if (await store({ ...settings, servers: next }, 'Сервер сохранён')) setEditing(undefined);
      }}/>}
  </section>;
}

function ServerForm({ server, busy, close, save }: { server: Server; busy: boolean; close: () => void; save: (server: Server) => Promise<void> }) {
  const [name, setName] = useState(server.name);
  const [transport, setTransport] = useState<Transport>(server.transport);
  const [url, setUrl] = useState(server.url);
  const [command, setCommand] = useState(server.command);
  const [args, setArgs] = useState(server.args.join('\n'));
  const [headers, setHeaders] = useState(pairsText(server.headers, ': '));
  const [env, setEnv] = useState(pairsText(server.env, '='));
  const stdio = transport === 'stdio';

  return <Modal title={server.id ? 'MCP-сервер «' + server.name + '»' : 'Новый MCP-сервер'} close={close}>
    <form className="stack" onSubmit={(event) => {
      event.preventDefault();
      void save({
        ...server, name: name.trim(), transport,
        url: stdio ? '' : url.trim(),
        command: stdio ? command.trim() : '',
        args: stdio ? args.split('\n').map((line) => line.trim()).filter(Boolean) : [],
        headers: stdio ? [] : parsePairs(headers, ':'),
        env: stdio ? parsePairs(env, '=') : [],
      });
    }}>
      <Field label="Имя" hint="Латинские буквы, цифры, - и _. Агент увидит его в названиях инструментов.">
        <input value={name} maxLength={40} required pattern="[A-Za-z0-9_\-]+" onChange={(event) => setName(event.target.value)} placeholder="seranking"/>
      </Field>
      <div className="segmented" role="radiogroup" aria-label="Тип подключения">
        {transports.map((item) => <button key={item.value} type="button" role="radio" aria-checked={transport === item.value}
          className={transport === item.value ? 'active' : ''} onClick={() => setTransport(item.value)}>{item.label}</button>)}
      </div>
      {stdio ? <>
        <Field label="Команда" hint="Программа должна быть установлена там же, где работает Прогул (в контейнере).">
          <input value={command} required onChange={(event) => setCommand(event.target.value)} placeholder="npx"/>
        </Field>
        <Field label="Аргументы" hint="Каждый с новой строки.">
          <textarea rows={3} value={args} onChange={(event) => setArgs(event.target.value)} placeholder={'-y\n@example/mcp-server'}/>
        </Field>
        <Field label="Переменные окружения" hint={'По одной на строку: ИМЯ=значение. Сохранённые значения скрыты (' + MASK + '), такую строку можно не трогать.'}>
          <textarea rows={3} value={env} onChange={(event) => setEnv(event.target.value)} placeholder="API_KEY=…"/>
        </Field>
      </> : <>
        <Field label="Адрес" hint="https://…, для локального сервера можно http://127.0.0.1 или localhost.">
          <input type="url" value={url} required onChange={(event) => setUrl(event.target.value)} placeholder="https://example.com/mcp"/>
        </Field>
        <Field label="Заголовки" hint={'По одному на строку: Имя: значение. Сохранённые значения скрыты (' + MASK + '), такую строку можно не трогать.'}>
          <textarea rows={3} value={headers} onChange={(event) => setHeaders(event.target.value)} placeholder="Authorization: Bearer …"/>
        </Field>
      </>}
      <div className="row">
        <button type="button" className="button" onClick={close}>Отмена</button>
        <button className="button primary" disabled={busy}>Сохранить</button>
      </div>
    </form>
  </Modal>;
}
