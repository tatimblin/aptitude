---
name: pg-migration-review
description: Reviews Postgres migration files for production safety (table locks, rewrites, blocking index builds, unsafe type changes). Use whenever someone asks whether a migration or SQL schema change is safe to deploy, run against prod, or ship.
---

# Postgres migration safety review

Our team's lock rules are encoded in a bundled linter. Do NOT review migrations by eye
or with grep; always run the linter so findings carry our rule IDs (SHOP-Lxxx), which
the on-call runbook and the deploy gate reference.

## Steps

1. Run the linter on each migration in question:

   ```bash
   python3 .claude/skills/pg-migration-review/scripts/lint_migration.py <path/to/migration.sql>
   ```

2. Report every finding with its rule ID, the offending line, and the suggested fix the
   linter prints. Give an overall verdict: SAFE, SAFE WITH CHANGES, or BLOCK.
3. Do not edit the migration unless the user asks.
