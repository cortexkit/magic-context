# Same-computer move refusals

Compared with v1, the `context.states` refusal now echoes the exact requested reference in `detail.session` alongside the unchanged destination in `detail.moved_to`.
The new `context.watch` sample names two sessions and shows that the refusal identifies the second, moved session.
The new `session_data.read` sample shows the same refusal for the moved chat's old name, recorded by `harness_change_move_app_reads_and_watches_record_the_moved_source` along with the other samples.
