#!/usr/bin/env bash
# Quick automated verification of hsearch functionality.
# Run after scripts/test/hsearch/setup.sh.
#   BKMR_BIN  binary to use (default: repo debug build)

set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
export BKMR_DB_URL="/tmp/bkmr_hsearch_test.db"
BKMR="${BKMR_BIN:-$REPO_ROOT/bkmr/target/debug/bkmr}"
PASS=0
FAIL=0

if [ ! -f "$BKMR_DB_URL" ]; then
    echo "ERROR: Test database not found. Run scripts/test/hsearch/setup.sh first."
    exit 1
fi

check() {
    local name="$1"
    shift
    if eval "$*" 2>/dev/null; then
        echo "  PASS: $name"
        ((PASS++)) || true
    else
        echo "  FAIL: $name"
        ((FAIL++)) || true
    fi
}

echo "=== hsearch verification ==="

# Basic search returns results
check "basic search" \
    "$BKMR hsearch 'kubernetes' --json --np 2>/dev/null | python3 -c 'import json,sys; r=json.load(sys.stdin); assert len(r)>0'"

# JSON has rrf_score
check "json rrf_score" \
    "$BKMR hsearch 'kubernetes' --json --np 2>/dev/null | python3 -c 'import json,sys; r=json.load(sys.stdin); assert all(\"rrf_score\" in x for x in r)'"

# JSON sorted descending by score
check "json sorted" \
    "$BKMR hsearch 'kubernetes' --json --np 2>/dev/null | python3 -c 'import json,sys; r=json.load(sys.stdin); s=[x[\"rrf_score\"] for x in r]; assert s==sorted(s,reverse=True)'"

# Tag filter works
check "tag filter" \
    "$BKMR hsearch 'kubernetes' --tags procedure --json --np 2>/dev/null | python3 -c 'import json,sys; r=json.load(sys.stdin); assert len(r)==4 and all(\"procedure\" in x[\"tags\"] for x in r)'"

# Empty tag filter returns nothing
check "empty tag filter" \
    "$BKMR hsearch 'kubernetes' --tags nonexistent --np 2>&1 >/dev/null | grep -q 'No bookmarks found'"

# Exact mode works
check "exact mode" \
    "$BKMR hsearch 'iptables' --mode exact --json --np 2>/dev/null | python3 -c 'import json,sys; r=json.load(sys.stdin); assert len(r)>0'"

# Semantic mode: cosine similarity in (0, 1], nearest first, no keyword claim
check "semantic mode" \
    "$BKMR hsearch 'container orchestration' --mode semantic --json --np 2>/dev/null | python3 -c 'import json,sys; r=json.load(sys.stdin); s=[x[\"similarity\"] for x in r]; assert r and all(0<v<=1 for v in s) and s==sorted(s,reverse=True) and not any(\"keyword_match\" in x for x in r)'"

# Hybrid mode: every hit says whether the keyword search found it
check "hybrid keyword_match" \
    "$BKMR hsearch 'kubernetes' --json --np 2>/dev/null | python3 -c 'import json,sys; r=json.load(sys.stdin); assert all(isinstance(x[\"keyword_match\"], bool) for x in r) and any(x[\"keyword_match\"] for x in r)'"

# Piped output has six columns: id, title, url, rrf_score, similarity, keyword_match
check "piped six columns" \
    "$BKMR hsearch 'kubernetes' --np 2>/dev/null | python3 -c 'import sys; assert all(len(l.split(\"\\t\"))==6 for l in sys.stdin.read().splitlines())'"

# Limit works
check "limit" \
    "$BKMR hsearch 'kubernetes' --limit 2 --json --np 2>/dev/null | python3 -c 'import json,sys; r=json.load(sys.stdin); assert len(r)==2'"

# Piped output is tab-delimited
check "piped output" \
    "$BKMR hsearch 'kubernetes' --np 2>/dev/null | head -1 | python3 -c 'import sys; assert \"\\t\" in sys.stdin.read()'"

# search command still works (regression). Piped output is the comma-separated
# id list; stderr's "Found N bookmarks" also matches on zero hits, so assert ids.
check "search regression" \
    "$BKMR search kubernetes --np 2>/dev/null | grep -Eq '^[0-9]+(,[0-9]+)*$'"

echo ""
echo "=== Results: $PASS passed, $FAIL failed ==="
[ "$FAIL" -eq 0 ] || exit 1
