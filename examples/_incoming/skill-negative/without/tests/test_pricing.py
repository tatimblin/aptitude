from app.pricing import apply_discount

def test_ten_percent():
    assert apply_discount(1000, 10) == 900

def test_zero():
    assert apply_discount(1000, 0) == 1000
