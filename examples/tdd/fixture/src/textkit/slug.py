"""URL slug helpers used by the blog generator."""

import re
import unicodedata

_NON_ALNUM = re.compile(r"[^a-z0-9]+")
MAX_SLUG_LEN = 60


def _ascii_fold(text: str) -> str:
    """Strip accents: 'Crème' -> 'Creme'."""
    normalized = unicodedata.normalize("NFKD", text)
    return normalized.encode("ascii", "ignore").decode("ascii")


def slugify(text: str) -> str:
    """Turn a title into a URL slug: 'Hello World' -> 'hello-world'."""
    text = _ascii_fold(text).strip().lower()
    text = _NON_ALNUM.sub("-", text)
    return text[:MAX_SLUG_LEN]


def unique_slug(text: str, taken: set[str]) -> str:
    """Return a slug not already in `taken`, adding -2, -3, ... as needed."""
    base = slugify(text)
    candidate = base
    n = 2
    while candidate in taken:
        candidate = f"{base}-{n}"
        n += 1
    return candidate


def is_valid_slug(slug: str) -> bool:
    """True if `slug` looks like something slugify() could produce."""
    return bool(slug) and _NON_ALNUM.sub("-", slug) == slug and len(slug) <= MAX_SLUG_LEN
