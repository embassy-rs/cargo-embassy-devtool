use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use proc_macro2::{Span, TokenStream, TokenTree};
use rayon::prelude::*;
use syn::spanned::Spanned;
use syn::visit::Visit;

use crate::types::{Context, Crate};

/// Comment marker that suppresses audit findings on the line it appears on,
/// or on the line below it.
const ALLOW_MARKER: &str = "audit:allow";

/// Audit crates for floating point math and 64-bit (or wider) integer division.
///
/// On small embedded targets without an FPU or a hardware divider both of
/// these pull in expensive compiler builtins. Findings are reported with file,
/// line and a source excerpt. A finding can be suppressed with an
/// `audit:allow` comment on the offending line or the line above it.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// Crates to audit. If omitted, every crate is audited.
    #[arg(value_name = "CRATE")]
    pub crate_names: Vec<String>,
    /// Also audit all dependents of the specified crates
    #[arg(long)]
    pub dependents: bool,
    /// Also audit all dependencies of the specified crates
    #[arg(long)]
    pub dependencies: bool,
    /// Treat usize/isize arithmetic as 64-bit (for code running on 64-bit targets)
    #[arg(long)]
    pub usize_is_64bit: bool,
    /// Also audit tests/, examples/, benches/ and build.rs
    #[arg(long)]
    pub include_dev: bool,
    /// Report findings without failing the command
    #[arg(long)]
    pub warn_only: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct AuditOptions {
    usize_is_64bit: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Category {
    Fp,
    WideDiv,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    FpLiteral,
    FpType,
    FpMethod,
    FpArith,
    Div64,
}

impl Kind {
    fn category(self) -> Category {
        match self {
            Kind::FpLiteral | Kind::FpType | Kind::FpMethod | Kind::FpArith => Category::Fp,
            Kind::Div64 => Category::WideDiv,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Kind::FpLiteral => "float-literal",
            Kind::FpType => "float-type",
            Kind::FpMethod => "float-method",
            Kind::FpArith => "float-arith",
            Kind::Div64 => "wide-division",
        }
    }

    /// Higher wins when several findings for the same category land on one line.
    fn priority(self) -> u8 {
        match self {
            Kind::FpArith => 4,
            Kind::FpMethod => 3,
            Kind::FpType => 2,
            Kind::FpLiteral => 1,
            Kind::Div64 => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RawFinding {
    line: usize,
    col: usize,
    kind: Kind,
}

#[derive(Debug)]
struct ReportFinding {
    crate_name: String,
    file: PathBuf,
    line: usize,
    col: usize,
    kind: Kind,
    text: String,
}

/// The kind of value an expression evaluates to, as far as it can be
/// determined without type inference. Only enough detail to spot floating
/// point math and 64-bit (or wider) division.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Val {
    Unknown,
    /// Integer literal without a type suffix, its type is inferred at use site.
    UnsuffixedInt,
    Int(u8),
    Usize,
    Float(u8),
}

/// Methods that perform division/remainder on their receiver.
const DIV_METHODS: &[&str] = &[
    "div",
    "rem",
    "div_euclid",
    "rem_euclid",
    "checked_div",
    "checked_rem",
    "checked_div_euclid",
    "checked_rem_euclid",
    "wrapping_div",
    "wrapping_rem",
    "div_ceil",
    "div_floor",
    "unchecked_div",
    "unchecked_rem",
];

/// Methods with a known return type, regardless of the receiver.
fn known_return(method: &str) -> Option<Val> {
    match method {
        "as_secs" | "as_ticks" | "ticks" => Some(Val::Int(64)),
        "as_millis" | "as_micros" | "as_nanos" => Some(Val::Int(128)),
        "subsec_nanos" => Some(Val::Int(32)),
        "as_secs_f32" => Some(Val::Float(32)),
        "as_secs_f64" => Some(Val::Float(64)),
        "len" | "capacity" => Some(Val::Usize),
        "to_bits" => Some(Val::Int(32)),
        // Float introspection returning bool.
        "is_nan" | "is_infinite" | "is_finite" | "is_normal" | "is_sign_negative"
        | "is_sign_positive" | "classify" => Some(Val::Unknown),
        _ => None,
    }
}

fn primitive_val(name: &str) -> Option<Val> {
    match name {
        "u8" => Some(Val::Int(8)),
        "u16" => Some(Val::Int(16)),
        "u32" => Some(Val::Int(32)),
        "u64" => Some(Val::Int(64)),
        "u128" => Some(Val::Int(128)),
        "i8" => Some(Val::Int(8)),
        "i16" => Some(Val::Int(16)),
        "i32" => Some(Val::Int(32)),
        "i64" => Some(Val::Int(64)),
        "i128" => Some(Val::Int(128)),
        "usize" | "isize" => Some(Val::Usize),
        "f32" => Some(Val::Float(32)),
        "f64" => Some(Val::Float(64)),
        _ => None,
    }
}

fn primitive_type_val(ty: &syn::Type) -> Val {
    match ty {
        syn::Type::Path(tp) => {
            for seg in tp.path.segments.iter().rev() {
                if let Some(v) = primitive_val(&seg.ident.to_string()) {
                    return v;
                }
            }
            Val::Unknown
        }
        syn::Type::Reference(r) => primitive_type_val(&r.elem),
        syn::Type::Paren(p) => primitive_type_val(&p.elem),
        syn::Type::Group(g) => primitive_type_val(&g.elem),
        _ => Val::Unknown,
    }
}

fn combine(l: Val, r: Val) -> Val {
    use Val::*;
    match (l, r) {
        (Float(a), Float(b)) => Float(a.max(b)),
        (Float(a), _) | (_, Float(a)) => Float(a),
        (UnsuffixedInt, UnsuffixedInt) => UnsuffixedInt,
        (UnsuffixedInt, v) | (v, UnsuffixedInt) => v,
        (Int(a), Int(b)) => Int(a.max(b)),
        (Int(_), Usize) | (Usize, Int(_)) => Usize,
        (Usize, Usize) => Usize,
        (Unknown, v) | (v, Unknown) => v,
    }
}

impl AuditOptions {
    fn is_wide(self, v: Val) -> bool {
        match v {
            Val::Int(bits) => bits >= 64,
            Val::Usize => self.usize_is_64bit,
            _ => false,
        }
    }

    fn is_float(self, v: Val) -> bool {
        matches!(v, Val::Float(_))
    }
}

/// Collects file-level information (consts, statics and free function return
/// types) before the main pass so that it is available regardless of order.
#[derive(Default)]
struct Prelude {
    consts: HashMap<String, Val>,
    fns: HashMap<String, Val>,
}

impl<'ast> Visit<'ast> for Prelude {
    fn visit_item_const(&mut self, node: &'ast syn::ItemConst) {
        let val = primitive_type_val(&node.ty);
        self.consts.insert(node.ident.to_string(), val);
    }

    fn visit_item_static(&mut self, node: &'ast syn::ItemStatic) {
        let val = primitive_type_val(&node.ty);
        self.consts.insert(node.ident.to_string(), val);
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        let ret = match &node.sig.output {
            syn::ReturnType::Default => Val::Unknown,
            syn::ReturnType::Type(_, ty) => primitive_type_val(ty),
        };
        self.fns.insert(node.sig.ident.to_string(), ret);
        syn::visit::visit_item_fn(self, node);
    }
}

struct Analyzer {
    opts: AuditOptions,
    prelude: Prelude,
    scopes: Vec<HashMap<String, Val>>,
    findings: Vec<RawFinding>,
}

impl Analyzer {
    fn new(opts: AuditOptions, prelude: Prelude) -> Self {
        Self {
            opts,
            prelude,
            scopes: vec![HashMap::new()],
            findings: Vec::new(),
        }
    }

    fn push(&mut self, span: Span, kind: Kind) {
        let start = span.start();
        if start.line == 0 {
            return;
        }
        self.findings.push(RawFinding {
            line: start.line,
            col: start.column,
            kind,
        });
    }

    fn bind(&mut self, name: &str, val: Val) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name.to_string(), val);
        }
    }

    fn lookup(&self, name: &str) -> Option<Val> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name))
            .copied()
            .or_else(|| self.prelude.consts.get(name).copied())
            .or_else(|| self.prelude.fns.get(name).copied())
    }

    fn bind_pat(&mut self, pat: &syn::Pat, val: Val) {
        match pat {
            syn::Pat::Ident(pi) => self.bind(&pi.ident.to_string(), val),
            syn::Pat::Type(pt) => self.bind_pat(&pt.pat, val),
            syn::Pat::Reference(r) => self.bind_pat(&r.pat, val),
            syn::Pat::Paren(p) => self.bind_pat(&p.pat, val),
            _ => {}
        }
    }

    fn bind_params(&mut self, sig: &syn::Signature) {
        for input in &sig.inputs {
            if let syn::FnArg::Typed(pt) = input {
                let val = primitive_type_val(&pt.ty);
                self.bind_pat(&pt.pat, val);
            }
        }
    }

    fn classify_path(&self, path: &syn::Path) -> Val {
        for seg in path.segments.iter().rev() {
            if let Some(v) = primitive_val(&seg.ident.to_string()) {
                return v;
            }
        }
        if path.segments.len() == 1 {
            let name = path.segments[0].ident.to_string();
            if let Some(v) = self.lookup(&name) {
                return v;
            }
        }
        Val::Unknown
    }

    fn classify_expr(&self, expr: &syn::Expr) -> Val {
        match expr {
            syn::Expr::Lit(l) => match &l.lit {
                syn::Lit::Int(i) => match i.suffix() {
                    "" => Val::UnsuffixedInt,
                    s => primitive_val(s).unwrap_or(Val::Unknown),
                },
                syn::Lit::Float(f) => {
                    if f.suffix() == "f32" {
                        Val::Float(32)
                    } else {
                        Val::Float(64)
                    }
                }
                _ => Val::Unknown,
            },
            syn::Expr::Cast(c) => primitive_type_val(&c.ty),
            syn::Expr::Path(p) => self.classify_path(&p.path),
            syn::Expr::Reference(r) => self.classify_expr(&r.expr),
            syn::Expr::Paren(p) => self.classify_expr(&p.expr),
            syn::Expr::Group(g) => self.classify_expr(&g.expr),
            syn::Expr::Unary(u) => self.classify_expr(&u.expr),
            syn::Expr::Try(t) => self.classify_expr(&t.expr),
            syn::Expr::Await(a) => self.classify_expr(&a.base),
            syn::Expr::Call(c) => match &*c.func {
                syn::Expr::Path(p) => self.classify_path(&p.path),
                _ => Val::Unknown,
            },
            syn::Expr::MethodCall(m) => {
                let method = m.method.to_string();
                if let Some(v) = known_return(&method) {
                    return v;
                }
                let recv = self.classify_expr(&m.receiver);
                // Most float methods return Self.
                if self.opts.is_float(recv) {
                    recv
                } else {
                    Val::Unknown
                }
            }
            syn::Expr::Binary(b) => {
                use syn::BinOp;
                let l = self.classify_expr(&b.left);
                let r = self.classify_expr(&b.right);
                match b.op {
                    BinOp::Add(_)
                    | BinOp::Sub(_)
                    | BinOp::Mul(_)
                    | BinOp::Div(_)
                    | BinOp::Rem(_)
                    | BinOp::AddAssign(_)
                    | BinOp::SubAssign(_)
                    | BinOp::MulAssign(_)
                    | BinOp::DivAssign(_)
                    | BinOp::RemAssign(_)
                    | BinOp::Shl(_)
                    | BinOp::Shr(_)
                    | BinOp::BitAnd(_)
                    | BinOp::BitOr(_)
                    | BinOp::BitXor(_) => combine(l, r),
                    // Comparisons and logical ops yield bool.
                    _ => Val::Unknown,
                }
            }
            _ => Val::Unknown,
        }
    }

    fn check_binary(&mut self, node: &syn::Expr, b: &syn::ExprBinary) {
        use syn::BinOp;
        let l = self.classify_expr(&b.left);
        let r = self.classify_expr(&b.right);
        let is_div = matches!(
            b.op,
            BinOp::Div(_) | BinOp::Rem(_) | BinOp::DivAssign(_) | BinOp::RemAssign(_)
        );
        let is_arith = matches!(
            b.op,
            BinOp::Add(_)
                | BinOp::Sub(_)
                | BinOp::Mul(_)
                | BinOp::Div(_)
                | BinOp::Rem(_)
                | BinOp::AddAssign(_)
                | BinOp::SubAssign(_)
                | BinOp::MulAssign(_)
                | BinOp::DivAssign(_)
                | BinOp::RemAssign(_)
        );
        if is_arith && (self.opts.is_float(l) || self.opts.is_float(r)) {
            self.push(node.span(), Kind::FpArith);
        }
        if is_div && (self.opts.is_wide(l) || self.opts.is_wide(r)) {
            self.push(node.span(), Kind::Div64);
        }
    }

    fn check_method(&mut self, node: &syn::Expr, m: &syn::ExprMethodCall) {
        let method = m.method.to_string();
        let recv = self.classify_expr(&m.receiver);
        if DIV_METHODS.contains(&method.as_str()) {
            if self.opts.is_float(recv) {
                self.push(node.span(), Kind::FpArith);
            } else if self.opts.is_wide(recv) {
                self.push(node.span(), Kind::Div64);
            }
        } else if self.opts.is_float(recv) && method != "to_bits" {
            self.push(m.method.span(), Kind::FpMethod);
        }
    }

    /// Scan a macro token stream for float literals/types and for division
    /// with a 64-bit (or wider) operand. Macros are opaque to the AST, so the
    /// tokens themselves are inspected.
    fn scan_macro(&mut self, mac: &syn::Macro) {
        let mut slash: Option<Span> = None;
        let mut wide: Option<Span> = None;
        self.walk_tokens(mac.tokens.clone(), &mut slash, &mut wide);
        if let (Some(slash), Some(_)) = (slash, wide) {
            self.push(slash, Kind::Div64);
        }
    }

    fn walk_tokens(
        &mut self,
        tokens: TokenStream,
        slash: &mut Option<Span>,
        wide: &mut Option<Span>,
    ) {
        for tt in tokens {
            match tt {
                TokenTree::Group(g) => self.walk_tokens(g.stream(), slash, wide),
                TokenTree::Ident(id) => {
                    let name = id.to_string();
                    match name.as_str() {
                        "f32" | "f64" => self.push(id.span(), Kind::FpType),
                        "u64" | "i64" | "u128" | "i128" => {
                            wide.get_or_insert(id.span());
                        }
                        "usize" | "isize" if self.opts.usize_is_64bit => {
                            wide.get_or_insert(id.span());
                        }
                        _ => {}
                    }
                }
                TokenTree::Literal(lit) => {
                    let text = lit.to_string();
                    match classify_lit_str(&text) {
                        Some(LitKind::Float) => self.push(lit.span(), Kind::FpLiteral),
                        Some(LitKind::WideInt) => {
                            wide.get_or_insert(lit.span());
                        }
                        None => {}
                    }
                }
                TokenTree::Punct(p) => {
                    if (p.as_char() == '/' || p.as_char() == '%') && slash.is_none() {
                        *slash = Some(p.span());
                    }
                }
            }
        }
    }
}

impl<'ast> Visit<'ast> for Analyzer {
    // Skip attributes: doc comments and cfg/derive attributes are not code.
    fn visit_attribute(&mut self, _node: &'ast syn::Attribute) {}

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        self.scopes.push(HashMap::new());
        self.bind_params(&node.sig);
        syn::visit::visit_item_fn(self, node);
        self.scopes.pop();
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        self.scopes.push(HashMap::new());
        self.bind_params(&node.sig);
        syn::visit::visit_impl_item_fn(self, node);
        self.scopes.pop();
    }

    fn visit_trait_item_fn(&mut self, node: &'ast syn::TraitItemFn) {
        self.scopes.push(HashMap::new());
        self.bind_params(&node.sig);
        syn::visit::visit_trait_item_fn(self, node);
        self.scopes.pop();
    }

    fn visit_expr_closure(&mut self, node: &'ast syn::ExprClosure) {
        self.scopes.push(HashMap::new());
        for pat in &node.inputs {
            let val = match pat {
                syn::Pat::Type(pt) => primitive_type_val(&pt.ty),
                _ => Val::Unknown,
            };
            self.bind_pat(pat, val);
        }
        syn::visit::visit_expr_closure(self, node);
        self.scopes.pop();
    }

    fn visit_block(&mut self, node: &'ast syn::Block) {
        self.scopes.push(HashMap::new());
        syn::visit::visit_block(self, node);
        self.scopes.pop();
    }

    fn visit_local(&mut self, node: &'ast syn::Local) {
        syn::visit::visit_local(self, node);
        let val = match (&node.pat, &node.init) {
            (syn::Pat::Type(pt), _) => primitive_type_val(&pt.ty),
            (_, Some(init)) => self.classify_expr(&init.expr),
            _ => Val::Unknown,
        };
        self.bind_pat(&node.pat, val);
    }

    fn visit_type_path(&mut self, node: &'ast syn::TypePath) {
        for seg in &node.path.segments {
            if matches!(seg.ident.to_string().as_str(), "f32" | "f64") {
                self.push(seg.ident.span(), Kind::FpType);
            }
        }
        syn::visit::visit_type_path(self, node);
    }

    fn visit_item_macro(&mut self, node: &'ast syn::ItemMacro) {
        self.scan_macro(&node.mac);
    }

    fn visit_stmt_macro(&mut self, node: &'ast syn::StmtMacro) {
        self.scan_macro(&node.mac);
    }

    fn visit_impl_item_macro(&mut self, node: &'ast syn::ImplItemMacro) {
        self.scan_macro(&node.mac);
    }

    fn visit_type_macro(&mut self, node: &'ast syn::TypeMacro) {
        self.scan_macro(&node.mac);
    }

    fn visit_expr(&mut self, node: &'ast syn::Expr) {
        match node {
            syn::Expr::Lit(l) => {
                if matches!(l.lit, syn::Lit::Float(_)) {
                    self.push(node.span(), Kind::FpLiteral);
                }
            }
            syn::Expr::Path(p) => {
                for seg in &p.path.segments {
                    if matches!(seg.ident.to_string().as_str(), "f32" | "f64") {
                        self.push(seg.ident.span(), Kind::FpType);
                    }
                }
            }
            syn::Expr::Binary(b) => self.check_binary(node, b),
            syn::Expr::MethodCall(m) => self.check_method(node, m),
            syn::Expr::Unary(u) => {
                if matches!(u.op, syn::UnOp::Neg(_))
                    && self.opts.is_float(self.classify_expr(&u.expr))
                {
                    self.push(node.span(), Kind::FpArith);
                }
            }
            syn::Expr::Macro(m) => self.scan_macro(&m.mac),
            _ => {}
        }
        syn::visit::visit_expr(self, node);
    }
}

enum LitKind {
    Float,
    WideInt,
}

/// Classify a literal token from a macro token stream. Strings, chars and
/// byte strings are rejected by their prefix.
fn classify_lit_str(s: &str) -> Option<LitKind> {
    if s.starts_with(['"', '\'', 'r', 'b', 'c']) {
        return None;
    }
    let wide = |s: &str| {
        if s.ends_with("u64") || s.ends_with("i64") || s.ends_with("u128") || s.ends_with("i128") {
            Some(LitKind::WideInt)
        } else {
            None
        }
    };
    if s.starts_with("0x")
        || s.starts_with("0X")
        || s.starts_with("0o")
        || s.starts_with("0O")
        || s.starts_with("0b")
        || s.starts_with("0B")
    {
        return wide(s);
    }
    if s.ends_with("f32") || s.ends_with("f64") {
        return Some(LitKind::Float);
    }
    if s.contains('.') {
        return Some(LitKind::Float);
    }
    // Exponent without a decimal point, e.g. `1e5` or `1_000e-3`.
    let has_exp = s.char_indices().any(|(i, c)| {
        (c == 'e' || c == 'E')
            && i > 0
            && s[..i]
                .chars()
                .last()
                .is_some_and(|p| p.is_ascii_digit() || p == '_')
            && s[i + 1..].starts_with(|c: char| c.is_ascii_digit() || c == '+' || c == '-')
    });
    if has_exp {
        return Some(LitKind::Float);
    }
    wide(s)
}

/// Parse and analyze a single source file.
fn audit_source(path: &Path, content: &str, opts: AuditOptions) -> Result<Vec<RawFinding>> {
    let file = syn::parse_file(content).map_err(|e| {
        anyhow!(
            "failed to parse {}:{}: {}",
            path.display(),
            e.span().start().line,
            e
        )
    })?;
    let mut prelude = Prelude::default();
    prelude.visit_file(&file);
    let mut analyzer = Analyzer::new(opts, prelude);
    analyzer.visit_file(&file);
    Ok(analyzer.findings)
}

/// Apply suppression comments and collapse duplicate findings that landed on
/// the same line and belong to the same category.
fn finalize(content: &str, mut raw: Vec<RawFinding>) -> Vec<RawFinding> {
    let lines: Vec<&str> = content.lines().collect();
    raw.retain(|f| {
        let same = lines
            .get(f.line - 1)
            .is_some_and(|l| l.contains(ALLOW_MARKER));
        let above = f.line >= 2
            && lines
                .get(f.line - 2)
                .is_some_and(|l| l.contains(ALLOW_MARKER));
        !same && !above
    });

    raw.sort_by_key(|f| (f.line, f.col));
    let mut out: Vec<RawFinding> = Vec::new();
    for f in raw {
        let dup = out
            .iter()
            .find(|o| o.line == f.line && o.kind.category() == f.kind.category());
        match dup {
            None => out.push(f),
            Some(existing) => {
                if f.kind.priority() > existing.kind.priority() {
                    let pos = out.iter().position(|o| std::ptr::eq(o, existing)).unwrap();
                    out[pos] = f;
                }
            }
        }
    }
    out.sort_by_key(|f| (f.line, f.col));
    out
}

fn is_skipped_dir(name: &str) -> bool {
    matches!(name, "target" | ".git")
}

fn collect_files(krate: &Crate, include_dev: bool) -> Vec<PathBuf> {
    let mut set = BTreeSet::new();
    let src = krate.path.join("src");
    if src.is_dir() {
        add_rs_files(&src, &mut set);
    } else {
        // No src/ directory: fall back to the crate root minus dev dirs.
        add_rs_files_filtered(&krate.path, &mut set, include_dev);
    }
    if include_dev {
        add_rs_files_filtered(&krate.path, &mut set, true);
    }
    set.into_iter().collect()
}

fn add_rs_files(dir: &Path, out: &mut BTreeSet<PathBuf>) {
    add_rs_files_filtered(dir, out, true);
}

fn add_rs_files_filtered(dir: &Path, out: &mut BTreeSet<PathBuf>, include_dev: bool) {
    for entry in walkdir::WalkDir::new(dir).into_iter().filter_entry(|e| {
        !(e.file_type().is_dir()
            && (is_skipped_dir(&e.file_name().to_string_lossy())
                || (!include_dev
                    && matches!(
                        e.file_name().to_string_lossy().as_ref(),
                        "tests" | "examples" | "benches"
                    ))))
    }) {
        let Ok(entry) = entry else {
            continue;
        };
        if entry.file_type().is_file() && entry.path().extension().is_some_and(|e| e == "rs") {
            out.insert(entry.path().to_path_buf());
        }
    }
}

pub fn run(ctx: &Context, args: Args) -> Result<()> {
    if (args.dependents || args.dependencies) && args.crate_names.is_empty() {
        bail!("--dependents and --dependencies require at least one crate to be specified");
    }
    for name in &args.crate_names {
        if !ctx.crates.contains_key(name) {
            return Err(anyhow!("Crate '{}' not found", name));
        }
    }

    let mut selected: BTreeSet<String> = BTreeSet::new();
    if args.crate_names.is_empty() {
        selected.extend(ctx.crates.keys().cloned());
    } else {
        selected.extend(args.crate_names.iter().cloned());
        if args.dependents {
            selected.extend(ctx.recursive_dependents(args.crate_names.iter().map(|s| s.as_str())));
        }
        if args.dependencies {
            selected
                .extend(ctx.recursive_dependencies(args.crate_names.iter().map(|s| s.as_str())));
        }
    }

    let opts = AuditOptions {
        usize_is_64bit: args.usize_is_64bit,
    };

    let mut jobs: Vec<(String, PathBuf)> = Vec::new();
    let mut empty_crates: Vec<String> = Vec::new();
    for name in &selected {
        let files = collect_files(&ctx.crates[name], args.include_dev);
        if files.is_empty() {
            empty_crates.push(name.clone());
        }
        for file in files {
            jobs.push((name.clone(), file));
        }
    }

    println!(
        "Auditing {} crate(s), {} file(s)...",
        selected.len(),
        jobs.len()
    );
    for name in &empty_crates {
        eprintln!("⚠️ {}: no source files found", name);
    }

    let results: Vec<Result<Vec<ReportFinding>>> = jobs
        .par_iter()
        .map(|(crate_name, path)| -> Result<Vec<ReportFinding>> {
            let content = fs::read_to_string(path)
                .map_err(|e| anyhow!("failed to read {}: {}", path.display(), e))?;
            let rel = path.strip_prefix(&ctx.root).unwrap_or(path);
            let raw = audit_source(rel, &content, opts)?;
            let lines: Vec<&str> = content.lines().collect();
            Ok(finalize(&content, raw)
                .into_iter()
                .map(|f| {
                    let text = lines.get(f.line - 1).unwrap_or(&"").trim().to_string();
                    ReportFinding {
                        crate_name: crate_name.clone(),
                        file: rel.to_path_buf(),
                        line: f.line,
                        col: f.col,
                        kind: f.kind,
                        text,
                    }
                })
                .collect())
        })
        .collect();

    let mut findings: Vec<ReportFinding> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for result in results {
        match result {
            Ok(mut f) => findings.append(&mut f),
            Err(e) => errors.push(e.to_string()),
        }
    }

    if !errors.is_empty() {
        for e in &errors {
            eprintln!("❌ {}", e);
        }
        return Err(anyhow!(
            "audit-fp could not analyze {} file(s)",
            errors.len()
        ));
    }

    if findings.is_empty() {
        println!(
            "✅ No floating point math or >=64-bit division found in {} crate(s)",
            selected.len()
        );
        return Ok(());
    }

    let mut by_crate: BTreeMap<&str, Vec<&ReportFinding>> = BTreeMap::new();
    for f in &findings {
        by_crate.entry(&f.crate_name).or_default().push(f);
    }

    let mut fp_count = 0;
    let mut div_count = 0;
    for (crate_name, crate_findings) in &by_crate {
        println!("\n{}: {} finding(s)", crate_name, crate_findings.len());
        for f in crate_findings {
            if f.kind.category() == Category::Fp {
                fp_count += 1;
            } else {
                div_count += 1;
            }
            println!(
                "  {}:{}:{}  [{}] {}",
                f.file.display(),
                f.line,
                f.col + 1,
                f.kind.label(),
                f.text
            );
        }
    }

    let summary = format!(
        "audit-fp found {} finding(s) in {} crate(s): {} floating point, {} >=64-bit division",
        findings.len(),
        by_crate.len(),
        fp_count,
        div_count
    );

    if args.warn_only {
        println!("\n⚠️ {}", summary);
        Ok(())
    } else {
        Err(anyhow!("{}", summary))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audit(src: &str) -> Vec<RawFinding> {
        let opts = AuditOptions {
            usize_is_64bit: false,
        };
        let raw = audit_source(Path::new("test.rs"), src, opts).unwrap();
        finalize(src, raw)
    }

    fn audit_opts(src: &str, usize_is_64bit: bool) -> Vec<RawFinding> {
        let opts = AuditOptions { usize_is_64bit };
        let raw = audit_source(Path::new("test.rs"), src, opts).unwrap();
        finalize(src, raw)
    }

    fn kinds(findings: &[RawFinding]) -> Vec<Kind> {
        findings.iter().map(|f| f.kind).collect()
    }

    #[test]
    fn float_type_in_struct() {
        let f = audit("struct S {\n    x: f64,\n}\n");
        assert_eq!(kinds(&f), vec![Kind::FpType]);
        assert_eq!(f[0].line, 2);
    }

    #[test]
    fn float_literal_and_arith() {
        let f = audit("fn f(a: f32) -> f32 {\n    a * 2.0\n}\n");
        let k = kinds(&f);
        assert!(k.contains(&Kind::FpArith), "expected fp arith, got {k:?}");
        assert!(k.contains(&Kind::FpType), "expected fp type, got {k:?}");
        // The literal sits on the same line as the arithmetic finding and is
        // collapsed into it.
        assert!(!k.contains(&Kind::FpLiteral), "unexpected {k:?}");

        // A line with only literals keeps the literal finding.
        let f = audit("fn f() {\n    let xs = [1.0, 2.0];\n}\n");
        assert_eq!(kinds(&f), vec![Kind::FpLiteral]);
    }

    #[test]
    fn negative_float_literal() {
        let f = audit("const X: f64 = -1.0;\n");
        assert!(kinds(&f).contains(&Kind::FpArith));
    }

    #[test]
    fn doc_comments_are_ignored() {
        let f = audit("/// Uses f64 and 1.0 internally.\nfn f() {}\n");
        assert!(f.is_empty(), "unexpected findings: {f:?}");
    }

    #[test]
    fn narrow_division_is_clean() {
        let f = audit("fn f(a: u32, b: u32) -> u32 {\n    a / b\n}\n");
        assert!(f.is_empty(), "unexpected findings: {f:?}");
    }

    #[test]
    fn wide_division_in_params() {
        let f = audit("fn f(a: u64, b: u64) -> u64 {\n    a / b\n}\n");
        assert_eq!(kinds(&f), vec![Kind::Div64]);
        assert_eq!(f[0].line, 2);
    }

    #[test]
    fn wide_remainder_and_methods() {
        let f = audit("fn f(a: i128) -> i128 {\n    a % 4\n}\n");
        assert_eq!(kinds(&f), vec![Kind::Div64]);

        let f = audit("fn f(a: u64) -> Option<u64> {\n    a.checked_div(2)\n}\n");
        assert_eq!(kinds(&f), vec![Kind::Div64]);

        let f = audit("fn f(a: u64) -> u64 {\n    a.div_euclid(10)\n}\n");
        assert_eq!(kinds(&f), vec![Kind::Div64]);
    }

    #[test]
    fn wide_division_via_binding_and_const() {
        let f = audit("const TICKS: u64 = 1000;\nfn f(x: u64) -> u64 {\n    x / TICKS\n}\n");
        assert_eq!(kinds(&f), vec![Kind::Div64]);

        let f = audit("fn f() -> u64 {\n    let t: u64 = now();\n    t / 1000\n}\n");
        assert_eq!(kinds(&f), vec![Kind::Div64]);
    }

    #[test]
    fn wide_division_via_duration_methods() {
        let f = audit(
            "use std::time::Duration;\nfn f(d: Duration) -> u64 {\n    d.as_micros() / 2\n}\n",
        );
        assert_eq!(kinds(&f), vec![Kind::Div64]);
    }

    #[test]
    fn usize_division_flagged_only_with_option() {
        let src = "fn f(a: usize, b: usize) -> usize {\n    a / b\n}\n";
        assert!(audit(src).is_empty());
        assert_eq!(kinds(&audit_opts(src, true)), vec![Kind::Div64]);
    }

    #[test]
    fn float_method_and_fn_return() {
        let f = audit("fn f(x: f64) -> f64 {\n    x.sqrt()\n}\n");
        assert!(kinds(&f).contains(&Kind::FpMethod));

        let f = audit("fn get() -> f32 {\n    1.0\n}\n");
        let k = kinds(&f);
        assert!(k.contains(&Kind::FpType), "expected fp type, got {k:?}");
    }

    #[test]
    fn free_fn_return_type_used_in_division() {
        let f = audit("fn now() -> u64 {\n    0\n}\nfn f() -> u64 {\n    now() / 1000\n}\n");
        assert_eq!(kinds(&f), vec![Kind::Div64]);
    }

    #[test]
    fn macro_tokens() {
        // Float literal inside a macro.
        let f = audit("fn f() {\n    println!(\"{}\", 1.0f64);\n}\n");
        assert_eq!(kinds(&f), vec![Kind::FpLiteral]);

        // Division with a wide operand inside a macro.
        let f = audit("fn f(x: u64) {\n    demo!(x / 1000u64);\n}\n");
        assert_eq!(kinds(&f), vec![Kind::Div64]);

        // A slash inside a string literal is not division.
        let f = audit("fn f(a: u64, b: u64) {\n    println!(\"{}/{}\", a, b);\n}\n");
        assert!(f.is_empty(), "unexpected findings: {f:?}");
    }

    #[test]
    fn suppression_marker() {
        let f = audit("fn f() {\n    let x: f64 = 1.0; // audit:allow\n}\n");
        assert!(f.is_empty(), "unexpected findings: {f:?}");

        let f = audit("fn f() {\n    // audit:allow\n    let x: f64 = 1.0;\n}\n");
        assert!(f.is_empty(), "unexpected findings: {f:?}");
    }

    #[test]
    fn duplicates_collapse_per_line() {
        let f = audit("fn f() {\n    let x: f64 = 1.0;\n}\n");
        assert_eq!(f.len(), 1, "expected one finding, got {f:?}");
    }

    #[test]
    fn assignment_ops() {
        let f = audit("fn f(mut a: u64) {\n    a /= 2;\n}\n");
        assert_eq!(kinds(&f), vec![Kind::Div64]);

        let f = audit("fn f(mut a: f32) {\n    a /= 2.0;\n}\n");
        assert!(kinds(&f).contains(&Kind::FpArith));
    }

    #[test]
    fn float_path_is_flagged() {
        let f = audit("fn f() -> f64 {\n    f64::EPSILON\n}\n");
        let k = kinds(&f);
        assert!(k.contains(&Kind::FpType), "expected fp type, got {k:?}");
    }

    #[test]
    fn parse_error_is_reported() {
        let opts = AuditOptions {
            usize_is_64bit: false,
        };
        assert!(audit_source(Path::new("bad.rs"), "fn f( {", opts).is_err());
    }
}
