import type { Node } from '@xyflow/react';
import { api, type Fields } from './api';

export type ConfigField = {
  key: string;
  label: string;
  type: 'select' | 'text' | 'number' | 'template' | 'draft' | 'agent' | 'map' | 'model' | 'photos';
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

export type ScenarioNodeData = {
  kind: string;
  title: string;
  summary: string;
  icon: string;
  config: Fields;
  status?: string;
  openPorts?: (string | null)[];
};

export type ScenarioFlowNode = Node<ScenarioNodeData, 'scenario'>;

export const defaultLimits: Limits = { steps: 40, minutes: 30 };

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
        title: node.type === 'source' || spec?.legacy ? spec?.title ?? 'Админка' : savedTitle || spec?.title || node.type,
        summary: spec ? configSummary(spec, node.config) : '',
        icon: spec?.icon ?? 'inbox',
        config: node.type === 'source' ? {} : node.type === 'program_each' ? {selection:'names',...node.config} : node.config ?? {},
      },
    };
  });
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

/** Порядок шагов: обход от узла без входящих, ветка «да» раньше ветки «нет». */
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
      .sort((left, right) => Number(left.sourceHandle === 'false') - Number(right.sourceHandle === 'false'));
    for (const exit of [...exits].reverse()) stack.push(exit.target);
  }
  return order;
}

/** Одна строка про настройки узла — чтобы карточка на холсте что-то говорила. */
export function configSummary(spec: NodeSpec, config: Fields): string {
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
