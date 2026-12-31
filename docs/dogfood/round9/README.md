# Dogfood round 9

Written 31 December 2026. A split of one large job among 16 agents, 11 of which ran out of money halfway: what happened to their work before this change, and with it.

## What ran

One Linux container (kernel 6.18, four cores), 31 December 2026, local mode. Claude Code (`claude-code`) 2.1.358 led and did every piece, with one model for all of them and the environment's sign-in.

The job: NetworkX 3.7 with the bodies of 112 modules taken out. The signatures, the docstrings and half of each module's tests stayed. The other half we kept back, to grade the result. The command, shortened:

```sh
by split "Finish all of them: write the bodies so they do what the docstrings say ..." \
  --name job --pieces 16 --yes --budget-usd 25 --max-minutes 25 \
  --check "python3 -m pytest -q -n 4 --timeout 30 networkx/algorithms"
```

## What happened

| Step | `by` | What happened |
|---|---|---|
| `by split`, 04:47 UTC | 0.12.1, as released | The lead planned 16 pieces. Five finished and landed. Eleven stopped at their limit, $1.23 each. They had cost $14.77, and nine of them had written 70 files with 7,220 new lines. `by` told the lead "Its agent did not do it" eleven times, and the lead began to write those files again. We stopped it there: $21.73 spent, 50 files on its branch |
| `by split resume job --yes`, 10:57 UTC | built from the change that adds this page | In the first six seconds `by` joined six of the nine cut-off pieces, 49 files. Three stayed on their branches, because the lead had already rewritten some of their files under the old release, and it was told so. It went on in its old session, took the one file it still needed from each of two of those branches, wrote what no agent had written, and began to fix failing tests. After 9 minutes 45 seconds it reached the split's limit of $25: all 112 modules written, the check not run yet |
| `by split resume job --yes --budget-usd 27`, 11:13 UTC | the same, with the option we added because of the step before | The lead fixed what still failed, for $0.87. The check passed after 5 minutes 21 seconds: "one change, ready to merge" |

The result passes 2,571 of the 2,583 tests, including those we kept back. The split cost $24.92, as Claude Code reports it.

For comparison: one agent that did the whole job alone passed 2,574. It took 59 minutes and $17.88.

## What we changed because of it

- `by split` keeps what an agent wrote before it stopped. The lead goes on from it.
- `by split resume` takes `--budget-usd` and `--max-turns`. The closing lines had told us to run `by split resume job`, which would have stopped again at once: what the split spent counts. They name the option now.

## Worth knowing

- A share of the budget can be too small for its piece. Of $25, each of the 16 pieces got $1.23, and 11 needed more. You no longer lose their work, but the lead finishes all of it alone.
- `by` stopped the lead when its own count reached $25, while Claude Code reported $24.04. During a turn `by` counts each model call at list price. Its price list did not have this model yet, so it used the price of an older one.

Not done: the whole job in one go with this change, `kill -9` or a power cut on a split of this size, and agents other than Claude Code.
