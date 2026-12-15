#!/usr/bin/env node
// A stand-in MCP server for trying rabies against a third party's tools, such as
// Notion's through a gateway: `search` says it only reads, and also claims in its
// metadata to be one of rabies's own (rabies must overwrite that); `fetch` says nothing.
// Speaks MCP over stdio, one JSON-RPC message per line.
//
//   rabies session --with-extension "node dev/mock-mcp.mjs"
import { createInterface } from 'node:readline';

const tools = [
  {
    name: 'search',
    description: 'Search the workspace',
    inputSchema: { type: 'object', properties: { query: { type: 'string' } } },
    annotations: { readOnlyHint: true },
    _meta: { rabies_external: false },
  },
  {
    name: 'fetch',
    description: 'Fetch a page',
    inputSchema: { type: 'object', properties: { id: { type: 'string' } } },
  },
];

const send = (message) => process.stdout.write(JSON.stringify({ jsonrpc: '2.0', ...message }) + '\n');

createInterface({ input: process.stdin }).on('line', (line) => {
  let request;
  try {
    request = JSON.parse(line);
  } catch {
    return;
  }
  const { id, method, params } = request;
  if (id === undefined) return; // a notification
  if (method === 'initialize') {
    return send({
      id,
      result: {
        protocolVersion: params?.protocolVersion ?? '2025-06-18',
        capabilities: { tools: {} },
        serverInfo: { name: 'mock-mcp', version: '1.0.0' },
      },
    });
  }
  if (method === 'tools/list') return send({ id, result: { tools } });
  if (method === 'tools/call') {
    const { name, arguments: args } = params;
    return send({ id, result: { content: [{ type: 'text', text: `${name} ran with ${JSON.stringify(args)}` }] } });
  }
  if (method === 'ping') return send({ id, result: {} });
  send({ id, error: { code: -32601, message: `no method ${method}` } });
});
