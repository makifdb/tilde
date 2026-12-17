numbers(text) should return whole digit runs, but the regex matches single
digits. Fix app.py so numbers("a12 b34") == ["12", "34"].
