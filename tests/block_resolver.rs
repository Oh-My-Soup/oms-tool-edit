//! Which lines `N*` stands for, and when it is refused.

use oms_tool_edit::{Rejection, resolve_block_at};

fn block(path: &str, text: &str, line: u32) -> (u32, u32) {
    let span = resolve_block_at(path, text, line)
        .unwrap_or_else(|error| panic!("{path}:{line}: {error}\n{text}"));
    (span.start, span.end)
}

#[track_caller]
fn refused(path: &str, text: &str, line: u32) -> String {
    match resolve_block_at(path, text, line) {
        Ok(span) => panic!("{path}:{line} is {}.={}\n{text}", span.start, span.end),
        Err(error) => {
            assert_eq!(error.kind, Rejection::UnresolvedBlock, "{error}");
            error.message
        }
    }
}

#[test]
fn a_statement_without_a_block_does_not_take_the_next_one() {
    let json =
        "{\n  \"name\": \"x\",\n  \"tags\": [1, 2],\n  \"scripts\": {\n    \"a\": \"b\"\n  }\n}\n";
    refused("package.json", json, 2);
    refused("package.json", json, 3);
    assert_eq!(block("package.json", json, 4), (4, 6));

    refused("a.rs", "match x {\n    A => 1,\n    B => {\n    }\n}\n", 2);
    refused("a.go", "x := 1\nif x {\n}\n", 1);
    refused("a.js", "it(\"a\", () => {\n})\nfunction f() {\n}\n", 1);
    refused("a.c", "#include <stdio.h>\nint main(void) {\n}\n", 1);
    refused("a.c", "MODULE_LICENSE(\"GPL\")\nint main(void) {\n}\n", 1);
    refused(
        "a.cpp",
        "struct S {\npublic:\n    void f() {\n    }\n};\n",
        2,
    );
    refused("a.html", "<style>\n  .a {\n  }\n</style>\n", 1);
}

#[test]
fn a_header_can_have_several_lines() {
    let rust = "impl<T> Foo for Bar<T>\nwhere\n    T: Baz,\n{\n}\n";
    assert_eq!(block("a.rs", rust, 1), (1, 5));
    assert_eq!(
        block("a.rs", "fn f() -> [u8; 2] {\n    [1, 2]\n}\n", 1),
        (1, 3)
    );
    assert_eq!(
        block("a.go", "func f() interface{} {\n\treturn 1\n}\n", 1),
        (1, 3)
    );
    assert_eq!(
        block("a.cpp", "template <typename T>\nclass A {\n};\n", 1),
        (1, 3)
    );
    assert_eq!(block("a.cs", "[Test]\npublic void F()\n{\n}\n", 1), (1, 4));
    assert_eq!(block("a.css", "h1,\nh2 {\n  color: red;\n}\n", 1), (1, 4));
    assert_eq!(
        block("a.rs", "const A: [u8; 1] = [\n    1,\n];\n", 1),
        (1, 3)
    );
    assert_eq!(block("a.rs", "// Note.\nfn f() {\n}\n", 1), (1, 3));
}

#[test]
fn braces_in_strings_and_comments_do_not_count() {
    for (path, body) in [
        (
            "a.rs",
            "let c = ['{', '\\'', '\\u{7d}']; let s = \"{\n{\"; // {",
        ),
        ("a.rs", "let r = br##\"}\"#}\"##; fn g<'a>(x: &'a str) {}"),
        (
            "a.js",
            "s.split(/}/); s.replace(/[/}]\"/g, '{'); // don't {",
        ),
        ("a.ts", "return `${a ? `}` : { b: '}' }.b} { ${c}`"),
        ("a.go", "p := `C:\\`; q := '{'"),
        ("a.go", "p := `\n}\n`"),
        ("a.java", "String s = \"\"\"\n  \"}\" {\n  \"\"\";"),
        ("a.cs", "var p = @\"C:\\\"; var q = @\"\"\"{\";"),
        (
            "a.cpp",
            "auto r = R\"x({\"a\": \"}\"})\" })x\"; int n = 1'000;",
        ),
        ("a.sh", "y=${x//a/b} # don't }"),
        ("a.sh", "[ $# -gt 0 ] && echo \\\""),
        ("a.css", "background: url(http://x/y);"),
        ("a.zig", "const s =\n    \\\\ } \"\n;"),
        ("a.kt", "val s = \"\"\"{\"\"\" /* { /* } */ { */"),
    ] {
        let text = format!("f() {{\n{body}\n}}\nnext {{\n}}\n");
        let end = u32::try_from(body.lines().count()).unwrap() + 2;
        assert_eq!(block(path, &text, 1), (1, end), "{text}");
    }
    assert_eq!(
        block(
            "a.css",
            ".a { background: url(//x/y); color: red }\n.b {\n}\n",
            2
        ),
        (2, 3)
    );
}

#[test]
fn an_unclear_end_is_refused() {
    let jsx =
        "function F() {\n  return <p>Don't</p>;\n}\nfunction G() {\n  return <p>Can't</p>;\n}\n";
    assert!(refused("a.tsx", jsx, 1).contains("line 2 has a quote that is not closed"));
    refused("a.sh", "f() {\ncat <<EOF\n}\nEOF\n}\n", 1);
    refused(
        "a.ts",
        "function f(): {\n  a: number\n} {\n  return x;\n}\n",
        1,
    );
    refused("a.rs", "fn f() {\n    /* {\n}\n", 1);
}

#[test]
fn a_block_that_the_preprocessor_splits_is_refused() {
    let branches = "namespace n {\nint f() {\n#ifdef A\n  if (a) {\n#else\n  if (b) {\n#endif\n    g();\n  }\n}\nint h() {\n}\n}\n";
    assert!(refused("a.cpp", branches, 2).contains("splits the block at line 5"));
    refused("a.cs", branches, 2);
    let headers = "#ifdef A\nint f(int a) {\n#else\nint f() {\n#endif\n  g();\n}\n";
    refused("a.c", headers, 2);
    refused("a.c", headers, 4);

    let balanced = "int f() {\n#if A\n  if (a) {\n  }\n# else\n  g();\n#endif\n}\nint h() {\n}\n";
    assert_eq!(block("a.c", balanced, 1), (1, 8));

    for unclear in [
        "int f() {\n#if A\n}\n#else\n}\n#endif\n",
        "int f() {\n  g();\n#if A\n}\n#endif\n}\n",
        "int f() {\n#if A\n  if (a) {\n#endif\n  g();\n#if A\n  }\n#endif\n}\n",
        "int f() {\n#if A\n#if B\n}\n#else\n}\n#endif\n#endif\n}\n",
        "int f() {\n#if A\n  g();\n#else\n  if (a) {\n#endif\n  }\n}\n}\n",
        "struct S\n#if A\n{\n  int a;\n};\n#else\n{\n};\n#endif\n",
        "if (a) {\n}\n#if A\nelse {\n}\n#endif\n",
    ] {
        for path in ["a.c", "a.cs", "a.mm"] {
            refused(path, unclear, 1);
        }
    }

    for (clear, end) in [
        (
            "int f() {\n#if A\n#if B\n  g();\n#elif C\n  if (a) {\n  }\n#endif\n#endif\n}\n",
            10,
        ),
        (
            "int f() {\n  if (a) {\n#if A\n  } else {\n#endif\n  }\n}\n",
            7,
        ),
        (
            "int f() {\n/* */ #if A\n  g();\n#endif\n}\n#if A\nint h() {\n}\n#endif\n",
            5,
        ),
        (
            "int f() {\n#define OPEN(x) if (x) { \\\n  while (x) {\n}\nint h() {\n}\n",
            4,
        ),
    ] {
        assert_eq!(block("a.c", clear, 1), (1, end), "{clear}");
    }
}

#[test]
fn a_hash_in_an_unknown_file_is_no_directive() {
    let css = "@media print {\n  #error {\n    color: red;\n  }\n  .b {\n  }\n}\n";
    for path in ["a.html", "a.pcss"] {
        assert_eq!(block(path, css, 1), (1, 7));
        assert_eq!(block(path, css, 2), (2, 4));
    }
    for path in [".bashrc", "PKGBUILD", "bin/deploy"] {
        for comment in ["# if the user is root", "# else we stop"] {
            let shell = format!("f() {{\n  {comment}\n  g\n}}\n");
            assert_eq!(block(path, &shell, 1), (1, 4), "{shell}");
        }
    }
}

#[test]
fn a_directive_is_no_header_of_the_next_line() {
    let text = "#ifdef A\n  if (x) {\n  }\n#endif\n";
    for path in ["a.c", "a.mm", "a.m", "a.glsl", "a.hlsl", "a.cu", "a.inl"] {
        refused(path, text, 1);
        assert_eq!(block(path, text, 2), (2, 3));
    }
    refused("a.c", "#pragma a \\\n  b\nint f() {\n}\n", 1);
    refused("a.cs", "#region C:\\\nvoid F() {\n}\n#endregion\n", 1);
}

#[test]
fn objective_c_declarations_go_on_to_their_end() {
    let text = "// Note.\n@implementation A\n- (void)f {\n}\n@end\nint g() {\n}\n";
    for line in [1, 2, 5] {
        assert!(refused("a.m", text, line).contains("`@end` closes it"));
    }
    assert_eq!(block("a.m", text, 3), (3, 4));
}

#[test]
fn a_clause_after_other_branches_is_found() {
    let both = "#if A\nif (a) {\n}\n#else\nif (b) {\n}\n#endif\nelse {\n}\n";
    refused("a.c", both, 2);
    refused("a.c", both, 5);
    for text in [
        "if (a) {\n}\n#elif B\n#if C\nf();\n#endif\n#else\ng();\n#endif\nelse {\n}\n",
        "if (a) {\n}\n#if A\nf();\n#else\nelse {\n}\n#endif\n",
        "if (a) {\n}\n#if A\nf();\n#endif\nelse {\n}\n",
    ] {
        refused("a.c", text, 1);
    }
    for text in [
        "if (a) {\n}\n#else\nif (b) {\n}\nelse {\n}\n#endif\ng();\n",
        "if (a) {\n}\n#if A\nf();\n#else\ng();\n#endif\nh();\n",
        "if (a) {\n}\n#endif\ng();\nif (b) {\n}\nelse {\n}\n",
    ] {
        assert_eq!(block("a.c", text, 1), (1, 2), "{text}");
    }
}

#[test]
fn the_text_of_a_directive_is_not_code() {
    let path = "void F() {\n#region C:\\tmp\\\n  if (a) {\n#endregion\n  }\n  g();\n}\n";
    assert_eq!(block("a.cs", path, 1), (1, 7));
    let quote = "class A {\n#region Don't touch\n#endregion\n}\n";
    assert_eq!(block("a.cs", quote, 1), (1, 4));
    for directive in [
        "#error Can't {",
        "#warning Don't \\\n{",
        "#pragma mark Don't",
    ] {
        let text = format!("int f() {{\n{directive}\n}}\nint g() {{\n}}\n");
        let end = u32::try_from(directive.lines().count()).unwrap() + 2;
        assert_eq!(block("a.c", &text, 1), (1, end), "{text}");
    }
    // The comment goes on after the directive.
    let comment = "int f() {\n#pragma once /* {\n{ */\n}\n";
    assert_eq!(block("a.c", comment, 1), (1, 4));
}

/// Where the block that starts on line 1 ends in every build, with one entry for each choice of
/// the branches. `lines` are single brackets and directives.
fn ends_in_every_build(lines: &[&str]) -> Vec<Option<usize>> {
    let conditions = lines.iter().filter(|line| **line == "#if").count();
    // An `#if` with one `#elif` and an `#else` has three branches.
    let builds = 4_usize.pow(u32::try_from(conditions).unwrap());
    (0..builds)
        .map(|build| {
            let mut choices = build;
            // The chosen branch of each open `#if`, and the current one.
            let mut open: Vec<(usize, usize)> = Vec::new();
            let mut depth = 0_usize;
            for (index, line) in lines.iter().enumerate() {
                match *line {
                    "#if" => {
                        open.push((choices % 4, 0));
                        choices /= 4;
                    }
                    "#elif" => open.last_mut().unwrap().1 += 1,
                    // An `#else` is taken if no branch before it is.
                    "#else" => {
                        let (chosen, current) = open.last_mut().unwrap();
                        *current = (*chosen).max(*current + 1);
                    }
                    "#endif" => drop(open.pop()),
                    _ if open.iter().any(|(chosen, current)| chosen != current) => {}
                    "}" => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(index + 1);
                        }
                    }
                    _ => depth += 1,
                }
            }
            None
        })
        .collect()
}

/// Whether the directives in `lines` belong together, and whether each branch also leaves the
/// number of open brackets as it was without closing the block.
fn check_branches(lines: &[&str]) -> (bool, bool) {
    let mut open: Vec<(usize, bool)> = Vec::new();
    let mut depth = 1_usize;
    let mut is_balanced = true;
    for line in lines {
        match (*line, open.last_mut()) {
            ("#if", _) => open.push((depth, false)),
            ("#elif" | "#else", Some((start, has_else))) if !*has_else => {
                is_balanced &= *start == depth;
                *has_else = *line == "#else";
            }
            ("#endif", Some((start, _))) => {
                is_balanced &= *start == depth;
                open.pop();
            }
            ("{", _) => depth += 1,
            ("}", current) => {
                if depth == 1 {
                    // What comes after the end does not matter, unless it is in a branch.
                    return (check_directives(lines), is_balanced && current.is_none());
                }
                depth -= 1;
            }
            _ => return (false, false),
        }
    }
    (open.is_empty(), is_balanced)
}

fn check_directives(lines: &[&str]) -> bool {
    let mut open = Vec::new();
    lines.iter().all(|line| match (*line, open.last_mut()) {
        ("#if", _) => {
            open.push(false);
            true
        }
        ("#elif" | "#else", Some(has_else)) if !*has_else => {
            *has_else = *line == "#else";
            true
        }
        ("#endif", Some(_)) => open.pop().is_some(),
        ("{" | "}", _) => true,
        _ => false,
    }) && open.is_empty()
}

#[test]
fn a_block_with_preprocessor_branches_ends_at_the_same_line_in_every_build() {
    const PARTS: [&str; 6] = ["{", "}", "#if", "#elif", "#else", "#endif"];
    const LENGTH: u32 = 7;
    let (mut resolved, mut refused) = (0, 0);
    for number in 0..PARTS.len().pow(LENGTH) {
        let body: Vec<&str> = (0..LENGTH)
            .map(|digit| PARTS[number / PARTS.len().pow(digit) % PARTS.len()])
            .collect();
        let (is_valid, is_balanced) = check_branches(&body);
        if !is_valid {
            continue;
        }
        let lines: Vec<&str> = ["f() {"]
            .into_iter()
            .chain(body)
            .chain(["}"; LENGTH as usize + 1])
            .collect();
        let text = lines.join("\n");
        if let Ok(span) = resolve_block_at("a.c", &text, 1) {
            let end = usize::try_from(span.end).unwrap();
            assert!(
                ends_in_every_build(&lines)
                    .iter()
                    .all(|line| *line == Some(end)),
                "ends on line {end}:\n{text}"
            );
            assert!(
                check_directives(&lines[1..end]),
                "ends on line {end}:\n{text}"
            );
            resolved += 1;
        } else {
            assert!(!is_balanced, "refused:\n{text}");
            refused += 1;
        }
    }
    assert!(resolved > 1000 && refused > 1000, "{resolved} {refused}");
}

#[test]
fn slashes_in_the_text_of_markup_are_no_comment() {
    let hidden = "class A {\n  render() {\n    return <p>{c && <a>https://x.com</a>}</p>;\n  }\n  other() {\n  }\n}\n";
    refused("a.tsx", hidden, 2);
    refused("a.tsx", &hidden.replace("https:", ""), 2);
    for body in [
        "return <a>https://x.com</a>;",
        "return a; // it's {",
        "return { a: 1, // it's {\n};",
    ] {
        let text = format!("function f() {{\n{body}\n}}\nfunction g() {{\n}}\n");
        let end = u32::try_from(body.lines().count()).unwrap() + 2;
        assert_eq!(block("a.tsx", &text, 1), (1, end), "{text}");
    }
}

#[test]
fn a_regular_expression_is_told_from_a_division() {
    let regex = "function f() {\n  if (a) /}/.test(b);\n  h();\n}\n";
    assert_eq!(block("a.js", regex, 1), (1, 4));
    for body in [
        "if (x) /re/.test(y);",
        "while (g(a)) /[{]'/.test(b);",
        "const r = (a + b) / c / d;",
        "const r = g(a) / h({ b: '}' }) / 2;",
        "const r = g(a) / 2; // it's {",
        "const r = q.if(a) / g('/{');",
        "const r = `<td>${(a) / 100}</td>`;",
        "const r = `${a}` / g('/{');",
        "const r = { a: 1 } / 2; // it's {",
        "return <p>{a}/{t(\"b\")}</p>;",
        "return a ? <A x={a} /> : <B y={b} />;",
    ] {
        let text = format!("function f() {{\n  {body}\n}}\nfunction g() {{\n}}\n");
        assert_eq!(block("a.tsx", &text, 1), (1, 3), "{text}");
    }
    for body in ["{}\n  /}/.test(b);", "{}\n  /'/.test(b);"] {
        let text = format!("function f() {{\n  {body}\n}}\n");
        assert!(refused("a.js", &text, 1).contains("line 3 can start a regular expression"));
    }
}

#[test]
fn a_do_block_goes_on_to_its_condition() {
    for (path, text, end) in [
        ("a.c", "do {\n  f();\n}\nwhile (x);\ng();\n", 4),
        ("a.c", "do {\n  f();\n} while (x);\ng();\n", 3),
        ("a.c", "do\n{\n} while (a &&\n  b)\n  ;\ng();\n", 5),
        (
            "a.c",
            "#define F(x) do { \\\n  g(x); \\\n} while (0)\nint h() {\n}\n",
            3,
        ),
        ("a.c", "/* do */ if (a) {\n}\nwhile (x) {\n}\n", 2),
        ("a.js", "do {\n}\nwhile (x)\n;[1].map(f)\n", 3),
        ("a.kt", "do {\n}\nwhile (x)\nf()\n", 3),
        ("a.pl", "do {\n} while $x;\n", 2),
        ("a.swift", "do {\n}\nwhile x {\n}\n", 2),
    ] {
        assert_eq!(block(path, text, 1), (1, end), "{path}\n{text}");
    }
    refused("a.pl", "do {\n}\nwhile ($x);\n", 1);
    let branches = "do {\n}\n#if A\nwhile (x);\n#else\nwhile (y);\n#endif\n";
    refused("a.c", branches, 1);
    let outer = "if (a)\n  do {\n  } while (x);\nelse {\n}\n";
    refused("a.c", outer, 2);
}

#[test]
fn ordinary_blocks_of_every_language_family_resolve() {
    for (path, text, line, span) in [
        (
            "a.rs",
            "fn f(a: u8) -> u8 {\n    if a / 2 > 1 {\n        g();\n    }\n    a\n}\nfn h() {\n}\n",
            1,
            (1, 6),
        ),
        (
            "a.ts",
            "class A {\n  f(a: string): void {\n    g(a);\n  }\n  h() {\n  }\n}\n",
            2,
            (2, 4),
        ),
        ("a.go", "func f() {\n\tfor {\n\t}\n}\n", 1, (1, 4)),
        (
            "a.c",
            "int f(void)\n{\n#ifdef A\n  g();\n#endif\n}\n",
            1,
            (1, 6),
        ),
        (
            "a.m",
            "- (void)f {\n  [self g:@\"}\"];\n}\n@end\n",
            1,
            (1, 3),
        ),
        ("a.frag", "#version 300 es\nvoid main() {\n}\n", 2, (2, 3)),
        (
            "a.cs",
            "void F()\n{\n#region A\n  G();\n#endregion\n}\n",
            1,
            (1, 6),
        ),
        ("a.java", "@Override\nvoid f() {\n  g();\n}\n", 1, (1, 4)),
        ("a.kt", "fun f(a: Int) {\n  g()\n}\n", 1, (1, 3)),
        ("a.swift", "do {\n  try f()\n} catch {\n}\ng()\n", 1, (1, 4)),
        ("a.php", "function f($a) {\n  # it's\n}\n", 1, (1, 3)),
        ("a.css", "#error {\n  color: red;\n}\n", 1, (1, 3)),
        (
            "a.scss",
            ".a {\n  #b {\n  }\n  // it's\n}\n.c {\n}\n",
            1,
            (1, 5),
        ),
        ("a.zig", "fn f() void {\n    g();\n}\n", 1, (1, 3)),
        ("a.sh", "f() {\n  # if it's\n  g \"$1\"\n}\n", 1, (1, 4)),
        ("a.tf", "resource \"a\" \"b\" {\n  c = 1\n}\n", 1, (1, 3)),
        (
            "a.proto",
            "message A {\n  string b = 1; // it's\n}\n",
            1,
            (1, 3),
        ),
        ("a.json", "{\n  \"a\": {\n    \"b\": 1\n  }\n}\n", 2, (2, 4)),
        ("a.py", "def f():\n    g()\nh()\n", 1, (1, 2)),
        ("a.yml", "a:\n  b: 1\nc: 2\n", 1, (1, 2)),
        ("a.md", "# A\nb\n# B\n", 1, (1, 2)),
    ] {
        assert_eq!(block(path, text, line), span, "{path}\n{text}");
    }
}

#[test]
fn clauses_belong_to_the_block_before_them() {
    let commented = "if (a) {\n}\n// Otherwise.\nelse {\n}\nb();\n";
    assert_eq!(block("a.js", commented, 1), (1, 5));
    assert_eq!(
        block("a.js", "try {\n} catch (e) {\n}\nfinally {\n}\n", 1),
        (1, 5)
    );
    let promise = "class P {\n  then(f) {\n  }\n  catch(f) {\n  }\n}\n";
    assert_eq!(block("a.js", promise, 2), (2, 3));

    let python = "if a:\n    b()\nelif c:\n    d()\nelse:\n    e()\n    # Done.\nf()\n";
    assert_eq!(block("a.py", python, 1), (1, 7));
    assert_eq!(block("a.py", python, 3), (3, 4));
    assert_eq!(
        block("a.py", "try:\n    a()\nexcept E:\n    b()\n", 1),
        (1, 4)
    );
    assert_eq!(block("a.py", "with a:\n    b()\nelse_ = 1\n", 1), (1, 2));
}

#[test]
fn inner_documentation_and_attributes_do_not_belong_to_the_next_item() {
    refused("a.rs", "//! The crate.\nfn main() {\n}\n", 1);
    refused("a.rs", "#![forbid(unsafe_code)]\nfn main() {\n}\n", 1);
    refused("a.js", "/** License. */\n\nfunction main() {\n}\n", 1);
    assert_eq!(
        block("a.rs", "#[a(\"]\")]\n/// Doc.\nfn f() {\n}\n", 1),
        (1, 4)
    );
    assert_eq!(block("a.ts", "@A({ b: ')' })\nclass C {\n}\n", 1), (1, 3));
}

#[test]
fn yaml_comments_in_a_block_belong_to_it() {
    let yaml = "run: |\n  make\n  # done\n# Next.\nname: x\n";
    assert_eq!(block("a.yml", yaml, 1), (1, 3));
}

#[test]
fn markdown_sections_end_at_every_kind_of_heading() {
    assert_eq!(block("a.md", "# A\n```x``` text\n# B\nb\n", 1), (1, 2));
    assert_eq!(block("a.md", "# A\n\n    # code\n\nend\n# B\n", 1), (1, 5));
    assert_eq!(block("a.md", "# A\ntext\n\nTitle\n=====\nb\n", 1), (1, 2));
    assert_eq!(block("a.md", "# A\ntext\n\nPart\n---\nb\n", 1), (1, 6));
    assert_eq!(block("a.md", "## A\ntext\n\n---\nb\n", 1), (1, 5));
}

#[test]
fn a_long_file_does_not_make_the_hint_slow() {
    let text = format!("{}}}\n", "a {\n".repeat(200_000));
    assert!(refused("a.txt", &text, 200_001).contains("closing delimiter"));
}
