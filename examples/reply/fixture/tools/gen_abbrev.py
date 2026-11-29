"""Regenerate src/textkit/_abbrev_table.py from data/abbreviations.json."""
import json
import pathlib

root = pathlib.Path(__file__).resolve().parent.parent
table = json.loads((root / "data" / "abbreviations.json").read_text())
lines = ["ABBREVIATIONS = {"]
for key in sorted(table):
    lines.append(f"    {key!r}: {table[key]!r},")
lines.append("}")
(root / "src" / "textkit" / "_abbrev_table.py").write_text("\n".join(lines) + "\n")
print(f"wrote {len(table)} abbreviations")
