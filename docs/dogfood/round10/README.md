# Dogfood round 10

Written 31 December 2026. Real agents share a small job, and Branchyard lands their finished work in groups: once when all goes well, once when one piece breaks another, and twice when we kill `by` in the middle of the check.

## What ran

One Linux container (kernel 6.18, four cores), 31 December 2026, local mode. Claude Code (`claude-code`) 2.1.358 led and did every piece, with one model for all of them and the environment's sign-in. We built `by` from the change that adds this page.

The job: a small shop in Python, in six pieces. One renames a function that the cart uses. Five write a new module with its tests: invoices, stock, coupons, shipping costs and a sales report. Each piece has the same check, the whole test suite, which takes 20 seconds. The pieces are in a plan file with `"land": true`, and the lead gets this command, shortened:

```sh
by run "Hand out the work: run \`by delegate --plan plan.json --json\` and end your turn. Do none of the tasks yourself ..." \
  --name job --harness claude-code --delegate --check "python3 -m pytest -q" \
  --budget-usd 5 --max-minutes 12 --yes
```

## What happened

| Run | What happened | Cost |
|---|---|---|
| All goes well, 15:00 UTC | A lead may run four agents at once, so it handed out four pieces and then two. The rename finished first, and `by` landed it after its check. The next three finished during that check. `by` landed them together 21 seconds later, after one more run. All six were in after 2 minutes 46 seconds | $1.16 |
| One piece breaks another, 15:04 UTC | Four pieces. The invoice calls the function by its old name, which works until the rename is in. `by` landed the rename, and then the check failed on the other three together. `by` landed the coupons and the shipping costs 21 seconds later and sent the invoice back to its agent. That agent took the new name, and its piece was in after another 48 seconds. The other two agents had nothing to do | $0.63 |
| `kill -9`, 15:07 UTC | The six pieces. We killed `by` while it checked three of them together. The next command landed those three. Then `by graph resume --yes` woke the lead and left after 0.1 seconds, which cut the lead off | not finished |
| `kill -9` again, 15:27 UTC, with that fixed | The same crash, 4 seconds into the check of three pieces. The next command, `by ls`, landed those three, once each. `by graph resume --yes` woke the lead, stayed while it handed out the last two pieces, and landed them. The job was done 99 seconds after the crash, and no piece ran twice | $0.88 |

We merged the second and the last job into `main`: all 19 and all 30 tests pass.

## What we changed because of it

- `by graph resume` stays until the turns it starts have ended, and those they lead to. In 0.12.1 it cuts the lead off too.

## Worth knowing

- After a crash in the middle of a check, the next `by` command runs that check before it answers. Here `by ls` took 21 seconds and did not say why.

Not done: more than six pieces with real agents, pieces that share their lead's check, a power cut, and agents other than Claude Code.
