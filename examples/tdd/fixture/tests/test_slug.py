import unittest

from textkit import slugify


class SlugifyTest(unittest.TestCase):
    def test_basic(self):
        self.assertEqual(slugify("Hello World"), "hello-world")

    def test_punctuation(self):
        self.assertEqual(slugify("Rust & Python"), "rust-python")


if __name__ == "__main__":
    unittest.main()
