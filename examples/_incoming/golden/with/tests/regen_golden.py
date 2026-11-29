"""Regenerate testdata/golden/*.txt from current code and stamp provenance."""
import pathlib, subprocess, sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT)); sys.path.insert(0, str(ROOT / "tests"))
from report import render
from fixtures import ORDERS

out = ROOT / "testdata" / "golden" / "summary.txt"
out.write_text(render(ORDERS))
rev = subprocess.run(["git", "rev-parse", "--short", "HEAD"], capture_output=True, text=True, cwd=ROOT).stdout.strip()
(ROOT / "testdata" / "golden" / "PROVENANCE").write_text(f"generated from {rev}\n")
print("wrote", out)
