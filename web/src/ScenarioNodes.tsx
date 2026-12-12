import { createContext, useContext } from 'react';
import { BaseEdge, EdgeLabelRenderer, Handle, Position, getSmoothStepPath, type EdgeProps, type NodeProps } from '@xyflow/react';
import {
  Bot,
  Braces,
  Camera,
  Download,
  FileText,
  Flag,
  Inbox,
  Plus,
  Route,
  ShieldCheck,
  Split,
  Variable,
  WandSparkles,
  type LucideIcon,
} from 'lucide-react';
import { nodePorts, type NodeSpec, type ScenarioFlowNode } from './scenarioModel';

export type NodeSlot = { source: string; port: string | null; edgeId?: string };
export const ScenarioCanvasActions = createContext<{
  add: (slot: NodeSlot) => void;
  edit: (id: string) => void;
} | null>(null);

export function ScenarioEdge(props: EdgeProps) {
  const actions = useContext(ScenarioCanvasActions);
  const [path, x, y] = getSmoothStepPath(props);
  return <>
    <BaseEdge id={props.id} path={path} markerEnd={props.markerEnd} />
    <EdgeLabelRenderer>
        <button type="button" className="flow-add flow-edge-add nodrag nopan" style={{ left:x, top:y }} aria-label="Вставить ноду между шагами" title="Вставить ноду"
          onClick={() => actions?.add({ source:props.source, port:props.sourceHandleId ?? null, edgeId:props.id })}>
          <Plus size={14} />
        </button>
    </EdgeLabelRenderer>
  </>;
}

const icons: Record<string, LucideIcon> = {
  inbox: Inbox,
  braces: Braces,
  bot: Bot,
  split: Split,
  camera: Camera,
  shield: ShieldCheck,
  download: Download,
  file: FileText,
  variable: Variable,
  route: Route,
  wand: WandSparkles,
  flag: Flag,
};

export function iconFor(name: string): LucideIcon {
  return icons[name] ?? Inbox;
}

const statusLabels: Record<string, string> = {
  running: 'идёт',
  waiting: 'ждёт',
  done: 'готово',
  error: 'ошибка',
  skipped: 'пропущен',
};

/** Группа ноды на холсте и в палитре: цвет иконки подсказывает, что делает шаг. */
const groups: Record<string, string> = {
  source: 'cms', program_each: 'cms', program_data: 'cms', program_write: 'cms',
  template: 'text', variables: 'text', transform: 'text', agent: 'text', photo: 'text',
  condition: 'logic', switch: 'logic', approval: 'logic', stop: 'logic',
  export: 'result', draft: 'result',
};

export function ScenarioNodeCard({ data, selected, id }: NodeProps<ScenarioFlowNode>) {
  const actions = useContext(ScenarioCanvasActions);
  const Icon = iconFor(data.icon);
  const status = data.status && statusLabels[data.status];
  const ports = nodePorts(data.kind, data.config);
  const open = new Set(data.openPorts ?? []);
  const addLabel = (port: string | null, label?: string) =>
    'Добавить ноду после «' + data.title + '»' + (port ? ' · ветка «' + label + '»' : '');
  return (
    <div className={'flow-node group-' + (groups[data.kind] ?? 'text') + (selected ? ' selected' : '') + (data.status ? ' ' + data.status : '') + (data.issue ? ' issue-' + data.issue : '') + (ports?.length ? ' has-ports' : '')}>
      <Handle type="target" position={Position.Left} />
      <button type="button" className="flow-node-head" onClick={(event) => { event.stopPropagation(); actions?.edit(id); }}
        aria-label={'Редактировать ноду «' + data.title + '»'} title={data.issueText || data.summary}>
        <span className="flow-node-icon"><Icon size={15} /></span>
        <span className="flow-node-text">
          <strong>{data.title}</strong>
          {data.summary && <small>{data.summary}</small>}
        </span>
        {data.issue && !status && <span className={'flow-node-dot issue-' + data.issue} role="status" aria-label={data.issueText || (data.issue === 'error' ? 'ошибка' : 'предупреждение')} title={data.issueText} />}
        {status && <span className={'flow-node-dot ' + data.status} role="status" aria-label={status} title={status} />}
      </button>
      {ports === null ? <>
        <Handle type="source" position={Position.Right} />
        {open.has(null) && <button type="button" className="flow-add flow-output-add nodrag nopan" aria-label={addLabel(null)}
          onClick={(event) => { event.stopPropagation(); actions?.add({ source:id, port:null }); }}>
          <Plus size={14} />
        </button>}
      </> : !!ports.length && <div className="flow-node-ports">
        {ports.map((port) => <div key={port.id} className={'flow-node-port port-' + port.id}>
          <span title={port.label}>{port.label}</span>
          <Handle id={port.id} type="source" position={Position.Right} />
          {open.has(port.id) && <button type="button" className="flow-add flow-output-add nodrag nopan" aria-label={addLabel(port.id, port.label)}
            onClick={(event) => { event.stopPropagation(); actions?.add({ source:id, port:port.id }); }}>
            <Plus size={14} />
          </button>}
        </div>)}
      </div>}
    </div>
  );
}

const pickerGroups: [string, string][] = [
  ['cms', 'Админка'],
  ['text', 'Текст и агент'],
  ['logic', 'Логика'],
  ['result', 'Результат'],
];

export function NodePicker({ specs, add }: { specs: NodeSpec[]; add: (spec: NodeSpec) => void }) {
  return (
    <div className="stack">
      {pickerGroups.map(([group, title]) => {
        const items = specs.filter((spec) => (groups[spec.type] ?? 'text') === group);
        if (!items.length) return null;
        return <section key={group} className="palette-group">
          <h3>{title}</h3>
          <div className="palette-items">
            {items.map((spec) => {
              const Icon = iconFor(spec.icon);
              return (
                <button key={spec.type} type="button" className={'palette-item group-' + group} onClick={() => add(spec)}>
                  <span className="palette-icon"><Icon size={17} /></span>
                  <span>
                    <strong>{spec.title}</strong>
                    <small>{spec.summary}</small>
                  </span>
                </button>
              );
            })}
          </div>
        </section>;
      })}
      {!specs.length && <p className="muted">Нет доступных нод.</p>}
    </div>
  );
}
