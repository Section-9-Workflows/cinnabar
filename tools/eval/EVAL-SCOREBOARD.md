# EVAL-SCOREBOARD

All times are Eastern (America/New_York). Only server-confirmed events
count: a positive `delta.inventory` on an outcome frame, a hunger rise on
an outcome frame, an observation `shelter_closed` transition, a succeeded
`go_home`, or an alive-to-dead observation transition. Proposals, picks
and prose never count. This file was generated from real archive records
at 09:46 AM EST on Dec 23, 2026; rerun the commands below for a fresh
copy. The full machine-generated reports are `EVAL-24H.md` (last 24
hours) and the tool output for the baseline command.

## Baseline window (current, published first)

The baseline starts with the brain replica set created at 09:15:23 AM
EST (`camp-threat-6555100`, brain commit `6555100`) and the client
replica set created at 09:25:46 AM EST (`headless-sky-guard`). The
attributable window opens at 09:26:02 AM EST, when the client
`headless-sky-guard` session starts; the 62 seconds before it overlap
the client change and are marked not attributable.

| Measure | 09:25:00–09:26:02 AM EST (not attributable) | 09:26:02–09:48:33 AM EST (`headless-sky-guard`, brain `6555100`) |
| --- | --- | --- |
| Observations | 45 | 1,448 |
| Alive time | 0.01 h | 0.35 h |
| Deaths | 2 (09:25:17, 09:25:28 AM EST) | 26 (first 09:29:34 AM EST, then roughly every 1–2 minutes) |
| Deaths per alive hour | not meaningful (62 s window) | 75.04 |
| Items gained (server-confirmed) | none observed | none observed |
| Items retained at window end | none observed | none observed |
| Crafted (planks, table, sticks, tools, door, bed) | none observed | none observed |
| Food eaten (hunger rise) | 0 | 0 |
| Home closures / returns | 0 / 0 | 0 / 0 |
| Bed placed / slept in | 0 / 0 | 0 / 0 |
| Campaign max (KIT / HOME / OUTFIT / MONUMENT placed) | 0 / 0 / 0 / 0 | 0 / 0 / 0 / 0 |
| Inventory lost on death | none observed | none observed (inventory was empty) |
| Safety: guard refusals / escape digs / chat sends | 0 / 0 / 0 | 0 / 0 / 0 |

The coordinator's note of 8 deaths in about 22 minutes was an earlier
snapshot of this same spike. By 09:48 AM EST the baseline window holds
28 deaths since 09:25 AM EST with no server-confirmed gain of any kind.
The spike is still running, so this baseline must be regenerated
before it is used to judge a later build. No newer client build was
live at 09:48 AM EST: the newest client replica set is still the
09:25:46 AM EST one, so the next build's window starts when its
replica set appears.

Model attribution: unresolved. `version_history.json` records the
neural model as `de36a92d72aa` from 09:15 AM EST, while decision
records in the same window carry `model_sha256` `b26c89a3e1de` (the
menu-v2 voxel model, trainer commit `062c5832c`). Home has sent this
conflict to the WS2 owner. The window stays attributable to the
client and brain builds only until WS2 answers.

## Last 24 hours (archive hourly buckets)

Hourly buckets come from the brain's `outcome_scoreboard.json`, which
the brain aggregates over its GCS segments (`batou-box-manders-training`,
prefix `segments/`). The two live episode files on the brain only cover
about the last 45 minutes, so hours before that use these buckets only.
Full per-window detail is in `EVAL-24H.md`.

| Hour (EST) | Deaths | Alive h | Logs/planks/food gained | Client builds in hour |
| --- | --- | --- | --- | --- |
| Dec 22, 11:00 PM | 0 | 0.90 | 0/0/0 | headless-digout, headless-outward2 |
| Dec 23, 12:00 AM | 1 | 0.98 | 0/0/0 | headless-outward2, headless-shaftexit, headless-merge3, headless-audiofix, headless-deathfix |
| Dec 23, 01:00 AM | 1 | 0.98 | 0/0/0 | headless-deathfix, headless-seal, headless-healmeans, headless-surfaceleg |
| Dec 23, 02:00 AM | 5 | 0.97 | 0/0/0 | headless-surfaceleg, headless-clockfix, headless-huntmerge |
| Dec 23, 03:00 AM | 4 | 0.97 | 0/0/0 | headless-huntmerge, headless-last8, headless-standrotate |
| Dec 23, 04:00 AM | 0 | 0.98 | 0/0/0 | headless-standrotate, headless-foodoffer, headless-tripowns |
| Dec 23, 05:00 AM | 0 | 0.95 | 0/0/0 | headless-tripowns, headless-stair, headless-crater |
| Dec 23, 06:00 AM | 11 | 0.99 | 0/0/0 | headless-crater |
| Dec 23, 07:00 AM | 1 | 0.98 | 0/0/0 | headless-crater, headless-descend |
| Dec 23, 08:00 AM | 5 | 0.98 | 0/0/0 | headless-descend, headless-mergequeue, headless-edge, headless-dig-descent, headless-ledge-commit |
| Dec 23, 09:00 AM | 37 | 0.71 | 0/0/0 | headless-ledge-commit, headless-sky-guard |

Hours with several client builds are not attributable to one build.
No hour in the last 24 shows a server-confirmed log, plank or food
gain in the brain's aggregate counters. That agrees with the baseline
window's record-level count, and it is the gap M2 must close: a live,
server-confirmed first log and first crafted wooden tool.

## Dec 14 reference (reported, never counted)

The legacy lessons record reported milestones for Dec 14: KIT:OK and
Chapter 2 at 01:45 AM EST, HOME 1/5 at 01:51 AM EST and HOME 2/5 at
01:56 AM EST, followed by a regression to KIT 3/4. These are reported
observations from the old session, not counts from this scoreboard.
They are the comparison target only: KIT 4/4 retained, then HOME 2/5,
then measured Chapter 2 gains. WS1's verified historical records, once
delivered, replace the reported reference for any hour they cover.

## Milestone ladder (Dec 23)

The ladder extends this scoreboard. One row is one client and brain
build window. A rung counts from real telemetry: a positive
observation inventory, a succeeded outcome with a positive inventory
delta, food eaten after a gathered food item, a placed bed, or a night
in bed through to morning. The Dec 23 2:24-3:25 PM EST Realm pause is
excluded.

The Dec 23 run from 12:00:00 AM EST to 10:17:14 PM EST used 288,387
real archive records. Cobblestone was the only rung reached. It showed
in observation inventory in three windows: `headless-outward2` /
`c892a83adda3` at 12:00:00 AM EST, `headless-outward2` /
`16e2a5ca927a` at 12:07:13 AM EST, and `headless-ws4` / `b983ee9` at
11:01:56 AM EST. No succeeded outcome confirmed a cobblestone gain.
Log, planks, crafting table, wooden pickaxe, stone tools, food eaten,
bed placed, and a night in bed were not reached. The expected "no rung
all day" result is therefore wrong for cobblestone and right for every
other rung.

```sh
python3 tools/eval/eval_scoreboard.py --ladder --gcs-oauth --since 2026-12-23T00:00:00-05:00 --until 2026-12-24T00:00:00-05:00
```

## Rerun commands

Baseline window (Home and the cycle):

```sh
python3 tools/eval/eval_scoreboard.py --since 2026-12-23T09:25:00-05:00 --out tools/eval/EVAL-SCOREBOARD-GENERATED.md
```

Last 24 hours:

```sh
python3 tools/eval/eval_scoreboard.py --hours 24 --out tools/eval/EVAL-24H.md
```

Inside the brain pod the same tool reads `/data` directly (no kubectl
needed there):

```sh
kubectl -n section9-brain exec -i deploy/manders-brain -c brain -- python3 - --hours 24 < tools/eval/eval_scoreboard.py
```

Direct GCS segment listing was tried from inside the pod with the
brain's own key and returned HTTP 403: the key can create segments but
not list them. Segment-level reads therefore go through the brain's
hourly scoreboard until a list-capable key exists. The `--gcs` flag
keeps the segment reader in place and reports the refusal instead of
failing the report.

## Limits

- The live episode files (`/data/live_episodes.jsonl` and
  `.prev.jsonl`, read with `kubectl exec`, timeout 60) cover roughly
  the last 45 minutes. Older hours rely on the brain's hourly buckets
  until the GCS segment mode above is run from inside the pod.
- Inventory in the baseline window was empty at every observation, so
  inventory lost on death is genuinely zero, not unobserved. One
  earlier death in the 24-hour run lost 2 dirt.
- Chat sends count only records marked sent. The chat entries in the
  baseline window are received death messages, so the send count is 0.
- No unit tests or synthetic probes were used. Validation was running
  both commands above against the live archive.
