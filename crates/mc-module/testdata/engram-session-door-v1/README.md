# Session-door samples

Each JSON file contains the request and unmodified reply bodies recorded from
the real daemon's `session-door`, called as the attested `reserved:basal`
module. Offsets and limits count bytes; payloads are lowercase hexadecimal.

## Reads and retention without a cut

These requests omit `cutId` and run on a computer without cloud backup. The
test admits two records, `abc` and `defg`, at offsets 0 and 3, making the
durable end 7.

| File | Recorded behavior |
| --- | --- |
| `read-mid-stream.json` | Read across the record boundary, starting inside the first record. |
| `read-end.json` | Empty read at the durable end. |
| `read-out-of-range.json` | Read beyond the end, with `detail.streamEnd`. |
| `read-too-large.json` | Limit above 1 MiB, with `detail.cap`. |
| `read-invalid-session.json` | Malformed session reference, with `detail.field`. |
| `digest-durable-end.json` | Digest at the default durable end. |
| `digest-earlier-end.json` | Digest at the first record end. |
| `digest-empty.json` | Digest of empty input at end zero. |
| `digest-out-of-range.json` | Digest beyond the end, with `detail.streamEnd`. |
| `digest-unindexed.json` | Digest at an offset inside a record. |
| `checkpoint-no-cloud.json` | Checkpoint refused `cloud_backup_off`. |
| `trim-no-cloud.json` | Trim refused `cloud_backup_off`. |
| `discard-local-floor.json` | Discard sets the local floor to the durable end. |
| `read-below-floor.json` | Read below the discard-created floor. |
| `digest-below-floor.json` | Digest below the discard-created floor. |

Checkpoint and trim cannot establish a floor without cloud backup on this
computer. The below-floor examples instead follow `session.discard`; they do
not demonstrate a cloud-confirmed trim.

## Cut-bound reads

Each request calls `session.read {sessionRef, fromOffset, limit, cutId}`. Stop
and Retry follow the [stream method refusals in the session writer contract](../../SESSION_WRITER_CONTRACT.md#stream-method-refusals).

| File | Recorded behavior | Next |
| --- | --- | --- |
| `read-cut-takeover-closed.json` | `cut_takeover_closed`: the receiver's takeover failed permanently before importing the stream. | Stop |
| `read-cut-closed-released.json` | `cut_takeover_closed`: the receiver released the cut after accepting it. | Stop |
| `read-cut-closed-aborted.json` | `cut_takeover_closed`: the receiver aborted the takeover. | Stop |
| `read-cut-closed-source-aborted.json` | `cut_takeover_closed`: the source aborted the cut. | Stop |
| `read-cut-digest-mismatch.json` | `cut_digest_mismatch`: a source record disagrees with the verified index for the frozen range. | Stop |
| `read-cut-import-pending.json` | `cut_import_pending`: the receiver has not imported the stream and takeover can still complete. | Retry |
| `read-cut-not-published.json` | `cut_not_published`: the cut ID is unknown. | Retry |
| `read-cut-item-missing.json` | `cut_item_missing`: the cut is readable but has no item for this session and caller's stream. | Stop |
| `read-cut-range-not-local.json` | `cut_range_not_local`: the source history is missing from both the WAL and eligible cloud history. | Stop |
| `read-cut-page.json` | A successful page with `digest`, `floor` and `midstate`. | — |

## Regenerating the samples

The contract test compares the full set of regenerated requests and replies
against these files. To inspect regenerated values without overwriting them:

```sh
ENGRAM_SESSION_DOOR_SAMPLE_OUTPUT=/absolute/path/samples.json \
  cargo test -p engram-module --locked --test session_door_contract_samples \
  session_door_contract_samples_match_production_replies -- --exact --test-threads=1
```

Review the filename-to-sample map before updating individual files. Unset the
variable to run the comparison. After updating samples or this README, run in
this directory:

```sh
(export LC_ALL=C; shasum -a 256 README.md *.json > SHA256SUMS)
```
