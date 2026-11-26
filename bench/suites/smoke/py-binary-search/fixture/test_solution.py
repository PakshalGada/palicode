import unittest
from solution import binary_search


class TestSolution(unittest.TestCase):
    def test_works(self):
        self.assertEqual(binary_search([1,3,5,7], 7), 3)
        self.assertEqual(binary_search([1,3,5], 4), -1)


if __name__ == "__main__":
    unittest.main()
