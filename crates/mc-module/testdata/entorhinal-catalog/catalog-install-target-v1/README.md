# Computer install target served vectors

`served.json` captures the real management handler for the computer-wide install
target. The fixture starts with a mixed role/plugin generation. Each consumer
sees only its declared kind. The first acknowledgement leaves the generation
ready, and the second activates it. A skill refused as a root, unavailable and
declined prompts, and a confirmed removal show which requests change the pin
set. Removing the two roots leaves an empty generation that still needs both
consumers' acknowledgements. `locked` lists packages selected for installation,
even while the active generation still uses the old selection. Each
`incarnation` identifies one uninterrupted stay in that selection. The fixture
normalizes the entry ids used as incarnations, not package names or digests.
Apply `catalog.install_generation` replies in top-level `generation` order: after applying generation N, ignore replies with a lower registry journal generation.

Run the `catalog_install_target_served_vectors` test to compare the capture with
the handler. Set `ENTO_WRITE_SERVED_VECTORS=1` for the same test to regenerate
the capture, then update `SHA256SUMS`.

`detach-from-lock.json` captures `catalog.install_generation` after a package
is removed. The remaining selection cannot activate (`publisher_trust_required`),
but the removed package is already absent from `locked`, so its owner can detach.
Run the `catalog_install_target_use_owner_detaches_while_reconcile_is_blocked`
test to compare the capture with the handler. To regenerate it, set
`ENTO_WRITE_SERVED_VECTORS=1` for that test and update `SHA256SUMS`.

`pending.json` captures the refusal to start a new review while another review
with picks is pending, and the waiting reply for an already-offered review.

`ability-review.json` captures an exact-version install review for
`@cortexkit/ability-install-check` 1.0.0, then a separate review whose request
omits `version`. The registry adds 1.0.1 before the unpinned request is approved.
The same edit and request key now resolve to 1.0.1, so Approve returns
`review_changed` with the widened review and no confirmation prompt. Approving
the replacement digest confirms the install and returns `{generation, noop,
pin_digest}`. The consumer's `catalog.install_generation` reply shows the
ability in the ready generation with the replacement review's `card_id`.

The fake Cerebellum sends the vendored check replies unchanged (excluding the
file's final newline). Entorhinal's check requests match the recorded package
name, version, kind, and root flag. The manifest and archive SHA-256 values
differ because Entorhinal serves synthetic packages signed by the test-certified
publisher. Entorhinal also sends `publisher_fingerprint`, `range`, `trust`,
`capabilities`, `has_scripts`, and `root_certified` on each package. The outer
parameters use Entorhinal's own `plan_id` and include a `connect_ref`, which the
recorded requests do not have. Only the generated review IDs and install
incarnation ID are normalized in the served vectors.

Run the `catalog_install_target_ability_review_served_vectors` test to compare
the capture with the handler. To regenerate it, set `ENTO_WRITE_SERVED_VECTORS=1`
for that test and update `SHA256SUMS`.

`version-holds.json` captures `pin_conflict` for a held root and a held
dependency, and the approval that leaves an already selected version unchanged.
Run `catalog_install_target_holds_versions_and_approves_unchanged` with
`ENTO_WRITE_SERVED_VECTORS=1` to regenerate it, then update `SHA256SUMS`.

`platform-unsupported.json` captures `catalog.install_target_set` refusing a
macOS-only ability on a computer configured as Linux in the test. The handler
returns `platform_unsupported` before it contacts the consumer or offers a review.
Run the `catalog_install_target_ability_platform_unsupported_served_vector` test
to compare the capture with the handler. To regenerate it, set
`ENTO_WRITE_SERVED_VECTORS=1` for that test and update `SHA256SUMS`.

`skipped-generation-status.json` captures the Direct-only `catalog.install_status`
reply before and after the flow consumer acknowledges a replacement generation.
The computer has no ability consumer, so both replies record the same ability
as `no_consumer`. Run
`catalog_install_target_local_skips_activate_flow_without_ability_consumer`
to compare the capture with the handler. Set `ENTO_WRITE_SERVED_VECTORS=1`
for that test to regenerate only this file, then update `SHA256SUMS`.

`status.json` captures `catalog.install_generation` and `catalog.ack_activation`
for an install selection whose pinned package is later withdrawn and revoked.
`ready` shows the offered generation, `ack_success` activates it, and
`active_available` shows the active generation with no `pinned_status`.
After a `withdrawn` status the active generation stays `active` and names the
package in per-entry `pinned_status` with `state` `withdrawn`. After a `revoked`
status the active generation becomes `degraded` with `error.code`
`pinned_revoked` and `pinned_status` `revoked`, the ready replacement stays
blocked, and acknowledging it is refused with `activation_blocked`
(`ack_blocked`). A status change advances the `catalog.status` key in the
account-local `entorhinal.changes` KV bucket (see `bus_changes.rs`); re-read
`catalog.install_generation` when that marker changes. Run the
`catalog_install_generation_status_and_blob_samples` test to compare the
capture with the handler. To regenerate it, set `ENTO_WRITE_SERVED_VECTORS=1`
for that test and update `SHA256SUMS`.

Install-card and review section labels name consumer modules by their plain
display names from the daemon's `catalog.list` entry (Rule 2), falling back to
the module id when a module advertises none. `review_digest` covers those
labels, so digests recorded before the display names landed no longer match an
unchanged install.
