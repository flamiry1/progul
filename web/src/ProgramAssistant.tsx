import { useEffect, useRef, useState } from 'react';
import { useSessionState } from './sessionState';
import { ArrowLeft, LoaderCircle, Search, Upload } from 'lucide-react';
import { AgentPanel, type AssignmentWork } from './AgentPanel';
import { api, labels, message, upload, type AgentSelection, type Draft, type Fields, type MaterialKind, type ProgramKind, type Service } from './api';
import { editorialTasks, hasMaterialResult, isEditorialTask, MaterialReview, materialPages, materialTask, saveMaterialResult } from './AssistantMaterials';
import { Dropdown, Field, Empty, Notice } from './components';
import { allPhotoBanks, cmsPhotoId, PhotoBankCheckboxes, photoSourceName, selectPhotoBankMessage, usablePhotoBanks, type PhotoBank, type Picture } from './PhotoEditor';
import { PhotoSearchProgress, type PhotoActivity } from './PhotoSearchProgress';
import { ProgramReviewCard, type ProgramPhoto } from './ProgramReviewCard';
import { prepareProgramPlan, programAgentFormat, programFields, type ProgramPlan } from './programAgent';

const actions = {
  create_excursion: { label:'Завести экскурсию', kind:'excursion', create:true,
    prompt:'Собери новую неопубликованную экскурсию. Темы и содержательного описания достаточно для карточки, краткого описания и SEO. Заполни все четыре поля SEO: title, h1, description и keywords. Используй присланные место встречи и окончания, гида и длительность. Дата, время, цена и точный список остановок необязательны: не спрашивай их, если можно подготовить карточку, и не выдумывай. Для маршрута укажи известные точки и детали.' },
  update_excursion: { label:'Обновить экскурсию', kind:'excursion', create:false,
    prompt:'Исправь только то, что попросил пользователь в выбранной экскурсии. Сохраняй остальные поля. Не меняй SEO, цену, фото или маршрут без запроса.' },
  create_tour: { label:'Завести тур', kind:'tour', create:true,
    prompt:'Создай карточку тура по приложенному документу. Извлеки место встречи, даты и продолжительность; составь программу по дням (programByDays), подготовь название, описание, краткое описание и SEO. Если без важного факта карточку подготовить невозможно, задай вопрос. Даты из документа отрази в тексте и программе; не выдумывай тарифы.' },
  update_tour: { label:'Обновить тур', kind:'tour', create:false,
    prompt:'Обнови только запрошенные поля выбранного тура: описание, цену, SEO, программу по дням или фотографии. Сохраняй остальные данные. Не меняй тарифы, публикацию или даты без запроса.' },
} as const;
type Action = keyof typeof actions;
const updateScopes = [
  {value:'card',label:'Данные карточки'},
  {value:'photos',label:'Только фото'},
  {value:'both',label:'Данные и фото'},
] as const;
type Target = { kind: ProgramKind; id: number; entity: Fields; siteUrl?: string };
type ResultRow = { kind: ProgramKind; id: number; name: string };
type PhotoIssue = { reason:string; stops:string[] };
type PhotoSeason = 'any' | 'winter' | 'summer';
type PhotoCheck = { status:'running' | 'done' | 'failed'; note?:string; queries?:string[]; stop?:string; descriptions?:Record<string,string>; searchNames?:Record<string,string>; season?:PhotoSeason; sources?:PhotoBank[]; jobId?:string; progress?:string; activity?:PhotoActivity; excludeIds?:string[] };
type PhotoSelection = { photos:ProgramPhoto[]; missing:string[]; incomplete:string[]; issues?:PhotoIssue[] };

async function pollPhotoJob(id: string, input: unknown, progress: (text?: string, activity?: PhotoActivity) => void): Promise<PhotoSelection> {
  const path = '/photos/program-selection/jobs/' + id;
  for (;;) {
    try {
      await api(path,'POST',input);
      break;
    } catch (error) {
      if (!(error instanceof TypeError)) throw error;
      progress('Восстанавливаю связь с поиском…');
      await new Promise((resolve) => setTimeout(resolve,3000));
    }
  }
  for (;;) {
    await new Promise((resolve) => setTimeout(resolve,3000));
    try {
      const {result,stops,completed,total} = await api<PhotoActivity & {result:PhotoSelection | null}>(path);
      if (result) return result;
      progress(undefined,{stops,completed,total});
    } catch (error) {
      if (!(error instanceof TypeError)) throw error;
      progress('Восстанавливаю связь с поиском…');
    }
  }
}
type ReviewStatus = 'sent' | 'dismissed' | 'attempted' | 'partial' | 'failed' | 'sending' | 'interrupted';
type PhotoRetry = { id:string; previous:string; urls:string[]; status:ReviewStatus };
type Review = { requestId:string; action:Action; target?:Target; plan:ProgramPlan; route?:Fields; photosOnly?:boolean; photos:ProgramPhoto[]; searched:boolean; selected:(string | number)[]; check?:PhotoCheck; status?:ReviewStatus; statusDetails?:string[]; submissionId?:string; attachedPhotoUrls?:string[]; retry?:PhotoRetry };
type ReviewHistory = { versions:Review[]; active?:string };
type OpenReview = { kind:'program'; owner:string; id:string } | { kind:'material'; id:string };
type DraftRow = { location:OpenReview; title:string; type:string; status:string; pending:boolean };
/** Варианты на проверку живут вместе с чатом: в другом чате своя история. */
type ReviewStore = { chats:Record<string, ReviewHistory>; legacy?:ReviewHistory };
type TurnContext = { requestId:string; action:Action | ''; target?:Target; hasDocument:boolean; chatId?:string; material?:MaterialKind; pages?:number[]; brief?:Fields; photoCount?:number; photosOnly?:boolean; cardOnly?:boolean; searchPhotos?:boolean; wantsPhotos?:boolean; photoStops?:string[]; photoRouteText?:string; photoSeason?:PhotoSeason; photoSources?:PhotoBank[] };
const reviewsKey = 'progulki.assistant.reviews';
const contextKey = 'progulki.assistant.turn';
const photoSeasonKey = 'progulki.assistant.photoSeason';
type ReportWork = (stage: string, detail?: string, photoSearch?: PhotoActivity) => void;

function WorkNotice({ work }: { work?: AssignmentWork }) {
  if (!work) return null;
  if (work.photoSearch) return <PhotoSearchProgress stage={work.stage} title={work.title} detail={work.detail} activity={work.photoSearch}/>;
  return <div className="notice work-notice" role="status">
    <LoaderCircle size={17} className="spin" aria-hidden="true"/>
    <div>
      <strong>{work.stage}</strong>
      {work.title && <div>{work.title}</div>}
      {work.detail && <small>{work.detail}</small>}
    </div>
  </div>;
}
const photoSeasons = { winter:'Зимние', summer:'Летние' } as const;

function readLocal<T>(key: string): T | undefined {
  try { return JSON.parse(localStorage.getItem(key) ?? 'null') ?? undefined; }
  catch { return undefined; }
}
function readReviews(): ReviewStore {
  const saved = readLocal<Fields & {versions?:Review[]; active?:string; chats?:Record<string,ReviewHistory>}>(reviewsKey);
  const clean = (value: unknown) => (Array.isArray(value) ? value : [])
    .filter((item): item is Review => !!item && typeof item === 'object' && !!item.requestId && !!item.plan);
  if (saved?.chats && typeof saved.chats === 'object') {
    const chats: Record<string, ReviewHistory> = {};
    let shared: ReviewHistory | undefined;
    for (const [key, value] of Object.entries(saved.chats)) {
      const history: ReviewHistory = {
        versions: clean(value?.versions),
        active: typeof value?.active === 'string' ? value.active : undefined,
      };
      // Проверки, сохранённые без привязки к чату, переезжают в первый открытый чат.
      if (!key) { if (history.versions.length) shared = history; continue; }
      chats[key] = history;
    }
    return shared ? { chats, legacy: shared } : { chats };
  }
  // Прежний формат держал одну ленту на все чаты — покажем её в первом открытом чате.
  return { chats:{}, legacy:{ versions: clean(saved?.versions), active: typeof saved?.active === 'string' ? saved.active : undefined } };
}

const actionKeys = Object.keys(actions) as Action[];
const routeFields = ['name', 'duration', 'description', 'extraPay', 'addressStartId', 'addressEndId', 'guideId'];
const reviewStatus = {
  sent: { text:'Выполнено', tone:'success' },
  partial: { text:'Выполнено частично', tone:'warning' },
  failed: { text:'Не выполнено', tone:'error' },
  attempted: { text:'Отправка не подтверждена', tone:'warning' },
  sending: { text:'Отправляется в админку', tone:'' },
  interrupted: { text:'Отправка прервалась', tone:'warning' },
  dismissed: { text:'Отклонено', tone:'' },
};

function reviewTitle(item: Review): string {
  return item.plan.fields.name || item.target?.entity.name || actions[item.action].label;
}

function photoWork(item?: Review): AssignmentWork | undefined {
  const check = item?.check;
  if (!item || item.status || check?.status !== 'running') return;
  return {
    stage:check.stop ? 'Прогул ищет новые фото для остановки' : 'Прогул подбирает фото',
    title:reviewTitle(item),
    detail:check.progress && !/^\d+ из \d+$/.test(check.progress) ? check.progress : undefined,
    photoSearch:check.activity ?? {phase:'locating'},
  };
}

function materialStatus(item: Draft) {
  if (item.body.cmsId) return 'Отправлено в админку';
  if (item.body.cmsAttempted) return 'Нужна сверка';
  if (item.body.checked) return 'Проверено';
  return 'Готово к проверке';
}

function renderDraftRow(row: DraftRow, open: (location: OpenReview) => void) {
  return <li key={row.location.kind + ':' + row.location.id}>
    <button className="list-entry review-draft" type="button" onClick={() => open(row.location)}>
      <span className="review-draft-title"><strong>{row.title}</strong><small>{row.type} · {row.status}</small></span>
      <span className="review-draft-action">Открыть</span>
    </button>
  </li>;
}

function missingCreationFields(fields: Fields, kind: ProgramKind) {
  const validId = (value: unknown) => (typeof value === 'string' || typeof value === 'number')
    && Number.isSafeInteger(Number(value)) && Number(value) > 0;
  return [
    typeof fields.name !== 'string' || !fields.name.trim() ? 'название' : '',
    !validId(fields.pageId) ? 'раздел сайта' : '',
    kind === 'excursion' && !validId(fields.excursionTypeId) ? 'тип экскурсии' : '',
  ].filter(Boolean);
}

function decode(answer: string): Fields | undefined {
  try {
    const value = JSON.parse(answer.trim().match(/^```(?:json)?\s*([\s\S]*?)\s*```$/i)?.[1] ?? answer);
    return value && typeof value === 'object' && !Array.isArray(value) ? value : undefined;
  } catch { return undefined; }
}

function adminTarget(input: string) {
  try {
    const url = new URL(input);
    const match = url.hash.match(/^#\/entity\/(excursion|tour)\/(\d+)(?:\/|$)/);
    if (url.protocol !== 'https:' || url.hostname !== 'excurspb.ru' || !match || url.username || url.password) return;
    const id = Number(match[2]);
    return Number.isSafeInteger(id) && id > 0 ? {kind:match[1] as ProgramKind,id} : undefined;
  } catch { return undefined; }
}

function attachments(photos: Picture[]) {
  return photos.flatMap((photo) => {
    const id = cmsPhotoId(photo.id);
    return id ? [{id,isShowOnPage:photo.isShowOnPage ?? true}] : [];
  });
}

function pictures(entity: Fields): Picture[] {
  return (Array.isArray(entity.photosId) ? entity.photosId : []).map((item: Fields) => ({
    ...(entity.photos as Picture[] | undefined)?.find((photo) => String(photo.id) === String(item.id)),
    ...item, id:item.id,
  }));
}

function photoText(value: unknown): string {
  return typeof value === 'string' ? value.trim().replace(/\s+/gu,' ') : '';
}

function photoUpdatePlan(plan: ProgramPlan): ProgramPlan {
  return {...plan,fields:{},operations:plan.operations.filter(({path}) => /^\/cms\/photos\/\d+$/.test(path))};
}

function submissionInput(item: Review) {
  const {kind,create} = actions[item.action];
  const retry = item.retry;
  if ((!create || retry) && !item.target) throw new Error('Выберите карточку для записи.');
  const plan = retry ? {...item.plan,fields:{},operations:[],photos:undefined} : item.photosOnly ? photoUpdatePlan(item.plan) : item.plan;
  const fields = plan.fields;
  const programName = photoText(fields.name ?? item.target?.entity.name);
  return {
    kind,
    photosOnly:!!retry || item.photosOnly,
    retryFrom:retry?.previous,
    target:create && !retry ? undefined : {id:item.target!.id,base:item.target!.entity},
    fields,
    route:!retry && !item.photosOnly && item.route && Object.keys(item.route).length ? item.route : undefined,
    attachments:plan.photos ? attachments(plan.photos) : undefined,
    photos:item.photos.filter((photo) => retry ? !!photo.url && retry.urls.includes(photo.url) : item.selected.includes(photo.id)).map((photo) => {
      const label = photoText(photo.caption) || photoText(photo.stop);
      const caption = label || photoText(photo.title).replace(/\.(?:jpe?g|png|webp)$/iu,'').replace(/_/g,' ');
      const words = caption.split(' ').filter(Boolean).slice(0,5);
      const title = words.length >= 2 ? words.join(' ') : words.length ? 'Фото: ' + words[0] : 'Фото экскурсии';
      return {url:photo.url ?? '',thumbnail:photo.thumbnail,title,label,source:photo.source ?? '',
        enhancementId:photo.enhancementId,
        credit:[photoText(photo.author), photoSourceName(photo)].filter(Boolean).join(', '),
        fileTitle:label || programName || 'Фото программы'};
    }),
    operations:plan.operations.map(({path,base,changes}) => {
      const photo = path.match(/^\/cms\/photos\/(\d+)$/);
      if (photo) return {type:'photo',id:Number(photo[1]),update:{base,changes}};
      const section = path.match(/^\/cms\/programs\/(excursion|tour)\/(\d+)\/sections\/(\d+)$/);
      if (section && section[1] === kind && Number(section[2]) === item.target?.id) {
        return {type:'section',id:Number(section[3]),update:{base,changes}};
      }
      throw new Error('Проверьте выбранные записи для обновления.');
    }),
  };
}

type SubmissionResult = {
  status:'sent' | 'partial' | 'failed' | 'interrupted';
  details:string[]; programId?:number; entity?:Fields;
  cardCreated?:boolean; routeSaved?:boolean; attachedPhotos?:number;
  photoResults?:Record<string,{attached:boolean}>;
};
type SubmissionProgress = SubmissionResult | {status:'running'; stage:string; detail?:string};

async function followSubmission(item: Review, report: ReportWork, start: boolean): Promise<SubmissionResult> {
  const path = '/cms/assistant/program-submissions/' + (item.retry?.id ?? item.requestId);
  let accepted = false;
  let input: ReturnType<typeof submissionInput> | undefined;
  for (;;) {
    if (start) input ??= submissionInput(item);
    try {
      const state = start
        ? await api<SubmissionProgress>(path,'POST',input)
        : await api<SubmissionProgress>(path);
      accepted = true;
      start = false;
      if (state.status !== 'running') return state;
      report(state.stage,state.detail ?? undefined);
    } catch (failure) {
      const status = (failure as {status?:number})?.status;
      if (!accepted && !start && status === 404) {
        start = true;
        continue;
      }
      if (!(failure instanceof TypeError || status === 408 || (status !== undefined && status >= 500))) {
        if (!accepted) throw failure;
        return {status:'interrupted',details:['Не удалось проверить результат отправки. Проверьте карточку в админке.']};
      }
      start = false;
      report('Восстанавливаю связь с отправкой…');
    }
    await new Promise((resolve) => setTimeout(resolve,2000));
  }
}

function photoSubjectText(name: string, values: unknown, maxLength = 300): string {
  if (!values || typeof values !== 'object') return '';
  const normalized = name.toLocaleLowerCase('ru').replace(/ё/g,'е');
  const entry = Object.entries(values).find(([key]) =>
    key.trim().toLocaleLowerCase('ru').replace(/ё/g,'е') === normalized);
  return typeof entry?.[1] === 'string' ? entry[1].trim().slice(0,maxLength) : '';
}

function photoQueries(values: unknown): string[] {
  if (!Array.isArray(values)) return [];
  const seen = new Set<string>();
  const queries: string[] = [];
  for (const value of values) {
    if (typeof value !== 'string') continue;
    const query = value.trim().slice(0,150);
    const key = query.toLocaleLowerCase('ru').replace(/ё/g,'е').replace(/[^\p{L}\p{N}]+/gu,' ').trim();
    if (!key || seen.has(key)) continue;
    seen.add(key);
    queries.push(query);
  }
  return queries;
}

function routeLines(value: unknown): string[] {
  if (typeof value !== 'string') return [];
  return value.replace(/<li\b[^>]*>/gi,'\n- ')
    .replace(/<\/(?:li|p|h[1-6])\s*>|<br\s*\/?>/gi,'\n').replace(/<[^>]*>/g,'')
    .split(/\r?\n/).map((line) => line.trim()).filter(Boolean);
}

function routePhotoStops(value: unknown): string[] {
  const lines = routeLines(value);
  const heading = lines.findIndex((line) =>
    /(?:^|\s)(?:маршрут|точки маршрута|остановки(?: (?:на маршруте|по маршруту))?|в программе(?: (?:тура|экскурсии))?)\s*:\s*$/iu.test(line.replace(/[*_]/g,'')));
  if (heading < 0) return [];
  const stops: string[] = [];
  for (const line of lines.slice(heading + 1)) {
    const bullet = line.match(/^(?:[-*•–—]|\d+[.)])\s+(.+)$/u);
    if (!bullet) break;
    stops.push(bullet[1].split(/\s+[–—]\s+/u,1)[0].replace(/^\*+|\*+$/g,'').trim());
  }
  return photoQueries(stops);
}

function inlinePhotoRoute(value: unknown): string | undefined {
  for (const line of routeLines(value)) {
    const route = line.match(/(?:^|[.!?]\s+)(?:(?:на маршруте|по маршруту)\s+(?:(?:предусмотрены|запланированы)\s+)?остановки|остановки\s+(?:на маршруте|по маршруту)|(?:точки маршрута|маршрут|остановки)\s*:)\s*:?\s+([^.!?]+)/iu);
    if (route?.[1].trim()) return route[1].trim();
  }
}

function photoRoute(values: unknown[]) {
  for (const value of values) {
    const stops = routePhotoStops(value);
    if (stops.length) return {stops};
    const text = inlinePhotoRoute(value);
    if (text) return {text};
  }
}

function matchesPhotoRoute(stop: string, route: string): boolean {
  const words = (value: string): string[] => value.toLocaleLowerCase('ru').replace(/ё/g,'е').match(/[\p{L}\p{N}]+/gu) ?? [];
  const source = words(route);
  const anchors = words(stop).filter((word) => word.length >= 5);
  // Titles may be in the nominative while the description uses an inflected form.
  return anchors.length ? anchors.every((word) =>
    source.some((part) => part.startsWith(word.slice(0, Math.min(5, word.length - 2)))))
    : words(stop).some((word) => source.includes(word));
}

type EditorialPhotoRequest = {
  title:string; chat_id:string; queries:string[]; platform:'site' | 'dzen'; limit:number; season:PhotoSeason; sources?:PhotoBank[]; retry?:boolean;
};
const editorialPhotoKey = 'progulki.assistant.editorialPhotoJobs';

function editorialPhotoRequest(data: Fields, turn: TurnContext, chatId: string): EditorialPhotoRequest {
  const count = turn.photoCount ?? data.photoCount;
  return {
    title:[...photoText(data.title)].slice(0,240).join('') || labels.photos,
    chat_id:turn.chatId ?? chatId,
    queries:photoQueries(data.photoQueries).slice(0,3),
    platform:data.platform === 'dzen' ? 'dzen' : 'site',
    limit:Number.isSafeInteger(count) && count > 0 ? Math.min(count,18) : 6,
    season:turn.photoSeason ?? 'any',
    sources:turn.photoSources,
  };
}

async function followEditorialPhotoJob(id: string, input: EditorialPhotoRequest, report: ReportWork) {
  const path = '/photos/editorial-selection/jobs/' + id;
  let submitted = false;
  for (;;) {
    try {
      if (!submitted) {
        await api(path,'POST',input);
        submitted = true;
      }
      const state = await api<PhotoActivity & {status:'running'|'done'|'failed'|'deleted'; stage:string; error?:string}>(path);
      if (state.status === 'done' || state.status === 'deleted') return state.status;
      if (state.status === 'failed') throw new Error(state.error || 'Подбор фото не завершился.');
      const {phase,query,checked,count,limit} = state;
      report(state.stage,undefined,{phase,query,checked,count,limit});
    } catch (failure) {
      if ((failure as {status?:number})?.status === 404 && submitted) {
        submitted = false;
      } else if (!(failure instanceof TypeError)) {
        throw failure;
      }
      report('Восстанавливаю связь с поиском…');
    }
    await new Promise((resolve) => setTimeout(resolve,3000));
  }
}

const photoInstructions = 'Для этого задания включён поиск фотографий. Заполни photoQueries всеми остановками именно этой программы в порядке маршрута. Если переданы photoStops, используй их список. Если передан photoRouteText, бери места только из этого фрагмента, приведи названия к именительному падежу. Если несколько остановок в перечислении делят одно родовое слово, восстанови его в названии каждой. В остальных случаях используй текущий запрос, приложенный документ или описание выбранной карточки (target.fields). Пропусти места из других программ, места сбора и отправления без остановки и детали одной достопримечательности. Для визуальной проверки добавь в photoDescriptions короткие узнаваемые приметы, город и страну по материалам. В photoSearchNames можно уточнить название того же места. Ключи в обоих объектах — точные названия из photoQueries.';
const photosOnlyInstructions = 'Обновляй только фотографии выбранной карточки. Название и маршрут бери из target.fields, включая programByDays. Текущий запрос задаёт пожелания к фото для этой карточки. Верни action из контекста и данные о фото. Пропусти fields, route и sections. Для добавления найденных кадров достаточно photoQueries. Верни photoIds только при явной просьбе изменить существующие привязки: это полный список ID фото админки в нужном порядке. Для добавления фото из галереи используй только ID, которые указал пользователь. photoMeta верни только при явной просьбе изменить подписи или другие метаданные известных фото. Если информации не хватает, верни {"question":"один уточняющий вопрос"}.';

const actionInstructions = [
  'Только при создании экскурсии изучи все вопросы и ответы в catalog.faqs. В fields.faqsId выбери до пяти самых подходящих вопросов, обычно 2–5. Пропускай ответы, которые не подходят к формату, билетам, маршруту или аудитории этой экскурсии. В fields.tagsId выбери только теги из catalog.tags, которые обозначают тип или формат именно этой экскурсии. Не выбирай теги мест, сезона и тематики. Используй ID из справочников. Услуги, способы оплаты и условия приложение заполнит при записи.',
  'В новом SEO-блоке или при просьбе расширить семантику составь 12–18 разных релевантных ключевых фраз, если материалов достаточно. Включи запросы по формату экскурсии, городу, ключевым остановкам и особенностям маршрута. Верни одну строку через запятую. Не повторяй фразы с незначительными вариациями и не добавляй неподтверждённые места или условия.',
  'Сначала распознай намерение в последнем сообщении. «Расскажи», «покажи», «сообщи», «сколько стоит» и уточнения вроде «текущие цены» — вопросы о данных. Отвечай на них прямо в формате {"answer":"ответ"}. Выбранное действие применяй только если просят создать или изменить карточку. Если данных нет, скажи об этом.',
  'target.fields.priceFrom — цена от в рублях. Не добавляй условие «на человека», если его нет в материалах, и не представляй эту цену как список тарифов.',
  'Для запроса на запись верни объект по JSON Schema. Для новой экскурсии обязательны название и полный SEO-блок. Если для запрошенной операции не хватает сведений, верни {"question":"один конкретный вопрос"}.',
  'При создании или обновлении тура сведения о гиде не нужны. Не спрашивай о гиде и продолжай работу без этих сведений.',
  'В результате кроме стандартных полей можно вернуть summary (кратко по-русски) и route (только для новой экскурсии: name, duration, description, extraPay). Для маршрута экскурсии внеси известные место встречи и имя гида текстом в route.description; если пользователь указал ID адреса или гида, передай addressStartId, addressEndId или guideId числом. ID не выдумывай.',
  'Длительность в часах пиши как «2 ч.», приблизительную как «~ 2 ч.», диапазон как «2-3 ч.».',
  'Название карточки всегда в fields.name. SEO-заголовок в fields.seo.title. pageId и excursionTypeId — служебные поля: сам сопоставь раздел сайта и тип экскурсии со справочником админки. Никогда не проси пользователя указать ID или выбирать в каталоге админки. Если варианты неоднозначны, спроси по-человечески и предложи названия из справочника. Если справочник недоступен, пропусти эти ID, верни редакционное предложение и сообщи, что для записи нужно подключение к админке. Используй описание в HTML. Не придумывай факты или цену.',
  'Если пользователь только написал «новая экскурсия» или «заведи экскурсию», спроси сначала тему и что увидят гости. Остальное уточняй по мере необходимости. В вопросах и резюме используй обычный язык без названий полей API.',
  programAgentFormat.split('\n').slice(1).join('\n')
    .replace('длительность ставь в changes маршрута из sections', 'длительность новой экскурсии укажи в route.duration, а для существующей — в changes маршрута из sections')
    .replace('загрузку новых файлов и создание маршрутов этим форматом выполнить нельзя', 'маршрут для новой экскурсии подготавливай через route'),
].join('\n');

function proposal(answer: string) {
  const data = decode(answer);
  if (!data || data.question || typeof data.answer === 'string' || !actionKeys.includes(data.action)) return;
  const fields = data.fields && !Array.isArray(data.fields) && typeof data.fields === 'object'
    && Object.keys(data.fields).length > 0;
  if (fields || Array.isArray(data.photoIds) || data.sections?.length || data.photoMeta?.length || data.photoQueries?.length) return data;
}

function asksCurrentPrice(input: string, history: {role:string;text:string}[]) {
  const text = input.toLocaleLowerCase('ru').trim().replace(/[.!?]+$/, '');
  if (/^(?:сообщи|скажи|покажи) текущую$/.test(text)) {
    return history.slice(-2).some((turn) => /цен[ауые]|стоимост[ьи]/i.test(turn.text));
  }
  return /^(?:а )?(?:(?:какая|какие) )?текущ(?:ая цена|ие цены|ая стоимость)$/.test(text)
    || /^(?:а )?(?:про цен[ыу] расскажи|сколько стоит|(?:расскажи|скажи|сообщи|покажи) (?:про |текущ(?:ую|ие) )?(?:цен[уы]|стоимость))(?: тура| экскурсии)?$/.test(text);
}

export function ProgramAssistant({ service, drafts, refreshDrafts, chatSidebar, chatHeader, view = 'assistant', openReview, autoConnectCodex }: {
  service: Service; drafts: Draft[]; refreshDrafts: () => Promise<void>; chatSidebar?: HTMLDivElement | null; chatHeader?: HTMLDivElement | null; view?: 'assistant' | 'review'; openReview?: () => void;
  autoConnectCodex?: boolean;
}) {
  const [materialByChat,setMaterialByChat] = useState<Record<string, MaterialKind | ''>>(() =>
    readLocal<Record<string, MaterialKind | ''>>('progulki.assistant.tasks') ?? {});
  const [brief,setBrief] = useSessionState<Fields | undefined>('progulki.assistant.brief',() => undefined);
  const editorialDrafts = drafts.filter((draft) => isEditorialTask(draft.kind));
  const [action,setAction] = useState<Action | ''>(() => {
    try {
      const previous = localStorage.getItem('progulki.assistant.action') as Action;
      return actionKeys.includes(previous) ? previous : '';
    } catch { return ''; }
  });
  useEffect(() => {
    try { localStorage.setItem('progulki.assistant.action',action); } catch { /* History reports storage errors. */ }
  }, [action]);
  const [target,setTarget] = useSessionState<Target | null>('progulki.assistant.target',() => {
    const saved = readLocal<TurnContext>(contextKey)?.target;
    const valid = saved && Number.isSafeInteger(saved.id) && (saved.kind === 'excursion' || saved.kind === 'tour') && saved.entity;
    return valid && (!action || (!actions[action].create && actions[action].kind === saved.kind)) ? saved : null;
  });
  const [query,setQuery] = useSessionState('progulki.assistant.targetQuery',() => '');
  const [results,setResults] = useSessionState<ResultRow[]>('progulki.assistant.targetResults',() => []);
  const [document,setDocument] = useSessionState<{name:string;text:string} | undefined>('progulki.assistant.document',() => undefined);
  const [chatId,setChatId] = useState('');
  const activeChat = useRef(chatId);
  activeChat.current = chatId;
  const [chatSelection,setChatSelection] = useState<AgentSelection>();
  const material = materialByChat[chatId] ?? '';
  const [openDraft,setOpenDraft] = useSessionState<OpenReview | undefined>('progulki.review.open',() => undefined);
  const [draftFilter,setDraftFilter] = useSessionState<'pending' | 'completed' | undefined>('progulki.review.filter',() => undefined);
  const [reviews,setReviews] = useState<ReviewStore>(readReviews);
  const [includePhotos,setIncludePhotos] = useSessionState('progulki.assistant.searchPhotos',() => false);
  const [photosOnly,setPhotosOnly] = useSessionState('progulki.assistant.photosOnly',() => false);
  const canChooseUpdateScope = !material && (action ? !actions[action].create : !!target);
  const updatingPhotosOnly = canChooseUpdateScope && photosOnly;
  const updateScope = updatingPhotosOnly ? 'photos' : includePhotos ? 'both' : 'card';
  const searchPhotos = updatingPhotosOnly || includePhotos;
  const [savedPhotoSources,setPhotoSources] = useSessionState<PhotoBank[]>('progulki.assistant.photoSources',() => allPhotoBanks);
  const photoSources = usablePhotoBanks(savedPhotoSources);
  const pickingPhotos = material === 'photos' || (!material && searchPhotos);
  const [photoSeason,setPhotoSeason] = useState<PhotoSeason>(() => {
    const saved = readLocal<PhotoSeason>(photoSeasonKey);
    return saved === 'winter' || saved === 'summer' ? saved : 'any';
  });
  useEffect(() => {
    try { localStorage.setItem(photoSeasonKey,JSON.stringify(photoSeason)); } catch { /* Сезон сохраняется до закрытия страницы. */ }
  }, [photoSeason]);
  // Своя история только у своего чата: без активного чата проверок не показываем.
  const reviewHistory = (chatId ? reviews.chats[chatId] : undefined) ?? { versions:[] };
  const review = reviewHistory.versions.find((version) => version.requestId === reviewHistory.active);
  const [work,setWork] = useState<(AssignmentWork & { key: symbol })[]>([]);
  const [enhancingPhoto, setEnhancingPhoto] = useState<{requestId:string; id:ProgramPhoto['id']}>();
  const [agentWork,setAgentWork] = useState<AssignmentWork>();
  const busy = work.length > 0;
  const [error,setError] = useState('');
  const sent = useRef(readLocal<TurnContext>(contextKey));
  const photoJobs = useRef(new Set<string>());
  const submissions = useRef(new Set<string>());
  const newSubmissions = useRef(new Set<string>());
  const [editorialJobs,setEditorialJobs] = useState(() => readLocal<Record<string, EditorialPhotoRequest>>(editorialPhotoKey) ?? {});
  const editorialQueue = useRef(editorialJobs);
  const followedEditorialJobs = useRef(new Set<string>());
  const needsTarget = !material && (!action || !actions[action].create);
  const materialReview = chatId && editorialDrafts.find((draft) => draft.body.assistantChat === chatId);
  const latestPhotoRequest = sent.current?.material === 'photos' && sent.current.chatId === chatId
    ? sent.current.requestId : undefined;
  const photoStatusId = latestPhotoRequest && !editorialJobs[latestPhotoRequest]
    && !editorialDrafts.some((draft) => draft.body.assistantRequest === latestPhotoRequest)
    ? latestPhotoRequest : undefined;
  const [failedPhotoRequest,setFailedPhotoRequest] = useState<string>();

  useEffect(() => {
    if (!photoStatusId) return;
    let active = true;
    void api<{status:string}>('/photos/editorial-selection/jobs/' + photoStatusId).then(({status}) => {
      if (active) setFailedPhotoRequest(status === 'failed' ? photoStatusId : undefined);
    }).catch(() => {
      if (active) setFailedPhotoRequest(undefined);
    });
    return () => { active = false; };
  }, [photoStatusId]);

  useEffect(() => {
    try { localStorage.setItem('progulki.assistant.tasks',JSON.stringify(materialByChat)); }
    catch { /* The active task still works without browser storage. */ }
  }, [materialByChat]);

  useEffect(() => {
    try { localStorage.setItem(reviewsKey,JSON.stringify(reviews)); }
    catch { setError('Не удалось сохранить варианты на проверку в браузере.'); }
    // Счётчик в навигации обновляется по этому событию: число передаём сразу,
    // чтобы навигация не перечитывала и не разбирала всё хранилище проверок.
    const waiting = Object.values(reviews.chats).reduce((sum, history) => sum + (Array.isArray(history?.versions)
      ? history.versions.filter((version) => !version.status || version.status === 'sending').length : 0), 0);
    window.dispatchEvent(new CustomEvent('progulki:reviews', { detail: waiting }));
  }, [reviews]);

  // Открылся чат — старые проверки без привязки переезжают в него.
  useEffect(() => {
    if (!chatId) return;
    setReviews((current) => {
      if (!current.legacy) return current;
      const {legacy,...rest} = current;
      return {chats:{...rest.chats, [chatId]: rest.chats[chatId] ?? legacy}};
    });
    window.dispatchEvent(new Event('progulki:reviews'));
  }, [chatId]);

  function updateReviews(chat: string, change: (current: ReviewHistory) => ReviewHistory) {
    setReviews((store) => ({...store, chats:{...store.chats, [chat]: change(store.chats[chat] ?? {versions:[]})}}));
  }

  /** Чат удалили — вместе с ним убираем и его варианты на проверку. */  function dropChat(chat: string) {
    setReviews((store) => {
      const chats = {...store.chats};
      delete chats[chat];
      return {chats};
    });
  }

  function updateReview(chat: string, id: string, update: (item: Review) => Review) {
    updateReviews(chat,(current) => ({...current, versions:current.versions.map((item) => item.requestId === id ? update(item) : item)}));
  }

  function repeatPhotoSearch(owner: string, item: Review, stop?: string) {
    setError('');
    const sources = stop ? usablePhotoBanks(item.check?.sources) : photoSources;
    if (!sources.length) {
      setError(selectPhotoBankMessage);
      return;
    }
    const savedQueries = photoQueries(item.check?.queries);
    const knownStops = [...new Set([...savedQueries,...item.photos.flatMap((photo) => photo.stop ? [photo.stop] : [])])];
    if (stop && !knownStops.includes(stop)) return;
    const capture = sent.current;
    const matchingTurn = capture?.requestId === item.requestId && capture.chatId === owner;
    const notebook = matchingTurn ? readLocal<{chats?:{id:string;turns:{role:string;text:string}[];answer:string}[]}>('progulki.assistant.chat') : undefined;
    const chat = notebook?.chats?.find((entry) => entry.id === owner);
    const input = chat?.turns?.filter((turn) => turn.role === 'Ты').at(-1)?.text;
    const answer = decode(chat?.answer ?? '');
    const description = item.target?.entity.description;
    const source = photoRoute(item.photosOnly ? [description] : [input,description,item.route?.description,item.plan.fields.description]);
    const queryLists = [
      source?.stops ?? [], savedQueries, photoQueries(answer?.photoQueries),
    ];
    const queries = stop ? knownStops : queryLists.find((stops) => stops.length);
    const route = source?.text;
    if (!queries || (!stop && route && queries.some((name) => !matchesPhotoRoute(name,route)))) {
      setError('Список фото не совпадает с маршрутом. Запусти новый подбор из выбранной карточки.');
      return;
    }
    const descriptions = item.check?.descriptions ?? answer?.photoDescriptions;
    const searchNames = item.check?.searchNames ?? answer?.photoSearchNames;
    const displayed = item.photos.map((photo) => String(photo.id));
    const excludeIds = [...new Set([...displayed, ...(item.check?.excludeIds ?? []).slice().reverse()])].slice(0,720).reverse();
    updateReview(owner,item.requestId,(version) => ({...version,searched:true,
      check:{status:'running',queries,stop,descriptions,searchNames,season:stop ? item.check?.season ?? photoSeason : photoSeason,
        sources,jobId:crypto.randomUUID(),excludeIds}}));
  }

  function togglePhotoEnhancement(owner: string, item: Review, photo: ProgramPhoto) {
    if (busy || item.status || item.check?.status === 'running') return;
    const updatePhoto = (enhancementId?: string) => updateReview(owner,item.requestId,(version) => ({
      ...version,photos:version.photos.map((entry) => entry.id === photo.id ? {...entry,enhancementId} : entry),
    }));
    if (photo.enhancementId) {
      updatePhoto();
    } else {
      setEnhancingPhoto({requestId:item.requestId,id:photo.id});
      void handle(async () => {
        const {id} = await api<{id:string}>('/photos/enhance','POST',{url:photo.url,thumbnail:photo.thumbnail});
        updatePhoto(id);
      }, {stage:'Прогул улучшает фото',title:photo.caption || photo.stop || reviewTitle(item)})
        .finally(() => setEnhancingPhoto(undefined));
    }
  }

  async function load(kind: ProgramKind, id: number) {
    const item = await api<{entity:Fields;siteUrl?:string}>('/cms/programs/' + kind + '/' + id);
    setTarget({kind,id,...item});
    setResults([]);
  }

  async function handle(task: (report: ReportWork) => Promise<void>, progress: AssignmentWork) {
    const key = Symbol();
    setWork((current) => [...current,{...progress,key}]);
    setError('');
    const report: ReportWork = (stage,detail,photoSearch) => setWork((current) =>
      current.map((item) => item.key === key ? {...item,stage,detail,photoSearch:photoSearch ?? item.photoSearch} : item));
    try { await task(report); } catch (failure) { setError(message(failure)); }
    finally { setWork((current) => current.filter((item) => item.key !== key)); }
  }

  function writeEditorialQueue(queue: Record<string, EditorialPhotoRequest>) {
    editorialQueue.current = queue;
    try { localStorage.setItem(editorialPhotoKey, JSON.stringify(queue)); }
    catch { setError('Не удалось сохранить очередь подбора фото в браузере.'); }
    setEditorialJobs(queue);
  }

  function queueEditorialPhotos(id: string, input: EditorialPhotoRequest) {
    if (editorialQueue.current[id]) return;
    setFailedPhotoRequest((failed) => failed === id ? undefined : failed);
    writeEditorialQueue({...editorialQueue.current,[id]:input});
  }

  useEffect(() => {
    for (const [id,input] of Object.entries(editorialJobs)) {
      if (followedEditorialJobs.current.has(id)) continue;
      followedEditorialJobs.current.add(id);
      void handle(async (report) => {
        const status = await followEditorialPhotoJob(id,input,report);
        if (status === 'done') report('Прогул закончил подборку');
        await refreshDrafts();
      },{stage:'Прогул готовится к поиску',title:input.title,photoSearch:{phase:'locating'}}).finally(() => {
        const remaining = {...editorialQueue.current};
        delete remaining[id];
        writeEditorialQueue(remaining);
        followedEditorialJobs.current.delete(id);
      });
    }
  }, [editorialJobs]);
  async function find() {
    const value = query.trim();
    const link = adminTarget(value);
    if (link) {
      if (action && actions[action].kind !== link.kind) throw new Error('Ссылка ведёт на карточку другого типа.');
      await load(link.kind,link.id);
      return;
    }
    if (/^https?:/i.test(value)) throw new Error('Вставь ссылку на карточку экскурсии или тура из админки.');
    const kinds: ProgramKind[] = action ? [actions[action].kind] : ['excursion','tour'];
    const rows = (await Promise.all(kinds.map(async (kind) =>
      (await api<Omit<ResultRow,'kind'>[]>('/cms/programs/' + kind)).filter((row) =>
        String(row.id) === value || row.name.toLocaleLowerCase('ru').includes(value.toLocaleLowerCase('ru')))
        .slice(0,12).map((row) => ({...row,kind}))))).flat();
    setResults(rows);
    if (!rows.length) setError('Карточки не найдены.');
  }

  async function prepareTurn(input: string, history: {role:string;text:string}[]) {
    if (busy) throw new Error('Дождись завершения текущей операции.');
    if (pickingPhotos && !photoSources.length) throw new Error(selectPhotoBankMessage);
    if (material) {
      const pages = material === 'article' && service.connected
        ? await materialPages().catch(() => undefined) : undefined;
      const previous = editorialDrafts.find((draft) => draft.kind === material && draft.body.assistantChat === chatId);
      const count = material === 'photos' ? input.match(/(?:^|[^\p{L}\d])(\d{1,3})\s*(?:фото(?:графи[йия])?|кадр(?:а|ов)?|сним(?:ок|ка|ков)|изображени[еяй])(?![\p{L}])/iu)?.[1]
        ?? input.trim().match(/^(\d{1,3})$/)?.[1] : undefined;
      const turn: TurnContext = {requestId:crypto.randomUUID(),action:'',hasDocument:!!document,chatId,material,
        pages:pages?.map((page) => page.id),photoCount:count ? Number(count) : undefined,brief:material === 'article' ? brief : undefined,
        photoSeason,photoSources:material === 'photos' ? photoSources : undefined};
      const context = {document, brief:turn.brief, pages,
        previousMaterial:previous ? {title:previous.title,content:previous.body.content,seo:previous.body.seo} : undefined,
        conversation:history.slice(-12).map((item) => ({...item,text:item.text.slice(0,3000)}))};
      if (new TextEncoder().encode(JSON.stringify(context)).length > 175_000) {
        throw new Error('Материалы слишком объёмные для одного запроса. Сократи вложение или начни новый чат.');
      }
      localStorage.setItem(contextKey,JSON.stringify(turn));
      sent.current = turn;
      return {kind:'assistant_' + material,instruction:input + '\n\n' + materialTask(material),context:JSON.stringify(context)};
    }

    const config = action ? actions[action] : undefined;
    let currentTarget = config?.create ? undefined : target ?? undefined;
    if (updatingPhotosOnly && !currentTarget) throw new Error('Сначала выбери карточку, в которой нужно обновить фото.');
    if (currentTarget && asksCurrentPrice(input,history)) {
      const { entity } = service.connected
        ? await api<{entity:Fields}>('/cms/programs/' + currentTarget.kind + '/' + currentTarget.id)
        : currentTarget;
      const amount = Number(entity.priceFrom);
      const name = entity.name ? ' «' + entity.name + '»' : '';
      const card = (currentTarget.kind === 'tour' ? 'тура' : 'экскурсии') + name;
      const price = Number.isFinite(amount) && amount > 0 ? 'от ' + amount.toLocaleString('ru-RU') + ' ₽' : 'Цена не указана';
      return {answer:JSON.stringify({answer:'Цена ' + card + ' — ' + price,
        cardPrice:{name:entity.name,price}})};
    }

    const currentDocument = updatingPhotosOnly || config?.kind === 'excursion' || currentTarget?.kind === 'excursion'
      ? undefined : document;
    if (searchPhotos && currentTarget && service.connected) {
      const {kind,id} = currentTarget;
      const latest = await api<{entity:Fields;siteUrl?:string}>('/cms/programs/' + kind + '/' + id);
      currentTarget = {kind,id,...latest};
    }
    const kind = config?.kind ?? currentTarget?.kind ?? (currentDocument || /тур/i.test(input) ? 'tour' : /экскурс/i.test(input) ? 'excursion' : undefined);
    let catalog: Fields | undefined;
    if (service.connected && kind && (config?.create || (!config && !currentTarget))) {
      catalog = await api<Fields>('/cms/assistant/programs/' + kind);
      const words = input.toLocaleLowerCase('ru').match(/[\p{L}\p{N}]{4,}/gu) ?? [];
      const pages = Array.isArray(catalog.pages) ? catalog.pages : [];
      const id = catalog.defaults?.pageId;
      catalog = {...catalog,pages:pages.filter((page: Fields) => page.isActive !== false)
        .map((page: Fields) => ({id:page.id,name:page.name}))
        .sort((a,b) => Number(b.id === id) - Number(a.id === id)
          || Number(words.some((word) => String(b.name).toLocaleLowerCase('ru').includes(word)))
          - Number(words.some((word) => String(a.name).toLocaleLowerCase('ru').includes(word))))
        .slice(0,100)};
    }
    const description = currentTarget?.entity.description;
    const route = searchPhotos ? photoRoute(updatingPhotosOnly ? [description] : [input,currentDocument?.text,description]) : undefined;
    const isolated = updatingPhotosOnly || (searchPhotos && !!(route || currentTarget || currentDocument));
    const previous = !isolated && review && review.status !== 'dismissed' && review.status !== 'sent' &&
      (!action || action === review.action) && review.target?.id === currentTarget?.id && review.target?.kind === currentTarget?.kind
      ? review : undefined;
    const requestedAction = updatingPhotosOnly && currentTarget ? (currentTarget.kind === 'tour' ? 'update_tour' : 'update_excursion') : action;
    const cardOnly = canChooseUpdateScope && updateScope === 'card';
    const turn: TurnContext = {requestId:crypto.randomUUID(),action:requestedAction,target:currentTarget,hasDocument:!!currentDocument,chatId,
      photosOnly:updatingPhotosOnly,cardOnly,searchPhotos,photoStops:route?.stops,photoRouteText:route?.text,photoSeason,
      photoSources:searchPhotos ? photoSources : undefined};
    try { localStorage.setItem(contextKey,JSON.stringify(turn)); }
    catch { throw new Error('Не удалось сохранить контекст запроса в браузере.'); }
    sent.current = turn;
    const fields = currentTarget?.entity;
    const task = config?.prompt ?? 'Если пользователь просит внести правки, определи нужное действие. Для обновления нужна выбранная карточка, для нового тура — прикреплённый документ.';
    const photoTask = cardOnly ? 'Обновляй только данные карточки. Пропусти photoIds, photoMeta, photoQueries, photoDescriptions и photoSearchNames.'
      : searchPhotos ? photoInstructions : 'Поиск фотографий выключен. Пропусти photoQueries, photoDescriptions и photoSearchNames.';
    const payload = {
        action:turn.action || null, catalog, document:currentDocument, searchPhotos, photoStops:turn.photoStops, photoRouteText:turn.photoRouteText,
        previousProposal:previous ? {action:previous.action,fields:previous.plan.fields,route:previous.route} : undefined,
        target:currentTarget ? {id:currentTarget.id,kind:currentTarget.kind,fields:Object.fromEntries(Object.keys(programFields)
          .filter((key) => fields?.[key] !== undefined).map((key) => [key,typeof fields![key] === 'string' ? fields![key].slice(0,12000) : fields![key]])),
          photos:fields?.photosId,routes:fields?.routesId,schedules:fields?.schedulesId} : null,
    };
    const conversation = [];
    const bytes = new TextEncoder();
    for (const turn of (isolated ? [] : history.slice(-16).reverse())) {
      const item = { ...turn,text:turn.text.slice(0,10_000) };
      if (bytes.encode(JSON.stringify({...payload,conversation:[item,...conversation]})).length > 175_000) break;
      conversation.unshift(item);
    }
    return {
      kind:'assistant',
      freshSession:updatingPhotosOnly || (isolated && history.length > 0),
      instruction:input + '\n\n' + (updatingPhotosOnly ? photosOnlyInstructions : actionInstructions + '\nПри запросе на создание или изменение: ' + task) + '\n' + photoTask
        + (isolated ? '\nРаботай по материалам текущего задания.' : '\nУчитывай сведения из переписки (conversation), чтобы продолжить работу после восстановления истории.'),
      context:JSON.stringify({...payload,conversation}),
    };
  }

  async function preview(data: Fields, selection: AgentSelection | undefined, captured: TurnContext) {
    const owner = captured.chatId || chatId;
    if ((reviews.chats[owner]?.versions ?? []).some((version) => version.requestId === captured.requestId)) return;
    const proposed = data.action as Action;
    if (!actionKeys.includes(proposed) || (captured.action && captured.action !== proposed)) throw new Error('Ответ не соответствует выбранному действию.');
    const config = actions[proposed];
    if (captured.photosOnly && config.create) throw new Error('Режим «Только фото» доступен для существующей карточки.');
    const item = captured.target;
    const base = config.create ? {} : item?.entity ?? {};
    if (!config.create && (!item || item.kind !== config.kind)) throw new Error('Сначала выбери карточку для обновления и отправь задание снова.');
    if (proposed === 'create_tour' && !captured.hasDocument) throw new Error('Прикрепи документ с программой тура и отправь задание снова.');
    const namedQueries = photoQueries(data.photoQueries);
    const sourceText = captured.photoRouteText;
    if (sourceText && (!namedQueries.length || namedQueries.some((stop) => !matchesPhotoRoute(stop,sourceText)))) {
      throw new Error('Прогул не смог привязать список фото к этому маршруту. Попробуй запустить задание ещё раз.');
    }
    const name = captured.photosOnly ? item?.entity.name : data.fields?.name ?? item?.entity.name;
    const querySources = [
      photoQueries(captured.photoStops),
      config.create && !sourceText ? routePhotoStops(data.route?.description) : [],
      namedQueries,
      config.create || (captured.searchPhotos ?? captured.wantsPhotos) ? photoQueries([name]) : [],
    ];
    const queries = captured.searchPhotos === false ? [] : querySources.find((stops) => stops.length) ?? [];
    const plan = await prepareProgramPlan(JSON.stringify({
      fields:captured.photosOnly ? undefined : data.fields,
      sections:captured.photosOnly ? undefined : data.sections,
      photoIds:captured.cardOnly ? undefined : data.photoIds,
      photoMeta:captured.cardOnly ? undefined : data.photoMeta,
    }),selection?.model ?? null,{
      service, kind:config.kind,id:config.create ? undefined : item?.id,base,fields:base,photos:pictures(base),allowEmpty:queries.length > 0,
    });
    const route = proposed === 'create_excursion' && data.route && typeof data.route === 'object'
      ? Object.fromEntries(routeFields.flatMap((key) => {
        const value = data.route[key];
        return (key.endsWith('Id') ? Number.isSafeInteger(value) && value > 0 : typeof value === 'string') ? [[key,value]] : [];
      })) : undefined;
    const version: Review = {requestId:captured.requestId,action:proposed,target:config.create ? undefined : item,
      plan,route,photosOnly:captured.photosOnly,photos:[],searched:queries.length > 0,selected:[],
      check:queries.length ? {status:'running',queries,descriptions:data.photoDescriptions,searchNames:data.photoSearchNames,
        season:captured.photoSeason ?? 'any',sources:captured.photoSources} : undefined};
    updateReviews(owner,(current) => current.versions.some((entry) => entry.requestId === version.requestId)
      ? current : {active:version.requestId,versions:[...current.versions,version]});
  }

  useEffect(() => {
    for (const [owner, history] of Object.entries(reviews.chats)) {
      for (const item of history.versions) {
        const check = item.check;
        const queries = check?.stop ? [check.stop] : check?.queries;
        if (item.status || check?.status !== 'running' || !queries?.length || photoJobs.current.has(item.requestId)) continue;
        photoJobs.current.add(item.requestId);
        const subjects = queries.map((name) => ({name,description:photoSubjectText(name,check.descriptions),
          search_name:photoSubjectText(name,check.searchNames,150) || undefined}));
        void pollPhotoJob(check.jobId ?? item.requestId,{
          subjects,season:check.season ?? 'any',sources:check.sources,exclude_ids:check.excludeIds ?? [],
        }, (progress,activity) => updateReview(owner,item.requestId,(version) => {
          if (version.check?.status !== 'running') return version;
          const nextActivity = activity ?? version.check.activity;
          return version.check.progress === progress && JSON.stringify(version.check.activity) === JSON.stringify(nextActivity)
            ? version : {...version,check:{...version.check,progress,activity:nextActivity}};
        }
        )).then(({photos,missing,incomplete,issues}) => {
          const note = [
            check.excludeIds && !photos.length && !incomplete.length
              ? (check.stop ? 'Для этой остановки новых подходящих фото не нашлось.' : 'Других подходящих фото не нашлось.') :
              missing.length ? (check.excludeIds ? 'Новых фото нет для: ' : 'Без подходящих фото: ') + missing.join(', ') + '.' : '',
            ...(issues?.length ? issues.map(({reason,stops}) => reason + ' (' + stops.join(', ') + ')')
              : incomplete.length ? ['Подбор завершился с ошибкой для: ' + incomplete.join(', ') + '.'] : []),
          ].filter(Boolean).join(' ');
          updateReview(owner,item.requestId,(version) => {
            const kept = version.photos.filter((photo) => version.selected.includes(photo.id) || (check.stop && photo.stop !== check.stop));
            const keptIds = new Set(kept.map((photo) => String(photo.id)));
            const keptUrls = new Set(kept.map((photo) => photo.url).filter(Boolean));
            return {...version,
              photos:photos.length ? [...kept,...photos.filter((photo) => !keptIds.has(String(photo.id)) && !keptUrls.has(photo.url))] : version.photos,
              check:{...check,status:photos.length || !incomplete.length ? 'done' : 'failed',note}};
          });
        }).catch((failure) => {
          updateReview(owner,item.requestId,(version) => ({...version,check:{...check,status:'failed',
            note:'Подбор фото не завершился. ' + message(failure)}}));
        }).finally(() => photoJobs.current.delete(item.requestId));
      }
    }
  }, [reviews]);

  function submit(owner: string, item: Review, urls?: string[]) {
    if (urls ? !item.target || !item.status || !urls.length || item.status === 'sending' : !!item.status) return;
    const retry = urls && item.status ? {
      id:crypto.randomUUID(),previous:item.submissionId ?? item.requestId,urls,status:item.status,
    } : undefined;
    const history = reviews.chats[owner];
    const next: ReviewStore = {...reviews,chats:{...reviews.chats,[owner]:{
      ...history,versions:history.versions.map((version) => version.requestId === item.requestId
        ? {...version,status:'sending',retry,statusDetails:retry ? version.statusDetails : undefined} : version),
    }}};
    try {
      localStorage.setItem(reviewsKey,JSON.stringify(next));
      newSubmissions.current.add(item.requestId);
      setReviews(next);
      setError('');
    } catch {
      setError('Не удалось сохранить задачу в браузере.');
    }
  }

  useEffect(() => {
    for (const [owner,history] of Object.entries(reviews.chats)) {
      for (const item of history.versions) {
        if (item.status !== 'sending' || submissions.current.has(item.requestId)) continue;
        submissions.current.add(item.requestId);
        const start = newSubmissions.current.delete(item.requestId);
        void handle(async (report) => {
          try {
            const state = await followSubmission(item,report,start);
            const {kind,create} = actions[item.action];
            if (state.entity && state.programId && owner === activeChat.current) {
              setTarget({kind,id:state.programId,entity:state.entity});
              if (create) setAction(kind === 'tour' ? 'update_tour' : 'update_excursion');
            }
            const confirmed = state.status === 'partial' || state.status === 'interrupted' ? [
              state.cardCreated && 'Карточка создана.',
              state.routeSaved && 'Маршрут сохранён.',
              state.attachedPhotos && 'Прикреплено ' + state.attachedPhotos + ' фото.',
            ].filter((detail): detail is string => typeof detail === 'string') : [];
            const attached = [...new Set([...(item.attachedPhotoUrls ?? []),
              ...Object.entries(state.photoResults ?? {}).flatMap(([url,result]) => result.attached ? [url] : [])])];
            const pending = item.photos.filter((photo) => photo.url && item.selected.includes(photo.id) && !attached.includes(photo.url)).length;
            const checkOtherEdits = !!item.retry && !item.photosOnly
              && (!!item.route || Object.keys(item.plan.fields).length > 0 || item.plan.operations.length > 0);
            updateReview(owner,item.requestId,(version) => ({
              ...version,
              target:state.entity && state.programId ? {kind,id:state.programId,entity:state.entity} : version.target,
              retry:undefined,submissionId:item.retry?.id ?? item.requestId,attachedPhotoUrls:attached,
              status:item.retry && state.status === 'sent' && (pending || checkOtherEdits) ? 'partial' : state.status,
              statusDetails:[...confirmed,...state.details,
                ...(checkOtherEdits ? ['Повторены только фотографии. Остальные правки проверьте отдельно.'] : []),
                ...(item.retry && state.status === 'sent' && pending ? ['Осталось прикрепить фото: ' + pending + '.'] : [])],
            }));
          } catch (failure) {
            updateReview(owner,item.requestId,(version) => ({...version,retry:undefined,status:item.retry?.status}));
            throw failure;
          } finally {
            submissions.current.delete(item.requestId);
          }
        },{stage:'Проверяю состояние отправки…',title:reviewTitle(item)});
      }
    }
  }, [reviews]);

  const result = review?.status && reviewStatus[review.status];
  const isProgramResult = !!review && (!materialReview
    || sent.current?.requestId === review.requestId || !material);
  const draftOwner = openDraft?.kind === 'program' ? openDraft.owner : undefined;
  const openedReview = openDraft?.kind === 'program'
    ? reviews.chats[openDraft.owner]?.versions.find((item) => item.requestId === openDraft.id)
    : undefined;
  const openedPlan = openedReview?.photosOnly ? photoUpdatePlan(openedReview.plan) : openedReview?.plan;
  const pendingPhotoUrls = openedReview?.target && (openedReview.status === 'failed' || openedReview.status === 'partial' || openedReview.status === 'interrupted')
    ? openedReview.photos.flatMap((photo) => photo.url && openedReview.selected.includes(photo.id)
      && !openedReview.attachedPhotoUrls?.includes(photo.url) ? [photo.url] : [])
    : [];
  const openedBase = openedReview?.target?.entity;
  const reviewBase = openedReview?.photosOnly && openedBase ? {name:openedBase.name} : openedBase;
  const hasPhotoEdits = !!openedReview && (openedReview.selected.length > 0
    || openedReview.plan.photos !== undefined || photoUpdatePlan(openedReview.plan).operations.length > 0);
  const canLimitReviewToPhotos = !!openedReview?.target && (hasPhotoEdits || openedReview.photos.length > 0 || openedReview.photosOnly)
    && (Object.keys(openedReview.plan.fields).length > 0 || openedReview.plan.operations.some(({path}) => path.includes('/sections/')));
  const openedMaterial = openDraft?.kind === 'material'
    ? editorialDrafts.find((item) => item.id === openDraft.id) : undefined;
  const openedStatus = openedReview?.status && reviewStatus[openedReview.status];
  const draftRows: DraftRow[] = [
    ...Object.entries(reviews.chats).reverse().flatMap(([owner, history]) =>
      history.versions.slice().reverse().map((item) => ({
        location:{kind:'program' as const,owner,id:item.requestId}, title:reviewTitle(item),
        type:actions[item.action].label, status:item.status ? reviewStatus[item.status].text
          : item.check?.status === 'running' ? 'Подбираются фотографии' : 'Готово к проверке',
        pending:!item.status || item.status === 'sending',
      }))),
    ...editorialDrafts.map((item) => ({
      location:{kind:'material' as const,id:item.id}, title:item.title, type:labels[item.kind],
      status:materialStatus(item), pending:!item.body.checked && !item.body.cmsAttempted && !item.body.cmsId,
    })),
  ];
  const pendingDrafts = draftRows.filter((row) => row.pending);
  const completedDrafts = draftRows.filter((row) => !row.pending);
  const activeFilter = draftFilter ?? (pendingDrafts.length || !completedDrafts.length ? 'pending' : 'completed');
  const visibleDrafts = activeFilter === 'pending' ? pendingDrafts : completedDrafts;
  const foregroundWork = work.at(-1) ?? agentWork;
  const assignmentWork = foregroundWork ?? photoWork(review);
  const runningReview = Object.values(reviews.chats).flatMap(({versions}) => versions)
    .find((item) => !item.status && item.check?.status === 'running');
  const reviewWork = foregroundWork ?? photoWork(openedReview) ?? photoWork(runningReview);

  function showDraft(location: OpenReview) {
    setOpenDraft(location);
    setError('');
    window.scrollTo({top:0});
  }

  const targetPicker = <div className="stack">
    <div className="row wrap">
      <input aria-label="Название или ссылка на админку" placeholder="Название или ссылка на админку"
        value={query} disabled={canChooseUpdateScope && busy}
        onChange={(event) => {
          setQuery(event.target.value);
          if (action && canChooseUpdateScope) {
            setTarget(null);
            setResults([]);
          }
        }} onKeyDown={(event) => {
          if (event.key === 'Enter' && service.connected && query.trim() && !busy) {
            void handle(find,{stage:'Ищу карточку в админке…',title:query.trim()});
          }
        }}/>
      <button type="button" className="button compact" disabled={!service.connected || !query.trim() || busy}
        onClick={() => void handle(find,{stage:'Ищу карточку в админке…',title:query.trim()})}><Search size={16}/>Найти карточку</button>
    </div>
    {target && <p className="muted">Выбрано: {target.entity.name}</p>}
    {updatingPhotosOnly && !service.connected && <small className="muted">Подключите админку, чтобы выбрать карточку.</small>}
    {!!results.length && <div className="list-panel">{results.map((row) => <button key={row.kind + row.id} type="button" className="list-entry"
      disabled={busy} onClick={() => void handle(() => load(row.kind,row.id),{stage:'Открываю карточку…',title:row.name})}>{row.name}</button>)}</div>}
  </div>;
  const seasonPicker = <div className="row wrap" role="group" aria-label="Сезон для фото">
    <span>Сезон для фото</span>
    {(Object.keys(photoSeasons) as (keyof typeof photoSeasons)[]).map((season) =>
      <label key={season} className="check"><input type="checkbox" checked={photoSeason === season}
        onChange={(event) => setPhotoSeason(event.target.checked ? season : 'any')}/>{photoSeasons[season]}</label>)}
  </div>;

  return <div className="assistant-workspace">
   <div className="assistant-view" hidden={view !== 'assistant'}>
    <AgentPanel kind="excursion" context={() => ''} prepareTurn={prepareTurn} historyKey="progulki.assistant.chat" autoConnectCodex={autoConnectCodex}
      chatSidebar={chatSidebar} chatHeader={chatHeader}
      assignmentInput={updatingPhotosOnly ? {
        defaultText:'Подбери фотографии по маршруту выбранной программы.',
        label:'Пожелания к фото (необязательно)',
        placeholder:'Например, нужны виды озера и гор',
        submitLabel:'Подобрать фото',
        disabled:busy || !target || !service.connected || !photoSources.length,
      } : undefined}
      onAssignmentWork={setAgentWork}
      onChatChange={(id,_title,selection) => {
        if (chatId && id !== chatId) setBrief(undefined);
        setChatId(id); setChatSelection(selection);
      }} onChatDelete={dropChat}
      displayAnswer={(answer) => {
        const data = decode(answer);
        const text = data?.answer || data?.question || data?.summary || (proposal(answer) || editorialTasks.some((kind) => hasMaterialResult(kind,data)) ? 'Подготовил вариант для проверки.' : answer);
        return String(text).replace(/\bpageId\b/gi,'раздел сайта').replace(/\bexcursionTypeId\b/gi,'тип экскурсии');
      }}
      onAnswer={(answer,model,agent) => {
        const selection = {agent,model};
        const turn = sent.current;
        const data = decode(answer);
        const task = turn?.material;
        if (task && data && hasMaterialResult(task,data)) {
          if (editorialDrafts.some((draft) => draft.body.assistantRequest === turn.requestId)) return;
          if (task === 'photos') {
            queueEditorialPhotos(turn.requestId, editorialPhotoRequest(data,turn,chatId));
          } else {
            void handle(async (report) => {
              await saveMaterialResult(task,data,{...turn,chatId:turn.chatId ?? chatId});
              report('Обновляю список черновиков…');
              await refreshDrafts();
            },{stage:'Сохраняю материал на проверку…',title:photoText(data.title) || labels[task]});
          }
        } else if (turn && !turn.material) {
          const result = proposal(answer);
          if (result) void handle(() => preview(result,selection,turn),{
            stage:'Готовлю карточку к проверке…',title:photoText(result.fields?.name) || photoText(turn.target?.entity.name),
          });
        }
      }}
      answerAction={(answer,owner) => {
        const turn = sent.current;
        const data = decode(answer);
        if (turn?.material === 'photos' && turn.chatId === owner && data && hasMaterialResult('photos',data)
          && turn.requestId === photoStatusId && turn.requestId === failedPhotoRequest) {
          return <button className="button compact" type="button" disabled={busy}
            onClick={() => queueEditorialPhotos(turn.requestId, {...editorialPhotoRequest(data,turn,owner),retry:true})}>Повторить подбор фото</button>;
        }
        if (typeof data?.question === 'string' && data.question.trim()) {
          const question = photoText(data.question).replace(/\bpageId\b/gi,'раздел сайта')
            .replace(/\bexcursionTypeId\b/gi,'тип экскурсии');
          return <div className="assignment-clarification" role="status"><strong>Нужно уточнить</strong><p>{question}</p></div>;
        }
        if (typeof data?.cardPrice?.price === 'string') {
          return <div className="assignment-fact"><span>Цена {photoText(data.cardPrice.name) ? '· ' + photoText(data.cardPrice.name) : 'в карточке'}</span><strong>{data.cardPrice.price}</strong></div>;
        }
        const old = proposal(answer);
        if (turn && !turn.material && turn.chatId === owner && typeof old?.fields?.title === 'string'
          && !reviews.chats[owner]?.versions.some((version) => version.requestId === turn.requestId)) {
          return <button className="button compact" type="button" disabled={busy} onClick={() => void handle(async () => {
            const result = await api<Fields>('/agents/program-reply/validate','POST',{answer,action:turn.action || undefined});
            await preview(result,chatSelection,turn);
        },{stage:'Восстанавливаю карточку…'})}>Восстановить карточку</button>;
        }
        if (!old && !editorialTasks.some((kind) => hasMaterialResult(kind,data))) {
          return <p className="muted" role="status">Материал для проверки не подготовлен. Уточни, какой результат нужен.</p>;
        }
      }}
      assignmentStatus={<>
        <Notice error={error}/>
        <WorkNotice work={assignmentWork}/>
        {(review || materialReview) && <div className="assignment-result">
          {foregroundWork && sent.current?.requestId !== (isProgramResult ? review?.requestId : materialReview && materialReview.body.assistantRequest)
            && <small className="muted">Предыдущий результат</small>}
          <strong className="assignment-result-status" data-tone={isProgramResult ? result && result.tone : undefined}>{isProgramResult
            ? result ? result.text : review?.check?.status === 'running' ? 'Подбираются фотографии' : 'Готово к проверке'
            : materialReview && (materialReview.body.checked || materialReview.body.cmsId) ? 'Проверено' : 'Готово к проверке'}</strong>
          <span>{isProgramResult && review
            ? review.plan.fields.name || review.target?.entity.name || actions[review.action].label
            : materialReview ? materialReview.title : ''}</span>
          {openReview && <button className="button compact" type="button" onClick={() => {
            if (isProgramResult && review) showDraft({kind:'program',owner:chatId,id:review.requestId});
            else if (materialReview) showDraft({kind:'material',id:materialReview.id});
            openReview();
          }}>Открыть результат</button>}
        </div>}
      </>}
      assignmentOptions={<div className="assistant-options">
        <div className="assignment-controls">
        <Field label="Тип задания"><Dropdown value={material || action} choices={[{value:'',label:'Определить автоматически'},
          ...actionKeys.map((key) => ({value:key,label:actions[key].label,group:'Программы'})),
          ...editorialTasks.map((kind) => ({value:kind,label:labels[kind],group:'Материалы'}))]} onChange={(value) => {
          const next = isEditorialTask(value) ? '' : value as Action | '';
          setMaterialByChat((current) => ({...current,[chatId]:isEditorialTask(value) ? value : ''}));
          setAction(next); setResults([]);
          if (next && (actions[next].create || actions[next].kind !== target?.kind)) setTarget(null);
        }}/></Field>
        {!material && !canChooseUpdateScope && <label className="check assignment-photo-toggle"><input type="checkbox" checked={includePhotos}
          onChange={(event) => setIncludePhotos(event.target.checked)}/>Искать фото</label>}
        </div>
        {canChooseUpdateScope && targetPicker}
        {canChooseUpdateScope && <fieldset className="assignment-scope">
          <legend>Что обновить</legend>
          <div className="row wrap">
            {updateScopes.map(({value,label}) => <label key={value} className="check assignment-photo-toggle">
              <input type="radio" name="program-update-scope" checked={updateScope === value} onChange={() => {
                setPhotosOnly(value === 'photos');
                setIncludePhotos(value === 'both');
              }}/>{label}
            </label>)}
          </div>
        </fieldset>}
        {pickingPhotos && <>
          <PhotoBankCheckboxes sources={photoSources} change={setPhotoSources}/>
          {!photoSources.length && <small className="muted">{selectPhotoBankMessage}</small>}
        </>}
        <details className="assignment-materials">
        <summary>Материалы и параметры</summary>
        <div className="stack">
        {pickingPhotos && seasonPicker}
        {action === 'create_excursion' && <p className="muted">Пришли тему и описание. Место встречи, гида и длительность можно указать, если они известны.</p>}
        {needsTarget && !canChooseUpdateScope && targetPicker}
        {!updatingPhotosOnly && (material === 'article' || material === 'dzen' || (!material && (!action || action === 'create_tour' || action === 'update_tour'))) && <div className="row wrap">
          <label className="button file-button compact"><Upload size={16}/>Прикрепить DOC, DOCX или PDF
            <input type="file" aria-label="Исходный документ" accept=".doc,.docx,.pdf" disabled={busy} onChange={(event) => {
              const file = event.currentTarget.files?.[0]; event.currentTarget.value = '';
              if (file) void handle(async () => setDocument(await upload('/assistant/document',file)),{stage:'Читаю исходный документ…',title:file.name});
            }}/></label>
          {document && <span>{document.name} <button type="button" className="link" onClick={() => setDocument(undefined)}>Убрать</button></span>}
        </div>}
        {material === 'article' && <div className="row wrap">
          <label className="button file-button compact"><Upload size={16}/>Прикрепить ТЗ XLSX
            <input type="file" aria-label="ТЗ статьи" accept=".xlsx" disabled={busy} onChange={(event) => {
              const file = event.currentTarget.files?.[0]; event.currentTarget.value = '';
              if (file) void handle(async () => setBrief(await upload<Fields>('/materials/brief',file)),{stage:'Читаю техническое задание…',title:file.name});
            }}/></label>
          {brief && <span>{brief.name} <button type="button" className="link" onClick={() => setBrief(undefined)}>Убрать</button></span>}
        </div>}
        </div>
        </details>
      </div>}/>

   </div>
   <div className="review-view" hidden={view !== 'review'}>
    <header className="page-head"><div>
      <h1>На проверку</h1>
    </div></header>
    <Notice error={error}/>
    <WorkNotice work={reviewWork}/>
    {(openedReview || openedMaterial) ? <button className="button compact review-back" type="button" onClick={() => {
      setOpenDraft(undefined);
      setError('');
      window.scrollTo({top:0});
    }}><ArrowLeft size={16}/>К списку черновиков</button> : <>
      <div className="review-filters" role="group" aria-label="Статус черновиков">
        <button type="button" className="review-filter" aria-pressed={activeFilter === 'pending'}
          onClick={() => setDraftFilter('pending')}>Ожидают проверки <span>{pendingDrafts.length}</span></button>
        <button type="button" className="review-filter" aria-pressed={activeFilter === 'completed'}
          onClick={() => setDraftFilter('completed')}>Завершённые <span>{completedDrafts.length}</span></button>
      </div>
      {visibleDrafts.length ? <ul className="list-panel review-drafts" aria-label={activeFilter === 'pending' ? 'Ожидают проверки' : 'Завершённые'}>
        {visibleDrafts.map((row) => renderDraftRow(row,showDraft))}
      </ul> : <Empty>{activeFilter === 'pending'
        ? reviewWork ? 'Черновик появится здесь, когда будет готов к проверке.' : 'Сейчас проверять нечего.'
        : 'Завершённых черновиков пока нет.'}</Empty>}
    </>}
    {openedStatus && !busy && <div className={`notice ${openedStatus.tone}`} role="status">
      <div>
        <div>{openedStatus.text}</div>
        {openedReview?.statusDetails?.map((detail) => <div key={detail}>{detail}</div>)}
      </div>
    </div>}
    {openedMaterial && <MaterialReview key={openedMaterial.id} draft={openedMaterial} service={service} refresh={refreshDrafts}/>}
    {openedReview && openedPlan && draftOwner && <ProgramReviewCard key={openedReview.requestId}
      reviewId={openedReview.requestId}
      kind={actions[openedReview.action].kind} plan={openedPlan} base={reviewBase}
      route={openedReview.photosOnly ? undefined : openedReview.route}
      catalogEnabled={view === 'review' && service.connected}
      placementRequired={!openedReview.status && actions[openedReview.action].create
        && missingCreationFields(openedReview.plan.fields,actions[openedReview.action].kind).length > 0}
      onEdit={!openedReview.photosOnly && !openedReview.status && !busy ? (field,value) => updateReview(draftOwner,openedReview.requestId,(version) => {
        const fields = version.plan.fields;
        const updated = field === 'keywords' ? {...fields,seo:{...version.target?.entity.seo,...fields.seo,keywords:value}}
          : {...fields,[field]:value};
        return {...version,plan:{...version.plan,fields:updated}};
      }) : undefined}
      targetId={openedReview.target?.id}
      attached={openedReview.plan.photos ?? pictures(openedReview.target?.entity ?? {})} photos={openedReview.photos} selected={openedReview.selected}
      searched={openedReview.searched} searching={openedReview.check?.status === 'running'}
      photoStops={openedReview.check?.queries}
      enhancingPhotoId={enhancingPhoto?.requestId === openedReview.requestId ? enhancingPhoto.id : undefined}
      photoNotice={openedReview.check?.status === 'running' ? undefined : openedReview.check?.note}
      disablePhotoChanges={busy || !!openedReview.status || openedReview.check?.status === 'running'}
      onRepeat={!openedReview.status && openedReview.check?.status !== 'running' ? (stop) => repeatPhotoSearch(draftOwner,openedReview,stop) : undefined}
      onToggleEnhancement={!openedReview.status ? (photo) => togglePhotoEnhancement(draftOwner,openedReview,photo) : undefined}
      onSelect={(id,checked) => updateReview(draftOwner,openedReview.requestId,(version) => ({...version,
        selected:checked ? [...new Set([...version.selected,id])] : version.selected.filter((photo) => photo !== id)}))}
      pendingPhotoUrls={pendingPhotoUrls}
      attachedPhotoUrls={openedReview.attachedPhotoUrls}
      onRetryPhoto={service.connected && !busy ? (url) => submit(draftOwner,openedReview,[url]) : undefined}
      actions={pendingPhotoUrls.length > 0 ? <button className="button primary"
        disabled={busy || !service.connected} onClick={() => submit(draftOwner,openedReview,pendingPhotoUrls)}>
        Повторить отправку фото ({pendingPhotoUrls.length})
      </button> : !openedReview.status && <>
        {canLimitReviewToPhotos && <label className="check"><input type="checkbox" checked={openedReview.photosOnly ?? false}
          disabled={busy} onChange={(event) => {
            const checked = event.target.checked;
            updateReview(draftOwner,openedReview.requestId,(version) => ({...version,photosOnly:checked}));
          }}/>Только фото</label>}
        <button className="button primary" disabled={busy || openedReview.check?.status === 'running' || !service.connected
          || (openedReview.photosOnly && !hasPhotoEdits)
          || (actions[openedReview.action].create && missingCreationFields(openedReview.plan.fields,actions[openedReview.action].kind).length > 0)
          || !service.writes.includes(actions[openedReview.action].create ? 'program.create' : 'program.update')}
          onClick={() => submit(draftOwner,openedReview)}>{openedReview.photosOnly ? 'Отправить только фото' : 'Подтвердить и отправить в админку'}</button>
        <button className="button" disabled={busy} onClick={() => updateReview(draftOwner,openedReview.requestId,(version) => ({...version,status:'dismissed'}))}>Отклонить</button>
      </>}/>}
   </div>
  </div>;
}
