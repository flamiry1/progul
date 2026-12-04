import { createContext, useContext } from 'react';
import { BaseEdge, EdgeLabelRenderer, Handle, Position, getSmoothStepPath, type EdgeProps, type NodeProps } from '@xyflow/react';
import {
  Bot,
  Braces,
  Camera,
  Download,
  FileText,
  Inbox,
  Plus,
  ShieldCheck,
  Split,
  Variable,
  type LucideIcon,
} from 'lucide-react';
import type { NodeSpec, ScenarioFlowNode } from './scenarioModel';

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

export function ScenarioNodeCard({ data, selected, id }: NodeProps<ScenarioFlowNode>) {
  const actions = useContext(ScenarioCanvasActions);
  const Icon = iconFor(data.icon);
  const status = data.status && statusLabels[data.status];
  const branch = data.kind === 'condition';
  return (
    <div className={`flow-node${selected ? ' selected' : ''}${data.status ? ' ' + data.status : ''}${branch ? ' branch' : ''}`}>
      <Handle type="target" position={Position.Left} />
      <button type="button" className="flow-node-head" onClick={(event) => { event.stopPropagation(); actions?.edit(id); }}
        aria-label={'Редактировать ноду «' + data.title + '»'}>
        <span className="flow-node-icon"><Icon size={15} /></span>
        <strong title={data.title}>{data.title}</strong>
      </button>
      <p>{data.summary}</p>
      {status && <span className={'flow-node-status ' + data.status}>{status}</span>}
      {branch ? (
        <>
          <Handle id="true" type="source" position={Position.Right} className="branch-true" />
          <Handle id="false" type="source" position={Position.Right} className="branch-false" />
          <span className="flow-node-port true">да</span>
          <span className="flow-node-port false">нет</span>
        </>
      ) : (
        <Handle type="source" position={Position.Right} />
      )}
      {data.openPorts?.map((port) => (
        <button type="button" key={port ?? 'default'} className={'flow-add flow-output-add nodrag nopan' + (port ? ' branch-' + port : '')}
          aria-label={'Добавить ноду после «' + data.title + '»' + (port ? ' · ветка «' + (port === 'true' ? 'да' : 'нет') + '»' : '')}
          onClick={(event) => { event.stopPropagation(); actions?.add({ source:id, port }); }}>
          <Plus size={15} />
        </button>
      ))}
    </div>
  );
}

export function NodePicker({ specs, add }: { specs: NodeSpec[]; add: (spec: NodeSpec) => void }) {
  return (
    <div className="stack">
      <div className="palette-items">
        {specs.map((spec) => {
          const Icon = iconFor(spec.icon);
          return (
            <button
              key={spec.type}
              type="button"
              className="palette-item"
              onClick={() => add(spec)}
            >
              <span className="palette-icon"><Icon size={17} /></span>
              <span>
                <strong>{spec.title}</strong>
                <small>{spec.summary}</small>
              </span>
            </button>
          );
        })}
      </div>
      {!specs.length && <p className="muted">Нет доступных нод.</p>}
    </div>
  );
}
