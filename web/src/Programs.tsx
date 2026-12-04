import { useEffect, useRef, useState } from 'react';
import { Archive, ArrowLeft, ArrowUpRight, CalendarDays, Camera, Circle, Copy, FilePenLine, MapPin, Plus, Save, Search, Trash2 } from 'lucide-react';
import { api, demo, type Draft, type Fields, labels, message, type ProgramKind, safeUrl, saveDraft, type Service } from './api';
import { Dropdown, Empty, Field, HistoryButton, Modal, Notice } from './components';
import { AgentPanel } from './AgentPanel';
import { cmsPhotoId, Gallery, move, type Picture, PhotoRows, UploadPhoto } from './PhotoEditor';
import { ProgramSection } from './ProgramSection';
import { prepareProgramPlan, programAgentFormat, programFields, type ProgramPlan } from './programAgent';

export type Selection = { kind: ProgramKind; id?: number; demo?: Fields; draft?: Draft };
type ProgramRow = { id: number | string; kind: ProgramKind; name: string; duration?: string; isActive?: boolean };
const EDIT_KEYS = ['name','shortDescription','description','productCard','priceFrom','age','pageId','pagesAdditionalId','excursionTypeId','isActive','isArchive','tagsId','seo','comment','photosId','duration','programByDays'];

export function ProgramCatalog({ service, drafts, select, heading = 'Каталог программ' }: {
  service: Service; drafts: Draft[]; select: (selection: Selection) => void; heading?: string;
}) {
  const [filter, setFilter] = useState<'all' | ProgramKind>('all');
  const [scope, setScope] = useState<'catalog' | 'drafts'>('catalog');
  const [search, setSearch] = useState('');
  const [status, setStatus] = useState('all');
  const [remote, setRemote] = useState<ProgramRow[]>([]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [reload, setReload] = useState(0);
  const [page, setPage] = useState(1);
  const [newProgram, setNewProgram] = useState(false);
  const local = drafts.filter((entry) => entry.kind === 'tour' || entry.kind === 'excursion');
  useEffect(() => {
    if (!service.connected) return;
    let active = true;
    setBusy(true);
    setError('');
    const types: ProgramKind[] = filter === 'all' ? ['excursion','tour'] : [filter];
    Promise.allSettled(types.map(async (kind) => (await api<Omit<ProgramRow, 'kind'>[]>('/cms/programs/' + kind)).map((row) => ({...row,kind}))))
      .then((results) => {
        if (!active) return;
        setRemote(results.flatMap((result) => result.status === 'fulfilled' ? result.value : []));
        const failed = results.find((result) => result.status === 'rejected');
        if (failed?.status === 'rejected') setError(message(failed.reason));
      }).finally(() => { if (active) setBusy(false); });
    return () => { active = false; };
  }, [service.connected, filter, reload]);

  const data: ProgramRow[] = service.connected ? remote : demo;
  const items = data.filter((row) => (filter === 'all' || row.kind === filter)
    && (status === 'all' || (status === 'active' ? row.isActive === true : row.isActive !== true))
    && (String(row.name).toLocaleLowerCase('ru').includes(search.trim().toLocaleLowerCase('ru')) || String(row.id) === search.trim()));
  const displayed = items.slice((page - 1) * 24,page * 24);
  const resultDrafts = local.filter((draft) => (filter === 'all' || draft.kind === filter) && draft.title.toLowerCase().includes(search.trim().toLowerCase()));

  return <>
    <header className="page-head">
      <h1>{heading}</h1>
      <button className="button primary" onClick={() => setNewProgram(true)}><Plus size={18}/>Новая программа</button>
    </header>
    <div className="catalog-nav">
      <div className="segmented" role="group" aria-label="Список программ">
        <button className={scope === 'catalog' ? 'active' : ''} aria-pressed={scope === 'catalog'} onClick={() => { setScope('catalog'); setPage(1); }}>Каталог</button>
        <button className={scope === 'drafts' ? 'active' : ''} aria-pressed={scope === 'drafts'} onClick={() => { setScope('drafts'); setPage(1); }}>Черновики <span>{local.length}</span></button>
      </div>
    </div>
    <div className="filters">
      <label className="search"><Search size={19}/><input aria-label="Поиск по названию или ID" placeholder="Поиск по названию или ID" value={search} onChange={(e) => { setSearch(e.target.value); setPage(1); }}/></label>
      <div className="segmented" role="group" aria-label="Тип программы">
        {(['all','excursion','tour'] as const).map((kind) => <button key={kind} className={filter===kind?'active':''} aria-pressed={filter === kind} onClick={() => { setFilter(kind); setPage(1); }}>{kind==='all'?'Все':kind==='tour'?'Туры':'Экскурсии'}</button>)}
      </div>
      {service.connected && scope === 'catalog' && <Dropdown aria-label="Статус программы" value={status} onChange={(value) => {setStatus(value);setPage(1);}}
        choices={[{value:'all',label:'Все статусы'},{value:'active',label:'Опубликованы'},{value:'inactive',label:'Не опубликованы'}]}/>}
    </div>
    {scope==='drafts' ? (resultDrafts.length ? <div className="list-panel">{resultDrafts.map((draft) => <button className="list-entry" key={draft.id} onClick={() => select({ kind:draft.kind as ProgramKind,draft })}>
      <span className="list-icon"><FilePenLine size={20}/></span><span className="grow"><strong>{draft.title}</strong><small>{labels[draft.kind]} · версия {draft.revision}</small></span><ArrowUpRight size={18}/>
    </button>)}</div> : <Empty>Черновики программ не найдены.</Empty>) : <>
      <Notice busy={busy} error={error}/>
      {error && <button className="button" onClick={() => setReload(reload + 1)}>Обновить список</button>}
      {!busy && displayed.length > 0 && (service.connected ? <div className="list-panel">{displayed.map((row) => <button className="list-entry" key={row.kind + row.id} onClick={() => select({kind:row.kind,id:Number(row.id)})}>
        <span className="list-icon">{row.kind==='tour'?<CalendarDays size={20}/>:<MapPin size={20}/>}</span><span className="grow"><strong>{row.name || 'Без названия'}</strong><small>{[labels[row.kind as ProgramKind], row.duration, '#' + row.id].filter(Boolean).join(' · ')}</small></span>
        <span className={'tag ' + (row.isActive ? 'mint' : '')}><Circle size={8} fill="currentColor"/>{row.isActive ? 'Опубликована' : 'Не опубликована'}</span><ArrowUpRight size={18}/>
      </button>)}</div> : <div className="program-grid">{displayed.map((row) => <button className="program-card" key={row.id} onClick={() => select({kind:row.kind,demo:row})}>
        <div className="program-card-content"><h3>{row.name}</h3><p>{[labels[row.kind], row.duration].filter(Boolean).join(' · ')}</p><span className="card-link"><ArrowUpRight size={17}/></span></div>
      </button>)}</div>)}
      {!busy && !error && !displayed.length && <Empty>Программы не найдены. Измени поиск или фильтры.</Empty>}
      {!busy && items.length>24 && <div className="pager"><button className="button" disabled={page===1} onClick={() => setPage(page-1)}>Назад</button><span>Страница {page} из {Math.ceil(items.length/24)}</span><button className="button" disabled={page*24>=items.length} onClick={() => setPage(page+1)}>Дальше</button></div>}
    </>}
    {newProgram && <Modal title="Новая программа" close={() => setNewProgram(false)}><div className="choice-list">
      <button className="button" onClick={() => select({kind:'excursion'})}><MapPin size={20}/>Экскурсия</button>
      <button className="button" onClick={() => select({kind:'tour'})}><CalendarDays size={20}/>Тур</button>
    </div></Modal>}
  </>;
}

function selectFields(entity: Fields, kind: ProgramKind) {
  return Object.fromEntries(EDIT_KEYS.filter((key) => entity[key] !== undefined && (kind === 'tour' || !['duration','programByDays'].includes(key)))
    .map((key) => [key, entity[key]]));
}

function same(a: unknown, b: unknown) { return JSON.stringify(a ?? null) === JSON.stringify(b ?? null); }

function difference(fields: Fields, base: Fields) {
  return Object.fromEntries(Object.entries(fields).filter(([key,value]) => !same(value,base[key])));
}

function parsePrice(value: unknown): number | null | undefined {
  const input = String(value ?? '').trim();
  if (!input) return null;
  const amount = input.match(/^(\d+|\d{1,3}(?:\s\d{3})+)\s*(?:₽|руб\.?)?$/iu)?.[1];
  if (!amount) return undefined;
  const price = Number(amount.replace(/\s/gu, ''));
  return Number.isSafeInteger(price) ? price : undefined;
}

function remoteAttachments(photos: Picture[]) {
  return photos.flatMap((photo) => {
    const id = cmsPhotoId(photo.id);
    return id ? [{ id, isShowOnPage: !!photo.isShowOnPage }] : [];
  });
}

function photosFrom(entity: Fields): Picture[] {
  const ids = Array.isArray(entity.photosId) ? entity.photosId : [];
  const photos = Array.isArray(entity.photos) ? entity.photos : [];
  return ids.map((attachment: Fields) => ({
    ...(photos.find((photo: Picture) => String(photo.id) === String(attachment.id)) ?? {}), ...attachment,
  }));
}

export function ProgramEditor({ selection, service, drafts, onSaved, back, prepareMaterial, assistantOnly }: {
  selection: Selection; service: Service; drafts: Draft[]; onSaved: () => void; back: () => void;
  assistantOnly: boolean;
  prepareMaterial: (kind: 'article' | 'dzen' | 'photos', context: { title: string; body: Fields }) => void;
}) {
  const kind = selection.kind;
  const [originalDraft] = useState(() => selection.draft ?? (selection.id
    ? drafts.find((entry) => entry.kind === kind && entry.body.cmsId === selection.id)
    : undefined));
  const [draft, setDraft] = useState(originalDraft);
  const [remoteId, setRemoteId] = useState<number | undefined>(selection.id ?? originalDraft?.body.cmsId);
  const [base, setBase] = useState<Fields>(originalDraft?.body.base ?? {});
  const [fields, setFields] = useState<Fields>(originalDraft
    ? { name: originalDraft.title, ...originalDraft.body.fields } : selectFields(selection.demo || {},kind));
  const [photos, setPhotos] = useState<Picture[]>(originalDraft?.body.photos ?? []);
  const [editorTab, setTab] = useState('general');
  const tab = assistantOnly ? 'assistant' : editorTab;
  const [sectionOpened, setSectionOpened] = useState(false);
  const [siteUrl, setSiteUrl] = useState<string>(originalDraft?.body.siteUrl ?? '');
  const [error, setError] = useState('');
  const [success, setSuccess] = useState('');
  const [busy, setBusy] = useState(!!selection.id);
  const waiting = useRef(false);
  const [gallery, setGallery] = useState(false);
  const [compare, setCompare] = useState(false);
  const [pages, setPages] = useState<Fields[]>([]);
  const [agentPlan, setAgentPlan] = useState<ProgramPlan>();
  const [sectionVersion, setSectionVersion] = useState(0);
  const [model, setModel] = useState<string | null>(originalDraft?.body.model ?? null);
  const [saved, setSaved] = useState(true);

  useEffect(() => {
    if (!selection.id) return;
    let active = true;
    api<Fields>('/cms/programs/' + kind + '/' + selection.id).then((response) => {
      if (!active) return;
      const entity = response.entity;
      setSiteUrl(safeUrl(response.siteUrl, true));
      if (!originalDraft) {
        setBase(entity);
        setFields(selectFields(entity,kind));
        setPhotos(photosFrom(entity));
      }
    }).catch((e) => { if (active) setError(message(e)); }).finally(() => { if (active) setBusy(false); });
    return () => { active = false; };
  }, [kind, selection.id, originalDraft]);

  function change(key: string, value: unknown) { setFields((old) => ({ ...old,[key]:value })); setSaved(false); }
  function addPhoto(photo: Picture) {
    if (!photos.some((item) => String(item.id) === String(photo.id))) {
      setPictureRows([...photos,{...photo,isShowOnPage:true}]);
    }
    setGallery(false);
  }
  function setPictureRows(value: Picture[]) {
    const next = remoteAttachments(value);
    if (!same(remoteAttachments(photos),next)) {
      change('photosId',next);
    }
    setPhotos(value);
    setSaved(false);
  }

  const price = parsePrice(fields.priceFrom);
  const priceError = price === undefined ? 'Укажи цену в целых рублях, например 2 500 ₽.' : '';
  const preparedFields = 'priceFrom' in fields ? { ...fields, priceFrom: price } : fields;
  const changes = difference(preparedFields, base);
  const title = String(fields.name ?? '');
  const body = { fields:preparedFields, photos, cmsId:remoteId, base, model, siteUrl };
  const recent = { title: title || 'Новый материал', body: { source:siteUrl, notes:[fields.shortDescription,fields.description].filter(Boolean).join('\n\n') } };

  async function save(copy = false) {
    if (!title.trim()) throw new Error('Укажи название программы');
    if (priceError) throw new Error(priceError);
    const entry = await saveDraft({kind,title:copy ? title + ' (копия)' : title,body:copy ? {...body, base:{}, siteUrl:'', cmsId:undefined, fields:{...preparedFields,name:title+' (копия)',isActive:false}} : body}, copy ? undefined : draft);
    if (!copy) { setDraft(entry); setSaved(true); }
    onSaved();
    return entry;
  }

  async function perform(task: () => Promise<void>) {
    if (waiting.current) return;
    waiting.current = true;
    setError(''); setSuccess(''); setBusy(true);
    try { await task(); } catch (e) { setError(message(e)); }
    finally { waiting.current = false; setBusy(false); }
  }

  async function write() {
    await perform(async () => {
      if (priceError) throw new Error(priceError);
      if (!remoteId && !window.confirm('Создать новую неопубликованную программу в админке?')) return;
      await writeCard(body);
    });
  }

  async function writeCard(candidate: typeof body) {
    const candidateChanges = difference(candidate.fields, base);
    if (remoteId && !Object.keys(candidateChanges).length) return;
    let entry = draft;
    let entity: Fields;
    let id = remoteId;
    if (id) {
      entity = await api<Fields>('/cms/programs/' + kind + '/' + id, 'PATCH', { base, changes:candidateChanges });
    } else {
      entry = await saveDraft({kind,title:candidate.fields.name,body:candidate}, entry);
      setDraft(entry);
      const response = await api<Fields>('/cms/programs/create/' + entry.id, 'POST');
      entity = response.entity;
      id = response.id;
      setRemoteId(id);
    }
    const latest = selectFields(entity,kind);
    setBase(entity);
    setFields(latest);
    setPhotos(candidate.photos);
    setModel(candidate.model);
    setDraft(await saveDraft({kind,title:entity.name,body:{...candidate,cmsId:id,base:entity,fields:latest}},entry));
    setSaved(true);
    setCompare(false);
    setSuccess(remoteId ? 'Изменения сохранены и перечитаны из админки' : 'Черновик создан в админке · #' + id);
    onSaved();
  }

  const text = (key: string, label: string, rows = 1) => <Field label={label} key={key}>{rows>1
    ? <textarea rows={rows} value={fields[key] ?? ''} onChange={(e) => change(key,e.target.value)}/>
    : <input value={fields[key] ?? ''} onChange={(e) => change(key,e.target.value)}/>}</Field>;
  const numeric = (key: string, label: string) => <Field label={label}><input type="number" min={1} value={fields[key] ?? ''} onChange={(e) => change(key,e.target.value===''?null:Number(e.target.value))}/></Field>;
  const ids = (key: string, label: string) => <IdField label={label} values={fields[key] ?? []} update={(value) => change(key,value)}/>;
  const days: string[] = Array.isArray(fields.programByDays) ? fields.programByDays : [];
  const cmsWritable = service.connected && (remoteId ? service.writes.includes('program.update') : service.writes.includes('program.create'));
  const photoWrite = !('photosId' in changes) || !remoteId || service.writes.includes('program.photos');
  const sectionId = service.connected ? remoteId : undefined;
  const agentBody: typeof body | undefined = agentPlan ? {
    ...body,
    fields: {...preparedFields, ...agentPlan.fields, ...(agentPlan.photos ? {photosId:remoteAttachments(agentPlan.photos)} : {})},
    photos:agentPlan.photos ?? photos, model:agentPlan.model,
  } : undefined;
  const agentChanges = agentBody ? difference(agentBody.fields, base) : {};
  const agentCanWrite = cmsWritable && (!remoteId || !('photosId' in agentChanges) || service.writes.includes('program.photos'));

  async function applyAgentPlan(send: boolean) {
    if (!agentPlan || !agentBody || (send && !agentCanWrite)) return;
    await perform(async () => {
      if (!agentBody.fields.name?.trim()) throw new Error('Укажи название программы');
      if (priceError && !('priceFrom' in agentPlan.fields)) throw new Error(priceError);
      if (!send) {
        if (agentPlan.operations.length) return;
        const entry = await saveDraft({kind,title:agentBody.fields.name,body:agentBody},draft);
        setDraft(entry);
        setFields(agentBody.fields);
        setPhotos(agentBody.photos);
        setModel(agentBody.model);
        setSaved(true);
        setAgentPlan(undefined);
        setSuccess('Правки Прогула сохранены в черновике');
        onSaved();
        return;
      }
      setAgentPlan(undefined);
      let completed = 0;
      let expected = agentPlan.operations.length;
      try {
        if (!remoteId || Object.keys(agentChanges).length) {
          expected++;
          await writeCard(agentBody);
          completed++;
        }
        for (const operation of agentPlan.operations) {
          const result = await api<Picture>(operation.path, 'PATCH', {base:operation.base,changes:operation.changes});
          if ('meta' in operation.changes) setPhotos((current) => current.map((photo) =>
            String(photo.id) === String(result.id) ? { ...photo, meta:result.meta } : photo));
          completed++;
        }
      } catch (failure) {
        throw new Error(`Админка подтвердила ${completed} из ${expected} операций. ${message(failure)}. Сверь карточку перед повторной отправкой.`);
      } finally {
        if (agentPlan.operations.length) setSectionVersion((version) => version + 1);
      }
      setSuccess('Правки Прогула сохранены в админке');
    });
  }

  return <>
    <button className="button ghost back" onClick={() => { if (saved || window.confirm('Вернуться без сохранения изменений?')) back(); }}><ArrowLeft size={17}/>К программам</button>
    <header className="editor-head"><div><span className="tag mint">{labels[kind]}{remoteId ? ' · #' + remoteId : ''}</span><h1>{title || 'Новая программа'}</h1></div>
      <div className="row wrap">
        {siteUrl && <a className="button" href={siteUrl} target="_blank" rel="noreferrer"><ArrowUpRight size={17}/>На сайте</a>}
        <button className="button" disabled={busy || !title.trim()} onClick={() => void perform(async () => { await save(true); setSuccess('Копия появилась в черновиках'); })}><Copy size={17}/>Копировать</button>
        {draft && <HistoryButton draft={draft} restore={(_title,value) => { setFields(value.fields); setPhotos(value.photos ?? []); setSaved(false); }}/>}
      </div>
    </header>
    <Notice error={error} success={success} busy={busy}/>
    <div className={tab === 'assistant' ? 'editor-main' : 'editor-layout'}>
      <div className="editor-main">
        {!assistantOnly && <div className="tabs" role="group" aria-label="Поля карточки">
          {[['general','Основное'],...(kind==='tour'?[['days','По дням']]:[]),['seo','SEO'],['photos','Фото'],
            ...(sectionId ? [['section', kind === 'tour' ? 'Расписание' : 'Маршруты']] : [])].map(([id,label]) => <button key={id} className={tab===id?'active':''} aria-pressed={tab === id} onClick={() => {
              setTab(id);
              if (id === 'section') setSectionOpened(true);
            }}>{label}</button>)}
        </div>}
        {tab==='general' && <section className="panel">
          {text('name','Название')}
          <div className="form-grid">
            {kind==='tour' && text('duration','Длительность')}
            <Field label="Цена от, ₽" hint={priceError || undefined}>
              <input inputMode="numeric" aria-invalid={!!priceError} value={fields.priceFrom ?? ''} onChange={(event) => change('priceFrom',event.target.value)}/>
            </Field>
            {ids('age','Возрастные значения через запятую')}
          </div>
          {text('shortDescription','Краткое описание',3)}{text('description','Описание · HTML',7)}{text('productCard','Карточка продукта · HTML',3)}
          {text('comment','Внутренний комментарий',3)}
          <div className="form-grid">
            {numeric('pageId','ID страницы категории')}
            {kind==='excursion' && numeric('excursionTypeId','ID типа экскурсии')}
            {ids('pagesAdditionalId','Дополнительные страницы')}{ids('tagsId','ID тегов')}
          </div>
          {service.connected && <button className="button" onClick={() => void perform(async () => setPages(await api('/cms/pages')))}>Выбрать раздел админки</button>}
          {pages.length > 0 && <Field label="Страница категории"><Dropdown value={fields.pageId ?? ''} onChange={(value) => change('pageId',Number(value))} search
            choices={[{value:'',label:'Выбрать страницу'},...pages.map((p) => ({value:p.id,label:p.name + ' · #' + p.id}))]}/></Field>}
          <div className="row wrap"><label className="check"><input type="checkbox" checked={fields.isActive ?? false} onChange={(e) => change('isActive',e.target.checked)}/>Опубликована</label>
            <label className="check"><input type="checkbox" checked={fields.isArchive ?? false} onChange={(e) => change('isArchive',e.target.checked)}/>В архиве</label></div>
        </section>}
        {tab==='days' && <section className="panel">
          <div className="row between"><h2>Программа по дням</h2><button className="button" onClick={() => change('programByDays',[...days,''])}><Plus size={17}/>Добавить день</button></div>
          {days.map((day,index) => <div className="day" key={index}><div className="row between"><strong>День {index+1}</strong><div className="row">
            <button className="button compact" disabled={index===0} onClick={() => change('programByDays',move(days,index,-1))}>Выше</button>
            <button className="button compact" disabled={index===days.length-1} onClick={() => change('programByDays',move(days,index,1))}>Ниже</button>
            <button className="icon danger" aria-label="Убрать день" onClick={() => change('programByDays',days.filter((_,i) => i!==index))}><Trash2 size={17}/></button>
          </div></div><textarea rows={4} aria-label={'Программа дня '+(index+1)} value={day} onChange={(e) => change('programByDays',days.map((value,i) => i===index?e.target.value:value))}/></div>)}
          {!days.length && <Empty>Добавь первый день тура.</Empty>}
        </section>}
        {tab==='seo' && <section className="panel">
          {Object.entries({ h1:'H1',title:'Title',description:'Description',keywords:'Keywords',titleBreadcrumbs:'Название в хлебных крошках' }).map(([key,label]) => <Field key={key} label={label}>
            <textarea rows={key==='description'?3:1} value={fields.seo?.[key] ?? ''} onChange={(e) => change('seo',{...fields.seo,[key]:e.target.value})}/>
          </Field>)}
        </section>}
        {tab==='photos' && <section className="panel">
          <div className="row between wrap"><h2>Фото программы</h2><div className="row wrap">
            {service.connected && <button className="button" onClick={() => setGallery(true)}><Camera size={17}/>Из галереи админки</button>}
            <UploadPhoto local section="photos" service={service} choose={addPhoto}/>
            {service.connected && <UploadPhoto section="photos" service={service} choose={addPhoto}/>}
          </div></div>
          <PhotoRows photos={photos} set={setPictureRows} connected service={service}/>
          {photos.some((item) => !cmsPhotoId(item.id)) && <p className="muted">Локальные файлы остаются в черновике. На сайте используются фотографии из админки.</p>}
        </section>}
        {sectionId && sectionOpened && <div hidden={tab !== 'section'}>
          <ProgramSection key={sectionId + ':' + sectionVersion} kind={kind} programId={sectionId} writable={cmsWritable}/>
        </div>}
        {tab !== 'section' && tab !== 'assistant' && <div className="editor-actions">
          <button className="button primary" disabled={busy || !title.trim()} onClick={() => void perform(async () => { await save(); setSuccess('Черновик сохранён'); })}><Save size={17}/>Сохранить черновик</button>
          {cmsWritable && <button className="button" disabled={busy || !!priceError || !title.trim() || !photoWrite || (remoteId ? !Object.keys(changes).length : false)} onClick={() => remoteId ? setCompare(true) : void write()}>{remoteId?'Проверить и отправить в админку':'Создать черновик в админке'}</button>}
          {draft && <button className="button ghost danger" disabled={busy} onClick={() => void perform(async () => {
            if (!window.confirm('Удалить локальный черновик «'+title+'»?')) return;
            await api('/drafts/' + draft.id + '?revision=' + draft.revision,'DELETE'); onSaved(); back();
          })}><Trash2 size={17}/>Удалить черновик</button>}
        </div>}
        <div className="assistant-workspace" hidden={tab !== 'assistant'}>
          <AgentPanel kind={kind} instructionSuffix={programAgentFormat} applyLabel="Проверить правки"
          context={() => JSON.stringify({
            id:remoteId, kind, url:siteUrl, fields:preparedFields, allowedFields:programFields,
            photos:photos.map(({id, meta, isShowOnPage}) => ({id, meta, isShowOnPage})),
            sections:kind === 'tour' ? base.schedules : base.routes,
          })}
          apply={(answer,model) => void perform(async () => {
            setAgentPlan(await prepareProgramPlan(answer, model, {kind,id:remoteId,base,fields:preparedFields,photos,service}));
          })}/>
        </div>
      </div>
      {tab !== 'assistant' && <aside className="editor-aside">
        <div className="panel"><h2>Материалы по программе</h2>
          {(['article','dzen','photos'] as const).map((type) => <button className="button full" key={type} onClick={() => prepareMaterial(type,recent)}>{labels[type]}</button>)}
        </div>
        {remoteId && service.connected && service.writes.includes('program.refresh_page') && <div className="panel">
          <button className="button" disabled={busy} onClick={() => void perform(async () => {
            if (!window.confirm('Обновить на странице категории программу #' + remoteId + '?')) return;
            await api('/cms/programs/' + kind + '/' + remoteId + '/refresh-page','POST',{confirm:kind+'/'+remoteId});
            setSuccess('Админка подтвердила обновление страницы категории');
          })}>Обновить на странице категории</button>
        </div>}
        {remoteId && service.connected && service.writes.includes('program.delete') && <div className="panel"><button className="button danger" disabled={busy} onClick={() => void perform(async () => {
          if (window.prompt('Для удаления в админке введи номер карточки ' + remoteId) !== String(remoteId)) return;
          await api('/cms/programs/' + kind + '/' + remoteId,'DELETE',{confirm:kind+'/'+remoteId});back();
        })}><Archive size={17}/>Удалить в админке</button></div>}
      </aside>}
    </div>
    {gallery && <Gallery choose={addPhoto} close={() => setGallery(false)}/>}
    {agentPlan && <Modal title="Правки Прогула" close={() => setAgentPlan(undefined)}>
      <Notice error={error}/>
      <ul className="plain-list diff">
        {Object.entries(agentChanges).map(([key,value]) => <li key={key}>
          <strong>{programFields[key as keyof typeof programFields] ?? (key === 'photosId' ? 'Фото программы и их порядок' : key)}</strong>
          <del>{JSON.stringify(base[key] ?? null)}</del><ins>{JSON.stringify(value)}</ins>
        </li>)}
        {agentPlan.operations.map((operation) => <li key={operation.path}><strong>{operation.label}</strong>
          {Object.entries(operation.changes).map(([key,value]) => <div className="stack" key={key}>
            <small>{key}</small><del>{JSON.stringify(operation.base[key] ?? null)}</del><ins>{JSON.stringify(value)}</ins>
          </div>)}
        </li>)}
      </ul>
      <div className="row wrap">
        {!agentPlan.operations.length && <button className="button" disabled={busy} onClick={() => void applyAgentPlan(false)}>Сохранить черновик</button>}
        {agentCanWrite && <button className="button primary" disabled={busy} onClick={() => void applyAgentPlan(true)}>
          {remoteId ? 'Отправить правки в админку' : 'Создать черновик в админке'}
        </button>}
      </div>
    </Modal>}
    {compare && <Modal title="Изменения в админке" close={() => setCompare(false)}><ul className="plain-list diff">
      {Object.entries(changes).map(([key,value]) => <li key={key}><strong>{key}</strong><del>{JSON.stringify(base[key] ?? null)}</del><ins>{JSON.stringify(value)}</ins></li>)}
    </ul><button className="button primary" disabled={busy} onClick={() => void write()}>Отправить изменения</button></Modal>}
  </>;
}

export function IdField({ values, update, label }: { values: number[]; update: (values: number[]) => void; label: string }) {
  const [text,setText] = useState(values.join(', '));
  useEffect(() => {
    const normalized = values.join(', ');
    setText((previous) => same(parseIds(previous),values) ? previous : normalized);
  }, [values]);
  return <Field label={label}><input value={text} inputMode="numeric" onChange={(e) => { setText(e.target.value); update(parseIds(e.target.value)); }}/></Field>;
}

function parseIds(text: string) {
  return Array.from(new Set(text.split(/[,\s]+/).filter((v) => /^\d+$/.test(v)).map(Number).filter((v) => Number.isSafeInteger(v) && v>0)));
}
