/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

// WebSocket upgrades with cookies fail when the Origin header and the server public URL differ. The server can accept an upgrade with no Origin header. The dev backend public URL can differ from both localhost ports. The proxy must remove the header only on a WebSocket upgrade.
export default {
  '/api': {
    target: 'http://localhost:3000',
    secure: false,
    changeOrigin: true,
    ws: true,
    headers: { origin: 'http://localhost:3000' },
    configure: (proxy) => proxy.on('proxyReqWs', (proxyRequest) => proxyRequest.removeHeader('origin')),
  },
};
