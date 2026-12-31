# Harness change and move fingerprints at context schema 127

Schema 127 adds eight local tables for shared-memory versions, delivery state,
change notes and conversion progress. A move copies none of these tables.

Only the context store's digests differ from schema 126; the session store,
the replies and the views are the same bytes.
