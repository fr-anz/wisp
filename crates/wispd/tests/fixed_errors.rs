//! Audit direct diagnostics independently of the SafeMessage catalog. Parse Rust
//! so multiline conditions, escaped strings and comments cannot change the scope.
use std::{fs, path::Path};
use syn::{
    Expr, Lit, Macro, Token,
    punctuated::Punctuated,
    visit::{self, Visit},
};
use wisp_protocol::privacy::{HIDDEN_ERROR, filtered_error};

struct Diagnostics<'a>(&'a Path);

impl Diagnostics<'_> {
    fn check(&self, expr: &Expr) {
        match expr {
            Expr::Lit(syn::ExprLit {
                lit: Lit::Str(text),
                ..
            }) => {
                let text = text.value();
                assert_ne!(
                    filtered_error(&text),
                    HIDDEN_ERROR,
                    "{} hides {text:?}. Use typed SafeMessage context for fixed recovery advice.",
                    self.0.display()
                );
            }
            Expr::Closure(c) => self.check(&c.body),
            Expr::MethodCall(call) if call.method == "into" || call.method == "to_string" => {
                self.check(&call.receiver)
            }
            Expr::Macro(m) if m.mac.path.is_ident("format") => self.argument(&m.mac, 0),
            _ => (),
        }
    }

    fn argument(&self, mac: &Macro, index: usize) {
        let args = mac
            .parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated)
            .unwrap();
        if let Some(expr) = args.get(index) {
            self.check(expr);
        }
    }
}

impl<'ast> Visit<'ast> for Diagnostics<'_> {
    fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
        if !module.attrs.iter().any(|attr| {
            attr.path().is_ident("cfg")
                && attr
                    .parse_args::<syn::Ident>()
                    .is_ok_and(|name| name == "test")
        }) {
            visit::visit_item_mod(self, module);
        }
    }

    fn visit_macro(&mut self, mac: &'ast Macro) {
        match mac.path.segments.last().unwrap().ident.to_string().as_str() {
            "bail" | "anyhow" => self.argument(mac, 0),
            "ensure" => self.argument(mac, 1),
            _ => (),
        }
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if matches!(
            call.method.to_string().as_str(),
            "context" | "with_context" | "ok_or" | "ok_or_else"
        ) && let Some(expr) = call.args.first()
        {
            self.check(expr);
        }
        visit::visit_expr_method_call(self, call);
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let Expr::Path(path) = &*call.func
            && path.path.is_ident("Err")
            && let Some(expr) = call.args.first()
        {
            self.check(expr);
        }
        visit::visit_expr_call(self, call);
    }
}

fn audit_file(path: &Path) {
    let source = fs::read_to_string(path).unwrap();
    Diagnostics(path).visit_file(&syn::parse_file(&source).unwrap());
}

fn audit(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            audit(&path);
        } else if path.extension().is_some_and(|ext| ext == "rs") && !path.ends_with("tests.rs") {
            audit_file(&path);
        }
    }
}

#[test]
fn fixed_error_literals_survive_the_privacy_filter() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    for name in ["wispd", "capture", "protocol", "audio"] {
        audit(&root.join(name).join("src"));
    }
    for file in ["app_backend.rs", "keyring.rs"] {
        audit_file(&root.join("ui/src").join(file));
    }
}
