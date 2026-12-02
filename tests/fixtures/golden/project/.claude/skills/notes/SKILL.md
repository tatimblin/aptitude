---
name: notes
description: Use when the user wants to add, list or search their notes.
---
# Notes

Read [the format](references/format.md) before adding a note.

## Add

```bash
SKILL_DIR=.claude/skills/notes
python3 "$SKILL_DIR"/scripts/notes.py add --title "<title>" --body "<body>"
```

## List

```bash
python3 scripts/notes.py list --all
python3 scripts/notes.py list --recent
```

## Search

```bash
python3 scripts/notes.py search --tag <tag>
```

## Export

Run `python3 scripts/notes.py export --out notes.zip` to bundle every note.
