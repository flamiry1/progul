import { useState } from 'react';
import { useSessionState } from './sessionState';
import { Download, MapPin } from 'lucide-react';
import { api, download, labels, message, safeUrl, saveDraft, type Draft, type Fields, type MaterialKind, type Service } from './api';
import { Dropdown, Field, Modal, Notice } from './components';
import { materialMarkdown, normalizeOptions } from './Materials';
import { imageSrc, photoCredit, photoShootingPlace, type Picture } from './PhotoEditor';

export const editorialTasks: MaterialKind[] = ['photos','dzen','article'];

export function isEditorialTask(kind: string): kind is MaterialKind {
  return editorialTasks.some((task) => task === kind);
}

const tasks: Record<MaterialKind,string> = {
  article: 'Подготовь статью для сайта по заданию. Верни {"title":"название","content":"HTML с H2/H3 без H1","anons":"анонс","seo":{"title":"","h1":"","description":"","keywords":"","titleBreadcrumbs":""},"parentPageId":123,"slug":"chpu","summary":"что готово"}. parentPageId указывай только если раздел однозначно подходит и есть в pages. Учти brief.rules, если приложено ТЗ.',
  dzen: 'Напиши готовую статью для Дзена. Верни {"title":"название","content":"полная статья в Markdown с подтверждёнными источниками","summary":"что готово"}.',
  photos: 'Выдели 1–3 конкретных поисковых запроса по теме. Верни {"title":"название подборки","photoQueries":["запрос"],"platform":"site","photoCount":3,"summary":"что ищем"}. platform — site или dzen по задаче. photoCount — сколько кадров просит пользователь (число, в том числе если указано прописью); пропусти поле, если количество не задано. Число запросов не равно числу кадров. Приложение само получит фото, ссылки и лицензии из фотобанков.',
};

export function materialTask(kind: MaterialKind) {
  return tasks[kind] + ' Работай по последнему сообщению, истории conversation и previousMaterial. Если тема или объект неясны, задай один конкретный вопрос в question. На информационные вопросы отвечай в answer. Не предлагай записи в админке из чата.';
}

export function hasMaterialResult(kind: MaterialKind, data?: Fields) {
  return !!data && !data.answer && !data.question && (kind === 'photos'
    ? Array.isArray(data.photoQueries) && data.photoQueries.some((query: unknown) => typeof query === 'string' && query.trim())
    : typeof data.content === 'string' && !!data.content.trim());
}

export async function materialPages() {
  return normalizeOptions(await api('/cms/pages'), ['name','title']);
}

export async function saveMaterialResult(kind: Exclude<MaterialKind,'photos'>, data: Fields, meta: {
  chatId: string; requestId: string; pages?: number[]; brief?: Fields;
}) {
  const title = [...(typeof data.title === 'string' && data.title.trim() || labels[kind])].slice(0,240).join('');
  const body: Fields = { assistantChat:meta.chatId, assistantRequest:meta.requestId };
  body.content = data.content;
  if (kind === 'article') {
    body.content = (await api<{html:string}>('/materials/preview','POST',{content:data.content})).html;
    if (!body.content.trim()) throw new Error('Прогул вернул пустую статью.');
    body.seo = Object.fromEntries(['title','h1','description','keywords','titleBreadcrumbs']
      .filter((key) => typeof data.seo?.[key] === 'string').map((key) => [key,data.seo[key]]));
    if (typeof data.anons === 'string') body.anons = data.anons;
    if (typeof data.slug === 'string' && /^[\p{L}\p{N}_-]{1,180}$/u.test(data.slug)) body.slug = data.slug;
    if (meta.pages?.includes(data.parentPageId)) body.parentPageId = data.parentPageId;
    if (meta.brief) body.brief = meta.brief;
    const report = await api<{warnings?:string[]}>('/materials/report','POST',{
      kind,content:body.content,seo:body.seo,briefRules:meta.brief?.rules,
    });
    body.reviewWarnings = report.warnings;
  }
  return saveDraft({kind,title,body});
}

export function MaterialReview({ draft:entry, service, refresh }: {
  draft: Draft; service: Service; refresh: () => Promise<void>;
}) {
  const [section,setSection] = useSessionState<number | undefined>('progulki.material.section.' + entry.id,() => undefined);
  const [pages,setPages] = useState<Awaited<ReturnType<typeof materialPages>>>();
  const [busy,setBusy] = useState(false);
  const [error,setError] = useState('');
  const [deleting,setDeleting] = useState<Draft>();
  const [receipt,setReceipt] = useState<{draftId:string; cmsId:number}>();
  async function remove(draft: Draft) {
    await perform(async () => {
      await api('/drafts/' + encodeURIComponent(draft.id) + '?revision=' + draft.revision,'DELETE');
      setDeleting(undefined);
      await refresh();
    });
  }

  const deleteDialog = deleting && <Modal title="Удалить результат?" close={() => { if (!busy) setDeleting(undefined); }}>
    <p>«{deleting.title}» будет удалён из Прогула.</p>
    <Notice error={error} busy={busy}/>
    <div className="row wrap">
      <button type="button" className="button" disabled={busy} onClick={() => setDeleting(undefined)}>Отмена</button>
      <button type="button" className="button primary" disabled={busy} onClick={() => void remove(deleting)}>Удалить</button>
    </div>
  </Modal>;
  const notice = deleting ? deleteDialog : <Notice error={error} busy={busy}/>;

  const {body,kind,title} = entry;
  const photos: Picture[] = Array.isArray(body.photos) ? body.photos : [];
  const content = typeof body.content === 'string' ? body.content : '';
  const cmsId = receipt?.draftId === entry.id ? receipt.cmsId : body.cmsId;
  const parent = section ?? body.parentPageId;
  const canSubmit = kind === 'article' && service.connected && service.writes.includes('article.create') && !cmsId && !body.cmsAttempted;

  async function perform(task: () => Promise<void>) {
    setBusy(true); setError('');
    try { await task(); } catch (failure) { setError(message(failure)); }
    finally { setBusy(false); }
  }

  async function send(draft: Draft) {
    const pending = {...draft.body,parentPageId:parent,cmsAttempted:true};
    const saved = await saveDraft({kind:'article',title:draft.title,body:pending},draft);
    try {
      const { id } = await api<{id:number}>('/cms/articles/create/' + saved.id,'POST');
      setReceipt({draftId:draft.id,cmsId:id});
      await saveDraft({kind:'article',title:draft.title,body:{...pending,cmsId:id}},saved);
    } finally { await refresh(); }
  }

  return <section className="panel">
    <h2>{title}</h2>
    {kind === 'article' && body.seo && <dl>
      {Object.entries(body.seo).map(([key,value]) => value ? <div key={key}><dt>{key}</dt><dd>{String(value)}</dd></div> : null)}
    </dl>}
    {!!body.reviewWarnings?.length && <details><summary>Замечания проверки</summary>
      <ul>{(body.reviewWarnings as string[]).map((warning,index) => <li key={index}>{warning}</li>)}</ul>
    </details>}
    {kind !== 'photos' && content && <details open><summary>Текст</summary>
      {kind === 'article' ? <iframe className="article-review-preview" title={title} sandbox=""
        srcDoc={'<meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src \'none\'; style-src \'unsafe-inline\'"><style>body{font:16px/1.6 system-ui;margin:16px;color:#29201c}</style>' + content}/>
        : <pre>{content}</pre>}
    </details>}
    {kind === 'photos' && typeof body.requestedPhotos === 'number' && <p className="muted">
      Прогул отобрал {photos.length} из {body.requestedPhotos} нужных кадров.
      {photos.length < body.requestedPhotos && ' В просмотренной выдаче подходящих кадров больше не нашлось.'}
    </p>}
    {kind === 'photos' && !photos.length && body.requestedPhotos == null && <p className="muted">По этим запросам кадры не нашлись.</p>}
    {!!photos.length && <div className="photo-grid">
      {photos.map((photo) => <article className="picture-card" key={photo.id}>
        <img src={imageSrc(photo)} alt={photo.title ?? ''} loading="lazy"/>
        <small>{photoCredit(photo)}{photo.license && ' · ' + photo.license}</small>
        {photoShootingPlace(photo) && <small className="photo-shooting-place"><MapPin size={13} aria-hidden="true"/>{photoShootingPlace(photo)}</small>}
        {safeUrl(photo.source) && <a href={safeUrl(photo.source)} target="_blank" rel="noreferrer">Источник</a>}
      </article>)}
    </div>}
    {canSubmit && <div className="stack">
      {pages ? <Field label="Раздел админки"><Dropdown search value={parent ?? ''} disabled={busy} placeholder="Выбрать раздел"
        choices={pages.map((page) => ({value:page.id,label:page.label}))}
        onChange={(value) => setSection(Number(value))}/></Field>
        : <button className="button" type="button" disabled={busy}
          onClick={() => void perform(async () => setPages(await materialPages()))}>{parent ? 'Сменить раздел' : 'Выбрать раздел админки'}</button>}
      {parent && <button className="button primary" type="button" disabled={busy} onClick={() => void perform(() => send(entry))}>
        Создать неопубликованную статью в админке
      </button>}
    </div>}
    {kind === 'article' && cmsId && <p>Черновик в админке · №{cmsId}</p>}
    {kind === 'article' && body.cmsAttempted && !cmsId && <p>Проверь результат отправки в журнале админки.</p>}
    <div className="row wrap">
      {kind !== 'article' && !body.checked && <button className="button" type="button" disabled={busy}
        onClick={() => void perform(async () => {
          await saveDraft({kind,title,body:{...body,checked:true}},entry);
          await refresh();
        })}>Отметить проверенным</button>}
      {!body.checked && <button type="button" className="button" disabled={busy}
        onClick={() => setDeleting(entry)}>Удалить</button>}
      {kind !== 'article' && body.checked && <span className="muted">Проверено</span>}
      <button type="button" className="button" disabled={busy} onClick={() => {
        if (kind === 'article') void perform(async () => {
          const { html } = await api<{html:string}>('/materials/preview','POST',{content});
          download(title + '.html',html,'text/html;charset=utf-8');
        });
        else download(title + '.md',materialMarkdown(title,body,photos),'text/markdown;charset=utf-8');
      }}>
        <Download size={16}/>Скачать {kind === 'article' ? 'HTML' : 'Markdown'}
      </button>
    </div>
    {notice}
  </section>;
}
