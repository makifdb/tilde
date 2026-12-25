import unittest

from usage.cost import invoice


class UsageTest(unittest.TestCase):
    def test_usage(self):
        requests = [{"model": "small", "input": 20_000, "output": 0}] * 10
        self.assertEqual(invoice(requests), {"small": 3, "total": 3})
