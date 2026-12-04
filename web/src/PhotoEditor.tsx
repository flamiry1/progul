import { useEffect, useState } from 'react';
import { ArrowDown, ArrowUp, Camera, Download, ImagePlus, Search, Trash2, Upload } from 'lucide-react';
import { api, type Fields, message, safeUrl, type Service, upload } from './api';
import { Empty, Field, Modal, Notice } from './components';

export type Picture = {
  id: string | number; title?: string; url?: string; thumbnail?: string; src?: string;
  srcSmall?: string; srcBig?: string; source?: string; author?: string; license?: string;
  license_url?: string; width?: number; height?: number; isShowOnPage?: boolean; isActive?: boolean; meta?: Fields;
  author_url?: string; provider?: string; download_location?: string; download_url?: string;
  location?: { name?:string; city?:string; country?:string; coordinates?:{latitude:number; longitude:number} };
};

export function photoShootingPlace(photo: Picture) {
  const place = photo.location;
  return place && ([place.city,place.country].filter(Boolean).join(', ') || place.name
    || (place.coordinates ? 'Есть координаты съёмки' : ''));
}

export function UnsplashDownload({ photo, title }: { photo: Picture; title?: string }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const url = safeUrl(photo.download_url || photo.url);
  const source = safeUrl(photo.source);

  async function save() {
    setBusy(true);
    setError('');
    try {
      const response = await fetch(url, { credentials:'omit', redirect:'error' });
      if (!response.ok) throw new Error('Unsplash не отдал файл.');
      const file = await response.blob();
      const extension = file.type === 'image/jpeg' ? 'jpg' : file.type === 'image/png' ? 'png' : file.type === 'image/webp' ? 'webp' : undefined;
      if (!extension || !file.size) throw new Error('Unsplash не отдал изображение.');
      await api('/photos/unsplash/select', 'POST', { download_location:photo.download_location });
      const objectUrl = URL.createObjectURL(file);
      const link = document.createElement('a');
      const name = (title || photo.title || 'unsplash').replace(/[\\/:*?"<>|\u0000-\u001f]/g, '-').slice(0,120).trim();
      link.href = objectUrl;
      link.download = (name || 'unsplash') + '.' + extension;
      document.body.append(link);
      link.click();
      link.remove();
      setTimeout(() => URL.revokeObjectURL(objectUrl), 30_000);
    } catch (failure) {
      setError(failure instanceof TypeError ? 'Не удалось скачать фото с Unsplash.' : message(failure));
    } finally { setBusy(false); }
  }

  if (photo.provider !== 'unsplash') return null;
  if (!url.startsWith('https://images.unsplash.com/') || !photo.download_location) {
    return source ? <a href={source} target="_blank" rel="noreferrer">Открыть на Unsplash</a> : null;
  }
  return <>
    <button className="button compact" type="button" disabled={busy} onClick={() => void save()}>
      <Download size={15}/>{busy ? 'Скачиваю…' : 'Скачать'}
    </button>
    {error && <small role="alert">{error}{source && <> <a href={source} target="_blank" rel="noreferrer">Открыть на Unsplash</a></>}</small>}
  </>;
}

const photoBanks = {
  commons: { label:'Wikimedia Commons', url:'https://commons.wikimedia.org/' },
  pexels: { label:'Pexels', url:'https://www.pexels.com/' },
  unsplash: { label:'Unsplash', url:'https://unsplash.com/?utm_source=progulki_editorial&utm_medium=referral' },
};
export type PhotoBank = keyof typeof photoBanks;
export const allPhotoBanks = Object.keys(photoBanks) as PhotoBank[];
export const selectPhotoBankMessage = 'Выберите хотя бы один фотобанк.';

export function PhotoBankCheckboxes({ sources, change, disabled }: {
  sources: PhotoBank[]; change: (sources: PhotoBank[]) => void; disabled?: boolean;
}) {
  return <div className="row wrap" role="group" aria-label="Где искать фото">
    <span>Где искать фото</span>
    {allPhotoBanks.map((source) => <label key={source} className="check">
      <input type="checkbox" checked={sources.includes(source)} disabled={disabled}
        onChange={(event) => change(event.target.checked
          ? [...sources,source] : sources.filter((item) => item !== source))}/>
      {photoBanks[source].label}
    </label>)}
  </div>;
}

export function photoSourceName(photo: Picture) {
  const source = safeUrl(photo.source);
  const host = source.startsWith('https://') ? new URL(source).hostname : '';
  if (photo.provider === 'pexels' || host === 'www.pexels.com') return photoBanks.pexels.label;
  if (photo.provider === 'unsplash' || host === 'unsplash.com') return photoBanks.unsplash.label;
  if (photo.provider === 'commons' || host === 'commons.wikimedia.org' || String(photo.id).startsWith('commons-')) return photoBanks.commons.label;
  return host;
}

export function photoCredit(photo: Picture) {
  const bank = photo.provider === 'pexels' || photo.provider === 'unsplash' ? photoBanks[photo.provider] : undefined;
  return bank ? <>{safeUrl(photo.author_url) ? <a href={safeUrl(photo.author_url)} target="_blank" rel="noreferrer">{photo.author}</a> : photo.author}
    {' · '}<a href={safeUrl(photo.source) || bank.url} target="_blank" rel="noreferrer">{bank.label}</a></> : photo.author;
}

export function cmsPhotoId(id: Picture['id']) {
  const value = typeof id === 'string' && /^\d+$/.test(id) ? Number(id) : id;
  return typeof value === 'number' && Number.isSafeInteger(value) && value > 0 ? value : undefined;
}

export function imageSrc(photo: Picture) {
  return safeUrl(photo.thumbnail ?? photo.srcSmall ?? photo.src ?? photo.url, !!photo.src);
}

export function PhotoRows({ photos, set, connected, service }: { photos: Picture[]; set: (photos: Picture[]) => void; connected?: boolean; service: Service }) {
  const [edit, setEdit] = useState<Picture>();
  function replace(photo: Picture) {
    set(photos.map((item) => item.id === photo.id ? photo : item));
    setEdit(undefined);
  }
  return <>
    {!photos.length && <Empty>Пока нет прикреплённых фотографий.</Empty>}
    <div className="photo-rows">
      {photos.map((photo, index) => <div className="photo-row" key={photo.id}>
        {imageSrc(photo) ? <img src={imageSrc(photo)} alt={photo.meta?.alt || ''} loading="lazy"/> : <div className="photo-blank"><Camera size={22}/></div>}
        <div className="grow"><strong>{photo.meta?.title || photo.title || 'Фото #' + photo.id}</strong>
          <small>{photo.provider ? <>{photoCredit(photo)}{photo.width && photo.height ? ' · ' + photo.width + ' × ' + photo.height : ''}</>
            : [photo.author, photo.license, photo.width && photo.height ? photo.width + ' × ' + photo.height : ''].filter(Boolean).join(' · ') || photo.meta?.alt || ''}</small>
          {connected && <label className="check"><input type="checkbox" checked={photo.isShowOnPage ?? false} onChange={(e) => set(photos.map((item) => item.id === photo.id ? {...photo,isShowOnPage:e.target.checked} : item))}/>Показывать на странице</label>}
        </div>
        <div className="icon-row">
          <button className="button compact" onClick={() => setEdit(photo)}>Мета</button>
          <button className="icon" aria-label="Выше" disabled={index === 0} onClick={() => set(move(photos,index,-1))}><ArrowUp size={16}/></button>
          <button className="icon" aria-label="Ниже" disabled={index === photos.length - 1} onClick={() => set(move(photos,index,1))}><ArrowDown size={16}/></button>
          <button className="icon danger" aria-label="Отвязать фото" onClick={() => set(photos.filter((item) => item.id !== photo.id))}><Trash2 size={16}/></button>
        </div>
      </div>)}
    </div>
    {edit && <PhotoMeta initial={edit} service={service} close={() => setEdit(undefined)} replace={replace}/>}
  </>;
}

export function move<T>(items: T[], index: number, offset: number): T[] {
  const result = items.slice();
  const next = index + offset;
  if (next >= 0 && next < items.length) [result[index], result[next]] = [result[next], result[index]];
  return result;
}

function PhotoMeta({ initial, service, close, replace }: { initial: Picture; service: Service; close: () => void; replace: (value: Picture) => void }) {
  const [value, setValue] = useState(initial);
  const [base, setBase] = useState<Picture>();
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const remote = cmsPhotoId(initial.id) !== undefined;
  useEffect(() => {
    if (!remote || !service.connected) return;
    let active = true;
    void api<Picture>('/cms/photos/' + initial.id).then((photo) => {
      if (!active) return;
      setBase(photo);
      setValue({ ...photo, ...initial, meta: { ...photo.meta, ...initial.meta } });
    }).catch((error) => { if (active) setError(message(error)); });
    return () => { active = false; };
  }, [initial.id, remote, service.connected]);

  async function publish() {
    if (!base || !window.confirm('Изменить общую запись фото #' + initial.id + ' в админке?')) return;
    setBusy(true);
    setError('');
    try {
      const { alt, title, source, sourcePublic, uploader } = value.meta ?? {};
      const changes: Fields = {};
      const meta = { alt, title, source, sourcePublic, uploader };
      if (JSON.stringify(meta) !== JSON.stringify(base.meta)) changes.meta = meta;
      if (value.isActive !== base.isActive && value.isActive !== undefined) changes.isActive = value.isActive;
      if (!Object.keys(changes).length) { replace(value); return; }
      const photo = await api<Picture>('/cms/photos/' + initial.id, 'PATCH', { base, changes });
      replace({ ...value, ...photo });
    } catch(e) { setError(message(e)); }
    finally { setBusy(false); }
  }
  return <Modal title={remote ? 'Фото #' + initial.id : 'Метаданные фотографии'} close={close}>
    <div className="form-grid">
      {Object.entries({ title:'Title',alt:'Alt',source:'Источник',sourcePublic:'Подпись на сайте',uploader:'Кто загрузил' }).map(([key,label]) => <Field key={key} label={label}>
        <input value={value.meta?.[key] ?? ''} onChange={(e) => setValue({...value,meta:{...value.meta,[key]:e.target.value}})}/>
      </Field>)}
      {remote && <label className="check"><input type="checkbox" checked={value.isActive ?? false} onChange={(e) => setValue({...value,isActive:e.target.checked})}/>Опубликовано в галерее</label>}
    </div>
    <Notice error={error}/>
    <div className="row">
      <button className="button primary" disabled={busy} onClick={() => replace(value)}>Применить к черновику</button>
      {remote && service.writes.includes('photo.update') && <button className="button" disabled={busy || !base} onClick={publish}>Сохранить метаданные в админке</button>}
    </div>
  </Modal>;
}

export function Gallery({ choose, close }: { choose: (photo: Picture) => void; close: () => void }) {
  const [query, setQuery] = useState('');
  const [filter, setFilter] = useState('');
  const [page, setPage] = useState(1);
  const [photos, setPhotos] = useState<Picture[]>([]);
  const [total, setTotal] = useState(0);
  const [busy, setBusy] = useState(true);
  const [error, setError] = useState('');
  useEffect(() => {
    let active = true;
    setBusy(true);
    setError('');
    api<{items:Picture[];totalCount:number}>('/cms/photos?page=' + page + '&q=' + encodeURIComponent(filter))
      .then((response) => { if (active) { setPhotos(response.items); setTotal(response.totalCount); } })
      .catch((e) => { if (active) setError(message(e)); })
      .finally(() => { if (active) setBusy(false); });
    return () => { active = false; };
  }, [page, filter]);
  return <Modal title="Галерея админки" close={close}>
    <form className="row search-form" onSubmit={(e) => { e.preventDefault(); setPage(1); setFilter(query); }}>
      <input aria-label="Поиск фотографии" placeholder="Поиск по Title" value={query} onChange={(e) => setQuery(e.target.value)}/>
      <button className="button"><Search size={17}/>Найти</button>
    </form>
    <Notice busy={busy} error={error}/>
    {!busy && !error && (photos.length
      ? <div className="photo-grid">{photos.map((photo) => <button className="picture-card" key={photo.id} onClick={() => choose(photo)}>
        {imageSrc(photo) && <img src={imageSrc(photo)} alt={photo.meta?.alt || ''} loading="lazy"/>}
        <strong>{photo.meta?.title || 'Фото #' + photo.id}</strong>
      </button>)}</div>
      : <Empty>Фотографии не найдены.</Empty>)}
    <div className="row between">
      <button className="button" disabled={page === 1 || busy} onClick={() => setPage(page - 1)}>Назад</button>
      <span className="muted">Страница {page} · {total} фото</span>
      <button className="button" disabled={page * 24 >= total || busy} onClick={() => setPage(page + 1)}>Дальше</button>
    </div>
  </Modal>;
}

export function UploadPhoto({ section, service, choose, local = false }: { section: 'photo' | 'photos'; service: Service; local?: boolean; choose: (photo: Picture) => void }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  if (!local && !service.upload) return null;
  return <div className="upload-photo">
    <label className={'button file-button' + (busy ? ' disabled' : '')}><Upload size={17}/>{busy ? 'Загрузка…' : local ? 'Добавить файл' : 'Загрузить в админку'}
      <input type="file" accept="image/jpeg,image/png" disabled={busy} onChange={async (e) => {
        const file = e.currentTarget.files?.[0];
        e.currentTarget.value = '';
        if (!file) return;
        if (!local && !window.confirm('Загрузить файл и создать общую запись фото в админке?')) return;
        setBusy(true); setError('');
        try { choose(await upload<Picture>(local ? '/photos/local' : '/cms/photos/upload/' + section, file)); }
        catch (error) { setError(message(error)); }
        finally { setBusy(false); }
      }}/>
    </label>
    <Notice error={error}/>
  </div>;
}

export function PhotoSearch({ initial, platform, chosen, select, only, max }: {
  initial: string; platform: string; chosen: Picture[]; select: (photo: Picture) => void; only?: PhotoBank; max?: number;
}) {
  const [query, setQuery] = useState(initial);
  const [sources, setSources] = useState<PhotoBank[]>([only ?? 'commons']);
  const [photos, setPhotos] = useState<Picture[]>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [searchError, setSearchError] = useState('');
  const [selecting, setSelecting] = useState(false);
  async function choose(photo: Picture) {
    setError('');
    if (photo.provider !== 'unsplash') { select(photo); return; }
    setSelecting(true);
    try {
      await api('/photos/unsplash/select', 'POST', { download_location:photo.download_location });
      select(photo);
    } catch (failure) { setError(message(failure)); }
    finally { setSelecting(false); }
  }
  return <section className="panel">
    <div className="section-title"><div className="section-icon"><Search size={18}/></div><h2>Поиск фото
      {only && <> · <a href={photoBanks[only].url} target="_blank" rel="noreferrer">{photoBanks[only].label}</a></>}
    </h2></div>
    {!only && <PhotoBankCheckboxes sources={sources} disabled={busy || selecting} change={(next) => {
      setSources(next); setPhotos(undefined); setSearchError(''); setError('');
    }}/>}
    <form className="row search-form wrap" onSubmit={async (e) => {
      e.preventDefault();
      if (busy || selecting || !query.trim() || !sources.length) return;
      setBusy(true); setError(''); setSearchError('');
      const results = await Promise.allSettled(sources.map((source) =>
        api<Picture[]>('/photos/search?' + new URLSearchParams({q:query,platform,source}))));
      setPhotos(results.some((result) => result.status === 'fulfilled')
        ? results.flatMap((result) => result.status === 'fulfilled' ? result.value : []) : undefined);
      setSearchError(results.map((result,index) => result.status === 'rejected'
        ? photoBanks[sources[index]].label + ' — ' + message(result.reason) : '').filter(Boolean).join(' '));
      setBusy(false);
    }}>
      <input aria-label="Что искать" value={query} placeholder="Например, Шереметевский дворец" onChange={(e) => setQuery(e.target.value)}/>
      <button className="button primary" disabled={busy || selecting || !query.trim() || !sources.length}>Найти</button>
    </form>
    {!sources.length && <small className="muted">{selectPhotoBankMessage}</small>}
    <Notice error={searchError} busy={busy}/>
    <Notice error={error}/>
    {!busy && photos && (photos.length ? <div className="photo-grid">
      {photos.map((item) => <article className="picture-card" key={item.id}>
        <a href={safeUrl(item.source)} target="_blank" rel="noreferrer"><img src={imageSrc(item)} alt={item.title || ''} loading="lazy"/></a>
        <strong>{item.title}</strong><small>{item.width} × {item.height} · {item.license}</small>
        <small>{photoCredit(item)}</small>
        {item.provider === 'unsplash' && <UnsplashDownload key={item.id} photo={item}/>}
        <button className="button compact" disabled={selecting || (max !== undefined && chosen.length >= max) || chosen.some((photo) => photo.id === item.id)} onClick={() => void choose(item)}><ImagePlus size={15}/>В подборку</button>
      </article>)}
    </div> : <Empty>По этим условиям не нашлось кадров. Попробуй другое название объекта.</Empty>)}
  </section>;
}
