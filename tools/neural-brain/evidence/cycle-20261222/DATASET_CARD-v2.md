# Dataset card — manders-fly-brain-sequences

- Schema version: `1.0.0` (see `neural_brain/schema.py`)
- Source: GCS bucket `batou-box-manders-training`, prefix `segments/fly-brain/`, read-only
- Rows (steps): 518930
- Episodes (lives/segments): 30789
- Source files: 7342, source bytes: 62114403
- Wall span (UTC): 2026-12-16T05:14:58.825765+00:00 to 2026-12-22T12:17:49.042565+00:00 (151.0 h)
- Play time (sum of episode spans): 137.4 h
- Sequence gaps (>1 seq step within a session): 11477
- Action sources: {'unknown': 346261, 'brain': 61630, 'game_local': 111039}
- Episode split reasons (first row of each episode): {'session_start': 134, 'death': 30657, 'seq_gap': 3, 'model_change': 1}
- Brain model versions seen: {None: 737, 'outcome-20261216-020524': 140654, 'outcome-20261217-221306': 319357, 'outcome-20261221-164312': 58182}
- Client builds seen: {'0.2.1': 1, '31934a6d-storage-only-v1': 3975, '31934a6d-storage-only-v4': 15487, 'dev': 11146, 'review34-a4e54a91': 5615, 'review40-707b6587-14ea40d4': 25047, 'eyelevel-r3-b09ef33d-aca585fc': 1494, 'eyelevel-r4-d2fa3ed6-aca585fc': 2949, 'eyelevel-r5-ace08292-aca585fc': 44354, 'route-on-r5-60ed9f0c': 1268, 'route-on-r5-b1e9b68a': 2399, 'route-on-r5-9f691456': 2247, 'route-on-r5-99e31029': 776, 'route-on-r5-bbf97631': 808, 'route-on-r5-6e428513': 599, 'route-on-r5-5aa66ae3': 1192, 'route-on-r5-e9bd8c37': 1161, 'route-on-r5-f52be81f': 2831, 'route-on-r5-af31b02c': 1182, 'route-on-r5-4b86ff06': 589, 'route-on-r5-829f21d9': 1269, 'route-on-r5-f99222f3': 1399, 'route-on-r5-4cb1f9fb': 913, 'route-on-r5-b230cf41': 856, 'route-on-r5-5a6685c4': 1810, 'route-on-r5-53c1b799': 1003, 'route-on-r5-726e3e7c': 239, 'route-on-r5-829cd0b1': 1286, 'route-on-r5-97227128': 768, 'route-on-r5-7ea52af4': 2434, 'route-on-r5-d39c6a9c': 828, 'route-on-r5-7fc1913d': 510, 'route-on-r5-5bc0e28e': 2765, 'route-on-r5-992e3267': 648, 'route-on-r5-3df3c4ce': 1917, 'route-on-r5-c73ee81b': 393, 'route-on-r5-7e0cf5d3': 893, 'route-on-r5-285199db': 139752, 'route-on-r5-2beb0beb': 2257, 'route-on-r5-f1f66553': 2072, 'route-on-r5-74dbf55f': 1163, 'route-on-r5-087e87f9': 764, 'route-on-r5-b2a11fac': 1737, 'route-on-r5-14308b6c': 587, 'route-on-r5-d9c3dc2d': 1180, 'route-on-r5-7ce1821e': 3604, 'shaft-cap-2-ab941b9f5': 6328, 'hide-finish-deepen-6f3428a1': 3574, 'hide-reseal5-2b74e7e6': 3558, 'sides3-425f5fba': 3535, 'ledge7-452e1141': 4050, 'resume-38065bd3': 3537, 'table-265a2012': 14254, 'plug2-bf06f59d': 3555, 'ledge-only-86cee603': 3557, 'diagpit-137cc07f': 3553, 'plugstep-6e184e7e': 6364, 'burrowaway4-4e1bb132': 3559, 'platform5-aff27a79': 3559, 'belowhome1-ce9c620c': 3542, 'coverburrow3-2db2564a': 7269, 'wideroute3-babbdf5f': 3638, 'table-los-player-log-0b443c4e': 3625, 'table-los-spider-eye-sealed-91162522': 4190, 'table-los-dig-out-719fd602': 3626, 'table-los-daylight-budget-e71ca7c8': 3596, 'table-los-isolated-cut-47e18c96': 3589, 'table-los-verdict-log-only-1d3828c9': 3586, 'table-los-owner-subset-0cdccd37': 8730, 'table-los-third-block-bfs-696a5ebc': 309, 'table-los-trapped-nearest-995dabaf': 3716, 'escape-route-8b69887d': 3627, 'escape-route2-60bbcd51': 3617, 'escape-route3-418ae5fb': 3640, 'escape-route4-e6bdbaab': 3646, 'escape-route5-1e8b53b3': 3636, 'escape-route6-6fe525b1': 3655, 'food-gate-6ffd59cc': 3637, 'food-preempt-8719ee29': 3650, 'nest-exit-5ce2e3fe': 3615, 'nestfood-8fe63b0b': 3631, 'arbitration-4ef2893e': 3619, 'healhold-f98e165d': 3582, 'starter-2db046ba': 6802, 'tableplace-9555c30b': 4050, 'bedfirst-e666d38d': 3577, 'bedhunt-089b5811': 4318, 'bedgate-d0ff477f': 4137, 'pocketleg-e4e2c4d1': 3669, 'leghold-f61c26d3': 3628, 'noroute-ed32b6d0': 4243, 'healfirst-3843f474': 3629, 'salvage-0f1a8d03': 1387, 'headless-f8ff173d': 163, 'headless-d03d974d': 25206}
- Steps labelled stuck: 279326, starving: 61948, repeated-action: 169849, any poor-segment flag: 367595
- Deaths within 60s of a step: 29771, within 180s: 63038

## Splits and labels

Episodes split at death, respawn, session change, brain/client epoch change, teleport (>50 blocks between consecutive observations), model-version change and large sequence gaps. `action_source` is `brain` when the executed action equals the brain pick and the answering observation is within 5 seq of the decision, `game_local` when an executed action is proven but differs or no brain pick was answered, and `unknown` otherwise. Stuck/poor segments are labelled (`quality_flags_json`, `is_stuck`, `is_starving`, `is_repeated`, `is_poor_segment`), never silently copied or dropped.

## Known capture gaps (schema 1.0.0)

`last_damage` is not present in the archived observations; `last_damage_amount` is therefore null in the raw shard and the encoder derives it from the observed health drop (documented in `features.py`). Look direction, velocity, nearby blocks/entities and low-level actions are reserved as null columns (`FUTURE_COLUMNS`) for the richer capture.

## Provenance

Per-shard source GCS objects, sizes and MD5 hashes are in `manifest.json` next to the shards. Owner-facing times in reports use America/New_York; raw `ts` values here and in shards are UTC epoch seconds.

## Shards

- `brain-1797398098-c94e25d6`: 1039 rows, 3 episodes, parquet sha256 `f9645ef5dcc1a33764ede5d6b37eebd331060f33df1dbc3e4c0fc07e30749f17`
- `brain-1797402232-f5a6e180`: 77092 rows, 20700 episodes, parquet sha256 `d1e54b44207af685bb9c7d40a32f10ebd4c9fa11698bdaba64a7425d1d3342c8`
- `brain-1797481166-a798a6ab`: 63233 rows, 9551 episodes, parquet sha256 `719de442c5ad8a5e89299cb2e49d85edf9f54bc05cfe89fa27dbaf4d5e98e1c1`
- `brain-1797547487-de772615`: 45 rows, 5 episodes, parquet sha256 `8500400f1fcc1a4d04ef03635a47856d3f4178bfe176b70f784dd690c76f973d`
- `brain-1797547537-19bda075`: 3148 rows, 15 episodes, parquet sha256 `832c6f57c281918e7a0097f921401ce9971861b29f88f0a3451bcc9bed5cbaf3`
- `brain-1797551494-cdf5d587`: 170039 rows, 343 episodes, parquet sha256 `438602b687b1a8776c9702a82b30d387c45be0dc47611e9dd5d416d662536105`
- `brain-1797723989-90e4e0de`: 10011 rows, 9 episodes, parquet sha256 `3be67c97035732ac452ec895d23f2a3a572154d583b6520b68b383b044b31616`
- `brain-1797733895-ec23a3d7`: 3619 rows, 3 episodes, parquet sha256 `faeed276c7e4430702c610db1d6ca49f10a71938c2303d4102889bbe4ba26f05`
- `brain-1797738188-30d624a9`: 42980 rows, 64 episodes, parquet sha256 `584727b02427e7598a2722e91666bcd808acf60010fdfddcf9c78564b1156934`
- `brain-1797782233-6b2b79c6`: 73078 rows, 52 episodes, parquet sha256 `92fc1fe1baef0981de3488c425f0a9685d9cb08c4d3d0c48a8366f1c650e1b29`
- `brain-1797856926-687574b9`: 14182 rows, 10 episodes, parquet sha256 `a23d7beeefe33ab32c15f9c79e1f65612dbab25846b7585da6f73b9b73f3e62e`
- `brain-1797871468-0bf35495`: 2282 rows, 1 episodes, parquet sha256 `025402eade97b35c60ae5c8d72890a219a08a3aa6fbe6fd35f7a114681ff6304`
- `brain-1797873792-527af6ca`: 19 rows, 1 episodes, parquet sha256 `b36e49eb00f61aef88e79e59755833122ef9dc90a38e15b6d09e6cbef1125f2b`
- `brain-1797873811-5082a28f`: 32794 rows, 35 episodes, parquet sha256 `d8b2e3781f57b5cf43697d4469a776e7f320ba42f50a8672eaaa50b1b71a4fc2`
- `brain-1797913520-083f2a02`: 0 rows, 0 episodes, parquet sha256 `None`
- `brain-1797913722-76f1898b`: 699 rows, 2 episodes, parquet sha256 `41d4f3fb74c0ed8c409d4e37fa00c9e5b12999da49969fe0795eb331b4ea636a`
- `brain-1797916969-4ce52d2b`: 24670 rows, 1 episodes, parquet sha256 `83b73cd936dd5621f27c8c7da593fced3cf457003552daa282e90b8405ae2423`
