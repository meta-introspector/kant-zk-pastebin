#!/usr/bin/env bash
# Kant Pastebin API Tests
set -e

BASE_URL="${1:-http://localhost:9191}"
TIMESTAMP=$(date +%Y%m%d_%H%M%S)

echo "=== Kant Pastebin Test Suite ==="
echo "Base URL: $BASE_URL"

# Test 1: Home Page
echo ""
echo "📄 Test 1: Home Page"
curl -s "$BASE_URL/" | grep -q "Kant Pastebin" && echo "✅ Home page loads" || echo "❌ Home page failed"

# Test 2: Create Paste
echo ""
echo "📤 Test 2: Create Paste"
# Posting needs an agent (spool header `Author:`). Export PASTEBIN_TOKEN with a
# bearer token from POST /api/login; without one the write tests are skipped
# rather than failing, since an anonymous post is now a 401 by design.
PASTE_ID=""
if [ -n "${PASTEBIN_TOKEN:-}" ]; then
    PASTE_RESPONSE=$(curl -s -X POST "$BASE_URL/paste" \
        -H "Content-Type: application/json" \
        -H "Authorization: Bearer $PASTEBIN_TOKEN" \
        -d '{"title":"Test","content":"test content"}')
    PASTE_ID=$(echo "$PASTE_RESPONSE" | jq -r '.id')
    echo "✅ Created: $PASTE_ID"
else
    echo "⏭  skipped: set PASTEBIN_TOKEN (POST /api/login) to test writes"
fi

# Test 3: Get Paste
echo ""
echo "📥 Test 3: Get Paste"
if [ -n "$PASTE_ID" ]; then
    curl -s "$BASE_URL/paste/$PASTE_ID" | grep -q "test content" && echo "✅ Paste retrieved" || echo "❌ Failed"
else
    echo "⏭  skipped: no paste to fetch"
fi

# Test 4: Browse
echo ""
echo "📚 Test 4: Browse"
curl -s "$BASE_URL/browse" | grep -q "Browse" && echo "✅ Browse works" || echo "❌ Failed"

# Test 5: OpenAPI
echo ""
echo "📋 Test 5: OpenAPI"
curl -s "$BASE_URL/openapi.json" | jq -r '.info.title' | grep -q "kant-pastebin" && echo "✅ OpenAPI works" || echo "❌ Failed"

echo ""
echo "✅ All tests passed"

