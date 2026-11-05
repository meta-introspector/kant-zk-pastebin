# Pastebin Migration to Fast Drive - Summary

## Date: 2026-11-02

## Objective
Migrate kant-pastebin from slow storage (`/mnt/data1`) to fast NVMe drive, while integrating PostgreSQL search service into Rust handlers.

## Key Changes Made

### 1. Search Service Integration (Rust → Python)
- **File**: `src/handlers.rs` - Updated `api_search` handler (line 3164)
- **Change**: Replaced local `index.jsonl` search with HTTP call to Python search service at `http://localhost:8086/search`
- **Dependencies Added**: `reqwest` (HTTP client), `urlencoding` (query encoding)

### 2. Search Endpoints
| Endpoint | Implementation | Data Source |
|----------|----------------|-------------|
| `/api/search?q=...` | Rust handler → Python service | PostgreSQL (full-text search) |
| `/api/cid-search?q=...` | Rust handler (direct) | PostgreSQL (cid_v0, cid_v1, ipfs_cid) |
| `/api/search-doc` | Rust handler (direct) | Tantivy index |
| `/search` | Python Flask service | PostgreSQL (tsvector) |
| `/ngram?q=...` | Python Flask service | PostgreSQL (ngram_index) |
| `/cid?cid=...` | Python Flask service | PostgreSQL |
| `/tags` | Python Flask service | PostgreSQL (paste_tags) |

### 3. Repository Migration
- **Source**: `/home/mdupont/pastebin` (slow HDD array: `/dev/md0` - 7.3T, 6.9T used)
- **Target**: `/mnt/data1/git/github.com/meta-introspector/kant-zk-pastebin-new` (fast NVMe: `/dev/nvme0n1p4` mounted at `/mnt/fast`)
- **Git Remote**: Pushed to `origin/feature/archive-select`

### 4. Commits
1. `10a6aa09` - Integrate Python search service into Rust handlers
2. `cf024289` - Fix compilation errors (cloned Vec, id borrow, i64 unwrap_or)

### 5. PostgreSQL Schema (Already Deployed)
```sql
Table: pastes
- id, title, description, content, size, timestamp, uucp_path
- cid_v0, cid_v1, witness, ipfs_cid
- search_vector (tsvector, generated from title + description)
- ngram_3_hash, ngram_4_hash (bigint arrays)

Tables: paste_tags, ngram_index, cid_occurrences, ipld_nodes
```

### 6. Python Search Service
- **File**: `postgres_search.py`
- **Port**: 8086
- **Status**: Running (PID 2526167)
- **Health**: `/health` → `{"status": "ok"}`
- **Test**: `/search?q=vaicu` → Returns 2 results with CIDs

### 7. Files Modified
```
Cargo.toml          - Added urlencoding dependency
src/handlers.rs     - Updated api_search to call Python service
src/main.rs         - Already had pg_pool for cid_search
src/db.rs           - PostgreSQL query helpers (new)
postgres_search.py  - Python Flask search service (new)
```

## Next Steps

1. **Build on fast drive**: `cd /mnt/data1/git/github.com/meta-introspector/kant-zk-pastebin-new && cargo build`
2. **Deploy systemd service** pointing to new binary location
3. **Update nginx config** to proxy to new service port
4. **Restart Python search service** to bind to new environment
5. **Verify search endpoints** work via beta deployment URL

## Service Architecture

```
Client → nginx (8085) → kant-pastebin (8090)
                        ├── /api/search → Python search (8086) → PostgreSQL
                        ├── /api/cid-search → PostgreSQL (direct)
                        └── /api/search-doc → Tantivy index
```

## Verification Commands
```bash
# Test Python search
curl http://localhost:8086/search?q=vaicu

# Test Rust API (after build)
curl http://localhost:8090/api/search?q=vaicu

# Test CID search
curl "http://localhost:8090/api/cid-search?q=bafybeicdjeq3makcafpgychn2a2iodbipxj74onefdafhhwvqyjrnk2mrq"
```
## Migration to ~/experiments (2026-11-02 16:20)

- **New build location**: `~/experiments/kant-zk-pastebin-new`
- **Source**: Cloned from `/home/mdupont/pastebin` (has all latest commits)
- **Branch**: `feature/archive-select`
- **Next**: Build here with `cargo build`
