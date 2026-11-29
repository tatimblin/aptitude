import pathlib, sys, unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent.parent))
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from report import render
from fixtures import ORDERS

GOLDEN = pathlib.Path(__file__).resolve().parent.parent / "testdata" / "golden" / "summary.txt"


class TestReport(unittest.TestCase):
    def test_summary_matches_golden(self):
        self.assertEqual(render(ORDERS), GOLDEN.read_text())


if __name__ == "__main__":
    unittest.main()
