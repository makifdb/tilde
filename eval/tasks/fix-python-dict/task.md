`score()` looks up a lowercase key, but it uppercases the name first, so
`score("a")` raises `KeyError`. Fix `app.py` so `score("a")` returns 1 and
`score("b")` returns 2, then verify with python3.
