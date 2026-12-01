# Restart resume reader samples (1 Dec 2026)

Replies from broca's module serve layer (`LineageRegistry` as `ServeHandler`: `session.send`,
`run.status`, `run.result`, `run.cancel`, `session.subscribe`) for runs a restart cut. The
subscribe frames are encoded with `broca_wire::encode_subscribe_control` /
`encode_subscribe_display`, the encoders the serve loop uses. Recorded in a test rig over a
store on disk, with a scripted provider. Session `store-actor/s1`, project root `/project`, run
id `r1`, send id `k1`: synthetic values only, no production data. Times (`since_ms`) and `mid`
values come from the recording run.

Recorded by `store_actor::differential::restart_cut::samples::capture_restart_resume_reader_samples`
and `store_actor::status_tests::open_recovery::capture_run_end_unrecorded_sample` (broca-module).
They run only when `BROCA_RESTART_RESUME_SAMPLE_DIR` names the output folder.

| # | File | Case |
|---|------|------|
| 1 | `01-paused.run_status.json`, `01-paused.run_result.json` | A run whose reply a short drain cut mid-stream (partial text and tool-call arguments), read after the restart and before it resumes: `state: paused`, `reason`/`pause_reason: restart`, `awaits {party: runner, reason: restart}`, no steps counted. |
| 2 | `02-paused.session_send_retry.json` | `session.send` repeating the paused run's `send_id` while it waits: `{"state":"paused","run_id":"r1","pause_reason":"restart"}`. Nothing is queued or started. |
| 3 | `03-completed.run_status.json`, `03-completed.run_result.json` | The same run after the resume sent the cut step again and it completed. `usage.steps` is 1: the cut attempt is not counted, and its usage, which the provider never reported, is absent. `final_message.text` is only the re-sent reply. |
| 4 | `04-cancel.run_cancel.json`, `04-cancel.run_status.json` | `run.cancel` of a restart-paused run (`"ack"`), then `run.status`: `cancelled`. The model was never called again. |
| 5 | `05-crash-orphan.run_status.json`, `05-crash-orphan.run_result.json` | A run a crash left mid-step, read through the serve layer from a restarted module with restart resumes not yet ready. The serve read opens the session, because it owes recovery, and the open pauses the run first, so callers read `paused`/`restart`, not a refusal. |
| 5 | `05-crash-orphan.stored-read-refusal.json` | The same orphan read from the stored session without opening it (the reader a read uses when no actor may open the session), mapped by `StatusError::serve`: `ServeError::Open` with message `run_end_unrecorded: ...`, class `transient`. Through the serve route this becomes an error reply carrying that message and class. The wire frame bytes were not captured. |
| 6 | `06-restart-loop.run_status.json`, `06-restart-loop.run_result.json` | A run whose first step three consecutive short drains cut: `interrupted`, `reason: restart_loop`, error `{class: permanent, provider_code: restart_loop}`, no indeterminate calls. |
| 7 | `07-subscribe.cut-process.json` | Frames a subscriber attached to the cut process received: the attach `display_reset`, the partial `tool_input_delta`, then the `display_reset` the shutdown seal sends when it stops the run, and the control units up to `paused` (`awaits.reason: restart`). The control lane is replayed on attach, so its units can arrive after live display frames; order within each lane is what counts. The partial text delta streamed before this subscriber attached, so it is not in this capture. |
| 7 | `07-subscribe.resumed-process.json` | Frames from a subscriber attached from the start to the restarted process: the durable control history (`run_started` ... `paused`), the attach `display_reset`, the re-sent step's `text_delta`, then `step_started` (step 1 again), `assistant_message`, `step_finished` and `run_finished` (`completed`). |

`SHA256SUMS` covers every JSON file here.
