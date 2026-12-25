//! Changes that leave the code alone: a file where only comments or docs differ. revu
//! compares the two syntax trees without their comments, and says nothing when unsure,
//! since a wrong "only comments" would hide a real change.

use tree_sitter::Node;

/// What changed in a file whose code did not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuietChange {
    Comments,
    Docs,
    CommentsAndDocs,
}

impl QuietChange {
    /// The diff title's words for it.
    pub fn title(self) -> &'static str {
        match self {
            QuietChange::Comments => "only comments changed",
            QuietChange::Docs => "only docs changed",
            QuietChange::CommentsAndDocs => "only comments and docs changed",
        }
    }
}

/// Comments a compiler or a tool acts on, by how they start.
const DIRECTIVE_STARTS: [&str; 8] = [
    "#!",
    "//go:",
    "//line ",
    "/*line ",
    "//export ",
    "//extern ",
    "// +build",
    "/// <",
];

/// The same by what they hold, in lower case. A plain comment with one of these words
/// counts as code too, which only costs it the dimmed row.
const DIRECTIVE_WORDS: [&str; 32] = [
    "noqa",
    "type:",
    "mypy:",
    "pyright:",
    "pylint:",
    "ruff:",
    "flake8:",
    "isort:",
    "fmt:",
    "yapf:",
    "pragma",
    "nosec",
    "coding:",
    "coding=",
    "nolint",
    "eslint",
    "oxlint",
    "tslint",
    "deno-lint",
    "biome-ignore",
    "prettier-ignore",
    "@ts-",
    "@jsx",
    "@flow",
    "istanbul",
    "c8 ignore",
    "v8 ignore",
    "webpack",
    "@vite-ignore",
    "__pure__",
    "-environment",
    "sourcemappingurl",
];

/// Text that makes the comments around it code: cgo compiles the comment above its
/// import, and Python script runners read dependencies from a comment block.
const COMMENTS_ARE_CODE: [&str; 2] = ["import \"C\"", "# /// script"];

fn is_directive(comment: &str) -> bool {
    let lower = comment.to_ascii_lowercase();
    DIRECTIVE_STARTS
        .iter()
        .any(|start| comment.starts_with(start))
        || DIRECTIVE_WORDS.iter().any(|word| lower.contains(word))
}

/// What only differs in a file's comments and docs, or None when its code differs, when
/// nothing but its layout does, or when revu cannot tell.
pub fn quiet_change(path: &str, old: &str, new: &str) -> Option<QuietChange> {
    let old = Parts::read(path, old)?;
    let new = Parts::read(path, new)?;
    if old.code != new.code {
        return None;
    }
    match (old.comments != new.comments, old.docs != new.docs) {
        (true, true) => Some(QuietChange::CommentsAndDocs),
        (true, false) => Some(QuietChange::Comments),
        (false, true) => Some(QuietChange::Docs),
        (false, false) => None,
    }
}

/// A file taken apart: its code in order, and the text that is not code.
#[derive(Default)]
struct Parts<'text> {
    /// Each token's kind and text, and the kind of each node that opens or closes.
    code: Vec<(&'static str, &'text str)>,
    comments: Vec<&'text str>,
    docs: Vec<&'text str>,
}

enum Step<'tree, 'text> {
    Visit(Node<'tree>),
    Code(&'static str, &'text str),
}

impl<'text> Parts<'text> {
    fn read(path: &str, text: &'text str) -> Option<Self> {
        if COMMENTS_ARE_CODE.iter().any(|marker| text.contains(marker)) {
            return None;
        }
        let tree = crate::syntax::parse_code(path, text.as_bytes())?;
        if tree.root_node().has_error() {
            return None;
        }
        let mut parts = Parts::default();
        // A list of steps, not recursion: a long sum nests deeper than a thread's stack.
        let mut steps = vec![Step::Visit(tree.root_node())];
        while let Some(step) = steps.pop() {
            match step {
                Step::Code(kind, text) => parts.code.push((kind, text)),
                Step::Visit(node) => parts.visit(node, text, &mut steps),
            }
        }
        Some(parts)
    }

    fn visit<'tree>(
        &mut self,
        node: Node<'tree>,
        text: &'text str,
        steps: &mut Vec<Step<'tree, 'text>>,
    ) {
        let own = text.get(node.byte_range()).unwrap_or_default();
        if node.kind().ends_with("comment") {
            match is_directive(own) {
                true => self.code.push((node.kind(), own.trim())),
                false => self.comments.push(own.trim()),
            }
        } else if is_docstring(node) {
            self.docs.push(own);
        } else if node.child_count() == 0 {
            self.code.push((node.kind(), own));
        } else {
            self.code.push((node.kind(), "("));
            let first = steps.len();
            push_children(node, text, steps);
            steps.push(Step::Code(node.kind(), ")"));
            // The last step pushed runs first.
            steps[first..].reverse();
        }
    }
}

/// The node's children in order, with the text between them that no child covers: some
/// grammars give part of a string no node of its own.
fn push_children<'tree, 'text>(
    node: Node<'tree>,
    text: &'text str,
    steps: &mut Vec<Step<'tree, 'text>>,
) {
    let holds_text = node.kind().contains("string");
    let push_gap = |steps: &mut Vec<Step<'tree, 'text>>, from: usize, to: usize| {
        let gap = text.get(from..to).unwrap_or_default();
        if !gap.trim().is_empty() || (holds_text && !gap.is_empty()) {
            steps.push(Step::Code("text", gap));
        }
    };
    let mut covered = node.start_byte();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        push_gap(steps, covered, child.start_byte());
        steps.push(Step::Visit(child));
        covered = covered.max(child.end_byte());
    }
    push_gap(steps, covered, node.end_byte());
}

/// A Python string that is the first statement of a module, class or function.
fn is_docstring(node: Node) -> bool {
    if node.kind() != "expression_statement" || node.named_child_count() != 1 {
        return false;
    }
    let is_plain_string = node
        .named_child(0)
        .is_some_and(|value| value.kind() == "string" && !has_interpolation(value));
    let Some(block) = node.parent().filter(|_| is_plain_string) else {
        return false;
    };
    let mut cursor = block.walk();
    let first = block
        .named_children(&mut cursor)
        .find(|child| child.kind() != "comment");
    let documents = match block.kind() {
        "module" => true,
        "block" => block.parent().is_some_and(|owner| {
            matches!(owner.kind(), "function_definition" | "class_definition")
        }),
        _ => false,
    };
    documents && first == Some(node)
}

/// An f-string runs code, so it documents nothing.
fn has_interpolation(string: Node) -> bool {
    let mut cursor = string.walk();
    string
        .children(&mut cursor)
        .any(|child| child.kind() == "interpolation")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(path: &str, old: &str, new: &str, expected: Option<QuietChange>) {
        let found = quiet_change(path, old, new);
        assert_eq!(found, expected, "{path}: {old:?} became {new:?}");
    }

    #[test]
    fn a_changed_comment_is_quiet_in_every_language() {
        let cases = [
            ("a.py", "x = 1  # a\n", "x = 1  # b\n"),
            ("a.rs", "// a\nfn f() {}\n", "// b\nfn f() {}\n"),
            ("a.rs", "/// a\nfn f() {}\n", "/// b\n/// c\nfn f() {}\n"),
            ("a.js", "/* a */ f(1);\n", "/* b */ f(1); // c\n"),
            ("a.ts", "let a: number = 1;\n", "let a: number = 1; // b\n"),
            (
                "a.tsx",
                "const a = <p>{/* a */}</p>;\n",
                "const a = <p>{/* b */}</p>;\n",
            ),
            (
                "a.go",
                "package a\n\nfunc f() {\n\tg()\n}\n",
                "package a\n\n// f is new.\nfunc f() {\n\t// why\n\tg() // b\n}\n",
            ),
        ];
        for (path, old, new) in cases {
            check(path, old, new, Some(QuietChange::Comments));
        }
    }

    #[test]
    fn a_changed_docstring_is_docs() {
        let bare = "def f():\n    return 1\n";
        let documented = "def f():\n    \"\"\"One.\"\"\"\n    return 1\n";
        let both = "def f():\n    \"\"\"One.\"\"\"\n    return 1  # why\n";
        check("a.py", bare, documented, Some(QuietChange::Docs));
        check("a.py", documented, bare, Some(QuietChange::Docs));
        check("a.py", bare, both, Some(QuietChange::CommentsAndDocs));
        check(
            "a.py",
            "\"\"\"a\"\"\"\nclass A:\n    \"\"\"a\"\"\"\n",
            "\"\"\"b\"\"\"\nclass A:\n    \"\"\"b\"\"\"\n",
            Some(QuietChange::Docs),
        );
    }

    #[test]
    fn changed_code_is_never_quiet() {
        let cases = [
            ("a.py", "x = \"\"\"a\"\"\"\n", "x = \"\"\"b\"\"\"\n"),
            ("a.py", "f'''{a}'''\n", "f'''{b}'''\n"),
            ("a.py", "if a:\n    b()\n    c()\n", "if a:\n    b()\nc()\n"),
            ("a.py", "a()\nb()\n", "a()\n# b()\n"),
            ("a.py", "a()\n\"\"\"x\"\"\"\n", "a()\n\"\"\"y\"\"\"\n"),
            ("a.rs", "fn f() { g(\"a\") }\n", "fn f() { g(\"b\") }\n"),
            (
                "a.rs",
                "fn f() { g(\"\\n a\") }\n",
                "fn f() { g(\"\\n  a\") }\n",
            ),
            ("a.rs", "fn f() { a + b }\n", "fn f() { a - b }\n"),
            ("a.js", "x = /a/;\n", "x = /b/;\n"),
            ("a.js", "x = `a // b`;\n", "x = `a // c`;\n"),
            (
                "a.js",
                "function f() { return 1 }\n",
                "function f() { return /*\n*/ 1 }\n",
            ),
            ("a.tsx", "const a = <p>a</p>;\n", "const a = <p>b</p>;\n"),
            ("a.go", "package a\nvar b = 1\n", "package a\nvar b = 2\n"),
        ];
        for (path, old, new) in cases {
            check(path, old, new, None);
        }
    }

    #[test]
    fn a_comment_a_tool_reads_counts_as_code() {
        let cases = [
            (
                "a.go",
                "//go:build linux\n\npackage a\n",
                "//go:build darwin\n\npackage a\n",
            ),
            ("a.py", "#!/bin/a\nx = 1\n", "#!/bin/b\nx = 1\n"),
            ("a.js", "#!/bin/a\nx = 1\n", "#!/bin/b\nx = 1\n"),
            ("a.py", "x = 1\n", "x = 1  # type: ignore\n"),
            ("a.py", "x = 1  # why  # noqa\n", "x = 1  # why\n"),
            ("a.ts", "a();\n", "// @ts-ignore\na();\n"),
            ("a.js", "a();\n", "// eslint-disable-next-line\na();\n"),
            ("a.py", "a()  # noqa\nb()\n", "a()\nb()  # noqa\n"),
            (
                "a.go",
                "package a\n\n// int f();\nimport \"C\"\n",
                "package a\n\n// int g();\nimport \"C\"\n",
            ),
            (
                "a.py",
                "# /// script\n# dependencies = [\"a\"]\n# ///\n",
                "# /// script\n# dependencies = [\"b\"]\n# ///\n",
            ),
        ];
        for (path, old, new) in cases {
            check(path, old, new, None);
        }
        let kept = ["x = 1  # noqa\n# a\n", "x = 1  # noqa\n# b\n"];
        check("a.py", kept[0], kept[1], Some(QuietChange::Comments));
    }

    #[test]
    fn revu_says_nothing_when_it_is_unsure() {
        check("a.py", "def f(:\n# a\n", "def f(:\n# b\n", None);
        check("a.yaml", "a: 1 # x\n", "a: 1 # y\n", None);
        check("Makefile", "# a\n", "# b\n", None);
        check("a.rs", "fn f() {}\n", "fn f()  {}\n", None);
        check("a.py", "x = 1\n", "x = 1\n", None);
    }

    #[test]
    fn docs_and_data_files_are_never_quiet() {
        for path in ["a.md", "SKILL.md", "a.json", "a.yaml", "a.toml", "a.html"] {
            check(path, "", "<!-- a -->\n", None);
        }
    }

    #[test]
    fn deeply_nested_code_does_not_overflow_the_stack() {
        let sum = "1+".repeat(100_000);
        let old = format!("x = {sum}1  # a\n");
        let new = format!("x = {sum}1  # b\n");
        check("a.py", &old, &new, Some(QuietChange::Comments));
    }
}
