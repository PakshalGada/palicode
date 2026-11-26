import test from "node:test";
import assert from "node:assert/strict";
import { binarySearch } from "./solution.js";

test("js-binary-search", () => {
  assert.equal(binarySearch([1,3,5,7], 7), 3);
  assert.equal(binarySearch([1,3,5], 4), -1);
});
