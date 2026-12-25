import unittest

from usage.window import window_end


class WindowTest(unittest.TestCase):
    def test_same_day(self):
        self.assertEqual(window_end("2026-03-01T10:00:00"), "2026-03-01T15:00:00")

    def test_past_midnight(self):
        self.assertEqual(window_end("2026-03-01T22:00:00"), "2026-03-02T03:00:00")
