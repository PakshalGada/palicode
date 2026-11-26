import unittest
from solution import is_palindrome


class TestSolution(unittest.TestCase):
    def test_works(self):
        self.assertTrue(is_palindrome("racecar"))
        self.assertTrue(is_palindrome("A man, a plan, a canal: Panama"))
        self.assertFalse(is_palindrome("hello"))


if __name__ == "__main__":
    unittest.main()
