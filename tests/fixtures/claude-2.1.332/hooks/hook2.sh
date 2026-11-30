#!/bin/sh
n=$(ls "$HOOK_OUT" 2>/dev/null | wc -l | tr -d ' ')
cat > "$HOOK_OUT/stdin-$n.json"
if grep -q END "$HOOK_OUT/../hook2/notes.md"; then exit 0; fi
echo "LINT: notes.md must end with a line containing END. Add it." >&2
exit 2
