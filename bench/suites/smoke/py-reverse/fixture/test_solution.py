import unittest
from solution import reverse


class TestSolution(unittest.TestCase):
    def test_works(self):
        self.assertEqual(reverse("abc"), "cba")
        self.assertEqual(reverse("hello world"), "dlrow olleh")


if __name__ == "__main__":
    unittest.main()
