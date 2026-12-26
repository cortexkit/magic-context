# `embed.batch` and `embed.result` wire samples v1

These samples come from the module's handlers, using a CPU-only
`test-minilm` preload backed by the deterministic test engine. Each file
contains one request and its reply body. The test embeds the handler's JSON
bytes without re-encoding them, except for the ID substitutions listed below.
Channel errors use the protocol's `ErrorBody` serialization (`code` and
`message` at the top level); successful responses, including failed-job status
replies, retain the handler's `result` wrapper. Binary frame headers are not
included. `SHA256SUMS` hashes the JSON files, including their trailing newlines.

| File | What it shows |
| --- | --- |
| `batch-job.json` | An over-budget `embed.batch` request returns a durable job ID. |
| `batch-key-conflict.json` | The `request_key` of the paged job, sent again after the model behind the name got another fingerprint. |
| `batch-inline.json` | An under-budget `embed.batch` request returns vectors inline. |
| `queued.json` | Page 0 is not committed yet; the job is queued. |
| `running.json` | Page 0 is not committed yet; the job is running. |
| `running-page-0.json` | Page 0 is readable while the job is running, with one page available. |
| `done-page-0.json` | Page 0 of the finished three-page job. The shortest text comes first. |
| `done-page-1.json` | Page 1 of the same job. |
| `done-page-2.json` | Page 2 of the same job. |
| `page-after-last.json` | Page 3, right after the last page of the finished job: the job's status, no rows. |
| `page-out-of-range.json` | Page 4 is out of range for this finished job. |
| `unknown-job.json` | A job ID that was never issued. |
| `expired-job.json` | The deadline job after its result retention expired. |
| `failed-transient-deadline.json` | Execution TTL expiry: `failed_transient` with `deadline_exceeded`. |
| `failed-permanent.json` | A job that failed for good before its first page, here because a model file is damaged. |
| `ignored-params.json` | An omitted `page` defaults to 0 even when the client sends `cursor` and other extra members. |

The page cases share one job, which the module's normal background executor
runs. The test holds the job at its per-request-digest lock for `queued.json`
and then lets it make one engine call at a time by holding the only execution
permit, so page 0 can be read while pages 1 and 2 don't exist yet. For the
expiry cases, the test advances the time passed to the real purge operation to
the execution deadline and then to the end of the job's 1 ms retention window.
No request makes the test engine fail for good, so for `failed-permanent.json`
the test ends a queued job itself, through the function that records failures.

The only normalization is of generated `job_id` values: request
`params.job_id` and response `result.job_id` become `job-paged-sample`,
`job-deadline-sample`, or `job-permanent-sample` for the respective jobs.
The same placeholder denotes the same job across files. `job-never-issued`
is the literal unknown ID supplied to the handler. No timestamps are present;
the fixture's `module_generation` and `job_module_generation` are already fixed
at 1. Vectors are included in full, with no truncation or rounding by the
sample writer.

Regenerate from the repository root on the Linux build server, with the
`SYNAPSE_TEST_DETERMINISTIC_*` overrides unset:

```sh
SYNAPSE_REGENERATE_EMBED_RESULT_SAMPLES="$PWD/new-samples" cargo test --locked -p synapse-module \
  --features test-support --lib \
  embed_job::embed_result_samples_tests::embed_result_samples_v1_are_current -- --exact
```

The variable names a folder that gets the new files, because the build server
keeps the sources read-only. Bring that folder back and copy its files here.
Without the variable the test checks the files and `SHA256SUMS`
without rewriting them.
