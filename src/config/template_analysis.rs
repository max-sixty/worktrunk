//! MiniJinja syntax analysis shared by config migration and error diagnostics.
//!
//! The dependency parser owns grammar and source spans. This exhaustive visitor
//! records reads, bindings, and unambiguous output expressions; it does not
//! reconstruct runtime scopes or guess which operand produced an undefined value.
//! With macros and multi-template loading disabled, every AST variant is handled.
//! Dependency AST changes fail compilation rather than silently skipping syntax.

use std::collections::HashSet;
use std::ops::Range;

use minijinja::machinery::{ast, parse as parse_template};

#[derive(Default)]
pub(super) struct TemplateVars<'a> {
    /// The name and byte range of every `Expr::Var`, in visit order.
    pub(super) reads: Vec<(&'a str, Range<usize>)>,
    /// Locally bound names are excluded conservatively across the template.
    /// Migration checks both retired and replacement names: renaming a global
    /// to a name bound by a loop or assignment would capture the local value.
    /// Diagnostics similarly avoid assigning a missing local to a global.
    pub(super) bound: HashSet<&'a str>,
    outputs: Vec<(&'a str, Range<usize>)>,
}

impl<'a> TemplateVars<'a> {
    /// `None` when MiniJinja can't parse `template` — the templates its
    /// renderer rejects too, left untouched rather than guessed at.
    pub(super) fn of(template: &'a str) -> Option<Self> {
        // Whitespace settings shape literal output, never variable spans.
        let ast = parse_template(template, "<config>", Default::default()).ok()?;
        let mut vars = TemplateVars::default();
        vars.stmt(&ast);
        Some(vars)
    }

    /// Name an output only when the engine range selects a plain global read,
    /// optionally passed through argument-free filters. Locals, lookups and
    /// compound expressions cannot establish the missing input this way.
    pub(super) fn output_at(&self, range: Range<usize>) -> Option<&'a str> {
        self.outputs.iter().find_map(|(name, span)| {
            (span.start <= range.start && span.end >= range.end && !self.bound.contains(name))
                .then_some(*name)
        })
    }

    fn body(&mut self, body: &[ast::Stmt<'a>]) {
        for stmt in body {
            self.stmt(stmt);
        }
    }

    fn stmt(&mut self, stmt: &ast::Stmt<'a>) {
        match stmt {
            ast::Stmt::Template(node) => self.body(&node.children),
            ast::Stmt::EmitExpr(node) => {
                let mut expr = &node.expr;
                while let ast::Expr::Filter(filter) = expr {
                    if !filter.args.is_empty() {
                        break;
                    }
                    let Some(input) = &filter.expr else {
                        break;
                    };
                    expr = input;
                }
                if let ast::Expr::Var(var) = expr {
                    let span = node.span();
                    self.outputs
                        .push((var.id, span.start_offset as usize..span.end_offset as usize));
                }
                self.expr(&node.expr);
            }
            // Literal output — the text around the tags, and everything inside
            // a `{% raw %}` block.
            ast::Stmt::EmitRaw(_) => {}
            ast::Stmt::ForLoop(node) => {
                self.bound.insert("loop");
                self.target(&node.target);
                self.expr(&node.iter);
                if let Some(filter) = &node.filter_expr {
                    self.expr(filter);
                }
                self.body(&node.body);
                self.body(&node.else_body);
            }
            ast::Stmt::IfCond(node) => {
                self.expr(&node.expr);
                self.body(&node.true_body);
                self.body(&node.false_body);
            }
            ast::Stmt::WithBlock(node) => {
                for (target, value) in &node.assignments {
                    self.target(target);
                    self.expr(value);
                }
                self.body(&node.body);
            }
            ast::Stmt::Set(node) => {
                self.target(&node.target);
                self.expr(&node.expr);
            }
            ast::Stmt::SetBlock(node) => {
                self.target(&node.target);
                if let Some(filter) = &node.filter {
                    self.expr(filter);
                }
                self.body(&node.body);
            }
            ast::Stmt::AutoEscape(node) => {
                self.expr(&node.enabled);
                self.body(&node.body);
            }
            ast::Stmt::FilterBlock(node) => {
                self.expr(&node.filter);
                self.body(&node.body);
            }
            ast::Stmt::Do(node) => self.call(&node.call),
        }
    }

    fn expr(&mut self, expr: &ast::Expr<'a>) {
        match expr {
            ast::Expr::Var(node) => {
                let span = node.span();
                self.reads.push((
                    node.id,
                    span.start_offset as usize..span.end_offset as usize,
                ));
            }
            ast::Expr::Const(_) => {}
            ast::Expr::Slice(node) => {
                self.expr(&node.expr);
                for bound in [&node.start, &node.stop, &node.step].into_iter().flatten() {
                    self.expr(bound);
                }
            }
            ast::Expr::UnaryOp(node) => self.expr(&node.expr),
            ast::Expr::BinOp(node) => {
                self.expr(&node.left);
                self.expr(&node.right);
            }
            ast::Expr::Compare(node) => {
                self.expr(&node.expr);
                for op in &node.ops {
                    self.expr(&op.expr);
                }
            }
            ast::Expr::IfExpr(node) => {
                self.expr(&node.test_expr);
                self.expr(&node.true_expr);
                if let Some(false_expr) = &node.false_expr {
                    self.expr(false_expr);
                }
            }
            // A filter or test names a function the environment supplies, not
            // a variable, so only its input and arguments are reads.
            ast::Expr::Filter(node) => {
                if let Some(expr) = &node.expr {
                    self.expr(expr);
                }
                self.args(&node.args);
            }
            ast::Expr::Test(node) => {
                self.expr(&node.expr);
                self.args(&node.args);
            }
            // `{{ foo.repo_root }}` reads `foo`; the attribute belongs to
            // whatever that resolves to, never to the deprecated global.
            ast::Expr::GetAttr(node) => self.expr(&node.expr),
            ast::Expr::GetItem(node) => {
                self.expr(&node.expr);
                self.expr(&node.subscript_expr);
            }
            ast::Expr::Call(node) => self.call(node),
            ast::Expr::List(node) => {
                for item in &node.items {
                    self.expr(item);
                }
            }
            ast::Expr::Tuple(node) => {
                for item in &node.items {
                    self.expr(item);
                }
            }
            ast::Expr::Map(node) => {
                for entry in node.keys.iter().chain(&node.values) {
                    self.expr(entry);
                }
            }
        }
    }

    fn call(&mut self, call: &ast::Call<'a>) {
        self.expr(&call.expr);
        self.args(&call.args);
    }

    /// A keyword argument's name belongs to the call it is passed to, so only
    /// the argument values are reads.
    fn args(&mut self, args: &[ast::CallArg<'a>]) {
        for arg in args {
            match arg {
                ast::CallArg::Pos(expr)
                | ast::CallArg::Kwarg(_, expr)
                | ast::CallArg::PosSplat(expr)
                | ast::CallArg::KwargSplat(expr) => self.expr(expr),
            }
        }
    }

    /// The names an assignment target binds.
    fn target(&mut self, target: &ast::Expr<'a>) {
        match target {
            ast::Expr::Var(node) => {
                self.bound.insert(node.id);
            }
            // A tuple target, nested arbitrarily: `{% for (a, (b, c)) in … %}`.
            ast::Expr::List(node) => {
                for item in &node.items {
                    self.target(item);
                }
            }
            // A dotted target mutates an attribute of whatever the path
            // resolves to, so `{% set repo_root.x = … %}` reads the global
            // rather than binding it.
            read => self.expr(read),
        }
    }
}

/// `template` with each part that reads the global `name` made literal, so
/// rendering expands everything else and shows those parts as written.
///
/// A part is a whole `{{ … }}`, or a whole block such as `{% if … %}` when its
/// own tag reads `name`: which branch runs isn't known either. `None` when a
/// part can't stand for itself, because it assigns a name the rest of the
/// template may use, or uses one assigned outside it.
pub(super) fn literal_reads(template: &str, name: &str) -> Option<String> {
    let ast = parse_template(template, "<config>", Default::default()).ok()?;
    let bound = TemplateVars::of(template)?.bound;
    if bound.contains(name) {
        return None;
    }
    let mut spans = Vec::new();
    collect_reads(std::slice::from_ref(&ast), name, &bound, &mut spans)?;
    let mut literal = String::with_capacity(template.len());
    let mut end = 0;
    for span in spans {
        // An AST span runs from inside the opening tag to inside the closing one.
        let (before, after) = (&template[..span.start], &template[span.end..]);
        let start = before.rfind("{{").max(before.rfind("{%"))?;
        let close = [after.find("}}"), after.find("%}")];
        let stop = span.end + close.into_iter().flatten().min()? + 2;
        let part = &template[start..stop];
        if part.contains("endraw") {
            return None;
        }
        literal.push_str(&template[end..start]);
        literal.push_str("{% raw %}");
        literal.push_str(part);
        literal.push_str("{% endraw %}");
        end = stop;
    }
    literal.push_str(&template[end..]);
    Some(literal)
}

fn collect_reads(
    body: &[ast::Stmt<'_>],
    name: &str,
    bound: &HashSet<&str>,
    spans: &mut Vec<Range<usize>>,
) -> Option<()> {
    let expr_reads = |expr: &ast::Expr<'_>| {
        let mut vars = TemplateVars::default();
        vars.expr(expr);
        vars.reads.iter().any(|(read, _)| *read == name)
    };
    for stmt in body {
        let mut vars = TemplateVars::default();
        vars.stmt(stmt);
        if !vars.reads.iter().any(|(read, _)| *read == name) {
            continue;
        }
        let (tag_reads, bodies, span) = match stmt {
            ast::Stmt::Template(node) => (false, vec![&node.children], node.span()),
            ast::Stmt::EmitExpr(node) => (true, Vec::new(), node.span()),
            ast::Stmt::EmitRaw(_) => continue,
            ast::Stmt::IfCond(node) => {
                // An `elif` is an `if` inside the false body, with no tags of
                // its own to keep it apart from the outer one.
                let mut tag_reads = expr_reads(&node.expr);
                let mut rest = &node.false_body;
                while let [ast::Stmt::IfCond(next)] = rest.as_slice() {
                    tag_reads |= expr_reads(&next.expr);
                    rest = &next.false_body;
                }
                (
                    tag_reads,
                    vec![&node.true_body, &node.false_body],
                    node.span(),
                )
            }
            ast::Stmt::ForLoop(node) => (
                expr_reads(&node.iter) || node.filter_expr.as_ref().is_some_and(&expr_reads),
                vec![&node.body, &node.else_body],
                node.span(),
            ),
            ast::Stmt::WithBlock(node) => (
                node.assignments.iter().any(|(_, value)| expr_reads(value)),
                vec![&node.body],
                node.span(),
            ),
            ast::Stmt::AutoEscape(node) => {
                (expr_reads(&node.enabled), vec![&node.body], node.span())
            }
            // The filter would transform the literal text.
            ast::Stmt::FilterBlock(node) => (true, Vec::new(), node.span()),
            ast::Stmt::Set(_) | ast::Stmt::SetBlock(_) | ast::Stmt::Do(_) => return None,
        };
        if tag_reads {
            // A `for` or `with` binds for its own body. An `if` opens no scope,
            // so what it assigns reaches the rest of the template.
            let leaks = matches!(stmt, ast::Stmt::IfCond(_)) && !vars.bound.is_empty();
            let uses_outer = vars
                .reads
                .iter()
                .any(|(read, _)| bound.contains(read) && !vars.bound.contains(read));
            if leaks || uses_outer {
                return None;
            }
            spans.push(span.start_offset as usize..span.end_offset as usize);
        } else {
            for body in bodies {
                collect_reads(body, name, bound, spans)?;
            }
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::literal_reads;

    #[test]
    fn literal_reads_keeps_whole_tags_and_blocks() {
        let render = |template: &str| {
            literal_reads(template, "vars").map(|literal| {
                minijinja::Environment::new()
                    .render_str(&literal, minijinja::context! { branch => "main" })
                    .unwrap()
            })
        };
        for (template, expected) in [
            ("{{ branch }} plain", Some("main plain")),
            // The text `vars` alone, and an attribute of that name, read nothing.
            (
                "vars {{ branch }} {{ {'vars': 1}.vars }}",
                Some("vars main 1"),
            ),
            (
                "{{ branch }}-{{- vars.a -}} -{{ branch }}",
                Some("main-{{- vars.a -}} -main"),
            ),
            ("{{ {'k': vars.a}['k'] }}", Some("{{ {'k': vars.a}['k'] }}")),
            (
                "{%- for v in vars.list %}{{ v }}{% endfor -%} {{ branch }}",
                Some("{%- for v in vars.list %}{{ v }}{% endfor -%} main"),
            ),
            (
                "{% for n in [1, 2] %}{{ n }}={{ vars.a }} {% else %}none{% endfor %}",
                Some("1={{ vars.a }} 2={{ vars.a }} "),
            ),
            (
                "{% if not branch %}a{% elif vars.a %}b{% else %}{{ branch }}{% endif %}",
                Some("{% if not branch %}a{% elif vars.a %}b{% else %}{{ branch }}{% endif %}"),
            ),
            (
                "{% with b = branch %}{{ b }} {{ vars.a }}{% endwith %}",
                Some("main {{ vars.a }}"),
            ),
            (
                "{% filter upper %}{{ branch }}{{ vars.a }}{% endfilter %}",
                Some("{% filter upper %}{{ branch }}{{ vars.a }}{% endfilter %}"),
            ),
            ("{% for k in ['a'] %}{{ vars[k] }}{% endfor %}", None),
            ("{% set d = branch %}{{ vars.a | default(d) }}", None),
            (
                "{% for vars in [1] %}{{ vars }}{% endfor %}{{ vars.a }}",
                None,
            ),
            (
                "{% if vars.a %}{% set p = 1 %}{% else %}{% set p = 2 %}{% endif %}{{ p }}",
                None,
            ),
            // An assigned value flows on, and a nested `endraw` can't be quoted.
            ("{% set a = vars.a %}{{ a }}", None),
            ("{% if branch %}{% set a = vars.a %}{% endif %}", None),
            (
                "{% if vars.a %}{% raw %}{{ x }}{% endraw %}{% endif %}",
                None,
            ),
        ] {
            assert_eq!(render(template).as_deref(), expected, "{template}");
        }
    }
}
