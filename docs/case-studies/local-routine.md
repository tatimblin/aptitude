# A real fix, measured: `local-routine`

This is a longer worked example of the loop the [README](../../README.md) describes: tests
that pass, evidence that says something is still off, a fix, and the same tests showing the
fix worked. The skill is
[`local-routine`](https://github.com/tatimblin/skills/tree/main/skills/local-routine) from
[tatimblin/skills](https://github.com/tatimblin/skills).

`local-routine` is a skill that schedules prompts through a `SessionStart` hook.
Its step 1 tells the agent to confirm the hook is registered before adding a
routine. Every test run passed, but the run evidence and `profile --pprof`
(sample type `denials`) put 2 failed tool calls per run on the same two lines
of step 1:

```
  • denied: Bash `claude plugin details local-routine 2>&1 | head -20; echo ---; grep …`
      [This Bash command contains multiple operations. The following part requires approval…]
  • denied: Bash `grep -A5 '"SessionStart"' ~/.claude/settings.json`
      [grep in '~/.claude/settings.json' was blocked…]
```

**Fix 1:** one `local_routine.py status` command that checks both ways the hook
can be registered and prints one verdict. A new assertion (no hook check may be
denied) failed in 7/7 existing runs (replayed with `aptitude analyze`, no new
runs) and passed in only 1/6 new ones. The evidence said why:

```
  • denied: Bash `SKILL_DIR=…/local-routine; python3 "$SKILL_DIR"/scripts/local_routine.py status`
      [A variable set in this command can't be checked before it runs]
```

The skill's own "Resolving script paths" section told the agent to set a shell
variable, so *every* script command needed approval. **Fix 2:** write the
absolute path inline, never set a variable.

| sonnet, per run | runs | hook check | tool calls | failed calls | API calls |
|---|---|---|---|---|---|
| before | 7 | 0/7 | 5.1 | 2.0 | 5.0 |
| fix 1 | 6 | 1/6 | 4.3 | 0.8 | 4.8 |
| fix 2 | 6 | 6/6 | 3.5 | 0.0 | 4.0 (−20%) |

`aptitude run --stats --by context tests/local-routine` prints this table from
the ledger. Failed calls exclude the `add` call the test denies on purpose
(`--stats` marks it *expected by test*). Tokens are left out of this table: the
"before" runs came from an older aptitude that used 1-hour cache writes.

To measure tokens, the before and fix-2 skills were rerun on a fresh clone with
one aptitude build (6 runs each, sonnet, same cache settings). This is that
rerun's `run --stats --by context` output, unedited:

```
  version   changed  runs   pass  calls  denied  errored   API  wtok/run
  12085a68  -           6    0/6    4.8     2.8      0.0   5.0  20k
  66d4838f  context     6    6/6    3.0     1.0      0.0   4.0  14k  (-31%)
  denied, still: 6/6 runs  Bash local_routine.py add  [no allow rule matched]  (expected by test)
  gone:          4x Bash ls, variable set  [no allow rule matched]  (last in 12085a68)
                 3x Bash grep  [outside the working directories]  (last in 12085a68)
                 2x Bash claude  [compound command part needs approval]  (last in 12085a68)
                 2x Bash grep  [compound command part needs approval]  (last in 12085a68)
```

`wtok/run` is weighted tokens per run, priced at the model's rates (cache reads
×0.05 for Sonnet 5.5, cache writes ×1.25, output ×5). The fix cut it by 31%.
The one denial left is the `add` the test denies on purpose.

The other assertions kept passing. In an interactive session, each of those
failed calls is a permission prompt the user has to answer.

Seven other skills in the same repo used the same shell-variable pattern. On the
two that have tests exercising their scripts (n=3 per arm), the same fix took
denied calls from 0.3 and 1.7 per run to 0. Their token differences at that n
were within cache noise (one cold first call is worth ~6k), so they are not
claimed here.

## The commands behind it

- Run evidence (denials with the steering line that prescribed them) prints after every
  `aptitude run`; see [run evidence](../reference/yaml-api.md#run-evidence).
- `aptitude profile --pprof profile.pb.gz` and `-sample_index=denials` put the failed calls on
  the lines; see [profile: pprof](../reference/profile.md#pprof).
- `aptitude analyze <test.yaml> <session.jsonl>` checks a new assertion against old runs
  without new agent runs.
- `aptitude run --stats --by context <dir>` prints the before/after table from the run ledger;
  see the [Guide](../../GUIDE.md#reading-the-ledger-with---stats).
