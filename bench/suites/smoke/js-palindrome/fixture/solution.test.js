import test from "node:test";
import assert from "node:assert/strict";
import { isPalindrome } from "./solution.js";

test("js-palindrome", () => {
  assert.equal(isPalindrome("racecar"), true);
  assert.equal(isPalindrome("A man, a plan, a canal: Panama"), true);
  assert.equal(isPalindrome("hello"), false);
});
