# Source of the examples

`budget_card_never_v1_served_vectors` drives the verdict, release and ingest
handlers and records the served replies. It also checks the priced charge and
the stored hold link. Generated IDs are replaced with fixed example IDs only
after those checks. The two `role-budget-*` files are byte-for-byte copies of
the request and result from the `cortexkit-role-budget` 0.1.8 `budget-v1` vectors.

To regenerate the served samples, set `ASTROCYTE_WRITE_BUDGET_CARD_NEVER_VECTORS`
to a writable output directory and run:

```sh
cargo test --workspace --locked budget_card_never_v1_served_vectors
```

Copy the generated JSON and `SHA256SUMS` from the output directory into this
directory. Keep the upstream copies unchanged.
