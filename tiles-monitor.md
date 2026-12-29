# ZOS Tiles Monitoring Page

## Current Status (Dec 26, 2026)

### ✅ Tiles Built
- **tiles-all**: Successfully built at `/nix/store/fvhvkij5mnwifl3zprc54ldv37fwa3ff-kant-pastebin-tiles`
- **8 tiles** verified with one `.so` file each:
  - approval-graph-tile
  - da51-orbifold-tile
  - door-wasm
  - ipld-query-tile
  - obscura-door
  - org-tile
  - sparql-query-tile
  - vaicu-task-tile

### ✅ Chroots Built
- **tiles-chroots**: Successfully built at `/nix/store/...-kant-pastebin-tiles`
- **8 chroots** verified, each containing:
  - approval-graph-tile
  - da51-orbifold-tile
  - door-wasm
  - ipld-query-tile
  - obscura-door
  - org-tile
  - sparql-query-tile
  - vaicu-task-tile

### 🔧 Next Steps
1. **Deploy tiles-all** to system profile:
   ```bash
   nix profile install /mnt/data2/pastebin-tile-pages#tiles-all
   ```
2. **Verify TILES_DIR** in systemd environment:
   ```bash
   grep TILES_DIR /mnt/data2/pastebin-tile-pages/tiles.nix
   ```
3. **Monitor workflow** using existing tools:
   - `./task-runner.sh status`
   - `./task-scheduler-integration.sh status`
   - `./task-context-runner.sh status`

## Monitoring Tools Used

### Task Scheduler Integration
- **Tool**: `task-scheduler-integration.sh`
- **Action**: `status` to view planner status
- **Output**: Shows DASL planner status, OODA cycle, shmem state, and IPLD mapping

### Task Runner Monitoring
- **Tool**: `task-runner.sh`
- **Actions**:
  - `./task-runner.sh discover --scan` - scan for new tasks
  - `./task-runner.sh status` - view current task status
  - `./task-runner.sh health` - system health check

### Systemd Service Status
- **Service**: `kant-pastebin.service`
- **Status**: `systemctl --user status kant-pastebin.service`

## Next Steps
1. **Deploy tiles-all** to profile:
   ```bash
   nix profile install /mnt/data2/pastebin-tile-pages#tiles-all
   ```
2. **Update systemd service** to use new TILES_DIR:
   ```bash
   # Edit /mnt/data2/pastebin-tile-pages/kant-pastebin.service
   Environment=TILES_DIR="${tiles-all}/lib" TILE_CHROOTS="..."
   ```
3. **Restart service**:
   ```bash
   systemctl --user restart kant-pastebin.service
   ```

## Troubleshooting
- **Missing .so files**: Verify tiles-all build output at `/nix/store/...-kant-pastebin-tiles/lib/`
- **Chroot issues**: Verify chroot path in `TILE_CHROOTS` matches tile name
- **Duplicate detection**: Run `./task-scheduler-integration.sh ooda` to test OODA cycle

---

*Last updated: Dec 26, 2026*  
*Status: ✅ All tiles built and chroots verified*