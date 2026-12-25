def merge_events(streams):
    """Merges event streams into one list ordered by time.

    An event that equals an earlier one is dropped. Events with the same time keep the order
    of the streams, then their order inside the stream. The inputs are not modified.
    """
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
