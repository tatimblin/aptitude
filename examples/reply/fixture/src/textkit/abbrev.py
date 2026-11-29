from ._abbrev_table import ABBREVIATIONS


def expand_abbreviations(text: str) -> str:
    """Replace known abbreviations with their long form."""
    words = text.split(" ")
    return " ".join(ABBREVIATIONS.get(w, w) for w in words)
