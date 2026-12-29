# Repeated send after a chat was replaced: serializer preview

Private source `a4b965e96`, test tree `fe391ae6`, Linux job `01a2c017-fb09-765e-8da8-2592ff89be3d`. The six files are raw response bodies from synthetic sessions, not full frames. No real chat or service credential was used.

* `session.send.error.json`, `session.send_status.error.json` and `send.status.error.json` are byte-identical ERROR bodies. `execute_route_request` called a handler that returned the typed replaced-chat refusal. This tests the real encoder, not the actor's decision to refuse. `outcome_unknown` is terminal. It does not say the message was delivered, or that nothing ran. Do not retry it under either the same or a new ID.
* `absent.error.json` is the existing `unknown_send` ERROR for an ID the caller cannot find. It is not evidence that the runner detected a displaced message.
* `known.result.json` is a completed, delivered RESPONSE. Both status names returned identical bytes for both known and absent IDs.
* `pending.result.json` is a pending RESPONSE from the regular queue test. The status after restart and the repeated send matched the original reply.

The three controls use the runner service with synthetic model replies. The registered service, actual replacement, sender authorization and held-message cases still need their own checks. This preview does not authorize enabling Restore.
