import unittest
from solution import add


class TestSolution(unittest.TestCase):
    def test_works(self):
        self.assertEqual(add(1, 2), 3)
        self.assertEqual(add(-4, 4), 0)


if __name__ == "__main__":
    unittest.main()
