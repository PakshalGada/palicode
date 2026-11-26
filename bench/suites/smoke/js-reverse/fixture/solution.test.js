import test from "node:test";
import assert from "node:assert/strict";
import { reverse } from "./solution.js";

test("js-reverse", () => {
  assert.equal(reverse("abc"), "cba");
  assert.equal(reverse("hello world"), "dlrow olleh");
});
