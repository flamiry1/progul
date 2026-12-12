export type Fields = Record<string, any>;
export type ProgramKind = 'excursion' | 'tour';
export type MaterialKind = 'article' | 'dzen' | 'photos';
export type Kind = ProgramKind | MaterialKind;
export type Draft = { id: string; kind: Kind; title: string; body: Fields; revision: number; updated: string };
export type DraftInput = Pick<Draft, 'kind' | 'title' | 'body'>;
export type Service = { connected: boolean; writes: string[]; upload: boolean };
export type TokenSource = 'env' | 'stored' | 'none';
export type AgentSelection = { agent:string; model:string | null };
export type Agent = {
  id: string; name: string; available: boolean; preferred?: string | null; onMac?: boolean;
  api?: boolean; configured?: boolean; baseUrl?: string; models?: string[]; tokenSource?: TokenSource;
};
export type ProviderSettings = { baseUrl: string; model: string; models: string[]; filter: string; tokenSource: TokenSource; configured: boolean };
export type ProviderInput = { baseUrl?: string; model?: string; token?: string; models?: string[]; filter?: string; clearToken?: boolean };

export function agentName(agent: Agent) {
  return agent.api || agent.id === 'api' ? 'API' : agent.name;
}

export function agentLoginCommand(agent: Agent | undefined) {
  // Провайдеру по API-токену вход в аккаунт не нужен.
  return agent && !agent.api && !agent.onMac && agent.available
    ? 'docker compose exec progulki progulki-agent-login ' + agent.id : '';
}

export function providerSettings() {
  return api<ProviderSettings>('/agents/api/settings');
}

export function saveProviderSettings(input: ProviderInput) {
  return api<ProviderSettings>('/agents/api/settings', 'PUT', input);
}

export function providerModels() {
  return api<{ models: string[] }>('/agents/api/models');
}

export const labels: Record<Kind, string> = {
  excursion: 'Экскурсия', tour: 'Тур', article: 'Статья для сайта', dzen: 'Статья для Дзена', photos: 'Подбор фото',
};

export async function api<T>(path: string, method = 'GET', data?: unknown): Promise<T> {
  const headers: HeadersInit = { 'X-Progulki-Request': '1' };
  let body: BodyInit | undefined;
  if (data instanceof FormData) {
    body = data;
  } else if (data !== undefined) {
    headers['Content-Type'] = 'application/json';
    body = JSON.stringify(data);
  }
  const response = await fetch('/api' + path, { method, body, headers, cache: 'no-store' }).catch((failure) => {
    if (failure instanceof TypeError) {
      throw new TypeError('Не удалось связаться с сервером. Проверьте подключение и попробуйте ещё раз.');
    }
    throw failure;
  });
  if (!response.ok) {
    const failure = await response.json().catch(() => null);
    throw Object.assign(new Error(failure?.error ?? 'Что-то пошло не так. Попробуйте ещё раз.'), {
      status: response.status,
      nodeId: failure?.nodeId,
      issues: failure?.issues,
    });
  }
  if (response.status === 204 || response.status === 202) return undefined as T;
  return response.json();
}

export function upload<T>(path: string, file: File) {
  const body = new FormData();
  body.set('file', file);
  return api<T>(path, 'POST', body);
}

export function saveDraft(input: DraftInput, previous?: Draft) {
  return previous
    ? api<Draft>('/drafts/' + previous.id, 'PUT', { ...input, revision: previous.revision })
    : api<Draft>('/drafts', 'POST', input);
}

export function safeUrl(value: unknown, cms = false): string {
  if (typeof value !== 'string' || !value) return '';
  if (/^\/(?!\/|\\)/.test(value) && !value.includes('\\')) return cms ? 'https://excurspb.ru' + value : value;
  try {
    const url = new URL(value);
    return url.protocol === 'https:' && !url.username && !url.password ? url.href : '';
  } catch { return ''; }
}

export function download(file: string, text: string, type: string) {
  const url = URL.createObjectURL(new Blob([text], { type }));
  const anchor = document.createElement('a');
  anchor.href = url;
  anchor.download = file.replace(/[\\/:*?"<>|]/g, '-');
  anchor.click();
  setTimeout(() => URL.revokeObjectURL(url), 5000);
}

export function message(error: unknown): string {
  return error instanceof Error ? error.message : 'Не удалось выполнить действие';
}

export function escapeHtml(input: string) {
  return input.replace(/[&<>"']/g, (char) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[char]!);
}

export const demo = [
  { id: 'p1', kind: 'excursion', name: 'Дом учёных', duration: '1–1,5 часа', shortDescription: 'Парадные залы дворца великого князя Владимира Александровича.', description: 'Увидим, как меняется оформление залов по пути от парадной лестницы к гостиным.' },
  { id: 'p2', kind: 'tour', name: 'Петербургские особняки', duration: '2 дня', shortDescription: 'Два дня в особняках Петербурга.', description: 'Прогулки между дворцами и экскурсии по интерьерам.', programByDays: ['Литейный проспект и дворец Шереметевых.', 'Петроградская сторона и особняк Матильды Кшесинской.'] },
  { id: 'p3', kind: 'excursion', name: 'Особняк Кшесинской', duration: '1 час', shortDescription: 'Жизнь балерины в Петербурге.', description: 'Посетим Белый зал и увидим сценические костюмы Матильды Кшесинской.' },
  { id: 'p4', kind: 'excursion', name: 'Усадьба «Кирьяново»', duration: '1,5 часа', shortDescription: 'Усадьба княгини Екатерины Дашковой.', description: 'Познакомимся с историей хозяйки и её загородного дома.' },
  { id: 'p5', kind: 'tour', name: 'Литературный Петербург', duration: '3 дня', shortDescription: 'Город поэтов, гостиных и литературных салонов.', description: 'Три прогулки по литературным адресам города.', programByDays: ['Усадьба Державина.', 'Литературные адреса на Фонтанке.', 'Прогулка по набережным.'] },
  { id: 'p6', kind: 'excursion', name: 'Особняк Румянцева', duration: '1,5 часа', shortDescription: 'История дома на Английской набережной.', description: 'Проследим, как менялся облик особняка при разных владельцах.' },
] satisfies (Fields & { id: string; kind: ProgramKind })[];
