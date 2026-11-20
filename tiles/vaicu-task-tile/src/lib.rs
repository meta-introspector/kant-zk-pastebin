// vaicu-task-tile — Task list tile for the vaicu project
// Exports C-ABI functions for dynamic loading: tile_render, tile_free_result, tile_ping

use std::ffi::{CStr, CString};
use std::os::raw::c_char;

/// Render the tile view information as HTML + metadata about the vaicu tasks.
/// Input: null-terminated string (ignored in this implementation).
fn tile_render_inner(_input: &str) -> Result<String, String> {
    let tasks = serde_json::json!([
        {
            "id": "vaicu-lean-integration-engineer",
            "priority": "P1-CRITICAL",
            "area": "Lean4 integration, adversarial verification, provenance",
            "repo": "kant-zk-pasteb",
            "scope": "Comprehensive provenance analysis and adversarial verification of Lean4 artifacts",
            "status": "OPEN"
        },
        {
            "id": "vaicu-f5-ds9-adversarial-audit",
            "priority": "P0-CRITICAL",
            "area": "Security audit, adversarial testing, pastebin PR review",
            "repo": "kant-zk-pasteb PR #22",
            "scope": "Independent adversarial audit of PR #22, findings C4-C13",
            "status": "OPEN"
        },
        {
            "id": "vaicu-proof-engine-verification",
            "priority": "P1-CRITICAL",
            "area": "Proof engine integration, task console automation",
            "repo": "kant-zk-pasteb task console",
            "scope": "Machine-readable proofs.json for Task Console, 17 isolated tests across 3 crates",
            "status": "OPEN"
        },
        {
            "id": "vaicu-d51-multiattractor-verification",
            "priority": "P1-CRITICAL",
            "area": "Formal verification, Lean4, DA51 protocol",
            "repo": "erdfa-publish",
            "scope": "DA51 MultiAttractor / SSP formal verification (2/2 rebuilds, 15/15 theorems)",
            "status": "OPEN"
        },
        {
            "id": "vaicu-sheaf-consensus-protocol",
            "priority": "P1-CRITICAL",
            "area": "Formal proof theory, sheaf gluing axiom",
            "repo": "lean-worker (commit 5739532)",
            "scope": "Machine-checked proof of sheaf gluing axiom (glue_unique fully proved)",
            "status": "OPEN"
        },
        {
            "id": "vaicu-erdfa-publish-prs",
            "priority": "P0-CRITICAL",
            "area": "DA51 protocol, semantic witness, Rust/WASM integration",
            "repo": "erdfa-publish (PRs #4, #5, #6)",
            "scope": "Three Draft PRs with 40/40 tests passing",
            "status": "OPEN"
        },
        {
            "id": "vaicu-zos-security-audit",
            "priority": "P1-CRITICAL",
            "area": "Security audit, formal verification, ZOS based on",
            "repo": "zos-formal-audit (PR #5)",
            "scope": "Pastebin sandbox security hardening, 28/28 regression tests",
            "status": "OPEN"
        },
        {
            "id": "vaicu-sfm-data-layer",
            "priority": "P1-HIGH",
            "area": "Data pipeline, Cloudflare Workers, D1 database",
            "repo": "sfm-cf-indexer",
            "scope": "SFM CF Indexer data layer and dashboard",
            "status": "OPEN"
        },
        {
            "id": "vaicu-claudetwin-build-fix",
            "priority": "P0-CRITICAL",
            "area": "Build system, PR #18, Claudetwin integration",
            "repo": "lean-worker (PR #18)",
            "scope": "Build unblocked (Claudetwin), 40/40 tests pass",
            "status": "OPEN"
        },
        {
            "id": "vaicu-pr20-declaredaxioms-security",
            "priority": "P0-CRITICAL",
            "area": "Lean-worker security",
            "repo": "lean-worker (PR #20)",
            "scope": "Security fix (getModuleIdxFor? -> getModuleIdx? in declaredAxioms)",
            "status": "OPEN"
        },
        {
            "id": "vaicu-c25-r2-reference-spoof",
            "priority": "P1",
            "area": "lean-worker validation",
            "repo": "lean-worker (PR #19)",
            "scope": "C25_R2 reference-spoof validation",
            "status": "OPEN"
        },
        {
            "id": "vaicu-sfm-cf-indexer-prove-500-fix",
            "priority": "P0-CRITICAL",
            "area": "sfm-cf-indexer (Helius RPC timeout)",
            "repo": "sfm-cf-indexer (PR #1)",
            "scope": "/api/prove 500 fix for sfm-cf-indexer",
            "status": "OPEN"
        }
    ]);

    let mut cards = String::new();
    for t in tasks.as_array().unwrap() {
        let priority_class = match t["priority"].as_str().unwrap() {
            "P0-CRITICAL" => "p0",
            "P1-CRITICAL" => "p1",
            _ => "p2",
        };
        cards.push_str(&format!(r#"
        <div class="task-card {priority_class}">
            <h3>{id}</h3>
            <div class="meta">
                <span class="priority {priority_class}">{priority}</span>
                <span class="area">{area}</span>
                <span class="repo">{repo}</span>
            </div>
            <p>{scope}</p>
            <div class="status">{status}</div>
        </div>"#,
            id = t["id"].as_str().unwrap(),
            priority = t["priority"].as_str().unwrap(),
            priority_class = priority_class,
            area = t["area"].as_str().unwrap(),
            repo = t["repo"].as_str().unwrap(),
            scope = t["scope"].as_str().unwrap(),
            status = t["status"].as_str().unwrap(),
        ));
    }

    let html = format!(r#"<div class="vaicu-tasks-tile">
        <h1>vaicu Task List</h1>
        <p class="subtitle">12 tasks from /mnt/data3/pastebin-spool/ representing lead Lean4 integration engineer and adversarial verifier work</p>
        <div class="tasks">{cards}</div>
        <div class="footer">
            <p>Tasks coordinated via pastebin runner-api: <code>http://localhost:8085/api/tasks</code></p>
            <p>Last updated: 2026-11-16</p>
        </div>
    </div>"#, cards = cards);

    let result = serde_json::json!({
        "html": html,
        "title": "vaicu Task List",
        "headlines": [
            "12 vaicu tasks ready for coordination",
            "P0-CRITICAL: 5 tasks (f5-ds9-audit, erdfa-prs, claudetwin-build-fix, pr20, sfm-indexer)",
            "P1-CRITICAL: 6 tasks (integration-engineer, proof-engine, d51, sheaf, zos-audit, claudetwin)",
            "P1-HIGH: 1 task (sfm-data-layer)",
        ],
        "meta": {
            "title": "vaicu Task List",
            "task_count": "12",
            "source": "vaicu spool (20260924-20261114)",
            "runner_api": "http://localhost:8085/api/tasks",
        },
    });

    Ok(result.to_string())
}

// ── C-ABI exports for dynamic loading ─────────────────────────────

/// Render the tile. Returns JSON string (caller must free via tile_free_result).
/// Input: null-terminated string (ignored in this implementation).
#[no_mangle]
pub extern "C" fn tile_render(input: *const c_char) -> *mut c_char {
    let input_str = if input.is_null() {
        ""
    } else {
        let c_str = unsafe { CStr::from_ptr(input) };
        c_str.to_str().unwrap_or("")
    };

    match tile_render_inner(input_str) {
        Ok(output) => CString::new(output).unwrap().into_raw(),
        Err(e) => CString::new(format!(r#"{{\"error\":\"{}\"}}"#, e))
            .unwrap()
            .into_raw(),
    }
}

/// Free memory allocated by tile_render.
/// Hand the host a buffer inside this module's memory to write the input into.
///
/// A dlopen'd caller hands over a pointer into its own address space, which
/// means nothing to a wasm module: pointers are offsets into this module's
/// linear memory. So a tile that can be loaded as wasm exports an allocator, the
/// host writes the NUL-terminated input at the returned offset, and calls
/// `tile_render` with it. `len` includes the terminator, so it is never zero.
#[no_mangle]
pub extern "C" fn tile_alloc(len: usize) -> *mut u8 {
    let mut buf: Vec<u8> = Vec::with_capacity(len);
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr
}

/// Give back a buffer from `tile_alloc`, once the host is done with it.
#[no_mangle]
pub extern "C" fn tile_dealloc(ptr: *mut u8, len: usize) {
    if !ptr.is_null() && len > 0 {
        unsafe {
            drop(Vec::from_raw_parts(ptr, 0, len));
        }
    }
}

#[no_mangle]
pub extern "C" fn tile_free_result(ptr: *mut c_char) {
    if !ptr.is_null() {
        unsafe {
            let _ = CString::from_raw(ptr);
        }
    }
}

/// Health check — returns 1 if tile is operational.
#[no_mangle]
pub extern "C" fn tile_ping() -> i32 {
    1
}