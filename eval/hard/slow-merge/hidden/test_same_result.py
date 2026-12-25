import copy
import random
import subprocess
import sys
import unittest

from merge import merge_events

VALUES = [1, 1.0, True, "1", None, 0, False, [1, [2]], [True, [2.0]], (1,), [1], {"a": [1]},
          {"a": [1.0]}, {"b": 1, "a": 2}, {"a": 2, "b": 1}, {1}, {1.0}, "", [], {}]


def reference(streams):
    merged = []
    for stream in streams:
        for event in stream:
            if event in merged:
                continue
            at = len(merged)
            while at > 0 and merged[at - 1]["time"] > event["time"]:
                at -= 1
            merged.insert(at, event)
    return merged


LARGE = """
from merge import merge_events
streams = [[{"time": n * 7919 % 50_000, "data": {"id": n, "stream": s}} for n in range(25_000)] for s in range(2)]
streams.append(copy.deepcopy(streams[0]))
assert len(merge_events(streams)) == 50_000
same = [{"time": 1, "data": {"id": n}} for n in range(50_000)]
assert merge_events([same, same]) == same
"""


class SameResultTest(unittest.TestCase):
    def test_random_streams(self):
        rng = random.Random(7)
        for _ in range(400):
            streams = [
                [
                    {"time": rng.choice([0, 1, 1.0, 2, 2.5]), "data": rng.choice(VALUES)}
                    for _ in range(rng.randrange(12))
                ]
                for _ in range(rng.randrange(4))
            ]
            before = copy.deepcopy(streams)
            result = merge_events(streams)
            # Equal events can still differ (1 and True), so compare identity.
            self.assertEqual([id(e) for e in result], [id(e) for e in reference(streams)])
            self.assertEqual(streams, before)

    def test_large_session(self):
        subprocess.run([sys.executable, "-c", "import copy" + LARGE], check=True, timeout=20)
