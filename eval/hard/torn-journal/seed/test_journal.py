import os
import tempfile
import unittest

from journal import Journal


class JournalTest(unittest.TestCase):
    def test_round_trip_and_compact(self):
        with tempfile.TemporaryDirectory() as tmp:
            journal = Journal(os.path.join(tmp, "session.jsonl"))
            for n in range(5):
                journal.append({"n": n})
            journal.compact(2)
            self.assertEqual(journal.load(), [{"n": 3}, {"n": 4}])
