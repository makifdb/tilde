# Permission globs

`matches(pattern, path)` returns whether the pattern matches the whole path. Paths are
relative and use `/`. Matching is case-sensitive and works on Unicode code points.

1. `*` matches any number of characters except `/`, also none.
2. `?` matches one character except `/`.
3. `**` as a whole segment matches any number of segments, also none. So `src/**/a` matches
   `src/a`, and `**/a` matches `a`. At the end it needs at least one segment: `src/**` matches
   `src/a/b` but not `src`. Anywhere else, `**` is the same as `*`.
4. `[abc]`, `[a-z]` match one listed character; `[!a]` one that is not listed. Neither
   matches `/`. A `]` right after `[` or `[!` is a listed character. Without a closing `]` in
   the same segment, `[` is a normal character.
5. `{a,b}` matches any of the alternatives. They can be empty, nested, and contain `/` and
   other wildcards. `{a}` and an unclosed `{` are normal characters.
6. `\` makes the next character normal, also inside brackets and braces. At the end of the
   pattern it is a normal character.
7. A leading `!` inverts the result of the rest of the pattern. Further `!` are normal
   characters.
8. A file or directory name that starts with `.` is only matched when the pattern segment also
   starts with a literal `.`; wildcards and `**` never match it.

Hostile patterns such as `*a*a*a*a*a*a*a*b` must not take exponential time.
