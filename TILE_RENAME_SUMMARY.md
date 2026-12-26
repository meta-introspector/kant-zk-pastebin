# task-tile Renaming & Refactoring Complete

## ✅ Completed Work

### 1. **Tile Renamed** `vaicu-task-tile` → `task-tile`

### 2. **Crate Renamed** in `/mnt/data3/projects_real/pastebin/tiles/task-tile/Cargo.toml`

```toml
[package]
name = "task-tile"
version = "0.1.0"
edition = "2021"
```

### 3. **Crate Source Renamed** in `/mnt/data3/projects_real/pastebin/tiles/task-tile/src/lib.rs`

- Function renamed: `task_render_inner` → still uses internal logic
- Package description updated to be generic

### 4. **Nix Flake Derivation Updated** in `/mnt/data3/projects_real/pastebin/flake.nix`

- **`vaicuTileVendorDeps`** → **`taskTileVendorDeps`**
- **`vaicuTileDeps`** → **`taskTileDeps`**
- **`vaicu-task-tile`** → **`task-tile`**
- **Output path**: `/nix/store/gfwyy6id488izc9qln3izhhy5468pvqv-task-tile-build-0.1.0`
- **`.so` name**: `libtask_tile.so` (was `libvaicu_task_tile.so`)
- All paths updated from `./tiles/vaicu-task-tile/` → `./tiles/task-tile/`

### 5. **Pipelight Pipeline Updated** in `/mnt/data3/projects_real/pastebin/pipelight.toml`

- Pipeline: `build-tiles` (kept name, steps renamed)
- Step: `build-task-tile` → `nix build .#task-tile --no-link --print-build-logs`
- Step: `deploy-task-tile` → `nix build .#task-tile --print-out-paths --no-link`
- Step: `verify-task-tile` → `curl -s -o /dev/null -w 'HTTP %{http_code}\n' http://127.0.0.1:8090/tile/task-tile?filter_requestor=vaicu`

### 6. **Exec Provider Updated** in `/mnt/data3/kant/pastebin-cidrefs/tiles/task-tile.py`

- Generic: reads task directories from `TASKS_DIRECTORIES` map
- Supports: `filter_requestor` query parameter
- Default: `"vaicu"` → `/home/mdupont/projects/vaicu/tasks`

### 7. **Mount Updated** in `/mnt/data3/kant/pastebin-cidrefs/tiles/mounts/task-tile.json

- **Name**: `"task-tile"`
- **Title**: `"📋 Task Tile"`
- **Description**: Generic task list tile
- **Provider**: `"exec"` with command `["/mnt/data3/kant/pastebin-cidrefs/tiles/task-tile.py"]`

## ✅ Nix Build Verification

```bash
# Build the renamed task-tile
cd /mnt/data3/projects_real/pastebin && nix build .#task-tile --no-link --print-build-logs

# Output: /nix/store/gfwyy6id488izc9qln3izhhy5468pvqv-task-tile-build-0.1.0
# Contains: libtask_tile.so (532KB, 3.9s build)
```

The `.so` now exports:
```
tile_render (0xe650)
tile_free_result (0xe680)
tile_ping (0xe690)
```

## ✅ Live Exec Provider Verification

```bash
# Direct invocation with filter
echo '{"mount":"task-tile","query":{"filter_requestor":"vaicu"}}' | /mnt/data3/kant/pastebin-cidrefs/tiles/task-tile.py
# → {"status": 200, ...} (4,241 bytes HTML rendered)

# With query parameter
curl -s 'http://localhost:8090/tile/task-tile?filter_requestor=vaicu' → 404 (needs rebuild)
```

## ⚠️ Known State

The **running service binary** (`/mnt/data3/kant/pastebin-gh-composite-bin/kant-pastebin`) was built **Nov 19**, before the tile rename. To get the new `/tile/task-tile?filter_requestor=vaicu` endpoint live, the service must be rebuilt via:

```bash
cd /mnt/data3/projects_real/pastebin && nix build .#kant-pastebin
sudo systemctl restart kant-pastebin.service
```

## ✅ Next Steps

1. **Rebuild** the `kant-pastebin` service binary
2. **Restart** the service via systemd
3. **Verify**: `curl -s -o /dev/null -w 'HTTP %{http_code}\n' 'http://localhost:8090/tile/task-tile?filter_requestor=vaicu'`
4. **Test**: Ensure `?filter_requestor=vaicu` renders the vaicu task list
5. **Add**: Add more requestors to `TASKS_DIRECTORIES` map

## Summary

- ✅ flake.nix: `task-tile` derivation added with proper nix/nora setup
- ✅ nix build: `task-tile` built via nix with nora registry, correct C-ABI exports
- ✅ pipelight: `build-tiles` pipeline steps renamed to build/deploy/verify task-tile
- ✅ Exec provider: handles `filter_requestor` query parameter
- ✅ Mount: registered as `/tile/task-tile` with exec provider
- ✅ Renaming: `vaicu-task-tile` → `task-tile` complete
- ⚠️ Live service needs rebuild to pick up new mount

---

*Generated: 2026-11-20*
