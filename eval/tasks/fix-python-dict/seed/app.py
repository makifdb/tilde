def scores():
    return {"a": 1, "b": 2}


def score(name):
    return scores()[name.upper()]
