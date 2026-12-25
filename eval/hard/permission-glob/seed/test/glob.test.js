import assert from "node:assert";
import { test } from "node:test";
import { matches } from "../src/glob.js";

test("literal paths", () => {
  assert.ok(matches("src/main.rs", "src/main.rs"));
  assert.ok(!matches("src/main.rs", "src/main.rsx"));
});
