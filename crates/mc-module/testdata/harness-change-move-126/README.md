# Harness change and move witnesses at context schema 126

Schema 126 adds two local tables: the runner chats of Magic Context's own that
still have to be deleted, and the marks that stop a late result from being
stored after a deletion. A move copies neither of them.

Only the context store's digests differ from schema 125; the session store,
the replies and the views are the same bytes.
