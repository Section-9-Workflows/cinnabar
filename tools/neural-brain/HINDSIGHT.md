# Train a policy on confirmed goals

A successful wood-gathering action can end with the same logs the player
already had. Count it only when the server reports a gain. The same check
applies to mined items and craft outputs. For sleep, placement and travel,
look for the corresponding state change. A return home needs both a
successful trip and a crossing into the four-block radius.

Start in a frozen archive mirror. The manifest is a JSON array of
`[relative_path, byte_size]` pairs for gzip segments in archive order.
Keep the mirror, intermediate records and candidate files outside Git.
Make this directory importable and run the following commands in the
training environment.

```sh
python -m neural_brain.hindsight_archive files.json joined "$REPLAY_START_UNIX"
python -m neural_brain.goal_replay files.json joined "$HOLDOUT_START_UNIX"
python -m neural_brain.train_goals --manifest files.json --joined joined --baseline baseline \
  --out candidate --cut "$HOLDOUT_START_UNIX" --trainer "$TRAINER_REV" \
  --planner "$PLANNER_REV" --service "$INFERENCE_REV"
```

The baseline directory holds the served ONNX file, its matching
`neural_brain.pt` and `model_metadata.json`. Make the brain's Python package
and the inference service importable. The learner uses the brain's own
goal encoder and copies the vocabulary next to the candidate.

Choose a time after the baseline training window. Exclude any life that
crosses the cutoff. Start the latency replay inside the held-out period.
The policy keeps the baseline voxel encoder and GRU frozen. A new head
learns a signed score for the executed action. The loss excludes
`continue`. A confirmed result supplies its goal to that decision and up to
five earlier decisions in the same segment within 60 seconds. Each step
back gets 70% of the previous weight. Failed actions and decisions in the
minute before death keep a negative target even when a later action succeeds.

The evaluation report separates the held-out prediction error from a
replay of the opening minute of each life and recent observations through
both service contracts. Replay
uses the campaign goal available at decision time. It can show changes
in picks, numerical agreement and CPU latency. Only live play can show
whether those changes improve survival, confirmed crafts, mining and
campaign progress.
