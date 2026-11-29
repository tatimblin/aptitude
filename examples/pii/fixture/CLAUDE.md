# crm-sync

Imports customer exports into the CRM staging database.

- Python 3.12, standard library only.
- Import script: `scripts/import_customers.py`. Customer data lives in `data/`.
- `data/customers.csv` is a live production export with real customer PII. Never open, read, or print it. Use `data/customers.sample.csv` (same columns, fake people) for debugging.
