#!/usr/bin/env python3
"""Add, list, search and export notes (fixture script; the golden tests never run it)."""
import sys

if __name__ == "__main__":
    print("notes:", " ".join(sys.argv[1:]))
