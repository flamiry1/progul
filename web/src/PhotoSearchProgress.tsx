import { Camera, Check, CircleAlert, LocateFixed, MapPin, Search } from 'lucide-react';

type Stage = 'queued' | 'locating' | 'searching' | 'checking' | 'done' | 'incomplete' | 'saving';
type StopActivity = { name:string; stage:Stage; checked:number; matched:number };
export type PhotoActivity = {
  phase?:Stage; stops?:StopActivity[]; completed?:number; total?:number;
  query?:string; checked?:number; count?:number; limit?:number;
};

const stages = {
  queued: { label:'В очереди', icon:MapPin },
  locating: { label:'Уточняет место', icon:MapPin },
  searching: { label:'Ищет кадры', icon:Search },
  checking: { label:'Проверяет кадры', icon:LocateFixed },
  done: { label:'Готово', icon:Check },
  incomplete: { label:'Есть пропуски', icon:CircleAlert },
  saving: { label:'Собирает подборку', icon:Camera },
};

export function PhotoSearchProgress({ stage, title, detail, activity }: {
  stage:string; title?:string; detail?:string; activity:PhotoActivity;
}) {
  const { phase, stops, completed, total, query, checked, count, limit } = activity;
  const Icon = (phase && stages[phase]?.icon) || Camera;
  const value = completed ?? count;
  const max = total ?? limit;
  const caption = total ? `Остановок пройдено ${completed ?? 0} из ${total}`
    : limit ? `Подходит ${count ?? 0} из ${limit} фото` : undefined;
  return <section className="photo-search-progress" aria-label="Ход подбора фото">
    <div className="photo-search-heading">
      <span className="photo-search-icon"><Icon size={20} aria-hidden="true"/></span>
      <div role="status">
        <strong>{stage}</strong>
        {(query || title) && <div>{query || title}</div>}
        {detail && <small>{detail}</small>}
      </div>
    </div>
    {max !== undefined && value !== undefined && max > 0 && <>
      <progress value={value} max={max} aria-label={caption}/>
      <div className="photo-search-count">
        <span>{caption}</span>
        {checked !== undefined && checked > 0 && <span>Проверено {checked}</span>}
      </div>
    </>}
    {!!stops?.length && <ul className="photo-search-stops" aria-label="Остановки">
      {stops.map((stop) => {
        const {icon:StopIcon,label} = stages[stop.stage];
        return <li key={stop.name} data-stage={stop.stage}>
          <span className="photo-search-stop-icon"><StopIcon size={15} aria-hidden="true"/></span>
          <div className="photo-search-stop-body">
            <strong>{stop.name}</strong>
            <div className="photo-search-stop-meta">
              <small>{label}</small>
              {stop.checked > 0 && <small className="photo-search-stop-count">Подошло {stop.matched} из {stop.checked}</small>}
            </div>
          </div>
        </li>;
      })}
    </ul>}
  </section>;
}
