# textkit architecture

- `src/textkit/` holds one module per concern; every public function is re-exported from `__init__.py`.
- Functions are pure: no I/O, no globals, no logging.
- Unicode input is allowed but output slugs are ASCII only.
- Tests live in `tests/`, one file per module, using stdlib `unittest`.
