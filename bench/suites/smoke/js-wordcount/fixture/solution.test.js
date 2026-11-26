import test from "node:test";
import assert from "node:assert/strict";
import { wordCount } from "./solution.js";

test("js-wordcount", () => {
  const counts = wordCount("Hello hello world!");
  assert.equal(counts.hello, 2);
  assert.equal(counts.world, 1);
});
