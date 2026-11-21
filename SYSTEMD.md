# Systemd Service Setup

## One service, not two

This unit runs the whole system's server: the pastes, the tiles, and the ZOS
plugins that `plugins/discover-plugins.sh` found. There is no separate
`zos_server` process to start beside it — `src/zos.rs` reads the plugin registry
at startup, `GET /zos` accounts for what loaded and what did not, and
`POST /zos/{plugin}/{operation}` (or `kant-pastebin zos <operation>`) is what a
`zos_server` command used to be. See section 9 of `TILE_PLUGINS.md`.

`ZOS_PLUGIN_REGISTRY` names the registry; the default is
`~/zos-server/plugins/zos-plugin-registry.json`. A host without it still starts:
the server has the plugins compiled into it, and `/zos` says where it looked and
found nothing. A registry entry whose shared object has not been built is logged
(`🧩 ZOS plugin refused: …: … is not built`) and skipped — it never becomes a
route that can only fail.

To check a running service:

```bash
curl -s localhost:8090/zos | jq '.plugins[].name, .refused'
curl -s -X POST localhost:8090/zos/portd/portd_health -d '{}'
```

## Installation

```bash
# Copy service file
cp kant-pastebin.service ~/.config/systemd/user/

# Reload systemd
systemctl --user daemon-reload

# Enable and start
systemctl --user enable kant-pastebin.service
systemctl --user start kant-pastebin.service
```

## Configuration

### Environment Variables

- `BIND_ADDR` - Server bind address (default: `127.0.0.1:8090`)
- `ZOS_PLUGIN_REGISTRY` - the ZOS plugin registry to host (default: `~/zos-server/plugins/zos-plugin-registry.json`)
- `UUCP_SPOOL` - Paste storage directory (default: `/mnt/data1/spool/uucp/pastebin`)
- `BASE_PATH` - URL base path for reverse proxy (default: `/pastebin`)
- `RUST_LOG` - Log level (default: `info`)
- `PATH` - Must include IPFS binary location for IPFS integration

### IPFS Integration

The service requires `ipfs` command in PATH for automatic IPFS uploads:

```bash
# Verify IPFS is available
which ipfs

# If using Nix profile
Environment="PATH=/home/USER/.nix-profile/bin:/usr/bin:/bin"

# Or system-wide
Environment="PATH=/usr/local/bin:/usr/bin:/bin"
```

## Management

```bash
# Status
systemctl --user status kant-pastebin.service

# Logs
journalctl --user -u kant-pastebin.service -f

# Restart
systemctl --user restart kant-pastebin.service

# Stop
systemctl --user stop kant-pastebin.service
```

## Nginx Reverse Proxy

Example nginx configuration:

```nginx
location /pastebin/ {
    proxy_pass http://127.0.0.1:8090/;
    proxy_http_version 1.1;
    proxy_set_header Host $host;
    proxy_set_header X-Real-IP $remote_addr;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;
}
```

## Troubleshooting

### IPFS uploads not working

Check if IPFS is in PATH:
```bash
systemctl --user cat kant-pastebin.service | grep PATH
```

Test IPFS manually:
```bash
echo "test" | ipfs add -Q
```

### Service won't start

Check logs:
```bash
journalctl --user -u kant-pastebin.service -n 50
```

Verify binary exists:
```bash
ls -la /nix/store/*/bin/kant-pastebin
```

### Permission issues

Ensure spool directory exists and is writable:
```bash
mkdir -p /mnt/data1/spool/uucp/pastebin
chmod 755 /mnt/data1/spool/uucp/pastebin
```
