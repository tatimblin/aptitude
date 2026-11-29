def apply_discount(total_cents: int, percent: int) -> int:
    """Return total after a percentage discount, rounded down to the cent."""
    return total_cents - total_cents * percent // 10
