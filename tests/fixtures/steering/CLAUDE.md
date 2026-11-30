# Fixture repo

This repo is a fixture for the steering model parser.

## Tooling

- Run `make check` before committing.
- Deploy with `make deploy`.
- Lint with `pnpm lint` and build with `npm run build`.
- Start the server with `npm run serve`.
- Use `pnpm install`, never npm.
- Use `pnpm install`, never npm.
- Read `docs/guide.md` first, then [the guide](docs/guide.md).
- The old notes in `docs/missing.md` are gone; so is [this link](docs/gone.md).
- Plans live in `plans/YYYY-Www.md`; domains in `domains/<name>.md`.
- Personal notes: `~/notes/today.md`. Docs: https://example.com and `https://example.com/x`.
- Invoke `/demo` for the demo, or `/help` for help.
- Install `@scope/pkg`; the subnet is `/22`; root is `/`; match `src/*.rs`.
- Check `git status` and `cargo test` often.
- Run the script `scripts/build.sh` with `bash scripts/build.sh`.
- Setup steps:
  ```bash
  # install everything
  pnpm install
  # build
  make check
  ```
  Then verify it worked.

## Tooling

- Use `pnpm install`, never npm.

## Ports

| Service | Port |
|---|---|
| web | 3000 |
| api | 3001 |
| db | 5432 |
| cache | 6379 |
| queue | 5672 |
| search | 9200 |
| metrics | 9090 |
| traces | 4317 |
| mail | 1025 |
| admin | 8080 |
| docs | 8000 |
| storybook | 6006 |

## Code

```
# Not a heading
make check
```
