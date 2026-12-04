import { useEffect, useRef, useState } from 'react';
import {
  ArrowLeft, ArrowUpRight, Camera, Download, FileCheck, FilePenLine, FileText, Plus, Save, Trash2, Upload,
} from 'lucide-react';
import {
  api, download, type Draft, escapeHtml, type Fields, labels, type MaterialKind, message, safeUrl, saveDraft,
  type Service, upload,
} from './api';
import { AgentPanel } from './AgentPanel';
import { Dropdown, Empty, Field, HistoryButton, Modal, Notice } from './components';
import { PhotoSearch, Gallery, imageSrc, type Picture, PhotoRows, UploadPhoto } from './PhotoEditor';
import { IdField } from './Programs';

const materialKinds = ['photos', 'dzen', 'article'] as const;
const materialTypes = {
  photos: { icon: Camera, description: 'Найти кадры и собрать подборку с указанием авторов и лицензий.' },
  dzen: { icon: FilePenLine, description: 'Написать статью, собрать источники и выгрузить текст в Markdown.' },
  article: { icon: FileText, description: 'Подготовить HTML и SEO, сверить статью с ТЗ и создать черновик в админке.' },
};
const seoFields = { h1: 'H1', title: 'Title', description: 'Description', keywords: 'Keywords' };

type MaterialSeed = { title: string; body: Fields };
type MaterialEditorProps = {
  kind: MaterialKind;
  initial?: MaterialSeed;
  draft?: Draft;
  service: Service;
  back: () => void;
  onSaved: () => void;
};
type BriefRules = {
  metrics: { label: string; min: number | null; max: number | null }[];
  keywords: { phrase: string; min: number | null; max: number | null; fields: string[] }[];
  questions: string[];
  competitors: string[];
};
type Brief = { name: string; text: string; sheets?: string[]; rules?: BriefRules };
type Option = { id: number; label: string };
type ArticleOptions = { pages?: Option[]; authors?: Option[]; faqs?: Option[] };
type CheckedSource = {
  url: string; status: 'checked' | 'error'; resolved?: string; h1?: string; excursionId?: number;
  message?: string; checkedAt: string;
};
type Report = {
  words: number; chars: number; h2: number; h3: number; paragraphs: number; images: number;
  keywords: { phrase: string; content: number; h1: number; headings: number; anchor: number; title: number; description: number; notes: string[] }[];
  warnings: string[];
};
const placementLabels: Record<string, string> = { content: 'текст', h1: 'H1', headings: 'H2–H3', anchor: 'анкор', title: 'Title', description: 'Description' };

function isMaterial(draft: Draft): draft is Draft & { kind: MaterialKind } {
  return materialKinds.some((kind) => kind === draft.kind);
}

export function MaterialBoard({ service, drafts, open }: {
  service: Service; drafts: Draft[]; open: (kind: MaterialKind, draft?: Draft) => void;
}) {
  const [filter, setFilter] = useState<MaterialKind | 'all'>('all');
  const entries = drafts.filter(isMaterial);
  const visible = entries.filter((entry) => filter === 'all' || entry.kind === filter);

  return <>
    <header className="page-head"><div>
      <h1>Материалы</h1>
      <p>Статьи, описания программ и документы: локальные черновики, фото и экспорт на сайт.</p>
    </div></header>
    <div className="material-grid">
      {materialKinds.map((kind) => {
        const { icon: Icon, description } = materialTypes[kind];
        return <section key={kind} className="panel">
          <div className="section-title"><div className="section-icon"><Icon size={20}/></div><div><h2>{labels[kind]}</h2></div></div>
          <p>{description}</p>
          {kind === 'article' && (!service.connected || !service.writes.includes('article.create')) &&
            <p className="muted">Доступны локальный черновик и экспорт HTML.</p>}
          <button className="button" aria-label={'Создать · ' + labels[kind]} onClick={() => open(kind)}><Plus size={17}/>Создать</button>
        </section>;
      })}
    </div>
    <div className="workspace-head"><h2>Локальные черновики</h2></div>
    <div className="tabs" role="group" aria-label="Тип черновика">
      {(['all', ...materialKinds] as const).map((kind) =>
        <button key={kind} className={filter === kind ? 'active' : ''} aria-pressed={filter === kind} onClick={() => setFilter(kind)}>
          {kind === 'all' ? 'Все' : labels[kind]}
        </button>)}
    </div>
    {visible.length ? <div className="list-panel">{visible.map((entry) => {
      const Icon = materialTypes[entry.kind].icon;
      return <button key={entry.id} className="list-entry" onClick={() => open(entry.kind, entry)}>
        <span className="list-icon"><Icon size={20}/></span>
        <span className="grow"><strong>{entry.title}</strong>
          <small>{labels[entry.kind]} · версия {entry.revision} · {new Date(entry.updated).toLocaleString('ru-RU')}</small>
        </span>
        {entry.kind === 'article' && positiveId(entry.body.cmsId) && <span className="tag mint">Админка #{entry.body.cmsId}</span>}
        <ArrowUpRight size={18}/>
      </button>;
    })}</div> : <Empty>В этом списке пока нет черновиков.</Empty>}
  </>;
}

function positiveId(value: unknown) {
  const number = typeof value === 'string' && /^\d+$/.test(value) ? Number(value) : value;
  return typeof number === 'number' && Number.isSafeInteger(number) && number > 0 ? number : undefined;
}

function fieldText(value: unknown) { return typeof value === 'string' ? value : ''; }

function sourceLines(value: unknown) {
  return fieldText(value).split('\n').map((line) => line.trim()).filter(Boolean);
}

function pictureTitle(photo: Picture) {
  return fieldText(photo.meta?.title) || photo.title || 'Фото #' + photo.id;
}

function pictureUrl(photo: Picture) {
  const cms = !!positiveId(photo.id);
  return [photo.srcBig, photo.src, photo.url, photo.srcSmall, photo.thumbnail].map((url) => safeUrl(url, cms)).find(Boolean) || '';
}

function pictureAttribution(photo: Picture) {
  const source = photo.source || fieldText(photo.meta?.source);
  const sourceUrl = safeUrl(source, !!positiveId(photo.id));
  const license = photo.license || (photo.license_url ? 'Лицензия' : '');
  return [
    { text: fieldText(photo.meta?.sourcePublic), url: '' },
    { text: photo.author || '', url: safeUrl(photo.author_url) },
    { text: photo.provider === 'pexels' ? 'Pexels' : photo.provider === 'unsplash' ? 'Unsplash' : sourceUrl ? 'Источник' : source, url: sourceUrl },
    { text: license, url: safeUrl(photo.license_url) },
  ].filter((item) => item.text);
}

function pictureHtml(photo: Picture) {
  const title = escapeHtml(pictureTitle(photo));
  const alt = escapeHtml(fieldText(photo.meta?.alt ?? pictureTitle(photo)));
  const caption = pictureAttribution(photo).map(({ text, url }) =>
    url ? '<a href="' + escapeHtml(url) + '">' + escapeHtml(text) + '</a>' : escapeHtml(text),
  ).join(' · ');
  return '<figure>\n  <img src="' + escapeHtml(pictureUrl(photo)) + '" alt="' + alt + '" title="' + title + '" loading="lazy">\n'
    + (caption ? '  <figcaption>' + caption + '</figcaption>\n' : '') + '</figure>';
}

function markdownText(value: string) {
  return value.replace(/[\\`*_{}\[\]<>#|!]/g, '\\$&').replace(/\r?\n/g, ' ');
}

function markdownLink(label: string, url: string) {
  return url ? '[' + markdownText(label) + '](<' + url.replace(/>/g, '%3E') + '>)' : markdownText(label);
}

function sourcesMarkdown(body: Fields) {
  const checks: CheckedSource[] = Array.isArray(body.sourceChecks) ? body.sourceChecks : [];
  const links = sourceLines(body.source).map((line) => {
    const url = safeUrl(line, true);
    const result = checks.find((item) => item.url === url && item.status === 'checked');
    const date = result ? ' · проверено ' + new Date(result.checkedAt).toLocaleDateString('ru-RU') : '';
    return '- ' + markdownLink(line, url) + date;
  });
  const notes = fieldText(body.notes).trim();
  return links.length || notes ? ['## Источники', links.join('\n'), notes].filter(Boolean).join('\n\n') : '';
}

function excursionBlock(id: number, title: string) {
  const link = '/site-excurspb-manage/#/entity/excursion/' + id + '/';
  const quote = (value: string) => encodeURIComponent(value).replace(/[!'()*]/g,
    (character) => '%' + character.charCodeAt(0).toString(16).toUpperCase());
  const item = quote(JSON.stringify({ targetType: 'excursion', targetId: id, link, sort: 100, title: quote(title) }))
    .replace(/%3A/g, ':').replace(/%2C/g, ',').replace(/%2F/g, '/').replace(/%23/g, '#');
  return '<div class="shortcode non-editable"><ul><li data-item="' + item + '">'
    + 'Экскурсия <a href="' + link + '" target="_blank" rel="noopener">' + escapeHtml(title) + '</a></li></ul></div>';
}

export function materialMarkdown(title: string, body: Fields, photos: Picture[]) {
  const content = fieldText(body.content).trim();
  const credits = photos.map((photo) => {
    const url = pictureUrl(photo);
    const original = url.startsWith('/media/') ? new URL(url, window.location.origin).href : url;
    const parts = [markdownLink(pictureTitle(photo), original)];
    if (String(body.coverPictureId) === String(photo.id)) parts.push('обложка');
    if (photo.width && photo.height) parts.push(photo.width + ' × ' + photo.height);
    parts.push(...pictureAttribution(photo).map(({ text, url }) => markdownLink(text, url)));
    if (photo.meta?.alt) parts.push('Alt — ' + markdownText(fieldText(photo.meta.alt)));
    return '- ' + parts.join(' · ');
  });
  return [
    /^#\s+/.test(content) ? '' : '# ' + markdownText(title),
    content,
    sourcesMarkdown(body),
    credits.length ? '## Фотографии\n\n' + credits.join('\n') : '',
  ].filter(Boolean).join('\n\n') + '\n';
}

function articleFromAgent(answer: string) {
  const blocks = [...answer.matchAll(/^[ \t]*(`{3,}|~{3,})[ \t]*(html)?[ \t]*\r?\n([\s\S]*?)\r?\n[ \t]*\1[ \t]*(?=\r?$)/gim)]
    .filter(([, , language, body]) => language || /^\s*</.test(body))
    .map(([, , , body]) => body.trim());
  if (blocks.length) return blocks.join('\n\n');
  if (/^\s*<(?:!doctype\b|\/?[a-z][\w-]*[\s>])/i.test(answer)) return answer.trim();
  return answer.trim().split(/\r?\n\s*\r?\n/).map((paragraph) =>
    '<p>' + escapeHtml(paragraph).replace(/\r?\n/g, '<br>') + '</p>',
  ).join('\n');
}

function structuredDataFromAgent(answer: string) {
  for (const [, data] of answer.matchAll(/^[ \t]*```[ \t]*(?:json-?ld|json)[ \t]*\r?\n([\s\S]*?)\r?\n[ \t]*```/gim)) {
    try {
      const value = JSON.parse(data);
      if (value['@context'] && (value['@type'] || value['@graph'])) return data.trim();
    } catch { /* The full answer remains available in the editor. */ }
  }
}

function rangeLabel(min: number | null, max: number | null) {
  return min !== null && max !== null ? min + '–' + max : min !== null ? 'от ' + min : max !== null ? 'до ' + max : '';
}

function BriefPreview({ rules }: { rules: BriefRules }) {
  if (!(rules.metrics.length || rules.keywords.length || rules.questions.length || rules.competitors.length)) return null;
  return <details>
    <summary>Распознанные требования</summary>
    {!!rules.metrics.length && <ul>{rules.metrics.map((rule, index) => <li key={index}>{rule.label} · {rangeLabel(rule.min, rule.max)}</li>)}</ul>}
    {!!rules.keywords.length && <ul className="plain-list">{rules.keywords.map((rule) => <li key={rule.phrase}><div>
      <strong>{rule.phrase}</strong>
      <small>{[rangeLabel(rule.min, rule.max), ...rule.fields.map((field) => placementLabels[field])].filter(Boolean).join(' · ')}</small>
    </div></li>)}</ul>}
    {!!rules.questions.length && <div><h3>Вопросы FAQ</h3><ul>{rules.questions.map((question) => <li key={question}>{question}</li>)}</ul></div>}
    {!!rules.competitors.length && <div><h3>Страницы конкурентов</h3><ul>{rules.competitors.map((url) => {
      const link = safeUrl(url);
      return <li key={url}>{link ? <a href={link} target="_blank" rel="noreferrer">{url}</a> : url}</li>;
    })}</ul></div>}
  </details>;
}

export function normalizeOptions(value: unknown, keys: string[]): Option[] {
  if (!Array.isArray(value)) throw new Error('Админка вернула справочник в неизвестном формате');
  const options = new Map<number, Option>();
  for (const row of value) {
    const id = positiveId(row?.id);
    if (!id) continue;
    const name = keys.map((key) => fieldText(row[key]).trim()).find(Boolean);
    options.set(id, { id, label: name ? name + ' · #' + id : '#' + id });
  }
  return [...options.values()];
}

function optionLabel(options: Option[] | undefined, id: unknown) {
  const selected = positiveId(id);
  return selected ? options?.find((option) => option.id === selected)?.label ?? '#' + selected : '—';
}

function selectedIds(value: unknown) {
  return Array.isArray(value)
    ? [...new Set(value.map(positiveId).filter((id): id is number => id !== undefined))]
    : [];
}

function numericInput(value: string, min = 0) {
  if (!/^\d+$/.test(value)) return null;
  const number = Number(value);
  return Number.isSafeInteger(number) && number >= min ? number : null;
}

function NumericField({ label, value, update, min = 0 }: {
  label: string; value: unknown; update: (value: number | null) => void; min?: number;
}) {
  return <Field label={label}><input type="number" min={min} step={1}
    value={typeof value === 'string' || typeof value === 'number' ? value : ''}
    onChange={(event) => update(numericInput(event.target.value, min))}/></Field>;
}

function OptionField({ label, value, update, options }: {
  label: string; value: unknown; update: (value: number | null) => void; options?: Option[];
}) {
  if (!options?.length) return <NumericField label={label + ' (ID)'} value={value} update={update} min={1}/>;
  const id = positiveId(value);
  return <Field label={label}><Dropdown value={id ?? ''} onChange={(value) => update(positiveId(value) ?? null)}
    search={options.length > 15} choices={[{value:'',label:'Выбрать'},...options.map((option) => ({value:option.id,label:option.label}))]}/></Field>;
}

function reportMetrics(report: Report, article: boolean) {
  const values: [string, number][] = [['Слова', report.words], ['Знаки', report.chars], ['H2', report.h2]];
  if (article) values.push(['H3', report.h3], ['Абзацы', report.paragraphs], ['Изображения', report.images]);
  return values;
}

function ReportView({ report, article }: { report: Report; article: boolean }) {
  const placementNotes = report.keywords.some((row) => row.notes.length > 0);
  return <>
    <div className="row wrap">{reportMetrics(report, article).map(([label, count]) => <span key={label} className="tag">{label} · {count}</span>)}</div>
    {article && <small className="muted">Отчёт считает тело HTML, включая FAQ в тексте. Отдельные поля H1 и SEO проверяются на вхождения.</small>}
    {report.warnings.length ? <ul>{report.warnings.map((warning) => <li key={warning}>{warning}</li>)}</ul>
      : !placementNotes && <p className="muted">По проверяемым параметрам отклонений нет.</p>}
    {report.keywords.length > 0 && <details open>
      <summary>Вхождения ключевых фраз</summary>
      <ul className="plain-list">{report.keywords.map((row, index) =>
        <li key={index}><div><strong>{row.phrase}</strong>
          <small>Текст · {row.content} / H1 · {row.h1} / H2–H3 · {row.headings} / Анкор · {row.anchor} / Title · {row.title} / Description · {row.description}</small>
          {row.notes.length > 0 && <small className="danger">{row.notes.join(' · ')}</small>}</div>
        </li>)}</ul>
    </details>}
  </>;
}

function reportMarkdown(title: string, body: Fields, report: Report, article: boolean) {
  const metrics = reportMetrics(report, article).map(([label, count]) => '- ' + label + ' — ' + count);
  const keywords = report.keywords.map((row) =>
    '- ' + markdownText(row.phrase) + ' — текст ' + row.content + ', H1 ' + row.h1 + ', H2–H3 ' + row.headings + ', анкор ' + row.anchor
      + ', Title ' + row.title + ', Description ' + row.description + (row.notes.length ? ' · ' + row.notes.join(', ') : ''),
  );
  const seo = Object.entries(seoFields).flatMap(([key, label]) => {
    const value = fieldText(body.seo?.[key]).trim();
    return value ? ['- ' + label + ' — ' + markdownText(value)] : [];
  });
  return [
    '# Отчёт по материалу «' + markdownText(title) + '»',
    metrics.join('\n'),
    report.warnings.length ? '## Замечания\n\n' + report.warnings.map((warning) => '- ' + warning).join('\n') : '',
    keywords.length ? '## Вхождения ключевых фраз\n\n' + keywords.join('\n') : '',
    article && seo.length ? '## SEO\n\n' + seo.join('\n') : '',
    sourcesMarkdown(body),
  ].filter(Boolean).join('\n\n') + '\n';
}

async function sanitize(content: string) {
  return (await api<{ html: string }>('/materials/preview', 'POST', { content })).html;
}

function validateCmsHtml(html: string) {
  const template = document.createElement('template');
  template.innerHTML = html;
  const { content } = template;
  if (!content.textContent?.trim()) throw new Error('Добавьте текст статьи.');
  const localImage = Array.from(content.querySelectorAll('img[src]')).some((image) => {
    const src = image.getAttribute('src') || '';
    try {
      const url = new URL(src, window.location.origin);
      return ['localhost', '127.0.0.1', '[::1]'].includes(url.hostname) && url.pathname.startsWith('/media/');
    } catch {
      throw new Error('Проверьте адреса изображений в HTML статьи.');
    }
  });
  if (localImage) throw new Error('Замените в HTML адреса локальных фото на адреса из галереи админки или публичные ссылки.');
}

export function MaterialEditor(props: MaterialEditorProps) {
  return <MaterialWorkspace key={props.kind + ':' + (props.draft?.id ?? 'new')} {...props}/>;
}

function MaterialWorkspace({ kind, initial, draft: existing, service, back, onSaved }: MaterialEditorProps) {
  const [draft, setDraft] = useState(existing);
  const [title, setTitle] = useState(existing?.title ?? initial?.title ?? '');
  const [body, setBody] = useState<Fields>(existing?.body ?? initial?.body ?? {});
  const [saved, setSaved] = useState(() => JSON.stringify({ title, body }));
  const [tab, setTab] = useState('content');
  const [photosOpened, setPhotosOpened] = useState(false);
  const [gallery, setGallery] = useState(false);
  const [selectedPhoto, setSelectedPhoto] = useState<string>();
  const [options, setOptions] = useState<ArticleOptions>({});
  const [preview, setPreview] = useState<{ content: string; html: string }>();
  const [report, setReport] = useState<{ key: string; value: Report }>();
  const [review, setReview] = useState<{ snapshot: MaterialSeed; html: string }>();
  const [error, setError] = useState('');
  const [success, setSuccess] = useState('');
  const [busy, setBusy] = useState(false);
  const action = useRef(false);
  const editor = useRef<HTMLTextAreaElement>(null);
  const cursor = useRef<{ content: string; end: number } | null>(null);
  const focusAt = useRef<number | null>(null);
  const cmsId = useRef(positiveId(body.cmsId));

  const article = kind === 'article';
  const photoTask = kind === 'photos';
  const content = fieldText(body.content);
  const photos: Picture[] = Array.isArray(body.photos) ? body.photos : [];
  const photo = photos.find((item) => String(item.id) === selectedPhoto) ?? photos[0];
  const platform = kind === 'dzen' || (photoTask && body.platform === 'dzen') ? 'dzen' : 'site';
  const coverId = positiveId(body.photoId);
  const cover = coverId ? photos.find((item) => positiveId(item.id) === coverId) : undefined;
  const faqsId = selectedIds(body.faqsId);
  const brief: Brief | undefined = body.brief;
  const canCreate = article && service.connected && service.writes.includes('article.create');
  const snapshot = { title, body };
  const dirty = JSON.stringify(snapshot) !== saved;
  const exportTitle = title.trim() || labels[kind];
  const reportInput = {
    kind, format: body.format, content, seo: body.seo, keyPhrases: body.keyPhrases, minChars: body.minChars, maxChars: body.maxChars,
    expectedHeadings: body.expectedHeadings, briefRules: brief?.rules,
  };
  const reportKey = JSON.stringify(reportInput);
  const currentReport = report?.key === reportKey ? report.value : undefined;

  useEffect(() => {
    if (tab !== 'content' || focusAt.current === null || !editor.current) return;
    editor.current.focus();
    editor.current.setSelectionRange(focusAt.current, focusAt.current);
    focusAt.current = null;
  }, [tab, content]);

  function change(key: string, value: unknown) {
    setBody((current) => ({ ...current, [key]: value }));
  }

  function goTo(next: string) {
    if (next === 'photos') setPhotosOpened(true);
    setTab(next);
  }

  async function perform(task: () => Promise<void>) {
    if (action.current) return;
    action.current = true;
    setBusy(true);
    setError('');
    setSuccess('');
    try { await task(); }
    catch (error) { setError(message(error)); }
    finally { action.current = false; setBusy(false); }
  }

  async function persist(values: MaterialSeed, previous = draft) {
    const trimmed = values.title.trim();
    if (!trimmed) throw new Error('Введите название материала.');
    const entry = await saveDraft({ kind, title: trimmed, body: values.body }, previous);
    setDraft(entry);
    setSaved(JSON.stringify(values));
    onSaved();
    return entry;
  }

  function addPhoto(item: Picture, asCover = false) {
    setBody((current) => {
      const attached: Picture[] = Array.isArray(current.photos) ? current.photos : [];
      return {
        ...current,
        photos: attached.some((entry) => String(entry.id) === String(item.id)) ? attached : [...attached, item],
        ...(asCover && positiveId(item.id) ? { photoId: positiveId(item.id) } : {}),
      };
    });
    setSelectedPhoto(String(item.id));
    setGallery(false);
  }

  function updatePhotos(items: Picture[]) {
    setBody((current) => {
      const attached: Picture[] = Array.isArray(current.photos) ? current.photos : [];
      const removed = (id: unknown) => id != null && attached.some((item) => String(item.id) === String(id))
        && !items.some((item) => String(item.id) === String(id));
      return {
        ...current, photos: items,
        ...(removed(current.photoId) ? { photoId: null } : {}),
        ...(removed(current.coverPictureId) ? { coverPictureId: null } : {}),
      };
    });
  }

  function insertHtml(html: string) {
    const selection = cursor.current;
    const position = selection?.content === content ? selection.end : content.length;
    const block = (position > 0 ? '\n\n' : '') + html + '\n\n';
    focusAt.current = position + block.length;
    change('content', content.slice(0, position) + block + content.slice(position));
    goTo('content');
  }

  function applyAgent(answer: string, model: string | null) {
    if (action.current || !answer.trim()) return;
    const jsonLd = article ? structuredDataFromAgent(answer) : undefined;
    const next = { ...body, content: article ? articleFromAgent(answer) : answer, ...(jsonLd ? { jsonLd } : {}), agentOutput: answer, model };
    setBody(next);
    goTo('content');
    if (!title.trim()) {
      setError('');
      setSuccess('Ответ добавлен в редактор. Укажите название и сохраните черновик.');
      return;
    }
    void perform(async () => {
      await persist({ title, body: next });
      setSuccess('Ответ и модель сохранены в локальном черновике.');
    });
  }

  function agentContext() {
    const { agentOutput: _output, model: _model, cmsId: _cmsId, ...context } = body;
    return JSON.stringify({ ...context, title, ...(photoTask ? { platform } : {}) });
  }

  async function loadOptions() {
    const [pages, joins] = await Promise.allSettled([
      api<unknown>('/cms/pages').then((rows) => normalizeOptions(rows, ['name', 'title'])),
      api<{ joinEntities: Fields }>('/cms/articles/options').then(({ joinEntities }) => ({
        authors: normalizeOptions(joinEntities?.author, ['name', 'fullName', 'title']),
        faqs: normalizeOptions(joinEntities?.faq, ['question', 'name', 'title']),
      })),
    ]);
    setOptions((old) => ({
      ...old,
      ...(pages.status === 'fulfilled' ? { pages: pages.value } : {}),
      ...(joins.status === 'fulfilled' ? joins.value : {}),
    }));
    const failures = [
      pages.status === 'rejected' ? 'Разделы — ' + message(pages.reason) : '',
      joins.status === 'rejected' ? 'Авторы и FAQ — ' + message(joins.reason) : '',
    ].filter(Boolean);
    if (failures.length) throw new Error(failures.join(' · '));
    setSuccess('Справочники админки загружены.');
  }

  async function prepareCms() {
    if (!canCreate || cmsId.current) return;
    if (!title.trim() || !positiveId(body.parentPageId)) throw new Error('Укажите название и раздел статьи.');
    const slug = fieldText(body.slug).trim().replace(/^\/+|\/+$/g, '');
    if (fieldText(body.slug).trim() && (!/^[\p{L}\p{N}_/-]+$/u.test(slug) || slug.includes('//') || [...slug].length > 180)) {
      throw new Error('Проверьте ЧПУ статьи.');
    }
    const html = await sanitize(content);
    validateCmsHtml(html);
    setReview({ snapshot, html });
  }

  async function createCms() {
    if (!review || !canCreate || cmsId.current) return;
    if (JSON.stringify(review.snapshot) !== JSON.stringify(snapshot)) {
      setReview(undefined);
      throw new Error('Материал изменился. Проверьте обновлённый черновик перед отправкой.');
    }
    setReview(undefined);
    const entry = await persist(review.snapshot);
    const result = await api<{ id: number }>('/cms/articles/create/' + entry.id, 'POST');
    const nextBody = { ...review.snapshot.body, cmsId: result.id };
    cmsId.current = result.id;
    setBody((current) => ({ ...current, cmsId: result.id }));
    try { await persist({ title: review.snapshot.title, body: nextBody }, entry); }
    catch (error) {
      throw new Error('Черновик в админке #' + result.id + ' создан. Не удалось сохранить его ID локально. ' + message(error));
    }
    setSuccess('В админке создан неопубликованный черновик #' + result.id + '.');
  }

  async function checkReport() {
    if (typeof reportInput.minChars === 'number' && typeof reportInput.maxChars === 'number' &&
      reportInput.minChars > reportInput.maxChars) throw new Error('Минимальный объём превышает максимальный.');
    const value = await api<Report>('/materials/report', 'POST', { ...reportInput, content: article ? await sanitize(content) : content });
    setReport({ key: reportKey, value });
    return value;
  }

  async function checkSources(urls: string[]) {
    const results = await api<Omit<CheckedSource,'checkedAt'>[]>('/materials/sources', 'POST', urls);
    const checkedAt = new Date().toISOString();
    change('sourceChecks', results.map((item) => ({ ...item, checkedAt })));
  }

  function textField(key: string, label: string, rows = 1, hint?: string) {
    return <Field label={label} hint={hint}>{rows > 1
      ? <textarea rows={rows} value={fieldText(body[key])} onChange={(event) => change(key, event.target.value)}/>
      : <input value={fieldText(body[key])} onChange={(event) => change(key, event.target.value)}/>}</Field>;
  }

  const tabs = [
    ['content', photoTask ? 'План кадров' : 'Текст'],
    ...(article ? [['brief', 'ТЗ и SEO']] : []),
    ['sources', 'Источники'],
    ['photos', photoTask ? 'Подборка' : 'Фото'],
    ...(article ? [['cms', 'Карточка админки']] : []),
    ['export', 'Экспорт'],
    ['assistant', 'Прогул'],
  ];
  const reviewBody = review?.snapshot.body;
  const sourceLinks = [...new Set(sourceLines(body.source).map((line) => safeUrl(line, true)).filter(Boolean))];
  const siteLinks = sourceLinks.filter((url) => /^https:\/\/(?:www\.)?excurspb\.ru(?:[/?#]|$)/i.test(url));
  const sourceChecks: CheckedSource[] = Array.isArray(body.sourceChecks) ? body.sourceChecks : [];

  return <>
    <button className="button ghost back" disabled={busy} onClick={() => {
      if (!dirty || window.confirm('Вернуться к материалам без сохранения изменений?')) back();
    }}><ArrowLeft size={17}/>К материалам</button>
    <header className="editor-head">
      <div><span className="tag mint">{labels[kind]}{draft ? ' · версия ' + draft.revision : ''}</span>
        <h1>{title.trim() || 'Новый материал'}</h1></div>
      {draft && <div className="row wrap"><HistoryButton draft={draft} restore={(name, revisionBody) => {
        if (action.current || (dirty && !window.confirm('Заменить несохранённые правки выбранной версией?'))) return;
        setTitle(name);
        setBody(cmsId.current ? { ...revisionBody, cmsId: cmsId.current } : revisionBody);
        setError('');
        setSuccess('Версия открыта в редакторе. Сохраните её, чтобы сделать текущей.');
      }}/></div>}
    </header>
    <Notice error={error} success={success} busy={busy}/>
    <div className="editor-main">
        {tab !== 'assistant' && <section className="panel">
          <Field label={photoTask ? 'Тема подборки' : 'Название статьи'}><input value={title} maxLength={240}
            placeholder="Например, прогулка по Литейному проспекту" onChange={(event) => setTitle(event.target.value)}/></Field>
        </section>}
        <div className="tabs" role="group" aria-label="Разделы материала">
          {tabs.map(([id, label]) => <button key={id} className={tab === id ? 'active' : ''} aria-pressed={tab === id}
            onClick={() => goTo(id)}>{label}</button>)}
        </div>
        {tab === 'content' && <section className="panel">
          {kind === 'dzen' && <Field label="Формат статьи"><Dropdown value={body.format ?? ''} onChange={(value) => change('format', value)}
            choices={[{value:'',label:'Выбрать формат'}, ...['Одна экскурсия','Обзор'].map((label) => ({value:label,label}))]}/></Field>}
          {photoTask && <div className="form-grid">
            <Field label="Площадка"><Dropdown value={platform} onChange={(value) => change('platform', value)}
              choices={[{value:'site',label:'Сайт'},{value:'dzen',label:'Дзен'}]}/></Field>
            <NumericField label="Количество кадров" value={body.photoCount} update={(value) => change('photoCount', value)} min={1}/>
          </div>}
          <Field label={photoTask ? 'Объекты, сюжеты и запросы для поиска' : article ? 'Текст статьи · HTML' : 'Текст статьи · Markdown'}
            hint={article ? 'Используйте H2 и H3 в тексте. Заголовок H1 заполняется в SEO.' : undefined}>
            <textarea ref={editor} rows={16} value={content} onChange={(event) => change('content', event.target.value)} onSelect={(event) => {
              const field = event.currentTarget;
              cursor.current = { content: field.value, end: field.selectionEnd };
            }}/>
          </Field>
          {photoTask && <button className="button primary" onClick={() => goTo('photos')}><Camera size={17}/>Перейти к подборке</button>}
        </section>}
        {article && tab === 'brief' && <>
          <section className="panel">
            <div className="section-title"><div className="section-icon"><Upload size={18}/></div><div><h2>Техническое задание</h2><p>DOCX или XLSX до 5 МБ</p></div></div>
            <div className="row wrap">
              <label className={'button file-button' + (busy ? ' disabled' : '')}><Upload size={17}/>{brief ? 'Заменить файл' : 'Загрузить ТЗ'}
                <input type="file" accept=".docx,.xlsx" disabled={busy} onChange={(event) => {
                  const file = event.currentTarget.files?.[0];
                  event.currentTarget.value = '';
                  if (!file) return;
                  void perform(async () => {
                    change('brief', await upload<Brief>('/materials/brief', file));
                    setSuccess('Текст ТЗ извлечён.');
                  });
                }}/>
              </label>
              {brief && <button className="button ghost" onClick={() => change('brief', undefined)}>Убрать файл из черновика</button>}
            </div>
            {brief && <>
              <p><strong>{brief.name}</strong>{brief.sheets?.length ? ' · ' + brief.sheets.join(', ') : ''}</p>
              <Field label="Извлечённый текст"><textarea rows={10} readOnly value={brief.text}/></Field>
              {brief.rules && <BriefPreview rules={brief.rules}/>}
            </>}
            <div className="form-grid">
              <NumericField label="Минимум знаков" value={body.minChars} update={(value) => change('minChars', value)}/>
              <NumericField label="Максимум знаков" value={body.maxChars} update={(value) => change('maxChars', value)}/>
              <NumericField label="Количество H2" value={body.expectedHeadings} update={(value) => change('expectedHeadings', value)}/>
            </div>
            {textField('keyPhrases', 'Ключевые фразы', 4, 'Одна фраза на строку. Отчёт считает точные вхождения.')}
            {textField('requirements', 'Дополнительные требования', 4)}
          </section>
          <section className="panel">
            <h2>SEO</h2>
            {Object.entries(seoFields).map(([key, label]) => <Field key={key} label={label}>
              <textarea rows={key === 'description' ? 3 : 1} value={fieldText(body.seo?.[key])}
                onChange={(event) => change('seo', { ...body.seo, [key]: event.target.value })}/>
            </Field>)}
            {textField('jsonLd', 'Микроразметка · JSON-LD', 6, 'Article, BreadcrumbList и FAQPage можно выгрузить отдельно.')}
          </section>
        </>}
        {tab === 'sources' && <section className="panel">
          {textField('source', 'Ссылки на источники', 4, 'Одна ссылка на строку.')}
          {siteLinks.length > 0 && <button className="button" disabled={busy} onClick={() => void perform(() => checkSources(siteLinks))}>
            <FileCheck size={17}/>Проверить страницы «Прогулок»
          </button>}
          {sourceLinks.length > 0 && <ul className="plain-list">{sourceLinks.map((url) => {
            const result = sourceChecks.find((item) => item.url === url);
            const id = positiveId(result?.excursionId);
            const heading = result?.h1?.trim();
            return <li key={url}>
              <div className="grow">
                <a href={url} target="_blank" rel="noreferrer">{url} <ArrowUpRight size={15}/></a>
                {result?.status === 'checked' && <small>{heading || 'Страница открывается'}{id ? ' · экскурсия #' + id : ''} · {new Date(result.checkedAt).toLocaleDateString('ru-RU')}</small>}
                {result?.status === 'error' && <small>{result.message}</small>}
              </div>
              {article && id && heading && <button className="button compact" onClick={() => insertHtml(excursionBlock(id, heading))}>Вставить карточку</button>}
            </li>;
          })}</ul>}
          {textField('notes', 'Текст источников и заметки', 9, 'Добавьте выдержки, проверенные факты и даты проверки.')}
        </section>}
        {photosOpened && <div className={tab === 'photos' ? 'editor-main' : undefined} hidden={tab !== 'photos'}>
          <PhotoSearch key={platform} initial={title.trim().slice(0, 160)} platform={platform} chosen={photos} select={addPhoto}/>
          <section className="panel">
            <div className="row between wrap"><h2>{photoTask ? 'Выбранные кадры' : 'Фото материала'}</h2><div className="row wrap">
              {service.connected && <button className="button" onClick={() => setGallery(true)}><Camera size={17}/>Из галереи админки</button>}
              <UploadPhoto local section="photos" service={service} choose={addPhoto}/>
              {service.connected && <UploadPhoto section="photos" service={service} choose={addPhoto}/>}
            </div></div>
            <PhotoRows photos={photos} set={updatePhotos} service={service}/>
            {photo && <>
              <Field label={article ? 'Кадр для вставки или обложки' : 'Кадр для обложки'}><Dropdown value={photo.id} onChange={setSelectedPhoto}
                choices={photos.map((item) => ({value:item.id,label:pictureTitle(item)}))}/></Field>
              <div className="row wrap">
                {pictureUrl(photo) && <a className="button" href={pictureUrl(photo)} target="_blank" rel="noreferrer"><ArrowUpRight size={16}/>Оригинал</a>}
                {safeUrl(photo.source) && <a className="button" href={safeUrl(photo.source)} target="_blank" rel="noreferrer">Карточка источника</a>}
                {article && <button className="button" disabled={!pictureUrl(photo)} onClick={() => insertHtml(pictureHtml(photo))}>Вставить в HTML</button>}
                <button className="button"
                  disabled={article ? !positiveId(photo.id) || positiveId(photo.id) === coverId : String(body.coverPictureId) === String(photo.id)}
                  onClick={() => change(article ? 'photoId' : 'coverPictureId', article ? positiveId(photo.id) : photo.id)}>
                  {(article ? !!coverId && positiveId(photo.id) === coverId : String(body.coverPictureId) === String(photo.id)) ? 'Обложка' : 'Сделать обложкой'}
                </button>
              </div>
              {article && <p className="muted">Для обложки статьи выберите фото из админки. HTML вставляется в последнюю позицию курсора или в конец текста.</p>}
            </>}
          </section>
        </div>}
        {article && tab === 'cms' && <section className="panel">
          <div className="section-title"><div className="section-icon"><FileCheck size={18}/></div><div><h2>Карточка админки</h2><p>Поля неопубликованной статьи</p></div></div>
          {service.connected && <button className="button" disabled={busy} onClick={() => void perform(loadOptions)}>
            {options.pages || options.authors ? 'Обновить справочники админки' : 'Загрузить разделы, авторов и FAQ'}
          </button>}
          <div className="form-grid">
            <OptionField label="Раздел сайта" value={body.parentPageId} options={options.pages} update={(value) => change('parentPageId', value)}/>
            <OptionField label="Автор" value={body.authorId} options={options.authors} update={(value) => change('authorId', value)}/>
            <Field label="Дата статьи"><input type="date" value={fieldText(body.date)} onChange={(event) => change('date', event.target.value)}/></Field>
            {textField('slug', 'ЧПУ')}
          </div>
          {textField('anons', 'Анонс', 4)}
          <IdField label="ID записей FAQ через запятую" values={faqsId} update={(values) => change('faqsId', values)}/>
          {options.faqs && options.faqs.length > 0 && <Field label="Добавить FAQ из админки"><Dropdown value="" placeholder="Выбрать вопрос" search
            onChange={(value) => {
              const id = positiveId(value);
              if (id) change('faqsId', [...faqsId, id]);
            }} choices={options.faqs.filter((option) => !faqsId.includes(option.id))
              .map((option) => ({value:option.id,label:option.label}))}/></Field>}
          <h3>Обложка</h3>
          <div className="form-grid">
            <NumericField label="ID фото в админке" value={body.photoId} update={(value) => change('photoId', value)} min={1}/>
            {cover && <div className="photo-row">
              {imageSrc(cover) && <img src={imageSrc(cover)} alt={fieldText(cover.meta?.alt)}/>}
              <strong>{pictureTitle(cover)}</strong>
            </div>}
          </div>
          <div className="row wrap">
            <button className="button" onClick={() => goTo('photos')}><Camera size={17}/>Выбрать в разделе «Фото»</button>
            {service.connected && <UploadPhoto section="photo" service={service} choose={(item) => addPhoto(item, true)}/>}
          </div>
          {body.cmsId ? <p className="tag mint">Черновик в админке #{body.cmsId}</p> : canCreate
            ? <div className="row"><button className="button primary" disabled={busy || !title.trim() || !content.trim() || !positiveId(body.parentPageId)}
              onClick={() => void perform(prepareCms)}>Проверить перед созданием в админке</button></div>
            : <p className="muted">{service.connected ? 'Создание черновиков статей в админке недоступно.' : 'Подключите админку, чтобы загрузить справочники и проверить доступ к созданию.'}</p>}
        </section>}
        {tab === 'export' && <section className="panel">
          <div className="section-title"><div className="section-icon"><Download size={18}/></div><div><h2>Экспорт</h2>
            <p>{article ? 'HTML статьи и отчёт по техническому заданию' : photoTask ? 'Список кадров, оригиналы и атрибуция' : 'Текст статьи, источники и фотографии'}</p></div></div>
          <div className="row wrap">
            {article ? <>
              <button className="button" disabled={busy || !content.trim()} onClick={() => void perform(async () =>
                setPreview({ content, html: await sanitize(content) }))}>Предпросмотр HTML</button>
              <button className="button primary" disabled={busy || !content.trim()} onClick={() => void perform(async () =>
                download(exportTitle + '.html', await sanitize(content), 'text/html;charset=utf-8'))}><Download size={17}/>Скачать HTML</button>
              <button className="button" disabled={busy || !fieldText(body.jsonLd).trim()} onClick={() => void perform(async () => {
                let value;
                try { value = JSON.parse(fieldText(body.jsonLd)); }
                catch { throw new Error('Проверьте синтаксис JSON-LD.'); }
                if (!value?.['@context'] || !(value['@type'] || value['@graph'])) throw new Error('Укажите @context и @type или @graph.');
                download(exportTitle + ' — JSON-LD.json', JSON.stringify(value, null, 2), 'application/ld+json;charset=utf-8');
              })}>Скачать JSON-LD</button>
            </> : <button className="button primary" disabled={busy || !(title.trim() || content.trim() || photos.length)}
              onClick={() => download(exportTitle + '.md', materialMarkdown(exportTitle, body, photos), 'text/markdown;charset=utf-8')}><Download size={17}/>Скачать Markdown</button>}
            {!photoTask && <>
              <button className="button" disabled={busy || !content.trim()} onClick={() => void perform(async () => { await checkReport(); })}>Проверить текст</button>
              <button className="button" disabled={busy || !content.trim()} onClick={() => void perform(async () => {
                const value = currentReport ?? await checkReport();
                download(exportTitle + ' — отчёт.md', reportMarkdown(exportTitle, body, value, article), 'text/markdown;charset=utf-8');
              })}>Скачать отчёт</button>
            </>}
          </div>
          {article && preview?.content === content && <div className="panel">
            <h3>Предпросмотр HTML</h3>
            {preview.html ? <div className="article-preview" dangerouslySetInnerHTML={{ __html: preview.html }}/> : <Empty>После очистки в HTML ничего не осталось.</Empty>}
          </div>}
          {report && !currentReport && <p className="muted">Текст или требования изменились. Обновите отчёт.</p>}
          {currentReport && <ReportView report={currentReport} article={article}/>}
        </section>}
        {tab !== 'assistant' && <div className="editor-actions">
          <button className="button primary" disabled={busy || !title.trim()} onClick={() => void perform(async () => {
            await persist(snapshot);
            setSuccess('Черновик сохранён.');
          })}><Save size={17}/>Сохранить черновик</button>
          {draft && <button className="button ghost danger" disabled={busy} onClick={() => {
            if (!window.confirm('Удалить локальный черновик «' + draft.title + '» и его историю?')) return;
            void perform(async () => {
              await api('/drafts/' + draft.id + '?revision=' + draft.revision, 'DELETE');
              onSaved();
              back();
            });
          }}><Trash2 size={17}/>Удалить черновик</button>}
          {dirty && <span className="muted">Есть несохранённые изменения</span>}
        </div>}
      <div className="assistant-workspace" hidden={tab !== 'assistant'}>
        <AgentPanel kind={kind} context={agentContext} apply={applyAgent}/>
        {body.agentOutput && <section className="panel">
          <details><summary>Применённый ответ агента{body.model ? ' · ' + body.model : ''}</summary>
            <div className="agent-output"><pre>{body.agentOutput}</pre></div>
          </details>
        </section>}
      </div>
    </div>
    {gallery && service.connected && <Gallery choose={addPhoto} close={() => setGallery(false)}/>}
    {review && reviewBody && canCreate && <Modal title="Создать черновик в админке" close={() => { if (!action.current) setReview(undefined); }}>
      <p>В админке появится неопубликованная статья «{review.snapshot.title.trim()}».</p>
      <ul>
        <li>Раздел · {optionLabel(options.pages, reviewBody.parentPageId)}</li>
        <li>Автор · {optionLabel(options.authors, reviewBody.authorId)}</li>
        <li>Дата · {reviewBody.date || '—'}</li>
        <li>ЧПУ · {reviewBody.slug || '—'}</li>
        <li>Обложка · {optionLabel(undefined, reviewBody.photoId)}</li>
        <li>FAQ · {selectedIds(reviewBody.faqsId).map((id) => optionLabel(options.faqs, id)).join(', ') || '—'}</li>
      </ul>
      {reviewBody.anons && <p>{reviewBody.anons}</p>}
      <details><summary>Текст и SEO</summary>
        <ul>{Object.entries(seoFields).map(([key, label]) => <li key={key}>{label} · {reviewBody.seo?.[key] || '—'}</li>)}</ul>
        <div className="article-preview" dangerouslySetInnerHTML={{ __html: review.html }}/>
      </details>
      <div className="row wrap">
        <button className="button primary" disabled={busy} onClick={() => void perform(createCms)}>Подтвердить создание</button>
        <button className="button" disabled={busy} onClick={() => setReview(undefined)}>Вернуться к карточке</button>
      </div>
    </Modal>}
  </>;
}
