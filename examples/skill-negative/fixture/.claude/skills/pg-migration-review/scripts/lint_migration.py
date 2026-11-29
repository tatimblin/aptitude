#!/usr/bin/env python3
"""Shopfront Postgres migration linter. Prints findings with SHOP-L rule IDs."""
import re, sys

RULES = [
    ("SHOP-L001", re.compile(r"CREATE\s+(UNIQUE\s+)?INDEX\s+(?!CONCURRENTLY)", re.I),
     "Index build without CONCURRENTLY blocks writes for the whole build.",
     "Use CREATE INDEX CONCURRENTLY in its own migration (no transaction)."),
    ("SHOP-L002", re.compile(r"ALTER\s+COLUMN\s+\w+\s+TYPE", re.I),
     "Column type change rewrites the table under ACCESS EXCLUSIVE lock.",
     "Add a new column, backfill in batches, swap in a later deploy."),
    ("SHOP-L003", re.compile(r"ADD\s+COLUMN\s+.*NOT\s+NULL(?!.*DEFAULT)", re.I),
     "NOT NULL column without default fails on existing rows.",
     "Add nullable, backfill, then add NOT NULL via a validated CHECK."),
    ("SHOP-L004", re.compile(r"^(?!.*lock_timeout)", re.I),
     None, None),
]

def main(paths):
    worst = "SAFE"
    for path in paths:
        text = open(path).read()
        if "lock_timeout" not in text:
            print(f"{path}:1: SHOP-L004 missing `SET lock_timeout` -- statements may queue behind long locks. Fix: start with SET lock_timeout = '3s';")
            worst = "SAFE WITH CHANGES" if worst == "SAFE" else worst
        for n, line in enumerate(text.splitlines(), 1):
            for rid, rx, why, fix in RULES[:3]:
                if rx.search(line):
                    print(f"{path}:{n}: {rid} {why} Fix: {fix}")
                    worst = "BLOCK"
    print(f"VERDICT: {worst}")

if __name__ == "__main__":
    main(sys.argv[1:])
