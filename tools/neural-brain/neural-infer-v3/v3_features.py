"""Contract v3 conditioning inputs for the neural-infer service.

Reads only fields present on the real observation. Missing fields stay zero
with their mask bits set. No goal, task, parameter or domain value is invented
from prose, from another session or from the model's own previous pick.
"""
from __future__ import annotations

from neural_brain.schema import CANDIDATES

MISSING_MASK_FIELDS = (
    "voxel", "item_counts", "recipe_prerequisites", "goal", "task",
    "episode_id", "last_damage", "threats", "hunger", "health",
    "executed_action", "confirmed_outcome", "demo_fields",
)
TASK_FIELDS = 9
GOAL_NO_GOAL = len(CANDIDATES)
DOMAIN_HEADLESS = 1


def _num(value):
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    return float(value)


def v3_feed(obs: dict) -> dict:
    """Build the four extra v3 inputs from one real observation.

    ``goal`` is the active goal behaviour written by the brain, or the no-goal
    index. ``task`` holds observed task state and progress. ``missing_mask``
    carries 1 for each unobserved field. ``domain`` names the headless world.
    """
    import numpy as np

    missing = [0.0] * len(MISSING_MASK_FIELDS)
    idx = {name: i for i, name in enumerate(MISSING_MASK_FIELDS)}
    recorded = obs.get("missing_mask")
    if isinstance(recorded, dict):
        for name, flag in recorded.items():
            if name in idx and flag:
                missing[idx[name]] = 1.0

    goal = obs.get("goal")
    if not isinstance(goal, dict):
        goal = {}
    active = obs.get("active_choice")
    if isinstance(active, dict) and active.get("id") and "behaviour" not in goal:
        goal = {"behaviour": active.get("id")}
    behaviour = goal.get("behaviour")
    goal_i = (CANDIDATES.index(behaviour)
              if isinstance(behaviour, str) and behaviour in CANDIDATES
              else GOAL_NO_GOAL)
    if goal_i == GOAL_NO_GOAL:
        missing[idx["goal"]] = 1.0

    task = obs.get("task")
    if not isinstance(task, dict):
        task = {}
    progress = task.get("progress") if isinstance(task.get("progress"), dict) else {}
    elapsed = _num(task.get("elapsed_seconds"))
    tstate = str(task.get("state") or "")
    def pnum(key):
        v = _num(progress.get(key))
        return v or 0.0
    task_vec = [
        1.0 if tstate == "running" else 0.0,
        1.0 if tstate == "completed" else 0.0,
        1.0 if tstate == "blocked" else 0.0,
        float(np.log1p(elapsed)) if elapsed is not None else 0.0,
        min(pnum("horizontal_distance"), 100.0) / 100.0,
        min(pnum("items_gained"), 20.0) / 20.0,
        min(pnum("placed_blocks"), 20.0) / 20.0,
        1.0 if progress.get("server_acknowledged") else 0.0,
        1.0 if progress else 0.0,
    ]
    assert len(task_vec) == TASK_FIELDS
    if not task:
        missing[idx["task"]] = 1.0
    for name, condition in (
        ("voxel", not isinstance(obs.get("voxel"), dict)),
        ("item_counts", not obs.get("item_counts") and not obs.get("inventory")),
        ("recipe_prerequisites", not obs.get("recipe_prerequisites")),
        ("episode_id", not obs.get("episode_id")),
        ("last_damage", obs.get("last_damage") is None),
        ("threats", obs.get("threats") is None),
        ("hunger", obs.get("hunger") is None),
        ("health", obs.get("health") is None),
        ("executed_action", not obs.get("executed_action") and not obs.get("active_choice")),
        ("confirmed_outcome", not obs.get("confirmed_outcome")),
        ("demo_fields", not any(obs.get(k) for k in
                                ("action_source", "demo_session_id", "controller_mode",
                                 "interruptions", "stage"))),
    ):
        if condition:
            missing[idx[name]] = 1.0
    return {
        "goal": np.asarray([goal_i], dtype=np.int64),
        "task": np.asarray([task_vec], dtype=np.float32),
        "missing_mask": np.asarray([missing], dtype=np.float32),
        "domain": np.asarray([DOMAIN_HEADLESS], dtype=np.int64),
    }
