# Synapse `models.list` and `models.catalog` replies, v1

Real replies from the live Synapse module (`d435e054`) on an Apple M5 Max,
30 Nov 2026, recorded with `subc_call`. Nothing is normalized.

- `macos-models-list.json`: `models.list`. It lists only lanes that are
  **installed and runnable** on this machine: the Metal reranker and two
  Qwen3 embedding lanes (Neural Engine and Metal). A model that isn't
  downloaded, or a lane whose backend this machine can't run, has **no row**.
- `macos-models-catalog.json`: `models.catalog`. Every catalog model, each with
  `install_state` (`installed` or `not_installed`) and `backends[]` rows of
  `{backend, lane_id, fingerprint, installed, runnable, reason, self_check}`.
  `qwen3-reranker-0.6b` shows a model that isn't downloaded; the `cuda` and
  `vulkan` rows show backends this machine can't run (`reason:
  "not_supported_on_platform"`).

CUDA and Vulkan replies follow from the next Linux and Windows certification runs.
