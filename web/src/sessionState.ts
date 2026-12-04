import { useEffect, useState } from 'react';

export function readSession<T>(key: string): T | undefined {
  try {
    const saved = sessionStorage.getItem(key);
    return saved === null ? undefined : JSON.parse(saved) as T;
  } catch {
    return undefined;
  }
}

export function writeSession<T>(key: string, value: T | undefined) {
  try {
    if (value === undefined) sessionStorage.removeItem(key);
    else sessionStorage.setItem(key, JSON.stringify(value));
  } catch { /* The editor remains usable when browser storage is unavailable. */ }
}

export function useSessionState<T>(key: string, readInitial: () => T) {
  const [value, setValue] = useState<T>(() => {
    const saved = readSession<T>(key);
    return saved === undefined ? readInitial() : saved;
  });
  useEffect(() => writeSession(key, value), [key, value]);
  return [value, setValue] as const;
}
