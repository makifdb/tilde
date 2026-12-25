import unittest

from usage.cost import invoice


class InvoiceTest(unittest.TestCase):
    def test_half_cents_round_up(self):
        for tokens, cents in ((100_000, 2), (300_000, 5), (166_666, 2), (166_667, 3), (0, 0)):
            request = {"model": "small", "input": tokens, "output": 0}
            self.assertEqual(invoice([request]), {"small": cents, "total": cents}, tokens)

    def test_half_cent_made_of_many_requests(self):
        requests = [{"model": "small", "input": 1_000, "output": 0}] * 700
        self.assertEqual(invoice(requests)["small"], 11)

    def test_total_adds_rounded_models(self):
        requests = [
            {"model": "small", "input": 100_000, "output": 0},
            {"model": "large", "input": 0, "output": 1_000},
        ]
        self.assertEqual(invoice(requests), {"small": 2, "large": 2, "total": 4})

    def test_no_requests(self):
        self.assertEqual(invoice([]), {"total": 0})
