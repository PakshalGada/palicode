import unittest
from solution import word_count


class TestSolution(unittest.TestCase):
    def test_works(self):
        counts = word_count("Hello hello world!")
        self.assertEqual(counts["hello"], 2)
        self.assertEqual(counts["world"], 1)


if __name__ == "__main__":
    unittest.main()
