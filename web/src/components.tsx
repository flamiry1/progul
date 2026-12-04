import { type AriaAttributes, cloneElement, isValidElement, type ReactNode, useEffect, useId, useLayoutEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { Check, ChevronDown, CircleAlert, CircleCheck, History, LoaderCircle, X } from 'lucide-react';
import { api, type Draft, type Fields, message } from './api';

export function Field({ label, children, hint }: { label: string; children: ReactNode; hint?: string }) {
  const labelId = useId();
  const hintId = labelId + '-hint';
  const control = isValidElement<AriaAttributes>(children)
    ? cloneElement(children, { 'aria-labelledby': labelId, ...(hint ? { 'aria-describedby': hintId } : {}) })
    : children;
  const Wrapper = isValidElement(children) && children.type === Dropdown ? 'div' : 'label';
  return <Wrapper className="field"><span id={labelId}>{label}</span>{control}{hint && <small id={hintId}>{hint}</small>}</Wrapper>;
}

export type Choice = { value: string | number; label: string; group?: string; disabled?: boolean };

export function Dropdown({ value, choices, onChange, disabled, search, allowCustom, placeholder = 'Выбрать', ...aria }: Pick<AriaAttributes,
  'aria-label' | 'aria-labelledby' | 'aria-describedby'> & {
  value: string | number; choices: Choice[]; onChange: (value: string) => void; disabled?: boolean;
  search?: boolean; allowCustom?: boolean; placeholder?: string;
}) {
  const id = useId();
  const anchor = useRef<HTMLButtonElement>(null);
  const popup = useRef<HTMLDivElement>(null);
  const filter = useRef<HTMLInputElement>(null);
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState('');
  const [index, setIndex] = useState(-1);
  const [position, setPosition] = useState({ left:0, edge:0, width:0, height:0, above:false });
  const selected = String(value);
  const label = choices.find((choice) => String(choice.value) === selected)?.label || selected || placeholder;
  const term = query.trim();
  const matches = choices.filter((choice) => !term || (choice.label + ' ' + choice.value).toLowerCase().includes(term.toLowerCase()));
  if (allowCustom && term && !choices.some((choice) => String(choice.value) === term)) {
    matches.push({value:term, label:'Использовать ' + term});
  }

  function show(last = false) {
    setQuery('');
    const current = choices.findIndex((choice) => !choice.disabled && String(choice.value) === selected);
    const enabled = choices.flatMap((choice,i) => choice.disabled ? [] : [i]);
    const first = (last ? enabled.at(-1) : enabled[0]) ?? -1;
    setIndex(current < 0 ? first : current);
    setOpen(true);
  }

  function close(restore = false) {
    setOpen(false);
    if (restore) anchor.current?.focus();
  }

  function choose(choice?: Choice) {
    if (!choice || choice.disabled) return;
    close(true);
    onChange(String(choice.value));
  }

  useLayoutEffect(() => {
    if (!open) return;
    if (disabled) { setOpen(false); return; }
    const place = () => {
      const rect = anchor.current?.getBoundingClientRect();
      if (!rect) return;
      const below = window.innerHeight - rect.bottom - 12;
      const above = rect.top - 12;
      const flip = below < 260 && above > below;
      const width = Math.min(Math.max(rect.width,search ? 280 : 180),window.innerWidth - 16);
      setPosition({left:Math.max(8,Math.min(rect.left,window.innerWidth - width - 8)),
        edge:flip ? window.innerHeight - rect.top + 4 : rect.bottom + 4,
        width,height:Math.max(0,Math.min(320,flip ? above : below)),above:flip});
    };
    const reposition = (event: Event) => {
      if (!(event.target instanceof Node) || !popup.current?.contains(event.target)) place();
    };
    place();
    (filter.current ?? document.getElementById(id))?.focus();
    window.addEventListener('resize',place);
    window.addEventListener('scroll',reposition,true);
    const outside = (event: Event) => {
      const target = event.target as Node;
      if (!popup.current?.contains(target) && !anchor.current?.contains(target)) close();
    };
    document.addEventListener('pointerdown',outside);
    document.addEventListener('focusin',outside);
    return () => {
      window.removeEventListener('resize',place);
      window.removeEventListener('scroll',reposition,true);
      document.removeEventListener('pointerdown',outside);
      document.removeEventListener('focusin',outside);
    };
  }, [open,disabled,search,id]);

  useLayoutEffect(() => {
    if (open) document.getElementById(id + '-' + index)?.scrollIntoView({block:'nearest'});
  }, [open,index,id]);

  return <>
    <button ref={anchor} className="dropdown-button" type="button" title={label} disabled={disabled}
      aria-haspopup="listbox" aria-expanded={open} aria-controls={open ? id : undefined}
      aria-label={aria['aria-label'] ? aria['aria-label'] + ': ' + label : undefined}
      aria-labelledby={aria['aria-labelledby'] ? aria['aria-labelledby'] + ' ' + id + '-value' : undefined}
      aria-describedby={aria['aria-describedby']} onClick={() => open ? close() : show()}
      onKeyDown={(event) => {
        if (!open && ['ArrowDown','ArrowUp'].includes(event.key)) { event.preventDefault(); show(event.key === 'ArrowUp'); }
      }}>
      <span id={id + '-value'}>{label}</span><ChevronDown size={15} aria-hidden="true"/>
    </button>
    {open && createPortal(<div ref={popup} className="dropdown-popup" tabIndex={-1} style={{
      left:position.left,width:position.width,maxHeight:position.height,
      ...(position.above ? {bottom:position.edge} : {top:position.edge}),
    }} onKeyDown={(event) => {
      if (event.key === 'Escape') { event.preventDefault(); event.stopPropagation(); close(true); return; }
      if (event.key === 'Tab') { close(true); return; }
      if (event.key === 'Enter' || (event.key === ' ' && !search)) {
        event.preventDefault();
        event.stopPropagation();
        choose(matches[index] ?? (term && matches.length === 1 ? matches[0] : undefined));
        return;
      }
      if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
        event.preventDefault();
        const step = event.key === 'ArrowDown' ? 1 : -1;
        for (let next = index < 0 && step < 0 ? matches.length - 1 : index + step;
          next >= 0 && next < matches.length; next += step) {
          if (!matches[next].disabled) { setIndex(next); break; }
        }
      }
    }}>
      {search && <input ref={filter} className="dropdown-search" role="combobox" aria-expanded="true" aria-controls={id}
        aria-activedescendant={index >= 0 ? id + '-' + index : undefined} aria-label="Поиск по списку"
        placeholder="Поиск…" value={query} onChange={(event) => { setQuery(event.target.value); setIndex(-1); }}/>}
      <div className="dropdown-list" id={id} role="listbox" aria-label={aria['aria-label'] ?? label}
        aria-labelledby={aria['aria-labelledby']} tabIndex={search ? undefined : -1}
        aria-activedescendant={!search && index >= 0 ? id + '-' + index : undefined}>
        {matches.map((choice,i) => {
          const active = String(choice.value) === selected;
          return <div key={choice.value} role="presentation">
            {choice.group && choice.group !== matches[i-1]?.group && <div className="dropdown-group">{choice.group}</div>}
            <div id={id + '-' + i} role="option" aria-selected={active} aria-disabled={choice.disabled}
              className={'dropdown-option' + (i === index ? ' focused' : '')}
              onMouseEnter={() => { if (!choice.disabled) setIndex(i); }}
              onMouseDown={(event) => event.preventDefault()} onClick={() => choose(choice)}>
              <span>{choice.label}</span>{active && <Check size={15} aria-hidden="true"/>}
            </div>
          </div>;
        })}
        {!matches.length && <div className="dropdown-group">Ничего не найдено</div>}
      </div>
    </div>,document.body)}
  </>;
}

export function Notice({ error, success, busy, busyText = 'Загрузка…' }: { error?: string; success?: string; busy?: boolean; busyText?: string }) {
  if (error) return <div className="notice error" role="alert"><CircleAlert size={17}/>{error}</div>;
  if (success) return <div className="notice success" role="status"><CircleCheck size={17}/>{success}</div>;
  if (busy) return <div className="notice" role="status"><LoaderCircle size={17} className="spin"/>{busyText}</div>;
  return null;
}

export function Empty({ children, action }: { children: ReactNode; action?: ReactNode }) {
  // С кнопкой блок становится обычной колонкой текста слева: кнопка не висит по центру.
  return <div className={'empty' + (action ? ' has-action' : '')}><p>{children}</p>{action}</div>;
}

export function Modal({ title, children, close }: { title: string; children: ReactNode; close: () => void }) {
  return <div className="modal-backdrop" onClick={close} onKeyDown={(e) => { if (e.key === 'Escape') close(); }}>
    <section className="modal" role="dialog" aria-modal="true" aria-label={title} onClick={(e) => e.stopPropagation()}>
      <div className="row between"><h2>{title}</h2><button className="icon" title="Закрыть" aria-label="Закрыть" autoFocus onClick={close}><X size={20}/></button></div>
      {children}
    </section>
  </div>;
}

export function HistoryButton({ draft, restore }: { draft: Draft; restore: (title: string, body: Fields) => void }) {
  const [entries, setEntries] = useState<Fields[] | null>(null);
  const [error, setError] = useState('');
  async function open() {
    setEntries([]);
    setError('');
    try { setEntries(await api('/drafts/' + draft.id + '/history')); }
    catch (error) { setError(message(error)); }
  }
  return <><button type="button" className="button ghost" onClick={open}><History size={17}/>История</button>
    {entries && <Modal title="Версии черновика" close={() => setEntries(null)}>
      <Notice error={error} busy={!entries.length && !error}/>
      <ul className="plain-list">{entries.map((entry) => <li key={entry.revision}>
        <div><strong>Версия {entry.revision}</strong><small>{new Date(entry.updated).toLocaleString('ru-RU')}</small></div>
        <button className="button" onClick={() => { restore(entry.title, entry.body); setEntries(null); }}>Открыть</button>
      </li>)}</ul>
    </Modal>}
  </>;
}
