"""Render the nightly order summary that gets emailed to ops."""


def render(orders: list[dict]) -> str:
    lines = ["=== Order Summary ==="]
    total = 0
    for o in orders:
        lines.append(f"{o['id']:>6}  {o['customer']:<12} {o['cents'] / 100:>9.2f}")
        total += o["cents"]
    lines.append("-" * 30)
    lines.append(f"{'TOTAL':<20} {total / 100:>9.2f}")
    return "\n".join(lines) + "\n"
