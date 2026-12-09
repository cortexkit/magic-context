# mc-app-read-samples-v38

This set adds three refusal examples to the
[v37 project memory pack contract](../mc-app-read-samples-v37/README.md).
`origin` and `publisher` describe the named pack even when it cannot be
used. `reason` says why it is not usable. A built-in pack can be blocked
by the registry, or its record can say that the locked package is not
available locally. Neither condition makes it `chosen`.

| Example | Session meta | Project memory stats |
| --- | --- | --- |
| Blocked catalog pack, with publisher | [meta](meta-memory-pack-blocked-catalog.json) | [stats](memories-stats-memory-pack-blocked-catalog.json) |
| Blocked built-in pack | [meta](meta-memory-pack-blocked-built-in.json) | [stats](memories-stats-memory-pack-blocked-built-in.json) |
| Unavailable built-in pack | [meta](meta-memory-pack-unavailable-built-in.json) | [stats](memories-stats-memory-pack-unavailable-built-in.json) |

All v37 JSON examples are carried forward byte for byte. `SHA256SUMS` pins
the complete set in filename order.
