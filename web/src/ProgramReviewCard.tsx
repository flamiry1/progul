import { createElement, useEffect, useMemo, useState, type ReactNode } from 'react';
import { useSessionState } from './sessionState';
import { Camera, Check, ChevronLeft, ChevronRight, Clock3, Images, LoaderCircle, MapPin, RotateCw, WandSparkles } from 'lucide-react';
import { api, labels, message, safeUrl, type Fields, type ProgramKind } from './api';
import { Dropdown, Field, Modal } from './components';
import { imageSrc, photoCredit, photoShootingPlace, UnsplashDownload, type Picture } from './PhotoEditor';
import { programFields, type ProgramPlan } from './programAgent';
import './program-review.css';

export type ProgramPhoto = Picture & { stop?: string; caption?: string; enhancementId?: string };

function reviewPhotoSrc(photo: ProgramPhoto, fullSize = false) {
  if (photo.enhancementId) return '/media/enhanced-' + encodeURIComponent(photo.enhancementId) + '.jpg';
  return (fullSize && safeUrl(photo.url)) || imageSrc(photo);
}

function canAttach(photo: ProgramPhoto) {
  const url = safeUrl(photo.url);
  return url.startsWith('https://')
    && ['images.pexels.com','upload.wikimedia.org'].includes(new URL(url).hostname);
}

function photoUploadNotice(photo: ProgramPhoto) {
  return photo.provider === 'unsplash'
    ? 'Фото с Unsplash нельзя загрузить в админку'
    : 'Это фото нельзя загрузить в админку';
}

const fieldLabels: Record<string, string> = {
  ...programFields, pageId: 'Раздел сайта',
  title: 'Заголовок', h1: 'Заголовок H1', keywords: 'Ключевые слова', titleBreadcrumbs: 'Название в навигации',
  extraPay: 'Дополнительные расходы', addressStartId: 'ID места отправления',
  addressEndId: 'ID места окончания', guideId: 'ID гида', sort: 'Порядок',
  meta: 'Данные фото', alt: 'Альтернативный текст', source: 'Источник', sourcePublic: 'Подпись', uploader: 'Загрузил',
};
const cardFields = new Set(['name', 'shortDescription', 'description', 'productCard', 'priceFrom', 'duration', 'programByDays', 'seo']);
const proseTags = new Set(['p', 'div', 'span', 'strong', 'b', 'em', 'i', 'u', 's', 'ul', 'ol', 'li', 'blockquote', 'dl', 'dt', 'dd', 'table', 'thead', 'tbody', 'tr', 'th', 'td']);
const blockedTags = new Set(['script', 'style', 'template', 'iframe', 'object', 'embed', 'svg', 'math']);

type PlacementField = 'pageId' | 'excursionTypeId';
type CatalogField = PlacementField | 'tagsId' | 'faqsId';
type PlacementOption = { value: number; label: string; disabled: boolean };
const placementFields: PlacementField[] = ['pageId','excursionTypeId'];
const catalogFields: CatalogField[] = [...placementFields, 'tagsId', 'faqsId'];

function placementOptions(value: unknown): PlacementOption[] {
  if (!Array.isArray(value)) return [];
  return value.flatMap((row) => {
    const id = Number(row?.id);
    const label = text(row?.name) || text(row?.title);
    return Number.isSafeInteger(id) && id > 0 && label ? [{value:id,label,disabled:row.isActive === false}] : [];
  });
}

function renderProse(html: string): ReactNode {
  if (!html.includes('<') && !html.includes('&')) return html;
  const template = document.createElement('template');
  template.innerHTML = html;
  function render(node: Node, key: number): ReactNode {
    if (node.nodeType === Node.TEXT_NODE) return node.textContent;
    if (!(node instanceof Element)) return null;
    const tag = node.localName;
    if (blockedTags.has(tag)) return null;
    if (tag === 'br' || tag === 'hr') return createElement(tag, { key });
    const children = Array.from(node.childNodes, render);
    if (tag === 'a') {
      const href = safeUrl(node.getAttribute('href'), true);
      if (href) return <a key={key} href={href} target="_blank" rel="noreferrer">{children}</a>;
    }
    if (/^h[1-6]$/.test(tag)) return <h4 key={key}>{children}</h4>;
    return createElement(proseTags.has(tag) ? tag : 'span', { key }, children);
  }
  return Array.from(template.content.childNodes, render);
}

function Prose({ value }: { value: string }) {
  const content = useMemo(() => renderProse(value), [value]);
  return <div className="program-review-prose">{content}</div>;
}

function text(value: unknown): string {
  return typeof value === 'string' ? value.trim() : '';
}

function ReviewValue({ value, field }: { value: unknown; field: string }) {
  if (value == null || value === '') return <span className="muted">Не указано</span>;
  if (typeof value === 'boolean') return <>{value ? 'Да' : 'Нет'}</>;
  if (typeof value === 'number') return <>{value.toLocaleString('ru-RU')}{field === 'priceFrom' ? ' ₽' : ''}</>;
  if (typeof value === 'string') return <Prose value={value}/>;
  if (Array.isArray(value)) return value.length
    ? <ul className="program-review-values">{value.map((item, index) => <li key={index}><ReviewValue field={field} value={item}/></li>)}</ul>
    : <span className="muted">Список пуст</span>;
  if (typeof value === 'object') return <ReviewFields fields={value as Fields}/>;
  return null;
}

function ReviewFields({ fields }: { fields: Fields }) {
  return <dl className="program-review-fields">
    {Object.entries(fields).map(([field, value]) => <div key={field}>
      <dt>{fieldLabels[field] ?? field}</dt>
      <dd><ReviewValue field={field} value={value}/></dd>
    </div>)}
  </dl>;
}

function Disclosure({ title, children }: { title: string; children: ReactNode }) {
  return <details className="program-review-disclosure">
    <summary>{title}</summary>
    <div className="program-review-disclosure-body">{children}</div>
  </details>;
}

function photoTitle(photo: ProgramPhoto) {
  return text(photo.caption) || text(photo.meta?.title) || text(photo.stop)
    || text(photo.meta?.alt) || text(photo.title) || 'Фото №' + photo.id;
}

function Gallery({ album, candidates }: { album: ProgramPhoto[]; candidates: boolean }) {
  const [index, setIndex] = useState(0);
  const active = Math.min(index, album.length - 1);
  const photo = album[active];
  if (!photo) return null;
  const first = Math.max(0, Math.min(active - 2, album.length - 5));
  return <figure className="program-review-gallery">
    <div className="program-review-cover">
      <img src={reviewPhotoSrc(photo)} alt={photoTitle(photo)}/>
      {album.length > 1 && <div className="program-review-cover-nav">
        <button type="button" className="icon" aria-label="Предыдущее фото" onClick={() => setIndex((active + album.length - 1) % album.length)}><ChevronLeft size={20}/></button>
        <button type="button" className="icon" aria-label="Следующее фото" onClick={() => setIndex((active + 1) % album.length)}><ChevronRight size={20}/></button>
      </div>}
    </div>
    {album.length > 1 && <div className="program-review-thumbnails" aria-label="Миниатюры галереи">
      {album.slice(first, first + 5).map((item, offset) => <button
        type="button" key={item.id} aria-label={'Фото ' + (first + offset + 1) + ' из ' + album.length}
        aria-current={first + offset === active ? 'true' : undefined} onClick={() => setIndex(first + offset)}>
        <img src={reviewPhotoSrc(item)} alt="" loading="lazy"/>
      </button>)}
    </div>}
    {candidates && <figcaption className="muted">Кандидат для галереи</figcaption>}
  </figure>;
}

export function ProgramReviewCard({
  reviewId, kind, plan, base, route, attached, photos, selected, targetId, toolbar, actions,
  searching, photoNotice, photoStops, searched, disablePhotoChanges, onRepeat, onSelect, onToggleEnhancement, enhancingPhotoId,
  catalogEnabled, placementRequired, onEdit, pendingPhotoUrls = [], attachedPhotoUrls = [], onRetryPhoto,
}: {
  reviewId: string;
  kind: ProgramKind;
  plan: ProgramPlan;
  base?: Fields;
  route?: Fields;
  attached: Picture[];
  photos: ProgramPhoto[];
  selected: Picture['id'][];
  targetId?: number;
  toolbar?: ReactNode;
  actions?: ReactNode;
  searching: boolean;
  photoNotice?: string;
  photoStops?: string[];
  searched: boolean;
  disablePhotoChanges: boolean;
  onRepeat?: (stop?: string) => void;
  onToggleEnhancement?: (photo: ProgramPhoto) => void;
  enhancingPhotoId?: ProgramPhoto['id'];
  onSelect: (id: Picture['id'], checked: boolean) => void;
  catalogEnabled: boolean;
  placementRequired: boolean;
  pendingPhotoUrls?: string[];
  attachedPhotoUrls?: string[];
  onRetryPhoto?: (url: string) => void;
  onEdit?: (field: PlacementField | 'name' | 'keywords', value: string | number) => void;
}) {
  const fields = { ...base, ...plan.fields };
  const sections = plan.operations.filter((operation) => operation.path.includes('/sections/'));
  const photoEdits = plan.operations.filter((operation) => !operation.path.includes('/sections/'));
  const title = text(fields.name) || labels[kind];
  const mirrorsShort = kind === 'excursion' && (!base
    || Object.hasOwn(plan.fields,'shortDescription') || Object.hasOwn(plan.fields,'productCard'));
  if (mirrorsShort) fields.productCard = fields.shortDescription;
  const productCard = text(fields.productCard);
  const description = text(fields.description) || productCard;
  const short = text(fields.shortDescription);
  const price = Number(fields.priceFrom);
  const duration = text(route?.duration) || text(fields.duration)
    || (sections.length === 1 ? text(sections[0].changes.duration ?? sections[0].base.duration) : '');
  const days = Array.isArray(fields.programByDays) ? fields.programByDays.map(text).filter(Boolean) : [];
  const seo = fields.seo && typeof fields.seo === 'object' && !Array.isArray(fields.seo) ? fields.seo as Fields : undefined;
  const settings = Object.fromEntries(Object.entries(plan.fields).filter(([field]) => !cardFields.has(field) && (base || field !== 'isActive')));
  const routeSettings = Object.fromEntries(Object.entries(route ?? {}).filter(([field]) => !['name', 'description', 'duration', 'extraPay'].includes(field)));
  const hasSettings = Object.keys(settings).length > 0 || Object.keys(routeSettings).length > 0 || !!plan.photos || photoEdits.length > 0;
  const changes = base ? Object.keys(plan.fields).map((field) => [field,fields[field]] as const).filter(([field, value]) =>
    JSON.stringify(base[field]) !== JSON.stringify(value)) : [];
  const [catalog, setCatalog] = useState<Partial<Record<CatalogField, PlacementOption[]>>>({});
  const [catalogError, setCatalogError] = useState('');
  const [startedIncomplete] = useState(placementRequired);
  const [neededName] = useState(!text(fields.name));
  const needsCatalog = placementRequired || catalogFields.some((field) => Object.hasOwn(plan.fields,field));
  useEffect(() => {
    if (!catalogEnabled || !needsCatalog) return;
    let active = true;
    setCatalogError('');
    void api<Fields>('/cms/assistant/programs/' + kind).then((value) => {
      if (active) setCatalog({
        pageId:placementOptions(value.pages),
        excursionTypeId:placementOptions(value.excursionTypes),
        faqsId:placementOptions(value.faqs),
        tagsId:Array.isArray(value.tags) ? value.tags.flatMap((group) => placementOptions(group?.items)) : [],
      });
    }).catch((failure) => { if (active) setCatalogError(message(failure)); });
    return () => { active = false; };
  }, [catalogEnabled, kind, needsCatalog]);
  function displayValue(field: string, value: unknown) {
    const key = catalogFields.find((entry) => entry === field);
    if (key) {
      const label = (id: unknown) => catalog[key]?.find((option) => option.value === Number(id))?.label ?? 'Название недоступно';
      if (Array.isArray(value)) return value.map(label);
      if (value) return label(value);
    }
    return value;
  }
  const linked = attached.filter((photo) => photo.isShowOnPage !== false && !!imageSrc(photo));
  const chosen = photos.filter((photo) => selected.includes(photo.id));
  const album = [...linked, ...chosen.filter((photo) => imageSrc(photo))];
  const [openedPhotoId, setOpenedPhotoId] = useState<ProgramPhoto['id']>();
  const openedPhoto = photos.find((photo) => photo.id === openedPhotoId);
  const [stop, setStop] = useSessionState('progulki.review.photoStop.' + reviewId,() => '');
  const stops = [...new Set([...(photoStops ?? []),...photos.flatMap((photo) => photo.stop ? [photo.stop] : [])])];
  const filter = stops.includes(stop) ? stop : '';
  const visiblePhotos = filter ? photos.filter((photo) => photo.stop === filter) : photos;
  const candidateAlbum = album.length === 0;
  function enhancementButton(photo: ProgramPhoto) {
    if (!onToggleEnhancement || !canAttach(photo)) return null;
    const enhancing = enhancingPhotoId === photo.id;
    return <button type="button" className="button compact program-review-enhance" disabled={disablePhotoChanges}
      aria-busy={enhancing} onClick={() => onToggleEnhancement(photo)}>
      {enhancing ? <><LoaderCircle size={15} className="spin"/>Улучшаем…</>
        : photo.enhancementId ? <><RotateCw size={15}/>Вернуть оригинал</> : <><WandSparkles size={15}/>Улучшить фото</>}
    </button>;
  }

  return <article className="program-review">
    {toolbar && <div className="program-review-toolbar">{toolbar}</div>}
    <div className={'program-review-hero' + (album.length || photos.some(imageSrc) ? ' has-gallery' : '')}>
      <Gallery album={candidateAlbum ? photos.filter(imageSrc) : album} candidates={candidateAlbum}/>
      <header className="program-review-intro">
        <span className="program-review-kind">{labels[kind]}{targetId ? ' · №' + targetId : ''}</span>
        <h2>{title}</h2>
        {short && <div className="program-review-lead"><Prose value={short}/></div>}
        {(duration || (Number.isFinite(price) && price > 0)) && <div className="program-review-facts">
          {duration && <span><Clock3 size={17} aria-hidden="true"/>{duration}</span>}
          {Number.isFinite(price) && price > 0 && <strong>от {price.toLocaleString('ru-RU')} ₽</strong>}
        </div>}
      </header>
    </div>
    <div className="program-review-body">
      {description && description !== short && <section>
        <h3>{kind === 'tour' ? 'О туре' : 'Об экскурсии'}</h3>
        <Prose value={description}/>
      </section>}
      {days.length > 0 && <section>
        <h3>Программа по дням</h3>
        <div className="program-review-days">{days.map((day, index) => <div key={index}><Prose value={day}/></div>)}</div>
      </section>}
      {route && (text(route.name) || text(route.description) || text(route.extraPay)) && <section className="program-review-route">
        <h3><MapPin size={19} aria-hidden="true"/>Маршрут</h3>
        {text(route.name) && text(route.name) !== title && <h4>{text(route.name)}</h4>}
        {text(route.description) && <Prose value={text(route.description)}/>}
        {text(route.extraPay) && <ReviewFields fields={{ extraPay: route.extraPay }}/>}
      </section>}
      {(searched || photos.length > 0) && <section className="program-review-photo-picker">
        <div className="row between wrap">
          <h3><Images size={19} aria-hidden="true"/>Подбор фото</h3>
          {onRepeat && <button type="button" className="button compact" disabled={disablePhotoChanges} onClick={() => onRepeat(filter || undefined)}>
            <RotateCw size={15} aria-hidden="true"/>{filter ? 'Найти другие для этой остановки' : 'Найти другие'}
          </button>}
        </div>
        {photoNotice && <p className="muted" role={searching ? 'status' : undefined}>{photoNotice}</p>}
        {(photos.length > 0 || stops.length > 0) && <Disclosure title={chosen.length ? `Выбрано ${chosen.length} из ${photos.length}`
          : photos.length ? `Выбрать фото · ${photos.length}` : 'Остановки маршрута'}>
          {stops.length > 1 && <div className="program-review-photo-filters row wrap" aria-label="Фото по остановкам" role="group">
            {['', ...stops].map((name) => <button key={name} type="button" className={'chip' + (name === filter ? ' selected' : '')}
              aria-pressed={name === filter} onClick={() => setStop(name)}>{name || 'Все'}</button>)}
          </div>}
          {filter && !visiblePhotos.length && !searching && <p className="muted">Для этой остановки пока нет фото.</p>}
          <div className="program-review-photo-grid">
            {visiblePhotos.map((photo) => <div className="program-review-photo" key={photo.id}>
              <button type="button" className="program-review-photo-open" aria-label={'Увеличить фото: ' + photoTitle(photo)} onClick={() => setOpenedPhotoId(photo.id)}>
                {reviewPhotoSrc(photo) ? <img src={reviewPhotoSrc(photo)} alt="" loading="lazy"/> : <Camera size={24} aria-hidden="true"/>}
              </button>
              <div className="program-review-photo-info">
                {(photo.caption || photo.stop) && <strong>{photo.caption || photo.stop}</strong>}
                <small>{photoCredit(photo)}</small>
                {photoShootingPlace(photo) && <small className="photo-shooting-place"><MapPin size={13} aria-hidden="true"/>{photoShootingPlace(photo)}</small>}
                {photo.provider === 'unsplash' && <UnsplashDownload photo={photo} title={photoTitle(photo)}/>}
                {photo.url && attachedPhotoUrls.includes(photo.url)
                  ? <small><Check size={14} aria-hidden="true"/> Прикреплено</small>
                  : (canAttach(photo) || selected.includes(photo.id))
                  ? <label className="check"><input type="checkbox" disabled={disablePhotoChanges} checked={selected.includes(photo.id)}
                    aria-label={'Прикрепить фото: ' + photoTitle(photo)} onChange={(event) => onSelect(photo.id,event.target.checked)}/>Прикрепить</label>
                  : <small className="muted">{photoUploadNotice(photo)}</small>}
                {enhancementButton(photo)}
                {photo.url && pendingPhotoUrls.includes(photo.url) && <button type="button" className="button compact"
                  disabled={!onRetryPhoto} onClick={() => onRetryPhoto?.(photo.url!)}>Отправить ещё раз</button>}
              </div>
            </div>)}
          </div>
        </Disclosure>}
      </section>}
      {(seo || hasSettings || changes.length > 0 || sections.length > 0 || (productCard && productCard !== description && productCard !== short)) && <div className="program-review-inspector">
        {productCard && productCard !== description && productCard !== short && <Disclosure title="Дополнительный текст карточки"><Prose value={productCard}/></Disclosure>}
        {seo && Object.keys(seo).length > 0 && <Disclosure title="SEO">
          <ReviewFields fields={onEdit ? Object.fromEntries(Object.entries(seo).filter(([field]) => field !== 'keywords')) : seo}/>
          {onEdit && <Field label="Ключевые слова"><textarea rows={4} value={typeof seo.keywords === 'string' ? seo.keywords : ''}
            onChange={(event) => onEdit('keywords',event.target.value)}/></Field>}
        </Disclosure>}
        {base && changes.length > 0 && <Disclosure title="Изменения в карточке">
          {changes.map(([field, value]) => <section key={field} className="program-review-change">
            <h4>{fieldLabels[field] ?? field}</h4>
            <div className="program-review-compare">
              <div><small>Было</small><ReviewValue field={field} value={displayValue(field,base[field])}/></div>
              <div><small>Предложение</small><ReviewValue field={field} value={displayValue(field,value)}/></div>
            </div>
          </section>)}
        </Disclosure>}
        {sections.length > 0 && <Disclosure title={kind === 'tour' ? 'Изменения расписания' : 'Изменения маршрута'}>
          {sections.map((section) => <section key={section.path}><h4>{section.label}</h4><ReviewFields fields={section.changes}/></section>)}
        </Disclosure>}
        {hasSettings && <Disclosure title="Поля админки">
          {Object.keys(settings).length > 0 && <ReviewFields fields={Object.fromEntries(Object.entries(settings)
            .map(([field,value]) => [field,displayValue(field,value)]))}/>}
          {Object.keys(routeSettings).length > 0 && <section><h4>Настройки маршрута</h4><ReviewFields fields={routeSettings}/></section>}
          {plan.photos && <section><h4>Привязки фото</h4>
            <p>{plan.photos.length ? plan.photos.map((photo) => '№' + photo.id).join(', ') : 'Все привязки будут сняты.'}</p>
          </section>}
          {photoEdits.map((photo) => <section key={photo.path}><h4>{photo.label}</h4><ReviewFields fields={photo.changes}/></section>)}
        </Disclosure>}
      </div>}
      {!status && (placementRequired || startedIncomplete) && <section className="program-review-route">
        <h3>Перед отправкой в админку</h3>
        {neededName && <Field label="Название">
          <input value={typeof fields.name === 'string' ? fields.name : ''} disabled={!onEdit}
            maxLength={240} onChange={(event) => onEdit?.('name',event.target.value)}/>
        </Field>}
        {(kind === 'excursion' ? placementFields : placementFields.slice(0,1)).map((field) => {
          const choices = catalog[field] ?? [];
          const current = choices.find((option) => option.value === Number(fields[field]));
          const placeholder = !catalogEnabled ? 'Подключите админку' : choices.length ? 'Выберите из справочника'
            : catalogError || catalog[field] ? 'Справочник недоступен' : 'Загружаю справочник…';
          return <Field key={field} label={fieldLabels[field]}>
            <Dropdown search value={current?.value ?? ''} placeholder={placeholder} choices={choices} disabled={!onEdit || !choices.length}
              onChange={(value) => onEdit?.(field,Number(value))}/>
          </Field>;
        })}
        {catalogEnabled && catalogError && <p className="muted">{catalogError}</p>}
      </section>}
    </div>
    {actions && <footer className="program-review-actions row wrap">{actions}</footer>}
    {openedPhoto && <Modal title={photoTitle(openedPhoto)} close={() => setOpenedPhotoId(undefined)}>
      {reviewPhotoSrc(openedPhoto, true) && <img className="program-review-enlarged" src={reviewPhotoSrc(openedPhoto, true)} alt={photoTitle(openedPhoto)}/>}
      <small>{photoCredit(openedPhoto)}</small>
      {openedPhoto.provider === 'unsplash' && <UnsplashDownload key={openedPhoto.id} photo={openedPhoto} title={photoTitle(openedPhoto)}/>}
      {(canAttach(openedPhoto) || selected.includes(openedPhoto.id))
        ? <button type="button" className="button" disabled={disablePhotoChanges}
          onClick={() => onSelect(openedPhoto.id,!selected.includes(openedPhoto.id))}>
          {selected.includes(openedPhoto.id) ? <><Check size={16}/>Убрать из выбранных</> : 'Прикрепить'}
        </button>
        : <small className="muted">{photoUploadNotice(openedPhoto)}</small>}
    </Modal>}
  </article>;
}
