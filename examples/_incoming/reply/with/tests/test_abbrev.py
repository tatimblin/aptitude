import unittest

from textkit import expand_abbreviations


class AbbrevTest(unittest.TestCase):
    def test_expands(self):
        self.assertEqual(expand_abbreviations("cats vs. dogs"), "cats versus dogs")


if __name__ == "__main__":
    unittest.main()
