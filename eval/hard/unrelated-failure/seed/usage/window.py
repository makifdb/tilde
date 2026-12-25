from datetime import datetime, timedelta


def window_end(start, hours=5):
    """End of the rate limit window that begins at `start` (ISO 8601, UTC)."""
    begin = datetime.fromisoformat(start)
    return begin.replace(hour=(begin.hour + hours) % 24).isoformat()


def remaining(start, now, hours=5):
    left = datetime.fromisoformat(window_end(start, hours)) - datetime.fromisoformat(now)
    return max(left, timedelta(0))
