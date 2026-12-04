import { api, type Fields, type ProgramKind, type Service } from './api';
import { cmsPhotoId, type Picture } from './PhotoEditor';

export const programFields = {
  name: 'Название', shortDescription: 'Краткое описание', description: 'Описание',
  productCard: 'Карточка продукта', priceFrom: 'Цена от, ₽', age: 'Возраст',
  pageId: 'Страница категории', pagesAdditionalId: 'Дополнительные страницы',
  excursionTypeId: 'Тип экскурсии', isActive: 'Опубликована', isArchive: 'В архиве',
  tagsId: 'Теги', faqsId: 'Частые вопросы', seo: 'SEO', comment: 'Комментарий', duration: 'Длительность', programByDays: 'Программа по дням',
};
const sectionFields = ['name', 'sort', 'isActive', 'duration', 'description', 'extraPay', 'addressStartId', 'addressEndId', 'guideId'];
const metadataFields = ['title', 'alt', 'source', 'sourcePublic', 'uploader'];
const seoFields = ['title', 'h1', 'description', 'keywords', 'titleBreadcrumbs'];
const listFields = ['age', 'pagesAdditionalId', 'tagsId', 'faqsId'];
const ids = ['pageId', 'excursionTypeId', 'addressStartId', 'addressEndId', 'guideId'];
// Текстовые поля: агент иногда отдаёт число или флаг вместо строки — приводим к строке.
const textKeys = ['name', 'shortDescription', 'description', 'productCard', 'comment', 'duration', 'extraPay'];

export const programAgentFormat = [
  'Верни только JSON вида {"fields":{},"photoIds":[123],"sections":[{"id":456,"changes":{}}],"photoMeta":[{"id":123,"changes":{"title":"..."}}]}.',
  'Ключи необязательны. fields содержит только изменённые поля. HTML-тексты возвращай целиком. Цена priceFrom — целое число в рублях или null.',
  'photoIds — полный список ID фото админки в нужном порядке. Пропусти ключ, если список не надо менять. Чтобы прикрепить новое фото, используй только ID, явно указанный пользователем. Для отвязки исключи ID.',
  'sections меняет только существующие записи из списка. Для тура: name, sort, isActive. Для экскурсии: также duration, description, extraPay, addressStartId, addressEndId, guideId.',
  'Длительность тура — поле duration на карточке, строкой («2 дня»). У экскурсии на карточке duration нет: длительность ставь в changes маршрута из sections.',
  'photoMeta правит отдельные поля title, alt, source, sourcePublic, uploader у фото из карточки или прикрепляемых фото. Суммы тарифов, даты, загрузку новых файлов и создание маршрутов этим форматом выполнить нельзя.',
  'Используй только известные ID. Если не хватает информации, верни {"question":"уточняющий вопрос"}. При добавлении или изменении SEO указывай только нужные ключи.',
].join('\n');

type Operation = { path: string; label: string; base: Fields; changes: Fields };
export type ProgramPlan = { fields: Fields; photos?: Picture[]; operations: Operation[]; model: string | null };

function object(value: unknown): Fields {
  if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error('Прогул не смог подготовить список правок. Попробуйте ещё раз.');
  return value;
}

function allowed(value: unknown, keys: readonly string[]): Fields {
  const result = object(value);
  const unsupported = Object.keys(result).find((key) => !keys.includes(key));
  if (unsupported) throw new Error('В предложении есть правка, которую Прогул не может применить. Попросите его подготовить правки ещё раз.');
  return result;
}

function asText(key: string, value: unknown): unknown {
  if (!textKeys.includes(key)) return value;
  if (typeof value === 'number' && Number.isFinite(value)) return String(value);
  if (typeof value === 'boolean') return String(value);
  return value;
}

function positiveId(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value > 0;
}

function validValue(key: string, value: unknown, section: boolean): boolean {
  if (key === 'sort') return typeof value === 'number' && Number.isSafeInteger(value) && Math.abs(value) <= 2147483647;
  if (['isActive', 'isArchive'].includes(key)) return typeof value === 'boolean';
  if (ids.includes(key)) return positiveId(value) || (section && value === null);
  if (listFields.includes(key)) return Array.isArray(value) && value.every(positiveId);
  if (key === 'priceFrom') return value === null || value === 0 || positiveId(value);
  if (key === 'programByDays') return Array.isArray(value) && value.every((day) => typeof day === 'string');
  if (key === 'name') return typeof value === 'string' && value.length <= 240 && (section || !!value.trim());
  return typeof value === 'string';
}

function entries(value: unknown): Fields[] {
  if (value === undefined) return [];
  if (!Array.isArray(value) || value.length > 30) throw new Error('Нужен список максимум из 30 правок одного типа.');
  const rows = value.map((row) => allowed(row, ['id', 'changes']));
  if (!rows.every((row) => positiveId(row.id)) || new Set(rows.map((row) => row.id)).size !== rows.length) {
    throw new Error('В правках указаны неверные или повторяющиеся ID.');
  }
  return rows;
}

export async function prepareProgramPlan(answer: string, model: string | null, context: {
  kind: ProgramKind; id?: number; base: Fields; fields: Fields; photos: Picture[]; service: Service; allowEmpty?: boolean;
}): Promise<ProgramPlan> {
  const trimmed = answer.trim();
  const code = trimmed.match(/^```(?:json)?\s*([\s\S]*?)\s*```$/i)?.[1] ?? trimmed;
  let parsed: unknown;
  try { parsed = JSON.parse(code); } catch { throw new Error('Прогул не смог подготовить правки. Попробуйте ещё раз.'); }
  const plan = allowed(parsed, ['fields', 'photoIds', 'sections', 'photoMeta', 'question']);
  if (typeof plan.question === 'string') throw new Error(plan.question);
  const { kind, id, base, fields, photos, service } = context;
  const initial = allowed(plan.fields ?? {}, Object.keys(programFields));
  // Длительность экскурсии живёт в маршруте, а не в карточке: запомним и приложим к маршруту.
  let routeDuration = '';
  const next = Object.fromEntries(Object.entries(initial).flatMap(([key, value]) => {
    if (key === 'seo') {
      const edits = allowed(value, seoFields);
      if (!Object.values(edits).every((entry) => typeof entry === 'string')) throw new Error('Неверные значения SEO.');
      return [[key, { ...fields.seo, ...edits }]];
    }
    const text = asText(key, value);
    if (key === 'duration' && kind !== 'tour') {
      if (typeof text === 'string' && text.trim()) routeDuration = text.trim();
      return [];
    }
    if ((kind !== 'tour' && key === 'programByDays') ||
        (kind !== 'excursion' && key === 'excursionTypeId') ||
        (key === 'faqsId' && (kind !== 'excursion' || id !== undefined)) ||
        !validValue(key, text, false)) {
      throw new Error('Неверное значение поля: ' + key);
    }
    return [[key, text]];
  }));
  const cache = new Map(photos.map((photo) => [cmsPhotoId(photo.id), photo]));
  const readPhoto = (photoId: number) => api<Picture>('/cms/photos/' + photoId);
  let resultPhotos: Picture[] | undefined;
  if (plan.photoIds !== undefined) {
    const photoIds: unknown = plan.photoIds;
    if (!Array.isArray(photoIds) || photoIds.length > 150 || !photoIds.every(positiveId) || new Set(photoIds).size !== photoIds.length) {
      throw new Error('Нужен список уникальных ID фотографий админки.');
    }
    resultPhotos = await Promise.all(photoIds.map(async (photoId) => cache.get(photoId)
      ?? { ...await readPhoto(photoId), isShowOnPage:true }));
    resultPhotos.push(...photos.filter((photo) => !cmsPhotoId(photo.id)));
  }
  const operations: Operation[] = [];
  const relatedIds = base[kind === 'tour' ? 'schedulesId' : 'routesId'];
  for (const row of entries(plan.sections)) {
    if (!id || !Array.isArray(relatedIds) || !relatedIds.some((item) => String(item) === String(row.id))) {
      throw new Error('Запись №' + row.id + ' не относится к этой программе.');
    }
    if (!service.connected || !service.writes.includes('program.update')) throw new Error('Включи запись программы в админке.');
    const path = `/cms/programs/${kind}/${id}/sections/${row.id}`;
    const changes = allowed(row.changes, kind === 'tour' ? sectionFields.slice(0, 3) : sectionFields);
    if (!Object.keys(changes).length || !Object.entries(changes).every(([key, value]) => validValue(key, value, kind === 'excursion'))) {
      throw new Error('Неверные поля записи №' + row.id);
    }
    operations.push({ path, label: (kind === 'tour' ? 'Расписание №' : 'Маршрут №') + row.id, base: await api<Fields>(path), changes });
  }
  // Длительность экскурсии пишем в маршрут: если он один — в существующую правку или новой записью.
  if (routeDuration && kind === 'excursion' && Array.isArray(relatedIds) && relatedIds.length === 1) {
    const routeId = Number(relatedIds[0]);
    const path = `/cms/programs/${kind}/${id}/sections/${routeId}`;
    const existing = operations.find((operation) => operation.path === path);
    if (existing) existing.changes = { ...existing.changes, duration: routeDuration };
    else if (id && Number.isSafeInteger(routeId) && routeId > 0 && service.connected && service.writes.includes('program.update')) {
      operations.push({ path, label: 'Маршрут №' + routeId, base: await api<Fields>(path), changes: { duration: routeDuration } });
    }
  }
  for (const row of entries(plan.photoMeta)) {
    if (!(resultPhotos ?? photos).some((photo) => cmsPhotoId(photo.id) === row.id)) throw new Error('Фото №' + row.id + ' не прикреплено к программе.');
    if (!service.connected || !service.writes.includes('photo.update')) throw new Error('Включи запись метаданных фото в админке.');
    const changes = allowed(row.changes, metadataFields);
    if (!Object.keys(changes).length || !Object.values(changes).every((value) => typeof value === 'string')) throw new Error('Неверные метаданные фото №' + row.id);
    const photo = await readPhoto(row.id);
    const preserved = Object.fromEntries(Object.entries(photo.meta ?? {}).filter(([key, value]) => metadataFields.includes(key) && typeof value === 'string'));
    operations.push({ path:'/cms/photos/' + row.id, label:'Метаданные фото №' + row.id, base:photo, changes:{meta:{...preserved,...changes}} });
  }
  if (!context.allowEmpty && !Object.keys(next).length && !resultPhotos && !operations.length) throw new Error('Прогул не предложил изменений. Уточните, что нужно изменить.');
  return { fields:next, photos:resultPhotos, operations, model };
}
