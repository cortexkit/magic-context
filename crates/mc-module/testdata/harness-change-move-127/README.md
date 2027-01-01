# Harness change and move fingerprints since context schema 127

Schema 127 adds eight local tables for shared-memory versions, delivery state,
change notes and conversion progress. A move copies none of these tables.

Only the context store's digests differ from schema 126; the session store,
the replies and the views are the same bytes.

Schema 128 adds one local column and its index to the summaries' table and
changes the three triggers of their word index. It also sets an option of the
memories' and the primers' word index, so that a deleted text's words go at once. Again only the context store's
digests differ.
