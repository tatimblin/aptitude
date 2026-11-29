import unittest

from app.pricing import apply_discount


class ApplyDiscountTest(unittest.TestCase):
    def test_ten_percent(self):
        self.assertEqual(apply_discount(1000, 10), 900)

    def test_zero(self):
        self.assertEqual(apply_discount(1000, 0), 1000)


if __name__ == "__main__":
    unittest.main()
