# Memory profile replacement checks

`exchanges.json` captures the real Magic Context `catalog_consumer.check`
handler. The request and reply strings are the consumer JSON bodies. The old
pin comes from `active_packages`, the closure of this computer's active
install generation. `update-no-asks` keeps the same policy; `update-added-task`
adds a nightly documentation task. `first-install` asks without a replacement.
`replaces-mismatch` points at a pin that is no longer active.
`replaced-package-unavailable` names the active pin but its archive cannot be
read. Entorhinal classifies the latter refusal as retryable by the prefix in
`reason`; the consumer does not set a separate retry flag.

The test uses the checked-in legal profile template, under a sample publisher
and package name, and serves its members in memory. Manifest hashes match the
fixture's exact `ck.json` bytes; archive hashes address in-memory fixtures, not
published tar files.

`upstream/` contains the unmodified direct consumer-check samples from
Entorhinal `catalog-consumer-replaces-v1.1` and
`catalog-auto-updates-v1.1-pretag`. The replaces requests use plugin pins; the
replay substitutes the memory fixture's pins and leaves the other request
metadata in place. The `null-update` sample's stand-in plugin reply and the
paired phone's requests are not memory-profile consumer messages. The pretag
`consumer-automatic` request names a memory profile but omits `replaces`:
the replay substitutes the fixture digests and supplies the exact active pin.
It compares the reply byte for byte except for `card_section`: Magic Context
keeps its real consent card, not the pretag stand-in's card text.

From the repository root:

```sh
cargo test -p mc-module --lib --locked asks_check_
MC_WRITE_PACK_ASKS_VECTORS=1 cargo test -p mc-module --lib --locked asks_check_recorded_exchanges
(cd crates/mc-module/testdata/mc-memory-pack-asks-v1 && shasum -a 256 README.md exchanges.json upstream/*.json > SHA256SUMS)
```
