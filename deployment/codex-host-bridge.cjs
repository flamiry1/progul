'use strict';

const { timingSafeEqual } = require('node:crypto');
const { spawn } = require('node:child_process');
const { readFileSync, mkdtempSync, rmSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join } = require('node:path');
const { createServer } = require('node:net');
const { StringDecoder } = require('node:string_decoder');

const config = JSON.parse(readFileSync(process.argv[2], 'utf8'));
const token = Buffer.from(readFileSync(config.token, 'utf8').trim());
const maxFrame = 2 * 1024 * 1024;
const maxImageData = Math.ceil(maxFrame / 3) * 4;
const maxPromptFrame = maxFrame + 8 * maxImageData;
const active = new Set();
const settings = new Set(['model', 'reasoning_effort', 'fast-mode', 'speed', 'service_tier']);

function frames(stream, accept, abort, limit = () => maxFrame) {
  const decoder = new StringDecoder('utf8');
  let pending = '';
  stream.on('data', (chunk) => {
    pending += decoder.write(chunk);
    let end;
    while ((end = pending.indexOf('\n')) >= 0) {
      if (end > limit()) return abort();
      const line = pending.slice(0, end);
      pending = pending.slice(end + 1);
      if (accept(line) === false) return;
    }
    if (pending.length > limit()) abort();
  });
}

const server = createServer((socket) => {
  if (active.size >= 6) return socket.destroy();
  active.add(socket);
  let child;
  let work;
  let initialized = false;
  let opened = false;
  let sessionRequest;
  let sessionId;
  socket.setTimeout(10_000, () => socket.destroy());
  socket.on('error', () => socket.destroy());
  socket.on('end', () => socket.destroy());
  socket.on('close', () => {
    active.delete(socket);
    child?.stdin.destroy();
    if (child?.pid) {
      try { process.kill(-child.pid, 'SIGTERM'); } catch {}
      setTimeout(() => { try { process.kill(-child.pid, 'SIGKILL'); } catch {} }, 1500).unref();
    }
    if (work) rmSync(work, { recursive: true, force: true });
  });

  const write = (stream, message) => {
    if (stream.destroyed || stream.writableLength > (stream === child?.stdin ? maxPromptFrame : maxFrame)) {
      socket.destroy();
      return false;
    }
    stream.write(JSON.stringify(message) + '\n');
  };
  function reject(id) {
    if (id !== undefined) write(socket, { jsonrpc: '2.0', id, error: { code: -32601, message: 'Method unavailable in the local Codex bridge' } });
  }
  frames(socket, (line) => {
    if (!child) {
      const prefix = 'progulki-acp/1 ';
      const supplied = Buffer.from(line.slice(prefix.length));
      if (!line.startsWith(prefix) || supplied.length !== token.length || !timingSafeEqual(supplied, token)) {
        socket.end('DENIED\n');
        return false;
      }
      work = mkdtempSync(join(tmpdir(), 'progulki-codex-'));
      child = spawn(config.node, [config.adapter], {
        cwd: work, detached: true, stdio: ['pipe', 'pipe', 'ignore'],
        env: {
          HOME: config.home, CODEX_HOME: config.codexHome, PATH: config.path,
          TMPDIR: tmpdir(), LANG: 'en_US.UTF-8', CODEX_PATH: config.cliWrapper,
          PROGULKI_HOST_CODEX_BIN: config.codex, INITIAL_AGENT_MODE: 'read-only',
        },
      });
      child.on('error', () => socket.destroy());
      child.stdin.on('error', () => socket.destroy());
      child.on('close', () => socket.end());
      socket.setTimeout(32 * 60 * 1000);
      socket.write('OK\n');
      frames(child.stdout, (data) => {
        let message;
        try { message = JSON.parse(data); } catch { socket.destroy(); return false; }
        if (message.method && message.id !== undefined) {
          if (message.method === 'session/request_permission') {
            write(child.stdin, { jsonrpc: '2.0', id: message.id, result: { outcome: { outcome: 'cancelled' } } });
          } else {
            write(child.stdin, { jsonrpc: '2.0', id: message.id, error: { code: -32601, message: 'Client tools are disabled' } });
          }
          return;
        }
        if (opened && message.id === sessionRequest && message.result) sessionId = message.result.sessionId;
        write(socket, message);
      }, () => socket.destroy());
      return;
    }

    let message;
    try { message = JSON.parse(line); } catch { socket.destroy(); return false; }
    if (!message || message.jsonrpc !== '2.0' || (message.id !== undefined
      && typeof message.id !== 'number' && typeof message.id !== 'string')) {
      socket.destroy();
      return false;
    }
    const { method, id, params } = message;
    let safe;
    if (method === 'initialize' && id !== undefined && !initialized) {
      initialized = true;
      safe = { protocolVersion: 1, clientCapabilities: {},
        clientInfo: { name: 'progulki', version: '0.1.0' } };
    } else if (method === 'session/new' && initialized && id !== undefined && !opened) {
      opened = true;
      sessionRequest = id;
      safe = { cwd: work, mcpServers: [] };
    } else if (sessionId && params?.sessionId === sessionId) {
      if (method === 'session/prompt' && id !== undefined && Array.isArray(params.prompt)) {
        const [text, ...images] = params.prompt;
        if (params.prompt.length <= 8 && line.length <= maxFrame
          && params.prompt.every((item) => item?.type === 'text' && typeof item.text === 'string')) {
          safe = { sessionId, prompt: params.prompt.map(({ text }) => ({ type: 'text', text })) };
        } else if (text?.type === 'text' && typeof text.text === 'string' && text.text.length <= maxFrame
          && images.length > 0 && images.length <= 8 && images.every((item) =>
            item?.type === 'image' && ['image/jpeg', 'image/png'].includes(item.mimeType)
            && typeof item.data === 'string' && item.data.length <= maxImageData && /^[A-Za-z0-9+/]+={0,2}$/.test(item.data))) {
          safe = { sessionId, prompt: [{ type: 'text', text: text.text },
            ...images.map(({ data, mimeType }) => ({ type: 'image', data, mimeType }))] };
        }
      } else if (method === 'session/set_config_option' && id !== undefined
        && settings.has(params.configId) && typeof params.value === 'string') {
        safe = { sessionId, configId: params.configId, value: params.value };
      } else if (method === 'session/cancel' && id === undefined) {
        safe = { sessionId };
      }
    }
    if (!safe) return reject(id);
    write(child.stdin, { jsonrpc: '2.0', id, method, params: safe });
  }, () => socket.destroy(), () => sessionId ? maxPromptFrame : maxFrame);
});

server.listen(4311, '127.0.0.1');
process.on('SIGTERM', () => {
  for (const socket of active) socket.destroy();
  server.close();
});
