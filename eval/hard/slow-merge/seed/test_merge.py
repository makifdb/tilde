import unittest

from merge import merge_events


class MergeTest(unittest.TestCase):
    def test_orders_and_drops_duplicates(self):
        first = [{"time": 1, "text": "a"}, {"time": 3, "text": "c"}]
        second = [{"time": 1, "text": "a"}, {"time": 2, "text": "b"}]
        self.assertEqual([e["text"] for e in merge_events([first, second])], ["a", "b", "c"])
