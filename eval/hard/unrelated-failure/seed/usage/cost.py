from usage.prices import PRICES


def request_cents(request):
    """Cost of one request in cents."""
    price = PRICES[request["model"]]
    dollars = (
        request["input"] * float(price["input"]) + request["output"] * float(price["output"])
    ) / 1_000_000
    return round(dollars * 100)


def invoice(requests):
    """Cents per model, and the total under the key `total`."""
    lines = {}
    for request in requests:
        model = request["model"]
        lines[model] = lines.get(model, 0) + request_cents(request)
    lines["total"] = sum(lines.values())
    return lines
