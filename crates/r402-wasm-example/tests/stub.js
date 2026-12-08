import http from 'node:http';

const servers = new Map();

function answer(config, method, params) {
  if (method === 'eth_chainId') return config.chainId ?? '0x1';
  if (method === 'eth_blockNumber') return '0x2a';
  if (method === 'eth_sendRawTransaction') return `0x${'00'.repeat(32)}`;
  if (method === 'getGenesisHash') return config.genesis ?? 'EtWTRABZaYq6iMfeYKouRu166VU2xqa1111111111111';
  if (method === 'getBlockHeight') return 55;
  if (method === 'sendTransaction') return config.signature ?? '';
  return null;
}

export function startServer(configText) {
  const config = JSON.parse(configText);
  const state = { methods: [], failures: config.failures ?? 0 };
  const server = http.createServer((req, res) => {
    const chunks = [];
    req.on('data', (chunk) => chunks.push(chunk));
    req.on('end', () => {
      let rpc = {};
      try {
        rpc = JSON.parse(Buffer.concat(chunks).toString('utf8'));
      } catch {
        rpc = {};
      }
      const method = typeof rpc.method === 'string' ? rpc.method : '';
      state.methods.push(method);
      const identity = method === 'eth_chainId' || method === 'getGenesisHash';
      const respond = () => {
        let status = 200;
        let payload;
        if (!identity && state.failures > 0) {
          state.failures -= 1;
          status = 500;
          payload = { error: 'retryable failure' };
        } else {
          payload = {
            jsonrpc: '2.0',
            id: rpc.id ?? 1,
            result: answer(config, method, rpc.params ?? []),
          };
        }
        const body = Buffer.from(JSON.stringify(payload));
        res.writeHead(status, {
          'content-type': 'application/json',
          'content-length': body.length,
          connection: 'close',
        });
        res.end(body);
      };
      if (config.delayMs) {
        setTimeout(respond, config.delayMs);
      } else {
        respond();
      }
    });
  });
  return new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const port = server.address().port;
      servers.set(port, { server, state });
      resolve(String(port));
    });
  });
}

export function stopServer(port) {
  const entry = servers.get(port);
  if (!entry) return Promise.resolve();
  servers.delete(port);
  return new Promise((resolve) => entry.server.close(() => resolve()));
}

export function methods(port) {
  return JSON.stringify(servers.get(port)?.state.methods ?? []);
}
