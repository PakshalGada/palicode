import test from "node:test";
import assert from "node:assert/strict";
import { fizzbuzz } from "./solution.js";

test("js-fizzbuzz", () => {
  assert.equal(fizzbuzz(1), "1");
  assert.equal(fizzbuzz(3), "Fizz");
  assert.equal(fizzbuzz(5), "Buzz");
  assert.equal(fizzbuzz(15), "FizzBuzz");
});
