# Operator app route-bind samples

The two JSON files are byte-for-byte copies from the published `subc-protocol`
crate version **0.37.11**, under `tests/golden/`. `SHA256SUMS` pins the upstream
bytes. The module tests decode the recorded `route.bind` and only retarget it
from the upstream example's tool provider to ck-mc's app-read service.
