After a power loss some sessions no longer open. Make `journal.py` survive a crash at any
point:

- A record counts only once its newline is on disk. An unfinished last line is ignored, and
  records appended later must be readable.
- Damage anywhere else must still raise `CorruptJournal`, not be skipped silently.
- `load` must not modify the file.
- A crash during `compact` must leave either the old or the new journal, never less.
