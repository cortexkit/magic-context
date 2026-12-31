# The Local AI Engine on a computer without a graphics card

Recorded on a Linux server without a graphics card, 31 December 2026, from the code of version 0.1.0-alpha.10.
The recordings with an NVIDIA card follow in `with-graphics-card-v1`.

- `check-backend.json`: `ck-synapse --check-backend --json`, exit code 0. New row `cpu`. `usable` is true although no graphics card is.
- `models-catalog.json`: `models.catalog {"task": "embed", "runnable_here": true}`. Bekko is the only embedding model and has
  `default_for_task: true`, before its download, too. `download_bytes` is 171,363,826 here.
- `models-list.json`: `models.list {}` once it is downloaded, before the first question.

The first question loads the model and takes 2 to 4 s; later ones 20 to 50 ms on these servers; the first one after ten quiet minutes 0.2 s.
