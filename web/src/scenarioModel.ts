import type { Node } from '@xyflow/react';
import { api, type Fields } from './api';

export type ConfigField = {
  key: string;
  label: string;
  type: 'select' | 'text' | 'number' | 'template' | 'draft' | 'agent' | 'map' | 'model' | 'photos' | 'cases';
  default?: unknown;
  hint?: string;
  placeholder?: string;
  rows?: number;
  options?: { value: string; label: string; when?: Record<string, string | string[]> }[];
  when?: Record<string, string | string[]>;
};

export type NodeSpec = {
  type: string;
  title: string;
  icon: string;
  summary: string;
  legacy?: boolean;
  config: ConfigField[];
};

export type StoredNode = {
  id: string;
  type: string;
  title?: string;
  config: Fields;
  position?: { x: number; y: number } | null;
};

/** Связь графа: у выхода узла «Условие» есть порт true или false. */
export type StoredEdge = { from: string; to: string; port?: string | null };
export type Limits = { steps: number; minutes: number };
export type Graph = { nodes: StoredNode[]; edges: StoredEdge[]; limits: Limits };

export async function readScenarioGraph(file: File): Promise<{graph:Graph;name?:string}> {
  if (file.size > 1024 * 1024) throw new Error('Файл графа должен быть не больше 1 МБ.');
  let data: Fields;
  try { data = JSON.parse(await file.text()); }
  catch { throw new Error('Не удалось прочитать JSON. Проверьте формат файла.'); }
  const graph = data?.graph ?? data;
  if (!Array.isArray(graph?.nodes) || !Array.isArray(graph?.edges)) {
    throw new Error('В JSON нужны массивы nodes и edges.');
  }
  await api('/scenarios/validate','POST',{graph});
  return {graph,name:typeof data.name === 'string' ? data.name.trim() : undefined};
}

export type ScenarioSummary = {
  id: string;
  name: string;
  schedule?: string | null;
  enabled: boolean;
  revision: number;
  updated: string;
  nodes: number;
  /** Ближайший запуск по расписанию (ISO, UTC). Пусто, если автозапуск выключен. */
  nextRun?: string | null;
  lastRun?: { status: string; started?: string | null; error?: string | null } | null;
};

export type Scenario = Omit<ScenarioSummary, 'nodes'> & { graph: Graph };

export type RunFile = { name: string; runId?: string; format?: string; size?: number };

export type RunApproval = {
  nodeId: string;
  seq?: number | null;
  message: string;
  created: string;
  decided?: string | null;
  decision?: string | null;
};

export type RunStep = {
  nodeId: string;
  seq: number;
  status: string;
  error?: string | null;
  started: string;
  finished?: string | null;
  output?: {
    port?: string | null;
    text?: string;
    meta?: Fields;
    photos?: number;
    files?: RunFile[];
    log?: string[];
  } | null;
};

export type RunSummary = {
  id: string;
  scenarioId: string;
  scenarioRevision: number;
  trigger: string;
  status: string;
  error?: string | null;
  started: string;
  finished?: string | null;
};

export type RunDetail = RunSummary & {
  cursor?: string | null;
  text?: string | null;
  dry?: boolean;
  files?: RunFile[];
  approvals?: RunApproval[];
  steps: RunStep[];
};

export type Diagnostic = {
  nodeId?: string;
  severity: 'error' | 'warning';
  message: string;
};

export type ScenarioTemplate = {
  id: string;
  name: string;
  description: string;
  graph: Graph;
};

export type ScenarioNodeData = {
  kind: string;
  title: string;
  summary: string;
  icon: string;
  config: Fields;
  status?: string;
  openPorts?: (string | null)[];
  issue?: 'error' | 'warning';
  issueText?: string;
};

export type ScenarioFlowNode = Node<ScenarioNodeData, 'scenario'>;

export const defaultLimits: Limits = { steps: 40, minutes: 30 };
export const MAX_LIMIT_STEPS = 1000;
export const MAX_LIMIT_MINUTES = 10080;

/** Переменные, которые «Устаревшие условия» кладут в конверт текущей программы. */
export const AUDIT_VARS = ['auditStatus', 'auditCount', 'auditReason', 'auditEnd', 'auditQuote', 'auditUrl', 'auditError'];

export function specOf(specs: NodeSpec[], kind: string) {
  return specs.find((spec) => spec.type === kind);
}

export function defaultConfig(spec: NodeSpec): Fields {
  const config: Fields = {};
  for (const field of spec.config) {
    if (field.default !== undefined) config[field.key] = field.default;
  }
  return config;
}

export function toFlow(graph: Graph, specs: NodeSpec[]): ScenarioFlowNode[] {
  return (graph.nodes ?? []).map((node, index) => {
    const spec = specOf(specs, node.type);
    const savedTitle = node.type === 'program_each' && node.title?.trim() === 'Программы по названиям'
      ? undefined
      : node.title;
    return {
      id: node.id,
      type: 'scenario' as const,
      position: node.position ?? { x: 30, y: 40 + index * 130 },
      data: {
        kind: node.type,
        title: spec?.legacy ? spec?.title ?? 'Устаревший шаг' : savedTitle || spec?.title || node.type,
        summary: spec ? configSummary(spec, node.config ?? {}) : '',
        icon: spec?.icon ?? 'inbox',
        config: node.type === 'program_each' ? {selection:'names',...node.config} : node.config ?? {},
      },
    };
  });
}

/** Именованный выход ноды: ветка условия или развилки. */
export type NodePort = { id: string; label: string };

/** Сколько веток может быть у «Развилки» (плюс «иначе»). */
export const MAX_CASES = 6;

export function switchCases(config: Fields): string[] {
  return (Array.isArray(config.cases) ? config.cases : [])
    .map((item) => String(item ?? '').trim()).filter(Boolean).slice(0, MAX_CASES);
}

/**
 * Выходы ноды. null — один обычный выход без имени, пустой список — выходов нет
 * («Завершить»). Порядок совпадает с порядком веток на сервере.
 */
export function nodePorts(kind: string, config: Fields): NodePort[] | null {
  if (kind === 'program_each' && config.onError === 'branch') {
    return [{ id:'program', label:'программа' }, { id:'error', label:'ошибка' }];
  }
  if (kind === 'condition') return [{ id:'true', label:'да' }, { id:'false', label:'нет' }];
  if (kind === 'switch') {
    return [...switchCases(config).map((label, index) => ({ id:'case' + (index + 1), label })), { id:'default', label:'иначе' }];
  }
  if (kind === 'stop') return [];
  return null;
}

/** Ранг ветки для обхода: да/программа, нет/ошибка, варианты по порядку, «иначе» последней. */
function portRank(port?: string | null) {
  if (!port || port === 'true' || port === 'program') return 0;
  if (port === 'false' || port === 'error') return 1;
  if (port === 'default') return 99;
  const index = /^case(\d+)$/.exec(port);
  return index ? Number(index[1]) : 50;
}

export function portLabel(port?: string | null) {
  if (!port) return '';
  if (port === 'true') return 'да';
  if (port === 'false') return 'нет';
  if (port === 'program') return 'программа';
  if (port === 'error') return 'ошибка';
  if (port === 'default') return 'иначе';
  return port;
}

/** Автовыравнивание графа слева направо без наложения веток. */
export function layoutGraph(nodes: ScenarioFlowNode[], edges: FlowEdge[]): ScenarioFlowNode[] {
  if (!nodes.length) return nodes;
  const byId = new Map(nodes.map((node) => [node.id, node]));
  const incoming = new Set(edges.map((edge) => edge.target));
  const children = new Map<string, FlowEdge[]>();
  for (const edge of edges) {
    const list = children.get(edge.source) ?? [];
    list.push(edge);
    children.set(edge.source, list);
  }
  for (const list of children.values()) {
    list.sort((left, right) => portRank(left.sourceHandle) - portRank(right.sourceHandle));
  }
  const roots = nodes.filter((node) => !incoming.has(node.id));
  const starts = roots.length ? roots : [nodes[0]];
  const placed = new Map<string, { x: number; y: number }>();
  const visiting = new Set<string>();
  const stepX = 280;
  const stepY = 135;
  let nextRow = 0;

  function place(id: string, depth: number): number {
    if (placed.has(id)) return placed.get(id)!.y;
    if (visiting.has(id)) return 85 + nextRow * stepY;
    visiting.add(id);
    const exits = (children.get(id) ?? []).filter((edge) => byId.has(edge.target) && !visiting.has(edge.target));
    let y: number;
    if (!exits.length) {
      y = 85 + nextRow * stepY;
      nextRow += 1;
    } else {
      const ys = exits.map((edge) => place(edge.target, depth + 1));
      y = Math.round((Math.min(...ys) + Math.max(...ys)) / 2);
    }
    visiting.delete(id);
    placed.set(id, { x: 45 + depth * stepX, y });
    return y;
  }

  for (const root of starts) {
    place(root.id, 0);
  }
  for (const node of nodes) {
    if (!placed.has(node.id)) place(node.id, 0);
  }
  return nodes.map((node) => ({ ...node, position: placed.get(node.id) ?? node.position }));
}

function splitCsvLine(line: string, delimiter: string): string[] {
  const cells: string[] = [];
  let current = '';
  let quoted = false;
  for (let i = 0; i < line.length; i++) {
    const ch = line[i];
    if (quoted) {
      if (ch === '"' && line[i + 1] === '"') { current += '"'; i++; }
      else if (ch === '"') quoted = false;
      else current += ch;
    } else if (ch === '"') {
      quoted = true;
    } else if (ch === delimiter) {
      cells.push(current.trim());
      current = '';
    } else {
      current += ch;
    }
  }
  cells.push(current.trim());
  return cells;
}

function normalizeProgramKind(raw: string): 'excursion' | 'tour' | null {
  const text = raw.trim().toLowerCase();
  if (text === 'excursion' || text.startsWith('экскурс')) return 'excursion';
  if (text === 'tour' || text.startsWith('тур')) return 'tour';
  return null;
}

function parseIdList(raw: string): number[] {
  return [...raw.matchAll(/\d+/g)]
    .map((match) => Number(match[0]))
    .filter((id) => Number.isSafeInteger(id) && id > 0);
}

/** Разбирает CSV со списком программ (kind, id, photoIds/photoId) в JSON для program_each. */
export function parseProgramIdsCsv(text: string): { kind: 'excursion' | 'tour'; id: number; photoIds?: number[] }[] {
  const lines = text.replace(/^\uFEFF/, '').split(/\r?\n/).map((line) => line.trim()).filter(Boolean);
  if (!lines.length) throw new Error('Файл CSV пуст.');
  const delimiter = lines[0].includes(';') && !lines[0].includes(',') ? ';' : ',';
  const rows = lines.map((line) => splitCsvLine(line, delimiter));
  const first = rows[0].map((cell) => cell.toLowerCase());
  const hasHeader = first.some((cell) =>
    ['kind', 'type', 'тип', 'id', 'programid', 'program_id', 'photoid', 'photoids', 'photo_id', 'фото'].some((key) => cell.includes(key)),
  );
  let kindCol = 0;
  let idCol = 1;
  let photoCol = 2;
  if (hasHeader) {
    const find = (names: string[]) => first.findIndex((cell) => names.some((name) => cell === name || cell.includes(name)));
    const foundKind = find(['kind', 'type', 'тип']);
    const foundId = find(['programid', 'program_id', 'id']);
    const foundPhoto = find(['photoids', 'photoid', 'photo_id', 'фото']);
    if (foundKind >= 0) kindCol = foundKind;
    if (foundId >= 0) idCol = foundId;
    photoCol = foundPhoto;
  }
  const grouped = new Map<string, { kind: 'excursion' | 'tour'; id: number; photos: Set<number> }>();
  for (const row of hasHeader ? rows.slice(1) : rows) {
    const kind = normalizeProgramKind(row[kindCol] ?? '');
    const id = Number((row[idCol] ?? '').trim());
    if (!kind || !Number.isSafeInteger(id) || id <= 0) continue;
    const key = kind + ':' + id;
    let entry = grouped.get(key);
    if (!entry) {
      entry = { kind, id, photos: new Set<number>() };
      grouped.set(key, entry);
    }
    if (photoCol >= 0 && row[photoCol]) {
      for (const photoId of parseIdList(row[photoCol])) entry.photos.add(photoId);
    }
  }
  if (!grouped.size) {
    throw new Error('Не найдено строк с типом (excursion/tour или Экскурсия/Тур) и числовым ID.');
  }
  return [...grouped.values()].map(({ kind, id, photos }) => (
    photos.size ? { kind, id, photoIds: [...photos] } : { kind, id }
  ));
}

export type FlowEdge = {
  id: string;
  source: string;
  target: string;
  sourceHandle?: string | null;
};

export function edgeKey(source: string, target: string, port?: string | null) {
  return source + (port ? ':' + port : '') + '->' + target;
}

export function edgesFromGraph(graph: Graph): FlowEdge[] {
  return (graph.edges ?? []).map((edge) => ({
    id: edgeKey(edge.from, edge.to, edge.port),
    source: edge.from,
    target: edge.to,
    sourceHandle: edge.port ?? null,
  }));
}

export function toGraph(nodes: ScenarioFlowNode[], edges: FlowEdge[], limits: Limits): Graph {
  return {
    nodes: nodes.map((node) => ({
      id: node.id,
      type: node.data.kind,
      title: node.data.title,
      config: node.data.config,
      position: { x: Math.round(node.position.x), y: Math.round(node.position.y) },
    })),
    edges: edges.map((edge) => ({
      from: edge.source,
      to: edge.target,
      ...(edge.sourceHandle ? { port: edge.sourceHandle } : {}),
    })),
    limits,
  };
}

/** Порядок шагов: обход от узла без входящих, ветки в порядке выходов ноды. */
export function chainOrder(nodes: { id: string }[], edges: FlowEdge[], startId?: string): string[] {
  if (!nodes.length) return [];
  const incoming = new Set(edges.map((edge) => edge.target));
  const start = nodes.find((node) => !incoming.has(node.id)) ?? nodes[0];
  const order: string[] = [];
  const seen = new Set<string>();
  const stack: string[] = [startId ?? start.id];
  while (stack.length) {
    const current = stack.pop()!;
    if (seen.has(current) || !nodes.some((node) => node.id === current)) continue;
    seen.add(current);
    order.push(current);
    const exits = edges
      .filter((edge) => edge.source === current)
      .sort((left, right) => portRank(left.sourceHandle) - portRank(right.sourceHandle));
    for (const exit of [...exits].reverse()) stack.push(exit.target);
  }
  return order;
}

/** Одна строка про настройки узла — чтобы карточка на холсте что-то говорила. */
function clip(value: string, size = 34) {
  const text = value.replace(/\s+/g, ' ').trim();
  return text.length > size ? text.slice(0, size) + '…' : text;
}

function optionLabel(spec: NodeSpec, key: string, value: unknown) {
  const field = spec.config.find((item) => item.key === key);
  const raw = String(value ?? field?.default ?? '');
  return field?.options?.find((option) => option.value === raw)?.label ?? raw;
}

export function configSummary(spec: NodeSpec, config: Fields): string {
  // У логических нод своя короткая сводка: так карточка читается без открытия настроек.
  if (spec.type === 'switch') {
    const cases = switchCases(config);
    return cases.length ? clip(String(config.value ?? ''), 22) + ' → ' + clip(cases.join(' · '), 40) : spec.summary;
  }
  if (spec.type === 'transform') {
    const operation = optionLabel(spec, 'operation', config.operation);
    return config.target === 'var' ? operation + ' → vars.' + String(config.variable ?? 'result') : operation;
  }
  if (spec.type === 'variables') {
    const names = Object.keys(config.values && typeof config.values === 'object' ? config.values : {});
    return names.length ? clip(names.map((name) => 'vars.' + name).join(', '), 44) : spec.summary;
  }
  if (spec.type === 'stop') {
    const action = optionLabel(spec, 'action', config.action);
    return config.message ? action + ' · ' + clip(String(config.message), 30) : action;
  }
  const parts: string[] = [];
  for (const field of spec.config) {
    if (!['select', 'text', 'template', 'agent'].includes(field.type)) continue;
    const raw = config?.[field.key];
    if (raw === undefined || raw === null || String(raw).trim() === '') continue;
    const option = field.options?.find((item) => item.value === String(raw));
    const value = option ? option.label : String(raw).replace(/\s+/g, ' ').trim();
    parts.push(value.length > 34 ? value.slice(0, 34) + '…' : value);
    if (parts.length === 2) break;
  }
  return parts.length ? parts.join(' · ') : spec.summary;
}

const FORMS: [number, string, string, string] = [11, 'шаг', 'шага', 'шагов'];

export function plural(count: number, forms: [number, string, string, string]) {
  const [one, few, many] = [forms[1], forms[2], forms[3]];
  const mod10 = count % 10;
  const mod100 = count % 100;
  if (mod10 === 1 && mod100 !== 11) return one;
  if (mod10 >= 2 && mod10 <= 4 && (mod100 < 12 || mod100 > 14)) return few;
  return many;
}

export function stepsLabel(count: number) {
  return count + ' ' + plural(count, FORMS);
}

const RUN_LABELS: Record<string, string> = {
  queued: 'В очереди',
  running: 'Идёт',
  waiting: 'Ждёт решения',
  done: 'Готово',
  error: 'Ошибка',
  cancelled: 'Остановлен',
};

export function runLabel(status: string) {
  return RUN_LABELS[status] ?? status;
}

const STEP_LABELS: Record<string, string> = {
  pending: 'ждёт очереди',
  running: 'идёт',
  waiting: 'ждёт решения',
  done: 'готово',
  error: 'ошибка',
  skipped: 'пропущен',
};

export function stepLabel(status: string) {
  return STEP_LABELS[status] ?? status;
}

const TRIGGER_LABELS: Record<string, string> = {
  manual: 'запуск вручную',
  schedule: 'по расписанию',
  retry: 'повтор с шага',
};

export function triggerLabel(trigger: string) {
  return TRIGGER_LABELS[trigger] ?? trigger;
}

export function fileSize(size?: number) {
  if (!size) return '';
  if (size < 1024) return size + ' Б';
  if (size < 1024 * 1024) return Math.round(size / 1024) + ' КБ';
  return (size / (1024 * 1024)).toFixed(1) + ' МБ';
}

export function isRunActive(status: string) {
  return ['queued', 'running', 'waiting'].includes(status);
}

/** «пн 09:00» — так расписание читается в списке сценариев. */
export function nextRunLabel(iso?: string | null) {
  if (!iso) return '';
  const moment = new Date(iso);
  if (Number.isNaN(moment.getTime())) return '';
  return moment.toLocaleString('ru-RU', { weekday: 'short', hour: '2-digit', minute: '2-digit' });
}
