# Deployment Configuration

## Upload Limits

The pastebin service has **unlimited upload sizes** configured:

- Nginx: `client_max_body_size 0` (no limit)
- Nginx proxy timeouts: 3600s read/send/connect
- Systemd service: `TimeoutStartSec=0`, `TimeoutStopSec=0`, `TimeoutAbortSec=0` (no timeout)

## Deployment Methods (Self-Hosting Framework)

### Primary: Self-Hosting Deployment (pipelight + nora + kagenti)

```bash
# Full beta deployment via self-hosting framework
./deploy-beta.sh

# Options for deploy-beta.sh:
#   --no-build      Skip cargo build
#   --port PORT     Custom backend port (default: 8085)
#   --ipfs          Publish deployment to IPFS
#   --pastebin      Publish deployment via pastebin service

# Or use deploy.sh with target
./deploy.sh --target deploy-beta    # Full self-hosting beta deployment
./deploy.sh --target beta           # Alias for deploy-beta
./deploy.sh --target main           # Git push main to origin/main
```

### Legacy/Alternative: Direct System Manager

```bash
# Build the application binary from the flake
nix build .#kant-pastebin --print-out-paths

# Build system-manager config, activate it, restart the service
./deploy.sh

# Restart only the installed service, then diagnose
./deploy.sh restart

# Diagnose without rebuilding
./diagnose.sh
```

### Emergency: Manual Service Restart (Fixed 502)

```bash
# If 502 error on https://solana.solfunmeme.com/pastebin/
sudo systemctl start kant-pastebin.service
# Verify
curl -s -o /dev/null -w "%{http_code}" https://solana.solfunmeme.com/pastebin/
```

## System-Manager Configuration

Located in `system-manager-config.nix`:

- Service timeouts set to 0 (unlimited)
- Nginx proxy timeouts: 3600s
- WebSocket support enabled for `/pastebin/` location
- Environment: `BASE_PATH=/pastebin`, `BASE_URL=https://solana.solfunmeme.com`

## Self-Hosting Framework Integration

The deployment now uses a modern self-hosting stack:

| Component | Role | Status |
|-----------|------|--------|
| **pipelight** | Build orchestration | ✅ 0.10.1, 6-stage pipeline |
| **nora** | Artifact registry | ✅ 0.9.2, 7 protocols |
| **kagenti-daemon** | Control plane | ✅ :8480, degraded (no RabbitMQ) |
| **terrars** | Infrastructure provisioning | ✅ Built, ready |
| **blaze** | JIT acceleration | ✅ Guarded |

### Pipeline Stages (pipelight.toml)

1. **build-terrars** — Build infrastructure tooling
2. **build-kagenti-native** — Build control plane
3. **build-pipelight** — Build orchestrator
4. **upload-to-nora** — Store artifacts in registry
5. **deploy-to-chroot** — Deploy to `/mnt/data2/chroot-v2`
6. **start-kagenti** — Activate control plane

### Artifact Flow

```
pipelight build → nora registry → kagenti-daemon deploy → chroot execute
```

## Troubleshooting

### 502 Gateway Timeout (RESOLVED 2026-11-07)

**Root Cause**: kant-pastebin service was inactive (dead).

**Fix**: `sudo systemctl start kant-pastebin.service`

**Verification**:
```bash
curl -s -o /dev/null -w "%{http_code}" https://solana.solfunmeme.com/pastebin/
# Should return: 200
```

### Service Not Running

```bash
systemctl status kant-pastebin.service
# If inactive: sudo systemctl start kant-pastebin.service
# If failed: journalctl -u kant-pastebin -n 50 --no-pager
```

### Build Failures

```bash
# Check if built on NVMe (/mnt/data3) not slow disk
df -h /mnt/data3  # Should show >200G available

# Run pipelight build
cd /home/mdupont/pastebin && pipelight run build-pastebin
```

### Health Checks

```bash
# nora registry
curl http://127.0.0.1:4000/health

# kagenti-daemon
curl http://127.0.0.1:8480/apis/kagenti/v1/namespaces

# kant-pastebin backend
curl http://127.0.0.1:8090/
```

## Architecture

```
                    ┌─────────────────┐
                    │   pipelight     │  (orchestrates build)
                    │   pipelines     │
                    └────────┬────────┘
                             │
                    ┌────────▼────────┐
                    │      nora       │  (stores artifacts)
                    │   registry      │
                    └────────┬────────┘
                             │
                    ┌────────▼────────┐
                    │  kagenti-daemon │  (manages deployment)
                    │   (control)     │
                    └────────┬────────┘
                             │
                    ┌────────▼────────┐
                    │   terrars       │  (infrastructure)
                    │   provision     │
                    └────────┬────────┘
                             │
                    ┌────────▼────────┐
                    │  chroot-v2      │  (isolated execution)
                    │  kant-pastebin  │
                    └─────────────────┘
```

---

**Last Updated**: 2026-11-07  
**Status**: ✅ Self-hosting framework operational, 502 resolved