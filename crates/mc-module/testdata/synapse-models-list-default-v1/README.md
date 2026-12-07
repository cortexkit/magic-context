# `models.list` default lane samples

- `both-tasks-marked.json`: Qwen3 embed and GTE rerank are installed; the rows
  are marked `"embed"` and `"rerank"`, respectively.
- `one-pair-installed.json`: only the GTE pair is installed, so GTE is selected
  for both tasks even though Qwen3 is the compiled embed preference.
- `nothing-installed.json`: no catalog lanes are installed, so there are no rows
  and no default marks.

The samples capture responses from the `models.list` handler using catalog install
records and pinned lane fingerprints. To regenerate them, run:

```sh
SYNAPSE_REGENERATE_MODELS_LIST_DEFAULT_SAMPLES=1 cargo test --locked -p synapse-module --lib models_list_default_samples_v1_are_current
```
