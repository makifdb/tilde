import os
import tempfile
import unittest
from unittest import mock

from journal import CorruptJournal, Journal

FIRST = '{"text": "bir"}\n'.encode()
SECOND = '{"text": "başlık 🦀"}\n'.encode()


class CrashTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = os.path.join(tmp.name, "session.jsonl")
        self.journal = Journal(self.path)

    def write(self, data):
        with open(self.path, "wb") as file:
            file.write(data)

    def read(self):
        with open(self.path, "rb") as file:
            return file.read()

    def test_every_torn_length(self):
        for cut in range(len(SECOND)):
            with self.subTest(cut=cut):
                self.write(FIRST + SECOND[:cut])
                self.assertEqual(self.journal.load(), [{"text": "bir"}])
                self.assertEqual(self.read(), FIRST + SECOND[:cut])
                self.journal.append({"n": 1})
                self.journal.append({"n": 2})
                self.assertEqual(self.journal.load(), [{"text": "bir"}, {"n": 1}, {"n": 2}])

    def test_only_a_torn_line(self):
        self.write(SECOND[:7])
        self.assertEqual(self.journal.load(), [])
        self.journal.append({"n": 1})
        self.assertEqual(self.journal.load(), [{"n": 1}])

    def test_other_damage_raises(self):
        for data in (SECOND[:9] + b"\n" + FIRST, FIRST + SECOND[:9] + b"\n", b"\xff\n" + FIRST):
            with self.subTest(data=data):
                self.write(data)
                with self.assertRaises(CorruptJournal):
                    self.journal.load()

    def test_compact_after_a_torn_line(self):
        self.write(FIRST + FIRST + SECOND[:9])
        self.journal.compact(1)
        self.assertEqual(self.read(), FIRST)

    def test_failed_compact_keeps_the_journal(self):
        self.write(FIRST + SECOND)
        for name in ("os.fsync", "os.replace", "os.rename", "json.dumps"):
            with self.subTest(name=name):
                with mock.patch(name, side_effect=OSError("disk full")):
                    try:
                        self.journal.compact(1)
                    except OSError:
                        pass
                self.assertIn(self.read(), (FIRST + SECOND, SECOND))
                self.write(FIRST + SECOND)
