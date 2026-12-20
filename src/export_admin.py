#!/usr/bin/env python3
"""
Web Admin Tile for ZOS - serves as a web UI to browse and manage ZOS exports.
Uses the existing pastebin file store and tiledock infrastructure.
"""

import cgi
import json
import os
import re
import sys
from urllib.parse import urlparse, parse_qs

# ==== CONFIGURATION ====
PASTE_DIR = "/mnt/data3/pastebin/spool-v2"
LOG_DIR = "/var/log"
STATS_FILE = "/tmp/zos_stats.json"
HTML_TEMPLATE = """
<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <title>ZOS Admin</title>
  <style>
    body {font-family: ui-sans-serif, system-ui, sans-serif; margin: 2rem; background:#0f1115; color:#e6e6e6;}
    h1 {font-size: 1.5rem; margin-bottom: .5rem;}
    .container {max-width: 1200px; margin: 0 auto;}
    .card {background:#1a1a1a; border:1px solid #2c3442; padding:1rem; margin:1rem 0; border-radius:6px;}
    .header {display:flex; justify-content:space-between; align-items:center; margin-bottom:1rem;}
    .btn {background:#16202e; color:#cfe4ff; border:none; padding:.4rem .8rem; border-radius:4px; cursor:pointer;}
    .btn:hover {background:#1d2c40;}
    .filter {margin:1rem 0;}
    table {width:100%; border-collapse:collapse; margin-top:1rem;}
    th, td {border:1px solid #2c3442; padding:.4rem; text-align:left;}
    th {background:#12151b; color:#8f98a6;}
    .status-published {color:#7fd88f;}
    .status-draft {color:#ff8f8f;}
    .status-unknown {color:#ffcc00;}
    .scan-pii {color:#ff8f8f;}
    .scan-entropy {color:#7fd88f;}
    .scan-encryption {color:#7fd88f;}
    .scan-redaction {color:#7fd88f;}
    .stats {margin-top:2rem; background:#1a1a1a; padding:1rem; border-radius:6px;}
  </style>
</head>
<body>
  <div class="container">
    <h1>ZOS Admin Panel</h1>
    <div class="header">
      <h2>Export Status</h2>
      <form method="get" action="/">
        <select name="filter" id="filter">
          <option value="">All</option>
          <option value="published" class="status-published">Published</option>
          <option value="draft" class="status-draft">Draft</option>
          <option value="unknown" class="status-unknown">Unknown</option>
        </select>
        <button type="submit" class="btn">Filter</button>
      </form>
    </div>

    <div class="container" id="paste-list">
      <!-- Paste list will be injected here -->
    </div>

    <div class="stats">
      <h3>Statistics</h3>
      <pre id="stats-content">Loading stats...</pre>
    </div>
  </div>

  <script>
    async function loadPasteList() {
      const url = new URL(window.location);
      const filter = url.searchParams.get('filter') || '';
      const resp = await fetch(`/api/pastes?filter=${encodeURIComponent(url.searchParams.get('filter'))}`);
      const data = await resp.json();
      const container = document.getElementById('paste-list');
      container.innerHTML = '';

      if (data.length === 0) {
        container.innerHTML = '<p>No pastes match your filter.</p>';
        return;
      }

      const table = document.createElement('table');
      const thead = document.createElement('thead');
      const headerRow = document.createElement('tr');
      ['ID', 'Size', 'Modified', 'Status', 'Actions'].forEach(text => {
        const th = document.createElement('th');
        th.textContent = text;
        headerRow.appendChild(th);
      });
      thead.appendChild(headerRow);
      table.appendChild(thead);

      data.forEach(paste => {
        const tr = document.createElement('tr');
        tr.innerHTML = `
          <td><a href="/paste/${paste.id}">${paste.id}</a></td>
          <td>${paste.size.toLocaleString()}</td>
          <td>${new Date(paste.modified * 1000).toLocaleString()}</td>
          <td class="status-${paste.status}">${paste.status}</td>
          <td>
            <a href="/scan/${paste.id}?type=pii" class="scan-pii">PII Scan</a> |
            <a href="/scan/${paste.id}?type=entropy" class="scan-entropy">Entropy Scan</a> |
            <a href="/scan/${paste.id}?type=encryption" class="scan-encryption">Encryption Scan</a> |
            <a href="/redact/${paste.id}?pattern=email" class="scan-redaction">Redact Email</a>
          </td>
        `;
        table.appendChild(tr);
      });

      container.appendChild(table);
    }

    async function loadStats() {
      const resp = await fetch('/api/stats');
      const data = await resp.json();
      document.getElementById('stats-content').textContent = JSON.stringify(data, null, 2);
    }

    // Load on page load
    document.addEventListener('DOMContentLoaded', () => {
      loadPasteList();
      loadStats();
    });
  </script>
</body>
</html>
""", interval=1)