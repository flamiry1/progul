import { useEffect, useState } from 'react';
import { ArrowUpRight } from 'lucide-react';
import { api, type Fields, message, type ProgramKind } from './api';
import { Empty, Field, Notice } from './components';

const commonFields = { name: 'Название', sort: 'Сортировка' };
const routeFields = {
  ...commonFields, duration: 'Продолжительность', addressStartId: 'ID адреса начала',
  addressEndId: 'ID адреса окончания', guideId: 'ID гида',
  description: 'Описание · HTML', extraPay: 'Дополнительные расходы · HTML',
};
const longFields = ['description', 'extraPay'];
const idFields = ['addressStartId', 'addressEndId', 'guideId'];
type ScheduleDetails = { dates: { id: number; date: string }[]; prices: {
  id: number; dateStart: string; dateEnd: string; hotelId: number; hotelRoomId: number;
  priceCategoryId: number; daysAmount: number; value: number;
}[] };

function TourScheduleDetails({ programId, id }: { programId: number; id: number }) {
  const [details, setDetails] = useState<ScheduleDetails>();
  const [error, setError] = useState('');
  useEffect(() => {
    let active = true;
    void api<ScheduleDetails>(`/cms/tours/${programId}/schedules/${id}/details`)
      .then((data) => { if (active) setDetails(data); })
      .catch((failure) => { if (active) setError(message(failure)); });
    return () => { active = false; };
  }, [programId, id]);
  if (!details) return <Notice busy={!error} error={error}/>;
  return <div className="stack">
    <details><summary>Даты ({details.dates.length})</summary>
      {details.dates.length ? <ul className="plain-list">{details.dates.map(({ id, date }) => <li key={id}>{date}</li>)}</ul>
        : <p className="muted">Дат пока нет.</p>}
    </details>
    <details><summary>Тарифы ({details.prices.length})</summary>
      {details.prices.length ? <ul className="plain-list">{details.prices.map((price) => <li key={price.id}>
        <span className="grow"><strong>{price.dateStart} – {price.dateEnd}</strong>
          <small>Отель №{price.hotelId} · номер №{price.hotelRoomId} · категория №{price.priceCategoryId} · дней {price.daysAmount}</small>
        </span>
        <span>{price.value?.toLocaleString('ru-RU') ?? '—'}</span>
      </li>)}</ul> : <p className="muted">Тарифов пока нет.</p>}
    </details>
  </div>;
}

function sectionRows(entity: Fields, tour: boolean): Fields[] {
  const list = entity[tour ? 'schedules' : 'routes'];
  const ids = entity[tour ? 'schedulesId' : 'routesId'];
  const items: Fields[] = Array.isArray(list) ? list : [];
  return Array.isArray(ids) ? ids.map((id) => items.find((item) => String(item.id) === String(id)) ?? { id }) : items;
}

export function ProgramSection({ kind, programId, writable }: {
  kind: ProgramKind; programId: number; writable: boolean;
}) {
  const tour = kind === 'tour';
  const label = tour ? 'Расписание' : 'Маршрут';
  const programPath = `/cms/programs/${kind}/${programId}`;
  const adminUrl = `https://excurspb.ru/site-excurspb-manage/#/entity/${kind}/${programId}/${tour ? 'tour-schedule' : 'excursion-route'}/`;
  const [rows, setRows] = useState<Fields[]>([]);
  const [base, setBase] = useState<Fields>();
  const [changes, setChanges] = useState<Fields>({});
  const [busy, setBusy] = useState(true);
  const [error, setError] = useState('');
  const [success, setSuccess] = useState('');

  useEffect(() => {
    let active = true;
    void api<Fields>(programPath).then(({ entity }) => {
      if (active) setRows(sectionRows(entity, tour));
    }).catch((failure) => { if (active) setError(message(failure)); })
      .finally(() => { if (active) setBusy(false); });
    return () => { active = false; };
  }, [programPath, tour]);

  async function perform(task: () => Promise<void>) {
    if (busy) return;
    setError(''); setSuccess(''); setBusy(true);
    try { await task(); }
    catch (failure) { setError(message(failure)); }
    finally { setBusy(false); }
  }

  function edit(key: string, value: unknown) {
    setChanges((previous) => {
      const next = { ...previous };
      if ((base?.[key] ?? null) === value) delete next[key];
      else next[key] = value;
      return next;
    });
    setSuccess('');
  }

  async function open(id: number) {
    await perform(async () => {
      setBase(await api<Fields>(`${programPath}/sections/${id}`));
      setChanges({});
    });
  }

  const invalid = Object.entries(changes).some(([key, value]) =>
    (key === 'sort' && !Number.isInteger(value)) ||
    (idFields.includes(key) && value !== null && (!Number.isSafeInteger(value) || value <= 0)) ||
    (key === 'name' && tour && !value.trim()));

  async function save() {
    if (!base || invalid || !window.confirm(`Сохранить изменения в админке для записи №${base.id}?`)) return;
    await perform(async () => {
      const result = await api<Fields>(`${programPath}/sections/${base.id}`, 'PATCH', { base, changes });
      setRows((previous) => previous.map((row) => String(row.id) === String(result.id) ? { ...row, ...result } : row));
      setBase(result);
      setChanges({});
      setSuccess('Изменения сохранены в админке');
    });
  }

  const value = { ...base, ...changes };
  return <section className="panel">
    <div className="row between wrap">
      <h2>{tour ? 'Расписание тура' : 'Маршруты экскурсии'}</h2>
      <a className="button compact" href={base ? `${adminUrl}${base.id}/` : adminUrl} target="_blank" rel="noreferrer"><ArrowUpRight size={16}/>В админке</a>
    </div>
    <Notice busy={busy} error={error} success={success}/>
    {!busy && !error && !rows.length && <Empty>{tour ? 'Расписаний пока нет.' : 'Маршрутов пока нет.'}</Empty>}
    {!!rows.length && !base && <div className="list-panel">
      {rows.map((row) => <button className="list-entry" key={row.id} disabled={busy} onClick={() => void open(row.id)}>
        <span className="grow"><strong>{row.name || `${label} №${row.id}`}</strong>
          <small>№{row.id}{row.isActive === false ? ' · Скрыто' : ''}</small>
        </span>
        <ArrowUpRight size={17}/>
      </button>)}
    </div>}
    {base && <>
      <button className="button compact" disabled={busy} onClick={() => {
        if (Object.keys(changes).length && !window.confirm('Вернуться к списку без сохранения?')) return;
        setBase(undefined); setChanges({}); setSuccess(''); setError('');
      }}>К списку</button>
      <h3>{label} №{base.id}</h3>
      <div className="form-grid">
        {Object.entries(tour ? commonFields : routeFields).map(([key, title]) => <Field key={key} label={title}>
          {longFields.includes(key) ? <textarea rows={4} value={value[key] ?? ''} readOnly={!writable || busy} onChange={(event) => edit(key, event.target.value)}/>
            : key === 'sort' || idFields.includes(key) ? <input type="number" step={1} min={idFields.includes(key) ? 1 : undefined}
              value={value[key] ?? ''} readOnly={!writable || busy} onChange={(event) => edit(key, event.target.value === '' ? null : event.target.valueAsNumber)}/>
            : <input value={value[key] ?? ''} readOnly={!writable || busy} maxLength={key === 'name' ? 240 : undefined} onChange={(event) => edit(key, event.target.value)}/>}
        </Field>)}
      </div>
      <label className="check"><input type="checkbox" checked={value.isActive === true} disabled={!writable || busy} onChange={(event) => edit('isActive', event.target.checked)}/>Опубликовано</label>
      {invalid && <p className="muted">Проверь название, сортировку и ID.</p>}
      {tour && <TourScheduleDetails key={base.id} id={base.id} programId={programId}/>}
      <p className="muted">{tour ? 'Даты, тарифы и варианты размещения редактируются в админке.' : 'Расписание маршрута редактируется в админке.'}</p>
      {writable && <button className="button primary" disabled={busy || invalid || !Object.keys(changes).length} onClick={() => void save()}>Сохранить в админке</button>}
    </>}
  </section>;
}
