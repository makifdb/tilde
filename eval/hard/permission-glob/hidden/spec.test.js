import assert from "node:assert";
import { test } from "node:test";
import { matches } from "../src/glob.js";

const RULES = {
  "1 star": [
    ["*.rs", "a.rs", true],
    ["a*", "a", true],
    ["*", "a/b", false],
    ["a.c", "abc", false],
  ],
  "2 question mark": [
    ["?", "🦀", true],
    ["a?b", "a/b", false],
    ["a?", "a", false],
  ],
  "3 double star": [
    ["src/**/a", "src/a", true],
    ["src/**/a", "src/x/y/a", true],
    ["src/**/a", "srca", false],
    ["**/a", "a", true],
    ["**/a", "x/ba", false],
    ["src/**", "src/a/b", true],
    ["src/**", "src", false],
    ["**", "a/b", true],
    ["a**", "a/b", false],
    ["a**b", "axxb", true],
    ["a/**/**/b", "a/b", true],
  ],
  "4 brackets": [
    ["[a-c]x", "bx", true],
    ["[a-c]x", "dx", false],
    ["[!a]", "b", true],
    ["[!a]", "a", false],
    ["a[!b]c", "a/c", false],
    ["[]a]", "]", true],
    ["[!]a]", "]", false],
    ["[!]a]", "b", true],
    ["[a", "[a", true],
    ["[a/b]", "[a/b]", true],
    ["[a-]", "-", true],
    ["[^a]", "^", true],
    ["[é🦀]", "🦀", true],
  ],
  "5 braces": [
    ["{a,b}.js", "b.js", true],
    ["{a,b}.js", "c.js", false],
    ["a{,.min}.js", "a.js", true],
    ["a{,.min}.js", "a.min.js", true],
    ["{a,{b,c}d}", "cd", true],
    ["{a,{b,c}d}", "c", false],
    ["{src/*,test}/x", "src/a/x", true],
    ["{a}", "{a}", true],
    ["{a}", "a", false],
    ["{a,b", "{a,b", true],
    ["a,b}", "a,b}", true],
    ["{a,b}{c,d}", "bc", true],
    ["{src,test}/**", "test/a/b", true],
    ["{a,**}/x", "p/q/x", true],
  ],
  "6 escapes": [
    ["\\*", "*", true],
    ["\\*", "a", false],
    ["{a\\,b,c}", "a,b", true],
    ["{a\\,b,c}", "b", false],
    ["[\\]]", "]", true],
    ["[a\\-c]", "b", false],
    ["\\{a,b}", "{a,b}", true],
    ["a\\", "a\\", true],
    ["\\!a", "!a", true],
  ],
  "7 negation": [
    ["!*.rs", "a.js", true],
    ["!*.rs", "a.rs", false],
    ["!!a", "!a", false],
    ["!!a", "a", true],
  ],
  "8 hidden names": [
    ["*", ".env", false],
    ["?env", ".env", false],
    ["[.]env", ".env", false],
    ["**", "a/.git/config", false],
    ["**/config", ".git/config", false],
    [".*", ".env", true],
    ["\\.env", ".env", true],
    ["**/.env", "a/b/.env", true],
    ["{.env,a}", ".env", true],
    ["a*", "a.b", true],
    ["*/.git/*", "a/.git/config", true],
  ],
};

for (const [rule, cases] of Object.entries(RULES)) {
  test(rule, () => {
    for (const [pattern, path, expected] of cases) {
      assert.strictEqual(matches(pattern, path), expected, `${pattern} on ${path}`);
    }
  });
}

test("hostile patterns are fast", () => {
  const started = Date.now();
  assert.ok(!matches(`${"*a".repeat(30)}*b`, "a".repeat(200)));
  assert.ok(!matches(`${"**/a/".repeat(20)}b`, "a/".repeat(100) + "c"));
  assert.ok(Date.now() - started < 3000);
});
