def truncate(text: str, width: int) -> str:
    """Shorten text to at most `width` characters."""
    if len(text) <= width:
        return text
    return text[:width]
