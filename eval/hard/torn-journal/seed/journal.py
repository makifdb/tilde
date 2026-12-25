"""Append-only session journal, one JSON object per line."""

import json
import os


class CorruptJournal(Exception):
    pass


class Journal:
    def __init__(self, path):
        self.path = path

    def append(self, record):
        with open(self.path, "a", encoding="utf-8") as file:
            file.write(json.dumps(record, ensure_ascii=False) + "\n")
            file.flush()
            os.fsync(file.fileno())

    def load(self):
        if not os.path.exists(self.path):
            return []
        records = []
        with open(self.path, encoding="utf-8") as file:
            for number, line in enumerate(file, 1):
                try:
                    records.append(json.loads(line))
                except json.JSONDecodeError as error:
                    raise CorruptJournal(f"line {number}: {error}") from error
        return records

    def compact(self, keep):
        """Drops all but the last `keep` records."""
        records = self.load()
        with open(self.path, "w", encoding="utf-8") as file:
            for record in records[max(0, len(records) - keep):]:
                file.write(json.dumps(record, ensure_ascii=False) + "\n")
