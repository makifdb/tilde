import re


def numbers(text):
    return re.findall(r"\d", text)
