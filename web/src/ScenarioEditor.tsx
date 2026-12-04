import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Background,
  Controls,
  ReactFlow,
  useEdgesState,
  useNodesState,
  type Connection,
  type ReactFlowInstance,
} from '@xyflow/react';
import '@xyflow/react/dist/style.css';
import {
  ArrowLeft,
  Ban,
  CheckCircle2,
  Clock,
  Download,
  History,
  Loader2,
  Play,
  Plus,
  RotateCcw,
  Save,
  Trash2,
  Upload,
  X,
} from 'lucide-react';
import { agentName, api, labels, message, type Agent, type Draft } from './api';
import { Dropdown, Field, Modal, Notice } from './components';
import { PhotoSearch, photoCredit, type Picture } from './PhotoEditor';
import { NodePicker, ScenarioCanvasActions, ScenarioEdge, ScenarioNodeCard, type NodeSlot } from './ScenarioNodes';
import {
  chainOrder,
  configSummary,
  defaultConfig,
  defaultLimits,
  edgeKey,
  edgesFromGraph,
  fileSize,
  isRunActive,
  nextRunLabel,
  readScenarioGraph,
  specOf,
  stepsLabel,
  toFlow,
  toGraph,
  type ConfigField,
  type FlowEdge,
  type Limits,
  type NodeSpec,
  type RunDetail,
  type Scenario,
  type ScenarioFlowNode,
} from './scenarioModel';
import { watchRun } from './scenarioRun';
import { readSession, useSessionState, writeSession } from './sessionState';

const nodeTypes = { scenario: ScenarioNodeCard };
const edgeTypes = { scenario: ScenarioEdge };
const edgeOptions = { type: 'scenario' as const };

type ScenarioEdits = Pick<Scenario, 'name' | 'revision' | 'graph'>;

export function ScenarioEditor({ id, drafts, back, openHistory, initialRun }: { id: string; drafts: Draft[]; back: () => void; openHistory:(id?:string) => void; initialRun?:string }) {
  const localEditsKey = 'progulki.scenario.edits.' + id;
  const [name, setName] = useState('');
  const [revision, setRevision] = useState(0);
  const [limits, setLimits] = useState<Limits>(defaultLimits);
  const [specs, setSpecs] = useState<NodeSpec[]>([]);
  const [agents, setAgents] = useState<Agent[]>([]);
  const [nodes, setNodes, onNodesChange] = useNodesState<ScenarioFlowNode>([]);
  const [edges, setEdges, onEdgesChange] = useEdgesState<FlowEdge>([]);
  const [selected, setSelected] = useState<string>();
  const [picker, setPicker] = useState<NodeSlot | 'start'>();
  const [newNode, setNewNode] = useState<{spec:NodeSpec; config:import('./api').Fields}>();
  const [confirmation, setConfirmation] = useState<{title:string; text:string; action:string; apply:() => void}>();
  const [scheduleOpen, setScheduleOpen] = useState(false);
  const canvas = useRef<HTMLDivElement>(null);
  const flow = useRef<ReactFlowInstance<ScenarioFlowNode, FlowEdge>>(null);
  const [loaded, setLoaded] = useState(false);
  const [dirty, setDirty] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [success, setSuccess] = useState('');
  const [check, setCheck] = useState<{ ok: boolean; text: string }>();
  const [run, setRun] = useState<RunDetail>();
  const [runId, setRunId] = useSessionState<string | undefined>('progulki.scenario.run.' + id,() => undefined);
  const [schedule, setSchedule] = useState('');
  const [scheduleEnabled, setScheduleEnabled] = useState(false);
  const [nextRun, setNextRun] = useState<string | null>(null);
  const flashTimer = useRef<number | undefined>(undefined);

  const flash = useCallback((text: string) => {
    setSuccess(text);
    setError('');
    window.clearTimeout(flashTimer.current);
    flashTimer.current = window.setTimeout(() => setSuccess(''), 4000);
  }, []);

  useEffect(() => {
    let active = true;
    void (async () => {
      try {
        const [catalog, scenario, providers] = await Promise.all([
          api<NodeSpec[]>('/scenarios/nodes'),
          api<Scenario>('/scenarios/' + id),
          api<Agent[]>('/agents').catch(() => [] as Agent[]),
        ]);
        if (!active) return;
        const local = readSession<ScenarioEdits>(localEditsKey);
        const edits = local ?? scenario;
        setSpecs(catalog);
        setAgents(providers);
        setName(edits.name);
        setRevision(edits.revision);
        setLimits(edits.graph.limits ?? defaultLimits);
        setSchedule(scenario.schedule ?? '');
        setScheduleEnabled(Boolean(scenario.enabled));
        setNextRun(scenario.nextRun ?? null);
        setNodes(toFlow(edits.graph, catalog));
        setEdges(edgesFromGraph(edits.graph));
        setLoaded(true);
        setDirty(Boolean(local));
        if (local && local.revision !== scenario.revision) {
          setError('Локальные правки восстановлены. За это время сценарий изменился на сервере.');
        }
      } catch (e) {
        if (active) setError(message(e));
      }
    })();
    return () => {
      active = false;
    };
  }, [id, localEditsKey, setEdges, setNodes]);

  useEffect(() => {
    if (!loaded) return;
    writeSession<ScenarioEdits>(localEditsKey, dirty ? {name,revision,graph:toGraph(nodes,edges,limits)} : undefined);
  }, [dirty, edges, limits, loaded, localEditsKey, name, nodes, revision]);

  useEffect(() => {
    if (!initialRun) return;
    let current = true;
    void api<RunDetail>('/runs/' + encodeURIComponent(initialRun)).then(view => {
      if (!current) return;
      setRun(view);
      setRunId(isRunActive(view.status) ? view.id : undefined);
    }).catch(failure => { if (current) setError(message(failure)); });
    return () => { current = false; };
  }, [initialRun, setRunId]);

  useEffect(() => {
    if (!runId) return;
    return watchRun(runId, setRun, () => setRunId(undefined));
  }, [runId, setRunId]);

  const structure = useMemo(
    () =>
      JSON.stringify({
        limits,
        nodes: nodes.map((node) => ({ id: node.id, type: node.data.kind, config: node.data.config })),
        edges: edges.map((edge) => edgeKey(edge.source, edge.target, edge.sourceHandle)),
      }),
    [nodes, edges, limits],
  );

  useEffect(() => {
    if (!loaded) return;
    if (!nodes.length && !edges.length) {
      setCheck({ok:false,text:'Добавьте первую ноду'});
      return;
    }
    let active = true;
    setCheck(undefined);
    const graph = {
      limits,
      nodes: nodes.map((node) => ({ id: node.id, type: node.data.kind, config: node.data.config })),
      edges: edges.map((edge) => ({
        from: edge.source,
        to: edge.target,
        ...(edge.sourceHandle ? { port: edge.sourceHandle } : {}),
      })),
    };
    const timer = window.setTimeout(() => {
      void api('/scenarios/validate', 'POST', { graph })
        .then(() => { if (active) setCheck({ ok: true, text: '' }); })
        .catch((failure) => { if (active) setCheck({ ok: false, text: message(failure) }); });
    }, 350);
    return () => { active = false; window.clearTimeout(timer); };
    // Граф проверяем по структуре: перетаскивание карточек её не меняет.
  }, [structure, loaded]); // eslint-disable-line react-hooks/exhaustive-deps

  async function perform(task: () => Promise<void>) {
    setBusy(true);
    setError('');
    try {
      await task();
    } catch (failure) {
      setError(message(failure));
    } finally {
      setBusy(false);
    }
  }

  async function importGraph(file: File) {
    await perform(async () => {
      const {graph} = await readScenarioGraph(file);
      setNodes(toFlow(graph,specs));
      setEdges(edgesFromGraph(graph));
      setLimits({...defaultLimits,...graph.limits});
      setSelected(undefined);
      setPicker(undefined);
      setDirty(true);
      flash('Граф загружен. Сохраните сценарий, чтобы применить изменения.');
    });
  }

  async function save(silent = false) {
    const saved = await api<Scenario>('/scenarios/' + id, 'PUT', {
      name,
      graph: toGraph(nodes, edges, limits),
      revision,
    });
    setRevision(saved.revision);
    setDirty(false);
    if (!silent) flash('Сценарий сохранён');
    return saved;
  }

  /** Расписание меняет ревизию, поэтому сначала сохраняем правки графа. */
  async function applySchedule(text: string, enabled: boolean) {
    setBusy(true);
    setError('');
    try {
      const current = dirty && enabled ? await save(true) : { revision };
      const saved = await api<Scenario>('/scenarios/' + id + '/schedule', 'POST', {
        schedule: text.trim() || null,
        enabled,
        revision: current.revision,
      });
      setRevision(saved.revision);
      setSchedule(saved.schedule ?? '');
      setScheduleEnabled(Boolean(saved.enabled));
      setNextRun(saved.nextRun ?? null);
      setScheduleOpen(false);
      flash(saved.enabled ? 'Автозапуск включён' : 'Расписание сохранено');
    } catch (failure) {
      setError(message(failure));
    } finally {
      setBusy(false);
    }
  }

  function closePicker() {
    setPicker(undefined);
    setNewNode(undefined);
  }

  function addNode(spec: NodeSpec, config: import('./api').Fields) {
    if (!picker) return;
    const slot = picker === 'start' ? undefined : picker;
    const previous = nodes.find((node) => node.id === slot?.source);
    const split = edges.find((edge) => edge.id === slot?.edgeId);
    const following = nodes.find((node) => node.id === split?.target);
    const nodeId = spec.type + '-' + crypto.randomUUID();
    const position = previous ? {
      x: previous.position.x + 280,
      y: following?.position.y ?? previous.position.y + (slot?.port === 'false' ? 135 : 0),
    } : { x: 45, y: 85 };
    const shift = following ? Math.max(0, position.x + 280 - following.position.x) : 0;
    const downstream = following && shift ? new Set(chainOrder(nodes, edges, following.id)) : new Set<string>();
    if (!following) {
      while (nodes.some((node) => Math.abs(node.position.x - position.x) < 220 && Math.abs(node.position.y - position.y) < 100)) {
        position.y += 120;
      }
    }
    setNodes((current) => [
      ...current.map((node) => downstream.has(node.id) ? { ...node, position:{...node.position,x:node.position.x + shift} } : node),
      {
        id: nodeId,
        type: 'scenario' as const,
        position,
        data: {
          kind: spec.type,
          title: spec.title,
          summary: configSummary(spec, config),
          icon: spec.icon,
          config,
        },
      },
    ]);
    if (previous && slot) {
      const output = spec.type === 'condition' ? 'true' : null;
      setEdges((current) => [
        ...current.filter((edge) => edge.id !== split?.id),
        {
          id: edgeKey(previous.id, nodeId, slot.port),
          source: previous.id,
          target: nodeId,
          sourceHandle: slot.port,
        },
        ...(split ? [{ id:edgeKey(nodeId,split.target,output), source:nodeId, target:split.target, sourceHandle:output }] : []),
      ]);
    }
    closePicker();
    setDirty(true);
    const bounds = canvas.current?.getBoundingClientRect();
    const viewport = flow.current;
    if (bounds && viewport) {
      const corner = viewport.flowToScreenPosition({x:position.x + 245, y:position.y + 100});
      if (corner.x > bounds.right || corner.y > bounds.bottom || corner.x < bounds.left || corner.y < bounds.top) {
        void viewport.setCenter(position.x + 98, position.y + 35, { zoom:viewport.getZoom(),duration:200 });
      }
    }
  }

  function disconnect(edgeId: string) {
    setEdges((current) => current.filter((edge) => edge.id !== edgeId));
    setPicker(undefined);
    setDirty(true);
  }

  function removeNode(nodeId: string) {
    const incoming = edges.find((edge) => edge.target === nodeId);
    const outgoing = edges.filter((edge) => edge.source === nodeId);
    setNodes((current) => current.filter((node) => node.id !== nodeId));
    setEdges((current) => {
      const rest = current.filter((edge) => edge.source !== nodeId && edge.target !== nodeId);
      // Мост через удалённый узел — только у простой связи без ветвления.
      if (incoming && outgoing.length === 1) {
        rest.push({
          id: edgeKey(incoming.source, outgoing[0].target, incoming.sourceHandle),
          source: incoming.source,
          target: outgoing[0].target,
          sourceHandle: incoming.sourceHandle ?? null,
        });
      }
      return rest;
    });
    setSelected(undefined);
    setDirty(true);
  }

  function saveNodeConfig(nodeId: string, config: import('./api').Fields) {
    setDirty(true);
    setNodes((current) =>
      current.map((node) => {
        if (node.id !== nodeId) return node;
        const spec = specOf(specs, node.data.kind);
        return {
          ...node,
          data: { ...node.data, config, summary: spec ? configSummary(spec, config) : node.data.summary },
        };
      }),
    );
  }

  function connect(connection: Connection, previousId?: string) {
    if (!connection.source || !connection.target || connection.source === connection.target) return;
    const sourceNode = nodes.find((node) => node.id === connection.source);
    const targetNode = nodes.find((node) => node.id === connection.target);
    if (!sourceNode || !targetNode || targetNode.data.kind === 'source') return;
    const port = sourceNode?.data.kind === 'condition' ? connection.sourceHandle ?? null : null;
    // У условия ветку выбирают точкой «да» или «нет», у остальных узлов выход один.
    if (sourceNode?.data.kind === 'condition' && !port) return;
    if (sourceNode?.data.kind !== 'condition' && connection.sourceHandle) return;
    const id = edgeKey(connection.source, connection.target, port);
    if (edges.some((edge) => edge.id === id)) return;
    const rest = edges.filter(
        (edge) =>
          edge.id !== previousId &&
          !(edge.source === connection.source && (edge.sourceHandle ?? null) === port) &&
          edge.target !== connection.target,
      );
    if (chainOrder(nodes, rest, connection.target).includes(connection.source)) return;
    setEdges([...rest,{id,source:connection.source,target:connection.target,sourceHandle:port}]);
    setDirty(true);
  }

  function joinNearby(dragged: ScenarioFlowNode) {
    const viewport = flow.current;
    if (!viewport) return;
    const zoom = viewport.getZoom();
    let nearest: { connection: Connection; distance: number; shiftX: number } | undefined;
    function compare(source: ScenarioFlowNode, target: ScenarioFlowNode) {
      if (target.data.kind === 'source' || edges.some((edge) => edge.target === target.id)) return;
      const outputs = viewport?.getInternalNode(source.id)?.internals.handleBounds?.source ?? [];
      const input = viewport?.getInternalNode(target.id)?.internals.handleBounds?.target?.[0];
      if (!input) return;
      for (const output of outputs) {
        const port = output.id ?? null;
        if (edges.some((edge) => edge.source === source.id && (edge.sourceHandle ?? null) === port)) continue;
        const dx = target.position.x + input.x - source.position.x - output.x;
        const dy = target.position.y + input.y - source.position.y - output.y;
        const gap = Math.hypot(dx, dy);
        const distance = gap * zoom;
        if (dx >= -8 && gap <= 64 && distance <= 56 && (!nearest || distance < nearest.distance)
          && !chainOrder(nodes, edges, target.id).includes(source.id)) {
          const shift = Math.max(0, 48 - dx);
          nearest = {distance,shiftX:target.id === dragged.id ? shift : -shift,
            connection:{source:source.id,target:target.id,sourceHandle:port,targetHandle:null}};
        }
      }
    }
    for (const node of viewport.getNodes()) {
      if (node.id === dragged.id) continue;
      compare(dragged, node);
      compare(node, dragged);
    }
    if (!nearest) return;
    const { connection, shiftX } = nearest;
    if (shiftX) setNodes((current) => current.map((node) => node.id === dragged.id
      ? { ...node, position: { x:dragged.position.x + shiftX, y:dragged.position.y } }
      : node));
    connect(connection);
  }

  async function startRun() {
    setBusy(true);
    setError('');
    try {
      await save(true);
      const started = await api<{ runId: string }>('/scenarios/' + id + '/run', 'POST', { dryRun: false });
      setRun(undefined);
      setRunId(started.runId);
    } catch (failure) {
      setError(message(failure));
    } finally {
      setBusy(false);
    }
  }

  async function cancelRun() {
    if (!run) return;
    try {
      await api('/runs/' + run.id + '/cancel', 'POST');
      flash('Останавливаем прогон');
    } catch (failure) {
      setError(message(failure));
    }
  }

  async function decide(decision: 'approve' | 'reject') {
    if (!run) return;
    setBusy(true);
    setError('');
    try {
      const view = await api<RunDetail>('/runs/' + run.id + '/approve', 'POST', { decision, seq:run.approvals?.find((approval) => !approval.decided)?.seq });
      setRun(view);
      setRunId(isRunActive(view.status) ? view.id : undefined);
      if (decision === 'reject') {
        flash('Прогон отклонён');
      }
    } catch (failure) {
      setError(message(failure));
    } finally {
      setBusy(false);
    }
  }

  async function retryStep(nodeId: string) {
    if (!run) return;
    setBusy(true);
    setError('');
    try {
      const started = await api<{ runId: string }>('/runs/' + run.id + '/steps/' + nodeId + '/retry', 'POST');
      setRun(undefined);
      setRunId(started.runId);
      flash('Повторяем с шага');
    } catch (failure) {
      setError(message(failure));
    } finally {
      setBusy(false);
    }
  }

  async function remove() {
    await perform(async () => {
      await api('/scenarios/' + id + '?revision=' + revision, 'DELETE');
      back();
    });
  }

  const statuses = useMemo(() => {
    const map: Record<string, string> = {};
    for (const step of run?.steps ?? []) map[step.nodeId] = step.status;
    return map;
  }, [run]);

  const rendered = useMemo(
    () => nodes.map((node) => {
      const ports = node.data.kind === 'condition' ? ['true', 'false'] : [null];
      const openPorts = ports.filter((port) => !edges.some((edge) => edge.source === node.id && (edge.sourceHandle ?? null) === port));
      return { ...node, data: { ...node.data, status: statuses[node.id], openPorts } };
    }),
    [nodes, edges, statuses],
  );

  const failedStep = run?.steps.filter((step) => step.status === 'error').at(-1);
  const pendingApproval = run?.approvals?.find((approval) => !approval.decided);
  const [resultOpen, setResultOpen] = useState(false);
  const selectedNode = nodes.find((node) => node.id === selected);
  const selectedSpec = selectedNode ? specOf(specs, selectedNode.data.kind) : undefined;
  const active = Boolean(run && isRunActive(run.status));
  const insertEdge = picker && picker !== 'start' ? picker.edgeId : undefined;

  return (
    <>
      <button
        className="button ghost back"
        onClick={() => {
          if (!dirty) back();
          else setConfirmation({title:'Выйти из редактора?',text:'Несохранённые изменения будут потеряны.',action:'Выйти',
            apply:() => { writeSession(localEditsKey,undefined); back(); },
          });
        }}
      >
        <ArrowLeft size={17} />К сценариям
      </button>
      <header className="editor-head scenario-head">
        <div className="scenario-title">
          <input
            className="scenario-name"
            value={name}
            maxLength={120}
            aria-label="Название сценария"
            onChange={(event) => {
              setName(event.target.value);
              setDirty(true);
            }}
          />
          <p className="muted">{stepsLabel(nodes.length)}</p>
        </div>
        <div className="editor-actions">
          <label className="button file-button" title="Заменить граф в редакторе. Изменения применятся после сохранения.">
            <Upload size={17}/>Импорт JSON
            <input type="file" accept=".json,application/json" aria-label="Заменить граф из JSON" disabled={busy || !loaded || active}
              onChange={(event) => {
                const file = event.target.files?.[0];
                event.target.value = '';
                if (!file) return;
                if (dirty) setConfirmation({title:'Заменить граф?',text:'Несохранённые изменения будут потеряны.',action:'Заменить',apply:() => void importGraph(file)});
                else void importGraph(file);
              }}/>
          </label>
          <button className="button" disabled={busy || !loaded} onClick={() => void perform(async () => void (await save()))}>
            <Save size={16} />Сохранить
          </button>
          <button className="button primary" disabled={busy || !check?.ok || active} onClick={() => void startRun()}>
            <Play size={16} />Запустить
          </button>
          {active && <button className="button" onClick={() => void cancelRun()}><Ban size={16}/>Остановить</button>}
          {!active && failedStep && <button className="icon" disabled={busy} aria-label="Повторить с шага" title="Повторить с шага"
            onClick={() => void retryStep(failedStep.nodeId)}><RotateCcw size={17}/></button>}
          {(Boolean(run?.files?.length) || run?.text) && <button className="icon" aria-label="Результат прогона" title="Результат прогона"
            onClick={() => setResultOpen(true)}><Download size={17}/></button>}
          <button className="icon" aria-label="История сценариев" title="История сценариев"
            onClick={() => openHistory(run?.id)}><History size={17}/></button>
          <button className="icon" aria-label="Расписание" title="Расписание" disabled={!loaded} onClick={() => setScheduleOpen(true)}>
            <Clock size={17} />
          </button>
          <button className="icon danger" title="Удалить сценарий" disabled={busy} onClick={() => setConfirmation({title:'Удалить сценарий?',text:'«' + name + '» и история его прогонов будут удалены.',action:'Удалить',apply:() => void remove()})}>
            <Trash2 size={17} />
          </button>
        </div>
      </header>
      <Notice error={error} success={success} busy={busy} />
      {nodes.length > 0 && check && !check.ok && <Notice error={check.text}/>}
      {run?.error && <Notice error={run.error}/>}
      {run?.status === 'waiting' && <div className="run-approval">
        <pre>{pendingApproval?.message ?? 'Продолжить прогон?'}</pre>
        <div className="row wrap">
          <button className="button primary compact" disabled={busy} onClick={() => void decide('approve')}><CheckCircle2 size={15}/>Утвердить</button>
          <button className="button compact" disabled={busy} onClick={() => void decide('reject')}><X size={15}/>Отклонить</button>
        </div>
      </div>}
      <section className="scenario-canvas-panel" aria-label="Граф сценария">
          <div className="scenario-canvas" ref={canvas}>
          <ScenarioCanvasActions.Provider value={{ add:setPicker, edit:setSelected }}>
            {loaded && <ReactFlow<ScenarioFlowNode, FlowEdge>
              nodes={rendered}
              edges={edges.map((edge) => ({ ...edge, ...edgeOptions }))}
              nodeTypes={nodeTypes}
              edgeTypes={edgeTypes}
              onInit={(instance) => { flow.current = instance; }}
              onNodesChange={(changes) => {
                onNodesChange(changes);
                if (changes.some((change) => change.type === 'position' && change.dragging === false)) setDirty(true);
              }}
              onEdgesChange={onEdgesChange}
              onConnect={connect}
              onNodeDragStop={(_, node) => joinNearby(node)}
              reconnectRadius={11}
              onReconnect={(edge, connection) => connect(connection, edge.id)}
              onReconnectEnd={(event, edge, _, state) => {
                if (!state.pointer || state.toHandle || state.isValid || !(event.target instanceof Element)) return;
                if (event.target.closest('.react-flow__pane') && !event.target.closest('.react-flow__node, .react-flow__edge')) disconnect(edge.id);
              }}
              onNodeClick={(_, node) => setSelected(node.id)}
              onEdgeClick={(event, edge) => {
                if (event.target instanceof Element && event.target.closest('.react-flow__edgeupdater')) return;
                setPicker({source:edge.source,port:edge.sourceHandle ?? null,edgeId:edge.id});
              }}
              deleteKeyCode={null}
              fitView
              fitViewOptions={{ padding: 0.22 }}
              minZoom={0.35}
              proOptions={{ hideAttribution: true }}
            >
              <Background gap={18} size={1} />
              <Controls showInteractive={false} />
            </ReactFlow>}
          </ScenarioCanvasActions.Provider>
          {loaded && !nodes.length && <div className="scenario-start">
            <button className="button" disabled={!specs.length} onClick={() => setPicker('start')}><Plus size={18} />Добавить первую ноду</button>
          </div>}
          </div>
      </section>
      {confirmation && <Modal title={confirmation.title} close={() => setConfirmation(undefined)}>
        <p>{confirmation.text}</p>
        <div className="row wrap">
          <button type="button" className="button" onClick={() => setConfirmation(undefined)}>Отмена</button>
          <button type="button" className="button primary" onClick={() => {
            setConfirmation(undefined);
            confirmation.apply();
          }}>{confirmation.action}</button>
        </div>
      </Modal>}
      {picker && !newNode && <Modal title={picker === 'start' ? 'Первая нода' : insertEdge ? 'Связь между нодами' : 'Добавить ноду'} close={closePicker}>
        <NodePicker specs={specs.filter((spec) => !spec.legacy && (spec.type === 'source') === (picker === 'start'))}
          add={(spec) => setNewNode({spec,config:defaultConfig(spec)})}/>
        <div className="row"><button type="button" className="button" onClick={closePicker}>Отмена</button></div>
      </Modal>}
      {picker && newNode && <Modal title={'Добавить ноду «' + newNode.spec.title + '»'} close={closePicker}>
        <NodeSettingsForm close={closePicker} save={() => addNode(newNode.spec,newNode.config)} action="Добавить">
          <Inspector spec={newNode.spec} config={newNode.config} drafts={drafts} agents={agents}
            dataChoices={picker === 'start' ? [] : inputChoices('new-node',nodes,[...edges,{id:'new-edge',source:picker.source,target:'new-node'}])}
            patch={(key,value) => setNewNode({...newNode,config:editedConfig(newNode.spec,newNode.config,key,value)})}/>
        </NodeSettingsForm>
      </Modal>}
      {selectedNode && selectedSpec && <Modal title={'Настройки ноды «' + selectedNode.data.title + '»'} close={() => setSelected(undefined)}>
        <ExistingNodeSettings key={selectedNode.id} node={selectedNode} spec={selectedSpec} drafts={drafts} agents={agents}
          dataChoices={inputChoices(selectedNode.id,nodes,edges)} close={() => setSelected(undefined)}
          save={(config) => { saveNodeConfig(selectedNode.id,config); setSelected(undefined); }}
          remove={() => removeNode(selectedNode.id)}/>
      </Modal>}
      {scheduleOpen && <Modal title="Расписание" close={() => setScheduleOpen(false)}>
            <Notice error={error}/>
            <label className="field">Cron
              <input
                value={schedule}
                placeholder="*/15 9-18 * * 1-5"
                spellCheck={false}
                disabled={busy}
                onChange={(event) => setSchedule(event.target.value)}
              />
              <small>Пять полей: минуты, часы, день, месяц, день недели. Пояс — Europe/Moscow.</small>
            </label>
            <label className="check">
              <input
                type="checkbox"
                checked={scheduleEnabled}
                disabled={busy}
                onChange={(event) => setScheduleEnabled(event.target.checked)}
              />
              Включить автозапуск
            </label>
            {scheduleEnabled && (
              <p className="muted scenario-next">
                {nextRun ? 'Следующий запуск: ' + nextRunLabel(nextRun) : 'Расписание сохранено, ждём ближайшую минуту'}
              </p>
            )}
            <button
              className="button"
              disabled={busy || !loaded}
              onClick={() => void applySchedule(schedule, scheduleEnabled)}
            >
              <Save size={16} />Сохранить расписание
            </button>
      </Modal>}
      {resultOpen && run && <Modal title="Результат прогона" close={() => setResultOpen(false)}>
        {run.files?.map((file) => <a key={file.name} className="run-file"
          href={'/api/runs/' + (file.runId ?? run.id) + '/files/' + encodeURIComponent(file.name)} download={file.name}>
          <Download size={15}/><span>{file.name}</span>{file.size ? <small>{fileSize(file.size)}</small> : null}
        </a>)}
        {run.text && <div className="agent-output"><pre>{run.text}</pre></div>}
      </Modal>}
    </>
  );
}

type DataChoice = {value:string; label:string; group:string};

function inputChoices(nodeId: string, nodes: ScenarioFlowNode[], edges: FlowEdge[]): DataChoice[] {
  const choices: DataChoice[] = [];
  const upstream: ScenarioFlowNode[] = [];
  const visited = new Set([nodeId]);
  let current = nodeId;
  while (true) {
    const from = edges.find((edge) => edge.target === current)?.source;
    if (!from || visited.has(from)) break;
    const node = nodes.find((entry) => entry.id === from);
    if (!node) break;
    upstream.push(node);
    visited.add(from);
    current = from;
  }
  if (!upstream.length) return choices;
  for (const [value,label] of [['text','Текущий текст'],['html','Текущий HTML'],['prompt','Текущее задание']]) {
    choices.push({value,label,group:'Вход этой ноды'});
  }
  if (upstream.some((node) => node.data.kind === 'program_each' || node.data.config.from === 'program')) {
    for (const [value,label] of [['program','Карточка целиком (JSON)'],['meta.name','Название'],['meta.programId','ID программы'],
      ['meta.siteUrl','Ссылка на сайте'],['program.description','Описание карточки'],
      ['program.shortDescription','Краткое описание'],['program.priceFrom','Цена от'],
      ['program.tagsId','ID тегов (JSON)'],['program.seo','SEO (JSON)'],
      ['program.seo.title','SEO · заголовок'],['program.seo.h1','SEO · H1'],
      ['program.seo.description','SEO · описание'],['program.seo.keywords','SEO · ключевые слова']]) {
      choices.push({value,label,group:'Текущая программа админки'});
    }
  }
  const dataSteps = upstream.filter((node) => node.data.kind === 'program_data');
  if (dataSteps.length) {
    choices.push({value:'programDetails',label:'Загруженные данные (JSON)',group:'Данные программы'});
    if (dataSteps.some((node) => node.data.config.scope !== 'sections')) {
      choices.push({value:'programDetails.photos',label:'Прикреплённые фото и метаданные (JSON)',group:'Данные программы'});
    }
    if (dataSteps.some((node) => node.data.config.scope !== 'photos')) {
      choices.push({value:'programDetails.routes',label:'Маршруты экскурсии (JSON)',group:'Данные программы'},
        {value:'programDetails.schedules',label:'Расписания, даты и тарифы тура (JSON)',group:'Данные программы'});
    }
  }
  for (const [index,node] of upstream.entries()) {
    const group = (index === 0 ? 'Предыдущая нода · ' : '') + node.data.title;
    const output = 'outputs.' + node.id;
    choices.push({value:output + '.text',label:node.data.kind === 'source' && !node.data.config.from ? 'Каталог админки (JSON)' : 'Текст на выходе',group});
    if (node.data.kind === 'source' || node.data.kind === 'program_each') {
      choices.push({value:output + '.meta.name',label:'Название',group});
      choices.push({value:output + '.html',label:'HTML',group});
    }
    if (node.data.kind === 'photo') choices.push({value:output + '.photos',label:'Список фото (JSON)',group});
    if (node.data.kind === 'condition') {
      choices.push({value:output + '.condition.matched',label:'Сколько элементов подошло',group},
        {value:output + '.condition.ids',label:'ID подошедших элементов (JSON)',group});
    }
    if (node.data.kind === 'template' && node.data.config.target === 'instruction') {
      choices.push({value:output + '.prompt',label:'Задание',group});
    }
    if (node.data.kind === 'variables') {
      for (const key of Object.keys(node.data.config.values ?? {}).filter((key) => /^[a-zA-Z_][a-zA-Z0-9_]*$/.test(key))) {
        choices.push({value:output + '.vars.' + key,label:'Переменная · ' + key,group});
      }
    }
  }
  return choices;
}

function TemplateInput({ label,value,rows,placeholder,choices,change,hint,inline }: {
  label:string; value:string; rows?:number; placeholder?:string; choices:DataChoice[];
  change:(value:string) => void; hint?:string; inline?:boolean;
}) {
  const control = useRef<HTMLInputElement | HTMLTextAreaElement | null>(null);
  function insert(path: string) {
    const field = control.current;
    const start = field?.selectionStart ?? value.length;
    const end = field?.selectionEnd ?? start;
    const token = '{{ ' + path + ' }}';
    change(value.slice(0,start) + token + value.slice(end));
    requestAnimationFrame(() => { field?.focus(); field?.setSelectionRange(start + token.length,start + token.length); });
  }
  const attributes = { 'aria-label':label,value,placeholder };
  return <div className="field scenario-template-field">
    {!inline && <span>{label}</span>}
    {inline ? <input {...attributes} ref={(node) => { control.current = node; }}
      onChange={(event) => change(event.target.value)}/> :
      <textarea {...attributes} rows={rows} ref={(node) => { control.current = node; }}
        onChange={(event) => change(event.target.value)}/>}
    {!!choices.length && <Dropdown aria-label={'Вставить данные в поле «' + label + '»'} value="" placeholder="Вставить данные"
      search={choices.length > 12} choices={choices} onChange={insert}/>}
    {choices.filter((choice) => value.includes('{{ ' + choice.value + ' }}')).map((choice) =>
      <small key={choice.value}>{choice.group} → {choice.label}</small>)}
    {hint && <small>{hint}</small>}
  </div>;
}

function matchesConfig(when: ConfigField['when'], config: Record<string, unknown>) {
  return !when || Object.entries(when).every(([key, value]) =>
    (Array.isArray(value) ? value : [value]).includes(String(config[key] ?? '')));
}

function editedConfig(spec: NodeSpec | undefined, current: import('./api').Fields, key: string, value: unknown) {
  const config: import('./api').Fields = {...current,[key]:value,...(key === 'agent' ? {model:''} : {})};
  if (spec?.type === 'condition' && (key === 'field' || key === 'valueType')) {
    if (config.field === 'custom') config.valueType ??= 'text';
    const options = spec.config.find((field) => field.key === 'op')?.options ?? [];
    if (!options.some((option) => option.value === config.op && matchesConfig(option.when,config))) config.op = 'not_empty';
  }
  return config;
}

function NodeSettingsForm({ children, close, save, action }: {
  children: import('react').ReactNode; close: () => void; save: () => void; action: string;
}) {
  return <div className="stack" onKeyDown={(event) => {
    if (event.key !== 'Enter' || event.shiftKey || event.nativeEvent.isComposing) return;
    if (!(event.target instanceof HTMLInputElement || event.target instanceof HTMLTextAreaElement)) return;
    if (event.target instanceof HTMLInputElement && !['text','number'].includes(event.target.type)) return;
    event.preventDefault();
    save();
  }}>
    {children}
    <div className="row wrap">
      <button type="button" className="button" onClick={close}>Отмена</button>
      <button type="button" className="button primary" autoFocus onClick={save}>{action}</button>
    </div>
  </div>;
}

function ExistingNodeSettings({ node,spec,drafts,agents,dataChoices,close,save,remove }: {
  node:ScenarioFlowNode; spec:NodeSpec; drafts:Draft[]; agents:Agent[]; dataChoices:DataChoice[];
  close:() => void; save:(config:import('./api').Fields) => void; remove:() => void;
}) {
  const [config,setConfig] = useState(node.data.config);
  return <NodeSettingsForm close={close} save={() => save(config)} action="Сохранить">
    <Inspector spec={spec} config={config} drafts={drafts} agents={agents} dataChoices={dataChoices} remove={remove}
      patch={(key,value) => setConfig((current) => editedConfig(spec,current,key,value))}/>
  </NodeSettingsForm>;
}

function Inspector({ config, spec, drafts, agents, dataChoices, patch, remove }: {
  config: import('./api').Fields;
  spec: NodeSpec;
  drafts: Draft[];
  agents: Agent[];
  dataChoices: DataChoice[];
  patch: (key: string, value: unknown) => void;
  remove?: () => void;
}) {
  const resolved = {...defaultConfig(spec),...config};
  const fields = spec.config.filter((field) => matchesConfig(field.when, resolved));
  return (
    <section className="stack">
      <div className="scenario-inspector-intro">
        <p className="muted">{spec.summary}</p>
        {remove && <button type="button" className="icon danger" aria-label="Удалить ноду" title="Удалить ноду" onClick={remove}><Trash2 size={16} /></button>}
      </div>
      {fields.map((field) => (
        <FieldControl
          key={field.key}
          field={field}
          value={resolved[field.key]}
          nodeConfig={resolved}
          drafts={drafts}
          agents={agents}
          dataChoices={dataChoices}
          change={(value) => patch(field.key, value)}
        />
      ))}
    </section>
  );
}

function ModelPicker({ agent, value, change }: { agent: string; value: string; change: (value: string) => void }) {
  type Choice = { value: string; name: string; options?: Choice[] };
  const [models, setModels] = useState<Choice[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState('');
  useEffect(() => {
    if (!agent) return;
    let active = true;
    setLoading(true); setModels([]); setError('');
    void api<{options: Choice[]} | null>('/agents/' + encodeURIComponent(agent) + '/models')
      .then((group) => { if (active) setModels(group?.options.flatMap((option) => option.options ?? [option]) ?? []); })
      .catch((failure) => { if (active) setError(message(failure)); })
      .finally(() => { if (active) setLoading(false); });
    return () => { active = false; };
  }, [agent]);
  return <Field label="Модель" hint={error || (loading ? 'Загружаем модели…' : models.length ? undefined : 'Список моделей недоступен.')}>
    <Dropdown value={value} onChange={change} search allowCustom={agent === 'api'} choices={[
      {value:'',label:'По умолчанию'}, ...models.map((model) => ({value:model.value,label:model.name})),
    ]}/>
  </Field>;
}

function FieldControl({ field, value, drafts, agents, nodeConfig, dataChoices, change }: {
  field: ConfigField;
  value: unknown;
  drafts: Draft[];
  agents: Agent[];
  nodeConfig: import('./api').Fields;
  dataChoices: DataChoice[];
  change: (value: unknown) => void;
}) {
  const hint = field.hint ? <small>{field.hint}</small> : null;
  if (field.key === 'quantifier' && nodeConfig.field === 'custom'
    && !String(nodeConfig.path ?? '').split('.').includes('*')) return null;
  if (field.type === 'model') {
    const agent = String(nodeConfig.agent ?? 'codex');
    return <ModelPicker key={agent} agent={agent} value={String(value ?? '')} change={change}/>;
  }
  if (field.type === 'photos') {
    const chosen: Picture[] = Array.isArray(value) ? value : [];
    const platform = String(nodeConfig.platform ?? 'site');
    return <div className="stack">
      <PhotoSearch key={platform} platform={platform} initial="" only="unsplash" chosen={chosen} max={12}
        select={(photo) => change([...chosen, photo])}/>
      {!!chosen.length && <ul className="plain-list">{chosen.map((photo) => <li key={photo.id}>
        <div><strong>{photo.title}</strong><small>{photoCredit(photo)}</small></div>
        <button type="button" className="icon danger" aria-label={'Убрать ' + photo.title} onClick={() => change(chosen.filter((item) => item.id !== photo.id))}><X size={15}/></button>
      </li>)}</ul>}
    </div>;
  }
  if (field.type === 'select') {
    const choices = (field.options ?? []).filter((option) => matchesConfig(option.when, nodeConfig));
    return <Field label={field.label} hint={field.hint}>
      <Dropdown value={String(value ?? field.default ?? '')} onChange={change} choices={choices} search={choices.length > 12}/>
    </Field>;
  }
  if (field.type === 'draft') {
    return <Field label={field.label} hint={drafts.length ? field.hint : 'Подготовьте материал в «Прогуле».'}>
      <Dropdown value={String(value ?? '')} onChange={change} search={drafts.length > 15}
        choices={[{value:'',label:'Выбрать черновик'},...drafts.map((draft) => ({value:draft.id,label:labels[draft.kind] + ': ' + draft.title}))]}/>
    </Field>;
  }
  if (field.type === 'agent') {
    return <Field label={field.label} hint={field.hint}>
      <Dropdown value={String(value ?? field.default ?? '')} onChange={change}
        choices={agents.map((agent) => ({value:agent.id,label:agentName(agent) + (agent.available ? '' : ' · недоступно')}))}/>
    </Field>;
  }
  if (field.type === 'number') {
    return (
      <label className="field">{field.label}
        <input
          type="number"
          min={1}
          value={value === undefined || value === null ? '' : String(value)}
          onChange={(event) => change(event.target.value ? Number(event.target.value) : undefined)}
        />
        {hint}
      </label>
    );
  }
  if (field.type === 'template') {
    return <TemplateInput label={field.label} value={String(value ?? '')} rows={field.rows ?? 4}
      placeholder={field.placeholder} choices={dataChoices} change={change} hint={field.hint}/>;
  }
  if (field.type === 'map') {
    const map = (value && typeof value === 'object' ? value : {}) as Record<string, string>;
    const entries = Object.entries(map);
    const variable = field.key === 'values';
    return (
      <div className="field">{field.label}
        <div className="map-rows">
          {entries.map(([key, item], index) => (
            <div className="map-row" key={index}>
              <input value={key} aria-label={variable ? 'Имя переменной' : 'Поле'} onChange={(event) => {
                const name = event.target.value;
                if (name !== key && Object.hasOwn(map, name)) return;
                change(Object.fromEntries(entries.map(([current, currentValue]) => [current === key ? name : current, currentValue])));
              }} />
              <TemplateInput label="Шаблон значения" value={String(item)} choices={dataChoices}
                change={(value) => change({ ...map, [key]: value })} inline/>
              <button type="button" className="icon danger" title="Убрать поле" onClick={() => {
                const next = { ...map };
                delete next[key];
                change(next);
              }}><X size={15} /></button>
            </div>
          ))}
          <button type="button" className="button compact" disabled={variable && entries.length >= 12} onClick={() => {
            const prefix = variable ? 'value' : 'field';
            let index = entries.length + 1;
            while (Object.hasOwn(map, prefix + index)) index++;
            change({ ...map, [prefix + index]: '' });
          }}>
            {variable ? 'Добавить переменную' : 'Добавить поле'}
          </button>
        </div>
        {hint}
      </div>
    );
  }
  return (
    <label className="field">{field.label}
      <input value={String(value ?? '')} onChange={(event) => change(event.target.value)} />
      {hint}
    </label>
  );
}
