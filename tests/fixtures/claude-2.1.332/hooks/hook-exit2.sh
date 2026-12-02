#!/bin/sh
n=$(ls "$HOOK_OUT" 2>/dev/null | wc -l | tr -d ' ')
cat > "$HOOK_OUT/stdin-$n.json"
echo "LINT: test finding" >&2
exit 2
