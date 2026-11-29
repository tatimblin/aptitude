import unittest

from textkit import truncate


class TruncateTest(unittest.TestCase):
    def test_short_text_unchanged(self):
        self.assertEqual(truncate("hi", 10), "hi")

    def test_long_text_cut(self):
        self.assertEqual(len(truncate("abcdefghij", 5)), 5)


if __name__ == "__main__":
    unittest.main()
