import test from "node:test";
import assert from "node:assert/strict";
import { add } from "./solution.js";

test("js-add", () => {
  assert.equal(add(1, 2), 3);
  assert.equal(add(-4, 4), 0);
});
