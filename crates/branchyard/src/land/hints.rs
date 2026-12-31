//! Whose files a failed check's output names: where to look first for the
//! child that breaks it. A name proves nothing, so it only orders the tries.

use std::collections::{BTreeMap, BTreeSet};

/// Of `changed`, the paths each child changed, the children one of whose
/// paths `output` names. A place in a file (`a.rs:12`, `a.ts(3,7)`,
/// `"a.py", line 5`) and a file on a line that speaks of a failure count
/// first: a test runner also names the files that passed.
pub(super) fn named(output: &str, changed: &BTreeMap<usize, Vec<String>>) -> Vec<usize> {
    let output = plain(output);
    let mut places: BTreeSet<&str> = BTreeSet::new();
    let mut others: BTreeSet<&str> = BTreeSet::new();
    for line in output.lines() {
        let failure = ["FAIL", "ERROR", "error", "panicked"]
            .iter()
            .any(|word| line.contains(word));
        let mut rest = line;
        while let Some(start) = rest.find(is_path) {
            rest = &rest[start..];
            let end = rest.find(|c| !is_path(c)).unwrap_or(rest.len());
            let (word, after) = rest.split_at(end);
            rest = after;
            let path = word.trim_end_matches('.').trim_start_matches("./");
            if path.is_empty() {
                continue;
            }
            match failure || is_place(after) {
                true => places.insert(path),
                false => others.insert(path),
            };
        }
    }
    let named_in = |words: &BTreeSet<&str>| -> Vec<usize> {
        changed
            .iter()
            .filter(|(_, paths)| paths.iter().any(|path| is_named(path, words)))
            .map(|(child, _)| *child)
            .collect()
    };
    match named_in(&places) {
        found if found.is_empty() => named_in(&others),
        found => found,
    }
}

/// `output` without the colours (`ESC [ 9 6 m`) that a tool may write into it.
fn plain(output: &str) -> String {
    let mut plain = String::with_capacity(output.len());
    let mut chars = output.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            plain.push(c);
            continue;
        }
        for c in chars.by_ref() {
            if c.is_ascii_alphabetic() {
                break;
            }
        }
    }
    plain
}

fn is_path(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+' | '@' | '~')
}

/// Whether what follows a word makes it a place in a file.
fn is_place(after: &str) -> bool {
    let number = |text: &str| text.starts_with(|c: char| c.is_ascii_digit());
    after.strip_prefix([':', '(']).is_some_and(number)
        || after.strip_prefix("\", line ").is_some_and(number)
}

/// Whether one of `words` is `path`, or `path` seen from the root of the
/// machine or from one of its own directories.
fn is_named(path: &str, words: &BTreeSet<&str>) -> bool {
    let below = |long: &str, short: &str| {
        long.strip_suffix(short)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('/'))
    };
    words
        .iter()
        .any(|word| below(word, path) || (word.contains('.') && below(path, word)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Three children: each changed a module, its test and one odd file.
    fn children(names: [[&str; 3]; 3]) -> BTreeMap<usize, Vec<String>> {
        names
            .iter()
            .map(|paths| paths.iter().map(|p| (*p).to_owned()).collect())
            .enumerate()
            .collect()
    }

    /// What these programs print, recorded on 31 December 2026 from a
    /// small project of three modules whose second one is wrong: pytest
    /// 9.1, Python 3.13, cargo 1.100, Go 1.27, tsc 6.0, Jest 29.7, Vitest
    /// 2.1 and `node --test` of Node.js 22.
    #[test]
    fn a_failure_points_at_who_changed_the_file() {
        let python = children([
            ["app/a.py", "tests/test_a.py", "docs/a.md"],
            ["app/b.py", "tests/test_b.py", "docs/b.md"],
            ["app/c.py", "tests/test_c.py", "docs/c.md"],
        ]);
        let pytest = "\
collected 3 items

tests/test_a.py .                                                        [ 33%]
tests/test_b.py F                                                        [ 66%]
tests/test_c.py .                                                        [100%]

=================================== FAILURES ===================================
____________________________________ test_b ____________________________________

    def test_b():
>       assert total([1, 2]) == 3
E       assert 2 == 3
E        +  where 2 = total([1, 2])

tests/test_b.py:5: AssertionError
=========================== short test summary info ============================
FAILED tests/test_b.py::test_b - assert 2 == 3
========================= 1 failed, 2 passed in 0.03s ==========================";
        assert_eq!(named(pytest, &python), [1]);
        let traceback = "\
Traceback (most recent call last):
  File \"<string>\", line 1, in <module>
    import app.a, app.b
  File \"/work/py/app/b.py\", line 3, in <module>
    import nothing
ModuleNotFoundError: No module named 'nothing'";
        assert_eq!(named(traceback, &python), [1]);

        let rust = children([
            ["src/a.rs", "tests/a.rs", "a.md"],
            ["src/b.rs", "tests/b.rs", "b.md"],
            ["src/c.rs", "tests/c.rs", "c.md"],
        ]);
        let cargo = "\
running 3 tests
test c::tests::adds ... ok
test a::tests::adds ... ok
test b::tests::adds ... FAILED

failures:

---- b::tests::adds stdout ----

thread 'b::tests::adds' (15449) panicked at src/b.rs:9:9:
assertion `left == right` failed
  left: 2
 right: 3
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


failures:
    b::tests::adds

test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out";
        assert_eq!(named(cargo, &rust), [1]);
        let compile = "\
error[E0308]: mismatched types
 --> src/b.rs:2:5
  |
1 | pub fn add(x: u32, y: u32) -> u32 {
  |                               --- expected `u32` because of return type
2 |     \"x\"
  |     ^^^ expected `u32`, found `&str`

For more information about this error, try `rustc --explain E0308`.
error: could not compile `m` (lib test) due to 1 previous error";
        assert_eq!(named(compile, &rust), [1]);

        let go = children([
            ["pkg/a/a.go", "pkg/a/a_test.go", "a.md"],
            ["pkg/b/b.go", "pkg/b/b_test.go", "b.md"],
            ["pkg/c/c.go", "pkg/c/c_test.go", "c.md"],
        ]);
        let test = "\
ok  \texample.com/m/pkg/a\t0.013s
--- FAIL: TestB (0.00s)
    b_test.go:7: got 2, want 3
FAIL
FAIL\texample.com/m/pkg/b\t0.002s
ok  \texample.com/m/pkg/c\t0.005s
FAIL";
        assert_eq!(named(test, &go), [1]);
        let build = "\
ok  \texample.com/m/pkg/a\t(cached)
# example.com/m/pkg/b [example.com/m/pkg/b.test]
pkg/b/b.go:3:33: cannot use \"x\" (untyped string constant) as int value in return statement
FAIL\texample.com/m/pkg/b [build failed]
ok  \texample.com/m/pkg/c\t(cached)
FAIL";
        assert_eq!(named(build, &go), [1]);

        let web = children([
            ["web/a.ts", "web/a.test.js", "web/a.spec.js"],
            ["web/b.ts", "web/b.test.js", "web/b.spec.js"],
            ["web/c.ts", "web/c.test.js", "web/c.spec.js"],
        ]);
        let tsc = "web/b.ts(1,14): error TS2322: Type 'string' is not assignable to type 'number'.";
        assert_eq!(named(tsc, &web), [1]);
        let colours = "\
\u{1b}[96mweb/b.ts\u{1b}[0m:\u{1b}[93m1\u{1b}[0m:\u{1b}[93m14\u{1b}[0m - \u{1b}[91merror\u{1b}[0m\
\u{1b}[90m TS2322: \u{1b}[0mType 'string' is not assignable to type 'number'.";
        assert_eq!(named(colours, &web), [1]);
        let jest = "\
FAIL web/b.test.js
  ● adds

    expect(received).toBe(expected) // Object.is equality

    Expected: 3
    Received: 2

      at Object.toBe (web/b.test.js:4:21)

PASS web/a.test.js
PASS web/c.test.js

Test Suites: 1 failed, 2 passed, 3 total";
        assert_eq!(named(jest, &web), [1]);
        let vitest = "\
 ✓ web/c.test.js (1 test) 2ms
 ✓ web/a.test.js (1 test) 2ms
 ❯ web/b.test.js (1 test | 1 failed) 15ms
   × adds 14ms
     → expected 2 to be 3 // Object.is equality

 FAIL  web/b.test.js > adds
AssertionError: expected 2 to be 3 // Object.is equality

 ❯ web/b.test.js:5:21";
        assert_eq!(named(vitest, &web), [1]);
        let node = "\
# Subtest: b adds
not ok 2 - b adds
  ---
  duration_ms: 1.136586
  type: 'test'
  location: '/work/js/web/b.spec.js:5:1'
  failureType: 'testCodeFailure'
  stack: |-
    TestContext.<anonymous> (/work/js/web/b.spec.js:6:10)
    Test.runInAsyncScope (node:async_hooks:214:14)
    Test.run (node:internal/test_runner/test:1047:25)
  ...";
        assert_eq!(named(node, &web), [1]);
    }

    #[test]
    fn a_bare_name_counts_when_no_place_is_named() {
        let changed = children([
            ["src/a.css", "a.md", "Makefile"],
            ["src/b.css", "b.md", "notes"],
            ["src/c.css", "c.md", "lib/x"],
        ]);
        assert_eq!(named("checked src/b.css\nsee c.md.", &changed), [1, 2]);
        assert_eq!(named("checked src/b.css\nc.md:4 is empty", &changed), [2]);
        // Not a part of a longer name, nor a word that is no file.
        assert_eq!(
            named("src/bb.css xb.md x 12 ... - /", &changed),
            [0_usize; 0]
        );
        assert_eq!(named("", &changed), [0_usize; 0]);
    }
}
