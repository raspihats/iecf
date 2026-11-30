//! Names and types: every name resolves, every value meets its target
//! by the standard's conversion rules, every call fits what it calls.
//!
//! One error per mistake: an expression whose type could not be worked
//! out is `Ty::Unknown`, and nothing is reported against it again.

use crate::stdlib::{Dir, reserved_name, std_fb, std_sig, unify};

mod dynamic;
mod kept;
mod pointers;
mod query_itf;
mod stdcall;
mod var_info;
use crate::Binding;
use crate::types::{Conversion, Elem, Ty};
use crate::{Extension, Options};
use iecf_diagnostics::{Code, Diagnostic, Span};
use iecf_syntax::ast::*;
use std::collections::{HashMap, HashSet};

/// An integer or a bit string other than BOOL: what implicit-narrowing
/// converts between.
fn narrowable(e: Elem) -> bool {
    e.is_int() || e.unsigned_of().is_some()
}

/// What implicit-narrowing converts `a` to `b` by, when Ed.3 has it only
/// explicit: between integers and bit strings, an integer to a real,
/// LREAL to REAL.
fn narrows(a: Elem, b: Elem) -> bool {
    (narrowable(a) && narrowable(b)) || (a.is_int() && b.is_real()) || (a == Elem::Lreal && b == Elem::Real)
}

/// The operators literal-widening widens: arithmetic and comparison.
fn widening_op(op: BinaryOp) -> bool {
    use BinaryOp::*;
    matches!(op, Add | Sub | Mul | Div | Mod | Eq | Ne | Lt | Le | Gt | Ge)
}

/// fb-init: `var.FB_init(bInitRetains := TRUE, bInCopyCode := FALSE,
/// args)`, the arguments by name (those in order named by `extra`, the
/// FB_init's inputs after its first two), at spans of their own inside
/// `at`, the arguments' parenthesis: the call the checker checks and the
/// generator makes, bInitRetains its cold start's.
pub(crate) fn fb_init_call(var: &Expr, args: &[Arg], extra: &[String], at: Span, level: u32) -> Expr {
    // Each level of the chain its own spans, past the parenthesis.
    let at = Span::new(at.file, at.start, at.end + 4 * level);
    let point = |o: u32| Span::new(at.file, o, o);
    let flag = |value: bool, sp: Span| Expr {
        kind: ExprKind::Literal(Literal {
            kind: LiteralKind::Bool,
            type_prefix: None,
            negative: false,
            text: if value { "TRUE" } else { "FALSE" }.to_string(),
            span: sp,
        }),
        span: sp,
    };
    let name = |t: &str, sp: Span| Ident { text: t.to_string(), span: sp };
    let mut all = vec![
        Arg::Input(name("bInitRetains", point(at.start)), flag(true, Span::new(at.file, at.start, at.start + 1))),
        Arg::Input(
            name("bInCopyCode", point(at.end)),
            flag(false, Span::new(at.file, at.end.saturating_sub(1), at.end)),
        ),
    ];
    let mut i = 0;
    for a in args {
        all.push(match a {
            Arg::Positional(x) => {
                let n = extra.get(i).cloned().unwrap_or_else(|| format!("IN{}", i + 3));
                i += 1;
                Arg::Input(name(&n, x.span), x.clone())
            }
            other => other.clone(),
        });
    }
    let target = match &var.kind {
        ExprKind::Name(id) => {
            Expr { kind: ExprKind::Name(Ident { text: id.text.clone(), span: point(at.end) }), span: point(at.end) }
        }
        // A structure's member (struct-blocks): its path, its own spans.
        _ => var.clone(),
    };
    let callee =
        Expr { kind: ExprKind::Member(Box::new(target), name("FB_init", point(at.start))), span: point(at.start) };
    Expr { kind: ExprKind::Call { callee: Box::new(callee), args: all }, span: at }
}

/// struct-blocks: an argument written on a structure's member, for a
/// variable of the structure at `path`: a member's name (`names`) that
/// member of it, THIS or THIS^ the structure itself.
fn struct_arg(a: &Arg, path: &Expr, names: &[String]) -> Arg {
    fn x(e: &Expr, path: &Expr, names: &[String]) -> Expr {
        let this = |e: &Expr| matches!(&e.kind, ExprKind::Name(t) if t.is("THIS"));
        let kind = match &e.kind {
            ExprKind::Deref(b) if this(b) => return Expr { kind: path.kind.clone(), span: e.span },
            ExprKind::Name(t) if t.is("THIS") => return Expr { kind: path.kind.clone(), span: e.span },
            ExprKind::Name(n) if names.contains(&upper(&n.text)) => ExprKind::Member(Box::new(path.clone()), n.clone()),
            ExprKind::Member(b, m) => ExprKind::Member(Box::new(x(b, path, names)), m.clone()),
            ExprKind::Index(b, ix) => {
                ExprKind::Index(Box::new(x(b, path, names)), ix.iter().map(|i| x(i, path, names)).collect())
            }
            ExprKind::Deref(b) => ExprKind::Deref(Box::new(x(b, path, names))),
            ExprKind::Paren(b) => ExprKind::Paren(Box::new(x(b, path, names))),
            ExprKind::BitAccess(b, i) => ExprKind::BitAccess(Box::new(x(b, path, names)), i.clone()),
            ExprKind::Unary(o, b) => ExprKind::Unary(*o, Box::new(x(b, path, names))),
            ExprKind::Binary(o, l, r) => ExprKind::Binary(*o, Box::new(x(l, path, names)), Box::new(x(r, path, names))),
            ExprKind::Call { callee, args } => ExprKind::Call {
                callee: callee.clone(),
                args: args.iter().map(|a| struct_arg(a, path, names)).collect(),
            },
            k => k.clone(),
        };
        Expr { kind, span: e.span }
    }
    match a {
        Arg::Positional(e) => Arg::Positional(x(e, path, names)),
        Arg::Input(n, e) => Arg::Input(n.clone(), x(e, path, names)),
        Arg::Output { not, name, target } => {
            Arg::Output { not: *not, name: name.clone(), target: x(target, path, names) }
        }
    }
}

/// Whether a statement names `name` anywhere, as a variable (a bare name).
fn stmt_names(s: &Stmt, name: &str) -> bool {
    fn e(x: &Expr, n: &str) -> bool {
        match &x.kind {
            ExprKind::Name(id) => id.is(n),
            ExprKind::Member(b, _)
            | ExprKind::BitAccess(b, _)
            | ExprKind::Deref(b)
            | ExprKind::Unary(_, b)
            | ExprKind::Paren(b) => e(b, n),
            ExprKind::Index(b, ix) => e(b, n) || ix.iter().any(|i| e(i, n)),
            ExprKind::Binary(_, a, b) => e(a, n) || e(b, n),
            ExprKind::Call { callee, args } => {
                e(callee, n)
                    || args.iter().any(|a| match a {
                        Arg::Positional(x) | Arg::Input(_, x) | Arg::Output { target: x, .. } => e(x, n),
                    })
            }
            _ => false,
        }
    }
    let all = |b: &[Stmt]| b.iter().any(|s| stmt_names(s, name));
    match &s.kind {
        StmtKind::Assign { target, value }
        | StmtKind::RefAssign { target, value }
        | StmtKind::AssignAttempt { target, value } => e(target, name) || e(value, name),
        StmtKind::Call(x) | StmtKind::Eval(x) => e(x, name),
        StmtKind::If { branches, else_body } => {
            branches.iter().any(|(c, b)| e(c, name) || all(b)) || else_body.as_deref().is_some_and(all)
        }
        StmtKind::Case { selector, arms, else_body } => {
            e(selector, name) || arms.iter().any(|a| all(&a.body)) || else_body.as_deref().is_some_and(all)
        }
        StmtKind::For { from, to, by, body, .. } => {
            e(from, name) || e(to, name) || by.as_ref().is_some_and(|b| e(b, name)) || all(body)
        }
        StmtKind::While { cond, body } => e(cond, name) || all(body),
        StmtKind::Repeat { body, until } => all(body) || e(until, name),
        _ => false,
    }
}

/// Every label in a statement list and the lists inside it.
fn labels_in(body: &[Stmt], out: &mut Vec<(String, Span)>) {
    for s in body {
        match &s.kind {
            StmtKind::Label(id) => out.push((upper(&id.text), id.span)),
            StmtKind::If { branches, else_body } => {
                branches.iter().for_each(|(_, b)| labels_in(b, out));
                else_body.iter().for_each(|b| labels_in(b, out));
            }
            StmtKind::Case { arms, else_body, .. } => {
                arms.iter().for_each(|a| labels_in(&a.body, out));
                else_body.iter().for_each(|b| labels_in(b, out));
            }
            StmtKind::For { body, .. } | StmtKind::While { body, .. } | StmtKind::Repeat { body, .. } => {
                labels_in(body, out)
            }
            _ => {}
        }
    }
}

/// Whether every argument in order comes before every one by name.
pub(super) fn in_order_first(args: &[Arg]) -> bool {
    let first_named = args.iter().position(|a| !matches!(a, Arg::Positional(_))).unwrap_or(args.len());
    args[first_named..].iter().all(|a| !matches!(a, Arg::Positional(_)))
}

/// Why a call mixing arguments in order and by name is refused.
pub(super) fn mixed_message(extension: bool, args: &[Arg]) -> String {
    let base = "a call passes its arguments all by name or all in order, not both (Ed.3 6.6.1.4)";
    match (extension, in_order_first(args)) {
        (true, _) => format!("{base}; under mixed-arguments, those in order first, then those by name"),
        (false, true) => {
            format!("{base} (newer CODESYS takes those in order first, then by name: --extension mixed-arguments)")
        }
        (false, false) => base.to_string(),
    }
}

/// A bit string as the unsigned integer of its width
/// (bit-string-arithmetic); any other type as it is.
fn as_unsigned(t: &Ty) -> Ty {
    match t.elem().and_then(Elem::unsigned_of) {
        Some(u) => Ty::Elem(u),
        None => t.clone(),
    }
}

fn upper(s: &str) -> String {
    s.to_ascii_uppercase()
}

/// An enumeration declared in place: its base type and its values.
type InPlaceEnum = std::rc::Rc<(Option<Ident>, Vec<EnumValue>)>;

/// A variable as a POU sees it.
#[derive(Clone, Debug)]
struct Var {
    ty: Ty,
    constant: bool,
    /// Gone when its POU returns: VAR_TEMP, or any variable of a FUNCTION
    /// but a VAR_EXTERNAL (Ed.3 6.4.4.10.3, for REF()).
    temp: bool,
    /// At an input address, `%I` (or `%I*`), its own or its global's.
    input: bool,
    /// An `ARRAY[*]` input: the caller's array itself, read and never
    /// written (docs/dependencies.md).
    flex_in: bool,
    /// An input that is a function block instance or holds one, in an
    /// array or a structure: the instance's variables are read, never
    /// written, and it is not called (Ed.3 6.6.1.4 rule 4, 6.6.3.4 rules
    /// 6 and 7).
    inst_in: bool,
}

impl Var {
    fn of(ty: Ty, constant: bool) -> Var {
        Var { ty, constant, temp: false, input: false, flex_in: false, inst_in: false }
    }
}

/// A name a POU declares, as a constant expression sees it.
#[derive(Clone, Copy)]
enum Konst<'a> {
    /// A CONSTANT with an initial value.
    Value(&'a VarDecl, &'a Expr),
    /// A VAR_EXTERNAL: the global's.
    Global,
    /// A variable: no constant, and no global of its name seen.
    Not,
}

/// Whether a declaration is of an integer type, which a constant
/// integer expression may name.
fn int_decl(d: &VarDecl) -> bool {
    matches!(&d.ty, TypeSpec::Named(id) if Elem::from_name(&id.text).is_some_and(|e| e.is_int()))
}

/// Whether a parameter of type `param` takes a variable of type `arg` as
/// an `ARRAY[*]` does (Ed.3 6.5.3): an array of as many dimensions and
/// the same element type, whatever its bounds.
fn flex_takes(param: &Ty, arg: &Ty) -> bool {
    match (param, arg) {
        (Ty::Array { elem: a, dims: da }, Ty::Array { elem: b, dims: db }) => {
            a == b && da.len() == db.len() && da.iter().all(Option::is_none)
        }
        _ => false,
    }
}

/// Whether `t` is a variable-length array, `ARRAY[*]`.
fn is_flex(t: &Ty) -> bool {
    matches!(t, Ty::Array { dims, .. } if dims.iter().any(Option::is_none))
}

/// Whether a declaration is at an input address.
fn at_input(d: &VarDecl) -> bool {
    d.location.as_ref().is_some_and(|l| l.area() == Some('I'))
}

/// A parameter of a function or function block.
#[derive(Clone, Debug)]
struct Param {
    name: String,
    dir: Dir,
    ty: Ty,
    /// A VAR_IN_OUT CONSTANT (the in-out-constant extension).
    constant: bool,
}

/// A global's declaration, and whether it is CONSTANT.
type GlobalDecl<'a> = (&'a VarDecl, bool);

/// A CONFIGURATION as its POUs' VAR_EXTERNALs see it (Ed.3 6.5.2.2).
struct ConfigScope<'a> {
    /// Upper-cased.
    name: String,
    /// Its own globals, which each of its resources sees.
    globals: HashMap<String, GlobalDecl<'a>>,
    resources: Vec<ResourceScope<'a>>,
}

/// A RESOURCE: its name (none when the configuration names none), its
/// own globals, the program instances it runs and their PROGRAMs,
/// upper-cased.
struct ResourceScope<'a> {
    name: Option<String>,
    globals: HashMap<String, GlobalDecl<'a>>,
    programs: Vec<(String, String)>,
}

/// A variable declared `AT %I*` (or `%Q*`, `%M*`) somewhere inside an
/// instance: its path from the instance, and what VAR_CONFIG must give.
#[derive(Clone, Debug)]
struct Partly {
    path: Vec<String>,
    area: char,
    ty: Ty,
}

/// Where VAR_CONFIG paths start: a program instance, under the names
/// that lead to it (`cpu.main`; `main`; `PLC_PRG` for a VAR_CONFIG list).
struct ProgInstance {
    prefix: Vec<String>,
    program: String,
    span: Span,
}

/// The name a call is written with, for a message.
fn callee_name(callee: &Expr) -> String {
    match &callee.kind {
        ExprKind::Name(id) => id.text.clone(),
        _ => String::new(),
    }
}

/// What a call may run, for the recursion check.
#[derive(Clone, PartialEq, Eq, Hash)]
enum CallTo {
    /// A FUNCTION, a block's base body (`SUPER()`), a base's method
    /// (`SUPER.m()`): that one.
    Exactly(String),
    /// A block instance called: its type's body, or a derived type's,
    /// as the instance may be one (Ed.3 6.6.8).
    Body(String),
    /// `x.m()`, `THIS.m()`: the method, or an override of it in a type
    /// derived from `x`'s.
    Method(String, String),
    /// A method through an interface: any implementation of it.
    Itf(String, String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Callee {
    Function,
    FunctionBlock,
    /// A program instance's connections in a resource (Ed.3 6.8.2).
    Program,
}

pub(crate) struct Checker<'a> {
    options: Options,
    pous: HashMap<String, &'a Pou>,
    types: HashMap<String, &'a TypeDecl>,
    /// Every global, the first of each name: what a POU's VAR_EXTERNAL
    /// is typed and folded by. Which one a VAR_EXTERNAL is depends on
    /// where its POU runs: `top_globals` and `configs` (Ed.3 6.5.2.2).
    globals: HashMap<String, (&'a VarDecl, bool)>,
    /// VAR_GLOBAL at the top of a file, a global variable list: seen in
    /// every configuration.
    top_globals: HashMap<String, (&'a VarDecl, bool)>,
    /// The globals of the list being checked, and those of them set up
    /// so far, in the order they are (initial-expressions): an initial
    /// value names only those (E0036).
    init_globals: (HashSet<String>, HashSet<String>),
    /// The globals the initial values of that list see, and whether one
    /// is being checked: with initial-expressions, a global's initial
    /// value reads them.
    init_view: HashMap<String, (&'a VarDecl, bool)>,
    init_view_on: bool,
    /// Each CONFIGURATION: its name, its globals and its resources', and
    /// the PROGRAMs its resources run.
    configs: Vec<ConfigScope<'a>>,
    /// enumerated value -> the enum types that have it
    enum_values: HashMap<String, Vec<std::rc::Rc<str>>>,
    type_cache: HashMap<String, Ty>,
    resolving: Vec<String>,
    struct_fields: HashMap<String, HashMap<String, Ty>>,
    /// The enumerations declared in place, by the name the checker gives
    /// each (`resolve_spec`): its base type and its values.
    inplace: HashMap<String, InPlaceEnum>,
    params_cache: HashMap<String, Vec<Param>>,
    /// POU or structure type -> its `*` addresses, through nested instances.
    partly_cache: HashMap<String, Vec<Partly>>,
    /// Untyped one-character STRING literals, by span: each is a CHAR
    /// where a CHAR is wanted (Ed.3 Table 6, 1b: "String of length one
    /// or character CHAR").
    /// Untyped one-character string literals, `true` for a double-byte
    /// one: a CHAR or WCHAR where one is wanted (Ed.3 Table 6, 1b and 2b).
    one_char: std::collections::HashMap<Span, bool>,
    partly_visiting: Vec<String>,
    diags: Vec<Diagnostic>,
    // The POU being checked.
    locals: HashMap<String, Var>,
    pou_kind: Option<PouKind>,
    /// The POU being checked, upper-cased.
    pou_key: String,
    /// The POU being checked, its declarations (pointers.rs).
    cur_pou: Option<&'a Pou>,
    steps: HashMap<String, Span>,
    actions: HashMap<String, Span>,
    loop_depth: usize,
    /// Where a property was refused as a variable (properties): said once.
    prop_refused: HashSet<Span>,
    /// The labels of each statement list being checked, the innermost
    /// last (jump-labels): a JMP goes to one of these.
    labels: Vec<Vec<(String, Span)>>,
    /// Every label of the body being checked, at any depth.
    all_labels: Vec<(String, Span)>,
    /// The type whose instance `THIS` is: in a FUNCTION_BLOCK's body, and
    /// in a method of a CLASS or FUNCTION_BLOCK (Ed.3 6.6.5.7.2).
    this_type: Option<String>,
    /// How deep in `place` the checker is: the outermost one checks what
    /// is written as a whole.
    place_depth: u32,
    /// The instance's variables the POU being checked reaches as its own:
    /// `THIS.x` is `x` for each.
    own_vars: std::collections::HashSet<String>,
    /// The type's variables the method being checked hides with its own
    /// (shadowing): `THIS^.x` is still the type's.
    shadowed: std::collections::HashSet<String>,
    /// In a method: its type's variables it cannot reach, and why (Ed.3
    /// 6.6.7.2.3: not its VAR_TEMP, VAR_IN_OUT, R_EDGE or F_EDGE inputs).
    hidden: HashMap<String, &'static str>,
    /// The VAR_IN_OUTs of the type whose methods are checked, which
    /// method-in-outs lets them use.
    method_inouts: HashSet<String>,
    /// method-in-outs: each method's in-out it keeps past its call, by
    /// (method key, in-out), and why (kept.rs).
    kept_inouts: HashMap<(String, String), String>,
    /// method-in-outs: each call giving a method's in-out a variable that
    /// may be gone after it, checked at the end (kept.rs).
    inout_calls: Vec<kept::InOutCall>,
    /// method-in-outs: the REF= being checked binds the method's own
    /// in-out to a reference outliving the call (kept.rs).
    ref_kept_inout: bool,
    /// pointers: each pointer that may point into a temporary, kept in a
    /// VAR that may only be compared, by where, the VAR's name and its
    /// block, checked at the end (pointers.rs).
    compared_ptrs: Vec<(Span, String, String)>,
    /// properties: the upper-cased names of every POU's property
    /// accessors, `PROPERTY_SET_X` and `PROPERTY_GET_X`, gathered once at
    /// the first assignment to a member (`property_set`).
    property_methods: Option<HashSet<String>>,
    /// Each use of one warned already: a place may be checked twice.
    inout_warned: HashSet<Span>,
    /// Each CLASS's and FUNCTION_BLOCK's base type, when it EXTENDS one
    /// that may be its base (Ed.3 6.6.5.5, 6.6.7.2.7): upper-cased keys.
    bases: HashMap<String, String>,
    /// The variables a derived type inherits, while its declarations
    /// are checked: one declared again is 6.6.5.5.5's error 1.
    inherited: std::collections::HashSet<String>,
    /// The `SUPER()` already in the body being checked (Ed.3 6.6.7.2.9:
    /// once).
    super_body: Option<Span>,
    /// Every call of the project's POUs and methods, for the recursion
    /// check (`check_recursion`): the caller's key, what it calls, where.
    calls: Vec<(String, CallTo, Span)>,
    /// An action's body being checked: its own node in the call graph,
    /// its owner's `pou_key` kept for everything else.
    call_from: Option<String>,
    /// A method call written `SUPER.m()`: the base's method itself.
    static_call: bool,
    /// super-calls: the `SUPER(args)` being checked, whose in-outs not
    /// given keep the instance's binding.
    super_call: Option<Span>,
    /// The names the POU being checked declares, for constant expressions
    /// (Ed.3 6.6.1.2.4): its constants' values, and what hides a global.
    consts: HashMap<String, Konst<'a>>,
    /// How deep a constant's value is being worked out, through others.
    const_depth: u8,
    /// Whether the declaration being resolved may be `ARRAY[*]` (Ed.3
    /// 6.5.3): taken by the first `resolve_spec`.
    star_ok: bool,
    /// dynamic-memory: whether the expression checked now is the whole
    /// value of an assignment (`__NEW`'s place), or the call the whole
    /// statement (`__DELETE`'s); whether `__NEW` was met; each RETAIN
    /// declaration that holds a pointer, warned of (W0006) until then.
    new_ok: bool,
    delete_ok: bool,
    saw_new: bool,
    retained_ptrs: Vec<usize>,
    /// struct-blocks: the instance members of the structure whose fields'
    /// initial values are checked, by name: what such a value may name.
    siblings: HashMap<String, Ty>,
    /// What was worked out, for the code generator (`crate::Types`).
    pub(crate) out: crate::Types,
}

impl<'a> Checker<'a> {
    pub(crate) fn new(options: Options) -> Self {
        Checker {
            options,
            pous: HashMap::new(),
            types: HashMap::new(),
            globals: HashMap::new(),
            top_globals: HashMap::new(),
            init_globals: (HashSet::new(), HashSet::new()),
            init_view: HashMap::new(),
            init_view_on: false,
            configs: Vec::new(),
            enum_values: HashMap::new(),
            type_cache: HashMap::new(),
            resolving: Vec::new(),
            struct_fields: HashMap::new(),
            inplace: HashMap::new(),
            params_cache: HashMap::new(),
            partly_cache: HashMap::new(),
            one_char: std::collections::HashMap::new(),
            partly_visiting: Vec::new(),
            diags: Vec::new(),
            locals: HashMap::new(),
            pou_kind: None,
            pou_key: String::new(),
            cur_pou: None,
            steps: HashMap::new(),
            actions: HashMap::new(),
            loop_depth: 0,
            prop_refused: HashSet::new(),
            labels: Vec::new(),
            all_labels: Vec::new(),
            this_type: None,
            place_depth: 0,
            own_vars: std::collections::HashSet::new(),
            shadowed: std::collections::HashSet::new(),
            hidden: HashMap::new(),
            method_inouts: HashSet::new(),
            kept_inouts: HashMap::new(),
            inout_calls: Vec::new(),
            ref_kept_inout: false,
            compared_ptrs: Vec::new(),
            property_methods: None,
            inout_warned: HashSet::new(),
            bases: HashMap::new(),
            inherited: std::collections::HashSet::new(),
            super_body: None,
            calls: Vec::new(),
            call_from: None,
            static_call: false,
            super_call: None,
            consts: HashMap::new(),
            const_depth: 0,
            star_ok: false,
            new_ok: false,
            delete_ok: false,
            saw_new: false,
            retained_ptrs: Vec::new(),
            siblings: HashMap::new(),
            out: crate::Types::default(),
        }
    }

    fn error(&mut self, code: Code, span: Span, message: impl Into<String>) {
        self.diags.push(Diagnostic::new(code, span, message));
    }

    pub(crate) fn finish(mut self) -> (Vec<Diagnostic>, crate::Types) {
        self.retained_pointers();
        self.kept_inouts_checked();
        self.compared_pointers_checked();
        (self.diags, self.out)
    }

    // ---- the project ----------------------------------------------

    /// Every POU, type and global of every file, before any body is read:
    /// a name may be used above its declaration, or in another file.
    pub(crate) fn collect(&mut self, units: &[&'a SourceUnit]) {
        let mut top: HashMap<String, Span> = HashMap::new();
        let mut declare_top = |c: &mut Self, id: &Ident, what: &str| {
            if let Some(why) = reserved_name(&id.text) {
                c.error(
                    Code::ReservedName,
                    id.span,
                    format!(
                        "'{}' is reserved: it names {why} (Ed.3 6.1.3); choose another name for this {what}",
                        id.text
                    ),
                );
            }
            if top.insert(upper(&id.text), id.span).is_some() {
                c.error(
                    Code::Duplicate,
                    id.span,
                    format!("'{}' is declared twice: POUs and types share one namespace", id.text),
                );
                return false;
            }
            true
        };
        for unit in units {
            for item in &unit.items {
                match item {
                    Item::Pou(p) if !p.name.text.is_empty() => {
                        let what = p.kind.keyword();
                        if declare_top(self, &p.name, what) {
                            let owner = upper(&p.name.text);
                            self.pous.insert(owner.clone(), p);
                            // Each method by `T__M`, as a FUNCTION is by its name.
                            let mut seen = std::collections::HashSet::new();
                            for m in p.methods.iter().filter(|m| !m.name.text.is_empty()) {
                                if !seen.insert(upper(&m.name.text)) {
                                    self.error(
                                        Code::Duplicate,
                                        m.name.span,
                                        format!(
                                            "{} has two methods '{}': a method is not overloaded (Ed.3 6.6.5.4.3 NOTE 1)",
                                            p.name.text, m.name.text
                                        ),
                                    );
                                    continue;
                                }
                                self.pous.insert(crate::method_key(&owner, &m.name.text), m);
                            }
                        }
                    }
                    Item::Types(decls) => {
                        for d in decls {
                            if d.name.text.is_empty() || !declare_top(self, &d.name, "type") {
                                continue;
                            }
                            self.types.insert(upper(&d.name.text), d);
                            if let TypeDef::Spec(TypeSpec::Enum { values, .. }) = &d.def {
                                for v in values {
                                    self.enum_values
                                        .entry(upper(&v.name.text))
                                        .or_default()
                                        .push(upper(&d.name.text).into());
                                }
                            }
                        }
                    }
                    Item::Globals(block) => {
                        let mut top = std::mem::take(&mut self.top_globals);
                        self.collect_globals(block, &mut top);
                        self.top_globals = top;
                    }
                    Item::Configuration(c) => self.collect_configuration(c),
                    Item::Pou(_) | Item::ConfigList(..) | Item::Namespace(_) | Item::Using(_) => {}
                }
            }
        }
    }

    /// The globals of `block` into `scope`, one name once there, and the
    /// first of each name into `globals`.
    fn collect_globals(&mut self, block: &'a VarBlock, scope: &mut HashMap<String, (&'a VarDecl, bool)>) {
        for d in &block.decls {
            for n in &d.names {
                let key = upper(&n.text);
                if scope.insert(key.clone(), (d, block.constant)).is_some() {
                    self.error(Code::Duplicate, n.span, format!("global variable '{}' is declared twice", n.text));
                }
                self.globals.entry(key).or_insert((d, block.constant));
            }
        }
    }

    /// A CONFIGURATION: its name once in the project, and not IECF, which
    /// names the runtime's header and C (docs/c-output.md §2); its
    /// globals and its resources', one name once (Ed.3 6.5.2.2).
    fn collect_configuration(&mut self, c: &'a Configuration) {
        let name = upper(&c.name.text);
        if name == "IECF" {
            self.error(
                Code::ReservedName,
                c.name.span,
                "'IECF' is reserved for a CONFIGURATION: iecf.h and the C prefix iecf_ are the runtime's; choose another name",
            );
        }
        if self.configs.iter().any(|s| s.name == name) {
            self.error(Code::Duplicate, c.name.span, format!("CONFIGURATION '{}' is declared twice", c.name.text));
        }
        let mut globals = HashMap::new();
        for b in &c.globals {
            self.collect_globals(b, &mut globals);
        }
        // A resource's globals are its own (Ed.3 6.5.2.2): two resources
        // may name theirs alike, and one named as its configuration's
        // hides that one in the resource, as an inner name does in
        // CODESYS (decided 2026-11-13, florin).
        let mut resources = Vec::new();
        for r in &c.resources {
            let mut own = HashMap::new();
            for b in &r.globals {
                self.collect_globals(b, &mut own);
            }
            let programs = r.programs.iter().map(|p| (upper(&p.name.text), upper(&p.program_type.text))).collect();
            resources.push(ResourceScope { name: r.name.as_ref().map(|n| upper(&n.text)), globals: own, programs });
        }
        self.configs.push(ConfigScope { name, globals, resources });
    }

    pub(crate) fn check_all(&mut self, units: &[&'a SourceUnit]) {
        self.check_bases();
        self.check_interface_names();
        let mut lists: Vec<(&'a [ConfigInit], Span)> = Vec::new();
        let mut configured = false;
        // The top-level globals are set up first, in the order written.
        self.init_globals = (self.top_globals.keys().cloned().collect(), HashSet::new());
        self.init_view = self.top_globals.clone();
        for unit in units {
            // Once per name and file, where it first stands: the rest are
            // the same choice.
            if !self.options.has(Extension::Properties) {
                for at in &unit.properties {
                    self.error(
                        Code::UnexpectedToken,
                        *at,
                        "PROPERTY is CODESYS's and TwinCAT's (a GET and a SET, called where it is read and \
                         assigned), not IEC 61131-3 Ed.3: write a METHOD, or --extension properties",
                    );
                }
            }
            if !self.options.has(Extension::EmptyArguments) {
                for at in &unit.empty_arguments {
                    self.error(
                        Code::UnexpectedToken,
                        *at,
                        "an argument given nothing (Ed.3 Annex A, Param_Assign, takes an expression or a variable): \
                         leave it out, or --extension empty-arguments, as CODESYS's and TwinCAT's input assistant \
                         writes every parameter",
                    );
                }
            }
            if !self.options.has(Extension::StraySemicolons) {
                for at in &unit.stray_semicolons {
                    self.error(
                        Code::UnexpectedToken,
                        *at,
                        "a ';' that ends nothing (Ed.3 Annex A: none follows END_TYPE or a POU's end, and a \
                         declaration has one only): leave it out, or --extension stray-semicolons, as CODESYS and \
                         TwinCAT take it",
                    );
                }
            }
            if !self.options.has(Extension::OptionalSemicolons) {
                for at in &unit.missing_semicolons {
                    self.error(
                        Code::UnexpectedToken,
                        *at,
                        "expected ';' after the statement (Ed.3 Annex A, Stmt_List): END_IF, END_CASE and the other \
                         ends are followed by one; CODESYS and TwinCAT leave it out, --extension optional-semicolons",
                    );
                }
            }
            if !self.options.has(Extension::ChainedAssignment) {
                for at in &unit.chained_assignments {
                    self.error(
                        Code::UnexpectedToken,
                        *at,
                        "an assignment is a statement, not a value (Ed.3 7.3.2, Table 72): assign each target on its own; \
                         CODESYS, TwinCAT and Siemens chain them, --extension chained-assignment",
                    );
                }
            }
            let mut said = HashSet::new();
            for (at, text) in &unit.keyword_names {
                if !self.options.has(Extension::KeywordNames) && said.insert(upper(text)) {
                    self.error(
                        Code::UnexpectedToken,
                        *at,
                        format!(
                            "'{text}' is the keyword {} and cannot be a name (Ed.3 6.1.3): choose another name; \
                             CODESYS does not reserve it, --extension keyword-names",
                            text.to_ascii_uppercase()
                        ),
                    );
                }
            }
            for item in &unit.items {
                match item {
                    Item::Types(decls) => {
                        for d in decls {
                            self.check_type_decl(d);
                        }
                    }
                    // One the parser found no name for (`FUNCTION_BLOCK
                    // Task`, TASK a keyword) is not registered: its error
                    // is the parser's.
                    Item::Pou(p) if p.name.text.is_empty() => {}
                    Item::Pou(p) => self.check_pou(p),
                    Item::Globals(b) => self.check_global_block(b),
                    Item::Configuration(c) => {
                        configured = true;
                        self.check_configuration(c);
                    }
                    Item::ConfigList(entries, at) => lists.push((entries, *at)),
                    // Taken out before the check (namespaces.rs).
                    Item::Namespace(_) | Item::Using(_) => {}
                }
            }
        }
        self.check_config_lists(&lists, configured);
        self.check_blocks_contain_themselves();
        self.check_recursion();
        self.check_externals();
    }

    /// E0017: each VAR_EXTERNAL against the globals where its POU runs
    /// (Ed.3 6.5.2.2): in each RESOURCE that runs it, the resource's, its
    /// configuration's and the top-level ones; a POU no configuration
    /// runs, a library's, against any global of the name. A global named
    /// as one further out hides it.
    ///
    /// Which global each name reaches, in each place, goes to the
    /// generator (`Types::bindings`): where one type's instances reach
    /// different ones, each holds its own (docs/dependencies.md). A
    /// FUNCTION has no instance to hold which, so it reaches one; and
    /// CONSTANT globals of one name hold one value (`check_one_constant`).
    fn check_externals(&mut self) {
        let configs = std::mem::take(&mut self.configs);
        let top = self.top_globals.clone();
        let mut seen: std::collections::HashSet<(Span, String)> = std::collections::HashSet::new();
        let mut ran: std::collections::HashSet<String> = std::collections::HashSet::new();
        let none = HashMap::new();
        self.check_one_constant(&configs, &top);
        for c in &configs {
            // Per type and name: each global reached, and where.
            let mut found: std::collections::BTreeMap<
                (String, String),
                std::collections::BTreeMap<Binding, Vec<String>>,
            > = std::collections::BTreeMap::new();
            // The configuration's own instances, its globals', run where
            // they are declared: they see its globals and the top-level
            // ones, no resource's.
            let decls: Vec<&'a VarDecl> = c.globals.values().map(|(d, _)| *d).collect();
            let mut own: Vec<String> = Vec::new();
            for d in decls {
                let t = self.resolve_spec(&d.ty, false);
                own.extend(self.instance_types(&t, 0));
                own.extend(self.init_calls(d));
            }
            // And the FUNCTIONs the top-level globals' initial values
            // call, run as those are set up (initial-expressions).
            for (d, _) in top.values() {
                own.extend(self.init_calls(d));
            }
            if !own.is_empty() {
                let mut scope = top.clone();
                let mut binds: HashMap<String, Binding> =
                    top.keys().map(|k| (k.clone(), Binding::Top(k.clone()))).collect();
                for (k, v) in &c.globals {
                    scope.insert(k.clone(), *v);
                    binds.insert(k.clone(), Binding::Config(k.clone()));
                }
                let where_ = format!("CONFIGURATION {}", c.name);
                for key in self.reached(&own) {
                    ran.insert(key.clone());
                    let place =
                        format!("in {where_}, which declares an instance running {}", crate::namespaces::display(&key));
                    self.check_pou_externals(&key, &none, &scope, &place, &mut seen);
                    let owner = crate::owner_of(&key).to_string();
                    for n in self.needs(&key, 0) {
                        if let Some(b) = binds.get(&n) {
                            let at = found.entry((owner.clone(), n)).or_default().entry(b.clone()).or_default();
                            if !at.contains(&where_) {
                                at.push(where_.clone());
                            }
                        }
                    }
                }
            }
            for r in &c.resources {
                let rname = r.name.clone().unwrap_or_default();
                let mut scope = top.clone();
                let mut binds: HashMap<String, Binding> =
                    top.keys().map(|k| (k.clone(), Binding::Top(k.clone()))).collect();
                for (k, v) in &c.globals {
                    scope.insert(k.clone(), *v);
                    binds.insert(k.clone(), Binding::Config(k.clone()));
                }
                for (k, v) in &r.globals {
                    scope.insert(k.clone(), *v);
                    binds.insert(k.clone(), Binding::Resource(rname.clone(), k.clone()));
                }
                let where_ = match &r.name {
                    Some(n) => format!("resource {n} of CONFIGURATION {}", c.name),
                    None => format!("CONFIGURATION {}", c.name),
                };
                // A PROGRAM's own VAR_GLOBALs (Ed.3 Table 47, 8a and 8b)
                // are seen by what each instance of it contains: the
                // instances it holds and the FUNCTIONs it calls, beside
                // what the resource sees. Each instance has its own.
                for (inst, ptype) in &r.programs {
                    let own = self.program_globals(ptype);
                    if own.is_empty() {
                        continue;
                    }
                    let mut pscope = scope.clone();
                    let mut pbinds = binds.clone();
                    for (k, v) in &own {
                        pscope.insert(k.clone(), *v);
                        pbinds.insert(k.clone(), Binding::Program(rname.clone(), inst.clone(), k.clone()));
                    }
                    let pwhere = format!("program {inst} of {where_}");
                    for key in self.reached(std::slice::from_ref(ptype)) {
                        ran.insert(key.clone());
                        let place = format!("in {pwhere}, which runs {}", crate::namespaces::display(&key));
                        self.check_pou_externals(&key, &none, &pscope, &place, &mut seen);
                        let owner = crate::owner_of(&key).to_string();
                        for n in self.needs(&key, 0) {
                            if let Some(b) = pbinds.get(&n) {
                                let at = found.entry((owner.clone(), n)).or_default().entry(b.clone()).or_default();
                                if !at.contains(&pwhere) {
                                    at.push(pwhere.clone());
                                }
                            }
                        }
                    }
                }
                // Its other programs, and the instances its own globals hold.
                let mut roots: Vec<String> = Vec::new();
                for (_, ptype) in &r.programs {
                    if self.program_globals(ptype).is_empty() {
                        roots.push(ptype.clone());
                    }
                }
                let held: Vec<&'a VarDecl> = r.globals.values().map(|(d, _)| *d).collect();
                for d in held {
                    let t = self.resolve_spec(&d.ty, false);
                    roots.extend(self.instance_types(&t, 0));
                    roots.extend(self.init_calls(d));
                }
                for key in self.reached(&roots) {
                    ran.insert(key.clone());
                    let place = format!("in {where_}, which runs {}", crate::namespaces::display(&key));
                    self.check_pou_externals(&key, &none, &scope, &place, &mut seen);
                    let owner = crate::owner_of(&key).to_string();
                    for n in self.needs(&key, 0) {
                        if let Some(b) = binds.get(&n) {
                            let at = found.entry((owner.clone(), n)).or_default().entry(b.clone()).or_default();
                            if !at.contains(&where_) {
                                at.push(where_.clone());
                            }
                        }
                    }
                }
            }
            for ((owner, n), bs) in &found {
                self.out
                    .bindings
                    .entry((c.name.clone(), owner.clone()))
                    .or_default()
                    .insert(n.clone(), bs.keys().cloned().collect());
                if bs.len() > 1 {
                    let places: Vec<String> = bs.values().flatten().cloned().collect();
                    self.refuse_two_bindings(owner, n, &places);
                }
            }
        }
        // A POU no configuration runs: against every global of the name.
        let mut all: HashMap<String, Vec<GlobalDecl<'a>>> = HashMap::new();
        let mut programs: Vec<String> =
            self.pous.iter().filter(|(_, p)| p.kind == PouKind::Program).map(|(k, _)| k.clone()).collect();
        programs.sort();
        for k in programs {
            for (n, g) in self.program_globals(&k) {
                all.entry(n).or_default().push(g);
            }
        }
        for (k, v) in top.iter().chain(
            configs.iter().flat_map(|c| c.globals.iter().chain(c.resources.iter().flat_map(|r| r.globals.iter()))),
        ) {
            all.entry(k.clone()).or_default().push(*v);
        }
        let mut keys: Vec<String> = self.pous.keys().filter(|k| !ran.contains(*k)).cloned().collect();
        keys.sort();
        for key in keys {
            let empty = HashMap::new();
            self.check_pou_externals(&key, &all, &empty, "", &mut seen);
        }
        self.configs = configs;
    }

    /// The VAR_GLOBALs the PROGRAM `key` declares itself, by upper-cased
    /// name.
    fn program_globals(&self, key: &str) -> HashMap<String, GlobalDecl<'a>> {
        let mut out = HashMap::new();
        let Some(pou) = self.pous.get(key).copied().filter(|p| p.kind == PouKind::Program) else { return out };
        for b in pou.var_blocks.iter().filter(|b| b.kind == VarKind::Global) {
            for d in &b.decls {
                for n in &d.names {
                    out.entry(upper(&n.text)).or_insert((d, b.constant));
                }
            }
        }
        out
    }

    /// E0012: globals of one name in different scopes - two
    /// configurations', two resources' - of which one is CONSTANT are all
    /// CONSTANT, of one integer value. A constant is worked out once,
    /// for a bound or an initial value of a type or a POU, which is one
    /// whichever scope runs it (docs/dependencies.md).
    fn check_one_constant(&mut self, configs: &[ConfigScope<'a>], top: &HashMap<String, GlobalDecl<'a>>) {
        let mut all: std::collections::BTreeMap<String, Vec<(GlobalDecl<'a>, String)>> =
            std::collections::BTreeMap::new();
        for (k, g) in top {
            all.entry(k.clone()).or_default().push((*g, "the top level".to_string()));
        }
        for c in configs {
            for (k, g) in &c.globals {
                all.entry(k.clone()).or_default().push((*g, format!("CONFIGURATION {}", c.name)));
            }
            for r in &c.resources {
                let place = match &r.name {
                    Some(n) => format!("resource {n} of CONFIGURATION {}", c.name),
                    None => format!("CONFIGURATION {}", c.name),
                };
                for (k, g) in &r.globals {
                    all.entry(k.clone()).or_default().push((*g, place.clone()));
                }
            }
        }
        let mut programs: Vec<String> =
            self.pous.iter().filter(|(_, p)| p.kind == PouKind::Program).map(|(k, _)| k.clone()).collect();
        programs.sort();
        for p in programs {
            for (k, g) in self.program_globals(&p) {
                all.entry(k).or_default().push((g, format!("PROGRAM {p}")));
            }
        }
        for (k, mut found) in all {
            if found.len() < 2 || !found.iter().any(|((_, c), _)| *c) {
                continue;
            }
            let span = |d: &VarDecl| d.names.iter().find(|n| upper(&n.text) == k).map_or(d.ty.span(), |n| n.span);
            found.sort_by_key(|((d, _), _)| (span(d).file.0, span(d).start));
            let ((first, first_const), first_place) = found[0].clone();
            let value = |c: &mut Self, d: &VarDecl| match d.init.as_ref() {
                Some(Init::Expr(e)) => c.const_int(e),
                _ => None,
            };
            let v0 = value(self, first);
            for ((d, constant), place) in &found[1..] {
                let name = d.names.iter().find(|n| upper(&n.text) == k).map_or(k.as_str(), |n| n.text.as_str());
                if *constant != first_const {
                    self.error(
                        Code::Duplicate,
                        span(d),
                        format!(
                            "global variable '{name}' is CONSTANT in one of {first_place} and {place}, and not in the \
                             other: a constant is worked out once, so globals of one name are all CONSTANT or none is"
                        ),
                    );
                    continue;
                }
                let v = value(self, d);
                if v0.is_none() || v != v0 {
                    self.error(
                        Code::Duplicate,
                        span(d),
                        format!(
                            "CONSTANT '{name}' of {place} is not the integer value it has in {first_place}: a constant is \
                             worked out once, so the CONSTANT globals of one name hold one integer value (name them apart)"
                        ),
                    );
                }
            }
        }
    }

    /// The name `n` reaches two globals or more where the FUNCTION
    /// `owner` runs (`places`): it has no instance to hold which (E0017).
    fn refuse_two_bindings(&mut self, owner: &str, n: &str, places: &[String]) {
        let Some(pou) = self.pous.get(owner).copied().filter(|p| p.kind == PouKind::Function) else { return };
        let own = pou
            .var_blocks
            .iter()
            .filter(|b| b.kind == VarKind::External)
            .find_map(|b| b.decls.iter().find_map(|d| d.names.iter().find(|x| upper(&x.text) == n)));
        let at = own.map_or(pou.name.span, |x| x.span);
        // As it is written, where this POU writes it.
        let n = own.map_or(n, |x| x.text.as_str());
        let shown = places.join(" and in ");
        self.error(
            Code::ExternalWithoutGlobal,
            at,
            format!(
                "'{n}' is a different global in {shown}, which run FUNCTION {}: a FUNCTION has no instance to hold \
                 which, so the globals it reaches are one wherever it runs (name them apart, or pass the value in)",
                crate::namespaces::display(owner)
            ),
        );
    }

    /// The external names the code of the POU or method `key` reaches as
    /// it runs, through itself: its VAR_EXTERNALs (and the implicit ones
    /// of the implicit-externals extension), and every name the code of
    /// an instance declared in it reaches - its type's, its bases', their
    /// methods', through the instances in those - as an instance it
    /// creates while running takes them from it.
    fn needs(&mut self, key: &str, depth: usize) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let Some(pou) = self.pous.get(key).copied() else { return out };
        if depth > 32 {
            return out;
        }
        for b in &pou.var_blocks {
            for d in &b.decls {
                if b.kind == VarKind::External {
                    out.extend(d.names.iter().map(|n| upper(&n.text)));
                    continue;
                }
                if b.kind == VarKind::InOut {
                    continue;
                }
                // A PROGRAM's own global: each instance of it has its.
                if b.kind == VarKind::Global && pou.kind == PouKind::Program {
                    out.extend(d.names.iter().map(|n| upper(&n.text)));
                }
                let t = self.resolve_spec(&d.ty, false);
                for inst in self.instance_types(&t, 0) {
                    out.extend(self.instance_needs(&inst, depth + 1));
                }
            }
        }
        out.extend(self.out.implicit_externals(key).iter().map(|(k, _)| k.clone()));
        out.sort();
        out.dedup();
        out
    }

    /// Every external name the code of an instance of the FUNCTION_BLOCK
    /// or CLASS `key` reaches: its own, its bases', their methods'.
    fn instance_needs(&mut self, key: &str, depth: usize) -> Vec<String> {
        let mut out = Vec::new();
        let types: Vec<String> = std::iter::once(key.to_string()).chain(self.ancestors(key)).collect();
        for t in types {
            out.extend(self.needs(&t, depth));
            let methods: Vec<String> = self
                .pous
                .get(&t)
                .map(|p| p.methods.iter().map(|m| crate::method_key(&t, &m.name.text)).collect())
                .unwrap_or_default();
            for m in methods {
                out.extend(self.needs(&m, depth));
            }
        }
        out
    }

    /// The VAR_EXTERNALs of the POU or method `key` against `scope`, or,
    /// where `scope` has not the name, any of `any`'s of the name.
    fn check_pou_externals(
        &mut self,
        key: &str,
        any: &HashMap<String, Vec<GlobalDecl<'a>>>,
        scope: &HashMap<String, GlobalDecl<'a>>,
        place: &str,
        seen: &mut std::collections::HashSet<(Span, String)>,
    ) {
        let Some(pou) = self.pous.get(key).copied() else { return };
        for b in pou.var_blocks.iter().filter(|b| b.kind == VarKind::External) {
            for d in &b.decls {
                let ty = self.resolve_spec(&d.ty, false);
                for n in &d.names {
                    let k = upper(&n.text);
                    let found: Vec<GlobalDecl<'a>> = match scope.get(&k) {
                        Some(g) => vec![*g],
                        None => any.get(&k).cloned().unwrap_or_default(),
                    };
                    let mut report = |c: &mut Self, code: Code, at: Span, message: String| {
                        if seen.insert((at, message.clone())) {
                            c.error(code, at, message);
                        }
                    };
                    let where_ = if place.is_empty() { String::new() } else { format!(" {place}") };
                    if found.is_empty() {
                        report(
                            self,
                            Code::ExternalWithoutGlobal,
                            n.span,
                            format!("there is no global variable '{}'{where_}", n.text),
                        );
                        continue;
                    }
                    let typed: Vec<(Ty, bool)> =
                        found.iter().map(|(g, c)| (self.resolve_spec(&g.ty, false), *c)).collect();
                    let matching = typed.iter().find(|(gt, _)| gt.is_unknown() || ty.is_unknown() || *gt == ty);
                    match matching {
                        None => {
                            let gt = &typed[0].0;
                            report(
                                self,
                                Code::ExternalWithoutGlobal,
                                d.ty.span(),
                                format!(
                                    "global '{}' is {gt}{where_}, so its VAR_EXTERNAL must be {gt}, not {ty}",
                                    n.text
                                ),
                            );
                        }
                        Some((_, true)) if !b.constant => report(
                            self,
                            Code::ExternalWithoutGlobal,
                            n.span,
                            format!("global '{}' is CONSTANT{where_}: declare it VAR_EXTERNAL CONSTANT", n.text),
                        ),
                        Some(_) => {}
                    }
                }
            }
        }
    }

    /// The POUs and methods whose code a program instance of each of
    /// `programs` brings in, to run with the globals seen there: the
    /// programs, the types of the instances declared in any of them and
    /// their bases, and the FUNCTIONs called there. Not what a call of an
    /// instance may run: an instance is declared somewhere, and reaches
    /// the globals seen there, wherever it is called from - through a
    /// reference or an in-out, from another resource.
    fn reached(&mut self, programs: &[String]) -> Vec<String> {
        let mut edges: HashMap<String, Vec<String>> = HashMap::new();
        for (from, to, _) in self.calls.clone() {
            if let CallTo::Exactly(k) = &to
                && self.pous.get(k).is_some_and(|p| p.kind == PouKind::Function)
            {
                edges.entry(from).or_default().push(k.clone());
            }
        }
        let mut out: Vec<String> = Vec::new();
        let mut todo: Vec<String> = programs.to_vec();
        while let Some(k) = todo.pop() {
            if out.contains(&k) || !self.pous.contains_key(&k) {
                continue;
            }
            out.push(k.clone());
            let Some(pou) = self.pous.get(&k).copied() else { continue };
            for b in pou.var_blocks.iter().filter(|b| !matches!(b.kind, VarKind::External | VarKind::InOut)) {
                for d in &b.decls {
                    let t = self.resolve_spec(&d.ty, false);
                    todo.extend(self.instance_types(&t, 0));
                }
            }
            todo.extend(self.ancestors(&k));
            for m in &pou.methods {
                todo.push(crate::method_key(&k, &m.name.text));
            }
            todo.extend(edges.get(&k).cloned().unwrap_or_default());
        }
        out
    }

    /// The FUNCTION_BLOCK and CLASS types a value of `t` holds instances
    /// of: itself, an array's elements, a structure's fields.
    fn instance_types(&mut self, t: &Ty, depth: usize) -> Vec<String> {
        if depth > 32 {
            return Vec::new();
        }
        match t {
            Ty::Fb(k) if self.pous.contains_key(&upper(k)) => vec![upper(k)],
            Ty::Array { elem, .. } => self.instance_types(elem, depth + 1),
            Ty::Struct(k) => {
                let fields: Vec<&'a VarDecl> = match self.types.get(k).map(|t| &t.def) {
                    Some(TypeDef::Struct { fields, .. }) => fields.iter().collect(),
                    _ => Vec::new(),
                };
                let mut out = Vec::new();
                for f in fields {
                    let ft = self.resolve_spec(&f.ty, false);
                    out.extend(self.instance_types(&ft, depth + 1));
                }
                out
            }
            _ => Vec::new(),
        }
    }

    /// The FUNCTIONs a global's initial value calls, worked out as it is
    /// set up (initial-expressions): they run there, and reach the
    /// globals seen there.
    fn init_calls(&self, d: &VarDecl) -> Vec<String> {
        let mut out = Vec::new();
        let Some(init) = d.init.as_ref().filter(|_| self.options.has(Extension::InitialExpressions)) else {
            return out;
        };
        let mut leaves = Vec::new();
        init_leaves(init, &mut leaves);
        let mut ids = Vec::new();
        for e in leaves.into_iter().filter(|e| self.out.init_exprs.contains(&e.span)) {
            callees(e, &mut ids);
        }
        for id in ids {
            let k = upper(&id.text);
            if self.pous.get(&k).is_some_and(|p| p.kind == PouKind::Function) {
                out.push(k);
            }
        }
        out
    }

    fn record_call(&mut self, to: CallTo, at: Span) {
        if let Some(from) = &self.call_from {
            self.calls.push((from.clone(), to, at));
        } else if !self.pou_key.is_empty() {
            self.calls.push((self.pou_key.clone(), to, at));
        }
    }

    /// What a call may run: the keys of the POUs and methods. `implements`
    /// is each FUNCTION_BLOCK's and CLASS's interfaces
    /// (`Types::implemented`), worked out once for all the calls.
    fn call_targets(&self, to: &CallTo, implements: &HashMap<&String, Vec<String>>) -> Vec<String> {
        let blocks = || implements.keys().copied();
        let mut out: Vec<String> = match to {
            CallTo::Exactly(k) => vec![k.clone()],
            CallTo::Body(t) => blocks()
                .filter(|d| self.derives(d, t) && self.pous.get(*d).is_some_and(|p| p.kind == PouKind::FunctionBlock))
                .cloned()
                .collect(),
            CallTo::Method(owner, m) => blocks()
                .filter(|d| self.derives(d, owner))
                .filter_map(|d| self.find_method(d, m).map(|(def, _)| crate::method_key(&def, m)))
                .collect(),
            CallTo::Itf(i, m) => blocks()
                .filter(|d| implements[d].contains(i))
                .filter_map(|d| self.find_method(d, m).map(|(def, _)| crate::method_key(&def, m)))
                .collect(),
        };
        out.sort();
        out.dedup();
        out
    }

    /// E0016: a POU or method that can call itself, directly or through
    /// others (Ed.3 6.6.1: "The recursive call of POUs and methods is
    /// Implementer specific"). iecf refuses it, as PLCnext does, and as
    /// CODESYS does a FUNCTION's: its stack would be unbounded, and C's
    /// overflow is no fault the program could report. A call that may run
    /// an override or another implementation counts as calling each.
    /// recursion: allowed, each POU, method and action that can reach
    /// itself kept (`Types::recursive`), for the generator to count each
    /// call of it against a depth limit (docs/extensions.md).
    fn check_recursion(&mut self) {
        let mut edges: HashMap<String, Vec<(String, Span)>> = HashMap::new();
        let implements: HashMap<&String, Vec<String>> = self
            .pous
            .iter()
            .filter(|(_, p)| matches!(p.kind, PouKind::FunctionBlock | PouKind::Class))
            .map(|(k, _)| (k, self.out.implemented(k)))
            .collect();
        let mut targets: HashMap<&CallTo, Vec<String>> = HashMap::new();
        let calls = std::mem::take(&mut self.calls);
        for (from, to, at) in &calls {
            let ts = targets.entry(to).or_insert_with(|| self.call_targets(to, &implements));
            for t in ts.iter() {
                edges.entry(from.clone()).or_default().push((t.clone(), *at));
            }
        }
        drop(targets);
        drop(implements);
        self.calls = calls;
        if self.options.has(Extension::Recursion) {
            // Each node that reaches itself: one of a cycle - in a strongly
            // connected component of two or more, or calling itself.
            for n in recursive_nodes(&edges) {
                self.out.recursive.insert(n.clone());
            }
            return;
        }
        let mut nodes: Vec<String> = edges.keys().cloned().collect();
        nodes.sort();
        let mut done: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut seen_cycles: std::collections::HashSet<Vec<String>> = std::collections::HashSet::new();
        for start in nodes {
            if done.contains(&start) {
                continue;
            }
            // Depth first, the path kept: an edge back into it closes a cycle.
            let mut path: Vec<String> = vec![start.clone()];
            let mut next: Vec<usize> = vec![0];
            while let Some(top) = path.last().cloned() {
                let i = *next.last().unwrap_or(&0);
                let out = edges.get(&top).cloned().unwrap_or_default();
                if i >= out.len() {
                    done.insert(top);
                    path.pop();
                    next.pop();
                    continue;
                }
                if let Some(n) = next.last_mut() {
                    *n += 1;
                }
                let (to, at) = &out[i];
                if let Some(pos) = path.iter().position(|p| p == to) {
                    let mut cycle: Vec<String> = path[pos..].to_vec();
                    let mut key = cycle.clone();
                    key.sort();
                    if seen_cycles.insert(key) {
                        cycle.push(to.clone());
                        let shown: Vec<String> = cycle.iter().map(|k| crate::namespaces::display(k)).collect();
                        self.error(
                            Code::BadCall,
                            *at,
                            format!(
                                "a recursive call, {}: Ed.3 6.6.1 leaves recursion to the implementer, and iecf does not allow it - a stack without a bound; --extension recursion counts each call against a depth limit",
                                shown.join(" -> ")
                            ),
                        );
                    }
                } else if !done.contains(to) {
                    path.push(to.clone());
                    next.push(0);
                }
            }
        }
    }

    /// E0011: a FUNCTION_BLOCK or CLASS whose instance holds one of
    /// itself - in a variable, an input or output, a structure's field or
    /// an array, or through its base - has no end, as a structure defined
    /// in terms of itself has none. An in-out, a reference, an interface
    /// and a VAR_TEMP hold no instance.
    fn check_blocks_contain_themselves(&mut self) {
        let blocks: Vec<(String, &'a Pou)> = self
            .pous
            .iter()
            .filter(|(_, p)| matches!(p.kind, PouKind::FunctionBlock | PouKind::Class))
            .map(|(k, p)| (k.clone(), *p))
            .collect();
        for (key, pou) in &blocks {
            let mut seen = vec![key.clone()];
            let mut todo = vec![key.clone()];
            let mut found = false;
            while let Some(k) = todo.pop() {
                for held in self.held_blocks(&k) {
                    if held == *key {
                        found = true;
                    } else if !seen.contains(&held) {
                        seen.push(held.clone());
                        todo.push(held);
                    }
                }
            }
            if found {
                self.error(
                    Code::UnknownType,
                    pou.name.span,
                    format!(
                        "{} holds an instance of itself, in its variables or theirs: it would have no end (as a type defined in terms of itself)",
                        pou.name.text
                    ),
                );
            }
        }
    }

    /// The blocks an instance of the block `key` holds by value, its
    /// base's included.
    fn held_blocks(&self, key: &str) -> Vec<String> {
        fn of(c: &Checker<'_>, t: &Ty, out: &mut Vec<String>, depth: usize) {
            if depth > 32 {
                return;
            }
            match t {
                Ty::Fb(n) => out.push(upper(n)),
                Ty::Array { elem, .. } => of(c, elem, out, depth + 1),
                Ty::Struct(k) => {
                    if let Some(fields) = c.struct_fields.get(k) {
                        for f in fields.values() {
                            of(c, f, out, depth + 1);
                        }
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        let Some(pou) = self.pous.get(key) else { return out };
        for b in pou.var_blocks.iter().filter(|b| matches!(b.kind, VarKind::Var | VarKind::Input | VarKind::Output)) {
            for d in &b.decls {
                if let Some(t) = self.out.decls.get(&d.span) {
                    of(self, t, &mut out, 0);
                }
            }
        }
        if let Some(base) = self.out.base(key) {
            out.push(base.to_string());
        }
        out
    }

    /// VAR_CONFIG outside a CONFIGURATION, with the var-config-list
    /// extension (docs/extensions.md): as CODESYS, each PROGRAM is its
    /// own one instance, and its `*` addresses are completed here.
    fn check_config_lists(&mut self, lists: &[(&'a [ConfigInit], Span)], configured: bool) {
        if !self.options.has(Extension::VarConfigList) {
            for (_, at) in lists {
                self.error(
                    Code::ConfigOutsideConfiguration,
                    *at,
                    "VAR_CONFIG belongs inside a CONFIGURATION (Ed.3 6.8.2); a list of its own, as CODESYS writes it, needs --extension var-config-list",
                );
            }
            return;
        }
        if configured {
            for (_, at) in lists {
                self.error(
                    Code::ConfigOutsideConfiguration,
                    *at,
                    "this project has a CONFIGURATION: its VAR_CONFIG goes inside it",
                );
            }
            return;
        }
        let mut programs: Vec<&'a Pou> = self.pous.values().copied().filter(|p| p.kind == PouKind::Program).collect();
        programs.sort_by_key(|p| (p.name.span.file, p.name.span.start));
        let instances: Vec<ProgInstance> = programs
            .iter()
            .map(|p| ProgInstance {
                prefix: vec![p.name.text.clone()],
                program: upper(&p.name.text),
                span: p.name.span,
            })
            .collect();
        let entries: Vec<&ConfigInit> = lists.iter().flat_map(|(e, _)| e.iter()).collect();
        self.locals.clear();
        let globals: Vec<(String, &'a VarDecl, bool)> =
            self.globals.iter().map(|(k, (d, c))| (k.clone(), *d, *c)).collect();
        for (key, d, constant) in globals {
            let ty = self.resolve_spec(&d.ty, false);
            self.locals.insert(key, Var::of(ty, constant));
        }
        self.check_config_inits(&entries, &instances, &["PROGRAM"]);
    }

    // ---- types ----------------------------------------------------

    /// The type a declaration names. `report` false resolves silently:
    /// the declaration's own check reports its mistakes once.
    fn resolve_spec(&mut self, spec: &TypeSpec, report: bool) -> Ty {
        let star_ok = std::mem::replace(&mut self.star_ok, false);
        match spec {
            TypeSpec::Named(id) => {
                if id.text.is_empty() {
                    return Ty::Unknown;
                }
                if let Some(e) = Elem::from_name(&id.text) {
                    return Ty::Elem(e);
                }
                let key = upper(&id.text);
                if self.types.contains_key(&key) {
                    return self.named_type(&key);
                }
                if let Some(p) = self.pous.get(&key) {
                    if matches!(p.kind, PouKind::FunctionBlock | PouKind::Class) {
                        return Ty::Fb(key);
                    }
                    if p.kind == PouKind::Interface {
                        return Ty::Itf(key);
                    }
                    if report {
                        self.error(Code::UnknownType, id.span, format!("'{}' is a {:?}, not a type", id.text, p.kind));
                    }
                    return Ty::Unknown;
                }
                if std_fb(&key).is_some() {
                    return Ty::Fb(key);
                }
                if report {
                    self.error(
                        Code::UnknownType,
                        id.span,
                        format!(
                            "there is no type '{}'{}",
                            id.text,
                            if id.text.eq_ignore_ascii_case("ANY") {
                                " (ANY is the standard functions' generic type; an input of any type, as CODESYS \
                                 passes one, is --extension any-input)"
                                    .to_string()
                            } else if id.text.eq_ignore_ascii_case("BIT") {
                                if self.options.has(Extension::Bit) {
                                    " (BIT is only a structure's member or a function block's variable; in a structure \
                                     beside a member of a named type its place is not worked out yet: see bit in \
                                     docs/extensions.md)"
                                } else {
                                    " (BIT, a structure's member one bit wide, is CODESYS's and TwinCAT's: \
                                     --extension bit)"
                                }
                                .to_string()
                            } else {
                                self.library_hint(&id.text)
                            }
                        ),
                    );
                }
                Ty::Unknown
            }
            TypeSpec::String { name, len, parens, span } => {
                if *parens && report && !self.options.has(Extension::StringParentheses) {
                    self.error(
                        Code::UnexpectedToken,
                        *span,
                        format!(
                            "a length is written in brackets, {}[n] (Ed.3 Annex A, String_Type_Name); parentheses are \
                             CODESYS's and TwinCAT's: --extension string-parentheses",
                            name.text.to_ascii_uppercase()
                        ),
                    );
                }
                if name.is("USTRING") {
                    if report {
                        self.error(Code::NotYetSupported, name.span, "USTRING (Ed.4) is not compiled by iecf yet");
                    }
                    return Ty::Unknown;
                }
                let len = match len {
                    Some(e) => match self.const_bound(e, report, "a STRING's length") {
                        // Implementer specific (Ed.3 6.4.4.4.1); iecf's
                        // most is 65535 (docs/dependencies.md).
                        Some(v) if !(1..=65535).contains(&v) => {
                            if report {
                                self.error(
                                    Code::LiteralRange,
                                    e.span,
                                    format!("a STRING's length is 1 to 65535 in iecf, not {v}"),
                                );
                            }
                            return Ty::Unknown;
                        }
                        Some(v) => u64::try_from(v).ok(),
                        None => return Ty::Unknown,
                    },
                    None => None,
                };
                Ty::Str { wide: name.is("WSTRING"), len }
            }
            TypeSpec::Array { dims, elem, span } => {
                // Ed.3 Annex A, Array_Spec: 'OF' Data_Type_Access, a named
                // type; an enumeration is declared in a TYPE first.
                if report && let TypeSpec::Enum { span: es, .. } = elem.as_ref() {
                    self.error(
                        Code::UnexpectedToken,
                        *es,
                        "an array's elements are of a named type (Ed.3 Annex A, Array_Spec): declare the enumeration \
                         in a TYPE and name it",
                    );
                    return Ty::Unknown;
                }
                let star = dims.iter().any(Option::is_none);
                if report && star && !star_ok {
                    self.error(
                        Code::VariableLengthArray,
                        *span,
                        "ARRAY[*] is for a FUNCTION's or method's input, output or in-out, or a FUNCTION_BLOCK's in-out (Ed.3 6.5.3)",
                    );
                }
                if report && star && dims.iter().any(Option::is_some) {
                    self.error(
                        Code::VariableLengthArray,
                        *span,
                        "a variable-length array has `*` for every dimension (Ed.3 Table 15): ARRAY[*, *]",
                    );
                }
                let mut bounds = Vec::new();
                let mut known = true;
                for d in dims {
                    let Some((lo, hi)) = d else {
                        bounds.push(None);
                        continue;
                    };
                    let (lo_v, hi_v) = (
                        self.const_bound(lo, report, "an array bound"),
                        self.const_bound(hi, report, "an array bound"),
                    );
                    let (Some(a), Some(b)) = (lo_v, hi_v) else {
                        known = false;
                        continue;
                    };
                    let dint = i128::from(i32::MIN)..=i128::from(i32::MAX);
                    if !dint.contains(&a) || !dint.contains(&b) {
                        if report {
                            self.error(
                                Code::OperandTypes,
                                if dint.contains(&a) { hi.span } else { lo.span },
                                "an array bound is within DINT, as in CODESYS (LOWER_BOUND and UPPER_BOUND give DINT)",
                            );
                        }
                        known = false;
                    } else if a > b {
                        if report {
                            self.error(
                                Code::OperandTypes,
                                lo.span,
                                format!("this array's lower bound {a} is above its upper bound {b}"),
                            );
                        }
                        known = false;
                    }
                    bounds.push(Some((a, b)));
                }
                let elem_spec = elem;
                let elem = self.resolve_spec(elem, report);
                if report && matches!(elem, Ty::Reference(_)) {
                    self.error(
                        Code::ReferenceNotKept,
                        elem_spec.span(),
                        "an array cannot hold REFERENCE TO (CODESYS, TwinCAT): use REF_TO",
                    );
                }
                if !known {
                    return Ty::Unknown;
                }
                let array = Ty::Array { elem: Box::new(elem), dims: bounds };
                // A VARIABLE IS AT MOST 2 GiB. Each bound is within DINT,
                // and nothing held their product: ARRAY[0..65535, 0..65535]
                // OF BYTE was written as a loop to 4294967296 over a 32-bit
                // counter, which never ends, and its size in the symbol
                // table, a uint32_t, as 0. By the least the array can be -
                // a structure or a block counted as one byte - so an array
                // that is refused is too large whatever it holds.
                let least = least_bytes(&array);
                if report && least > i32::MAX as u128 {
                    self.error(
                        Code::OperandTypes,
                        spec.span(),
                        format!(
                            "this array is {} or more: a variable is at most 2 GiB in iecf",
                            if least >= 1 << 30 { format!("{} GiB", least >> 30) } else { format!("{least} bytes") }
                        ),
                    );
                }
                array
            }
            // A structure may reference its own type: a reference does not
            // contain what it references.
            TypeSpec::Ref { target, implicit, span } => {
                let to = match &**target {
                    TypeSpec::Named(id)
                        if self.resolving.contains(&upper(&id.text))
                            && matches!(
                                self.types.get(&upper(&id.text)).map(|t| &t.def),
                                Some(TypeDef::Struct { .. })
                            ) =>
                    {
                        Ty::Struct(upper(&id.text))
                    }
                    t => self.resolve_spec(t, report),
                };
                if report && *implicit && !self.options.has(Extension::ReferenceTo) {
                    self.error(
                        Code::UnknownType,
                        *span,
                        "REFERENCE TO is CODESYS's, not IEC 61131-3: write REF_TO, or --extension reference-to",
                    );
                }
                // A reference's base is not a REFERENCE TO (CODESYS, TwinCAT).
                if report && matches!(to, Ty::Reference(_)) {
                    self.error(Code::ReferenceNotKept, *span, "a reference cannot reference a REFERENCE TO");
                }
                if report && *implicit && matches!(to, Ty::Ref(_)) {
                    self.error(Code::ReferenceNotKept, *span, "a REFERENCE TO cannot reference a reference");
                }
                if *implicit { Ty::Reference(Box::new(to)) } else { Ty::Ref(Box::new(to)) }
            }
            // A structure may point to its own type, as it may reference it.
            TypeSpec::Pointer { target, span } => {
                let to = match &**target {
                    TypeSpec::Named(id)
                        if self.resolving.contains(&upper(&id.text))
                            && matches!(
                                self.types.get(&upper(&id.text)).map(|t| &t.def),
                                Some(TypeDef::Struct { .. })
                            ) =>
                    {
                        Ty::Struct(upper(&id.text))
                    }
                    t => self.resolve_spec(t, report),
                };
                self.pointer_type(to, *span, report)
            }
            TypeSpec::Subrange { base, low, high, .. } => match Elem::from_name(&base.text) {
                Some(e) if e.is_int() => {
                    let lo = self.const_bound(low, report, "a subrange's limit");
                    let hi = self.const_bound(high, report, "a subrange's limit");
                    if lo.is_none() || hi.is_none() {
                        return Ty::Unknown;
                    }
                    Ty::Elem(e)
                }
                _ => {
                    if report {
                        self.error(
                            Code::UnknownType,
                            base.span,
                            format!("a subrange is of an integer type, not '{}'", base.text),
                        );
                    }
                    Ty::Unknown
                }
            },
            TypeSpec::Enum { values, base, span, base_after } => {
                if report {
                    self.check_base_after(base.as_ref(), *base_after);
                }
                // An enum declared in place: its values are known in this
                // POU under a name made of them. One with named values
                // (Ed.3 6.4.4.3) is its declaration's own: another with
                // the same names may give them other numbers.
                let name = crate::inplace_enum_name(base.as_ref(), values, *span);
                // The name is as long as the declaration: one copy of it,
                // shared by every value.
                let key: std::rc::Rc<str> = upper(&name).into();
                if !self.inplace.contains_key(&*key) {
                    self.inplace.insert(key.to_string(), std::rc::Rc::new((base.clone(), values.clone())));
                }
                if report {
                    self.check_enum(&key, values, base.as_ref());
                }
                // Once, however often the declaration is resolved.
                for v in values {
                    let of = self.enum_values.entry(upper(&v.name.text)).or_default();
                    if !of.iter().any(|k| **k == *key) {
                        of.push(key.clone());
                    }
                }
                Ty::Enum(key.to_string())
            }
        }
    }

    fn named_type(&mut self, key: &str) -> Ty {
        if let Some(t) = self.type_cache.get(key) {
            return t.clone();
        }
        let Some(decl) = self.types.get(key).copied() else { return Ty::Unknown };
        if self.resolving.iter().any(|k| k == key) {
            self.error(
                Code::UnknownType,
                decl.name.span,
                format!("type '{}' is defined in terms of itself", decl.name.text),
            );
            self.type_cache.insert(key.to_string(), Ty::Unknown);
            return Ty::Unknown;
        }
        self.resolving.push(key.to_string());
        let ty = match &decl.def {
            TypeDef::Struct { fields, .. } => {
                let mut map = HashMap::new();
                for f in fields {
                    let t = self.resolve_spec(&f.ty, false);
                    for n in &f.names {
                        map.insert(upper(&n.text), t.clone());
                    }
                }
                self.struct_fields.insert(key.to_string(), map);
                Ty::Struct(key.to_string())
            }
            TypeDef::Spec(TypeSpec::Enum { .. }) => Ty::Enum(key.to_string()),
            TypeDef::Spec(spec) => self.resolve_spec(spec, false),
        };
        self.resolving.pop();
        self.type_cache.insert(key.to_string(), ty.clone());
        ty
    }

    fn check_type_decl(&mut self, d: &TypeDecl) {
        let key = upper(&d.name.text);
        // type-access: TYPE INTERNAL or PUBLIC (namespaces.rs keeps an
        // INTERNAL one in its namespace).
        if let Some((internal, at)) = d.access
            && !self.options.has(Extension::TypeAccess)
        {
            let word = if internal { "INTERNAL" } else { "PUBLIC" };
            self.error(
                Code::UnexpectedToken,
                at,
                format!(
                    "TYPE {word} is CODESYS's and TwinCAT's: Ed.3 gives a type no access specifier, every type \
                     public (6.9.2); or --extension type-access"
                ),
            );
        }
        // struct-extends: a structure extending another (struct_extends.rs
        // gave it its base's fields).
        if let Some(base) = &d.extends {
            if !self.options.has(Extension::StructExtends) {
                self.error(
                    Code::UnexpectedToken,
                    base.span,
                    "a structure extending another, `TYPE X EXTENDS Base : STRUCT`, is CODESYS's and TwinCAT's: \
                     Ed.3 nests one as a field; or --extension struct-extends",
                );
            } else {
                let is_struct =
                    |c: &Self, k: &str| c.types.get(k).is_some_and(|t| matches!(t.def, TypeDef::Struct { .. }));
                let bk = upper(&base.text);
                if !matches!(d.def, TypeDef::Struct { .. }) {
                    self.error(
                        Code::BadLayout,
                        base.span,
                        "EXTENDS stands before a STRUCT: only a structure extends another",
                    );
                } else if bk == key || !is_struct(self, &bk) {
                    self.error(
                        Code::UnknownType,
                        base.span,
                        format!("there is no structure '{}' to extend (not itself)", base.text),
                    );
                }
            }
        }
        if let Some(at) = d.no_semi
            && !self.options.has(Extension::StructSemicolon)
        {
            self.error(
                Code::UnexpectedToken,
                at,
                "expected ';' after the type declaration (Ed.3 Annex A, Data_Type_Decl): END_STRUCT without it is \
                 CODESYS's and TwinCAT's way, --extension struct-semicolon",
            );
        }
        // union: CODESYS's and TwinCAT's UNION, parsed already as a
        // STRUCT OVERLAP whose every member is AT %B0.
        if let Some(at) = d.union_kw
            && !self.options.has(Extension::Union)
        {
            self.error(
                Code::UnexpectedToken,
                at,
                "UNION is CODESYS's and TwinCAT's: Ed.3 has no union, only a STRUCT OVERLAP with relative \
                 locations, each component AT its byte (6.4.4.7); or --extension union",
            );
        }
        // struct-blocks: CODESYS's `TYPE ABSTRACT X : STRUCT`, which has
        // no effect: TcOpen declares an instance of its own.
        if let Some(at) = d.abstract_kw {
            if !self.options.has(Extension::StructBlocks) {
                self.error(
                    Code::UnexpectedToken,
                    at,
                    "ABSTRACT on a type is CODESYS's and TwinCAT's: Ed.3 has abstract blocks and methods, not \
                     types (6.6.5.8); or --extension struct-blocks",
                );
            } else if !matches!(d.def, TypeDef::Struct { .. }) {
                self.error(Code::BadLayout, at, "ABSTRACT stands before a structure's name, `ABSTRACT X : STRUCT`");
            }
        }
        if let TypeDef::Struct { fields, .. } = &d.def {
            self.check_member_blocks(fields);
        }
        let union_ = d.union_kw.is_some() && self.options.has(Extension::Union);
        match &d.def {
            TypeDef::Struct { overlap, fields, span } => {
                self.check_layout(*overlap, union_, fields, *span);
                // struct-blocks: its instance members, which its members'
                // initial values may give an interface.
                self.siblings.clear();
                if self.options.has(Extension::StructBlocks) {
                    for f in fields {
                        let t = self.resolve_spec(&f.ty, false);
                        if let Ty::Fb(_) = t {
                            for n in &f.names {
                                self.siblings.insert(upper(&n.text), t.clone());
                            }
                        }
                    }
                }
                let mut seen: HashMap<String, Span> = HashMap::new();
                for f in fields {
                    let t = self.resolve_spec(&f.ty, true);
                    for n in &f.names {
                        if seen.insert(upper(&n.text), n.span).is_some() {
                            self.error(Code::Duplicate, n.span, format!("field '{}' is declared twice", n.text));
                        }
                    }
                    if let Some(init) = &f.init {
                        self.check_init(init, &t);
                    }
                }
                self.siblings.clear();
            }
            TypeDef::Spec(TypeSpec::Enum { values, base, base_after, .. }) => {
                self.check_base_after(base.as_ref(), *base_after);
                self.check_enum(&key, values, base.as_ref())
            }
            TypeDef::Spec(spec) => {
                self.resolve_spec(spec, true);
            }
        }
        if let Some(init) = &d.init {
            let t = if self.types.contains_key(&key) { self.named_type(&key) } else { Ty::Unknown };
            self.check_init(init, &t);
        }
    }

    /// A structure's components at relative locations (Ed.3 6.4.4.7):
    /// every one placed, or none; each where its type can lie, a BOOL
    /// alone at a bit; none sharing a bit with another unless the
    /// structure is OVERLAP, whose components have no initial value of
    /// their own (6.4.4.7.2). A field at a full address would put every
    /// variable of the type there.
    fn check_layout(&mut self, overlap: bool, union_: bool, fields: &[VarDecl], span: Span) {
        for f in fields {
            if let Some(l) = f.location.as_ref().filter(|l| !l.is_relative() && !l.is_partly()) {
                self.error(
                    Code::BadLocation,
                    l.span,
                    format!(
                        "a field of a structure type has no address of its own: every variable of the type would be at {}. \
                         Its place in the structure is a relative location, as %B2 or %X3.0 (Ed.3 6.4.4.7); \
                         %I*, %Q* or %M* leaves its address to VAR_CONFIG (Ed.3 6.4.4.8)",
                        l.text
                    ),
                );
            }
        }
        let placed = |f: &VarDecl| f.location.as_ref().is_some_and(|l| l.is_relative());
        if !fields.iter().any(placed) {
            if overlap {
                self.error(
                    Code::BadLayout,
                    span,
                    "STRUCT OVERLAP places its components: give each one AT and its byte, as `head AT %B0 : INT;`; \
                     components at the same byte share it (Ed.3 6.4.4.7)",
                );
            }
            return;
        }
        // Each component's bits, from and to, to find two that share one.
        let mut taken: Vec<(u64, u64, String, String)> = Vec::new();
        let mut inited: Vec<Span> = Vec::new();
        for f in fields {
            let name = f.names.first().map(|n| n.text.clone()).unwrap_or_default();
            let Some(l) = f.location.as_ref().filter(|l| l.is_relative()) else {
                if f.location.as_ref().is_none_or(|l| l.is_partly()) {
                    self.error(
                        Code::BadLayout,
                        f.span,
                        format!(
                            "'{name}' has no place in the structure: when one component has a relative location, \
                             each one does (Ed.3 6.4.4.7)"
                        ),
                    );
                }
                continue;
            };
            if overlap && let Some(init) = &f.init {
                if union_ {
                    inited.push(init_span(init));
                } else {
                    self.error(
                        Code::BadLayout,
                        init_span(init),
                        format!(
                            "'{name}' is a component of a STRUCT OVERLAP: it has no initial value of its own, \
                             an overlapped structure is not initialised explicitly (Ed.3 6.4.4.7.2)"
                        ),
                    );
                }
            }
            let ty = self.resolve_spec(&f.ty, false);
            let Some((byte, bit)) = l.relative_place() else {
                self.error(
                    Code::BadLocation,
                    l.span,
                    format!(
                        "{} is not a relative location: %X, a byte and a bit from 0 to 7 (%X3.0), \
                         or %B, %W, %D or %L and a byte (%B2) (Ed.3 6.4.4.7)",
                        l.text
                    ),
                );
                continue;
            };
            let (from, to) = match bit {
                Some(bit) => {
                    if !matches!(ty, Ty::Elem(Elem::Bool) | Ty::Unknown) {
                        self.error(
                            Code::BadLocation,
                            l.span,
                            format!(
                                "{ty} at {}: only a BOOL is at a bit; a wider component starts at a byte, %B{byte}",
                                l.text
                            ),
                        );
                        continue;
                    }
                    let b = u64::from(byte) * 8 + u64::from(bit);
                    (b, b + 1)
                }
                None => {
                    if ty.is_unknown() {
                        continue;
                    }
                    let Some(n) = self.packed_size(&ty, 0) else {
                        let why = match &ty {
                            Ty::Fb(_) => "a function block instance has no address",
                            Ty::Ref(_) | Ty::Reference(_) | Ty::Itf(_) => "a reference is not a value bytes hold",
                            _ => {
                                "a component there is elementary, a string, an enumeration, a subrange, \
                                  or an array or structure of those"
                            }
                        };
                        self.error(
                            Code::BadLocation,
                            l.span,
                            format!("{ty} has no place at {}: {why} (Ed.3 6.4.4.7)", l.text),
                        );
                        continue;
                    };
                    if let (Ty::Elem(e), Some(size @ ('W' | 'D' | 'L'))) = (&ty, l.size())
                        && let Some(bits) = e.bits()
                    {
                        let named = match size {
                            'W' => 16,
                            'D' => 32,
                            _ => 64,
                        };
                        if bits.max(8) != named {
                            self.error(
                                Code::LocationSize,
                                l.span,
                                format!(
                                    "{ty} at {} takes {}: {ty} is {}, {size} names {}; %B{byte} names its byte alone",
                                    l.text,
                                    span_of_bytes(u64::from(byte), n),
                                    bytes(bits.max(8) / 8),
                                    bytes(named / 8)
                                ),
                            );
                        }
                    }
                    let b = u64::from(byte) * 8;
                    (b, b + n * 8)
                }
            };
            if to / 8 > u64::from(u32::MAX) {
                self.error(Code::BadLocation, l.span, format!("{ty} at {} ends past 4 GB", l.text));
                continue;
            }
            for n in &f.names {
                taken.push((from, to, n.text.clone(), l.text.clone()));
            }
        }
        if union_ && inited.len() > 1 {
            self.error(
                Code::BadLayout,
                inited[1],
                "two members of a UNION given an initial value in the type: CODESYS and TwinCAT allow one at \
                 most",
            );
        }
        if overlap {
            return;
        }
        let mut order: Vec<usize> = (0..taken.len()).collect();
        order.sort_by_key(|&i| (taken[i].0, i));
        let mut reach: Option<usize> = None;
        for i in order {
            if let Some(r) = reach
                && taken[r].1 > taken[i].0
            {
                let (a, b) = (&taken[r], &taken[i]);
                let message = format!(
                    "'{}' at {} shares {} with '{}' at {}: the components of a STRUCT each have their own, \
                     unless it is STRUCT OVERLAP (Ed.3 6.4.4.7)",
                    b.2,
                    b.3,
                    if (a.1 - a.0) == 1 || (b.1 - b.0) == 1 { "a bit" } else { "bytes" },
                    a.2,
                    a.3
                );
                let at = fields
                    .iter()
                    .find(|f| f.names.iter().any(|n| n.text == b.2))
                    .and_then(|f| f.location.as_ref())
                    .map_or(span, |l| l.span);
                self.error(Code::BadLayout, at, message);
                return;
            }
            if reach.is_none_or(|r| taken[i].1 > taken[r].1) {
                reach = Some(i);
            }
        }
    }

    /// Whether the structure type `key` places its components (Ed.3
    /// 6.4.4.7), and whether it is OVERLAP.
    pub(crate) fn layout_kind(&self, key: &str) -> Option<bool> {
        match self.types.get(key).map(|t| &t.def) {
            Some(TypeDef::Struct { overlap, fields, .. })
                if fields.iter().any(|f| f.location.as_ref().is_some_and(|l| l.is_relative())) =>
            {
                Some(*overlap)
            }
            _ => None,
        }
    }

    /// Whether `key` is CODESYS's and TwinCAT's UNION (the union
    /// extension): `layout_kind` already sees it as a STRUCT OVERLAP,
    /// every member AT %B0; this says it may be given one member's
    /// initial value, where a plain OVERLAP may be given none.
    fn is_union(&self, key: &str) -> bool {
        self.options.has(Extension::Union) && self.types.get(key).is_some_and(|t| t.union_kw.is_some())
    }

    /// Its size in bytes laid out as in the process image: each part its
    /// type's width, back to back, a BOOL a byte, a STRING(n) n + 1, a
    /// structure with relative locations up to its last byte
    /// (docs/c-output.md §4). `None` for what has no place there.
    fn packed_size(&mut self, ty: &Ty, depth: usize) -> Option<u64> {
        if depth > 32 {
            return None;
        }
        match ty {
            Ty::Elem(e) => e.bits().map(|b| u64::from(b.max(8) / 8)),
            Ty::Str { wide, len } => {
                let n = len.unwrap_or(80) + 1;
                Some(if *wide { n * 2 } else { n })
            }
            Ty::Enum(_) => self.first_part(ty, depth).and_then(Elem::bits).map(|b| u64::from(b.max(8) / 8)),
            Ty::Array { elem, dims } => {
                let mut n = self.packed_size(elem, depth + 1)?;
                for d in dims {
                    let (lo, hi) = (*d)?;
                    n = n.checked_mul(u64::try_from(hi.checked_sub(lo)?.checked_add(1)?).ok()?)?;
                }
                Some(n)
            }
            Ty::Struct(k) => {
                let fields: Vec<&'a VarDecl> = match self.types.get(k).map(|t| &t.def) {
                    Some(TypeDef::Struct { fields, .. }) => fields.iter().collect(),
                    _ => return None,
                };
                let placed = self.layout_kind(k).is_some();
                let mut n = 0u64;
                for f in fields {
                    let t = self.resolve_spec(&f.ty, false);
                    let size = self.packed_size(&t, depth + 1)?;
                    let names = f.names.len() as u64;
                    match &f.location {
                        None if !placed => n = n.checked_add(size.checked_mul(names)?)?,
                        Some(l) if placed && l.is_relative() => {
                            let (byte, bit) = l.relative_place()?;
                            let end = u64::from(byte) + if bit.is_some() { 1 } else { size };
                            n = n.max(end);
                        }
                        // A field at an address of its own, or one with none
                        // among placed ones: already an error.
                        _ => return None,
                    }
                }
                Some(n)
            }
            _ => None,
        }
    }

    /// An enumeration's declaration, a TYPE's or one in place: each value
    /// once, a number given a constant its base type holds.
    fn check_enum(&mut self, key: &str, values: &[EnumValue], base: Option<&Ident>) {
        {
            {
                let mut seen: HashMap<String, Span> = HashMap::new();
                for v in values {
                    if seen.insert(upper(&v.name.text), v.name.span).is_some() {
                        self.error(
                            Code::Duplicate,
                            v.name.span,
                            format!("value '{}' is in this enumeration twice", v.name.text),
                        );
                    }
                    if let Some(e) = &v.value {
                        let t = self.expr(e);
                        if !t.is_unknown() && !t.is_int() {
                            self.error(
                                Code::TypeMismatch,
                                e.span,
                                format!("an enumerated value is an integer, not {t}"),
                            );
                        } else if !t.is_unknown() {
                            self.const_bound(e, true, "a named value");
                        }
                    }
                }
                // Each value is one its base type holds.
                if let Some(base) = self.named_values(key) {
                    for v in values {
                        if let Some(n) = self.named_value(key, &v.name.text) {
                            self.coerce(&Ty::IntLit(Some(n)), &Ty::Elem(base), v.name.span);
                        }
                    }
                } else if let Some(b) = base {
                    self.error(
                        Code::TypeMismatch,
                        b.span,
                        format!("named values are of an integer or bit string type, not '{}'", b.text),
                    );
                } else {
                    self.enum_fits(values);
                }
            }
        }
    }

    // ---- POUs -----------------------------------------------------

    /// The parameters of a function or function block, in declaration
    /// order: inputs, in-outs, outputs.
    fn params(&mut self, key: &str) -> Vec<Param> {
        if let Some(p) = self.params_cache.get(key) {
            return p.clone();
        }
        let params = if let Some(pou) = self.pous.get(key).copied() {
            // A derived block's inherited inputs, outputs and in-outs
            // first, as its structure has them.
            let mut out = match self.bases.get(key).cloned() {
                Some(b) => self.params(&b),
                None => Vec::new(),
            };
            for b in &pou.var_blocks {
                let dir = match b.kind {
                    VarKind::Input => Dir::Input,
                    VarKind::Output => Dir::Output,
                    VarKind::InOut => Dir::InOut,
                    _ => continue,
                };
                for d in &b.decls {
                    let ty = self.resolve_spec(&d.ty, false);
                    for n in &d.names {
                        let constant = b.constant && dir == Dir::InOut;
                        out.push(Param { name: upper(&n.text), dir, ty: ty.clone(), constant });
                    }
                }
            }
            out
        } else if let Some(ps) = std_fb(key) {
            ps.into_iter().map(|p| Param { name: p.name.to_string(), dir: p.dir, ty: p.ty, constant: false }).collect()
        } else {
            Vec::new()
        };
        self.params_cache.insert(key.to_string(), params.clone());
        params
    }

    /// The internal variables of a project FUNCTION_BLOCK, which the
    /// outside may not touch.
    /// The type of `key`'s own variable `member`.
    fn var_type(&mut self, key: &str, member: &str) -> Option<Ty> {
        let d = std::iter::once(key.to_string()).chain(self.ancestors(key)).find_map(|k| {
            let p = self.pous.get(&k).copied()?;
            p.var_blocks.iter().flat_map(|b| &b.decls).find(|d| d.names.iter().any(|n| n.is(member)))
        })?;
        Some(self.resolve_spec(&d.ty, false))
    }

    /// A member of a plain VAR section, its own or a base's: what
    /// internal-reads lets be read from outside (not a VAR_TEMP, which
    /// lives only in its call, nor a VAR_EXTERNAL).
    fn is_plain_var_member(&self, fb: &str, member: &str) -> bool {
        std::iter::once(fb.to_string()).chain(self.ancestors(fb)).any(|k| {
            self.pous.get(&k).is_some_and(|p| {
                p.var_blocks
                    .iter()
                    .any(|b| b.kind == VarKind::Var && b.decls.iter().any(|d| d.names.iter().any(|n| n.is(member))))
            })
        })
    }

    /// Why a PROGRAM is not an instance here (program-instances).
    fn program_hint(&self) -> String {
        if self.options.has(Extension::ProgramInstances) {
            "; program-instances gives none one instance that has a VAR_GLOBAL, a VAR_ACCESS or a partly located \
             variable of its own, or a block the configuration gives a task"
                .into()
        } else {
            "; CODESYS and TwinCAT read and call one by its name, PRG.x and PRG(): --extension program-instances".into()
        }
    }

    /// Whether `fb` is a PROGRAM made a block, its one instance a global
    /// (program-instances, program_inst.rs).
    fn program_block(&self, fb: &str) -> bool {
        self.globals.contains_key(&crate::program_inst::instance(fb))
    }

    fn is_internal_member(&self, fb: &str, member: &str) -> bool {
        std::iter::once(fb.to_string()).chain(self.ancestors(fb)).any(|k| {
            self.pous.get(&k).is_some_and(|p| {
                p.var_blocks.iter().any(|b| {
                    matches!(b.kind, VarKind::Var | VarKind::Temp | VarKind::External)
                        && b.decls.iter().any(|d| d.names.iter().any(|n| n.is(member)))
                })
            })
        })
    }

    fn check_pou(&mut self, pou: &'a Pou) {
        // header-semicolon: `METHOD M : BOOL;`, its own and its methods'.
        if !self.options.has(Extension::HeaderSemicolon) {
            for p in std::iter::once(pou).chain(pou.methods.iter()) {
                if let Some(at) = p.header_semicolon {
                    self.error(
                        Code::UnexpectedToken,
                        at,
                        "a ';' closes no header before the declarations (Ed.3 Annex A): CODESYS's and TwinCAT's \
                         `METHOD M : BOOL;` - leave it out, or --extension header-semicolon",
                    );
                }
            }
        }
        // A METHOD of a PROGRAM is CODESYS's: program-instances makes
        // such a program a block (program_inst.rs); one left a PROGRAM
        // keeps none.
        if pou.kind == PouKind::Program
            && let Some(m) = pou.methods.first()
        {
            let hint = self.program_hint();
            self.error(
                Code::UnexpectedToken,
                m.span,
                format!("a METHOD belongs to a CLASS or a FUNCTION_BLOCK, not a PROGRAM (Ed.3 6.6.4){hint}"),
            );
        }
        // VAR_ACCESS stands in a CONFIGURATION, and in a PROGRAM for its
        // own variables (Ed.3 Table 47, 9).
        if pou.kind == PouKind::Program {
            let key = upper(&pou.name.text);
            self.check_accesses(&pou.accesses, None, Some(&key));
        } else if let Some(a) = pou.accesses.first() {
            self.error(
                Code::UnexpectedToken,
                a.span,
                "VAR_ACCESS stands in a CONFIGURATION, or in a PROGRAM for its own variables (Ed.3 6.8.1, Table 47)",
            );
        }
        if pou.kind == PouKind::Interface {
            self.check_interface(pou);
            return;
        }
        self.locals.clear();
        self.own_vars.clear();
        self.hidden.clear();
        self.this_type = matches!(pou.kind, PouKind::FunctionBlock | PouKind::Class).then(|| upper(&pou.name.text));
        let key = upper(&pou.name.text);
        // A derived type's body sees what it inherits as its own (Ed.3
        // 6.6.5.5.2 rule 2).
        self.inherited.clear();
        if self.this_type.is_some() {
            for (b, d, n) in self.inherited_vars(&key) {
                let k = upper(&n.text);
                let v = self.var_of(b, d, &k);
                self.inherited.insert(k.clone());
                self.locals.insert(k, v);
            }
        }
        self.super_body = None;
        self.check_pou_in(pou, key);
        self.inherited.clear();
        if matches!(pou.kind, PouKind::FunctionBlock | PouKind::Class) {
            self.check_type_specs(pou);
            self.check_methods(pou);
        }
        self.this_type = None;
        self.consts.clear();
    }

    /// A type's variable as its body and methods see it.
    fn var_of(&mut self, b: &VarBlock, d: &VarDecl, key: &str) -> Var {
        let ty = self.resolve_spec(&d.ty, false);
        let mut v = Var::of(ty, b.constant);
        v.input = if b.kind == VarKind::External {
            self.globals.get(key).is_some_and(|(g, _)| at_input(g))
        } else {
            at_input(d)
        };
        v
    }

    /// The POU's declarations and bodies, `self.locals` holding what it
    /// sees before its own declarations (a method: its type's variables).
    /// A method is checked as a FUNCTION is: its variables temporary
    /// (Ed.3 6.6.5.4.3 rule 9), its result its name's.
    fn check_pou_in(&mut self, pou: &'a Pou, key: String) {
        self.steps.clear();
        self.actions.clear();
        let fn_like = matches!(pou.kind, PouKind::Function | PouKind::Method);
        self.pou_kind = Some(if pou.kind == PouKind::Method { PouKind::Function } else { pou.kind });
        self.pou_key = key;
        self.cur_pou = Some(pou);
        self.pou_consts(pou);
        self.check_specs(pou);
        let name = upper(&pou.name.text);
        if pou.kind == PouKind::Method && self.locals.contains_key(&name) {
            self.error(
                Code::Duplicate,
                pou.name.span,
                format!("method '{}' has the name of a variable of its type (Ed.3 6.6.5.5.5, error 2)", pou.name.text),
            );
        }
        if let Some(rt) = &pou.return_type {
            let t = self.resolve_spec(rt, true);
            self.out.decls.insert(rt.span(), t.clone());
            self.locals.insert(name, Var { temp: fn_like, ..Var::of(t, false) });
        } else if fn_like {
            self.locals.insert(name, Var { temp: true, ..Var::of(Ty::Void, true) });
        }
        for b in &pou.var_blocks {
            self.check_section(pou, b);
            self.declare_block(b, self.pou_kind);
        }
        if pou.kind == PouKind::FunctionBlock {
            self.own_vars = self.locals.keys().filter(|k| *k != "ENO").cloned().collect();
        }
        self.check_fb_inits(pou);
        // A step's and an action's name is the POU's (Ed.3 6.7.2, 6.7.4.1:
        // "local to the program organization unit"), those of a chart
        // inside an action too.
        let elements = sfc_elements(&pou.sfc);
        let mut chart_of: HashMap<String, usize> = HashMap::new();
        for &(chart, el) in &elements {
            match el {
                SfcElement::Step(s) => {
                    chart_of.insert(upper(&s.name.text), chart);
                    if self.steps.insert(upper(&s.name.text), s.name.span).is_some() {
                        self.error(Code::Duplicate, s.name.span, format!("step '{}' is declared twice", s.name.text));
                    }
                    // One name, one thing in a POU: `s.X` is the step's
                    // flag or a variable's field, not either.
                    if self.locals.contains_key(&upper(&s.name.text)) {
                        self.error(
                            Code::Duplicate,
                            s.name.span,
                            format!("step '{}' is named as a variable of this POU: choose another name", s.name.text),
                        );
                    }
                }
                SfcElement::Action(a) => {
                    if self.actions.insert(upper(&a.name.text), a.name.span).is_some() {
                        self.error(Code::Duplicate, a.name.span, format!("action '{}' is declared twice", a.name.text));
                    }
                    if self.locals.contains_key(&upper(&a.name.text)) {
                        self.error(
                            Code::Duplicate,
                            a.name.span,
                            format!(
                                "action '{}' is named as a variable of this POU: a BOOL variable is an action by \
                                 itself (Ed.3 6.7.4.1), an ACTION has a name of its own",
                                a.name.text
                            ),
                        );
                    }
                }
                SfcElement::Transition(_) => {}
            }
        }
        // Inits after every declaration: an initial value may name a
        // constant declared below it. One worked out as its variable is
        // set up (initial-expressions) names only what is set up before.
        let order = set_up_order(pou);
        let mut at = 0;
        for b in &pou.var_blocks {
            for d in &b.decls {
                if let Some(init) = &d.init {
                    let t = self.resolve_spec(&d.ty, false);
                    if computed_here(pou.kind, b) {
                        self.init_reads(init, (at, b.kind), pou.kind, &order);
                    }
                    self.check_init(init, &t);
                    // A static pointer set up as ADR() of a temporary
                    // (pointers.rs): it would dangle from the start.
                    if let (Ty::Pointer(_), Init::Expr(e)) = (&t, init)
                        && !matches!(pou.kind, PouKind::Function | PouKind::Method)
                        && b.kind != VarKind::Temp
                    {
                        self.pointer_kept_arg(e);
                    }
                }
                at += 1;
            }
        }
        self.stmts(&pou.body);
        // SFC structures a PROGRAM or a FUNCTION_BLOCK (Ed.3 6.7.1): a
        // FUNCTION or a method keeps no state for its steps.
        if !pou.sfc.is_empty() && matches!(pou.kind, PouKind::Function | PouKind::Method) {
            let what = if pou.kind == PouKind::Function { "FUNCTION" } else { "METHOD" };
            self.error(
                Code::UnexpectedToken,
                pou.name.span,
                format!(
                    "a {what} has no SFC: steps keep their state from one call to the next, which only a PROGRAM or a \
                     FUNCTION_BLOCK does (Ed.3 6.7.1)"
                ),
            );
            return;
        }
        self.check_networks(&pou.sfc, pou.name.span);
        for &(_, el) in &elements {
            if let SfcElement::Action(a) = el
                && !a.sfc.is_empty()
            {
                self.check_networks(&a.sfc, a.name.span);
            }
        }
        // The chart each BOOL variable is an action of.
        let mut bool_actions: HashMap<String, usize> = HashMap::new();
        for &(chart, el) in &elements {
            match el {
                SfcElement::Step(s) => {
                    for a in &s.actions {
                        let key = upper(&a.action.text);
                        let is_bool_var = self.variable(&key).is_some_and(|v| v.ty.is_bool());
                        if !self.actions.contains_key(&key) && !is_bool_var {
                            self.error(
                                Code::UnknownName,
                                a.action.span,
                                format!("no action or BOOL variable '{}'", a.action.text),
                            );
                        } else if !self.actions.contains_key(&key) && *bool_actions.entry(key).or_insert(chart) != chart
                        {
                            // Ed.3 6.7.4.1: "an error if the value of a
                            // Boolean variable used as the name of an
                            // action is modified in any manner other than
                            // as the name of one or more actions in the
                            // same SFC".
                            self.error(
                                Code::BadCall,
                                a.action.span,
                                format!(
                                    "'{}' is a BOOL variable that is an action of another chart of this POU: one chart \
                                     sets it (Ed.3 6.7.4.1)",
                                    a.action.text
                                ),
                            );
                        }
                        // Indicator variables (Ed.3 6.7.4.2, Table 58 "c",
                        // deprecated): BOOL variables the action may set;
                        // they do nothing of their own.
                        for ind in &a.indicators {
                            match self.variable(&upper(&ind.text)).map(|v| v.ty.clone()) {
                                None => self.error(
                                    Code::UnknownName,
                                    ind.span,
                                    format!("no variable '{}' for this indicator", ind.text),
                                ),
                                Some(t) if !t.is_bool() && !t.is_unknown() => self.error(
                                    Code::TypeMismatch,
                                    ind.span,
                                    format!("an indicator variable is a BOOL, and '{}' is {t}", ind.text),
                                ),
                                Some(_) => self.error(
                                    Code::IndicatorDeprecated,
                                    ind.span,
                                    format!(
                                        "'{}' is an indicator variable, deprecated since Ed.3: it does nothing of its \
                                         own, so name the action alone",
                                        ind.text
                                    ),
                                ),
                            }
                        }
                        if let Some(t) = &a.time {
                            let ty = self.expr(t);
                            self.coerce(&ty, &Ty::Elem(Elem::Time), t.span);
                            // Ed.3 Annex A, Action_Time: `Duration |
                            // Variable_Name` - a literal or a variable,
                            // one of an instance or a structure too.
                            fn variable(e: &Expr) -> bool {
                                match &e.kind {
                                    ExprKind::Name(_) => true,
                                    ExprKind::Member(b, _) | ExprKind::Paren(b) => variable(b),
                                    _ => false,
                                }
                            }
                            let literal = matches!(&t.kind, ExprKind::Literal(_))
                                || matches!(&t.kind, ExprKind::Unary(UnaryOp::Neg, x) if matches!(x.kind, ExprKind::Literal(_)));
                            if !literal && !variable(t) {
                                self.error(
                                    Code::UnexpectedToken,
                                    t.span,
                                    "an action's time is a duration literal or a variable (Ed.3 Annex A, Action_Time): \
                                     assign the expression to a TIME variable and name that",
                                );
                            }
                        }
                    }
                }
                SfcElement::Transition(t) => {
                    for s in t.from.iter().chain(&t.to) {
                        if s.text.is_empty() {
                            continue;
                        }
                        match chart_of.get(&upper(&s.text)) {
                            None => self.error(Code::UnknownName, s.span, format!("no step '{}'", s.text)),
                            Some(c) if *c != chart => self.error(
                                Code::UnknownName,
                                s.span,
                                format!(
                                    "step '{}' is of another chart: a transition joins steps of the chart it is in \
                                     (Ed.3 6.7.3)",
                                    s.text
                                ),
                            ),
                            Some(_) => {}
                        }
                    }
                    self.condition(&t.condition);
                }
                // Its calls, its own node's (the owner reaching it): a
                // direct call (action-call) reaches what it calls, and
                // two actions calling each other are seen to.
                SfcElement::Action(a) => {
                    let k = crate::method_key(&self.pou_key, &a.name.text);
                    self.record_call(CallTo::Exactly(k.clone()), a.name.span);
                    let was = self.call_from.replace(k);
                    self.stmts(&a.body);
                    self.call_from = was;
                }
            }
        }
        self.pou_kind = None;
    }

    /// The methods of `owner`, each seeing its type's variables but those
    /// 6.6.7.2.3 keeps from it.
    fn check_methods(&mut self, owner: &'a Pou) {
        let okey = upper(&owner.name.text);
        let mut seen: HashMap<String, Var> = HashMap::new();
        let mut hidden: HashMap<String, &'static str> = HashMap::new();
        let own = owner
            .var_blocks
            .iter()
            .flat_map(|b| b.decls.iter().flat_map(move |d| d.names.iter().map(move |n| (b, d, n))));
        let all: Vec<(&VarBlock, &VarDecl, &Ident)> = self.inherited_vars(&okey).into_iter().chain(own).collect();
        for (b, d, n) in all {
            let k = upper(&n.text);
            let why = match b.kind {
                VarKind::Temp => Some("a VAR_TEMP"),
                // method-in-outs: seen, each use warned (name()).
                VarKind::InOut if self.options.has(Extension::MethodInOuts) => {
                    self.method_inouts.insert(k.clone());
                    None
                }
                VarKind::InOut => Some("a VAR_IN_OUT"),
                _ if d.edge.is_some() => Some("an R_EDGE or F_EDGE input"),
                _ => None,
            };
            match why {
                Some(w) => {
                    hidden.insert(k, w);
                }
                None => {
                    let v = self.var_of(b, d, &k);
                    seen.insert(k, v);
                }
            }
        }
        for m in &owner.methods {
            if m.name.text.is_empty()
                || !self.pous.get(&crate::method_key(&okey, &m.name.text)).is_some_and(|p| std::ptr::eq(*p, m))
            {
                continue;
            }
            self.locals = seen.clone();
            self.own_vars = seen.keys().cloned().collect();
            self.shadowed.clear();
            self.hidden = hidden.clone();
            self.this_type = Some(okey.clone());
            self.check_method_specs(owner, &okey, m);
            self.check_pou_in(m, crate::method_key(&okey, &m.name.text));
        }
        self.own_vars.clear();
        self.hidden.clear();
        self.method_inouts.clear();
    }

    /// A method's OVERRIDE, FINAL and ABSTRACT against its type and the
    /// method it overrides (Ed.3 6.6.5.5.3, 6.6.5.8.3; OO.md D6, D12).
    fn check_method_specs(&mut self, owner: &Pou, okey: &str, m: &'a Pou) {
        let name = &m.name.text;
        let base = self.base_method(okey, name);
        match (m.specs.override_, &base) {
            (Some(o), None) => self.error(
                Code::BadObject,
                o,
                format!(
                    "OVERRIDE, but {} has no base type with a method '{name}' to override (Ed.3 6.6.5.5.5, error 4)",
                    owner.name.text
                ),
            ),
            (None, Some((b, _))) => self.error(
                Code::BadObject,
                m.name.span,
                format!(
                    "{b} has a method '{name}' already: write METHOD OVERRIDE {name} to replace it (Ed.3 6.6.5.5.3; OO.md D6); CODESYS and TwinCAT override without it, --extension codesys-oo"
                ),
            ),
            (Some(_), Some((b, bm))) => {
                let bkey = crate::method_key(b, name);
                let mkey = crate::method_key(okey, name);
                if bm.specs.final_.is_some() {
                    self.error(
                        Code::BadObject,
                        m.name.span,
                        format!("{b}.{name} is FINAL: it is not overridden (Ed.3 6.6.5.5.4)"),
                    );
                }
                let access = |p: &Pou| p.specs.access.map_or(Access::Protected, |(a, _)| a);
                if access(bm) != access(m) {
                    self.error(
                        Code::BadObject,
                        m.name.span,
                        format!(
                            "{b}.{name} is {}, so its override is too (Ed.3 6.6.5.5.3 rule 2)",
                            access(bm).name()
                        ),
                    );
                }
                let ret = |c: &mut Self, p: &Pou| p.return_type.as_ref().map(|t| c.resolve_spec(t, false));
                let (rb, rm) = (ret(self, bm), ret(self, m));
                let sig = |ps: Vec<Param>| ps.into_iter().map(|p| (p.name, p.dir, p.ty)).collect::<Vec<_>>();
                // fb-init: a derived type's FB_init has its base's inputs,
                // of their types in their order - named as it likes, as
                // TwinCAT takes TcOpen's - and may add some after them
                // ("you can add further parameters", CODESYS).
                if self.options.has(Extension::FbInit) && name.eq_ignore_ascii_case("FB_INIT") {
                    let (pb, pm) = (self.params(&bkey), self.params(&mkey));
                    let inputs = |ps: &[Param]| {
                        ps.iter().filter(|p| p.dir == Dir::Input).map(|p| p.ty.clone()).collect::<Vec<_>>()
                    };
                    let others = |ps: Vec<Param>| {
                        ps.into_iter().filter(|p| p.dir != Dir::Input).map(|p| (p.name, p.dir, p.ty)).collect::<Vec<_>>()
                    };
                    let (ib, im) = (inputs(&pb), inputs(&pm));
                    if rb != rm || !im.starts_with(&ib) || others(pb) != others(pm) {
                        self.error(
                            Code::BadObject,
                            m.name.span,
                            format!(
                                "a derived type's FB_init has the inputs of {b}.FB_init first, of their types in their \
                                 order, and may add some after them, as CODESYS's; its result is BOOL"
                            ),
                        );
                    }
                } else if rb != rm || sig(self.params(&bkey)) != sig(self.params(&mkey)) {
                    self.error(
                        Code::BadObject,
                        m.name.span,
                        format!(
                            "an override has its base method's signature: the result and each input, output and in-out of {b}.{name}, by name, type and order (Ed.3 6.6.5.5.3 rule 1)"
                        ),
                    );
                }
            }
            (None, None) => {}
        }
        if let Some(a) = m.specs.abstract_ {
            if owner.specs.abstract_.is_none() {
                self.error(
                    Code::BadObject,
                    a,
                    format!(
                        "an ABSTRACT method is for an ABSTRACT type; {} is not one (Ed.3 6.6.5.8.3)",
                        owner.name.text
                    ),
                );
            }
            if m.specs.override_.is_some() {
                self.error(Code::BadObject, a, "ABSTRACT and OVERRIDE together (Ed.3 6.6.5.8.3)");
            }
            if let Some(s) = m.body.first() {
                self.error(
                    Code::BadObject,
                    s.span,
                    "an ABSTRACT method has no statements: the types derived from its type implement it (OO.md D12)",
                );
            }
        }
    }

    /// An ABSTRACT type has an abstract method to implement; any other
    /// implements every one it inherits (Ed.3 6.6.5.8.2).
    fn check_type_specs(&mut self, pou: &Pou) {
        let key = upper(&pou.name.text);
        let mut open = Vec::new();
        let mut names = std::collections::BTreeSet::new();
        for k in std::iter::once(key.clone()).chain(self.ancestors(&key)) {
            for m in &self.pous[&k].methods {
                names.insert(upper(&m.name.text));
            }
        }
        for n in names {
            // One of its own is reported where it is (check_method_specs).
            if let Some((owner, m)) = self.find_method(&key, &n)
                && m.specs.abstract_.is_some()
                && (owner != key || pou.specs.abstract_.is_some())
            {
                open.push(format!("{owner}.{}", m.name.text));
            }
        }
        open.extend(self.check_implements(pou, &key));
        match (pou.specs.abstract_, open.is_empty()) {
            // codesys-oo: ABSTRACT says only that it has no instances, as
            // TwinCAT's "can contain abstract and non-abstract methods".
            (Some(_), true) if self.options.has(Extension::CodesysOo) => {}
            (Some(a), true) => self.error(
                Code::BadObject,
                a,
                format!(
                    "{} is ABSTRACT, so it holds an ABSTRACT method (Ed.3 6.6.5.8.2): without one, leave ABSTRACT out; CODESYS and TwinCAT need none, --extension codesys-oo",
                    pou.name.text
                ),
            ),
            (None, false) => self.error(
                Code::BadObject,
                pou.name.span,
                format!(
                    "{} implements every ABSTRACT method it inherits and every method of its interfaces, or is ABSTRACT itself (Ed.3 6.6.5.8.2, 6.6.6.4.2): not {}",
                    pou.name.text,
                    open.join(", ")
                ),
            ),
            _ => {}
        }
    }

    /// The qualifiers a section may have: CONSTANT on VAR, VAR_EXTERNAL
    /// and VAR_GLOBAL (Ed.3 Annex A); RETAIN and NON_RETAIN on "static
    /// VAR, VAR_INPUT, VAR_OUTPUT, and VAR_GLOBAL sections but not in
    /// VAR_IN_OUT section" (6.5.6.2); one of them (Annex A). `temporary`:
    /// a FUNCTION's or METHOD's, whose VAR is not static.
    fn check_qualifiers(&mut self, b: &VarBlock, temporary: bool) {
        let kw = match b.kind {
            VarKind::Var => "VAR",
            VarKind::Input => "VAR_INPUT",
            VarKind::Output => "VAR_OUTPUT",
            VarKind::InOut => "VAR_IN_OUT",
            VarKind::Temp => "VAR_TEMP",
            VarKind::External => "VAR_EXTERNAL",
            VarKind::Global => "VAR_GLOBAL",
        };
        let retain = b.retain.map(|r| if r == Retain::Retain { "RETAIN" } else { "NON_RETAIN" });
        // var-inst: var_stat.rs takes every method's VAR_INST out before
        // the check; one left is no method's.
        if let Some(at) = b.inst {
            let msg = if self.options.has(Extension::VarInst) {
                "VAR_INST is a METHOD's: its variables kept in the block's instance"
            } else {
                "VAR_INST is CODESYS's and TwinCAT's: Ed.3 declares the variable as a VAR of the method's block; \
                 or --extension var-inst"
            };
            self.error(Code::UnexpectedToken, at, msg);
        }
        // var-stat: var_stat.rs takes every VAR_STAT out before the check.
        if let Some(at) = b.stat {
            self.error(
                Code::UnexpectedToken,
                at,
                "VAR_STAT is CODESYS's and TwinCAT's: Ed.3 declares the variable VAR_GLOBAL and the POU \
                 VAR_EXTERNAL; or --extension var-stat",
            );
        }
        if let Some(at) = b.input_constant {
            if let Some(r) = retain {
                self.error(
                    Code::UnexpectedToken,
                    b.span,
                    format!(
                        "VAR_INPUT CONSTANT {r}: a section has one of CONSTANT, RETAIN and NON_RETAIN (Ed.3 Annex A)"
                    ),
                );
            } else if !self.options.has(Extension::InputConstant) {
                self.error(
                    Code::UnexpectedToken,
                    at,
                    "CONSTANT is for VAR, VAR_EXTERNAL and VAR_GLOBAL, not VAR_INPUT (Ed.3 Annex A): CODESYS's \
                     VAR_INPUT CONSTANT, a plain input outside its CFC editor, is --extension input-constant",
                );
            }
            return;
        }
        let message = if let (true, Some(r)) = (b.constant, retain) {
            Some(format!("{kw} CONSTANT {r}: a section has one of CONSTANT, RETAIN and NON_RETAIN (Ed.3 Annex A)"))
        } else if b.constant && b.kind == VarKind::InOut {
            (!self.options.has(Extension::InOutConstant)).then(|| {
                "VAR_IN_OUT CONSTANT is CODESYS's, not Ed.3's (Annex A, In_Out_Decls): --extension \
                 in-out-constant, or a VAR_INPUT, which takes a constant"
                    .to_string()
            })
        } else if b.constant && !matches!(b.kind, VarKind::Var | VarKind::External | VarKind::Global) {
            Some(format!("CONSTANT is for VAR, VAR_EXTERNAL and VAR_GLOBAL, not {kw} (Ed.3 Annex A)"))
        } else if let Some(r) = retain
            && (matches!(b.kind, VarKind::InOut | VarKind::Temp | VarKind::External)
                || (b.kind == VarKind::Var && temporary))
        {
            let why = match b.kind {
                VarKind::InOut => "an in-out is its caller's variable",
                VarKind::External => "an external is its global, retained or not where it is declared",
                _ => "this one lives only in its call",
            };
            Some(format!("{r} is for a static VAR, VAR_INPUT, VAR_OUTPUT or VAR_GLOBAL (Ed.3 6.5.6.2): {why}"))
        } else {
            None
        };
        if let Some(m) = message {
            self.error(Code::UnexpectedToken, b.span, m);
        }
    }

    /// FINAL and ABSTRACT, where they stand (Ed.3 Tables 48 and 53).
    fn check_specs(&mut self, pou: &Pou) {
        if let (Some(f), Some(_)) = (pou.specs.final_, pou.specs.abstract_) {
            self.error(
                Code::BadObject,
                f,
                "FINAL and ABSTRACT together: an abstract type or method is there to be derived from",
            );
        }
    }

    /// A section where it may stand: a CLASS has only VAR and VAR_EXTERNAL
    /// (Ed.3 6.6.5.2), and only a CLASS's or FUNCTION_BLOCK's VAR has an
    /// access specifier (6.6.5.10, 6.6.7.2.6).
    fn check_section(&mut self, pou: &Pou, b: &VarBlock) {
        self.check_qualifiers(b, matches!(pou.kind, PouKind::Function | PouKind::Method));
        // Ed.3 6.6.3.2 rule 17: instances "can be declared in all variable
        // sections except the VAR_TEMP section"; a FUNCTION's and a
        // METHOD's VAR is one (6.5.2.2: "For functions and methods, the
        // keywords VAR and VAR_TEMP are equivalent").
        let temp = b.kind == VarKind::Temp
            || (b.kind == VarKind::Var && matches!(pou.kind, PouKind::Function | PouKind::Method));
        if temp && !self.options.has(Extension::TempInstances) {
            let fn_like = matches!(pou.kind, PouKind::Function | PouKind::Method);
            for d in &b.decls {
                let ty = self.resolve_spec(&d.ty, false);
                // An object there is E0031 already (OO.md D11).
                if self.holds_instance(&ty) && !(fn_like && self.object_in(&ty).is_some()) {
                    let what = if b.kind == VarKind::Temp { "VAR_TEMP" } else { "a FUNCTION's or METHOD's VAR" };
                    self.error(
                        Code::UnexpectedToken,
                        d.span,
                        format!(
                            "a function block instance is not declared in {what}, which lives only in its call (Ed.3 \
                             6.6.3.2 rule 17): declare it in the caller and pass it as VAR_IN_OUT, or \
                             --extension temp-instances"
                        ),
                    );
                }
            }
        }
        // VAR_GLOBAL stands in a CONFIGURATION, a RESOURCE or a PROGRAM
        // (Ed.3 6.5.2.2, Table 47): the grammar of the others has none.
        if b.kind == VarKind::Global && matches!(pou.kind, PouKind::FunctionBlock | PouKind::Function | PouKind::Method)
        {
            let what = match pou.kind {
                PouKind::FunctionBlock => "FUNCTION_BLOCK",
                PouKind::Function => "FUNCTION",
                _ => "METHOD",
            };
            self.error(
                Code::UnexpectedToken,
                b.span,
                format!(
                    "a {what} declares no VAR_GLOBAL: a CONFIGURATION, a RESOURCE or a PROGRAM does (Ed.3 6.5.2.2), \
                     and a {what} reaches it by VAR_EXTERNAL; a variable of its own is a VAR"
                ),
            );
        }
        // A FUNCTION_BLOCK's input or output is a parameter, given at
        // each call: its declaration has no address (Ed.3 Annex A,
        // FB_Input_Decl, FB_Output_Decl).
        if pou.kind == PouKind::FunctionBlock && matches!(b.kind, VarKind::Input | VarKind::Output | VarKind::InOut) {
            // A `*` address there has its own message (`check_location`).
            for d in b.decls.iter().filter(|d| d.location.as_ref().is_some_and(|l| !l.is_partly())) {
                let what = d.names.first().map_or("this one", |n| n.text.as_str());
                self.error(
                    Code::BadLocation,
                    d.span,
                    format!(
                        "'{what}' is an input or output of a FUNCTION_BLOCK, which has no address (Ed.3 Annex A, \
                         FB_Input_Decl): declare the address in the PROGRAM and pass it"
                    ),
                );
            }
        }
        if pou.kind == PouKind::Class && !matches!(b.kind, VarKind::Var | VarKind::External) {
            self.error(
                Code::BadObject,
                b.span,
                "a CLASS declares only VAR and VAR_EXTERNAL (Ed.3 6.6.5.2): its methods have the inputs and outputs",
            );
        }
        if let Some((a, at)) = b.access
            && !(matches!(pou.kind, PouKind::Class | PouKind::FunctionBlock) && b.kind == VarKind::Var)
        {
            self.error(
                Code::BadObject,
                at,
                format!(
                    "{} is for a CLASS's or FUNCTION_BLOCK's VAR section (Ed.3 6.6.5.10, 6.6.7.2.6): {}",
                    a.name(),
                    match b.kind {
                        VarKind::Input | VarKind::Output => "inputs and outputs are always PUBLIC",
                        VarKind::External => "a VAR_EXTERNAL is always PROTECTED",
                        _ if pou.kind == PouKind::Method => "a method's variables live only in its call",
                        _ => "here it has no meaning",
                    }
                ),
            );
        }
    }

    /// Each EXTENDS: a base that is there, of a kind that may be one, not
    /// FINAL, and no type its own base (Ed.3 6.6.5.5.5 error 3). Only
    /// the bases that pass are kept, so a walk up them ends.
    fn check_bases(&mut self) {
        let mut keys: Vec<String> = self.pous.keys().cloned().collect();
        keys.sort();
        for key in &keys {
            let p = self.pous[key];
            let Some(b) = &p.extends else { continue };
            if !matches!(p.kind, PouKind::FunctionBlock | PouKind::Class) {
                continue;
            }
            let bkey = upper(&b.text);
            let Some(base) = self.pous.get(&bkey).copied() else {
                let msg = if std_fb(&bkey).is_some() {
                    format!(
                        "'{}' is a standard function block: a type EXTENDS a CLASS or FUNCTION_BLOCK of the project",
                        b.text
                    )
                } else {
                    format!("there is no CLASS or FUNCTION_BLOCK '{}' to extend{}", b.text, self.library_hint(&b.text))
                };
                self.error(Code::UnknownType, b.span, msg);
                continue;
            };
            let why = match (p.kind, base.kind) {
                (PouKind::Class, PouKind::FunctionBlock) => {
                    Some("a CLASS extends a CLASS, not a FUNCTION_BLOCK (Ed.3 Table 48 row 6)".to_string())
                }
                (_, PouKind::Class | PouKind::FunctionBlock) => None,
                _ => Some(format!("'{}' is not a CLASS or FUNCTION_BLOCK", b.text)),
            };
            if let Some(why) = why {
                self.error(Code::BadObject, b.span, why);
                continue;
            }
            if base.specs.final_.is_some() {
                self.error(
                    Code::BadObject,
                    b.span,
                    format!("{} is FINAL: it is not a base type (Ed.3 6.6.5.5.4)", base.name.text),
                );
                continue;
            }
            self.bases.insert(key.clone(), bkey);
        }
        for key in &keys {
            let mut at = key.clone();
            let mut seen = std::collections::HashSet::new();
            while let Some(b) = self.bases.get(&at).cloned() {
                if !seen.insert(at.clone()) {
                    break;
                }
                if b == *key {
                    let p = self.pous[key];
                    let span = p.extends.as_ref().map_or(p.name.span, |e| e.span);
                    self.error(
                        Code::BadObject,
                        span,
                        format!("{} is its own base, through EXTENDS (Ed.3 6.6.5.5.5 error 3)", p.name.text),
                    );
                    self.bases.remove(key);
                    break;
                }
                at = b;
            }
        }
        self.out.bases = self.bases.clone();
    }

    /// Each INTERFACE's EXTENDS and each CLASS's and FUNCTION_BLOCK's
    /// IMPLEMENTS: interfaces that are there, and no interface its own
    /// base (Ed.3 6.6.6.3, 6.6.6.4). Only the names that pass are kept.
    fn check_interface_names(&mut self) {
        let mut keys: Vec<String> = self.pous.keys().cloned().collect();
        keys.sort();
        for key in &keys {
            let p = self.pous[key];
            if !matches!(p.kind, PouKind::Interface | PouKind::FunctionBlock | PouKind::Class) {
                continue;
            }
            let mut kept: Vec<String> = Vec::new();
            for i in &p.interfaces {
                let ikey = upper(&i.text);
                match self.pous.get(&ikey).map(|q| q.kind) {
                    Some(PouKind::Interface) => {}
                    Some(k) => {
                        let what = if p.kind == PouKind::Interface { "EXTENDS" } else { "IMPLEMENTS" };
                        self.error(
                            Code::BadObject,
                            i.span,
                            format!(
                                "'{}' is a {}: {what} names interfaces (Ed.3 6.6.6.3, 6.6.6.4)",
                                i.text,
                                k.keyword()
                            ),
                        );
                        continue;
                    }
                    None => {
                        let hint = if i.text.eq_ignore_ascii_case("__SYSTEM.IQueryInterface") {
                            ": it is CODESYS's, --extension query-interface"
                        } else {
                            ""
                        };
                        self.error(Code::UnknownType, i.span, format!("there is no INTERFACE '{}'{hint}", i.text));
                        continue;
                    }
                }
                if kept.contains(&ikey) {
                    if p.kind != PouKind::Interface && self.options.has(Extension::CodesysOo) {
                        // codesys-oo: TwinCAT compiles `IMPLEMENTS I, I`;
                        // the name counts once (decided 2026-11-25, florin).
                        self.error(
                            Code::RepeatedInterface,
                            i.span,
                            format!("'{}' is named twice in IMPLEMENTS: it counts once (codesys-oo)", i.text),
                        );
                    } else {
                        self.error(Code::Duplicate, i.span, format!("'{}' is named twice", i.text));
                    }
                    continue;
                }
                kept.push(ikey);
            }
            if p.kind == PouKind::Interface {
                self.out.itf_bases.insert(key.clone(), kept);
            } else if !kept.is_empty() {
                self.out.implements.insert(key.clone(), kept);
            }
        }
        for key in &keys {
            let p = self.pous[key];
            if p.kind != PouKind::Interface {
                continue;
            }
            let bases = self.out.itf_bases.get(key).cloned().unwrap_or_default();
            if bases.iter().any(|b| self.out.itf_line(b).contains(key)) {
                self.error(
                    Code::BadObject,
                    p.interfaces.first().map_or(p.name.span, |i| i.span),
                    format!("{} is its own base, through EXTENDS (Ed.3 6.6.6.3)", p.name.text),
                );
                self.out.itf_bases.insert(key.clone(), Vec::new());
            }
        }
    }

    /// The prototype `name` (upper-cased) of the interface `i`: its own
    /// or a base's, and the interface that declares it.
    fn itf_method(&self, i: &str, name: &str) -> Option<(String, &'a Pou)> {
        self.out.itf_line(i).into_iter().find_map(|k| self.pous.get(&crate::method_key(&k, name)).map(|m| (k, *m)))
    }

    /// An INTERFACE: no variables, prototypes only (a name, a result, its
    /// inputs, outputs and in-outs; no body, always PUBLIC), none a base
    /// already has (Ed.3 6.6.6.1 to 6.6.6.3).
    fn check_interface(&mut self, pou: &'a Pou) {
        let key = upper(&pou.name.text);
        for b in &pou.var_blocks {
            self.error(
                Code::BadObject,
                b.span,
                "an INTERFACE declares no variables: only its methods' prototypes (Ed.3 6.6.6.1)",
            );
        }
        let bases: Vec<String> = self.out.itf_line(&key).into_iter().skip(1).collect();
        // Two bases with a prototype of one name each.
        let mut from: HashMap<String, String> = HashMap::new();
        for b in &bases {
            for m in self.pous[b].methods.iter().filter(|m| !m.name.text.is_empty()) {
                let n = upper(&m.name.text);
                match from.get(&n) {
                    Some(other)
                        if other != b
                            && !self.out.itf_line(other).contains(b)
                            && !self.out.itf_line(b).contains(other) =>
                    {
                        self.error(
                            Code::Duplicate,
                            pou.name.span,
                            format!(
                                "{other} and {b} both declare a method '{}': {} would have two (Ed.3 6.6.6.3)",
                                m.name.text, pou.name.text
                            ),
                        );
                    }
                    Some(_) => {}
                    None => {
                        from.insert(n, b.clone());
                    }
                }
            }
        }
        for m in &pou.methods {
            if m.name.text.is_empty()
                || !self.pous.get(&crate::method_key(&key, &m.name.text)).is_some_and(|p| std::ptr::eq(*p, m))
            {
                continue;
            }
            if let Some(b) = from.get(&upper(&m.name.text)) {
                self.error(
                    Code::Duplicate,
                    m.name.span,
                    format!(
                        "{b} declares the method '{}' already: an interface does not declare it again (Ed.3 6.6.6.3)",
                        m.name.text
                    ),
                );
            }
            // codesys-oo: PUBLIC, which it is, and FINAL, with no effect,
            // as TwinCAT takes them on an interface's method or property.
            let oo = self.options.has(Extension::CodesysOo);
            let access = m.specs.access.filter(|a| !(oo && a.0 == Access::Public));
            let final_ = m.specs.final_.filter(|_| !oo);
            let written = [access.map(|a| a.1), final_, m.specs.abstract_, m.specs.override_];
            if let Some(at) = written.into_iter().flatten().next() {
                let hint = if oo {
                    ": codesys-oo takes PUBLIC and FINAL here, no other"
                } else if m.specs.access.is_some_and(|a| a.0 == Access::Public) || m.specs.final_.is_some() {
                    ": --extension codesys-oo takes PUBLIC and FINAL here, as CODESYS and TwinCAT do"
                } else {
                    ""
                };
                self.error(
                    Code::BadObject,
                    at,
                    format!(
                        "a method of an INTERFACE is a prototype, always PUBLIC: no access specifier, FINAL, ABSTRACT or OVERRIDE (Ed.3 6.6.6.1){hint}"
                    ),
                );
            }
            if let Some(st) = m.body.first() {
                self.error(
                    Code::BadObject,
                    st.span,
                    "a method of an INTERFACE has no statements: the types that implement it do (Ed.3 6.6.6.1)",
                );
                continue;
            }
            // properties: an accessor's empty VAR ... END_VAR, which
            // TwinCAT writes in an interface's GET and SET, declares
            // nothing.
            let name = m.name.text.to_ascii_uppercase();
            let empty_ok = self.options.has(Extension::Properties)
                && (name.starts_with("PROPERTY_GET_") || name.starts_with("PROPERTY_SET_"));
            for b in m.var_blocks.iter().filter(|b| {
                !matches!(b.kind, VarKind::Input | VarKind::Output | VarKind::InOut)
                    && !(b.kind == VarKind::Var && b.decls.is_empty() && empty_ok)
            }) {
                self.error(
                    Code::BadObject,
                    b.span,
                    "a prototype declares its inputs, outputs and in-outs only, no temporary variables (Ed.3 6.6.6.3)",
                );
            }
            self.locals.clear();
            self.own_vars.clear();
            self.hidden.clear();
            self.this_type = None;
            let mkey = crate::method_key(&key, &m.name.text);
            self.check_pou_in(m, mkey);
        }
    }

    /// Each method of each interface `key` implements (Ed.3 6.6.6.4.2):
    /// its own or inherited, with the prototype's signature, PUBLIC or
    /// INTERNAL (OO.md D10). The prototypes it leaves out, for
    /// check_type_specs: it is ABSTRACT, or reported.
    fn check_implements(&mut self, pou: &Pou, key: &str) -> Vec<String> {
        let mut open = Vec::new();
        for i in self.out.implemented(key) {
            let protos: Vec<&'a Pou> = self.pous[&i].methods.iter().filter(|m| !m.name.text.is_empty()).collect();
            for proto in protos {
                let n = upper(&proto.name.text);
                let Some((owner, m)) = self.find_method(key, &n) else {
                    open.push(format!("{i}.{}", proto.name.text));
                    continue;
                };
                // A base that implements the interface was checked as it.
                if owner != key && self.out.implemented(&owner).contains(&i) {
                    continue;
                }
                let at = if owner == key { m.name.span } else { pou.name.span };
                let access = m.specs.access.map_or(Access::Protected, |(a, _)| a);
                if !matches!(access, Access::Public | Access::Internal) {
                    self.error(
                        Code::BadObject,
                        at,
                        format!(
                            "{owner}.{} implements {i}.{}, so it is PUBLIC or INTERNAL, not {} (Ed.3 6.6.6.4.2; OO.md D10): write METHOD PUBLIC {}",
                            m.name.text,
                            proto.name.text,
                            access.name(),
                            m.name.text
                        ),
                    );
                }
                let ret = |c: &mut Self, p: &Pou| p.return_type.as_ref().map(|t| c.resolve_spec(t, false));
                let (rp, rm) = (ret(self, proto), ret(self, m));
                let sig = |ps: Vec<Param>| ps.into_iter().map(|p| (p.name, p.dir, p.ty)).collect::<Vec<_>>();
                let pk = crate::method_key(&i, &n);
                let mk = crate::method_key(&owner, &n);
                if rp != rm || sig(self.params(&pk)) != sig(self.params(&mk)) {
                    self.error(
                        Code::BadObject,
                        at,
                        format!(
                            "{owner}.{} implements {i}.{} with its signature: the result and each input, output and in-out, by name, type and order (Ed.3 6.6.6.4.2)",
                            m.name.text, proto.name.text
                        ),
                    );
                }
            }
        }
        open
    }

    /// `a ?= b` (Ed.3 6.6.6.7): an interface from an interface, a
    /// reference to a type from an interface, or a reference to a type
    /// from a reference to its base or a type derived from it; `a` gets
    /// NULL when what `b` references is not of a type it can hold.
    fn assign_attempt(&mut self, target: &Expr, value: &Expr, span: Span) {
        let want = self.place(target);
        let got = self.expr(value);
        let block = |c: &Self, t: &Ty| match t {
            Ty::Ref(to) => match &**to {
                Ty::Fb(k)
                    if c.pous.get(k).is_some_and(|p| matches!(p.kind, PouKind::Class | PouKind::FunctionBlock)) =>
                {
                    Some(k.clone())
                }
                _ => None,
            },
            _ => None,
        };
        let ok = match (&want, &got) {
            (Ty::Unknown, _) | (_, Ty::Unknown) => true,
            (Ty::Itf(_) | Ty::Ref(_), Ty::Itf(_) | Ty::Null)
                if !matches!(want, Ty::Ref(_)) || block(self, &want).is_some() =>
            {
                true
            }
            (Ty::Ref(_), Ty::Ref(_)) => match (block(self, &want), block(self, &got)) {
                (Some(d), Some(b)) => self.derives(&d, &b) || self.derives(&b, &d),
                _ => false,
            },
            _ => false,
        };
        if !ok {
            self.error(
                Code::BadObject,
                span,
                format!(
                    "?= takes an interface, or a reference to a CLASS or FUNCTION_BLOCK, from an interface, or from a reference to one of its line (Ed.3 6.6.6.7): not {got} into {want}"
                ),
            );
        }
    }

    /// `key`'s bases, the nearest first.
    fn ancestors(&self, key: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut at = key;
        while let Some(b) = self.bases.get(at) {
            out.push(b.clone());
            at = b;
        }
        out
    }

    /// Whether `derived` is `base` or derives from it: up its bases, none
    /// of them copied.
    fn derives(&self, derived: &str, base: &str) -> bool {
        let mut at = derived;
        loop {
            if at == base {
                return true;
            }
            match self.bases.get(at) {
                Some(b) => at = b,
                None => return false,
            }
        }
    }

    /// Whether some type extends `key`.
    fn has_derived(&self, key: &str) -> bool {
        self.bases.values().any(|b| b == key)
    }

    /// The method `name` of `ty`: its own, or the nearest base's, and the
    /// type that declares it.
    fn find_method(&self, ty: &str, name: &str) -> Option<(String, &'a Pou)> {
        let mut at = ty;
        loop {
            if let Some(m) = self.pous.get(&crate::method_key(at, name)) {
                return Some((at.to_string(), *m));
            }
            at = self.bases.get(at)?;
        }
    }

    /// The method `name` that `owner` inherits: its nearest base's, but
    /// not a PRIVATE one (Ed.3 6.6.5.5.2 rule 1).
    fn base_method(&self, owner: &str, name: &str) -> Option<(String, &'a Pou)> {
        let b = self.bases.get(owner)?;
        self.find_method(b, name).filter(|(_, m)| !matches!(m.specs.access, Some((Access::Private, _))))
    }

    fn is_abstract(&self, key: &str) -> bool {
        self.pous.get(key).is_some_and(|p| p.specs.abstract_.is_some())
    }

    /// The variables `key` inherits from its bases (Ed.3 6.6.5.5.2 rule
    /// 2): all but PRIVATE ones and VAR_TEMPs, which are a body's.
    fn inherited_vars(&self, key: &str) -> Vec<(&'a VarBlock, &'a VarDecl, &'a Ident)> {
        let mut out = Vec::new();
        for a in self.ancestors(key) {
            let p = self.pous[&a];
            for b in &p.var_blocks {
                if b.kind == VarKind::Temp || matches!(b.access, Some((Access::Private, _))) {
                    continue;
                }
                for d in &b.decls {
                    for n in &d.names {
                        out.push((b, d, n));
                    }
                }
            }
        }
        out
    }

    /// Whether instances of `key` are objects: a CLASS, a block with
    /// methods, a base or a derived type. One is not copied, nor an
    /// input, output or a variable of a FUNCTION or method (OO.md D11).
    fn is_object(&self, key: &str) -> bool {
        self.pous.get(key).is_some_and(|p| p.kind == PouKind::Class || !p.methods.is_empty())
            || self.bases.contains_key(key)
            || self.has_derived(key)
            || !self.out.implemented(key).is_empty()
    }

    /// The object (`is_object`) a value of `ty` is or holds, in an array
    /// or a structure as well: copied with it, so refused as it is (OO.md
    /// D11). `true` when it is held, not `ty` itself.
    fn object_in(&self, ty: &Ty) -> Option<(String, bool)> {
        fn find(c: &Checker, ty: &Ty, depth: u32) -> Option<String> {
            match ty {
                _ if depth > 64 => None,
                Ty::Fb(t) if c.is_object(t) => Some(t.clone()),
                Ty::Array { elem, .. } => find(c, elem, depth + 1),
                Ty::Struct(s) => c.struct_fields.get(s)?.values().find_map(|f| find(c, f, depth + 1)),
                _ => None,
            }
        }
        find(self, ty, 0).map(|t| (t, !matches!(ty, Ty::Fb(_))))
    }

    /// Whether a derived instance of `derived` may stand where a `base`
    /// is wanted, through an in-out or a reference: it derives from it
    /// and adds no in-out, which the base's call would leave unbound
    /// (OO.md D7). The error said at `span`.
    fn may_stand_for(&mut self, derived: &str, base: &str, span: Span) -> bool {
        if !self.derives(derived, base) {
            return false;
        }
        if derived != base {
            let own: Vec<String> =
                self.params(base).into_iter().filter(|p| p.dir == Dir::InOut).map(|p| p.name).collect();
            let added: Vec<String> = self
                .params(derived)
                .into_iter()
                .filter(|p| p.dir == Dir::InOut && !own.contains(&p.name))
                .map(|p| p.name)
                .collect();
            // codesys-oo: allowed, as TwinCAT's "used in any context in
            // which TwinCAT expects a function block of the type of the
            // basic function block"; each added in-out keeps what the
            // last call bound, never bound a NULL fault where used.
            if self.options.has(Extension::CodesysOo) {
                let set = self.out.added_inouts.entry(upper(derived)).or_default();
                set.extend(added.iter().map(|n| upper(n)));
                return true;
            }
            if let Some(p) = added.first() {
                self.error(
                    Code::BadObject,
                    span,
                    format!(
                        "{derived} adds the in-out {}, which a call through a {base} would leave unbound (Ed.3 6.6.8.3; OO.md D7); CODESYS and TwinCAT allow it, --extension codesys-oo",
                        p
                    ),
                );
            }
        }
        true
    }

    /// The access of `key`'s variable `member`, when it is one of its VAR
    /// sections': PROTECTED when none is written.
    /// The type that declares it too: `key` or a base.
    fn var_access(&self, key: &str, member: &str) -> Option<(Access, bool, String)> {
        std::iter::once(key.to_string()).chain(self.ancestors(key)).find_map(|k| {
            let p = self.pous.get(&k)?;
            p.var_blocks.iter().find_map(|b| {
                (b.kind == VarKind::Var && b.decls.iter().any(|d| d.names.iter().any(|n| n.is(member))))
                    .then(|| b.access.map_or((Access::Protected, false), |(a, _)| (a, true)))
                    .map(|(a, w)| (a, w, k.clone()))
            })
        })
    }

    /// The namespace part of a POU's or type's key: `A__B` of `A__B__C`.
    fn namespace_of(key: &str) -> &str {
        crate::split_key(key).map_or("", |(ns, _)| ns)
    }

    /// A variable named as a type - a TYPE, a FUNCTION_BLOCK, a CLASS,
    /// an INTERFACE or a PROGRAM - ignoring case (Ed.3 6.1.2): `a3 : A3`.
    /// The standard is silent; refused, so a name means one thing
    /// (decided 2026-11-14, florin).
    fn check_not_type_name(&mut self, n: &Ident) {
        let key = upper(&n.text);
        let ns = self.here_ns();
        let keys = if ns.is_empty() { vec![key] } else { vec![format!("{ns}__{key}"), key] };
        let what = keys.iter().find_map(|k| {
            if let Some(t) = self.types.get(k) {
                return Some(("type", t.name.text.clone()));
            }
            self.pous.get(k).and_then(|p| match p.kind {
                PouKind::FunctionBlock | PouKind::Class | PouKind::Interface | PouKind::Program => {
                    Some((p.kind.keyword(), p.name.text.clone()))
                }
                _ => None,
            })
        });
        if let Some((kind, name)) = what {
            let name = name.replace("__", ".");
            self.error(
                Code::Duplicate,
                n.span,
                format!(
                    "'{}' names the {kind} {name} too: names ignore case (Ed.3 6.1.2), and a variable is not named as a type; choose another name (CODESYS and TwinCAT let a POU's variable hide it: --extension shadowing)",
                    n.text
                ),
            );
        }
    }

    /// The namespace the code being checked is in.
    fn here_ns(&self) -> String {
        let k = self.this_type.clone().unwrap_or_else(|| self.pou_key.clone());
        Self::namespace_of(&k).to_string()
    }

    /// Whether the code being checked may use what `access` keeps in
    /// `owner`: in `owner` itself anything; PROTECTED in the types
    /// derived from it too (Ed.3 6.6.5.9).
    fn may_use(&self, owner: &str, access: Access) -> bool {
        self.this_type.as_deref() == Some(owner)
            || match access {
                Access::Public => true,
                Access::Internal => self.here_ns() == Self::namespace_of(owner),
                Access::Protected => self.this_type.as_deref().is_some_and(|t| self.derives(t, owner)),
                Access::Private => false,
            }
    }

    fn declare_block(&mut self, b: &VarBlock, pou: Option<PouKind>) {
        self.check_block_form(b, pou);
        for d in &b.decls {
            self.star_ok = matches!(
                (pou, b.kind),
                (Some(PouKind::Function), VarKind::Input | VarKind::Output | VarKind::InOut)
                    | (Some(PouKind::FunctionBlock), VarKind::InOut)
            );
            let ty = self.resolve_spec(&d.ty, true);
            self.out.decls.insert(d.span, ty.clone());
            self.check_location(b, d, &ty, pou);
            self.check_reference_kept(b, d, &ty);
            if d.edge.is_some() && !(b.kind == VarKind::Input && ty.is_bool()) {
                self.error(Code::BadCall, d.span, "R_EDGE and F_EDGE are for BOOL inputs (Ed.3 6.5.1)");
            } else if d.edge.is_some() && matches!(pou, Some(PouKind::Function | PouKind::Method)) {
                self.error(
                    Code::BadCall,
                    d.span,
                    "R_EDGE and F_EDGE are for a FUNCTION_BLOCK's or a PROGRAM's inputs: their implicit R_TRIG or F_TRIG lives in the instance (Ed.3 6.6.3.2 rule 13), and a FUNCTION or a method keeps nothing from one call to the next",
                );
            }
            for n in &d.names {
                // shadowing: a POU's variable may be named as a standard
                // block or function, a TYPE or a POU, as in CODESYS; not
                // as a data type, THIS or SUPER.
                let shadows = self.options.has(Extension::Shadowing);
                if let Some(why) = reserved_name(&n.text) {
                    let standard = matches!(why, "a standard function block" | "a standard function");
                    if !(shadows && standard) {
                        let hint = if standard {
                            " (CODESYS and TwinCAT let a variable hide it in its POU: --extension shadowing)"
                        } else {
                            ""
                        };
                        self.error(
                            Code::ReservedName,
                            n.span,
                            format!("'{}' is reserved: it names {why} (Ed.3 6.1.3); choose another name{hint}", n.text),
                        );
                    }
                }
                if b.kind != VarKind::External && !shadows {
                    self.check_not_type_name(n);
                }
                let key = upper(&n.text);
                // shadowing: a method's variable hides its type's of that
                // name in the method, as CODESYS looks a method's own up
                // first; THIS^.x is the type's.
                // The first of the method's own of a type's name hides it;
                // a second is declared twice as any.
                let mut hides = false;
                if self.own_vars.contains(&key) && pou == Some(PouKind::Function) && shadows {
                    hides = self.shadowed.insert(key.clone());
                } else if self.own_vars.contains(&key) && pou == Some(PouKind::Function) {
                    self.error(
                        Code::Duplicate,
                        n.span,
                        format!(
                            "'{}' is a variable of the method's type: a method's names differ from its type's (Ed.3 6.6.5.4.3 rule 10); CODESYS and TwinCAT let it hide the type's in the method: --extension shadowing",
                            n.text
                        ),
                    );
                    continue;
                }
                if self.inherited.contains(&key) {
                    self.error(
                        Code::Duplicate,
                        n.span,
                        format!(
                            "'{}' is a variable of the base type already: a derived type declares its own names (Ed.3 6.6.5.5.5 error 1)",
                            n.text
                        ),
                    );
                    continue;
                }
                if self.locals.contains_key(&key) && !hides {
                    self.error(Code::Duplicate, n.span, format!("'{}' is declared twice in this POU", n.text));
                    continue;
                }
                if let Ty::Itf(i) = &ty {
                    let why = if b.kind == VarKind::InOut {
                        Some(format!(
                            "{i} is an INTERFACE, not an in-out (Ed.3 6.6.6.2; OO.md D9): declare it VAR_INPUT, it references the instance given"
                        ))
                    } else {
                        d.location.as_ref().map(|l| {
                            format!(
                                "{i} is an INTERFACE, a reference to an instance: it is not at {} in the process image",
                                l.text
                            )
                        })
                    };
                    if let Some(why) = why {
                        self.error(Code::BadObject, d.ty.span(), why);
                        continue;
                    }
                }
                if let Ty::Fb(t) = &ty
                    && self.is_abstract(t)
                    && b.kind != VarKind::InOut
                {
                    self.error(
                        Code::BadObject,
                        d.ty.span(),
                        format!(
                            "{t} is ABSTRACT: it has no instances (Ed.3 6.6.5.8.2); a VAR_IN_OUT or a REF_TO {t} takes an instance of a type derived from it"
                        ),
                    );
                    continue;
                }
                if let Some((t, held)) = self.object_in(&ty) {
                    let why = match b.kind {
                        // codesys-oo: an instance itself is an input, the
                        // caller's of the same type copied in, as CODESYS's.
                        VarKind::Input if !held && self.options.has(Extension::CodesysOo) => None,
                        VarKind::Input | VarKind::Output => Some("an input or output, a copy"),
                        // temp-instances: an instance itself, set up at each
                        // call, its methods' table with it, as a plain block's.
                        _ if !held && self.options.has(Extension::TempInstances) => None,
                        _ if pou == Some(PouKind::Function)
                            && b.kind != VarKind::InOut
                            && b.kind != VarKind::External =>
                        {
                            Some("a variable of a FUNCTION or method, gone when it returns")
                        }
                        _ => None,
                    };
                    if let Some(why) = why {
                        let what = if held {
                            format!("this type holds an instance of {t}, a class or a block with methods, so it")
                        } else {
                            format!("an instance of {t}, a class or a block with methods,")
                        };
                        self.error(
                            Code::BadObject,
                            d.ty.span(),
                            format!("{what} is not {why} (OO.md D11): pass it as a VAR_IN_OUT"),
                        );
                    }
                }
                let mut input = at_input(d);
                // Which global it is depends on where the POU runs: checked
                // once every POU is (`check_externals`).
                if b.kind == VarKind::External {
                    input = self.globals.get(&key).is_some_and(|(g, _)| at_input(g));
                }
                let temp = b.kind == VarKind::Temp || (pou == Some(PouKind::Function) && b.kind != VarKind::External);
                let flex_in = b.kind == VarKind::Input && is_flex(&ty);
                let inst_in = b.kind == VarKind::Input && self.holds_instance(&ty);
                self.locals.insert(key, Var { temp, input, flex_in, inst_in, ..Var::of(ty.clone(), b.constant) });
            }
        }
    }

    /// A `VAR` of a PROGRAM or FUNCTION_BLOCK is one of three forms, each
    /// its own production (Ed.3 Annex A; Ed.2 B.1.4.3 the same): plain
    /// (`Var_Decls`), addressed in full (`Loc_Var_Decls`), or with `*`
    /// addresses (`Loc_Partly_Var_Decl`). A block that mixes them is
    /// refused at its first declaration of another form.
    fn check_block_form(&mut self, b: &VarBlock, pou: Option<PouKind>) {
        if b.kind != VarKind::Var || !matches!(pou, Some(PouKind::Program | PouKind::FunctionBlock | PouKind::Class)) {
            return;
        }
        let form = |d: &VarDecl| match &d.location {
            None => 0,
            Some(l) if l.is_partly() => 2,
            Some(_) => 1,
        };
        const NAMES: [&str; 3] = ["plain variables", "located variables", "`*` addresses"];
        let Some(first) = b.decls.first().map(form) else { return };
        if let Some(d) = b.decls.iter().find(|d| form(d) != first) {
            let what = d.names.first().map(|n| format!("'{}'", n.text)).unwrap_or_else(|| "this one".into());
            self.error(
                Code::BadLocation,
                d.span,
                format!(
                    "this VAR block holds {}, so {what} goes in a VAR block of its own: \
                     the standard keeps plain, located and `*` declarations in separate blocks (Ed.3 Annex A)",
                    NAMES[first]
                ),
            );
        }
    }

    /// An elementary variable at `loc`: the address is where it starts,
    /// and it takes its own type's size (Ed.3 6.5.5.3: "does not need to
    /// be of equal or bigger size"), warned when the size prefix differs,
    /// as CODESYS's "should match" (docs/dependencies.md). A BOOL at a byte
    /// takes the whole byte. Only a BOOL starts at a bit.
    fn check_location_size(&mut self, loc: &DirectAddress, ty: &Ty) {
        let Some(size) = loc.size() else { return };
        // An array, structure or string lies from a byte, its parts back
        // to back (docs/dependencies.md); the size prefix is compared with
        // its first element's or field's.
        if !matches!(ty, Ty::Elem(_)) {
            if size == 'X' && matches!(ty, Ty::Array { .. } | Ty::Struct(_) | Ty::Str { .. }) {
                self.error(
                    Code::BadLocation,
                    loc.span,
                    format!("{ty} at {}: an array, structure or string starts at a byte", loc.text),
                );
                return;
            }
            let Some(first) = self.first_part(ty, 0) else { return };
            let Some(bits) = first.bits() else { return };
            let named = match size {
                'X' => 1,
                'B' => 8,
                'W' => 16,
                'D' => 32,
                _ => 64,
            };
            // A BOOL inside takes a byte.
            if bits.max(8) != named && !(bits == 1 && named == 1) {
                self.error(
                    Code::LocationSize,
                    loc.span,
                    format!(
                        "{ty} at {}: its first part is {}, {}, and {size} names {}",
                        loc.text,
                        first.name(),
                        bytes(bits.max(8) / 8),
                        bytes(named / 8)
                    ),
                );
            }
            return;
        }
        let Ty::Elem(e) = ty else { return };
        let t = e.name();
        let Some(bits) = e.bits() else { return };
        let named = match size {
            'X' => 1,
            'B' => 8,
            'W' => 16,
            'D' => 32,
            _ => 64,
        };
        let digits = loc.text.get(3..).unwrap_or_default();
        if size == 'X' && bits > 1 {
            self.error(
                Code::BadLocation,
                loc.span,
                format!("{t} at {}: only a BOOL starts at a bit; a {bits}-bit value starts at a byte", loc.text),
            );
        } else if bits == 1 && named != 1 {
            self.error(
                Code::LocationSize,
                loc.span,
                format!(
                    "a BOOL at {} takes byte {} whole: TRUE is 1, and any value but 0 reads TRUE",
                    loc.text, digits
                ),
            );
        } else if bits != named {
            let at = match digits.parse::<u64>() {
                Ok(b) => format!("bytes {b} to {}", b + u64::from(bits / 8) - 1),
                Err(_) => format!("{} bytes", bits / 8),
            };
            self.error(
                Code::LocationSize,
                loc.span,
                format!(
                    "{t} at {} takes {at}: {t} is {}, {size} names {}",
                    loc.text,
                    bytes(bits / 8),
                    bytes(named / 8)
                ),
            );
        }
    }

    /// Whether a value of `ty` holds a reference anywhere: itself, an
    /// element, a field, or a variable of a function block instance. An
    /// interface is one (Ed.3 6.6.6.5.1: "a reference to an instance").
    fn holds_ref(&mut self, ty: &Ty, depth: usize) -> bool {
        self.holds_kind(ty, depth, false)
    }

    /// `holds_ref` for a reference (`itf_only` false: a REF_TO, a
    /// REFERENCE TO or an interface) or for an interface alone.
    fn holds_kind(&mut self, ty: &Ty, depth: usize, itf_only: bool) -> bool {
        if depth > 32 {
            return false;
        }
        match ty {
            Ty::Itf(_) => true,
            Ty::Ref(_) | Ty::Reference(_) | Ty::Pointer(_) => !itf_only,
            Ty::Array { elem, .. } => self.holds_kind(elem, depth + 1, itf_only),
            Ty::Struct(k) => {
                let fields: Vec<&'a VarDecl> = match self.types.get(k).map(|t| &t.def) {
                    Some(TypeDef::Struct { fields, .. }) => fields.iter().collect(),
                    _ => Vec::new(),
                };
                fields.into_iter().any(|f| {
                    let t = self.resolve_spec(&f.ty, false);
                    self.holds_kind(&t, depth + 1, itf_only)
                })
            }
            Ty::Fb(k) => {
                let decls: Vec<&'a VarDecl> = match self.pous.get(k) {
                    Some(p) => p
                        .var_blocks
                        .iter()
                        .filter(|b| !matches!(b.kind, VarKind::Temp | VarKind::External | VarKind::InOut))
                        .flat_map(|b| b.decls.iter())
                        .collect(),
                    None => Vec::new(),
                };
                decls.into_iter().any(|d| {
                    let t = self.resolve_spec(&d.ty, false);
                    self.holds_kind(&t, depth + 1, itf_only)
                })
            }
            _ => false,
        }
    }

    /// A reference where it cannot be kept (E0027): VAR_IN_OUT (Ed.3
    /// 6.4.4.10.3), RETAIN, or an address (docs/dependencies.md).
    fn check_reference_kept(&mut self, b: &VarBlock, d: &VarDecl, ty: &Ty) {
        if b.kind == VarKind::InOut && matches!(ty, Ty::Ref(_) | Ty::Reference(_)) {
            self.error(
                Code::ReferenceNotKept,
                d.ty.span(),
                "a reference is not a VAR_IN_OUT (Ed.3 6.4.4.10.3): pass it as a VAR_INPUT",
            );
            return;
        }
        let retained = b.retain == Some(Retain::Retain);
        if !(retained || d.location.is_some()) || !self.holds_ref(ty, 0) {
            return;
        }

        // An interface at an address is E0031's (OO.md).
        if !retained && matches!(ty, Ty::Itf(_)) {
            return;
        }
        let what = if matches!(ty, Ty::Ref(_) | Ty::Reference(_)) {
            "a reference".to_string()
        } else if let Ty::Itf(i) = ty {
            format!("an interface ({i} references an instance)")
        } else {
            format!("{ty}, which holds a reference,")
        };
        // RETAIN: a reference is kept as it is and warned of, as CODESYS
        // and TwinCAT do a pointer in retained memory (decided
        // 2026-11-13, florin); an interface, which holds the address of
        // code, is refused (decided 2026-11-11).
        if retained && !self.holds_kind(ty, 0, true) {
            let what = if matches!(ty, Ty::Ref(_) | Ty::Reference(_)) {
                "a reference".to_string()
            } else {
                format!("{ty}, which holds a reference,")
            };
            if self.holds_pointer(ty, 0) {
                self.retained_ptrs.push(self.diags.len());
            }
            self.error(
                Code::KeptReference,
                d.span,
                format!(
                    "{what} is RETAIN and kept as it is: it is valid after a restart only while what it references \
                     is where it was; retain what it references and take the reference again at start"
                ),
            );
            return;
        }
        let message = if retained {
            format!("{what} is not RETAIN: after a restart it would reference nothing; retain what it references")
        } else {
            format!("{what} has no place at an address: the process image holds values")
        };
        self.error(Code::ReferenceNotKept, d.span, message);
    }

    /// `REF(x)` (Ed.3 6.4.4.10.3): a reference to the variable `x`.
    /// `LOWER_BOUND(A, d)` or `UPPER_BOUND(A, d)` (Ed.3 6.5.3, Table
    /// 15): a bound of dimension `d` of the array `A`, a DINT (PLCnext).
    fn bound_call(&mut self, name: &str, args: &[Arg], span: Span) -> Ty {
        let (arr, dim) = match args {
            [Arg::Positional(a), Arg::Positional(d)] => (a, d),
            [Arg::Input(n, a), Arg::Input(m, d)] if n.is("ARR") && m.is("DIM") => (a, d),
            [Arg::Input(m, d), Arg::Input(n, a)] if n.is("ARR") && m.is("DIM") => (a, d),
            _ => {
                self.error(
                    Code::BadCall,
                    span,
                    format!("{name} takes an array and a dimension: {name}(A, 1), or {name}(ARR := A, DIM := 1)"),
                );
                self.args_only(args);
                return Ty::Elem(Elem::Dint);
            }
        };
        let t = self.expr(arr);
        let dt = self.expr(dim);
        if !dt.is_unknown() && !dt.is_int() {
            self.error(Code::OperandTypes, dim.span, format!("an array's dimension is an integer, not {dt}"));
        }
        match &t {
            Ty::Array { dims, .. } => {
                let n = dims.len() as i128;
                if let Some(v) = self.const_int(dim)
                    && !(1..=n).contains(&v)
                {
                    self.error(
                        Code::OperandTypes,
                        dim.span,
                        format!(
                            "this array has {n} dimension(s): its dimensions are 1 to {n}, not {v} (Ed.3 Table 15)"
                        ),
                    );
                }
            }
            Ty::Unknown => {}
            other => self.error(Code::OperandTypes, arr.span, format!("{name} takes an array, not {other}")),
        }
        self.out.std_calls.insert(
            span,
            crate::StdCall {
                name: name.to_string(),
                called: name.to_string(),
                inputs: vec![("ARR".into(), Some(arr.span)), ("DIM".into(), Some(dim.span))],
                outputs: Vec::new(),
                common: t,
                typed_k: None,
                defaults: Vec::new(),
            },
        );
        Ty::Elem(Elem::Dint)
    }

    fn ref_call(&mut self, args: &[Arg], span: Span) -> Ty {
        let [Arg::Positional(x)] = args else {
            self.error(Code::BadCall, span, "REF takes one variable: REF(x)");
            self.args_only(args);
            return Ty::Unknown;
        };
        let t = self.expr(x);
        if t.is_unknown() {
            return Ty::Unknown;
        }
        if let Err(why) = self.referable(x) {
            self.error(Code::BadReference, x.span, why);
            return Ty::Unknown;
        }
        Ty::Ref(Box::new(t))
    }

    /// Whether `REF(x)` may be taken (E0026), warning when `x` is at an
    /// input address (W0005).
    fn referable(&mut self, x: &Expr) -> Result<(), String> {
        match &x.kind {
            ExprKind::Paren(e) => self.referable(e),
            // Through a pointer (pointers.rs): a reference would keep no
            // check of where it is; take the pointer instead.
            ExprKind::Deref(p) if matches!(self.out.exprs.get(&p.span), Some(Ty::Pointer(_))) => {
                Err("REF() of what a pointer points to: a reference keeps no check of where it is; use the pointer"
                    .to_string())
            }
            ExprKind::Index(p, _) if matches!(self.out.exprs.get(&p.span), Some(Ty::Pointer(_))) => {
                Err("REF() of what a pointer points to: a reference keeps no check of where it is; use the pointer"
                    .to_string())
            }
            ExprKind::Deref(_) => Ok(()),
            ExprKind::Name(id) => {
                let key = upper(&id.text);
                if (key == "EN" || key == "ENO")
                    && matches!(self.pou_kind, Some(PouKind::Function | PouKind::FunctionBlock))
                {
                    return Err(format!("REF({}) is an error (Ed.3 6.6.1.5, rule 8)", id.text));
                }
                // The own instance (Ed.3 6.6.5.7.2), which lives as long
                // as the variables of it that REF() takes; CODESYS's
                // `r REF= THIS^` (codesys-oo makes it THIS).
                if key == "THIS" && self.this_type.is_some() {
                    return Ok(());
                }
                let Some(v) = self.variable(&key) else {
                    return Err(format!("'{}' is not a variable: REF() takes a variable", id.text));
                };
                if matches!(v.ty, Ty::Struct(ref k) if k.starts_with('<')) {
                    return Err(format!("'{}' is not a variable: REF() takes a variable", id.text));
                }
                if v.temp && !(self.ref_kept_inout && self.own_section(&key) == Some(VarKind::InOut)) {
                    let what = if self.pou_kind == Some(PouKind::Function) {
                        "a variable of a FUNCTION"
                    } else {
                        "a VAR_TEMP"
                    };
                    return Err(format!(
                        "'{}' is {what}, gone when the POU returns: REF() of a temporary is not permitted \
                         (Ed.3 6.4.4.10.3)",
                        id.text
                    ));
                }
                if v.constant {
                    return Err(format!("'{}' is CONSTANT: a reference could write it", id.text));
                }
                if v.input {
                    self.error(
                        Code::ReferenceToInput,
                        x.span,
                        format!(
                            "'{}' is at an input address: the next inputs overwrite whatever is written \
                             through this reference",
                            id.text
                        ),
                    );
                }
                Ok(())
            }
            ExprKind::Member(base, m) => {
                if let Some(Ty::Fb(fb)) = self.out.exprs.get(&base.span).cloned()
                    && let Some(p) = self.params(&fb).into_iter().find(|p| p.name == upper(&m.text))
                    && p.dir == Dir::Output
                {
                    return Err(format!("{} is an output of {fb}: only the block writes it", m.text));
                }
                self.referable(base)
            }
            ExprKind::Index(..) if self.is_string_char(x) => {
                Err("REF() of one character of a string: a reference is to a whole variable".into())
            }
            ExprKind::Index(base, _) => self.referable(base),
            ExprKind::BitAccess(..) => Err("REF() of a single bit: a reference is to a whole variable".into()),
            ExprKind::DirectAddress(d) => {
                Err(format!("REF({}): declare a variable AT {} and take REF() of it", d.text, d.text))
            }
            _ => Err("REF() takes a variable, not a value".into()),
        }
    }

    /// The elementary type of an array's first element or a structure's
    /// first field, through nested ones; an enumeration's base, a
    /// string's character.
    fn first_part(&mut self, ty: &Ty, depth: usize) -> Option<Elem> {
        if depth > 32 {
            return None;
        }
        match ty {
            Ty::Elem(e) => Some(*e),
            Ty::Str { wide, .. } => Some(if *wide { Elem::Wchar } else { Elem::Char }),
            Ty::Array { elem, .. } => self.first_part(elem, depth + 1),
            Ty::Enum(k) => match self.types.get(k).map(|t| &t.def) {
                Some(TypeDef::Spec(TypeSpec::Enum { base: Some(b), .. })) => Elem::from_name(&b.text),
                Some(_) => Some(Elem::Int),
                None => match self.inplace.get(k).map(|d| &d.0) {
                    Some(Some(b)) => Elem::from_name(&b.text),
                    Some(None) => Some(Elem::Int),
                    None => None,
                },
            },
            // Its first part is not its first component (Ed.3 6.4.4.7).
            Ty::Struct(k) if self.layout_kind(k).is_some() => None,
            Ty::Struct(k) => {
                let first = match self.types.get(k).map(|t| &t.def) {
                    Some(TypeDef::Struct { fields, .. }) => fields.first(),
                    _ => None,
                }?;
                let t = self.resolve_spec(&first.ty, false);
                self.first_part(&t, depth + 1)
            }
            _ => None,
        }
    }

    /// Where an address may stand (Ed.3 6.5.5): not in a FUNCTION; a
    /// `*` address only in VAR of a PROGRAM or
    /// FUNCTION_BLOCK, under a name, where VAR_CONFIG can reach it.
    /// E0016: each SFC network has exactly one INITIAL_STEP (Ed.3 6.7.2;
    /// Annex A, `SFC : Sfc_Network +`). A network is the steps the
    /// transitions join; a POU may hold several, which evolve side by
    /// side in each scan.
    fn check_networks(&mut self, sfc: &[SfcElement], owner: Span) {
        let steps: Vec<&Step> = sfc
            .iter()
            .filter_map(|e| match e {
                SfcElement::Step(s) => Some(s),
                _ => None,
            })
            .collect();
        if steps.is_empty() {
            return;
        }
        let index: HashMap<String, usize> = steps.iter().enumerate().map(|(i, s)| (upper(&s.name.text), i)).collect();
        let mut parent: Vec<usize> = (0..steps.len()).collect();
        fn root(p: &mut [usize], mut i: usize) -> usize {
            while p[i] != i {
                p[i] = p[p[i]];
                i = p[i];
            }
            i
        }
        for el in sfc {
            let SfcElement::Transition(t) = el else { continue };
            let joined: Vec<usize> =
                t.from.iter().chain(&t.to).filter_map(|s| index.get(&upper(&s.text)).copied()).collect();
            for w in joined.windows(2) {
                let (a, b) = (root(&mut parent, w[0]), root(&mut parent, w[1]));
                parent[a] = b;
            }
        }
        let mut groups: Vec<(usize, Vec<usize>)> = Vec::new();
        for i in 0..steps.len() {
            let r = root(&mut parent, i);
            match groups.iter_mut().find(|(g, _)| *g == r) {
                Some((_, members)) => members.push(i),
                None => groups.push((r, vec![i])),
            }
        }
        let several = groups.len() > 1;
        for (_, members) in groups {
            let initial = members.iter().filter(|i| steps[**i].initial).count();
            if initial == 1 {
                continue;
            }
            let first = &steps[members[0]];
            let at = members
                .iter()
                .map(|i| steps[*i])
                .find(|s| s.initial)
                .filter(|_| initial > 1)
                .map_or(first.name.span, |s| s.name.span);
            let which = if several {
                let names: Vec<&str> = members.iter().take(4).map(|i| steps[*i].name.text.as_str()).collect();
                format!("the network of {}{}", names.join(", "), if members.len() > 4 { ", ..." } else { "" })
            } else {
                "this one".to_string()
            };
            self.error(
                Code::BadCall,
                if several { at } else { owner },
                format!("an SFC network has exactly one INITIAL_STEP; {which} has {initial}"),
            );
        }
    }

    /// E0022: a bit address's bit is 0 to 7 (Ed.3 6.5.5.2: a byte's
    /// bits), `%QX0.8` is no bit.
    fn check_bit_number(&mut self, d: &DirectAddress) {
        if d.is_partly() || d.is_relative() {
            return;
        }
        let body = d.text.get(2..).unwrap_or("");
        let body = body.strip_prefix(['X', 'x']).unwrap_or(body);
        if !body.starts_with(|c: char| c.is_ascii_digit()) {
            return;
        }
        if let [_, bit] = body.split('.').collect::<Vec<_>>().as_slice()
            && bit.parse::<u32>().is_ok_and(|b| b > 7)
        {
            self.error(Code::BadLocation, d.span, format!("{} is no bit: a byte's bits are 0 to 7", d.text));
        }
    }

    fn check_location(&mut self, b: &VarBlock, d: &VarDecl, ty: &Ty, pou: Option<PouKind>) {
        let reachable =
            matches!(pou, Some(PouKind::Program | PouKind::FunctionBlock | PouKind::Class)) && b.kind == VarKind::Var;
        // A full address: a PROGRAM's VAR, a VAR_GLOBAL (Ed.3 Annex A,
        // Loc_Var_Decls, Global_Var_Decl); nowhere else.
        let full_ok = match pou {
            None => true,
            Some(PouKind::Program) => matches!(b.kind, VarKind::Var | VarKind::Global),
            _ => false,
        };
        if let Some(loc) = &d.location {
            self.check_bit_number(loc);
            if loc.is_relative() {
                self.error(
                    Code::BadLocation,
                    loc.span,
                    format!(
                        "{} is a relative location, a component's place in its structure (Ed.3 6.4.4.7); \
                         a variable's address names its area: %IB2, %QX3.0, %MW4",
                        loc.text
                    ),
                );
            } else if pou == Some(PouKind::Function) {
                self.error(
                    Code::BadLocation,
                    loc.span,
                    "a FUNCTION has no located variables: it has no memory between calls (Ed.2 Table E.1)",
                );
            } else if matches!(ty, Ty::Fb(_)) {
                // (An interface there is E0031, below.)
                self.error(
                    Code::BadLocation,
                    loc.span,
                    format!(
                        "{ty} at {}: a function block instance has no address; AT takes an elementary type, an array, a structure or a string (Ed.3 6.5.5, Loc_Var_Spec_Init)",
                        loc.text
                    ),
                );
            } else if !loc.is_partly() && !full_ok {
                // A FUNCTION_BLOCK's input or output: `check_section`.
                if !(pou == Some(PouKind::FunctionBlock)
                    && matches!(b.kind, VarKind::Input | VarKind::Output | VarKind::InOut))
                {
                    let why = match (pou, b.kind) {
                        (_, VarKind::Temp) => {
                            "a VAR_TEMP lives only in one run of its POU (Ed.3 Annex A, Temp_Var_Decls)"
                        }
                        (Some(PouKind::Program), _) => {
                            "a PROGRAM's input or output is connected in its RESOURCE (Ed.3 Annex A, IO_Var_Decls): \
                             declare the address in its VAR, or connect it to a located global"
                        }
                        (Some(PouKind::FunctionBlock | PouKind::Class), _) => {
                            "every instance would have it: a FUNCTION_BLOCK's or CLASS's VAR takes `AT %I*`, \
                             which VAR_CONFIG completes per instance (Ed.3 Annex A, Other_Var_Decls); \
                             or declare it in the PROGRAM and pass it, or name the address in the body"
                        }
                        (Some(PouKind::Method), _) => {
                            "a METHOD has no memory between calls (Ed.3 Annex A, Method_Decl)"
                        }
                        _ => "only a PROGRAM's VAR and VAR_GLOBAL declare one (Ed.3 Annex A, Loc_Var_Decls)",
                    };
                    self.error(Code::BadLocation, loc.span, format!("{} is not allowed here: {why}", loc.text));
                }
            } else if loc.is_partly() && !reachable && pou.is_none() && self.options.has(Extension::AutoAddresses) {
                // auto-addresses: a global's own, placed by iecf.
                let area = loc.area().unwrap_or('M');
                self.out.placed_globals.insert(d.span, vec![(Vec::new(), area)]);
                self.placed_warning(loc.span, &d.names, 1);
            } else if loc.is_partly() && !reachable {
                let why = if pou.is_none() {
                    "a global has one instance, so its address is written here in full"
                } else {
                    "only VAR of a PROGRAM or FUNCTION_BLOCK declares one"
                };
                self.error(
                    Code::BadLocation,
                    loc.span,
                    format!("{} is not allowed here: {why} (Ed.3 6.5.5.4)", loc.text),
                );
            } else if loc.is_partly() && d.init.is_some() {
                self.error(
                    Code::BadLocation,
                    loc.span,
                    format!(
                        "AT {} takes no initial value: VAR_CONFIG gives it with the address \
                         (Ed.3 Annex A, Loc_Partly_Var; Instance_Specific_Init)",
                        loc.text
                    ),
                );
            } else if loc.is_partly() && d.names.is_empty() {
                self.error(
                    Code::BadLocation,
                    loc.span,
                    format!("AT {} needs a name: VAR_CONFIG completes it by its name (Ed.3 6.5.5.4)", loc.text),
                );
            } else if self.has_partly(ty) {
                // Its `*` components are each where VAR_CONFIG says.
                self.error(
                    Code::BadLocation,
                    loc.span,
                    format!(
                        "{ty} at {}: its components at `*` addresses are each where VAR_CONFIG puts them, \
                         so it has no address of its own (Ed.3 6.4.4.8)",
                        loc.text
                    ),
                );
            } else {
                self.check_location_size(loc, ty);
            }
        }
        // A structure's `*` components may be an output's too (Ed.3
        // 6.4.4.8): each where VAR_CONFIG puts them per instance.
        let reaches_parts = reachable
            || (b.kind == VarKind::Output
                && matches!(ty, Ty::Struct(_))
                && matches!(pou, Some(PouKind::Program | PouKind::FunctionBlock | PouKind::Class)));
        if reaches_parts && !matches!(ty, Ty::Array { .. }) {
            return;
        }
        // auto-addresses, beyond Ed.3 6.4.4.8, as TwinCAT compiles them
        // (decided 2026-11-25, florin: "3 ... c"): a block's input of such
        // a structure, placed per instance as a VAR's; a FUNCTION's or
        // method's VAR, in plain memory, nothing placed.
        if d.location.is_none()
            && matches!(ty, Ty::Struct(_))
            && self.options.has(Extension::AutoAddresses)
            && self.has_partly(ty)
        {
            let names = d.names.iter().map(|i| i.text.as_str()).collect::<Vec<_>>().join(", ");
            let why = match (pou, b.kind) {
                (Some(PouKind::FunctionBlock | PouKind::Class), VarKind::Input) => Some(
                    "its components are placed per instance, as a VAR's, and a call giving it a value writes \
                     them in the image, where the next inputs read overwrite those in %I",
                ),
                (Some(PouKind::Function | PouKind::Method), VarKind::Var) => Some(
                    "its components are plain memory of the call, at no address: it holds a copy, linked to \
                     nothing",
                ),
                _ => None,
            };
            if let Some(why) = why {
                self.error(
                    Code::StarSection,
                    d.ty.span(),
                    format!(
                        "'{names}' is a {ty}, a structure with `*` components, which Ed.3 6.4.4.8 refuses here: {why} \
                         (--extension auto-addresses, as TwinCAT compiles it)"
                    ),
                );
                return;
            }
        }
        // An in-out holds no data of its own: it binds the caller's
        // variable, whose `*` components are placed where it is declared;
        // a VAR_EXTERNAL names a global, placed where that is declared.
        if self.has_partly(ty)
            && !matches!(b.kind, VarKind::InOut | VarKind::External)
            && pou.is_none()
            && self.options.has(Extension::AutoAddresses)
            && let Ty::Struct(k) | Ty::Fb(k) = ty
        {
            // auto-addresses: a global's `*` components, placed by iecf.
            let leaves: Vec<(Vec<String>, char)> =
                self.partly_of(&k.clone()).into_iter().map(|p| (p.path, p.area)).collect();
            let n = leaves.len();
            self.out.placed_globals.insert(d.span, leaves);
            self.placed_warning(d.ty.span(), &d.names, n);
            return;
        }
        if self.has_partly(ty) && !matches!(b.kind, VarKind::InOut | VarKind::External) {
            let why = if matches!(ty, Ty::Array { .. }) {
                "VAR_CONFIG names no array elements"
            } else if pou.is_none() {
                "VAR_CONFIG reaches only instances inside programs"
            } else {
                "VAR_CONFIG reaches only instances declared in VAR of a PROGRAM, FUNCTION_BLOCK or CLASS, and structures in its VAR_OUTPUT; not in a VAR_INPUT, VAR_IN_OUT or VAR_TEMP"
            };
            self.error(
                Code::BadLocation,
                d.ty.span(),
                format!("{ty} has `*` addresses, which could not be completed here: {why} (Ed.3 6.4.4.8, 6.5.5.4)"),
            );
        }
    }

    fn has_partly(&mut self, ty: &Ty) -> bool {
        match ty {
            Ty::Array { elem, .. } => self.has_partly(elem),
            Ty::Fb(k) | Ty::Struct(k) => {
                let k = k.clone();
                !self.partly_of(&k).is_empty()
            }
            _ => false,
        }
    }

    /// The `*` addresses inside a PROGRAM, FUNCTION_BLOCK or structure
    /// type, through the instances and structures in it.
    fn partly_of(&mut self, key: &str) -> Vec<Partly> {
        if let Some(p) = self.partly_cache.get(key) {
            return p.clone();
        }
        if self.partly_visiting.iter().any(|k| k == key) {
            return Vec::new();
        }
        // Each with whether it is an output or input, which counts only
        // as a structure.
        let inputs = self.options.has(Extension::AutoAddresses);
        let decls: Vec<(&'a VarDecl, bool)> = if self.pous.contains_key(key) {
            // Its own and what it inherits (Ed.3 6.6.5.5.2): an instance
            // of a derived type has its base's variables too.
            std::iter::once(key.to_string())
                .chain(self.ancestors(key))
                .filter_map(|k| self.pous.get(&k).copied())
                .flat_map(|pou| {
                    // An output's too, a structure with `*` components
                    // (Ed.3 6.4.4.8 excludes only VAR_INPUT, VAR_IN_OUT
                    // and VAR_TEMP); not one at its own address. With
                    // auto-addresses a block's input's too, as TwinCAT's.
                    let block = matches!(pou.kind, PouKind::FunctionBlock | PouKind::Class);
                    pou.var_blocks.iter().flat_map(move |b| {
                        let out = b.kind == VarKind::Output || (inputs && block && b.kind == VarKind::Input);
                        b.decls
                            .iter()
                            .filter(move |d| b.kind == VarKind::Var || (out && d.location.is_none()))
                            .map(move |d| (d, out))
                    })
                })
                .collect()
        } else if let Some(TypeDef::Struct { fields, .. }) = self.types.get(key).map(|t| &t.def) {
            fields.iter().map(|d| (d, false)).collect()
        } else {
            Vec::new()
        };
        self.partly_visiting.push(key.to_string());
        let mut out = Vec::new();
        for (d, output) in decls {
            let ty = self.resolve_spec(&d.ty, false);
            if output && !matches!(ty, Ty::Struct(_)) {
                continue;
            }
            for n in &d.names {
                if let Some(loc) = d.location.as_ref().filter(|l| l.is_partly()) {
                    let area = loc.area().unwrap_or('I');
                    out.push(Partly { path: vec![n.text.clone()], area, ty: ty.clone() });
                } else if let Ty::Fb(k) | Ty::Struct(k) = &ty {
                    for mut inner in self.partly_of(&k.clone()) {
                        inner.path.insert(0, n.text.clone());
                        out.push(inner);
                    }
                }
            }
        }
        self.partly_visiting.pop();
        self.partly_cache.insert(key.to_string(), out.clone());
        out
    }

    /// An initial value of the POU's variable declared `at` (its place
    /// among the POU's declarations, its section), which may be worked
    /// out as the variable is set up (initial-expressions): recorded for
    /// the generator, and with the extension each of the POU's variables
    /// it names checked to be set up before it - E0036. An instance sets up its variables in the
    /// order declared, once, as it is set up; its VAR_TEMPs at each run,
    /// after; its in-outs are bound by each call. A FUNCTION or method
    /// is given its parameters first, then sets up its variables in
    /// order, at each call.
    fn init_reads(&mut self, init: &Init, at: (usize, VarKind), kind: PouKind, order: &SetUpOrder) {
        let fn_like = matches!(kind, PouKind::Function | PouKind::Method);
        let what = match kind {
            PouKind::Program => "program",
            PouKind::Class => "class",
            _ => "block",
        };
        let mut leaves = Vec::new();
        init_leaves(init, &mut leaves);
        for e in leaves {
            self.out.init_exprs.insert(e.span);
            if !self.options.has(Extension::InitialExpressions) {
                continue;
            }
            let mut names = Vec::new();
            names_read(e, &mut names);
            for id in names {
                let Some(&(pos, k, constant)) = order.get(&upper(&id.text)) else { continue };
                let why = match k {
                    // Worked out by the compiler, wherever declared.
                    _ if constant => None,
                    VarKind::External | VarKind::Global => None,
                    VarKind::Input | VarKind::InOut | VarKind::Output if fn_like => None,
                    VarKind::InOut => {
                        Some(format!("'{}' is an in-out, bound to a variable only as the {what} is called", id.text))
                    }
                    VarKind::Temp if !fn_like && at.1 != VarKind::Temp => {
                        Some(format!("'{}' is a VAR_TEMP, set up at each run of the {what}, after this", id.text))
                    }
                    // A VAR_TEMP's, at each run: the instance is set up.
                    _ if !fn_like && at.1 == VarKind::Temp && k != VarKind::Temp => None,
                    _ if pos == at.0 => Some(format!("'{}' is set up by this declaration", id.text)),
                    _ if pos > at.0 => Some(format!("'{}' is declared after this variable", id.text)),
                    _ => None,
                };
                if let Some(why) = why {
                    self.error(
                        Code::InitialValueOrder,
                        id.span,
                        format!(
                            "{why}: an initial value reads what is set up before it, in the order declared \
                             (initial-expressions)"
                        ),
                    );
                }
            }
        }
    }

    fn check_global_block(&mut self, b: &VarBlock) {
        self.check_qualifiers(b, false);
        self.locals.clear();
        // Globals see each other, for constants in initial values.
        for d in &b.decls {
            let ty = self.resolve_spec(&d.ty, true);
            self.out.decls.insert(d.span, ty.clone());
            self.check_location(b, d, &ty, None);
            self.check_reference_kept(b, d, &ty);
            for n in &d.names {
                if let Some(why) = reserved_name(&n.text) {
                    self.error(
                        Code::ReservedName,
                        n.span,
                        format!("'{}' is reserved: it names {why} (Ed.3 6.1.3); choose another name", n.text),
                    );
                }
                self.check_not_type_name(n);
                self.locals.insert(upper(&n.text), Var { input: at_input(d), ..Var::of(ty.clone(), b.constant) });
            }
        }
        for d in &b.decls {
            if let Some(init) = &d.init {
                let t = self.resolve_spec(&d.ty, false);
                if !b.constant {
                    self.global_init_reads(init);
                }
                self.init_view_on = !b.constant;
                self.check_init(init, &t);
                self.init_view_on = false;
            }
            for n in &d.names {
                self.init_globals.1.insert(upper(&n.text));
            }
        }
    }

    /// A global's initial value, which may be worked out as it is set up
    /// (initial-expressions): recorded for the generator, and with the
    /// extension each global of the list it names checked to be set up
    /// before it - E0036.
    fn global_init_reads(&mut self, init: &Init) {
        let mut leaves = Vec::new();
        init_leaves(init, &mut leaves);
        for e in leaves {
            self.out.init_exprs.insert(e.span);
            if !self.options.has(Extension::InitialExpressions) {
                continue;
            }
            let mut names = Vec::new();
            names_read(e, &mut names);
            for id in names {
                let k = upper(&id.text);
                if self.init_globals.0.contains(&k) && !self.init_globals.1.contains(&k) {
                    self.error(
                        Code::InitialValueOrder,
                        id.span,
                        format!(
                            "'{}' is declared after this global, and set up after it: an initial value reads what \
                             is set up before it, in the order declared (initial-expressions)",
                            id.text
                        ),
                    );
                }
            }
        }
    }

    fn check_configuration(&mut self, c: &Configuration) {
        // Its globals are set up after the top-level ones, its resources'
        // after its own (initial-expressions).
        let names = |bs: &[VarBlock]| -> HashSet<String> {
            bs.iter().flat_map(|b| &b.decls).flat_map(|d| &d.names).map(|n| upper(&n.text)).collect()
        };
        let top = std::mem::take(&mut self.init_globals);
        let top_view = std::mem::take(&mut self.init_view);
        let own = names(&c.globals);
        self.init_globals = (own.clone(), HashSet::new());
        let scope = self.configs.iter().find(|s| s.name == upper(&c.name.text));
        let config_view: HashMap<String, (&'a VarDecl, bool)> = self
            .top_globals
            .iter()
            .chain(scope.into_iter().flat_map(|s| &s.globals))
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        let resource_views: Vec<HashMap<String, (&'a VarDecl, bool)>> = scope
            .map(|s| {
                s.resources
                    .iter()
                    .map(|r| {
                        let mut v = config_view.clone();
                        v.extend(r.globals.iter().map(|(k, d)| (k.clone(), *d)));
                        v
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.init_view = config_view;
        for b in &c.globals {
            self.check_global_block(b);
        }
        // program-instances: a PROGRAM named as an instance has one, so
        // a configuration declares at most one of it (program_inst.rs).
        let mut runs: HashMap<String, Span> = HashMap::new();
        for p in c.resources.iter().flat_map(|r| &r.programs) {
            let key = upper(&p.program_type.text);
            let Some(prg) = key.strip_prefix(crate::program_inst::RUN) else { continue };
            if runs.insert(key.clone(), p.name.span).is_some() {
                self.error(
                    Code::BadCall,
                    p.name.span,
                    format!(
                        "PROGRAM {prg} is one instance, named by its name (program-instances), as in CODESYS: the \
                         configuration declares it once"
                    ),
                );
            }
        }
        for (i, r) in c.resources.iter().enumerate() {
            self.init_globals = (own.union(&names(&r.globals)).cloned().collect(), own.clone());
            self.init_view = resource_views.get(i).cloned().unwrap_or_default();
            for b in &r.globals {
                self.check_global_block(b);
            }
            // The configuration's and the resource's globals: what TASK
            // parameters and program connections name.
            self.locals.clear();
            for b in c.globals.iter().chain(&r.globals) {
                for d in &b.decls {
                    let ty = self.resolve_spec(&d.ty, false);
                    for n in &d.names {
                        self.locals
                            .insert(upper(&n.text), Var { input: at_input(d), ..Var::of(ty.clone(), b.constant) });
                    }
                }
            }
            let resource = r.name.as_ref().map(|n| upper(&n.text));
            let mut tasks: HashMap<String, Span> = HashMap::new();
            for t in &r.tasks {
                if tasks.insert(upper(&t.name.text), t.name.span).is_some() {
                    self.error(Code::Duplicate, t.name.span, format!("task '{}' is declared twice", t.name.text));
                }
                for a in &t.params {
                    let Arg::Input(name, value) = a else {
                        self.error(Code::BadCall, t.span, "a TASK takes SINGLE, INTERVAL and PRIORITY by name");
                        continue;
                    };
                    let want = match upper(&name.text).as_str() {
                        "SINGLE" => Ty::Elem(Elem::Bool),
                        "INTERVAL" => Ty::Elem(Elem::Time),
                        "PRIORITY" => {
                            // Ed.3 6.8.2, Task_Init: an Unsigned_Int.
                            if !matches!(&value.kind, ExprKind::Literal(l) if l.kind == LiteralKind::Int && !l.negative)
                            {
                                self.error(
                                    Code::BadCall,
                                    value.span,
                                    "a TASK's PRIORITY is an unsigned integer literal (Ed.3 6.8.2, Task_Init)",
                                );
                                continue;
                            }
                            Ty::Elem(Elem::Uint)
                        }
                        _ => {
                            self.error(
                                Code::BadCall,
                                name.span,
                                format!("a TASK has no parameter '{}': SINGLE, INTERVAL, PRIORITY", name.text),
                            );
                            continue;
                        }
                    };
                    // SINGLE and INTERVAL are a Data_Source: a constant, a
                    // global or one field of one, a program's output, an
                    // address.
                    let got = match self.program_output(value, r) {
                        Some(t) => t,
                        None => {
                            if want != Ty::Elem(Elem::Uint) && !self.connection_place(value, true, resource.as_deref())
                            {
                                self.error(
                                    Code::BadCall,
                                    value.span,
                                    "a TASK's SINGLE or INTERVAL is a constant, a global variable or one field of one, a program's output (P.OUT), or an address (Ed.3 6.8.2, Data_Source)",
                                );
                                continue;
                            }
                            // `R.g`, this resource's own `g`.
                            let own = {
                                let shadowed = |n: &str| self.locals.contains_key(n);
                                crate::own_resource_access(value, resource.as_deref(), &shadowed)
                            };
                            self.expr(own.as_ref().unwrap_or(value))
                        }
                    };
                    self.coerce(&got, &want, value.span);
                }
            }
            // A program's connections (Ed.3 6.8.2, Figure 15): its inputs
            // given and its outputs taken by name, from and to the
            // configuration's and the resource's globals, addresses and
            // literals - checked as a function block call's.
            let mut instances: HashMap<String, Span> = HashMap::new();
            for p in &r.programs {
                if instances.insert(upper(&p.name.text), p.name.span).is_some() {
                    self.error(
                        Code::Duplicate,
                        p.name.span,
                        format!("program instance '{}' is declared twice", p.name.text),
                    );
                }
                if let Some(t) = &p.task
                    && !tasks.contains_key(&upper(&t.text))
                {
                    self.error(Code::UnknownName, t.span, format!("no task '{}' in this resource", t.text));
                }
                // What a connection may name (Ed.3 6.8.2, Prog_Cnxn): a
                // constant, an enumerated value, a global or one field of
                // one, or an address; an output only the last two.
                // `fb1 WITH t2` (Ed.3 6.8.2 e, g): the block run by a task
                // of its own, apart from its program's evaluation, its
                // inputs and outputs kept consistent between the two.
                // Not built, by decision (2026-11-13, florin): no vendor
                // has it (docs/dependencies.md).
                for (fb, task) in &p.fb_tasks {
                    self.error(
                        Code::NotYetSupported,
                        fb.span,
                        format!(
                            "'{} WITH {}' gives a function block instance a task of its own (Ed.3 6.8.2), which iecf \
                             does not compile: the block runs where its program calls it; to run it at another rate, \
                             make it a PROGRAM on that task",
                            fb.text, task.text
                        ),
                    );
                }
                let resource = r.name.as_ref().map(|n| upper(&n.text));
                let mut placed = true;
                for a in &p.args {
                    let (e, source) = match a {
                        Arg::Input(_, e) => (e, true),
                        Arg::Output { target, .. } => (target, false),
                        Arg::Positional(_) => continue,
                    };
                    if !self.connection_place(e, source, resource.as_deref()) {
                        placed = false;
                        // `R2.g` written in R1.
                        let mut root = e;
                        while let ExprKind::Member(b, _) = &root.kind {
                            root = b;
                        }
                        if let ExprKind::Name(n) = &root.kind
                            && !self.locals.contains_key(&upper(&n.text))
                            && c.resources
                                .iter()
                                .any(|o| o.name.as_ref().is_some_and(|x| x.text.eq_ignore_ascii_case(&n.text)))
                        {
                            self.error(
                                Code::BadCall,
                                e.span,
                                format!(
                                    "'{}' is another resource: a connection names the globals of its own resource and of \
                                     the configuration, as a global's scope is the resource that declares it (Ed.3 6.8.1)",
                                    n.text
                                ),
                            );
                            continue;
                        }
                        let what = if source {
                            "a program's input is connected to a constant, an enumerated value, a global variable or one field of one, or an address (Ed.3 6.8.2, Prog_Data_Source)"
                        } else {
                            "a program's output is connected to a global variable or one field of one, or an address (Ed.3 6.8.2, Data_Sink)"
                        };
                        self.error(Code::BadCall, e.span, what);
                    }
                }
                // A program instance declared RETAIN keeps its variables
                // of sections neither RETAIN nor NON_RETAIN (Ed.3
                // 6.5.6.2). A reference among them is kept as it is, and
                // warned of (W0006), as CODESYS and TwinCAT do a pointer
                // in retained memory (decided 2026-11-13, florin); an
                // interface is set again at every start.
                if p.retain == Some(Retain::Retain)
                    && let Some(pou) = self.pous.get(&upper(&p.program_type.text)).copied()
                    && pou.kind == PouKind::Program
                {
                    for b in pou.var_blocks.iter().filter(|b| {
                        b.retain.is_none()
                            && !b.constant
                            && matches!(b.kind, VarKind::Var | VarKind::Input | VarKind::Output)
                    }) {
                        for d in &b.decls {
                            let ty = self.resolve_spec(&d.ty, false);
                            if matches!(ty, Ty::Fb(_)) || !self.holds_ref(&ty, 0) {
                                continue;
                            }
                            let name = d.names.first().map_or("", |n| n.text.as_str());
                            if self.holds_pointer(&ty, 0) {
                                self.retained_ptrs.push(self.diags.len());
                            }
                            let message = if matches!(ty, Ty::Itf(_)) {
                                format!(
                                    "program instance '{}' is RETAIN, but '{name}' of PROGRAM {} is an interface, which is \
                                     not kept: it is set to its initial value at every start",
                                    p.name.text, p.program_type.text
                                )
                            } else {
                                format!(
                                    "program instance '{}' is RETAIN and keeps '{name}' of PROGRAM {}, which holds a \
                                     reference: it is valid after a restart only while what it references is where it \
                                     was; declare it VAR NON_RETAIN to have it set again",
                                    p.name.text, p.program_type.text
                                )
                            };
                            self.error(Code::KeptReference, p.name.span, message);
                        }
                    }
                }
                match self.pous.get(&upper(&p.program_type.text)) {
                    // A connection that names no place was reported.
                    Some(pou) if pou.kind == PouKind::Program && !placed => {}
                    Some(pou) if pou.kind == PouKind::Program => {
                        // `R.g` names this resource's own `g` (Ed.3
                        // 6.8.2, Global_Var_Access).
                        let args: Vec<Arg> = {
                            let shadowed = |n: &str| self.locals.contains_key(n);
                            let own = |e: &Expr| {
                                crate::own_resource_access(e, resource.as_deref(), &shadowed)
                                    .unwrap_or_else(|| e.clone())
                            };
                            p.args
                                .iter()
                                .map(|a| match a {
                                    Arg::Input(n, e) => Arg::Input(n.clone(), own(e)),
                                    Arg::Output { not, name, target } => {
                                        Arg::Output { not: *not, name: name.clone(), target: own(target) }
                                    }
                                    Arg::Positional(e) => Arg::Positional(e.clone()),
                                })
                                .collect()
                        };
                        self.call_args(&upper(&p.program_type.text), Callee::Program, &args, p.span);
                    }
                    Some(pou) => self.error(
                        Code::BadCall,
                        p.program_type.span,
                        format!("'{}' is a {:?}; a resource runs PROGRAMs", p.program_type.text, pou.kind),
                    ),
                    None => self.error(
                        Code::UnknownName,
                        p.program_type.span,
                        format!("no PROGRAM '{}'", p.program_type.text),
                    ),
                }
            }
        }
        self.check_configuration_inits(c);
        self.init_globals = top;
        self.init_view = top_view;
    }

    /// VAR_CONFIG (Ed.3 6.8.2) of a configuration: its program instances
    /// are the resources' PROGRAMs, under the resource's name if it has
    /// one.
    fn check_configuration_inits(&mut self, c: &Configuration) {
        self.locals.clear();
        for b in &c.globals {
            for d in &b.decls {
                let ty = self.resolve_spec(&d.ty, false);
                for n in &d.names {
                    self.locals.insert(upper(&n.text), Var { input: at_input(d), ..Var::of(ty.clone(), b.constant) });
                }
            }
        }
        let mut instances = Vec::new();
        for r in &c.resources {
            for p in &r.programs {
                let mut prefix: Vec<String> = r.name.iter().map(|n| n.text.clone()).collect();
                prefix.push(p.name.text.clone());
                instances.push(ProgInstance { prefix, program: upper(&p.program_type.text), span: p.name.span });
            }
        }
        let named = c.resources.iter().any(|r| r.name.is_some());
        let labels: &[&str] = if named { &["resource", "program instance"] } else { &["program instance"] };
        let entries: Vec<&ConfigInit> = c.config_inits.iter().collect();
        self.check_config_inits(&entries, &instances, labels);
        self.check_accesses(&c.accesses, Some(c), None);
    }

    /// Each entry names a variable of a program instance and gives it a
    /// location, an initial value, or both; every `*` address of every
    /// program instance gets its location. `labels` name the parts of an
    /// instance's prefix, for messages.
    fn check_config_inits(&mut self, entries: &[&ConfigInit], instances: &[ProgInstance], labels: &[&str]) {
        let mut given: HashMap<String, Span> = HashMap::new();
        let mut located: HashSet<String> = HashSet::new();
        for e in entries {
            let key = e.path.iter().map(|i| upper(&i.text)).collect::<Vec<_>>().join(".");
            if given.insert(key.clone(), e.span).is_some() {
                let path = e.path.iter().map(|i| i.text.as_str()).collect::<Vec<_>>().join(".");
                self.error(Code::Duplicate, e.span, format!("'{path}' has two VAR_CONFIG entries"));
                continue;
            }
            if self.check_config_init(e, instances, labels) {
                located.insert(key);
            }
        }
        for inst in instances {
            if !self.pous.get(&inst.program).is_some_and(|pou| pou.kind == PouKind::Program) {
                continue;
            }
            let mut placed = 0;
            for leaf in self.partly_of(&inst.program) {
                let path = inst.prefix.iter().chain(&leaf.path).cloned().collect::<Vec<_>>().join(".");
                if !located.contains(&upper(&path)) && self.options.has(Extension::AutoAddresses) {
                    // auto-addresses: placed by iecf.
                    let full = inst.prefix.iter().chain(&leaf.path).map(|s| upper(s)).collect();
                    self.out.placed_paths.push((full, leaf.area));
                    placed += 1;
                } else if !located.contains(&upper(&path)) {
                    self.error(
                        Code::UnconfiguredLocation,
                        inst.span,
                        format!(
                            "'{path}' is declared AT %{}* and VAR_CONFIG gives it no address: add `{path} AT %{}...: {};`",
                            leaf.area, leaf.area, leaf.ty
                        ),
                    );
                }
            }
            if placed > 0 {
                let name = Ident { text: inst.prefix.join("."), span: inst.span };
                self.placed_warning(inst.span, std::slice::from_ref(&name), placed);
            }
        }
    }

    /// W0015: `n` of `names`' `*` addresses no VAR_CONFIG gives, placed
    /// by iecf (auto-addresses).
    fn placed_warning(&mut self, at: Span, names: &[Ident], n: usize) {
        let who = names.iter().map(|i| i.text.as_str()).collect::<Vec<_>>().join(", ");
        let (what, them) =
            if n == 1 { ("a `*` address".to_string(), "it") } else { (format!("{n} `*` addresses"), "them") };
        self.error(
            Code::PlacedAddress,
            at,
            format!(
                "'{who}' has {what} no VAR_CONFIG gives: iecf places {them} in the image, as TwinCAT does \
                 (--extension auto-addresses); the symbol table's \"partly\" says where, for the platform to \
                 link {them}"
            ),
        );
    }

    /// Checks one VAR_CONFIG entry; true if it completes a `*` address.
    fn check_config_init(&mut self, e: &ConfigInit, instances: &[ProgInstance], labels: &[&str]) -> bool {
        let matches = |inst: &ProgInstance, depth: usize| {
            inst.prefix.len() >= depth
                && e.path.len() >= depth
                && inst.prefix[..depth].iter().zip(&e.path[..depth]).all(|(a, b)| b.is(a))
        };
        let Some(inst) = instances.iter().find(|i| matches(i, i.prefix.len())) else {
            // The first name that leads nowhere.
            let depth = (0..labels.len()).find(|&d| !instances.iter().any(|i| matches(i, d + 1))).unwrap_or(0);
            match e.path.get(depth) {
                Some(id) => self.error(
                    Code::UnknownName,
                    id.span,
                    format!("no {} '{}': the path starts with {}", labels[depth], id.text, labels.join(", then ")),
                ),
                None => self.error(
                    Code::BadConfigEntry,
                    e.span,
                    format!("the path names {}, then a variable in it", labels.join(", then ")),
                ),
            }
            return false;
        };
        let mut segs = e.path[inst.prefix.len()..].iter();
        let prog_name = inst.prefix.last().cloned().unwrap_or_default();
        let program = inst.program.clone();
        let rest: Vec<&Ident> = segs.by_ref().collect();
        if rest.is_empty() {
            self.error(
                Code::BadConfigEntry,
                e.span,
                format!("'{prog_name}' is a program instance: VAR_CONFIG names a variable inside it"),
            );
            return false;
        }
        let path = e.path.iter().map(|i| i.text.as_str()).collect::<Vec<_>>().join(".");
        let mut container = program;
        let mut target: Option<(Option<&'a VarDecl>, Ty, Option<VarKind>, bool)> = None;
        for (i, id) in rest.iter().enumerate() {
            // A POU's own variables, then those it inherits (Ed.3 6.6.5.5.2).
            let in_pou = std::iter::once(container.clone()).chain(self.ancestors(&container)).find_map(|k| {
                self.pous.get(&k).copied()?.var_blocks.iter().find_map(|b| {
                    b.decls
                        .iter()
                        .find(|d| d.names.iter().any(|n| n.is(&id.text)))
                        .map(|d| (d, Some(b.kind), b.constant))
                })
            });
            let found = if self.pous.contains_key(&container) {
                in_pou.map(|(d, k, c)| (Some(d), self.resolve_spec(&d.ty, false), k, c))
            } else if let Some(TypeDef::Struct { fields, .. }) = self.types.get(&container).map(|t| &t.def) {
                let d = fields.iter().find(|d| d.names.iter().any(|n| n.is(&id.text)));
                d.map(|d| (Some(d), self.resolve_spec(&d.ty, false), None, false))
            } else if let Some(params) = std_fb(&container) {
                // A standard block's input or output (Ed.3 Tables 43-46).
                params.into_iter().find(|p| id.is(p.name)).map(|p| {
                    let kind = match p.dir {
                        Dir::Input => VarKind::Input,
                        Dir::Output => VarKind::Output,
                        Dir::InOut => VarKind::InOut,
                    };
                    (None, p.ty, Some(kind), false)
                })
            } else {
                None
            };
            let Some(found) = found else {
                if std_fb(&container).is_some() {
                    let message = format!("{container} has no input or output '{}'", id.text);
                    self.error(Code::UnknownName, id.span, message);
                    return false;
                }
                if !self.pous.contains_key(&container) && !self.types.contains_key(&container) {
                    return false; // reported where the type is declared or used
                }
                self.error(Code::UnknownName, id.span, format!("{container} has no variable '{}'", id.text));
                return false;
            };
            if i + 1 < rest.len() {
                match found.1.clone() {
                    Ty::Fb(k) | Ty::Struct(k) => container = upper(&k),
                    Ty::Unknown => return false,
                    t => {
                        self.error(
                            Code::UnknownName,
                            rest[i + 1].span,
                            format!("'{}' is {t}: it has no parts to name", id.text),
                        );
                        return false;
                    }
                }
            }
            target = Some(found);
        }
        let Some((decl, declared, kind, constant)) = target else { return false };
        let written = self.resolve_spec(&e.ty, true);
        if !declared.is_unknown() && !written.is_unknown() && declared != written {
            self.error(
                Code::TypeMismatch,
                e.ty.span(),
                format!("'{path}' is declared {declared}: VAR_CONFIG repeats its type, not {written}"),
            );
        }
        // An address given to a `*` variable, even a wrong one, is not
        // also reported missing: one error per mistake.
        let location = decl.and_then(|d| d.location.as_ref());
        let completes = e.location.is_some() && location.is_some_and(|d| d.is_partly());
        if let Some(loc) = &e.location {
            match location {
                _ if loc.is_partly() || loc.is_relative() => self.error(
                    Code::BadConfigEntry,
                    loc.span,
                    format!("VAR_CONFIG gives the complete address, as %IX0.0, not {}", loc.text),
                ),
                Some(d) if d.is_partly() && d.area() != loc.area() => self.error(
                    Code::BadConfigEntry,
                    loc.span,
                    format!("'{path}' is declared AT {}: its address is a %{} one", d.text, d.area().unwrap_or('?')),
                ),
                Some(d) if d.is_partly() => self.check_location_size(loc, &declared),
                Some(d) => self.error(
                    Code::BadConfigEntry,
                    loc.span,
                    format!("'{path}' is declared AT {}: VAR_CONFIG gives addresses only to `*` ones", d.text),
                ),
                None => self.error(
                    Code::BadConfigEntry,
                    loc.span,
                    format!("'{path}' is not declared AT %I*, %Q* or %M*: VAR_CONFIG gives addresses only to those"),
                ),
            }
        }
        if let Some(init) = &e.init {
            let refused = match kind {
                Some(VarKind::Temp) => Some("VAR_TEMP"),
                Some(VarKind::External) => Some("VAR_EXTERNAL"),
                Some(VarKind::InOut) => Some("VAR_IN_OUT"),
                _ if constant => Some("CONSTANT"),
                _ => None,
            };
            if let Some(what) = refused {
                self.error(
                    Code::BadConfigEntry,
                    e.span,
                    format!("'{path}' is {what}: it takes no instance-specific initial value (Ed.3 6.8.2)"),
                );
            } else {
                self.check_init(init, &declared);
            }
        }
        completes
    }

    // ---- statements -----------------------------------------------

    fn stmts(&mut self, body: &[Stmt]) {
        // A body's own list (a POU's, an action's): its labels, each
        // once (jump-labels).
        if self.labels.is_empty() && self.options.has(Extension::JumpLabels) {
            let mut all = Vec::new();
            labels_in(body, &mut all);
            let mut seen = HashSet::new();
            for (name, at) in &all {
                if !seen.insert(name.clone()) {
                    self.error(Code::Duplicate, *at, format!("the label {name} is declared twice in this body"));
                }
            }
            self.all_labels = all;
        }
        let here = body
            .iter()
            .filter_map(|s| match &s.kind {
                StmtKind::Label(id) => Some((upper(&id.text), id.span)),
                _ => None,
            })
            .collect();
        self.labels.push(here);
        for s in body {
            self.stmt(s);
        }
        self.labels.pop();
    }

    /// `name:` and `JMP name;` (jump-labels): a JMP goes to a label of
    /// its own statement list or of one around it, in the same body -
    /// never into a loop, an IF or a CASE it is not in.
    fn jump(&mut self, s: &Stmt) {
        if !matches!(s.kind, StmtKind::Label(_) | StmtKind::Jmp(_)) {
            return;
        }
        if !self.options.has(Extension::JumpLabels) {
            let what = if matches!(s.kind, StmtKind::Jmp(_)) { "JMP" } else { "a label" };
            self.error(
                Code::UnexpectedToken,
                s.span,
                format!(
                    "{what} is Instruction List's (Ed.3 7.2), not Structured Text's (7.3): use IF, a loop, EXIT or \
                     RETURN; CODESYS and TwinCAT jump in ST, --extension jump-labels"
                ),
            );
            return;
        }
        let StmtKind::Jmp(id) = &s.kind else { return };
        let name = upper(&id.text);
        let target = self.labels.iter().rev().flat_map(|l| l.iter()).find(|(n, _)| *n == name).map(|(_, at)| *at);
        match target {
            Some(at) => {
                self.out.jumps.insert(s.span, at);
            }
            None if self.all_labels.iter().any(|(n, _)| *n == name) => self.error(
                Code::LoopControlOutsideLoop,
                id.span,
                format!(
                    "JMP {} goes into a loop, an IF or a CASE it is not in: a JMP goes to a label of its own \
                     statement list or of one around it",
                    id.text
                ),
            ),
            None => self.error(Code::UnknownName, id.span, format!("no label {} in this body", id.text)),
        }
    }

    fn stmt(&mut self, s: &Stmt) {
        match &s.kind {
            StmtKind::Assign { target, value } if self.property_set(target, value, s.span) => {}
            StmtKind::Assign { target, value } => {
                let want = self.place(target);
                self.new_ok = dynamic::is_call(value, "__NEW");
                let got = self.expr(value);
                self.new_ok = false;
                // codesys-oo: an instance is copied from one of its own
                // type, as CODESYS's byte copy; never a derived one into a
                // base, whose part and methods it would cut.
                let same = |c: &Self, got: &Ty| {
                    matches!(&want, Ty::Fb(_)) && c.options.has(Extension::CodesysOo) && *got == want
                };
                if let Some((t, held)) = self.object_in(&want)
                    && !same(self, &got)
                {
                    let what = if held {
                        format!("this value holds an instance of {t}, a class or a block with methods, so it")
                    } else {
                        format!("an instance of {t}, a class or a block with methods,")
                    };
                    self.error(Code::BadObject, s.span, format!("{what} is not copied (OO.md D11)"));
                    return;
                }
                if got == Ty::Void {
                    self.error(Code::BadCall, value.span, "this call gives no value to assign");
                } else if want == Ty::Void {
                    // Reported by place(): nothing to assign to.
                } else {
                    self.coerce(&got, &want, value.span);
                    if matches!(want, Ty::Pointer(_)) {
                        self.pointer_kept(target, value);
                    }
                }
            }
            StmtKind::Eval(e) => {
                self.expr(e);
                if !self.options.has(Extension::ExpressionStatements) {
                    self.error(
                        Code::UnexpectedToken,
                        e.span,
                        "an expression on its own is not a statement: assign it with ':=', or call a function or \
                         block; or --extension expression-statements",
                    );
                } else if makes_calls(e, &self.out.prop_reads) {
                    self.error(
                        Code::ExpressionStatement,
                        e.span,
                        "an expression on its own, its value unused: its calls are made, as TwinCAT makes them \
                         (--extension expression-statements; CODESYS warns C0139); Ed.3 has no such statement: \
                         assign its value, or call the method on its own",
                    );
                } else {
                    self.error(
                        Code::ExpressionStatement,
                        e.span,
                        "an expression on its own with no call has no effect: nothing is done (--extension \
                         expression-statements; CODESYS warns C0139, \"has no effect\"); Ed.3 has no such \
                         statement: remove it",
                    );
                }
            }
            StmtKind::Call(e) => {
                self.delete_ok = dynamic::is_call(e, "__DELETE");
                self.expr(e);
                self.delete_ok = false;
            }
            StmtKind::AssignAttempt { target, value } => self.assign_attempt(target, value, s.span),
            StmtKind::If { branches, else_body } => {
                for (cond, body) in branches {
                    self.condition(cond);
                    self.stmts(body);
                }
                if let Some(b) = else_body {
                    self.stmts(b);
                }
            }
            StmtKind::Case { selector, arms, else_body } => {
                // A constant selector, `CASE 3 OF`: compared as an LINT.
                let sel = match self.expr(selector) {
                    Ty::IntLit(_) => Ty::Elem(Elem::Lint),
                    t => t,
                };
                // Ed.3 7.3.3.3.3: the selector is "of elementary data
                // type", or an enumeration, the labels constants it
                // "shall be able to be compared with".
                let ok = sel.is_unknown() || sel.is_int() || matches!(sel, Ty::Enum(_) | Ty::Elem(_) | Ty::Str { .. });
                if !ok {
                    self.error(
                        Code::OperandTypes,
                        selector.span,
                        format!("CASE selects on a value of an elementary type or an enumeration, not {sel}"),
                    );
                }
                for arm in arms {
                    for label in &arm.labels {
                        match label {
                            CaseLabel::Value(e) => self.case_label(e, &sel, ok),
                            CaseLabel::Range(lo, hi) => {
                                for e in [lo, hi] {
                                    self.case_label(e, &sel, ok);
                                }
                            }
                        }
                    }
                    self.stmts(&arm.body);
                }
                if ok {
                    self.case_covered(arms, &sel);
                }
                if let Some(b) = else_body {
                    self.stmts(b);
                }
            }
            StmtKind::For { var, from, to, by, body } => {
                let control = Expr { kind: ExprKind::Name(var.clone()), span: var.span };
                let t = self.place(&control);
                if !t.is_unknown() && !t.is_int() {
                    self.error(Code::OperandTypes, var.span, format!("a FOR variable is an integer, not {t}"));
                }
                for e in [Some(from), Some(to), by.as_ref()].into_iter().flatten() {
                    let et = self.expr(e);
                    self.coerce(&et, &t, e.span);
                }
                self.for_unaltered(var, from, to, body);
                self.loop_depth += 1;
                self.stmts(body);
                self.loop_depth -= 1;
            }
            StmtKind::While { cond, body } => {
                self.condition(cond);
                self.loop_depth += 1;
                self.stmts(body);
                self.loop_depth -= 1;
            }
            StmtKind::Repeat { body, until } => {
                self.loop_depth += 1;
                self.stmts(body);
                self.loop_depth -= 1;
                self.condition(until);
            }
            StmtKind::Label(_) | StmtKind::Jmp(_) => self.jump(s),
            StmtKind::Exit | StmtKind::Continue => {
                if self.loop_depth == 0 {
                    let which = if s.kind == StmtKind::Exit { "EXIT" } else { "CONTINUE" };
                    self.error(
                        Code::LoopControlOutsideLoop,
                        s.span,
                        format!("{which} is outside any FOR, WHILE or REPEAT"),
                    );
                }
            }
            StmtKind::RefAssign { target, value } => {
                if !self.options.has(Extension::ReferenceTo) {
                    self.error(
                        Code::UnexpectedToken,
                        s.span,
                        "REF= is CODESYS's, not IEC 61131-3: write r := REF(x) for a REF_TO, or --extension reference-to",
                    );
                    self.expr(target);
                    self.expr(value);
                    return;
                }
                match self.raw_expr(target) {
                    Ty::Reference(to) => {
                        // Written through it later: counted as written.
                        self.place_depth += 1;
                        let kept = self.inout_kept_by_ref(target, value);
                        self.bind_reference(&to, value, true);
                        self.ref_kept_inout = false;
                        if let Some(why) = kept
                            && matches!(self.out.refs.get(&value.span), Some(crate::RefUse::Bind))
                        {
                            self.kept_inouts.entry((self.pou_key.clone(), why.0)).or_insert(why.1);
                        }
                        self.place_depth -= 1;
                    }
                    Ty::Unknown => {}
                    other => {
                        self.error(Code::TypeMismatch, target.span, format!("REF= binds a REFERENCE TO, not {other}"));
                        self.expr(value);
                    }
                }
            }
            StmtKind::Return | StmtKind::Empty => {}
        }
    }

    /// Ed.3 7.3.3.4.2: the control variable, initial value and final
    /// value "shall not be altered by any of the repeated statements".
    /// What the body assigns - `:=`, `?=`, `REF=`, a call's `=>`, an
    /// inner FOR's variable - is E0015 where it is the control variable
    /// or a variable the two values read through their operators and
    /// indices, or a part of one, or holds one. What a call changes
    /// through an in-out, an external or a reference is not seen, nor a
    /// call's argument in the values (`TO UPPER_BOUND(v, 1)`).
    fn for_unaltered(&mut self, var: &Ident, from: &Expr, to: &Expr, body: &[Stmt]) {
        let mut watched = vec![(vec![Some(upper(&var.text))], "the FOR's control variable")];
        for (e, what) in [(from, "what the FOR's initial value reads"), (to, "what the FOR's final value reads")] {
            let mut places = Vec::new();
            value_places(e, &mut places);
            watched.extend(places.into_iter().map(|p| (p, what)));
        }
        let mut targets = Vec::new();
        body.iter().for_each(|st| stmt_targets(st, &mut targets));
        for (t, span) in targets {
            let hit = watched.iter().find(|(w, _)| w.iter().zip(&t).all(|(a, b)| a.is_some() && a == b));
            if let Some((_, what)) = hit {
                self.error(
                    Code::NotAssignable,
                    span,
                    format!("the loop's statements may not change {what} (Ed.3 7.3.3.4.2)"),
                );
            }
        }
    }

    fn condition(&mut self, e: &Expr) {
        let t = self.expr(e);
        if !t.is_unknown() && !t.is_bool() {
            self.error(Code::NotBool, e.span, format!("a condition is BOOL, not {t}"));
        }
    }

    // ---- conversions ----------------------------------------------

    /// Does a value of type `from` meet a place of type `to`? Reports
    /// E0013 or E0020 if not.
    /// `P1.OUT`, an output of a program instance of the resource `r`
    /// (Ed.3 6.8.2, Prog_Output_Access): its type. `None` for anything else.
    fn program_output(&mut self, e: &Expr, r: &Resource) -> Option<Ty> {
        let ExprKind::Member(b, m) = &e.kind else { return None };
        let ExprKind::Name(p) = &b.kind else { return None };
        if self.locals.contains_key(&upper(&p.text)) {
            return None;
        }
        let pc = r.programs.iter().find(|pc| pc.name.text.eq_ignore_ascii_case(&p.text))?;
        let pou = self.pous.get(&upper(&pc.program_type.text)).copied()?;
        let d = pou
            .var_blocks
            .iter()
            .filter(|b| b.kind == VarKind::Output)
            .flat_map(|b| &b.decls)
            .find(|d| d.names.iter().any(|n| n.text.eq_ignore_ascii_case(&m.text)))?;
        let t = self.resolve_spec(&d.ty, false);
        self.out.exprs.insert(e.span, t.clone());
        Some(t)
    }

    /// Whether `e` is what a program connection may name (Ed.3 6.8.2):
    /// Global_Var_Access - `(Resource_Name '.')? Global_Var_Name ('.'
    /// Struct_Elem_Name)?` - or a Direct_Variable; for an input
    /// (`source`) also a Constant (NULL among them) or an Enum_Value.
    fn connection_place(&self, e: &Expr, source: bool, resource: Option<&str>) -> bool {
        let global = |n: &Ident| self.locals.contains_key(&upper(&n.text));
        let is_resource = |x: &Expr| matches!(&x.kind, ExprKind::Name(n) if Some(upper(&n.text).as_str()) == resource);
        match &e.kind {
            ExprKind::DirectAddress(_) => true,
            ExprKind::Literal(_) | ExprKind::EnumValue { .. } => source,
            ExprKind::Unary(UnaryOp::Neg, x) => source && matches!(x.kind, ExprKind::Literal(_)),
            ExprKind::Name(n) if n.is("NULL") => source,
            ExprKind::Name(n) => {
                global(n) || (source && !self.enum_values.get(&upper(&n.text)).is_none_or(Vec::is_empty))
            }
            // R.g, g.x, R.g.x
            ExprKind::Member(b, m) => match &b.kind {
                ExprKind::Name(g) if global(g) => true,
                _ if is_resource(b) => self.locals.contains_key(&upper(&m.text)),
                ExprKind::Member(r, g) => is_resource(r) && global(g),
                _ => false,
            },
            _ => false,
        }
    }

    /// Whether the parameter `p` is a VAR_IN_OUT CONSTANT of a value's
    /// type - elementary, a STRING, an array of fixed bounds, a structure,
    /// a reference - which the in-out-constant extension gives any value
    /// of its type, as an input is given one (docs/extensions.md). One of
    /// an instance, an interface or an ARRAY[*] takes a variable, as any
    /// in-out does.
    fn takes_value(&self, p: &Param) -> bool {
        p.constant
            && p.dir == Dir::InOut
            && !matches!(&p.ty, Ty::Fb(_) | Ty::Itf(_) | Ty::Unknown)
            && !matches!(&p.ty, Ty::Array { dims, .. } if dims.iter().any(Option::is_none))
    }

    /// E0013 unless `t`, a variable given to the in-out `name` of type
    /// `want`, is of that type exactly: a STRING of its length, an array
    /// of its bounds (docs/behaviour/strings.md); or a structure that
    /// extends it (struct-extends).
    fn in_out_type(&mut self, name: &str, want: &Ty, t: &Ty, span: Span) {
        // A STRING declared without a length is a STRING[80] (docs/dependencies.md).
        fn norm(t: &Ty) -> Ty {
            match t {
                Ty::Str { wide, len } => Ty::Str { wide: *wide, len: Some(len.unwrap_or(80)) },
                Ty::Array { elem, dims } => Ty::Array { elem: Box::new(norm(elem)), dims: dims.clone() },
                t => t.clone(),
            }
        }
        if t.is_unknown()
            || want.is_unknown()
            || norm(t) == norm(want)
            // Named values: a variable of the base type.
            || matches!(want, Ty::Enum(k) if self.named_values(k).map(Ty::Elem).as_ref() == Some(t))
            // struct-extends: a structure extending `want`, at any depth,
            // is one, its base's fields first, bound as its base (as a
            // derived instance is to a block's in-out, Ed.3 6.6.8).
            || matches!((t, want), (Ty::Struct(d), Ty::Struct(b))
                if self.options.has(Extension::StructExtends) && self.struct_bases(d).iter().any(|a| a == b))
        {
            return;
        }
        self.error(Code::TypeMismatch, span, format!("in-out '{name}' is {want}: pass a {want} variable, not {t}"));
    }

    fn coerce(&mut self, from: &Ty, to: &Ty, span: Span) -> bool {
        // A type with named values takes what its base type takes (Ed.3
        // 6.4.4.3: "other constants can be assigned").
        let as_base = |c: &Self, t: &Ty| match t {
            Ty::Enum(k) => c.named_values(k).map(Ty::Elem),
            _ => None,
        };
        // any-input: any value, its type class kept for the generator.
        if let Ty::Struct(n) = to
            && n.eq_ignore_ascii_case(crate::any::ANY_TYPE)
            && from != to
            && !from.is_unknown()
        {
            let held = match from {
                Ty::IntLit(Some(v)) if i16::try_from(*v).is_ok() => Ty::Elem(Elem::Int),
                Ty::IntLit(Some(v)) if i32::try_from(*v).is_ok() => Ty::Elem(Elem::Dint),
                Ty::IntLit(_) => Ty::Elem(Elem::Lint),
                Ty::RealLit => Ty::Elem(Elem::Lreal),
                t => t.clone(),
            };
            let class = type_class(&held);
            let k = crate::any::CLASSES.iter().position(|c| *c == class).unwrap_or(0);
            self.out.any_args.insert(span, (k, held));
            return true;
        }
        let (fb, tb) = (as_base(self, from), as_base(self, to));
        let (from, to) = (fb.as_ref().unwrap_or(from), tb.as_ref().unwrap_or(to));
        match (from, to) {
            (Ty::Unknown, _) | (_, Ty::Unknown) => true,
            _ if from == to => true,
            (Ty::IntLit(v), Ty::Elem(e)) if e.is_num() || e.is_bit() => {
                if let (Some(v), Some((lo, hi))) = (v, e.int_range())
                    && (*v < lo || *v > hi)
                {
                    // implicit-narrowing: its low bits, as the conversion
                    // of a typed one would keep them.
                    if self.options.has(Extension::ImplicitNarrowing)
                        && narrowable(*e)
                        && let Some(w) = e.wrapped(*v)
                    {
                        self.error(
                            Code::ImplicitNarrowing,
                            span,
                            format!(
                                "{v} is outside {} ({lo}..{hi}): its low bits, {w}, as a conversion would keep them \
                                 (--extension implicit-narrowing); write the value it becomes",
                                e.name()
                            ),
                        );
                        return true;
                    }
                    let hint = if narrowable(*e) && e.wrapped(*v).is_some() {
                        " (CODESYS and TwinCAT keep its low bits, with a warning: --extension implicit-narrowing)"
                    } else {
                        ""
                    };
                    self.error(Code::LiteralRange, span, format!("{v} is outside {} ({lo}..{hi}){hint}", e.name()));
                    return false;
                }
                true
            }
            (Ty::RealLit, Ty::Elem(e)) if e.is_real() => true,
            // Pointers (pointers.rs): to any data, one to another, and 0
            // or NULL for none; no address is a number.
            (Ty::Pointer(_), Ty::Pointer(_)) | (Ty::IntLit(Some(0)) | Ty::Null, Ty::Pointer(_)) => true,
            // A pointer to ULINT or LWORD, a number naming the place it
            // points at, one way only (pointers, warned): what TwinCAT's
            // ADR gives, its identity. Under query-pointer a pointer to an
            // instance, a reference, too: TcOpen's `_Identity := ADR(THIS^)`.
            (Ty::Pointer(_), Ty::Elem(Elem::Ulint | Elem::Lword)) => {
                self.pointer_number(from, to, span);
                true
            }
            (Ty::Ref(r), Ty::Elem(Elem::Ulint | Elem::Lword))
                if self.options.has(Extension::QueryPointer) && matches!(**r, Ty::Fb(_)) =>
            {
                self.pointer_number(from, to, span);
                true
            }
            (Ty::Pointer(_), _) | (_, Ty::Pointer(_)) => {
                self.error(
                    Code::TypeMismatch,
                    span,
                    format!("{from} does not convert to {to}: a pointer is no number, and a number no address"),
                );
                false
            }
            // query-pointer: a POINTER TO a block, a reference, is no
            // number either: TcOpen's `_Identity := ADR(THIS^)`.
            (Ty::Ref(r), t) | (t, Ty::Ref(r))
                if self.options.has(Extension::QueryPointer)
                    && matches!(**r, Ty::Fb(_))
                    && (t.is_int() || t.elem().is_some_and(|e| e.unsigned_of().is_some())) =>
            {
                let (a, b) = if matches!(from, Ty::Ref(_)) {
                    (format!("a pointer to an instance of {r}"), to.to_string())
                } else {
                    (from.to_string(), format!("a pointer to an instance of {r}"))
                };
                self.error(
                    Code::TypeMismatch,
                    span,
                    format!(
                        "{a} does not convert to {b}: an address is no number, and a number no address (iecf's \
                         pointer to an instance is a reference to it)"
                    ),
                );
                false
            }
            // A bit string where a number is wanted, as the unsigned
            // integer of its width converts (bit-string-arithmetic).
            (Ty::Elem(a), Ty::Elem(b))
                if b.is_num()
                    && self.options.has(Extension::BitStringArithmetic)
                    && a.unsigned_of()
                        .is_some_and(|u| matches!(u.conversion_to(*b), Conversion::Same | Conversion::Implicit)) =>
            {
                true
            }
            (Ty::Elem(a), Ty::Elem(b)) => match a.conversion_to(*b) {
                Conversion::Same | Conversion::Implicit => true,
                // implicit-narrowing: between integers and bit strings, as
                // the explicit conversion would, and said.
                Conversion::Explicit if self.options.has(Extension::ImplicitNarrowing) && narrows(*a, *b) => {
                    // Whether every value of a is one of b: a bit string as
                    // the unsigned integer of its width.
                    let range = |e: Elem| e.unsigned_of().unwrap_or(e).int_range();
                    let holds =
                        matches!((range(*a), range(*b)), (Some((al, ah)), Some((bl, bh))) if bl <= al && ah <= bh);
                    let what = if b.is_real() && a.is_real() {
                        "rounded to the nearest REAL, one beyond REAL's range infinite and flagged"
                    } else if b.is_real() {
                        "rounded to the nearest value the real holds"
                    } else if holds {
                        "Ed.3 converts between integers and bit strings only explicitly"
                    } else {
                        "a value it does not hold keeps its low bits"
                    };
                    self.error(
                        Code::ImplicitNarrowing,
                        span,
                        format!(
                            "{} converted implicitly to {}, as {}_TO_{} would: {what} (--extension \
                             implicit-narrowing); write the conversion to say so",
                            a.name(),
                            b.name(),
                            a.name(),
                            b.name()
                        ),
                    );
                    true
                }
                Conversion::Explicit => {
                    let hint = if narrows(*a, *b) {
                        " (CODESYS and TwinCAT convert it, with a warning: --extension implicit-narrowing)"
                    } else {
                        ""
                    };
                    self.error(
                        Code::TypeMismatch,
                        span,
                        format!(
                            "{} does not convert to {} implicitly: use {}_TO_{}{hint}",
                            a.name(),
                            b.name(),
                            a.name(),
                            b.name()
                        ),
                    );
                    false
                }
                Conversion::None => {
                    self.error(Code::TypeMismatch, span, format!("{} does not convert to {}", a.name(), b.name()));
                    false
                }
            },
            // 'a' where a CHAR is wanted, "a" where a WCHAR is (Ed.3 Table
            // 6, 1b and 2b).
            (Ty::Str { wide, .. }, Ty::Elem(c @ (Elem::Char | Elem::Wchar)))
                if self.one_char.get(&span) == Some(wide) && *wide == (*c == Elem::Wchar) =>
            {
                self.out.exprs.insert(span, Ty::Elem(*c));
                true
            }
            (Ty::Elem(Elem::Char), Ty::Str { wide: false, .. })
            | (Ty::Elem(Elem::Wchar), Ty::Str { wide: true, .. }) => true,
            (Ty::Str { wide: a, .. }, Ty::Str { wide: b, .. }) if a == b => true,
            (Ty::Null, Ty::Ref(_) | Ty::Itf(_)) => true,
            // query-pointer: 0 is a POINTER TO a block's NULL.
            (Ty::IntLit(Some(0)), Ty::Ref(r))
                if self.options.has(Extension::QueryPointer) && matches!(**r, Ty::Fb(_)) =>
            {
                true
            }
            // codesys-oo: 0 is an interface's NULL, as CODESYS's interface
            // holds until it is first assigned: `itf := 0`.
            (Ty::IntLit(Some(0)), Ty::Itf(_)) if self.options.has(Extension::CodesysOo) => true,
            // An interface takes an instance of a type that implements it,
            // or an interface that extends it (Ed.3 6.6.6.5.1).
            (Ty::Fb(t), Ty::Itf(i)) => {
                if self.out.implemented(t).contains(i) {
                    return true;
                }
                self.error(
                    Code::TypeMismatch,
                    span,
                    format!("{t} does not implement {i}: an interface takes an instance of a type that IMPLEMENTS it (Ed.3 6.6.6.5.1)"),
                );
                false
            }
            (Ty::Itf(j), Ty::Itf(i)) => {
                if self.out.itf_line(j).contains(i) {
                    return true;
                }
                self.error(
                    Code::TypeMismatch,
                    span,
                    format!(
                        "{j} does not extend {i}: to take one whose instance may implement {i}, write ?= (Ed.3 6.6.6.7)"
                    ),
                );
                false
            }
            // A reference to a derived instance where one to its base is
            // wanted (Ed.3 6.6.8; OO.md D7).
            (Ty::Ref(a), Ty::Ref(b)) if matches!((&**a, &**b), (Ty::Fb(d), Ty::Fb(base)) if self.derives(d, base)) => {
                if let (Ty::Fb(d), Ty::Fb(base)) = (&**a, &**b) {
                    let (d, base) = (d.clone(), base.clone());
                    self.may_stand_for(&d, &base, span);
                }
                true
            }
            (Ty::Ref(a), Ty::Ref(b)) if a.is_unknown() || b.is_unknown() => true,
            // A bound not known (`*`, or already reported) meets any.
            // An array to a variable-length one of as many dimensions
            // (Ed.3 6.5.3); not the other way: its bounds are not known.
            (Ty::Array { elem: a, dims: da }, Ty::Array { elem: b, dims: db })
                if a == b && da.len() == db.len() && da.iter().zip(db).all(|(x, y)| y.is_none() || x == y) =>
            {
                true
            }
            _ => {
                let hint = match (from, to) {
                    (Ty::Str { wide: false, .. }, Ty::Str { wide: true, .. }) => ": use STRING_TO_WSTRING",
                    (Ty::Str { wide: true, .. }, Ty::Str { wide: false, .. }) => ": use WSTRING_TO_STRING",
                    _ => "",
                };
                self.error(Code::TypeMismatch, span, format!("{from} does not convert to {to}{hint}"));
                false
            }
        }
    }

    /// E0032, as the generator says it, for an initial value that names
    /// a variable or calls a FUNCTION of the program's, where it is not
    /// worked out as its variable is set up (initial-expressions): the
    /// checker alone - the Workbench's, `iecf check` - says so too. A
    /// reference's `REF(x)`, a pointer's `ADR(x)` (pointers), an
    /// interface's or an instance's initial value names a variable by
    /// right.
    fn init_constant(&mut self, e: &Expr, ty: &Ty) {
        if matches!(ty, Ty::Ref(_) | Ty::Reference(_) | Ty::Pointer(_) | Ty::Itf(_) | Ty::Fb(_) | Ty::Unknown) {
            return;
        }
        let eligible = self.out.init_exprs.contains(&e.span);
        if eligible && self.options.has(Extension::InitialExpressions) {
            return;
        }
        let Some((at, why)) = self.not_constant_init(e) else { return };
        let hint =
            if eligible { "; the extension initial-expressions works it out as the variable is set up" } else { "" };
        self.error(
            Code::NotConstant,
            at,
            format!("{why}: an initial value is a constant expression (Ed.3 6.6.1.2.4){hint}"),
        );
    }

    /// What in `e` is no constant, as the generator's `not_constant`.
    fn not_constant_init(&self, e: &Expr) -> Option<(Span, String)> {
        match &e.kind {
            ExprKind::Paren(x) | ExprKind::Unary(_, x) => self.not_constant_init(x),
            ExprKind::Binary(_, a, b) => self.not_constant_init(a).or_else(|| self.not_constant_init(b)),
            ExprKind::Name(id) => {
                let v = self.locals.get(&upper(&id.text))?;
                (!v.constant).then(|| (id.span, format!("'{}' is a variable", id.text)))
            }
            ExprKind::Call { callee, args } => {
                if !self.out.std_calls.contains_key(&e.span) {
                    let what = match &callee.kind {
                        ExprKind::Name(id) => format!("the result of {}", id.text),
                        _ => "the result of a method".to_string(),
                    };
                    return Some((callee.span, format!("{what} is known only as the program runs")));
                }
                args.iter().find_map(|a| match a {
                    Arg::Positional(x) | Arg::Input(_, x) => self.not_constant_init(x),
                    Arg::Output { target, .. } => Some((target.span, "a function's output is taken".to_string())),
                })
            }
            ExprKind::Index(b, idx) => {
                self.not_constant_init(b).or_else(|| idx.iter().find_map(|i| self.not_constant_init(i)))
            }
            ExprKind::Member(b, _) | ExprKind::BitAccess(b, _) => self.not_constant_init(b),
            ExprKind::Deref(x) => Some((x.span, "what a reference refers to is a variable".to_string())),
            ExprKind::DirectAddress(a) => Some((a.span, format!("{} is a variable", a.text))),
            _ => None,
        }
    }

    fn check_init(&mut self, init: &Init, ty: &Ty) {
        if let Ty::Struct(k) = ty
            && self.layout_kind(k) == Some(true)
        {
            if self.is_union(k) {
                match init {
                    // A UNION's own rule (CODESYS's, TwinCAT's): one
                    // member given a value, the rest at its own.
                    Init::Struct { fields, .. } if fields.len() == 1 => {}
                    Init::Struct { span, .. } => {
                        self.error(
                            Code::BadLayout,
                            *span,
                            format!("{ty} is a UNION: its initial value gives one member, `(m := v)`, not several"),
                        );
                        return;
                    }
                    Init::Expr(_) | Init::Array { .. } => {
                        self.error(
                            Code::TypeMismatch,
                            init_span(init),
                            format!("{ty} is a UNION: its initial value names one member, `(m := v)`"),
                        );
                        return;
                    }
                }
            } else {
                self.error(
                    Code::BadLayout,
                    init_span(init),
                    format!(
                        "{ty} is a STRUCT OVERLAP: an overlapped structure is not initialised explicitly (Ed.3 6.4.4.7.2); \
                         its components start at their types' initial values, in the order declared"
                    ),
                );
                return;
            }
        }
        if let Ty::Reference(_) = ty {
            let at = match init {
                Init::Expr(e) => e.span,
                Init::Array { span, .. } | Init::Struct { span, .. } => *span,
            };
            self.error(Code::TypeMismatch, at, "a REFERENCE TO is bound with REF=, not given an initial value");
            return;
        }
        match init {
            // A value of the variable's own enumeration, named bare where
            // another type has it too: the declared type says which, as in
            // Ed.3's examples (6.4.4.2 `My_Traffic_light: Traffic_light :=
            // Red;`, 6.4.4.3 `... (Red := 1, Amber := 2, Green := 3) :=
            // Green;`). Elsewhere - a comparison - it is not unique.
            Init::Expr(e @ Expr { kind: ExprKind::Name(id), .. })
                if let Ty::Enum(k) = ty
                    && self.variable(&upper(&id.text)).is_none()
                    && self
                        .enum_values
                        .get(&upper(&id.text))
                        .is_some_and(|ks| ks.len() > 1 && ks.iter().any(|x| x.eq_ignore_ascii_case(k))) =>
            {
                self.out.exprs.insert(e.span, Ty::Enum(k.clone()));
            }
            // struct-blocks: another member of the structure, an instance,
            // given to an interface - each variable's own, set as it is
            // set up (`sibling_links`).
            Init::Expr(e @ Expr { kind: ExprKind::Name(id), .. })
                if matches!(ty, Ty::Itf(_)) && self.siblings.contains_key(&upper(&id.text)) =>
            {
                let t = self.siblings[&upper(&id.text)].clone();
                self.out.exprs.insert(e.span, t.clone());
                self.coerce(&t, ty, e.span);
                self.out.sibling_values.insert(e.span);
            }
            Init::Expr(e) => {
                let t = self.expr(e);
                self.coerce(&t, ty, e.span);
                self.init_constant(e, ty);
                // An initial value is a constant expression (Ed.3 Figure 6):
                // one naming a CONSTANT, worked out for the generator.
                if ty.is_int()
                    && let Some(v) = self.const_int(e)
                {
                    self.out.consts.insert(e.span, v);
                }
            }
            Init::Array { elems, span, bare } => {
                if *bare && !self.options.has(Extension::BareArrayInit) {
                    self.error(
                        Code::UnexpectedToken,
                        *span,
                        "an array's initial values are written in brackets, [1, 2, 3] (Ed.3 Annex A, Array_Init); \
                         without them is CODESYS 2.3's way: --extension bare-array-init",
                    );
                }
                let elem = match ty {
                    Ty::Array { elem, .. } => (**elem).clone(),
                    Ty::Unknown => Ty::Unknown,
                    other => {
                        self.error(Code::TypeMismatch, *span, format!("an array initial value for {other}"));
                        Ty::Unknown
                    }
                };
                // How many values the list gives, if every count is known.
                let mut given: Option<i128> = Some(0);
                for el in elems {
                    let mut times = Some(1);
                    if let Some(r) = &el.repeat {
                        let rt = self.expr(r);
                        if !rt.is_unknown() && !rt.is_int() {
                            self.error(Code::OperandTypes, r.span, "a repeat count is an integer");
                        }
                        times = self.const_int(r);
                        if let Some(v) = times {
                            self.out.consts.insert(r.span, v);
                        }
                    }
                    for v in el.value.iter().chain(&el.more) {
                        self.check_init(v, &elem);
                    }
                    let each = 1 + el.more.len() as i128;
                    given = match (given, times) {
                        (Some(g), Some(n)) => n.checked_mul(each).and_then(|n| g.checked_add(n)),
                        _ => None,
                    };
                }
                // Ed.3 6.4.4.5.2: fewer, the rest take the type's initial
                // value; more, the excess is ignored; "in either case,
                // the user shall be warned".
                let total = match ty {
                    Ty::Array { dims, .. } => dims.iter().try_fold(1i128, |n, d| {
                        let (lo, hi) = (*d)?;
                        n.checked_mul(hi - lo + 1)
                    }),
                    _ => None,
                };
                if let (Some(given), Some(total)) = (given, total)
                    && given != total
                {
                    let values = if given == 1 { "1 initial value" } else { &format!("{given} initial values") };
                    let elements = if total == 1 { "element" } else { "elements" };
                    let then =
                        if given < total { "the rest take the type's initial value" } else { "the excess is ignored" };
                    self.error(
                        Code::InitialValueCount,
                        *span,
                        format!("{values} for the {total} {elements} of {ty}: {then} (Ed.3 6.4.4.5.2)"),
                    );
                }
            }
            Init::Struct { fields, span } => {
                for (name, value) in fields {
                    let ft = match ty {
                        Ty::Struct(s) => match self.struct_fields.get(s).and_then(|m| m.get(&upper(&name.text))) {
                            Some(t) => t.clone(),
                            None => {
                                self.error(Code::UnknownName, name.span, format!("{ty} has no field '{}'", name.text));
                                Ty::Unknown
                            }
                        },
                        // Its inputs, outputs and PUBLIC variables (Ed.3
                        // 6.6.3.3, 6.6.5.3; INTERNAL ones in its namespace).
                        Ty::Fb(fb) => {
                            let fb = fb.clone();
                            let key = upper(&name.text);
                            let public = match self.var_access(&fb, &key) {
                                Some((a @ (Access::Public | Access::Internal), true, owner)) => self.may_use(&owner, a),
                                _ => false,
                            };
                            match self.params(&fb).into_iter().find(|p| p.name == key) {
                                Some(p) if matches!(p.dir, Dir::Input | Dir::Output) => p.ty,
                                None if public => self.var_type(&fb, &key).unwrap_or(Ty::Unknown),
                                _ => {
                                    self.error(
                                        Code::UnknownName,
                                        name.span,
                                        format!(
                                            "{ty} has no input, output or PUBLIC variable '{}' to give an initial value (Ed.3 6.6.3.3)",
                                            name.text
                                        ),
                                    );
                                    Ty::Unknown
                                }
                            }
                        }
                        Ty::Unknown => Ty::Unknown,
                        other => {
                            self.error(Code::TypeMismatch, *span, format!("a structure initial value for {other}"));
                            return;
                        }
                    };
                    self.check_init(value, &ft);
                }
            }
        }
    }

    // ---- places ---------------------------------------------------

    /// The type of something assigned to, after checking it may be.
    fn place(&mut self, e: &Expr) -> Ty {
        self.place_depth += 1;
        let t = self.place_of(e);
        self.place_depth -= 1;
        // Checked once, for the whole of what is written.
        if self.place_depth == 0
            && let Some(n) = self.input_instance(e)
        {
            self.error(
                Code::NotAssignable,
                e.span,
                format!(
                    "'{n}' is given as an input: a function block instance in it is read, never written \
                     (Ed.3 6.6.3.4 rule 6; a VAR_IN_OUT is written and called)"
                ),
            );
        }
        t
    }

    fn place_of(&mut self, e: &Expr) -> Ty {
        match &e.kind {
            ExprKind::Name(id) => {
                let t = self.expr(e);
                if let Some(v) = self.locals.get(&upper(&id.text)) {
                    if v.ty == Ty::Void && upper(&id.text) == self.pou_key {
                        self.error(
                            Code::NotAssignable,
                            e.span,
                            format!(
                                "{} has no result to assign: a FUNCTION declared without a type gives none (Ed.3 6.6.2.2)",
                                id.text
                            ),
                        );
                    } else if v.constant {
                        self.error(Code::NotAssignable, e.span, format!("'{}' is CONSTANT", id.text));
                    } else if v.flex_in {
                        self.error(
                            Code::NotAssignable,
                            e.span,
                            format!(
                                "'{}' is an ARRAY[*] input, the caller's array itself and not a copy: it is read,                                  never written (a VAR_IN_OUT is written)",
                                id.text
                            ),
                        );
                    }
                } else if !t.is_unknown() && !self.out.prop_reads.contains(&e.span) {
                    // (A property returning a reference was taken as its
                    // getter's call, what it references written.)
                    self.error(Code::NotAssignable, e.span, format!("'{}' is not a variable", id.text));
                }
                t
            }
            // super-calls: SUPER.x, a base's variable, assigned as x is.
            ExprKind::Member(base, m)
                if self.options.has(Extension::SuperCalls)
                    && matches!(&base.kind, ExprKind::Name(t) if t.is("SUPER")) =>
            {
                self.super_member(m, e.span, true)
            }
            // THIS.x is x (Ed.3 6.6.5.7.2), assigned as x is.
            ExprKind::Member(base, m) if matches!(&base.kind, ExprKind::Name(t) if t.is("THIS")) => {
                if self.this_type.is_some()
                    && self.own_vars.contains(&upper(&m.text))
                    && !self.shadowed.contains(&upper(&m.text))
                {
                    self.out.this_members.insert(e.span);
                    return self.place(&Expr { kind: ExprKind::Name(m.clone()), span: e.span });
                }
                self.expr(e)
            }
            ExprKind::Member(base, m) => {
                let bt = self.expr(base);
                if let Ty::Fb(fb) = &bt {
                    let fb = fb.clone();
                    if let Some(p) = self.params(&fb).into_iter().find(|p| p.name == upper(&m.text))
                        && p.dir == Dir::Output
                        && !self.program_block(&fb)
                    {
                        self.error(
                            Code::NotAssignable,
                            e.span,
                            format!("{} is an output of {fb}: only the block writes it", m.text),
                        );
                        return p.ty;
                    }
                }
                if matches!(bt, Ty::Struct(_)) {
                    self.place(base);
                }
                self.expr(e)
            }
            // Through a pointer, `p[i]` as `p^`: what it points to is
            // written, not `p`.
            ExprKind::Index(base, _) => {
                let t = self.expr(e);
                if !matches!(self.out.exprs.get(&base.span), Some(Ty::Pointer(_))) {
                    self.place(base);
                }
                t
            }
            ExprKind::BitAccess(base, _) => {
                self.place(base);
                self.expr(e)
            }
            ExprKind::Deref(_) | ExprKind::Paren(_) => self.expr(e),
            ExprKind::DirectAddress(d) => {
                if d.text.get(1..2).is_some_and(|c| c.eq_ignore_ascii_case("I")) {
                    self.error(
                        Code::NotAssignable,
                        e.span,
                        format!("{} is an input address: the program reads it, never writes it", d.text),
                    );
                }
                self.expr(e)
            }
            ExprKind::Error => Ty::Unknown,
            _ => {
                let t = self.expr(e);
                self.error(Code::NotAssignable, e.span, "only a variable can be assigned to");
                t
            }
        }
    }

    // ---- expressions ----------------------------------------------

    /// `s[i]`, one character of a string, counted from 1 (Ed.3 6.4.2): a
    /// CHAR of a STRING, a WCHAR of a WSTRING. A constant position outside `1..n` is an error
    /// here; one computed is MID's or REPLACE's at run time.
    fn string_char(&mut self, e: &Expr, wide: bool, len: Option<u64>, index: &[Expr]) -> Ty {
        let mut ok = true;
        for i in index {
            let it = self.expr(i);
            if !it.is_unknown() && !it.is_int() {
                self.error(Code::OperandTypes, i.span, format!("a character's position is an integer, not {it}"));
                ok = false;
            }
        }
        let s = Ty::Str { wide, len };
        if index.len() != 1 {
            self.error(Code::OperandTypes, e.span, format!("{s} takes one position in [ ], not {}", index.len()));
            return Ty::Unknown;
        }
        if let Some(p) = self.const_int(&index[0]) {
            let past = len.is_some_and(|n| p > n as i128);
            if p < 1 || past {
                let range = match len {
                    Some(n) => format!("1..{n}"),
                    None => "from 1".to_string(),
                };
                self.error(Code::OperandTypes, index[0].span, format!("{s} has characters {range}, not {p}"));
                ok = false;
            }
        }
        match (ok, wide) {
            (false, _) => Ty::Unknown,
            (true, false) => Ty::Elem(Elem::Char),
            (true, true) => Ty::Elem(Elem::Wchar),
        }
    }

    /// Whether `e` is `s[i]`, one character of a string: not a variable,
    /// so no REF() of it and no in-out given it.
    fn is_string_char(&self, e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Paren(x) => self.is_string_char(x),
            ExprKind::Index(base, _) => matches!(self.out.exprs.get(&base.span), Some(Ty::Str { .. })),
            _ => false,
        }
    }

    /// A CASE label `e` for a selector of type `sel` (`ok`: one CASE
    /// selects on). For an integer it is a constant expression (Ed.3
    /// 7.3.3.3.3, Case_List_Elem: "Constant_Expr"), worked out for
    /// the generator; a variable there is E0032.
    /// Whether `e` is written of constants alone: literals, enumerated
    /// values, CONSTANT variables, and operators on them.
    fn constant_expr(&self, e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Literal(_) | ExprKind::EnumValue { .. } => true,
            ExprKind::Name(n) => {
                let k = upper(&n.text);
                match self.locals.get(&k) {
                    Some(v) => v.constant,
                    None => !self.enum_values.get(&k).is_none_or(Vec::is_empty),
                }
            }
            ExprKind::Paren(x) | ExprKind::Unary(_, x) => self.constant_expr(x),
            ExprKind::Binary(_, a, b) => self.constant_expr(a) && self.constant_expr(b),
            _ => false,
        }
    }

    fn case_label(&mut self, e: &Expr, sel: &Ty, ok: bool) {
        let t = self.expr(e);
        if !ok || t.is_unknown() {
            return;
        }
        if !(sel.is_int() && t.is_int()) {
            self.coerce(&t, sel, e.span);
            if !self.constant_expr(e) {
                self.error(
                    Code::NotConstant,
                    e.span,
                    "a CASE label is a constant expression: literals, CONSTANT variables and operators on them \
                     (Ed.3 7.3.3.3.3)",
                );
            }
            return;
        }
        // Compared by value, whatever integer type its constants are: a
        // value the selector's type cannot hold is refused as a literal is.
        match self.const_int(e) {
            Some(v) => {
                self.coerce(&Ty::IntLit(Some(v)), sel, e.span);
                self.out.consts.insert(e.span, v);
            }
            None => self.error(
                Code::NotConstant,
                e.span,
                "a CASE label is a constant integer expression: literals, CONSTANT variables and + - * / MOD (Ed.3 7.3.3.3.3)",
            ),
        }
    }

    /// W0009: a CASE label every value of which earlier labels already
    /// take, in its arm or in one before it, so that it selects nothing:
    /// the first arm that matches runs (Ed.3 7.3.3.3.3). Compared where
    /// the labels' values are known to the checker: an integer's and a bit
    /// string's by value, a range as all its values; an enumeration's by
    /// the value's name. A label that only partly overlaps is not warned
    /// of: it still selects the rest.
    fn case_covered(&mut self, arms: &[CaseArm], sel: &Ty) {
        let by_value = sel.is_int() || (sel.is_bit() && !sel.is_bool());
        let by_name = matches!(sel, Ty::Enum(_));
        if !by_value && !by_name {
            return;
        }
        let mut seen: Vec<(i128, i128)> = Vec::new();
        let mut names: HashSet<String> = HashSet::new();
        for arm in arms {
            for label in &arm.labels {
                let (span, covered, what) = if by_name {
                    let CaseLabel::Value(e) = label else { continue };
                    let name = match &e.kind {
                        ExprKind::Name(id) => upper(&id.text),
                        ExprKind::EnumValue { value, .. } => upper(&value.text),
                        _ => continue,
                    };
                    (e.span, !names.insert(name), "its value")
                } else {
                    let (span, lo, hi) = match label {
                        CaseLabel::Value(e) => match self.const_int(e) {
                            Some(v) => (e.span, v, v),
                            None => continue,
                        },
                        CaseLabel::Range(a, b) => match (self.const_int(a), self.const_int(b)) {
                            (Some(lo), Some(hi)) if lo <= hi => (a.span.to(b.span), lo, hi),
                            _ => continue,
                        },
                    };
                    let covered = covers(&seen, lo, hi);
                    seen.push((lo, hi));
                    (span, covered, if lo == hi { "its value" } else { "every value it names" })
                };
                if covered {
                    self.error(
                        Code::CaseLabelCovered,
                        span,
                        format!(
                            "this label selects nothing: earlier labels of the CASE already take {what}, and the \
                             first arm that matches runs (Ed.3 7.3.3.3.3)"
                        ),
                    );
                }
            }
        }
    }

    /// The value of a constant integer expression, when it is one.
    fn const_int(&mut self, e: &Expr) -> Option<i128> {
        match &e.kind {
            ExprKind::Literal(l) if matches!(l.kind, LiteralKind::Int | LiteralKind::Based) => literal_int(l),
            ExprKind::Paren(x) => self.const_int(x),
            ExprKind::Name(id) => self.named_const(&upper(&id.text)),
            // A named value written with its type (Ed.3 6.4.4.3), `T#v`,
            // or CODESYS's `T.v` (codesys-enums): its number.
            ExprKind::EnumValue { ty, value } => {
                let key = upper(&ty.text);
                self.named_values(&key)?;
                self.named_value(&key, &value.text)
            }
            ExprKind::Member(base, m)
                if self.options.has(Extension::CodesysEnums)
                    && matches!(&base.kind, ExprKind::Name(t) if self.named_values(&upper(&t.text)).is_some()) =>
            {
                let ExprKind::Name(t) = &base.kind else { return None };
                self.named_value(&upper(&t.text), &m.text)
            }
            ExprKind::Unary(UnaryOp::Neg, x) => self.const_int(x).map(|v| -v),
            ExprKind::Unary(UnaryOp::Plus, x) => self.const_int(x),
            ExprKind::Binary(op, a, b) => {
                let (a, b) = (self.const_int(a)?, self.const_int(b)?);
                match op {
                    BinaryOp::Add => a.checked_add(b),
                    BinaryOp::Sub => a.checked_sub(b),
                    BinaryOp::Mul => a.checked_mul(b),
                    BinaryOp::Div if b != 0 => Some(a / b),
                    BinaryOp::Mod if b != 0 => Some(a % b),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The value of the constant `key` names, an integer (Ed.3 6.6.1.2.4):
    /// the POU's own CONSTANT, or a VAR_GLOBAL CONSTANT that no name of
    /// the POU hides. A type's declaration sees only the globals.
    fn named_const(&mut self, key: &str) -> Option<i128> {
        if self.const_depth > 16 {
            return None;
        }
        let local = if self.resolving.is_empty() { self.consts.get(key).copied() } else { None };
        let (d, e, global) = match local {
            Some(Konst::Value(d, e)) => (d, e, false),
            Some(Konst::Not) => return None,
            // A POU sees a global constant through its VAR_EXTERNAL
            // CONSTANT (Ed.3 6.5.2.2), or with implicit-externals; a
            // type's declaration sees the globals directly.
            Some(Konst::Global) | None => match self.globals.get(key).copied().filter(|_| {
                local.is_some()
                    || self.pou_kind.is_none()
                    || !self.resolving.is_empty()
                    || self.options.has(Extension::ImplicitExternals)
            }) {
                Some((d, true)) => match &d.init {
                    Some(Init::Expr(e)) => (d, e, true),
                    _ => return None,
                },
                // A named value (Ed.3 6.4.4.3), when one type alone has it.
                None if local.is_none() => {
                    let types = self.enum_values.get(key)?.clone();
                    let [t] = types.as_slice() else { return None };
                    self.named_values(t)?;
                    self.const_depth += 1;
                    let v = self.named_value(t, key);
                    self.const_depth -= 1;
                    return v;
                }
                _ => return None,
            },
        };
        if !int_decl(d) {
            return None;
        }
        // A global's value names only globals.
        let saved = if global { std::mem::take(&mut self.consts) } else { HashMap::new() };
        self.const_depth += 1;
        let v = self.const_int(e);
        self.const_depth -= 1;
        if global {
            self.consts = saved;
        }
        v
    }

    /// The names `pou` sees as its own, for [`Self::named_const`]: its
    /// type's, inherited ones first, for a method or a block.
    fn pou_consts(&mut self, pou: &'a Pou) {
        self.consts.clear();
        let mut chain: Vec<&'a Pou> = Vec::new();
        if let Some(t) = self.this_type.clone() {
            let mut keys = self.ancestors(&t);
            keys.reverse();
            keys.push(t);
            chain.extend(keys.iter().filter_map(|k| self.pous.get(k).copied()));
        }
        if !chain.iter().any(|p| std::ptr::eq(*p, pou)) {
            chain.push(pou);
        }
        for p in chain {
            for b in &p.var_blocks {
                for d in &b.decls {
                    let k = match (&b.kind, b.constant, &d.init) {
                        (VarKind::External, ..) => Konst::Global,
                        (_, true, Some(Init::Expr(e))) => Konst::Value(d, e),
                        _ => Konst::Not,
                    };
                    for n in &d.names {
                        self.consts.insert(upper(&n.text), k);
                    }
                }
            }
        }
    }

    /// `e`, which the standard says is a constant expression of an
    /// integer (`what`): its value, recorded for the code generator.
    fn const_bound(&mut self, e: &Expr, report: bool, what: &str) -> Option<i128> {
        let v = self.const_int(e);
        match v {
            Some(v) => {
                self.out.consts.insert(e.span, v);
            }
            None if report => {
                let message = match self.unseen_global_const(e) {
                    Some(n) => format!(
                        "'{n}' is a global CONSTANT, which a POU names through its VAR_EXTERNAL CONSTANT (Ed.3 \
                         6.5.2.2), or with --extension implicit-externals"
                    ),
                    None => format!(
                        "{what} is a constant integer expression: literals, CONSTANT variables and + - * / MOD (Ed.3 \
                         6.6.1.2.4)"
                    ),
                };
                self.error(Code::NotConstant, e.span, message)
            }
            None => {}
        }
        v
    }

    /// A name in `e` of a global CONSTANT this POU does not see, not
    /// having declared it VAR_EXTERNAL (`named_const`).
    fn unseen_global_const(&self, e: &Expr) -> Option<String> {
        match &e.kind {
            ExprKind::Name(id) => {
                let k = upper(&id.text);
                let unseen = self.pou_kind.is_some()
                    && self.resolving.is_empty()
                    && !self.consts.contains_key(&k)
                    && self.globals.get(&k).is_some_and(|(_, constant)| *constant);
                unseen.then(|| id.text.clone())
            }
            ExprKind::Paren(x) | ExprKind::Unary(_, x) => self.unseen_global_const(x),
            ExprKind::Binary(_, a, b) => self.unseen_global_const(a).or_else(|| self.unseen_global_const(b)),
            _ => None,
        }
    }

    /// The type of `e`, recorded for the code generator.
    pub(crate) fn expr(&mut self, e: &Expr) -> Ty {
        let t = self.expr_kind(e);
        // A REFERENCE TO stands for what it references.
        let t = match t {
            Ty::Reference(to) => {
                self.out.refs.insert(e.span, crate::RefUse::Deref);
                *to
            }
            t => t,
        };
        self.out.exprs.insert(e.span, t.clone());
        // A type with named values is used as its base type is (Ed.3
        // 6.4.4.3); the generator is told which type's value a name is.
        if let Ty::Enum(k) = &t
            && let Some(b) = self.named_values(k)
        {
            return Ty::Elem(b);
        }
        t
    }

    /// `(a, b) DWORD`: the base type after the values, as CODESYS and
    /// TwinCAT write it, with codesys-enums; Ed.3 writes it before them.
    fn check_base_after(&mut self, base: Option<&Ident>, after: bool) {
        if let Some(b) = base.filter(|_| after && !self.options.has(Extension::CodesysEnums)) {
            let t = b.text.to_ascii_uppercase();
            self.error(
                Code::UnexpectedToken,
                b.span,
                format!(
                    "a base type is written before the values, {t} (a := 1, ...) (Ed.3 6.4.4.3); after them, \
                     (a := 1, ...) {t}, is CODESYS's and TwinCAT's: --extension codesys-enums"
                ),
            );
        }
    }

    /// The base type of `key` when it is a type with named values (Ed.3
    /// 6.4.4.3): an enumeration declared with a base type or with a value
    /// given. INT when it names none, as CODESYS and TwinCAT have it
    /// (docs/dependencies.md).
    fn named_values(&self, key: &str) -> Option<Elem> {
        let rc;
        let (base, values) = match self.types.get(key).map(|d| &d.def) {
            Some(TypeDef::Spec(TypeSpec::Enum { base, values, .. })) => (base, values),
            Some(_) => return None,
            None => {
                rc = self.inplace.get(key)?.clone();
                (&rc.0, &rc.1)
            }
        };
        if base.is_none() && values.iter().all(|v| v.value.is_none()) {
            return None;
        }
        match base {
            Some(b) => Elem::from_name(&b.text).filter(|e| e.int_range().is_some() && *e != Elem::Bool),
            None => Some(Elem::Int),
        }
    }

    /// The number of the named value `name` of the type `key`: the one
    /// given, or one more than the value before it, from 0, as CODESYS
    /// and TwinCAT count.
    fn named_value(&mut self, key: &str, name: &str) -> Option<i128> {
        let rc;
        // One declared in place sees its POU's constants, as its other
        // declarations do; a TYPE's the global ones.
        let (values, own) = match self.types.get(key).map(|d| &d.def) {
            Some(TypeDef::Spec(TypeSpec::Enum { values, .. })) => (values, false),
            Some(_) => return None,
            None => {
                rc = self.inplace.get(key)?.clone();
                (&rc.1, true)
            }
        };
        let mut next = 0i128;
        for v in values {
            let n = match &v.value {
                Some(e) if own => {
                    self.const_depth += 1;
                    let n = self.const_int(e);
                    self.const_depth -= 1;
                    n?
                }
                Some(e) => self.type_const(e)?,
                None => next,
            };
            if v.name.is(name) {
                return Some(n);
            }
            next = n.checked_add(1)?;
        }
        None
    }

    /// A constant expression in a TYPE declaration: it sees the global
    /// constants only.
    fn type_const(&mut self, e: &Expr) -> Option<i128> {
        let saved = std::mem::take(&mut self.consts);
        self.const_depth += 1;
        let v = self.const_int(e);
        self.const_depth -= 1;
        self.consts = saved;
        v
    }

    /// `e`'s own type, a REFERENCE TO as itself: for REF=, __ISVALIDREF and
    /// a call's binding. Recorded as `expr` records it.
    fn raw_expr(&mut self, e: &Expr) -> Ty {
        let t = self.expr_kind(e);
        let shown = match &t {
            Ty::Reference(to) => (**to).clone(),
            t => t.clone(),
        };
        self.out.exprs.insert(e.span, shown);
        self.out.refs.remove(&e.span);
        t
    }

    /// A REFERENCE TO `to` bound to `x` (REF=, or a call's input): `x` a
    /// variable of type `to` that REF() could take, another REFERENCE TO
    /// `to` (bound to what it references), or, for REF=, 0 (unbound).
    fn bind_reference(&mut self, to: &Ty, x: &Expr, zero_ok: bool) {
        if zero_ok && matches!(&x.kind, ExprKind::Literal(l) if l.text == "0") {
            self.expr(x);
            self.out.refs.insert(x.span, crate::RefUse::Unbind);
            return;
        }
        let t = self.raw_expr(x);
        let got = match &t {
            Ty::Reference(inner) => (**inner).clone(),
            t => t.clone(),
        };
        if got.is_unknown() || to.is_unknown() {
            return;
        }
        let derived = match (&got, to) {
            (Ty::Fb(d), Ty::Fb(b)) => {
                let (d, b) = (d.clone(), b.clone());
                self.may_stand_for(&d, &b, x.span)
            }
            // struct-blocks: a structure extending `b` is one, its base's
            // fields first (struct_extends.rs), referenced as `b`.
            (Ty::Struct(d), Ty::Struct(b)) => {
                self.options.has(Extension::StructBlocks) && self.struct_bases(d).iter().any(|a| a == b)
            }
            _ => false,
        };
        if got != *to && !derived {
            self.error(Code::TypeMismatch, x.span, format!("a REFERENCE TO {to} binds a {to}, not {got}"));
            return;
        }
        if !matches!(t, Ty::Reference(_)) {
            match self.referable(x) {
                Err(why) => self.error(Code::BadReference, x.span, why),
                Ok(_) => {
                    self.out.refs.insert(x.span, crate::RefUse::Bind);
                }
            }
        }
    }

    fn expr_kind(&mut self, e: &Expr) -> Ty {
        match &e.kind {
            ExprKind::Literal(l) => self.literal(l),
            ExprKind::Name(id) if self.own_property(id) => {
                let owner = self.this_type.clone().unwrap_or_default();
                self.property(&Ty::Fb(owner), id, e.span, None).unwrap_or(Ty::Unknown)
            }
            ExprKind::Name(id) => self.name(id),
            ExprKind::DirectAddress(d) if d.is_partly() => {
                if self.pou_kind.is_none() {
                    // In a body the parser has said so already.
                    self.error(
                        Code::BadLocation,
                        d.span,
                        format!("{} is a declaration's placeholder, completed by VAR_CONFIG: it has no value", d.text),
                    );
                }
                Ty::Unknown
            }
            ExprKind::DirectAddress(d) => {
                self.check_bit_number(d);
                let size = d.text.chars().nth(2).map(|c| c.to_ascii_uppercase());
                Ty::Elem(match size {
                    Some('B') => Elem::Byte,
                    Some('W') => Elem::Word,
                    Some('D') => Elem::Dword,
                    Some('L') => Elem::Lword,
                    _ => Elem::Bool,
                })
            }
            ExprKind::EnumValue { ty, value } => {
                let key = upper(&ty.text);
                match self.types.get(&key).map(|d| &d.def) {
                    Some(TypeDef::Spec(TypeSpec::Enum { values, .. })) => {
                        if values.iter().any(|v| v.name.is(&value.text)) {
                            Ty::Enum(key)
                        } else {
                            self.error(
                                Code::UnknownName,
                                value.span,
                                format!("{} has no value '{}'", ty.text, value.text),
                            );
                            Ty::Unknown
                        }
                    }
                    Some(_) => {
                        self.error(Code::UnknownType, ty.span, format!("'{}' is not an enumeration", ty.text));
                        Ty::Unknown
                    }
                    None => {
                        self.error(Code::UnknownType, ty.span, format!("there is no type '{}'", ty.text));
                        Ty::Unknown
                    }
                }
            }
            ExprKind::Member(base, m)
                if self.options.has(Extension::SuperCalls)
                    && matches!(&base.kind, ExprKind::Name(t) if t.is("SUPER")) =>
            {
                self.super_member(m, e.span, false)
            }
            ExprKind::Member(base, m) if matches!(&base.kind, ExprKind::Name(t) if t.is("THIS")) => {
                let key = upper(&m.text);
                if self.this_type.is_some() && self.own_vars.contains(&key) && !self.shadowed.contains(&key) {
                    // THIS.x is the instance's x (Ed.3 6.6.5.7.2), as `x`.
                    self.out.this_members.insert(e.span);
                    return self.name(m);
                }
                let bt = self.expr(base);
                if let (Ty::Fb(t), true) = (&bt, self.hidden.contains_key(&key)) {
                    let why = self.hidden[&key];
                    self.error(
                        Code::UnknownName,
                        m.span,
                        format!("'{}' is {why} of {t}: a method cannot reach it (Ed.3 6.6.7.2.3)", m.text),
                    );
                    return Ty::Unknown;
                }
                if let Some(t) = self.property(&bt, m, e.span, None) {
                    return t;
                }
                self.member(&bt, m)
            }
            ExprKind::Member(base, m) => {
                let bt = self.expr(base);
                if let Some(t) = self.property(&bt, m, e.span, None) {
                    return t;
                }
                self.member(&bt, m)
            }
            ExprKind::BitAccess(base, bit) => {
                let bt = self.expr(base);
                // Ed.3 6.6.1.3, Table 17: a bit, byte, word or double word
                // of a BYTE, WORD, DWORD or LWORD, numbered from the least
                // significant; not of a direct variable.
                if matches!(base.kind, ExprKind::DirectAddress(_)) {
                    self.error(
                        Code::OperandTypes,
                        e.span,
                        "a partial access is not taken of a direct variable (Ed.3 6.6.1.3): %IX0.3, not %IB0.3",
                    );
                    return Ty::Unknown;
                }
                // Of a variable (Ed.3 Annex A, Multibit_Part_Access is a
                // part of Variable): not of a call's result, nor of an
                // expression, which is no variable to take a part of.
                let mut of = &**base;
                while let ExprKind::Paren(x) = &of.kind {
                    of = x;
                }
                if !matches!(
                    of.kind,
                    ExprKind::Name(_)
                        | ExprKind::Member(..)
                        | ExprKind::Index(..)
                        | ExprKind::Deref(_)
                        | ExprKind::BitAccess(..)
                ) && !bt.is_unknown()
                {
                    let what =
                        if matches!(of.kind, ExprKind::Call { .. }) { "a call's result" } else { "an expression" };
                    self.error(
                        Code::OperandTypes,
                        e.span,
                        format!("a part is taken of a variable (Ed.3 6.6.1.3; Annex A, Variable), not of {what}: store it in a variable first"),
                    );
                    return Ty::Unknown;
                }
                let ints = self.options.has(Extension::IntegerBitAccess);
                let width = match bt.elem() {
                    Some(Elem::Byte) => 8,
                    Some(Elem::Word) => 16,
                    Some(Elem::Dword) => 32,
                    Some(Elem::Lword) => 64,
                    // integer-bit-access: its two's complement's.
                    Some(Elem::Sint | Elem::Usint) if ints => 8,
                    Some(Elem::Int | Elem::Uint) if ints => 16,
                    Some(Elem::Dint | Elem::Udint) if ints => 32,
                    Some(Elem::Lint | Elem::Ulint) if ints => 64,
                    _ if bt.is_unknown() => return Ty::Unknown,
                    _ => {
                        let hint = if bt.is_int() {
                            " (CODESYS and TwinCAT take an integer's: --extension integer-bit-access)"
                        } else {
                            ""
                        };
                        self.error(
                            Code::OperandTypes,
                            e.span,
                            format!("a part is taken of BYTE, WORD, DWORD or LWORD, not {bt}{hint}"),
                        );
                        return Ty::Unknown;
                    }
                };
                let Some((size, n)) = bit.part() else { return Ty::Unknown };
                let (part, name) = match size {
                    PartSize::Bit => (Elem::Bool, "bits"),
                    PartSize::Byte => (Elem::Byte, "bytes"),
                    PartSize::Word => (Elem::Word, "words"),
                    PartSize::Dword => (Elem::Dword, "double words"),
                    PartSize::Lword => (Elem::Lword, "long words"),
                };
                let count = width / u64::from(size.bits());
                if size.bits() as u64 >= width && size != PartSize::Bit {
                    self.error(
                        Code::OperandTypes,
                        bit.span,
                        format!(
                            "{bt} has no {} part: a part is smaller than its variable (Ed.3 Table 17)",
                            part.name()
                        ),
                    );
                } else if n >= count {
                    self.error(Code::OperandTypes, bit.span, format!("{bt} has {name} 0..{}", count - 1));
                }
                Ty::Elem(part)
            }
            ExprKind::Index(base, index) => {
                let bt = self.expr(base);
                if let Ty::Str { wide, len } = bt {
                    return self.string_char(e, wide, len, index);
                }
                for i in index {
                    let it = self.expr(i);
                    let bits = it.elem().and_then(Elem::unsigned_of).is_some()
                        && self.options.has(Extension::BitStringArithmetic);
                    if !it.is_unknown() && !it.is_int() && !bits {
                        let hint = if it.elem().and_then(Elem::unsigned_of).is_some() {
                            " (CODESYS and TwinCAT take a bit string: --extension bit-string-arithmetic)"
                        } else {
                            ""
                        };
                        self.error(Code::OperandTypes, i.span, format!("an array index is an integer, not {it}{hint}"));
                    }
                }
                match bt {
                    Ty::Array { elem, dims } => {
                        if dims.len() < index.len() {
                            self.error(
                                Code::OperandTypes,
                                e.span,
                                format!("this array has {} dimension(s), indexed with {}", dims.len(), index.len()),
                            );
                            // Reported once: what it would be is not known.
                            return Ty::Unknown;
                        }
                        // A constant index outside its dimension: "an
                        // error" (Ed.3 6.4.4.5.1), not a fault at run time.
                        for (i, d) in index.iter().zip(&dims) {
                            if let (Some((lo, hi)), Some(v)) = (d, self.const_int(i))
                                && (v < *lo || v > *hi)
                            {
                                self.error(Code::LiteralRange, i.span, format!("the index {v} is outside {lo}..{hi}"));
                            }
                        }
                        // Indexed in its first dimensions only, it is the
                        // array of the others: A2[2] of Ed.3 6.5.3's
                        // Example 2 (docs/dependencies.md).
                        if index.len() < dims.len() {
                            return Ty::Array { elem, dims: dims[index.len()..].to_vec() };
                        }
                        *elem
                    }
                    // pointers: `p[i]` is `(p + i * SIZEOF(T))^`, as
                    // CODESYS and TwinCAT index a pointer (pointers.rs).
                    Ty::Pointer(t) => {
                        if index.len() != 1 {
                            self.error(
                                Code::OperandTypes,
                                e.span,
                                format!(
                                    "a pointer takes one index: p[i] is (p + i * SIZEOF({t}))^, indexed with {}",
                                    index.len()
                                ),
                            );
                            return Ty::Unknown;
                        }
                        *t
                    }
                    Ty::Unknown => Ty::Unknown,
                    other => {
                        self.error(Code::OperandTypes, base.span, format!("{other} is not an array"));
                        Ty::Unknown
                    }
                }
            }
            // `REF(x)^` is `x`: Ed.3's `^` follows a reference's name
            // (Annex A, Deref), and this one has a variable to name.
            ExprKind::Deref(base)
                if matches!(&base.kind, ExprKind::Call { callee, .. }
                    if matches!(&callee.kind, ExprKind::Name(id) if id.is("REF"))) =>
            {
                self.expr(base);
                self.error(
                    Code::OperandTypes,
                    e.span,
                    "REF(x)^ is x itself: name the variable ('^' follows a reference, Ed.3 6.4.4.10.3)",
                );
                Ty::Unknown
            }
            ExprKind::Deref(base) => match self.expr(base) {
                Ty::Ref(t) | Ty::Pointer(t) => *t,
                Ty::Unknown => Ty::Unknown,
                other => {
                    let this = matches!(&base.kind, ExprKind::Name(n) if n.is("THIS") || n.is("SUPER"));
                    let hint = if this {
                        "; THIS and SUPER are the instance itself (Ed.3 6.6.5.7): THIS.x, SUPER.m(); CODESYS's THIS^ and SUPER^, --extension codesys-oo"
                    } else {
                        ""
                    };
                    self.error(Code::OperandTypes, e.span, format!("'^' dereferences a REF_TO, not {other}{hint}"));
                    Ty::Unknown
                }
            },
            ExprKind::Call { callee, args } => self.call(callee, args, e.span),
            ExprKind::Unary(op, x) => {
                let t = self.expr(x);
                match op {
                    UnaryOp::Neg | UnaryOp::Plus => match t {
                        Ty::IntLit(v) if *op == UnaryOp::Neg => Ty::IntLit(v.map(|v| -v)),
                        Ty::Elem(e) if e.is_unsigned_int() && *op == UnaryOp::Neg => {
                            self.error(
                                Code::OperandTypes,
                                x.span,
                                format!("{} is unsigned: it has no negative", e.name()),
                            );
                            Ty::Unknown
                        }
                        t if t.is_num() || t.elem().is_some_and(Elem::is_duration) || t.is_unknown() => t,
                        t => {
                            self.error(Code::OperandTypes, x.span, format!("'-' and '+' take a number, not {t}"));
                            Ty::Unknown
                        }
                    },
                    UnaryOp::Not => {
                        if t.is_bit() || t.is_unknown() || matches!(t, Ty::IntLit(_)) {
                            t
                        } else {
                            self.error(Code::OperandTypes, x.span, format!("NOT takes BOOL or a bit string, not {t}"));
                            Ty::Unknown
                        }
                    }
                }
            }
            ExprKind::Binary(op, a, b) => {
                let (ta, tb) = (self.expr(a), self.expr(b));
                // 'a' against a CHAR is a CHAR, "a" against a WCHAR a WCHAR
                // (Ed.3 Table 6, 1b and 2b).
                let mut ta = ta;
                let mut tb = tb;
                for c in [Elem::Char, Elem::Wchar] {
                    let char = Ty::Elem(c);
                    if tb == char && self.char_literal(a, c) {
                        ta = char.clone();
                    }
                    if ta == char && self.char_literal(b, c) {
                        tb = char;
                    }
                }
                // literal-widening: a literal the other operand's type does
                // not hold computes the operation in one that does,
                // `256 * b` of a BYTE in WORD (Elem::widened_for).
                if self.options.has(Extension::LiteralWidening) && widening_op(*op) {
                    let wide = |x: &Ty, l: &Ty| match (x, l) {
                        (Ty::Elem(e), Ty::IntLit(Some(v))) => e.widened_for(*v).map(Ty::Elem),
                        _ => None,
                    };
                    if let Some(w) = wide(&ta, &tb) {
                        ta = w;
                    } else if let Some(w) = wide(&tb, &ta) {
                        tb = w;
                    }
                }
                let t = self.binary(*op, &ta, &tb, e.span);
                let widens = widening_op(*op);
                self.literal_fits(&ta, &tb, b.span, widens);
                self.literal_fits(&tb, &ta, a.span, widens);
                t
            }
            ExprKind::Paren(x) => self.expr(x),
            ExprKind::Error => Ty::Unknown,
        }
    }

    /// Whether `e` is an untyped one-character literal of `c`'s width, a
    /// STRING one for a CHAR, a WSTRING one for a WCHAR, which it then
    /// records as a `c` for the generator.
    fn char_literal(&mut self, e: &Expr, c: Elem) -> bool {
        let inner = match &e.kind {
            ExprKind::Paren(x) => return self.char_literal(x, c),
            ExprKind::Literal(l) => l.span,
            _ => return false,
        };
        let wide = c == Elem::Wchar;
        if self.one_char.get(&inner) != Some(&wide) && self.one_char.get(&e.span) != Some(&wide) {
            return false;
        }
        self.out.exprs.insert(e.span, Ty::Elem(c));
        self.out.exprs.insert(inner, Ty::Elem(c));
        true
    }

    fn literal(&mut self, l: &Literal) -> Ty {
        let prefixed = |c: &mut Self| -> Option<Ty> {
            let p = l.type_prefix.as_ref()?;
            match upper(&p.text).as_str() {
                "STRING" => return Some(Ty::Str { wide: false, len: None }),
                "WSTRING" => return Some(Ty::Str { wide: true, len: None }),
                _ => {}
            }
            match Elem::from_name(&p.text) {
                Some(e) => Some(Ty::Elem(e)),
                None => {
                    c.error(Code::UnknownType, p.span, format!("'{}#' names no elementary type", p.text));
                    Some(Ty::Unknown)
                }
            }
        };
        match l.kind {
            LiteralKind::Int | LiteralKind::Based => {
                let v = literal_int(l).map(|v| if l.negative { -v } else { v });
                match prefixed(self) {
                    // `CHAR#16#41`: the character of that code (Ed.3 Table 5).
                    Some(Ty::Elem(Elem::Char)) => {
                        if let Some(v) = v
                            && !(0..=255).contains(&v)
                        {
                            self.error(Code::LiteralRange, l.span, format!("{v} is outside CHAR (0..255)"));
                        }
                        Ty::Elem(Elem::Char)
                    }
                    // `WCHAR#16#263A`: the UTF-16 unit of that code.
                    Some(Ty::Elem(Elem::Wchar)) => {
                        if let Some(v) = v
                            && !(0..=0xFFFF).contains(&v)
                        {
                            self.error(Code::LiteralRange, l.span, format!("{v} is outside WCHAR (0..65535)"));
                        }
                        Ty::Elem(Elem::Wchar)
                    }
                    Some(t) => {
                        let lit = Ty::IntLit(v);
                        self.coerce(&lit, &t, l.span);
                        t
                    }
                    None => Ty::IntLit(v),
                }
            }
            LiteralKind::Real => {
                if !l.text.contains('.') && !self.options.has(Extension::RealWithoutPoint) {
                    let digits = l.text.find(['e', 'E']).unwrap_or(l.text.len());
                    self.error(
                        Code::UnexpectedToken,
                        l.span,
                        format!(
                            "a real literal has a point, {}.0{} (Ed.3 Annex A, Real_Literal); an exponent alone is \
                             CODESYS's, TwinCAT's and Siemens's: --extension real-without-point",
                            &l.text[..digits],
                            &l.text[digits..]
                        ),
                    );
                }
                match prefixed(self) {
                    Some(t) => {
                        self.coerce(&Ty::RealLit, &t, l.span);
                        t
                    }
                    None => Ty::RealLit,
                }
            }
            LiteralKind::Bool => {
                if let Some(t) = prefixed(self) {
                    self.coerce(&Ty::Elem(Elem::Bool), &t, l.span);
                    return t;
                }
                Ty::Elem(Elem::Bool)
            }
            LiteralKind::String | LiteralKind::WString => {
                let double = l.kind == LiteralKind::WString;
                let prefix = prefixed(self);
                // A double-byte literal: in double quotes, or typed WSTRING#
                // or WCHAR# in either (Ed.3 Table 6, 4c and 4d).
                let wide = match &prefix {
                    Some(Ty::Str { wide, .. }) => *wide,
                    Some(Ty::Elem(Elem::Wchar)) => true,
                    _ => double,
                };
                if !wide && double {
                    self.error(Code::LiteralRange, l.span, "a single-byte literal is written in single quotes: 'X'");
                }
                let len = if wide {
                    match crate::strings::wstring_units(&l.text) {
                        Ok(u) => u.len(),
                        Err(ch) => {
                            self.error(Code::LiteralRange, l.span, format!("{ch} is not a character"));
                            0
                        }
                    }
                } else {
                    match crate::strings::string_bytes(&l.text) {
                        Ok(b) => b.len(),
                        Err(ch) => {
                            self.error(
                                Code::LiteralRange,
                                l.span,
                                format!(
                                    "{ch} is not in Latin-1, the character set of a STRING: use a WSTRING (docs/dependencies.md)"
                                ),
                            );
                            0
                        }
                    }
                };
                match prefix {
                    // `CHAR#'X'`: one character (Ed.3 Table 6, 3b).
                    Some(Ty::Elem(Elem::Char)) if len != 1 => {
                        self.error(Code::LiteralRange, l.span, "a CHAR literal holds one character: CHAR#'X'");
                        Ty::Elem(Elem::Char)
                    }
                    // `WCHAR#"X"`: one UTF-16 unit (Ed.3 Table 6, 4b and 4d).
                    Some(Ty::Elem(Elem::Wchar)) if len != 1 => {
                        self.error(
                            Code::LiteralRange,
                            l.span,
                            "a WCHAR literal holds one character, up to U+FFFF: WCHAR#\"X\" (docs/dependencies.md)",
                        );
                        Ty::Elem(Elem::Wchar)
                    }
                    Some(t) => t,
                    None => {
                        if len == 1 {
                            self.one_char.insert(l.span, wide);
                        }
                        Ty::Str { wide, len: None }
                    }
                }
            }
            LiteralKind::Time => {
                if let Some(Err(why)) = crate::datetime::literal(&l.text) {
                    let dt = self.options.has(Extension::DtLiterals);
                    match crate::datetime::literal_with(&l.text, true) {
                        // dt-literals: its seconds 0, or its fraction dropped.
                        Some(Ok((_, v))) if dt => {
                            if crate::datetime::dt_fraction(&l.text) {
                                self.error(
                                    Code::DtFraction,
                                    l.span,
                                    format!(
                                        "{}: a DT counts whole seconds, the fraction dropped (--extension dt-literals): \
                                         {v} seconds since 1970",
                                        l.text
                                    ),
                                );
                            }
                        }
                        Some(Ok(_)) => self.error(
                            Code::LiteralRange,
                            l.span,
                            format!("{}: {why} (CODESYS and TwinCAT take it: --extension dt-literals)", l.text),
                        ),
                        _ => self.error(Code::LiteralRange, l.span, format!("{}: {why}", l.text)),
                    }
                }
                let prefix = l.text.split('#').next().unwrap_or_default().to_ascii_uppercase();
                Ty::Elem(match prefix.as_str() {
                    "T" | "TIME" => Elem::Time,
                    "LT" | "LTIME" => Elem::Ltime,
                    "D" | "DATE" => Elem::Date,
                    "LD" | "LDATE" => Elem::Ldate,
                    "TOD" | "TIME_OF_DAY" => Elem::Tod,
                    "LTOD" | "LTIME_OF_DAY" => Elem::Ltod,
                    "DT" | "DATE_AND_TIME" => Elem::Dt,
                    _ => Elem::Ldt,
                })
            }
        }
    }

    /// `x`, `io` or `THIS.io`, a VAR_IN_OUT of the block whose body or
    /// method is checked, which `__ISVALIDREF` may test (method-in-outs):
    /// its upper-cased name.
    fn tested_inout(&self, x: &Expr) -> Option<String> {
        let id = match &x.kind {
            ExprKind::Name(id) => id,
            ExprKind::Member(b, id) if matches!(&b.kind, ExprKind::Name(t) if t.is("THIS")) => id,
            _ => return None,
        };
        let k = upper(&id.text);
        let t = self.this_type.as_ref()?;
        // In a method, one method-in-outs lets it use; in the block's
        // own body, one of its own or its bases', bound by the call.
        let own = || {
            self.pou_kind == Some(PouKind::FunctionBlock)
                && std::iter::once(t.clone()).chain(self.ancestors(t)).any(|a| {
                    self.pous.get(&a).is_some_and(|p| {
                        p.var_blocks
                            .iter()
                            .filter(|b| b.kind == VarKind::InOut)
                            .flat_map(|b| b.decls.iter().flat_map(|d| &d.names))
                            .any(|n| upper(&n.text) == k)
                    })
                })
        };
        (self.options.has(Extension::MethodInOuts) && (self.method_inouts.contains(&k) || own())).then_some(k)
    }

    fn name(&mut self, id: &Ident) -> Ty {
        if id.text.is_empty() {
            return Ty::Unknown;
        }
        let key = upper(&id.text);
        if let Some(v) = self.variable(&key) {
            // method-in-outs: what the block's last call bound, warned;
            // kept, by method, for the check the generator writes.
            if self.method_inouts.contains(&key) && self.this_type.is_some() && self.inout_warned.insert(id.span) {
                self.error(
                    Code::MethodInOut,
                    id.span,
                    format!(
                        "'{}' is a VAR_IN_OUT of the method's type: bound by the block's last call, as CODESYS \
                         lets a method use it (warning C0371; --extension method-in-outs); Ed.3 keeps it from \
                         methods (6.6.7.2.3): pass it to the method instead",
                        id.text
                    ),
                );
                self.out.method_inouts.entry(self.pou_key.clone()).or_default().insert(key.clone());
            }
            return v.ty;
        }
        // Outside a POU - a TYPE's initial value, a VAR_GLOBAL's - a
        // VAR_GLOBAL CONSTANT is seen directly, as in a TYPE's bounds
        // (docs/dependencies.md).
        if self.pou_kind.is_none()
            && let Some((decl, true)) = self.globals.get(&key).copied()
        {
            return self.resolve_spec(&decl.ty, false);
        }
        // A global's initial value, worked out as it is set up: the
        // globals seen where it is declared (initial-expressions).
        if self.pou_kind.is_none()
            && self.init_view_on
            && self.options.has(Extension::InitialExpressions)
            && let Some((decl, _)) = self.init_view.get(&key).copied()
        {
            return self.resolve_spec(&decl.ty, false);
        }
        if self.steps.contains_key(&key) {
            return Ty::Struct("<step>".into());
        }
        // An action's flag, ACTION1.Q (Ed.3 6.7.4.6 a), read-only.
        if self.actions.contains_key(&key) {
            return Ty::Struct("<action>".into());
        }
        if id.is("NULL") {
            return Ty::Null;
        }
        if let Some(enums) = self.enum_values.get(&key).cloned() {
            if enums.len() == 1 {
                return Ty::Enum(enums[0].to_string());
            }
            // A name two types share is not unique, whatever numbers they
            // give it (Ed.3 6.4.4.2, 6.4.4.3: `Red`, 1 in two INT types,
            // "Error because Red is not unique"). One declared in place
            // has no type's name to write before `#`.
            let message = if enums.iter().all(|t| self.inplace.contains_key(&**t)) {
                format!(
                    "'{}' is a value of {} types declared in place, and is not unique (Ed.3 6.4.4.2): give their \
                     values different names, or declare one with TYPE and write Type#{}",
                    id.text,
                    enums.len(),
                    id.text
                )
            } else {
                format!(
                    "'{}' is a value of {} enumerations, and is not unique (Ed.3 6.4.4.2): write Type#{}",
                    id.text,
                    enums.len(),
                    id.text
                )
            };
            self.error(Code::UnknownName, id.span, message);
            return Ty::Unknown;
        }
        if key == "SUPER" {
            self.error(
                Code::BadObject,
                id.span,
                "SUPER calls the base type's method, SUPER.m(...), or its body, SUPER() (Ed.3 6.6.5.7.3, 6.6.7.2.9); \
                 CODESYS's SUPER^.m() and SUPER^(), --extension codesys-oo; its SUPER^.x of a base's variable or \
                 property, --extension super-calls",
            );
            return Ty::Unknown;
        }
        if key == "THIS" {
            if let Some(t) = &self.this_type {
                return Ty::Fb(t.clone());
            }
            self.error(
                Code::BadObject,
                id.span,
                "THIS is the own instance: in a method, or in a function block's body (Ed.3 6.6.5.7.2)",
            );
            return Ty::Unknown;
        }
        if let Some(why) = self.hidden.get(&key) {
            let msg = format!("'{}' is {why} of the method's type: a method cannot reach it (Ed.3 6.6.7.2.3)", id.text);
            self.error(Code::UnknownName, id.span, msg);
            return Ty::Unknown;
        }
        let message = if self.init_view_on && self.init_view.contains_key(&key) {
            format!(
                "'{}' is a global variable: a global's initial value names only a VAR_GLOBAL CONSTANT; the \
                 extension initial-expressions works it out as the global is set up",
                id.text
            )
        } else if self.globals.contains_key(&key) && self.pou_kind.is_none() {
            format!("'{}' is a global variable: only a VAR_GLOBAL CONSTANT is named here", id.text)
        } else if self.globals.contains_key(&key) {
            format!("'{}' is a global variable: declare it VAR_EXTERNAL to use it here", id.text)
        } else if let Some(p) = self.pous.get(&key) {
            let hint = if p.kind == PouKind::Program { self.program_hint() } else { String::new() };
            format!("'{}' is a {:?}: it is called, not read{hint}", id.text, p.kind)
        } else if let Some(from) = key.strip_suffix("_TO_BCD")
            && matches!(from, "SINT" | "INT" | "DINT" | "LINT" | "USINT" | "UINT" | "UDINT" | "ULINT")
        {
            format!(
                "'{}' is not declared: it is Ed.2's; Ed.3 names the bit string it gives, {from}_TO_BCD_WORD \
                 (or _BYTE, _DWORD, _LWORD; Table 22)",
                id.text
            )
        } else if key == "__VARINFO" {
            format!("'{}' is not declared: it is CODESYS's and TwinCAT's, --extension var-info", id.text)
        } else if key == "__NEW" || key == "__DELETE" {
            format!(
                "'{}' is not declared: it is CODESYS's and TwinCAT's, --extension dynamic-memory, memory taken \
                 while the program runs; Ed.3 has none",
                id.text
            )
        } else if key == "__QUERYPOINTER" {
            format!(
                "'{}' is not declared: it is CODESYS's, --extension query-pointer; in the standard, `r ?= a` gives a \
                 REF_TO a block the instance a is, NULL when it is of another type (Ed.3 6.6.6.7)",
                id.text
            )
        } else if key == "__QUERYINTERFACE" {
            format!(
                "'{}' is not declared: it is CODESYS's, --extension query-interface; in the standard, `b ?= a` \
                 gives b the instance a is, NULL when its type does not implement b's interface (Ed.3 6.6.6.7)",
                id.text
            )
        } else if let Some(to) = key.strip_prefix("ANY_TO_")
            && !to.is_empty()
        {
            format!(
                "'{}' is not declared: it is CODESYS's; Ed.3's overloaded conversion is TO_{to} (Table 22), \
                 or --extension any-to",
                id.text
            )
        } else if let Some(g) = self
            .options
            .gvls()
            .iter()
            .find(|g| g.qualified && self.globals.contains_key(&format!("{}__{key}", upper(&g.name))))
        {
            format!(
                "'{}' is not declared: the global variable list {}'s, which is qualified-only (--qualified-gvl), \
                 is named {}.{}",
                id.text, g.name, g.name, id.text
            )
        } else {
            format!("'{}' is not declared", id.text)
        };
        self.error(Code::UnknownName, id.span, message);
        Ty::Unknown
    }

    /// A variable the POU sees by name: its own, or, with the
    /// implicit-externals extension, a global it did not declare
    /// VAR_EXTERNAL - which then counts as declared, CONSTANT and all.
    fn variable(&mut self, key: &str) -> Option<Var> {
        if let Some(v) = self.locals.get(key) {
            return Some(v.clone());
        }
        // ENO, in a FUNCTION or FUNCTION_BLOCK that does not declare it
        // (Ed.3 6.6.1.5 rules 2 and 7): a BOOL the body may read and set,
        // TRUE as it starts (docs/dependencies.md).
        if key == "ENO" && matches!(self.pou_kind, Some(PouKind::Function | PouKind::FunctionBlock)) {
            self.out.implicit_eno.insert(self.pou_key.clone());
            let v = Var { temp: self.pou_kind == Some(PouKind::Function), ..Var::of(Ty::Elem(Elem::Bool), false) };
            self.locals.insert(key.to_string(), v.clone());
            return Some(v);
        }
        // program-instances: a program's one instance, seen everywhere as
        // its name is (program_inst.rs).
        let program = key.starts_with(crate::program_inst::INSTANCE) && self.globals.contains_key(key);
        if self.pou_kind.is_none() || !(program || self.options.has(Extension::ImplicitExternals)) {
            return None;
        }
        let (decl, constant) = self.globals.get(key).copied()?;
        let ty = self.resolve_spec(&decl.ty, false);
        let v = Var { input: at_input(decl), ..Var::of(ty, constant) };
        self.locals.insert(key.to_string(), v.clone());
        self.out.implicit_externals.entry(self.pou_key.clone()).or_default().push((key.to_string(), constant));
        Some(v)
    }

    fn member(&mut self, base: &Ty, m: &Ident) -> Ty {
        let key = upper(&m.text);
        match base {
            Ty::Unknown => Ty::Unknown,
            Ty::Struct(s) if s == "<action>" => match key.as_str() {
                "Q" => Ty::Elem(Elem::Bool),
                _ => {
                    self.error(Code::UnknownName, m.span, format!("an action has Q, not '{}'", m.text));
                    Ty::Unknown
                }
            },
            Ty::Struct(s) if s == "<step>" => match key.as_str() {
                "X" => Ty::Elem(Elem::Bool),
                "T" => Ty::Elem(Elem::Time),
                _ => {
                    self.error(Code::UnknownName, m.span, format!("a step has X and T, not '{}'", m.text));
                    Ty::Unknown
                }
            },
            Ty::Struct(s) => match self.struct_fields.get(s).and_then(|f| f.get(&key)) {
                Some(t) => t.clone(),
                None => {
                    self.error(Code::UnknownName, m.span, format!("{s} has no field '{}'", m.text));
                    Ty::Unknown
                }
            },
            Ty::Fb(fb) => {
                let fb = fb.clone();
                if let Some(p) = self.params(&fb).into_iter().find(|p| p.name == key) {
                    return p.ty;
                }
                if matches!(key.as_str(), "ENO" | "EN") {
                    return Ty::Elem(Elem::Bool);
                }
                if self.find_method(&fb, &key).is_some() {
                    self.error(
                        Code::BadCall,
                        m.span,
                        format!(
                            "'{}' is a method of {fb}: call it, {}(...); its result and outputs are only its call's (Ed.3 6.6.5.4.7)",
                            m.text, m.text
                        ),
                    );
                    return Ty::Unknown;
                }
                if let Some((access, written, owner)) = self.var_access(&fb, &key) {
                    if self.may_use(&owner, access) {
                        if let Some(t) = self.var_type(&fb, &key) {
                            return t;
                        }
                    } else if written {
                        self.error(
                            Code::AccessDenied,
                            m.span,
                            format!(
                                "'{}' is {} in {owner}: not reached from here (Ed.3 6.6.5.10)",
                                m.text,
                                access.name()
                            ),
                        );
                        return Ty::Unknown;
                    }
                }
                // program-instances: a program's variables, read and
                // written from outside, as CODESYS and TwinCAT do.
                if self.program_block(&fb)
                    && let Some(t) = self.var_type(&fb, &key)
                {
                    return t;
                }
                // internal-reads: read, never written, from outside, as
                // CODESYS and TwinCAT allow, warned (their own SA0102).
                if self.is_plain_var_member(&fb, &key)
                    && self.options.has(Extension::InternalReads)
                    && self.place_depth == 0
                    && self.pous.get(&fb).is_some_and(|p| p.kind == PouKind::FunctionBlock)
                    && let Some(t) = self.var_type(&fb, &key)
                {
                    self.error(
                        Code::InternalRead,
                        m.span,
                        format!(
                            "'{}' is internal to {fb}, read here from outside, as CODESYS and TwinCAT allow \
                             (--extension internal-reads); Ed.3 sees only a block's inputs and outputs: make it a \
                             VAR_OUTPUT to read it everywhere",
                            m.text
                        ),
                    );
                    return t;
                }
                if self.is_internal_member(&fb, &key) {
                    self.error(
                        Code::UnknownName,
                        m.span,
                        if self.pous.get(&fb).is_some_and(|p| p.kind == PouKind::Class) {
                            format!(
                                "'{}' is PROTECTED in the CLASS {fb} (no specifier: Ed.3 6.6.5.10): declare it in VAR PUBLIC to reach it from outside",
                                m.text
                            )
                        } else {
                            {
                                let hint = if self.place_depth == 0
                                    && !self.options.has(Extension::InternalReads)
                                    && self.is_plain_var_member(&fb, &key)
                                {
                                    " (CODESYS and TwinCAT let it be read: --extension internal-reads)"
                                } else {
                                    ""
                                };
                                format!(
                                    "'{}' is internal to {fb}: only its inputs and outputs are seen outside{hint}",
                                    m.text
                                )
                            }
                        },
                    );
                } else if self.action_info(&fb, &m.text).is_some() {
                    // `fb.act`, read, or called without the extension (a
                    // called one with it is call()'s, caught before
                    // member() runs).
                    self.error(
                        Code::BadCall,
                        m.span,
                        format!(
                            "'{}' is an ACTION of {fb}: a step runs it, through its action association (Ed.3 \
                             6.7.4); write it as a METHOD to call it, or --extension action-call calls it \
                             directly, {}()",
                            m.text, m.text
                        ),
                    );
                } else {
                    self.error(Code::UnknownName, m.span, format!("{fb} has no input or output '{}'", m.text));
                }
                Ty::Unknown
            }
            Ty::Itf(i) => {
                let msg = if self.itf_method(i, &key).is_some() {
                    format!("'{}' is a method of {i}: call it, {}(...)", m.text, m.text)
                } else {
                    format!("{i} is an INTERFACE: it has methods only, and none '{}' (Ed.3 6.6.6.1)", m.text)
                };
                self.error(Code::UnknownName, m.span, msg);
                Ty::Unknown
            }
            other => {
                self.error(Code::UnknownName, m.span, format!("{other} has no members"));
                Ty::Unknown
            }
        }
    }

    fn binary(&mut self, op: BinaryOp, a: &Ty, b: &Ty, span: Span) -> Ty {
        use BinaryOp::*;
        if a.is_unknown() || b.is_unknown() {
            return match op {
                Eq | Ne | Lt | Le | Gt | Ge => Ty::Elem(Elem::Bool),
                _ => Ty::Unknown,
            };
        }
        if let Some(t) = self.pointer_binary(op, a, b, span) {
            return t;
        }
        // codesys-oo: an interface compared with 0, CODESYS's NULL test
        // of one (its interfaces are pointers): `itf <> 0`.
        if matches!(op, Eq | Ne)
            && self.options.has(Extension::CodesysOo)
            && matches!((a, b), (Ty::Itf(_), Ty::IntLit(Some(0))) | (Ty::IntLit(Some(0)), Ty::Itf(_)))
        {
            return Ty::Elem(Elem::Bool);
        }
        let sym = match op {
            Or => "OR",
            Xor => "XOR",
            And => "AND",
            AndThen => "AND_THEN",
            OrElse => "OR_ELSE",
            Eq => "=",
            Ne => "<>",
            Lt => "<",
            Le => "<=",
            Gt => ">",
            Ge => ">=",
            Add => "+",
            Sub => "-",
            Mul => "*",
            Div => "/",
            Mod => "MOD",
            Power => "**",
        };
        let fail = |c: &mut Self, what: &str| {
            // Suggest the conversion that loses least: an integer to a
            // real rather than a real to an integer.
            let hint = match (a.elem(), b.elem()) {
                (Some(x), Some(y)) if x.is_real() && !y.is_real() && y.conversion_to(x) == Conversion::Explicit => {
                    format!(": convert one side, e.g. {}_TO_{}", y.name(), x.name())
                }
                (Some(x), Some(y)) if x.conversion_to(y) == Conversion::Explicit => {
                    format!(": convert one side, e.g. {}_TO_{}", x.name(), y.name())
                }
                _ => String::new(),
            };
            let hint = if matches!(op, Add | Sub)
                && a.elem() == Some(Elem::Date)
                && b.elem() == Some(Elem::Time)
                && !c.options.has(Extension::DateTimeArithmetic)
            {
                format!("{hint} (a TIME of whole days: --extension date-time-arithmetic; or through DT, DATE_TO_DT)")
            } else {
                hint
            };
            // A bit string in arithmetic is CODESYS's and TwinCAT's.
            let bits = |t: &Ty| t.elem().and_then(Elem::unsigned_of).is_some();
            let hint = if matches!(op, Add | Sub | Mul | Div | Mod)
                && (bits(a) || bits(b))
                && !c.options.has(Extension::BitStringArithmetic)
            {
                format!(
                    "{hint} (CODESYS and TwinCAT count a bit string as an unsigned integer: --extension bit-string-arithmetic)"
                )
            } else {
                hint
            };
            c.error(Code::OperandTypes, span, format!("{sym} {what}, not {a} and {b}{hint}"));
            Ty::Unknown
        };
        match op {
            // short-circuit: BOOL only, as CODESYS has them.
            AndThen | OrElse => {
                if !self.options.has(Extension::ShortCircuit) {
                    self.error(
                        Code::UnexpectedToken,
                        span,
                        format!(
                            "{sym} is CODESYS's and TwinCAT's: Ed.3's AND and OR evaluate both operands, and an IF \
                             tests one before the other; or --extension short-circuit"
                        ),
                    );
                }
                if a.elem() != Some(Elem::Bool) || b.elem() != Some(Elem::Bool) {
                    return fail(self, "takes two BOOLs");
                }
                Ty::Elem(Elem::Bool)
            }
            Or | Xor | And => {
                let ok = |t: &Ty| t.is_bit() || matches!(t, Ty::IntLit(_));
                if !(ok(a) && ok(b)) {
                    return fail(self, "takes BOOL or bit strings");
                }
                unify(a, b).unwrap_or_else(|| fail(self, "takes two operands of one type"))
            }
            // Interfaces: = and <> only, equal when they reference one
            // instance or are both NULL (Ed.3 6.6.6.5.1).
            Eq | Ne | Lt | Le | Gt | Ge
                if matches!((a, b), (Ty::Itf(_), Ty::Itf(_) | Ty::Null) | (Ty::Null, Ty::Itf(_))) =>
            {
                if !matches!(op, Eq | Ne) {
                    return fail(self, "compares interfaces with = and <> only");
                }
                if let (Ty::Itf(x), Ty::Itf(y)) = (a, b)
                    && !self.out.itf_line(x).contains(y)
                    && !self.out.itf_line(y).contains(x)
                {
                    fail(self, "compares two interfaces one of which extends the other, or one with NULL");
                }
                Ty::Elem(Elem::Bool)
            }
            // References: = and <> only, of one type or with NULL
            // (Ed.3 Table 12 2c; docs/dependencies.md).
            Eq | Ne | Lt | Le | Gt | Ge if matches!(a, Ty::Ref(_) | Ty::Null) || matches!(b, Ty::Ref(_) | Ty::Null) => {
                if !matches!(op, Eq | Ne) {
                    return fail(self, "compares references with = and <> only");
                }
                // query-pointer: a POINTER TO a block compared with 0.
                let zero = |t: &Ty| matches!(t, Ty::IntLit(Some(0))) && self.options.has(Extension::QueryPointer);
                let ok = match (a, b) {
                    (Ty::Null, Ty::Ref(_) | Ty::Null) | (Ty::Ref(_), Ty::Null) => true,
                    (Ty::Ref(r), z) | (z, Ty::Ref(r)) if zero(z) && matches!(**r, Ty::Fb(_)) => true,
                    (Ty::Ref(x), Ty::Ref(y)) => x == y || x.is_unknown() || y.is_unknown(),
                    _ => false,
                };
                if !ok {
                    fail(self, "compares two references to one type, or one with NULL");
                }
                Ty::Elem(Elem::Bool)
            }
            // Two instances have no order and no equality the standard
            // or a vendor states (docs/dependencies.md).
            // Nor are arrays and structures: Ed.3 Table 33 compares
            // ANY_ELEMENTARY, as CODESYS, TwinCAT and PLCnext do.
            Eq | Ne | Lt | Le | Gt | Ge
                if matches!(a, Ty::Array { .. } | Ty::Struct(_)) || matches!(b, Ty::Array { .. } | Ty::Struct(_)) =>
            {
                self.error(
                    Code::OperandTypes,
                    span,
                    format!(
                        "{sym} compares elementary values (Ed.3 Table 33), not {a} and {b}: compare their elements or fields"
                    ),
                );
                Ty::Elem(Elem::Bool)
            }
            Eq | Ne | Lt | Le | Gt | Ge if matches!(a, Ty::Fb(_)) || matches!(b, Ty::Fb(_)) => {
                self.error(
                    Code::OperandTypes,
                    span,
                    format!("{sym} does not compare function block instances ({a} and {b}): compare their variables"),
                );
                Ty::Elem(Elem::Bool)
            }
            Eq | Ne | Lt | Le | Gt | Ge => {
                // A bit string and a number (bit-string-arithmetic): the
                // bit string as the unsigned integer of its width.
                let bits = self.options.has(Extension::BitStringArithmetic)
                    && unify(&as_unsigned(a), &as_unsigned(b)).is_some();
                // implicit-narrowing: a ULINT and a signed integer, which
                // no type holds both of, compared by their values.
                let int = |t: &Ty| match t.elem() {
                    Some(e) if self.options.has(Extension::BitStringArithmetic) => e.unsigned_of().unwrap_or(e),
                    Some(e) => e,
                    None => Elem::Bool,
                };
                let by_value = self.options.has(Extension::ImplicitNarrowing) && int(a).is_int() && int(b).is_int();
                if unify(a, b).is_none() && !bits {
                    if by_value {
                        self.error(
                            Code::ImplicitNarrowing,
                            span,
                            format!(
                                "{sym} compares {a} and {b} by their values, which no type holds both of \
                                 (--extension implicit-narrowing); convert one side to say so"
                            ),
                        );
                    } else if int(a).is_int() && int(b).is_int() {
                        fail(
                            self,
                            "compares two values of one type (or by their values: --extension implicit-narrowing)",
                        );
                    } else {
                        fail(self, "compares two values of one type");
                    }
                }
                Ty::Elem(Elem::Bool)
            }
            Add | Sub | Mul | Div | Mod
                if self.options.has(Extension::BitStringArithmetic)
                    && let Some(t) = self.bit_string_arithmetic(op, a, b, span) =>
            {
                t
            }
            // DATE + TIME, DATE - TIME (date-time-arithmetic): a DATE.
            Add | Sub
                if self.options.has(Extension::DateTimeArithmetic)
                    && a.elem() == Some(Elem::Date)
                    && b.elem() == Some(Elem::Time) =>
            {
                Ty::Elem(Elem::Date)
            }
            Add | Sub | Mul | Div => {
                if let Some(t) = time_arithmetic(op, a, b) {
                    return t;
                }
                if !(a.is_num() && b.is_num()) {
                    return fail(self, "takes numbers");
                }
                unify(a, b).unwrap_or_else(|| fail(self, "takes two numbers of one type"))
            }
            Mod => {
                if !(a.is_int() && b.is_int()) {
                    return fail(self, "takes integers");
                }
                unify(a, b).unwrap_or_else(|| fail(self, "takes two integers of one type"))
            }
            Power => {
                let base_ok = matches!(a, Ty::RealLit | Ty::IntLit(_)) || a.elem().is_some_and(Elem::is_real);
                if !base_ok || !b.is_num() {
                    return fail(self, "raises a REAL or LREAL to a number");
                }
                if matches!(a, Ty::IntLit(_)) { Ty::RealLit } else { a.clone() }
            }
        }
    }

    /// An untyped integer literal beside an operand of an integer or bit
    /// string type takes that type (docs/dependencies.md): one outside
    /// it is E0020, here as in the generator, so that a check without a
    /// CONFIGURATION finds what a build would (`i * 60000` of an INT).
    /// W0017: the pointer `from` converted to the number `to`.
    fn pointer_number(&mut self, from: &Ty, to: &Ty, span: Span) {
        let from = match from {
            Ty::Ref(r) => format!("a pointer to an instance of {r}"),
            t => t.to_string(),
        };
        self.error(
            Code::PointerNumber,
            span,
            format!(
                "{from} converted to {to}: a number naming the place it points at, 0 for NULL, as TwinCAT's ADR \
                 gives one; no number converts back to a pointer (docs/behaviour/pointers.md)"
            ),
        );
    }

    /// `widens`: the operator is one literal-widening widens, named when
    /// a wider type would hold the literal.
    pub(super) fn literal_fits(&mut self, other: &Ty, lit: &Ty, at: Span, widens: bool) {
        let (Ty::IntLit(Some(v)), Some(e)) = (lit, other.elem()) else { return };
        if !(e.is_int() || e.unsigned_of().is_some()) {
            return;
        }
        if let Some((lo, hi)) = e.int_range()
            && (*v < lo || *v > hi)
        {
            let hint = match e.widened_for(*v) {
                Some(w) if widens => format!(
                    " (CODESYS and TwinCAT compute it at least 32 bits wide: --extension literal-widening computes it \
                     in {})",
                    w.name()
                ),
                _ => String::new(),
            };
            self.error(Code::LiteralRange, at, format!("{v} is outside {} ({lo}..{hi}){hint}", e.name()));
        }
    }

    /// `+ - * / MOD` with a bit string, under bit-string-arithmetic: two
    /// bit strings, or one and an untyped integer, give the wider bit
    /// string, its arithmetic the unsigned integer's of its width; a bit
    /// string with a number counts as that unsigned integer, and the
    /// result is as the two numbers' (Ed.3's implicit conversions). None
    /// when neither operand is a bit string.
    fn bit_string_arithmetic(&mut self, op: BinaryOp, a: &Ty, b: &Ty, span: Span) -> Option<Ty> {
        let bits = |t: &Ty| t.elem().and_then(Elem::unsigned_of);
        let (ua, ub) = (bits(a), bits(b));
        if ua.is_none() && ub.is_none() {
            return None;
        }
        let bitlike = |t: &Ty| bits(t).is_some() || matches!(t, Ty::IntLit(_));
        if bitlike(a) && bitlike(b) {
            // Checked as the unsigned integers; the result is the wider
            // bit string, unify's of the two.
            let t = self.binary(op, &as_unsigned(a), &as_unsigned(b), span);
            return Some(if t.is_unknown() { t } else { unify(a, b).unwrap_or(t) });
        }
        Some(self.binary(op, &as_unsigned(a), &as_unsigned(b), span))
    }

    // ---- calls ----------------------------------------------------

    fn call(&mut self, callee: &Expr, args: &[Arg], span: Span) -> Ty {
        if let ExprKind::Name(id) = &callee.kind {
            let key = upper(&id.text);
            // program-instances: "A program call is not allowed in a
            // function" (CODESYS).
            if let Some(prg) = key.strip_prefix(crate::program_inst::INSTANCE)
                && self.pou_kind == Some(PouKind::Function)
                && self.globals.contains_key(&key)
            {
                self.error(
                    Code::BadCall,
                    id.span,
                    format!(
                        "PROGRAM {prg} is called from a PROGRAM, a block or a method, not a FUNCTION, as in CODESYS"
                    ),
                );
            }
            // action-call: an action of the own instance, called bare,
            // run once against it (Ed.3 6.7.4 leaves this to a step, so
            // without the extension it is still E0016).
            if !self.locals.contains_key(&key) && !self.pous.contains_key(&key) {
                let owner = self.this_type.clone().unwrap_or_else(|| self.pou_key.clone());
                if self.action_info(&owner, &id.text).is_some() {
                    if !self.options.has(Extension::ActionCall) {
                        self.error(
                            Code::BadCall,
                            id.span,
                            format!(
                                "'{}' is an ACTION of {owner}: a step runs it, through its action association \
                                 (Ed.3 6.7.4), and nothing calls it bare; write it as a METHOD to call it, or \
                                 --extension action-call calls it so",
                                id.text
                            ),
                        );
                        self.args_only(args);
                        return Ty::Unknown;
                    }
                    return self.action_call(&owner, id, args, span);
                }
            }
            // A method of the own instance called bare: Ed.3 writes THIS
            // (OO.md D3); codesys-oo rewrote it already where it is on.
            if !self.locals.contains_key(&key)
                && !self.pous.contains_key(&key)
                && let Some(t) = self.this_type.clone()
                && self.find_method(&t, &key).is_some()
            {
                self.error(
                    Code::UnknownName,
                    id.span,
                    format!(
                        "'{}' is a method of {t}: called on the own instance as THIS.{}(...) (Ed.3 6.6.5.7.2; \
                         OO.md D3); CODESYS and TwinCAT call it bare, --extension codesys-oo",
                        id.text, id.text
                    ),
                );
                self.args_only(args);
                return Ty::Unknown;
            }
            if key == "SUPER" {
                return self.super_body(args, span);
            }
            // shadowing: a local of the name that cannot be called (not an
            // instance) leaves a call to the function, as CODESYS does.
            let shadowed = self.options.has(Extension::Shadowing)
                && self.locals.get(&key).is_some_and(|v| !matches!(v.ty, Ty::Fb(_) | Ty::Itf(_)));
            // recursion: `F(n - 1)` in F's own body calls F; its name
            // alone is still its result.
            let own = self.options.has(Extension::Recursion)
                && key == self.pou_key
                && self.pous.get(&key).is_some_and(|p| p.kind == PouKind::Function);
            if !self.locals.contains_key(&key) || shadowed || own {
                if let Some(pou) = self.pous.get(&key).copied() {
                    return match pou.kind {
                        PouKind::Function => {
                            let ret = match &pou.return_type {
                                Some(rt) => self.resolve_spec(rt, false),
                                None => Ty::Void,
                            };
                            self.call_args(&key, Callee::Function, args, span);
                            self.record_call(CallTo::Exactly(key.clone()), span);
                            ret
                        }
                        PouKind::FunctionBlock => {
                            self.error(
                                Code::BadCall,
                                id.span,
                                format!(
                                    "'{}' is a FUNCTION_BLOCK type: declare an instance and call the instance",
                                    id.text
                                ),
                            );
                            self.args_only(args);
                            Ty::Unknown
                        }
                        PouKind::Class | PouKind::Method => {
                            self.error(
                                Code::BadCall,
                                id.span,
                                format!("'{}' is a CLASS: declare an instance and call its methods", id.text),
                            );
                            self.args_only(args);
                            Ty::Unknown
                        }
                        PouKind::Program => {
                            let hint = self.program_hint();
                            self.error(
                                Code::BadCall,
                                id.span,
                                format!("'{}' is a PROGRAM: a task runs it{hint}", id.text),
                            );
                            self.args_only(args);
                            Ty::Unknown
                        }
                        PouKind::Interface => {
                            self.error(
                                Code::BadCall,
                                id.span,
                                format!("'{}' is an INTERFACE: declare a variable of it and call its methods", id.text),
                            );
                            self.args_only(args);
                            Ty::Unknown
                        }
                    };
                }
                if std_fb(&key).is_some() {
                    self.error(
                        Code::BadCall,
                        id.span,
                        format!("'{}' is a function block type: declare an instance and call the instance", id.text),
                    );
                    self.args_only(args);
                    return Ty::Unknown;
                }
                // A reference or an address lets what it names be written
                // through it: counted as written (internal-reads).
                if key == "REF" {
                    self.place_depth += 1;
                    let t = self.ref_call(args, span);
                    self.place_depth -= 1;
                    return t;
                }
                if key == "LOWER_BOUND" || key == "UPPER_BOUND" {
                    return self.bound_call(&key, args, span);
                }
                // var-info: what is known of a variable.
                if key == "__VARINFO" && self.options.has(Extension::VarInfo) {
                    return self.var_info_call(args, span);
                }
                // query-interface: `b ?= a`, giving whether b holds one.
                if key == "__QUERYINTERFACE" && self.options.has(Extension::QueryInterface) {
                    return self.query_itf_call(args, span);
                }
                // query-pointer: `p ?= a`, p a POINTER TO a block.
                if key == "__QUERYPOINTER" && self.options.has(Extension::QueryPointer) {
                    return self.query_ptr_call(args, span);
                }
                // dynamic-memory: a task's pool.
                if key == "__NEW" && self.options.has(Extension::DynamicMemory) {
                    return self.new_call(args, span);
                }
                if key == "__DELETE" && self.options.has(Extension::DynamicMemory) {
                    return self.delete_call(args, span);
                }
                // method-in-outs: a block's VAR_IN_OUT tested in a method,
                // `__ISVALIDREF(io)` or `__ISVALIDREF(THIS.io)`: TRUE once a
                // call of the block has bound it. Not a use of it.
                if key == "__ISVALIDREF"
                    && let [Arg::Positional(x)] = args
                    && let Some(k) = self.tested_inout(x)
                {
                    self.out.inout_tests.insert(x.span, k);
                    return Ty::Elem(Elem::Bool);
                }
                if key == "__ISVALIDREF" && self.options.has(Extension::ReferenceTo) {
                    let [Arg::Positional(x)] = args else {
                        self.error(Code::BadCall, span, "__ISVALIDREF takes one REFERENCE TO: __ISVALIDREF(r)");
                        self.args_only(args);
                        return Ty::Elem(Elem::Bool);
                    };
                    let t = self.raw_expr(x);
                    if !matches!(t, Ty::Reference(_) | Ty::Unknown) {
                        self.error(Code::OperandTypes, x.span, format!("__ISVALIDREF takes a REFERENCE TO, not {t}"));
                    }
                    return Ty::Elem(Elem::Bool);
                }
                // ADR and SIZEOF: CODESYS's (pointers.rs).
                if matches!(key.as_str(), "ADR" | "SIZEOF") {
                    if self.options.has(Extension::Pointers) {
                        if key == "ADR" {
                            self.place_depth += 1;
                            let t = self.adr_call(args, span);
                            self.place_depth -= 1;
                            return t;
                        }
                        return self.sizeof_call(args, span);
                    }
                    self.error(
                        Code::UnknownName,
                        id.span,
                        format!(
                            "{key} is CODESYS's, no function of Ed.3's: --extension pointers; in the standard, REF() \
                             references a variable"
                        ),
                    );
                    self.args_only(args);
                    return Ty::Unknown;
                }
                // `TIME()`: CODESYS's and TwinCAT's clock (time-function).
                if key == "TIME" && args.is_empty() {
                    if !self.options.has(Extension::TimeFunction) {
                        self.error(
                            Code::UnknownName,
                            id.span,
                            "TIME() is CODESYS's and TwinCAT's clock, no function of Ed.3's: --extension \
                             time-function; in the standard, TON, TOF and TP measure time",
                        );
                    }
                    return Ty::Elem(Elem::Time);
                }
                if let Some(mut sig) = std_sig(&key) {
                    use crate::stdlib::{Class, Kind};
                    // integer-shifts: an integer shifted, a bit string as N.
                    if matches!(key.as_str(), "SHL" | "SHR" | "ROL" | "ROR")
                        && self.options.has(Extension::IntegerShifts)
                    {
                        sig.inputs = vec![("IN", Kind::Common(Class::AnyIntBit)), ("N", Kind::Class(Class::AnyIntBit))];
                    }
                    // integer-expt: an integer base, widened (stdcall.rs).
                    if key == "EXPT" && self.options.has(Extension::IntegerExpt) {
                        sig.inputs[0].1 = Kind::Common(Class::AnyNum);
                    }
                    if key == "TRUNC" {
                        self.error(
                            Code::TruncDeprecated,
                            id.span,
                            "TRUNC without a type is deprecated since Ed.3 and gives DINT: write TRUNC_DINT, \
                             or TRUNC_INT and the others for another type",
                        );
                    }
                    return self.std_call(&key, sig, args, span);
                }
            }
        }
        let t = match &callee.kind {
            ExprKind::Member(base, m) => {
                if matches!(&base.kind, ExprKind::Name(s) if s.is("SUPER")) {
                    return self.super_method(m, args, span);
                }
                // The instance a method is called on is read (internal-reads:
                // a method of a block's internal instance, as CODESYS and
                // TwinCAT call it, warned); a block called by its own name
                // through it is written (below).
                let bt = self.expr(base);
                if let Ty::Fb(owner) = &bt
                    && let Some((def, method)) = self.find_method(owner, &m.text)
                {
                    return self.method_call(&def, method, m, args, span);
                }
                // Through an interface: bound at run time to the method of
                // the instance it references (Ed.3 6.6.6.5.2).
                if let Ty::Itf(i) = &bt
                    && let Some((def, proto)) = self.itf_method(i, &upper(&m.text))
                {
                    let key = crate::method_key(&def, &m.text);
                    let ret = match &proto.return_type {
                        Some(rt) => self.resolve_spec(rt, false),
                        None => Ty::Void,
                    };
                    self.call_args(&key, Callee::Function, args, span);
                    self.out.method_calls.insert(span, key);
                    self.record_call(CallTo::Itf(i.clone(), upper(&m.text)), span);
                    return ret;
                }
                // action-call: `fb.act()`, an ACTION run once, against
                // the instance, as a METHOD without inputs or a result
                // would be (Ed.3's own terms).
                if let Ty::Fb(owner) = &bt
                    && self.options.has(Extension::ActionCall)
                    && self.action_info(owner, &m.text).is_some()
                {
                    return self.action_call(owner, m, args, span);
                }
                // internal-reads: another block's internal instance
                // called through it, `a.inner(...)`, as TwinCAT compiles
                // TcOpen's, warned; its inputs are given by the call, the
                // instance itself never assigned.
                if let Ty::Fb(owner) = &bt
                    && self.options.has(Extension::InternalReads)
                    && self.place_depth == 0
                    && self.is_plain_var_member(owner, &upper(&m.text))
                    && self.pous.get(owner).is_some_and(|p| p.kind == PouKind::FunctionBlock)
                    // A type not found (its error said where declared,
                    // a library not given) taken as a block's.
                    && let Some(t @ (Ty::Fb(_) | Ty::Unknown)) = self.var_type(owner, &upper(&m.text))
                {
                    self.error(
                        Code::InternalRead,
                        m.span,
                        format!(
                            "'{}' is internal to {owner}, called here from outside, as TwinCAT compiles it \
                             (--extension internal-reads); Ed.3 sees only a block's inputs and outputs, and \
                             CODESYS's and Beckhoff's help only reads: give {owner} a METHOD that calls it",
                            m.text
                        ),
                    );
                    self.out.exprs.insert(callee.span, t.clone());
                    t
                } else {
                    self.place_depth += 1;
                    let t = self.member(&bt, m);
                    self.place_depth -= 1;
                    self.out.exprs.insert(callee.span, t.clone());
                    t
                }
            }
            _ => self.expr(callee),
        };
        match t {
            Ty::Fb(fb) if self.pous.get(&fb).is_some_and(|p| p.kind == PouKind::Class) => {
                self.error(
                    Code::BadCall,
                    callee.span,
                    format!("an instance of the CLASS {fb} is not called: call one of its methods (Ed.3 6.6.5.2)"),
                );
                self.args_only(args);
                Ty::Unknown
            }
            Ty::Fb(fb) => {
                if let Some(n) = self.input_instance(callee) {
                    self.error(
                        Code::BadCall,
                        callee.span,
                        format!(
                            "'{n}' is a function block instance given as an input: it is read, not called (Ed.3 6.6.3.4 rule 7: one given as a VAR_IN_OUT is called)"
                        ),
                    );
                }
                self.call_args(&fb, Callee::FunctionBlock, args, span);
                self.record_call(CallTo::Body(fb.clone()), span);
                Ty::Void
            }
            Ty::Unknown => {
                self.args_only(args);
                Ty::Unknown
            }
            // `F(n - 1)` in F's own body: F there is its result.
            other
                if matches!(&callee.kind, ExprKind::Name(id)
                if upper(&id.text) == self.pou_key
                    || self.pou_key.ends_with(&format!("__{}", upper(&id.text)))) =>
            {
                self.error(
                    Code::BadCall,
                    callee.span,
                    format!(
                        "{} here is the function's result, a {other}: a FUNCTION or method does not call itself - recursion, which Ed.3 6.6.1 leaves to the implementer, iecf does not allow; --extension recursion allows it{}",
                        callee_name(callee),
                        if self.this_type.is_some() { ", a method calling itself as THIS.m(...)" } else { "" }
                    ),
                );
                self.args_only(args);
                Ty::Unknown
            }
            other => {
                self.error(Code::BadCall, callee.span, format!("{other} cannot be called"));
                self.args_only(args);
                Ty::Unknown
            }
        }
    }

    /// The base type SUPER names here: in a method or body of a derived
    /// type (Ed.3 6.6.5.7.3), else an error at `at`.
    fn super_type(&mut self, at: Span, what: &str) -> Option<String> {
        let base = self.this_type.as_ref().and_then(|t| self.bases.get(t)).cloned();
        if base.is_none() {
            self.error(
                Code::BadObject,
                at,
                format!("SUPER is the base type's: {what} in a type that EXTENDS one (Ed.3 6.6.5.7.3)"),
            );
        }
        base
    }

    /// `SUPER.m(...)`: the base's method, bound statically (Ed.3
    /// 6.6.5.7.3), its access checked as the base's.
    fn super_method(&mut self, m: &Ident, args: &[Arg], span: Span) -> Ty {
        let Some(base) = self.super_type(span, "SUPER.m() calls a method") else {
            self.args_only(args);
            return Ty::Unknown;
        };
        let Some((def, method)) = self.find_method(&base, &m.text) else {
            self.error(Code::UnknownName, m.span, format!("{base} has no method '{}' for SUPER to call", m.text));
            self.args_only(args);
            return Ty::Unknown;
        };
        if method.specs.abstract_.is_some() {
            self.error(
                Code::BadObject,
                m.span,
                format!("{def}.{} is ABSTRACT: it has no statements for SUPER to run (Ed.3 6.6.5.8.3)", m.text),
            );
        }
        self.static_call = true;
        self.method_call(&def, method, m, args, span)
    }

    /// super-calls: `SUPER.x`, a base's variable (the instance's own, as
    /// `THIS.x`), or a base's property, its accessor bound statically as
    /// `SUPER.m()`'s method.
    fn super_member(&mut self, m: &Ident, span: Span, place: bool) -> Ty {
        let Some(base) = self.super_type(span, "SUPER.x reads a base's variable or property") else {
            return Ty::Unknown;
        };
        let key = upper(&m.text);
        let this = self.this_type.clone().unwrap_or_default();
        let inherited = self.inherited_vars(&this).iter().any(|(_, _, n)| n.is(&key));
        if inherited && self.own_vars.contains(&key) && !self.shadowed.contains(&key) {
            self.out.this_members.insert(span);
            let name = Expr { kind: ExprKind::Name(m.clone()), span };
            return if place { self.place(&name) } else { self.expr(&name) };
        }
        self.static_call = true;
        let t = self.property(&Ty::Fb(base.clone()), m, span, None);
        self.static_call = false;
        t.unwrap_or_else(|| {
            self.error(
                Code::UnknownName,
                m.span,
                format!("{base} has no variable or property '{}' for SUPER to reach", m.text),
            );
            Ty::Unknown
        })
    }

    /// `SUPER()` in a derived block's body: the base's body, once and
    /// not in a loop, never in a method (Ed.3 6.6.7.2.9).
    fn super_body(&mut self, args: &[Arg], span: Span) -> Ty {
        let Some(base) = self.super_type(span, "SUPER() runs the base's body") else {
            self.args_only(args);
            return Ty::Void;
        };
        // super-calls: CODESYS's SUPER^(args), SUPER^() in a method, more
        // than once or in a loop: the base's body called as an instance
        // of it would be, its arguments checked so.
        if self.options.has(Extension::SuperCalls) {
            if self.pous.get(&base).is_some_and(|p| p.kind == PouKind::Class) {
                self.error(
                    Code::BadObject,
                    span,
                    format!("{base} is a CLASS: it has no body for SUPER() to run (Ed.3 6.6.5.2)"),
                );
                self.args_only(args);
            } else if !args.is_empty() {
                // An in-out not given keeps the instance's own binding,
                // its caller's: the base's in-outs are the instance's.
                self.super_call = Some(span);
                self.call_args(&base, Callee::FunctionBlock, args, span);
                self.super_call = None;
            }
            self.record_call(CallTo::Exactly(base), span);
            return Ty::Void;
        }
        self.args_only(args);
        let why = if self.pou_kind != Some(PouKind::FunctionBlock) {
            Some("SUPER() is for a function block's body, not a method (Ed.3 6.6.7.2.9 rule 5); CODESYS's SUPER^() in a method, --extension super-calls".to_string())
        } else if self.pous.get(&base).is_some_and(|p| p.kind == PouKind::Class) {
            Some(format!("{base} is a CLASS: it has no body for SUPER() to run (Ed.3 6.6.5.2)"))
        } else if !args.is_empty() {
            Some(
                "SUPER() has no parameters: the base's body runs on the instance's own inputs (Ed.3 6.6.7.2.9 rule 2); \
                 CODESYS's SUPER^(x := ...), --extension super-calls"
                    .to_string(),
            )
        } else if self.loop_depth > 0 {
            Some(
                "SUPER() is not in a loop (Ed.3 6.6.7.2.9); CODESYS calls it there, --extension super-calls"
                    .to_string(),
            )
        } else if self.super_body.is_some() {
            Some("SUPER() is called once in a body (Ed.3 6.6.7.2.9); CODESYS calls it more often, --extension super-calls".to_string())
        } else {
            None
        };
        match why {
            Some(w) => self.error(Code::BadObject, span, w),
            None => self.super_body = Some(span),
        }
        self.record_call(CallTo::Exactly(base), span);
        Ty::Void
    }

    /// `inst.m(...)` or `THIS.m(...)`: the method's access checked, its
    /// arguments as a FUNCTION's (Ed.3 6.6.5.4.5, Table 50).
    /// For a dotted name nothing declares, `TcoCore.TcoObject`: that its
    /// first part may be a CODESYS library, given with `--library` -
    /// unless a namespace of that name is there (its elements' keys,
    /// namespaces taken out, hold `NAME__`).
    fn library_hint(&self, name: &str) -> String {
        let Some((lib, _)) = name.split_once('.') else { return String::new() };
        if lib.eq_ignore_ascii_case("__SYSTEM") {
            return " (__SYSTEM.TYPE_CLASS is CODESYS's, the type class of an ANY input: --extension any-input)"
                .to_string();
        }
        let part = format!("{}__", upper(lib));
        let inner = format!("__{part}");
        let known = self.pous.keys().chain(self.types.keys()).any(|k| k.starts_with(&part) || k.contains(&inner));
        if known {
            return String::new();
        }
        format!(
            " (if {lib} is a library, as CODESYS names one, give its files with --library {lib}=PATH: \
             docs/behaviour/namespaces.md)"
        )
    }

    /// The structures `key` extends, the nearest first (struct-extends).
    fn struct_bases(&self, key: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut at = key.to_string();
        while let Some(b) = self.types.get(&at).and_then(|t| t.extends.as_ref()).map(|b| upper(&b.text)) {
            if b == key || out.contains(&b) {
                break;
            }
            out.push(b.clone());
            at = b;
        }
        out
    }

    /// Whether an instance of `ty` has an FB_init to call (fb-init): a
    /// block's of its own or a base's.
    fn has_fb_init(&self, ty: &Ty) -> bool {
        matches!(ty, Ty::Fb(k) if self.find_method(k, "FB_INIT").is_some())
    }

    /// Whether `ty` is an instance whose type has an FB_init, or an
    /// array, of arrays at any depth, of them (fb-init).
    fn array_sets_up(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Array { elem, .. } => self.array_sets_up(elem),
            t => self.has_fb_init(t),
        }
    }

    /// fb-init: the FB_init calls of each element of `var`, an array
    /// (of arrays) `ty` of instances, the same arguments given each:
    /// those of one element, `var[lo, ...]`, checked once, the generator
    /// making them for each in loops over the indices, row by row.
    fn array_fb_inits(&mut self, ty: &Ty, var: &Expr, args: &[Arg], at: Span, calls: &mut Vec<crate::FbInitCall>) {
        let f = var.span.file;
        let (s, e) = (var.span.start, var.span.end);
        let mut target = var.clone();
        let mut loops = Vec::new();
        let mut t = ty;
        // Spans of their own, past the name, the generator's to find.
        while let Ty::Array { elem, dims } = t {
            let mut ix = Vec::new();
            for d in dims {
                let Some((lo, hi)) = *d else {
                    self.error(
                        Code::NotYetSupported,
                        var.span,
                        "an array of instances whose type has an FB_init is set up only with constant bounds \
                         (fb-init)",
                    );
                    return;
                };
                let sp = Span::new(f, s, e + 64 + loops.len() as u32);
                ix.push(Expr {
                    kind: ExprKind::Literal(Literal {
                        kind: LiteralKind::Int,
                        type_prefix: None,
                        negative: false,
                        text: lo.to_string(),
                        span: sp,
                    }),
                    span: sp,
                });
                loops.push((sp, lo, hi));
            }
            let sp = Span::new(f, s, e + 32 + loops.len() as u32);
            target = Expr { kind: ExprKind::Index(Box::new(target), ix), span: sp };
            t = elem;
        }
        if !matches!(t, Ty::Fb(_)) {
            let at = if args.is_empty() { var.span } else { at };
            self.error(
                Code::BadCall,
                at,
                "arguments where it is declared take an instance of a function block (its FB_init)",
            );
            return;
        }
        let mut c = Vec::new();
        self.fb_init_chain(t, &target, args, at, &mut c);
        calls.extend(c.into_iter().map(|call| crate::FbInitCall { call, loops: loops.clone() }));
    }

    /// Whether a structure `key` holds, at any depth, a block member to
    /// set up by its FB_init: one given arguments, or whose type has one.
    fn struct_sets_up(&mut self, key: &str, depth: usize) -> bool {
        if depth > 16 {
            return false;
        }
        let Some(TypeDef::Struct { fields, .. }) = self.types.get(key).map(|t| &t.def) else { return false };
        let fields: Vec<&'a VarDecl> = fields.iter().collect();
        fields.iter().any(|f| {
            let t = self.resolve_spec(&f.ty, false);
            f.fb_args.is_some()
                || f.init.as_ref().is_some_and(|i| self.links_in(i))
                || self.array_sets_up(&t)
                || matches!(innermost(&t), Ty::Struct(k) if self.struct_sets_up(k, depth + 1))
        })
    }

    /// Whether the initial value `i` names another member of its
    /// structure somewhere (struct-blocks).
    fn links_in(&self, i: &Init) -> bool {
        match i {
            Init::Expr(e) => self.out.sibling_values.contains(&e.span),
            Init::Struct { fields, .. } => fields.iter().any(|(_, v)| self.links_in(v)),
            Init::Array { elems, .. } => {
                elems.iter().any(|el| el.value.iter().chain(&el.more).any(|v| self.links_in(v)))
            }
        }
    }

    /// The links of `path`'s members' initial values naming another
    /// member (struct-blocks): `path.m.f` := `path.s`, at any depth of
    /// a structure's initial value, a nested structure's own too.
    fn struct_links(&mut self, key: &str, path: &Expr, out: &mut Vec<(Expr, Expr)>, depth: usize) {
        fn walk(i: &Init, target: &Expr, path: &Expr, out: &mut Vec<(Expr, Expr)>, links: &HashSet<Span>) {
            match i {
                Init::Expr(e @ Expr { kind: ExprKind::Name(id), .. }) if links.contains(&e.span) => {
                    let value = Expr { kind: ExprKind::Member(Box::new(path.clone()), id.clone()), span: e.span };
                    out.push((target.clone(), value));
                }
                Init::Struct { fields, .. } => {
                    for (n, v) in fields {
                        let t = Expr { kind: ExprKind::Member(Box::new(target.clone()), n.clone()), span: n.span };
                        walk(v, &t, path, out, links);
                    }
                }
                _ => {}
            }
        }
        if depth > 16 {
            return;
        }
        let Some(TypeDef::Struct { fields, .. }) = self.types.get(key).map(|t| &t.def) else { return };
        let fields: Vec<&'a VarDecl> = fields.iter().collect();
        for f in fields {
            let t = self.resolve_spec(&f.ty, false);
            for n in &f.names {
                let member = Expr { kind: ExprKind::Member(Box::new(path.clone()), n.clone()), span: n.span };
                if let Some(i) = &f.init {
                    walk(i, &member, path, out, &self.out.sibling_values);
                }
                if let Ty::Struct(k) = &t {
                    let k = k.clone();
                    self.struct_links(&k, &member, out, depth + 1);
                }
            }
        }
    }

    /// A structure's members given arguments, `m : T(args)`: CODESYS's
    /// FB_init (fb-init) for a structure's member (struct-blocks), each
    /// checked where a variable of the structure is (`struct_fb_inits`).
    fn check_member_blocks(&mut self, fields: &[VarDecl]) {
        for f in fields {
            let Some((_, at)) = &f.fb_args else { continue };
            if !self.options.has(Extension::FbInit) {
                self.error(
                    Code::UnexpectedToken,
                    *at,
                    "arguments where an instance is declared, `fb : T(...)`, are CODESYS's and TwinCAT's FB_init; \
                     Ed.3 sets an instance up by its initial value, `fb : T := (in := ...)`: or --extension fb-init",
                );
            } else if !self.options.has(Extension::StructBlocks) {
                self.error(
                    Code::NotYetSupported,
                    *at,
                    "a structure's member given FB_init arguments is set up with --extension struct-blocks \
                     (fb-init sets up a PROGRAM's or FUNCTION_BLOCK's own instances)",
                );
            }
        }
    }

    /// struct-blocks: the FB_init calls of the members of `path`, a
    /// structure `key` in a variable of a PROGRAM or FUNCTION_BLOCK: each
    /// block member's (given arguments, or whose type has an FB_init), in
    /// the order declared, a nested structure's at its place. In its
    /// arguments a member's name is that member of the same structure,
    /// THIS (THIS^) the structure itself.
    fn struct_fb_inits(&mut self, key: &str, path: &Expr, calls: &mut Vec<crate::FbInitCall>, depth: usize) {
        if depth > 16 {
            return;
        }
        let Some(TypeDef::Struct { fields, .. }) = self.types.get(key).map(|t| &t.def) else { return };
        let fields: Vec<&'a VarDecl> = fields.iter().collect();
        let names: Vec<String> = fields.iter().flat_map(|f| f.names.iter().map(|n| upper(&n.text))).collect();
        for f in fields {
            let t = self.resolve_spec(&f.ty, false);
            for n in &f.names {
                let member = Expr { kind: ExprKind::Member(Box::new(path.clone()), n.clone()), span: n.span };
                match &t {
                    Ty::Struct(k) => {
                        let k = k.clone();
                        self.struct_fb_inits(&k, &member, calls, depth + 1);
                    }
                    Ty::Fb(_) if f.fb_args.is_some() || self.has_fb_init(&t) => {
                        let args: Vec<Arg> = f
                            .fb_args
                            .as_ref()
                            .map(|(a, _)| a.iter().map(|a| struct_arg(a, path, &names)).collect())
                            .unwrap_or_default();
                        let at = f.fb_args.as_ref().map_or(n.span, |g| g.1);
                        let mut c = Vec::new();
                        self.fb_init_chain(&t, &member, &args, at, &mut c);
                        calls.extend(c.into_iter().map(|call| crate::FbInitCall { call, loops: Vec::new() }));
                    }
                    Ty::Array { .. } if f.fb_args.is_none() && matches!(innermost(&t), Ty::Struct(_)) => {
                        let Ty::Struct(k) = innermost(&t) else { continue };
                        let k = k.clone();
                        if self.struct_sets_up(&k, depth + 1) {
                            self.error(
                                Code::NotYetSupported,
                                n.span,
                                format!(
                                    "{k} holds instances to set up by their FB_init: an array of it is not set up \
                                     yet (struct-blocks)"
                                ),
                            );
                        }
                    }
                    Ty::Array { .. } if f.fb_args.is_some() || self.array_sets_up(&t) => {
                        let args: Vec<Arg> = f
                            .fb_args
                            .as_ref()
                            .map(|(a, _)| a.iter().map(|a| struct_arg(a, path, &names)).collect())
                            .unwrap_or_default();
                        let at = f.fb_args.as_ref().map_or(n.span, |g| g.1);
                        self.array_fb_inits(&t, &member, &args, at, calls);
                    }
                    _ => {}
                }
            }
        }
    }

    /// fb-init: each instance a PROGRAM or FUNCTION_BLOCK declares whose
    /// type has an FB_init, or which is given arguments, `fb : T(args)`:
    /// the call `fb.FB_init(bInitRetains := TRUE, bInCopyCode := FALSE,
    /// args by name)` checked as any method call, from the POU, and kept
    /// for the generator, which makes it as the instance is set up.
    fn check_fb_inits(&mut self, pou: &Pou) {
        let ext = self.options.has(Extension::FbInit);
        for b in &pou.var_blocks {
            for d in &b.decls {
                let given = d.fb_args.as_ref();
                if !ext {
                    if let Some((_, at)) = given {
                        self.error(
                            Code::UnexpectedToken,
                            *at,
                            "arguments where an instance is declared, `fb : T(...)`, are CODESYS's and TwinCAT's \
                             FB_init; Ed.3 sets an instance up by its initial value, `fb : T := (in := ...)`: or \
                             --extension fb-init",
                        );
                    }
                    continue;
                }
                // An in-out is bound to the caller's variable at each call,
                // set up where that is declared: nothing to set up here.
                if b.kind == VarKind::InOut {
                    if let Some((_, at)) = given {
                        self.error(
                            Code::BadCall,
                            *at,
                            "a VAR_IN_OUT is bound to the caller's instance, set up where that is declared: it takes \
                             no FB_init arguments",
                        );
                    }
                    continue;
                }
                // struct-blocks: a structure holding blocks to set up.
                let declared = self.out.decls.get(&d.span).cloned();
                let held = match &declared {
                    Some(Ty::Struct(k)) => Some((k.clone(), false)),
                    Some(t @ Ty::Array { .. }) => match innermost(t) {
                        Ty::Struct(k) => Some((k.clone(), true)),
                        _ => None,
                    },
                    _ => None,
                };
                if given.is_none()
                    && let Some((k, array)) = held
                    && self.struct_sets_up(&k, 0)
                {
                    let not_here = !matches!(pou.kind, PouKind::Program | PouKind::FunctionBlock)
                        || b.kind != VarKind::Var
                        || array;
                    if !self.options.has(Extension::StructBlocks) {
                        self.error(
                            Code::NotYetSupported,
                            d.span,
                            format!(
                                "{k} holds instances to set up by their FB_init: a structure's are set up with \
                                 --extension struct-blocks"
                            ),
                        );
                    } else if not_here {
                        self.error(
                            Code::NotYetSupported,
                            d.span,
                            format!(
                                "{k} holds instances to set up by their FB_init: a variable of it is set up only as \
                                 a PROGRAM's or a FUNCTION_BLOCK's VAR, not in an array (struct-blocks)"
                            ),
                        );
                    } else {
                        let saved = self.this_type.clone();
                        if pou.kind == PouKind::FunctionBlock {
                            self.this_type = Some(self.pou_key.clone());
                        }
                        let mut calls: Vec<crate::FbInitCall> = Vec::new();
                        let mut links = Vec::new();
                        for n in &d.names {
                            let var = Expr { kind: ExprKind::Name(n.clone()), span: n.span };
                            self.struct_links(&k, &var, &mut links, 0);
                            self.struct_fb_inits(&k, &var, &mut calls, 0);
                        }
                        self.this_type = saved;
                        self.out.fb_inits.insert(d.span, calls);
                        if !links.is_empty() {
                            self.out.sibling_links.insert(d.span, links);
                        }
                    }
                    continue;
                }
                // An array of instances: each element's, row by row.
                if let Some(t @ Ty::Array { .. }) = &declared
                    && (given.is_some() || self.array_sets_up(t))
                {
                    let not_here = !matches!(pou.kind, PouKind::Program | PouKind::FunctionBlock)
                        || b.kind != VarKind::Var
                        || d.names.len() != 1;
                    if not_here {
                        let at = given.map_or(d.span, |g| g.1);
                        self.error(
                            Code::NotYetSupported,
                            at,
                            "an array of instances whose type has an FB_init is set up here only as a PROGRAM's or \
                             a FUNCTION_BLOCK's VAR, one name to a declaration (fb-init)",
                        );
                        continue;
                    }
                    let at = given.map_or(d.names[0].span, |g| g.1);
                    let args = given.map(|g| g.0.as_slice()).unwrap_or(&[]);
                    let saved = self.this_type.clone();
                    if pou.kind == PouKind::FunctionBlock {
                        self.this_type = Some(self.pou_key.clone());
                    }
                    let var = Expr { kind: ExprKind::Name(d.names[0].clone()), span: d.names[0].span };
                    let mut calls = Vec::new();
                    self.array_fb_inits(t, &var, args, at, &mut calls);
                    self.this_type = saved;
                    self.out.fb_inits.insert(d.span, calls);
                    continue;
                }
                let Some(Ty::Fb(key)) = declared else {
                    if let Some((_, at)) = given {
                        self.error(
                            Code::BadCall,
                            *at,
                            "arguments where it is declared take an instance of a function block (its FB_init)",
                        );
                    }
                    continue;
                };
                let method = self.find_method(&key, "FB_INIT");
                let Some((_, m)) = method.clone() else {
                    if let Some((args, at)) = given
                        && !args.is_empty()
                    {
                        self.error(
                            Code::BadCall,
                            *at,
                            format!("{key} has no FB_init: its instance takes no arguments"),
                        );
                    }
                    continue;
                };
                let inputs: Vec<String> = m
                    .var_blocks
                    .iter()
                    .filter(|b| b.kind == VarKind::Input)
                    .flat_map(|b| b.decls.iter().flat_map(|d| d.names.iter().map(|n| n.text.clone())))
                    .collect();
                let flags_ok = inputs.len() >= 2
                    && inputs[0].eq_ignore_ascii_case("bInitRetains")
                    && inputs[1].eq_ignore_ascii_case("bInCopyCode");
                if !flags_ok {
                    self.error(
                        Code::BadCall,
                        m.name.span,
                        format!(
                            "{key}'s FB_init has bInitRetains and bInCopyCode, BOOL, as its first inputs, as CODESYS's"
                        ),
                    );
                    continue;
                }
                let not_here = !matches!(pou.kind, PouKind::Program | PouKind::FunctionBlock) || b.kind != VarKind::Var;
                if not_here || d.names.len() != 1 {
                    let at = given.map_or(d.span, |g| g.1);
                    self.error(
                        Code::NotYetSupported,
                        at,
                        "an instance whose type has an FB_init is set up here only as a PROGRAM's or a \
                         FUNCTION_BLOCK's VAR, one name to a declaration (fb-init)",
                    );
                    continue;
                }
                let at = given.map_or(d.names[0].span, |g| g.1);
                let args = given.map(|g| g.0.as_slice()).unwrap_or(&[]);
                let saved = self.this_type.clone();
                if pou.kind == PouKind::FunctionBlock {
                    self.this_type = Some(self.pou_key.clone());
                }
                let var = Expr { kind: ExprKind::Name(d.names[0].clone()), span: d.names[0].span };
                let mut calls = Vec::new();
                self.fb_init_chain(&Ty::Fb(key), &var, args, at, &mut calls);
                self.this_type = saved;
                let calls = calls.into_iter().map(|call| crate::FbInitCall { call, loops: Vec::new() }).collect();
                self.out.fb_inits.insert(d.span, calls);
            }
        }
    }

    /// The FB_init calls that set up `var`, an instance of `ty`: each
    /// type of its chain that declares its own, the base's first, as
    /// CODESYS calls them, each bound to that type's, the same arguments
    /// given each (a derived one has its base's parameters, and may add
    /// some); each checked here.
    fn fb_init_chain(&mut self, ty: &Ty, var: &Expr, args: &[Arg], at: Span, calls: &mut Vec<Expr>) {
        let Ty::Fb(key) = ty else { return };
        let Some((_, m)) = self.find_method(key, "FB_INIT") else {
            if !args.is_empty() {
                self.error(Code::BadCall, at, format!("{key} has no FB_init: its instance takes no arguments"));
            }
            return;
        };
        let inputs: Vec<String> = m
            .var_blocks
            .iter()
            .filter(|b| b.kind == VarKind::Input)
            .flat_map(|b| b.decls.iter().flat_map(|d| d.names.iter().map(|n| n.text.clone())))
            .collect();
        if !(inputs.len() >= 2
            && inputs[0].eq_ignore_ascii_case("bInitRetains")
            && inputs[1].eq_ignore_ascii_case("bInCopyCode"))
        {
            self.error(
                Code::BadCall,
                m.name.span,
                format!("{key}'s FB_init has bInitRetains and bInCopyCode, BOOL, as its first inputs, as CODESYS's"),
            );
            return;
        }
        let mut chain: Vec<String> = self.ancestors(key);
        chain.reverse();
        chain.push(key.clone());
        for (level, t) in chain.iter().enumerate() {
            let mk = crate::method_key(t, "FB_INIT");
            let Some(own) = self.pous.get(&mk).copied() else { continue };
            let own_inputs: Vec<String> = own
                .var_blocks
                .iter()
                .filter(|b| b.kind == VarKind::Input)
                .flat_map(|b| b.decls.iter().flat_map(|d| d.names.iter().map(|n| n.text.clone())))
                .collect();
            let extra = if own_inputs.len() >= 2 { &own_inputs[2..] } else { &[][..] };
            let call = fb_init_call(var, args, extra, at, level as u32);
            let ExprKind::Call { callee, args: given_args } = &call.kind else { continue };
            let ExprKind::Member(target, ident) = &callee.kind else { continue };
            self.expr(target);
            // A derived type's own may add parameters: its base's given
            // only those it has.
            let mine: Vec<Arg> = given_args
                .iter()
                .filter(|a| match a {
                    Arg::Input(n, _) => own_inputs.iter().any(|p| n.is(p)),
                    _ => true,
                })
                .cloned()
                .collect();
            let t_ret = self.method_call(t, own, ident, &mine, call.span);
            self.out.exprs.insert(call.span, t_ret);
            calls.push(Expr { kind: ExprKind::Call { callee: callee.clone(), args: mine }, span: call.span });
        }
    }

    /// method-in-outs: a block whose methods use its in-out `param` keeps
    /// what a call binds there past the call; a temporary of the caller
    /// (a VAR_TEMP, a FUNCTION's or method's variable, an in-out of its
    /// own) would be gone when a method used it (E0027). A method's own
    /// in-out given there is kept by the method too, each call of it
    /// checked instead (kept.rs).
    fn inout_kept(&mut self, key: &str, param: &str, arg: &Expr) {
        if !self.options.has(Extension::MethodInOuts) {
            return;
        }
        let used = std::iter::once(key.to_string()).chain(self.ancestors(key)).any(|k| {
            self.pous.get(&k).is_some_and(|p| p.methods.iter().any(|m| m.body.iter().any(|s| stmt_names(s, param))))
        });
        if used && self.address_of_temp(arg) {
            if let Some(own) = self.own_method_inout(arg) {
                let why =
                    format!("it gives it to the in-out {param} of {key}, which a method of {key} uses after the call");
                self.kept_inouts.entry((self.pou_key.clone(), own)).or_insert(why);
                return;
            }
            self.error(
                Code::ReferenceNotKept,
                arg.span,
                format!(
                    "a method of {key} uses its in-out {param} after the call (method-in-outs): this variable may \
                     be gone by then - a VAR_TEMP, a FUNCTION's or method's, an in-out - so give one that lives as \
                     long as the instance"
                ),
            );
        }
    }

    /// properties: `m` of a value of type `bt` read (`value` None) or
    /// assigned `value`, when it is a CODESYS PROPERTY - checked as the
    /// call of its getter, `x.PROPERTY_GET_m()`, or its setter, `x.PROPERTY_SET_m(m :=
    /// value)`, and kept, by `span`, for the rewrite the generator reads
    /// (properties.rs). None when `m` is no property of `bt`.
    fn property(&mut self, bt: &Ty, m: &Ident, span: Span, value: Option<&Expr>) -> Option<Ty> {
        if !self.options.has(Extension::Properties) {
            return None;
        }
        let key = upper(&m.text);
        let (get, set) = (format!("PROPERTY_GET_{key}"), format!("PROPERTY_SET_{key}"));
        let (has_get, has_set) = match bt {
            Ty::Fb(owner) => (self.find_method(owner, &get).is_some(), self.find_method(owner, &set).is_some()),
            Ty::Itf(i) => (self.itf_method(i, &get).is_some(), self.itf_method(i, &set).is_some()),
            _ => return None,
        };
        if !has_get && !has_set {
            return None;
        }
        // Assigned with no SET, its GET giving a REFERENCE TO: the GET
        // called and what it references written, as `r := v` writes a
        // REFERENCE TO's (CODESYS's `HideOverride := TRUE` of `PROPERTY
        // HideOverride : REFERENCE TO BOOL`): the assignment's own, the
        // property read there as a place.
        if value.is_some() && !has_set && has_get {
            let getter = match bt {
                Ty::Fb(owner) => self.find_method(owner, &get).map(|(_, m)| m),
                Ty::Itf(i) => self.itf_method(i, &get).map(|(_, m)| m),
                _ => None,
            };
            if getter
                .and_then(|m| m.return_type.as_ref())
                .is_some_and(|rt| matches!(self.resolve_spec(rt, false), Ty::Reference(_)))
            {
                return None;
            }
        }
        // A getter's REFERENCE TO, REF_TO or POINTER TO: what it
        // references is written through it, a part as a whole (TcOpen's
        // `Status.State.x := ...`).
        let through_ref = value.is_none() && has_get && {
            let getter = match bt {
                Ty::Fb(owner) => self.find_method(owner, &get).map(|(_, m)| m),
                Ty::Itf(i) => self.itf_method(i, &get).map(|(_, m)| m),
                _ => None,
            };
            getter.and_then(|m| m.return_type.as_ref()).is_some_and(|rt| {
                matches!(self.resolve_spec(rt, false), Ty::Reference(_) | Ty::Ref(_) | Ty::Pointer(_))
            })
        };
        if value.is_none() && self.place_depth > 0 && !through_ref {
            // Once for the place, which the assignment may look at twice.
            if !self.prop_refused.insert(m.span) {
                return Some(Ty::Unknown);
            }
            self.error(
                Code::NotAssignable,
                m.span,
                format!(
                    "the property {} is read and assigned, not a variable: not written through `=>`, an in-out, \
                     REF() or a part (properties)",
                    m.text
                ),
            );
            return Some(Ty::Unknown);
        }
        let (name, args) = match value {
            None if has_get => (get, Vec::new()),
            Some(v) if has_set => (set, vec![Arg::Input(m.clone(), v.clone())]),
            _ => {
                let (what, lacks) = if value.is_some() { ("assigned", "SET") } else { ("read", "GET") };
                self.error(
                    Code::NotAssignable,
                    m.span,
                    format!("the property {} has no {lacks}: it is not {what} (properties)", m.text),
                );
                return Some(Ty::Unknown);
            }
        };
        let id = Ident { text: name.clone(), span: m.span };
        let t = match bt {
            Ty::Fb(owner) => {
                let (def, method) = self.find_method(owner, &name)?;
                self.method_call(&def, method, &id, &args, span)
            }
            Ty::Itf(i) => {
                let (def, proto) = self.itf_method(i, &name)?;
                let mkey = crate::method_key(&def, &name);
                let ret = match &proto.return_type {
                    Some(rt) => self.resolve_spec(rt, false),
                    None => Ty::Void,
                };
                self.call_args(&mkey, Callee::Function, &args, span);
                self.out.method_calls.insert(span, mkey);
                self.record_call(CallTo::Itf(i.clone(), name.clone()), span);
                ret
            }
            _ => return None,
        };
        // The accessor's call is at `span` (properties.rs).
        self.out.exprs.insert(span, t.clone());
        if value.is_some() {
            self.out.prop_writes.insert(span);
        } else {
            self.out.prop_reads.insert(span);
        }
        Some(t)
    }

    /// A bare name, in a method or body of a block, that is a property of
    /// the block (or its base) and no variable here (properties).
    fn own_property(&self, id: &Ident) -> bool {
        let key = upper(&id.text);
        self.options.has(Extension::Properties)
            && !self.locals.contains_key(&key)
            && self.this_type.as_deref().is_some_and(|t| {
                self.find_method(t, &format!("PROPERTY_GET_{key}")).is_some()
                    || self.find_method(t, &format!("PROPERTY_SET_{key}")).is_some()
            })
    }

    /// `x.p := v` or, in its block, `p := v`, where p is a property: its
    /// setter called (properties). False when the target is no property.
    fn property_set(&mut self, target: &Expr, value: &Expr, span: Span) -> bool {
        if !self.options.has(Extension::Properties) {
            return false;
        }
        match &target.kind {
            ExprKind::Name(id) if self.own_property(id) => {
                let owner = self.this_type.clone().unwrap_or_default();
                self.property(&Ty::Fb(owner), id, span, Some(value)).is_some()
            }
            ExprKind::Member(base, m) => {
                // Only where some block has such a setter: the base is
                // checked once, and again by the assignment otherwise.
                let pous = &self.pous;
                let names = self.property_methods.get_or_insert_with(|| {
                    pous.values()
                        .flat_map(|p| p.methods.iter())
                        .map(|x| upper(&x.name.text))
                        .filter(|n| n.starts_with("PROPERTY_SET_") || n.starts_with("PROPERTY_GET_"))
                        .collect()
                });
                let m_up = upper(&m.text);
                if !names.contains(&format!("PROPERTY_SET_{m_up}")) && !names.contains(&format!("PROPERTY_GET_{m_up}"))
                {
                    return false;
                }
                if self.options.has(Extension::SuperCalls) && matches!(&base.kind, ExprKind::Name(t) if t.is("SUPER")) {
                    let Some(b) = self.super_type(base.span, "SUPER.p sets a property") else { return true };
                    self.static_call = true;
                    let set = self.property(&Ty::Fb(b), m, span, Some(value)).is_some();
                    self.static_call = false;
                    return set;
                }
                let bt = self.expr(base);
                self.property(&bt, m, span, Some(value)).is_some()
            }
            _ => false,
        }
    }

    /// Whether `owner` (a FUNCTION_BLOCK or PROGRAM) has an action
    /// `name`, and, if it does, whether its own body is a chart (Ed.3
    /// 6.7.4.1) and whether some step also runs it, through its action
    /// association (6.7.4): `(nested, step_run)`. `None`: no such action.
    fn action_info(&self, owner: &str, name: &str) -> Option<(bool, bool)> {
        let p = self.pous.get(owner)?;
        let elements = sfc_elements(&p.sfc);
        let action = elements.iter().find_map(|(_, el)| match el {
            SfcElement::Action(a) if a.name.is(name) => Some(a),
            _ => None,
        })?;
        let nested = !action.sfc.is_empty();
        let step_run = elements
            .iter()
            .any(|(_, el)| matches!(el, SfcElement::Step(s) if s.actions.iter().any(|aa| aa.action.is(name))));
        Some((nested, step_run))
    }

    /// `fb.act()` or, inside `fb`, bare `act()` (action-call): the
    /// action's body run once, against the instance, as a METHOD
    /// without inputs or a result would be (Ed.3's own terms). Refused
    /// when its own body is a chart, or when a step also runs it -
    /// its control (N, S, R, the timed qualifiers) and a direct call
    /// would both decide when it runs.
    fn action_call(&mut self, owner: &str, m: &Ident, args: &[Arg], span: Span) -> Ty {
        self.args_only(args);
        if !args.is_empty() {
            self.error(Code::BadCall, span, format!("'{}' is an ACTION: it takes no arguments (Ed.3 6.7.4)", m.text));
            return Ty::Unknown;
        }
        let Some((nested, step_run)) = self.action_info(owner, &m.text) else { return Ty::Unknown };
        if nested {
            self.error(
                Code::BadCall,
                m.span,
                format!(
                    "'{}' of {owner} is an ACTION whose own body is a chart (Ed.3 6.7.4.1): only a step runs \
                     one; --extension action-call calls a plain action's body once",
                    m.text
                ),
            );
            return Ty::Unknown;
        }
        if step_run {
            self.error(
                Code::BadCall,
                m.span,
                format!(
                    "'{}' of {owner} is an ACTION a step also runs, through its action association (Ed.3 6.7.4): \
                     its own control (N, S, R, the timed qualifiers) and a direct call would both decide when it \
                     runs",
                    m.text
                ),
            );
            return Ty::Unknown;
        }
        self.out.action_calls.insert(span, (owner.to_string(), upper(&m.text)));
        // Its own node, not `owner`'s: calling it bare, from inside
        // owner, would otherwise read as owner calling its own body,
        // recursively (CallTo::Body). Its body's calls are its node's.
        self.record_call(CallTo::Exactly(crate::method_key(owner, &m.text)), span);
        Ty::Void
    }

    fn method_call(&mut self, owner: &str, method: &Pou, m: &Ident, args: &[Arg], span: Span) -> Ty {
        let (access, written) = method.specs.access.map_or((Access::Protected, false), |(a, _)| (a, true));
        // fb-init: FB_init is called as its instance is set up, from where
        // it is declared, whatever its access.
        let fb_init = self.options.has(Extension::FbInit) && m.is("FB_INIT");
        if !fb_init && !self.may_use(owner, access) {
            let none = if written { "" } else { " (none written: Ed.3 6.6.5.9)" };
            let codesys = if written { "" } else { " (CODESYS and TwinCAT make it PUBLIC: --extension codesys-oo)" };
            let who = match access {
                Access::Private => format!("only {owner} itself calls it"),
                Access::Protected => format!("only {owner} and the types derived from it call it"),
                _ => format!("only {owner}'s namespace calls it"),
            };
            self.error(
                Code::AccessDenied,
                m.span,
                format!(
                    "{owner}.{} is {}{none}: {who}; write METHOD PUBLIC {} to call it from here{codesys}",
                    m.text,
                    access.name(),
                    m.text
                ),
            );
        }
        let key = crate::method_key(owner, &m.text);
        let ret = match &method.return_type {
            Some(rt) => self.resolve_spec(rt, false),
            None => Ty::Void,
        };
        self.call_args(&key, Callee::Function, args, span);
        let to = if std::mem::take(&mut self.static_call) {
            CallTo::Exactly(key.clone())
        } else {
            CallTo::Method(owner.to_string(), upper(&m.text))
        };
        self.record_call(to, span);
        self.out.method_calls.insert(span, key);
        ret
    }

    fn args_only(&mut self, args: &[Arg]) -> Vec<Ty> {
        args.iter()
            .map(|a| match a {
                Arg::Positional(e) | Arg::Input(_, e) => self.expr(e),
                Arg::Output { target, .. } => {
                    self.place(target);
                    Ty::Unknown
                }
            })
            .collect()
    }

    /// An enumeration's values are numbered from 0 in an INT
    /// (docs/dependencies.md): the first it cannot number is an error.
    fn enum_fits(&mut self, values: &[EnumValue]) {
        if let Some(v) = values.get(32768) {
            self.error(
                Code::LiteralRange,
                v.name.span,
                format!(
                    "'{}' is this enumeration's 32769th value: an enumeration is held in an INT, which numbers 32768",
                    v.name.text
                ),
            );
        }
    }

    /// Whether a value of `ty` is a function block instance or holds
    /// one, in an array or a structure.
    fn holds_instance(&self, ty: &Ty) -> bool {
        fn find(c: &Checker, ty: &Ty, depth: u32) -> bool {
            match ty {
                _ if depth > 64 => false,
                Ty::Fb(_) => true,
                Ty::Array { elem, .. } => find(c, elem, depth + 1),
                Ty::Struct(s) => c.struct_fields.get(s).is_some_and(|fs| fs.values().any(|f| find(c, f, depth + 1))),
                _ => false,
            }
        }
        find(self, ty, 0)
    }

    /// The input's name when `e`, already checked, is a function block
    /// instance in an input (`Var::inst_in`), a part of one, or a part of
    /// the input that holds one.
    fn input_instance(&self, e: &Expr) -> Option<String> {
        let mut inside = self.out.exprs.get(&e.span).is_some_and(|t| self.holds_instance(t));
        let mut at = e;
        loop {
            inside |= matches!(self.out.exprs.get(&at.span), Some(Ty::Fb(_)));
            match &at.kind {
                ExprKind::Name(id) => {
                    let v = self.locals.get(&upper(&id.text))?;
                    return (v.inst_in && inside).then(|| id.text.clone());
                }
                ExprKind::Paren(x) | ExprKind::Index(x, _) | ExprKind::Member(x, _) => at = x,
                _ => return None,
            }
        }
    }

    /// An `ARRAY[*]` input or output is the caller's array, so a call
    /// gives one: there is none to stand in for it (Siemens, where an
    /// FC's parameters are all supplied; docs/dependencies.md).
    fn flex_given(&mut self, key: &str, params: &[Param], given: impl Fn(&Param) -> bool, span: Span) {
        for p in params.iter().filter(|p| p.dir != Dir::InOut && is_flex(&p.ty)) {
            if !given(p) {
                let (what, how) = if p.dir == Dir::Input { ("input", ":=") } else { ("output", "=>") };
                self.error(
                    Code::BadCall,
                    span,
                    format!(
                        "ARRAY[*] {what} '{}' of {key} must be given an array ({} {how} ...): it is the caller's array, not a copy",
                        p.name, p.name
                    ),
                );
            }
        }
    }

    fn call_args(&mut self, key: &str, kind: Callee, args: &[Arg], span: Span) {
        let params = self.params(key);
        let formal = args.iter().any(|a| !matches!(a, Arg::Positional(_)));
        let positional = args.iter().any(|a| matches!(a, Arg::Positional(_)));
        if formal && positional {
            // mixed-arguments: those in order first, given to the first
            // parameters as declared, then by name - checked as a call
            // all by name; the generator names them the same way.
            if self.options.has(Extension::MixedArguments) && kind != Callee::Program && in_order_first(args) {
                let ordered: Vec<String> =
                    params.iter().filter(|p| p.name != "EN" && p.name != "ENO").map(|p| p.name.clone()).collect();
                let k = args.iter().filter(|a| matches!(a, Arg::Positional(_))).count();
                if k > ordered.len() {
                    self.error(
                        Code::BadCall,
                        span,
                        format!("{key} takes {} argument(s), not {k} in order", ordered.len()),
                    );
                    self.args_only(args);
                    return;
                }
                let names: Vec<String> = ordered[..k].to_vec();
                let named = |n: &str| params.iter().find(|p| p.name == n).map(|p| p.dir);
                let rewritten: Vec<Arg> = args
                    .iter()
                    .enumerate()
                    .map(|(i, a)| match a {
                        Arg::Positional(e) => {
                            let id = Ident { text: names[i].clone(), span: e.span };
                            if named(&names[i]) == Some(Dir::Output) {
                                Arg::Output { not: false, name: id, target: e.clone() }
                            } else {
                                Arg::Input(id, e.clone())
                            }
                        }
                        a => a.clone(),
                    })
                    .collect();
                return self.call_args(key, kind, &rewritten, span);
            }
            let msg = mixed_message(self.options.has(Extension::MixedArguments), args);
            self.error(Code::BadCall, span, msg);
            self.args_only(args);
            return;
        }
        if positional {
            // A FUNCTION's and a function block's call may give its
            // arguments in order (Ed.3 6.6.1.4.2, 6.6.3.4.1: "including
            // the formal and the non-formal call"); a program's
            // connections are named (6.8.2, Prog_Cnxn).
            if kind == Callee::Program {
                self.error(Code::BadCall, span, "a program's connections are given by name: IN := ..., OUT => ...");
                self.args_only(args);
                return;
            }
            // Every parameter, in the order declared - inputs, outputs
            // and in-outs as they stand, a base's first - but EN and
            // ENO: "exactly the same number of parameters, in exactly
            // the same order" (Ed.3 6.6.1.4.2; Table 20 "fix order and
            // complete", `myFun(150, var)` giving the output too).
            let ordered: Vec<&Param> = params.iter().filter(|p| p.name != "EN" && p.name != "ENO").collect();
            if args.len() != ordered.len() {
                self.error(
                    Code::BadCall,
                    span,
                    format!(
                        "{key} takes {} argument(s) in order, not {}: in a call without names every input, output and in-out is given, as declared ({}; Ed.3 6.6.1.4.2)",
                        ordered.len(),
                        args.len(),
                        ordered.iter().map(|p| p.name.as_str()).collect::<Vec<_>>().join(", ")
                    ),
                );
            }
            let got: Vec<String> = ordered.iter().take(args.len()).map(|p| p.name.clone()).collect();
            self.flex_given(key, &params, |p| got.contains(&p.name), span);
            for (a, p) in args.iter().zip(ordered) {
                let Arg::Positional(e) = a else { continue };
                // A REFERENCE TO input is bound by the call, as by name.
                if p.dir == Dir::Input
                    && let Ty::Reference(to) = &p.ty
                {
                    let to = (**to).clone();
                    self.bind_reference(&to, e, false);
                    continue;
                }
                if p.dir == Dir::Input || self.takes_value(p) {
                    let t = self.expr(e);
                    if !flex_takes(&p.ty, &t) {
                        self.coerce(&t, &p.ty, e.span);
                    }
                    if kind != Callee::Function && matches!(p.ty, Ty::Pointer(_)) {
                        self.pointer_kept_arg(e);
                    }
                } else {
                    let t = self.place(e);
                    if p.dir == Dir::InOut && kind == Callee::FunctionBlock {
                        self.inout_kept(key, &p.name, e);
                    } else if p.dir == Dir::InOut && kind == Callee::Function {
                        self.method_inout_given(key, &p.name, e);
                    }
                    if let (Dir::InOut, Ty::Fb(d), Ty::Fb(b)) = (p.dir, &t, &p.ty)
                        && self.may_stand_for(d, b, e.span)
                    {
                        continue;
                    }
                    if p.dir == Dir::InOut && self.is_string_char(e) {
                        self.error(
                            Code::NotAssignable,
                            e.span,
                            format!(
                                "in-out '{}' takes a variable; one character of a string is not one (Ed.3 6.4.2: a write of it is a REPLACE)",
                                p.name
                            ),
                        );
                    }
                    if flex_takes(&p.ty, &t) {
                        continue;
                    }
                    // An ARRAY[*] is not given to an in-out of fixed bounds.
                    if p.dir == Dir::InOut && matches!(&t, Ty::Array { dims, .. } if dims.iter().any(Option::is_none)) {
                        self.coerce(&t, &p.ty, e.span);
                        continue;
                    }
                    // An in-out is given a variable of its type exactly, a
                    // STRING of its length (by name, below, the same).
                    if p.dir == Dir::InOut {
                        self.in_out_type(&p.name, &p.ty, &t, e.span);
                        continue;
                    }
                    self.coerce(&p.ty, &t, e.span);
                }
            }
            return;
        }
        let mut seen: HashMap<String, Span> = HashMap::new();
        for a in args {
            let name = match a {
                Arg::Input(n, _) => n,
                Arg::Output { name, .. } => name,
                Arg::Positional(_) => unreachable!("positional arguments returned above"),
            };
            let pname = upper(&name.text);
            if seen.insert(pname.clone(), name.span).is_some() {
                self.error(Code::BadCall, name.span, format!("'{}' is passed twice", name.text));
            }
            let param = match pname.as_str() {
                "EN" => Some(Param { name: pname.clone(), dir: Dir::Input, ty: Ty::Elem(Elem::Bool), constant: false }),
                "ENO" => {
                    Some(Param { name: pname.clone(), dir: Dir::Output, ty: Ty::Elem(Elem::Bool), constant: false })
                }
                _ => params.iter().find(|p| p.name == pname).cloned(),
            };
            let Some(p) = param else {
                self.error(Code::BadCall, name.span, format!("{key} has no parameter '{}'", name.text));
                self.args_only(std::slice::from_ref(a));
                continue;
            };
            match a {
                Arg::Input(_, e) => match p.dir {
                    // A REFERENCE TO input is bound by the call (TwinCAT).
                    Dir::Input if matches!(p.ty, Ty::Reference(_)) => {
                        if let Ty::Reference(to) = &p.ty {
                            self.bind_reference(to, e, false);
                        }
                    }
                    Dir::Input => {
                        let t = self.expr(e);
                        if !flex_takes(&p.ty, &t) {
                            self.coerce(&t, &p.ty, e.span);
                        }
                        if kind != Callee::Function && matches!(p.ty, Ty::Pointer(_)) {
                            self.pointer_kept_arg(e);
                        }
                    }
                    // A VAR_IN_OUT CONSTANT of a value's type: any value
                    // an input of its type takes.
                    Dir::InOut if self.takes_value(&p) => {
                        let t = self.expr(e);
                        self.coerce(&t, &p.ty, e.span);
                    }
                    Dir::InOut => {
                        let t = self.place(e);
                        if kind == Callee::FunctionBlock {
                            self.inout_kept(key, &p.name, e);
                        } else if kind == Callee::Function {
                            self.method_inout_given(key, &p.name, e);
                        }
                        if self.is_string_char(e) {
                            self.error(
                                Code::NotAssignable,
                                e.span,
                                format!(
                                    "in-out '{}' takes a variable; one character of a string is not one (Ed.3 6.4.2: a write of it is a REPLACE)",
                                    name.text
                                ),
                            );
                        } else if let (Ty::Fb(d), Ty::Fb(b)) = (&t, &p.ty)
                            && self.may_stand_for(d, b, e.span)
                        {
                        } else if flex_takes(&p.ty, &t) {
                        } else {
                            self.in_out_type(&name.text, &p.ty, &t, e.span);
                        }
                    }
                    Dir::Output => {
                        self.error(
                            Code::BadCall,
                            name.span,
                            format!("'{}' is an output: take it with {} => ...", name.text, name.text),
                        );
                        self.expr(e);
                    }
                },
                Arg::Output { target, .. } => {
                    if p.dir != Dir::Output {
                        self.error(
                            Code::BadCall,
                            name.span,
                            format!("'{}' is an input: pass it with {} := ...", name.text, name.text),
                        );
                    }
                    let t = self.place(target);
                    if !flex_takes(&p.ty, &t) {
                        self.coerce(&p.ty, &t, target.span);
                    }
                }
                Arg::Positional(_) => {}
            }
        }
        self.flex_given(key, &params, |p| seen.contains_key(&p.name), span);
        // Every in-out "properly mapped" (Ed.3 6.6.1.4 rule 2: "of any
        // call within a POU"): a function's and a function block's at
        // each call - a block does not keep the variable an earlier call
        // gave it - and a program's in its connections.
        for p in params.iter().filter(|p| p.dir == Dir::InOut) {
            if !seen.contains_key(&p.name) && self.super_call != Some(span) {
                let how = match kind {
                    Callee::Program => "connected to a global variable".to_string(),
                    Callee::FunctionBlock => {
                        format!("passed at each call ({} := a variable)", p.name.to_ascii_lowercase())
                    }
                    Callee::Function => "passed".to_string(),
                };
                self.error(Code::BadCall, span, format!("in-out '{}' of {key} must be {how}", p.name));
            }
        }
    }
}

/// The least a value of `t` can take, in bytes: exact for an elementary
/// type, a string and an array of those; 1 for anything else.
fn least_bytes(t: &Ty) -> u128 {
    match t {
        Ty::Elem(e) => u128::from(e.bits().unwrap_or(8).div_ceil(8)),
        Ty::Str { wide, len } => (u128::from(len.unwrap_or(1)) + 1) * if *wide { 2 } else { 1 },
        Ty::Array { elem, dims } => dims
            .iter()
            .flatten()
            .map(|(lo, hi)| u128::try_from(hi - lo + 1).unwrap_or(0))
            .fold(least_bytes(elem), u128::saturating_mul),
        _ => 1,
    }
}

fn literal_int(l: &Literal) -> Option<i128> {
    let text = l.text.replace('_', "");
    if let Some((base, digits)) = text.split_once('#') {
        // `from_str_radix` panics on a radix outside 2..=36: `1#0` has no
        // value, and E0004 says the base does not exist.
        let radix = base.parse::<u32>().ok().filter(|r| (2..=36).contains(r))?;
        return i128::from_str_radix(digits, radix).ok();
    }
    text.parse::<i128>().ok()
}

/// Whether evaluating `e` calls something: a FUNCTION, a method, a
/// block, or a property's GET (`props`, the property reads the check
/// found) - what an expression standing as a statement does
/// (expression-statements).
fn makes_calls(e: &Expr, props: &std::collections::HashSet<Span>) -> bool {
    props.contains(&e.span)
        || match &e.kind {
            ExprKind::Call { .. } => true,
            ExprKind::Member(b, _)
            | ExprKind::BitAccess(b, _)
            | ExprKind::Deref(b)
            | ExprKind::Paren(b)
            | ExprKind::Unary(_, b) => makes_calls(b, props),
            ExprKind::Index(b, xs) => makes_calls(b, props) || xs.iter().any(|x| makes_calls(x, props)),
            ExprKind::Binary(_, a, b) => makes_calls(a, props) || makes_calls(b, props),
            _ => false,
        }
}

/// The element type of `t`, of arrays of arrays at any depth; `t`
/// itself if not an array.
fn innermost(t: &Ty) -> &Ty {
    match t {
        Ty::Array { elem, .. } => innermost(elem),
        t => t,
    }
}

/// TIME and date arithmetic by operator (Ed.3 Table 36).
fn time_arithmetic(op: BinaryOp, a: &Ty, b: &Ty) -> Option<Ty> {
    use Elem::*;
    let (x, y) = (a.elem(), b.elem());
    let dur = |e: Option<Elem>| e.is_some_and(Elem::is_duration);
    let num = |t: &Ty| t.is_num();
    Some(match (op, x, y) {
        (BinaryOp::Add | BinaryOp::Sub, Some(Time), Some(Time)) => Ty::Elem(Time),
        (BinaryOp::Add | BinaryOp::Sub, Some(Ltime), Some(Ltime | Time))
        | (BinaryOp::Add | BinaryOp::Sub, Some(Time), Some(Ltime)) => Ty::Elem(Ltime),
        // A short date and an LTIME: the date widened to its long type
        // (Ed.3 6.6.1.6, rule 7), as the LTIME cannot narrow.
        (BinaryOp::Add | BinaryOp::Sub, Some(d @ (Tod | Dt)), Some(Time)) => Ty::Elem(d),
        (BinaryOp::Add | BinaryOp::Sub, Some(Tod | Ltod), Some(Ltime))
        | (BinaryOp::Add | BinaryOp::Sub, Some(Ltod), Some(Time)) => Ty::Elem(Ltod),
        (BinaryOp::Add | BinaryOp::Sub, Some(Dt | Ldt), Some(Ltime))
        | (BinaryOp::Add | BinaryOp::Sub, Some(Ldt), Some(Time)) => Ty::Elem(Ldt),
        (BinaryOp::Sub, Some(Date), Some(Date))
        | (BinaryOp::Sub, Some(Tod), Some(Tod))
        | (BinaryOp::Sub, Some(Dt), Some(Dt)) => Ty::Elem(Time),
        // Two dates, one long: the other widened.
        (BinaryOp::Sub, Some(Ldate | Date), Some(Ldate | Date))
        | (BinaryOp::Sub, Some(Ltod | Tod), Some(Ltod | Tod))
        | (BinaryOp::Sub, Some(Ldt | Dt), Some(Ldt | Dt)) => Ty::Elem(Ltime),
        (BinaryOp::Mul | BinaryOp::Div, Some(d), _) if dur(Some(d)) && num(b) => Ty::Elem(d),
        (BinaryOp::Mul, _, Some(d)) if dur(Some(d)) && num(a) => Ty::Elem(d),
        _ => return None,
    })
}

/// `1 byte`, `4 bytes`.
fn bytes(n: u32) -> String {
    if n == 1 { "1 byte".into() } else { format!("{n} bytes") }
}

/// `byte 3`, `bytes 3 to 6`: where `n` bytes from `from` are.
fn span_of_bytes(from: u64, n: u64) -> String {
    if n <= 1 { format!("byte {from}") } else { format!("bytes {from} to {}", from + n - 1) }
}

fn init_span(i: &Init) -> Span {
    match i {
        Init::Expr(e) => e.span,
        Init::Array { span, .. } | Init::Struct { span, .. } => *span,
    }
}

/// Where an access path has got to.
enum Reached {
    /// A resource of the configuration, by its index.
    Resource(usize),
    /// A program instance: its PROGRAM.
    Program(String),
    /// A variable: its type, the section it is declared in, CONSTANT.
    Variable(Ty, Option<VarKind>, bool),
}

impl<'a> Checker<'a> {
    /// VAR_ACCESS (Ed.3 6.8.1): each entry's path leads to a variable an
    /// access path may name, of the type written; a CONSTANT is
    /// READ_ONLY. `c` for a CONFIGURATION's entries, `program` for a
    /// PROGRAM's own.
    pub(crate) fn check_accesses(&mut self, entries: &[AccessDecl], c: Option<&Configuration>, program: Option<&str>) {
        let mut seen: HashMap<String, Span> = HashMap::new();
        for a in entries {
            if seen.insert(upper(&a.name.text), a.name.span).is_some() {
                self.error(Code::Duplicate, a.name.span, format!("access name '{}' is declared twice", a.name.text));
            }
            let written = self.resolve_spec(&a.ty, true);
            // A directly represented variable: the type written is its
            // type, of the address's size.
            if let ExprKind::DirectAddress(addr) = &a.path.kind {
                if let Some(r) = &a.resource {
                    let known =
                        c.is_some_and(|c| c.resources.iter().any(|x| x.name.as_ref().is_some_and(|n| n.is(&r.text))));
                    if !known {
                        self.error(Code::UnknownName, r.span, format!("no resource '{}'", r.text));
                    }
                }
                if addr.is_partly() || addr.is_relative() {
                    self.error(
                        Code::BadAccessPath,
                        addr.span,
                        format!("an access path names a complete address, as %IX0.0, not {}", addr.text),
                    );
                    continue;
                }
                self.check_location_size(addr, &written);
                self.out.accesses.push(crate::AccessPath {
                    config: c.map(|c| upper(&c.name.text)),
                    program: program.map(str::to_string),
                    name: upper(&a.name.text),
                    path: addr.text.to_ascii_uppercase(),
                    ty: written.to_string(),
                    read_write: a.read_write,
                });
                continue;
            }
            let mut path = String::new();
            let Some(reached) = self.access_walk(&a.path, c, program, &mut path) else { continue };
            let (ty, kind, constant) = match reached {
                Reached::Variable(t, k, c) => (t, k, c),
                Reached::Resource(_) | Reached::Program(_) => {
                    let what =
                        if matches!(reached, Reached::Resource(_)) { "a resource" } else { "a program instance" };
                    self.error(
                        Code::BadAccessPath,
                        a.path.span,
                        format!("'{path}' is {what}: an access path names a variable in it"),
                    );
                    continue;
                }
            };
            let refused = match kind {
                Some(VarKind::Temp) => Some("VAR_TEMP"),
                Some(VarKind::External) => Some("VAR_EXTERNAL"),
                Some(VarKind::InOut) => Some("VAR_IN_OUT"),
                _ => None,
            };
            if let Some(what) = refused {
                self.error(
                    Code::BadAccessPath,
                    a.path.span,
                    format!("'{path}' is a {what} variable: an access path leads to none (Ed.3 6.8.1)"),
                );
                continue;
            }
            if !ty.is_unknown() && !written.is_unknown() && ty != written {
                self.error(
                    Code::TypeMismatch,
                    a.ty.span(),
                    format!("'{path}' is declared {ty}: VAR_ACCESS repeats its type, not {written}"),
                );
            }
            if constant && a.read_write {
                self.error(
                    Code::BadAccessPath,
                    a.span,
                    format!("'{path}' is CONSTANT: its access path is READ_ONLY (Ed.3 6.8.1)"),
                );
            }
            self.out.accesses.push(crate::AccessPath {
                config: c.map(|c| upper(&c.name.text)),
                program: program.map(str::to_string),
                name: upper(&a.name.text),
                path,
                ty: ty.to_string(),
                read_write: a.read_write,
            });
        }
    }

    /// The variable `name` of the POU `key`, or of a base of it; of a
    /// standard block, its input or output.
    fn access_member(&mut self, key: &str, name: &Ident) -> Option<(Ty, Option<VarKind>, bool)> {
        let chain: Vec<String> = std::iter::once(key.to_string()).chain(self.ancestors(key)).collect();
        for k in chain {
            let Some(pou) = self.pous.get(&k).copied() else { continue };
            for b in &pou.var_blocks {
                if let Some(d) = b.decls.iter().find(|d| d.names.iter().any(|n| n.is(&name.text))) {
                    return Some((self.resolve_spec(&d.ty, false), Some(b.kind), b.constant));
                }
            }
        }
        std_fb(key)?.into_iter().find(|p| name.is(p.name)).map(|p| {
            let kind = match p.dir {
                Dir::Input => VarKind::Input,
                Dir::Output => VarKind::Output,
                Dir::InOut => VarKind::InOut,
            };
            (p.ty, Some(kind), false)
        })
    }

    /// A global of `blocks` by name.
    fn access_global(&mut self, blocks: &[VarBlock], name: &Ident) -> Option<Reached> {
        for b in blocks {
            if let Some(d) = b.decls.iter().find(|d| d.names.iter().any(|n| n.is(&name.text))) {
                return Some(Reached::Variable(self.resolve_spec(&d.ty, false), None, b.constant));
            }
        }
        None
    }

    /// Follows `e`, an access path, writing it into `path` as the symbol
    /// table names it. None when it leads nowhere, reported.
    fn access_walk(
        &mut self,
        e: &Expr,
        c: Option<&Configuration>,
        program: Option<&str>,
        path: &mut String,
    ) -> Option<Reached> {
        match &e.kind {
            ExprKind::Paren(x) => self.access_walk(x, c, program, path),
            ExprKind::Name(id) => {
                path.push_str(&upper(&id.text));
                // A PROGRAM's own entry starts at one of its variables.
                if let Some(p) = program {
                    return match self.access_member(p, id) {
                        Some((t, k, k2)) => Some(Reached::Variable(t, k, k2)),
                        None => {
                            self.error(Code::UnknownName, id.span, format!("{p} has no variable '{}'", id.text));
                            None
                        }
                    };
                }
                let c = c?;
                if let Some(v) = self.access_global(&c.globals, id) {
                    return Some(v);
                }
                if let Some(i) = c.resources.iter().position(|r| r.name.as_ref().is_some_and(|n| n.is(&id.text))) {
                    return Some(Reached::Resource(i));
                }
                // No resource named: the one there is.
                if let [r] = c.resources.as_slice()
                    && r.name.is_none()
                    && let Some(p) = r.programs.iter().find(|p| p.name.is(&id.text))
                {
                    return Some(Reached::Program(upper(&p.program_type.text)));
                }
                self.error(
                    Code::UnknownName,
                    id.span,
                    format!(
                        "no global variable, resource or program instance '{}' in CONFIGURATION {}",
                        id.text, c.name.text
                    ),
                );
                None
            }
            ExprKind::Member(b, id) => {
                let at = self.access_walk(b, c, program, path)?;
                let before = path.clone();
                path.push('.');
                path.push_str(&upper(&id.text));
                match at {
                    Reached::Resource(i) => {
                        let r = &c?.resources[i];
                        if let Some(v) = self.access_global(&r.globals, id) {
                            return Some(v);
                        }
                        if let Some(p) = r.programs.iter().find(|p| p.name.is(&id.text)) {
                            return Some(Reached::Program(upper(&p.program_type.text)));
                        }
                        self.error(
                            Code::UnknownName,
                            id.span,
                            format!("resource {before} has no global variable or program instance '{}'", id.text),
                        );
                        None
                    }
                    Reached::Program(p) => match self.access_member(&p, id) {
                        Some((t, k, k2)) => Some(Reached::Variable(t, k, k2)),
                        None => {
                            self.error(Code::UnknownName, id.span, format!("{p} has no variable '{}'", id.text));
                            None
                        }
                    },
                    Reached::Variable(Ty::Fb(k), kind, _) => {
                        // What holds it says whether a path may pass.
                        if matches!(kind, Some(VarKind::Temp | VarKind::External | VarKind::InOut)) {
                            return Some(Reached::Variable(Ty::Unknown, kind, false));
                        }
                        match self.access_member(&upper(&k), id) {
                            Some((t, k, k2)) => Some(Reached::Variable(t, k, k2)),
                            None => {
                                self.error(Code::UnknownName, id.span, format!("{k} has no variable '{}'", id.text));
                                None
                            }
                        }
                    }
                    Reached::Variable(Ty::Struct(k), kind, constant) => {
                        let field = match self.types.get(&upper(&k)).map(|t| &t.def) {
                            Some(TypeDef::Struct { fields, .. }) => {
                                fields.iter().find(|d| d.names.iter().any(|n| n.is(&id.text)))
                            }
                            _ => None,
                        };
                        match field {
                            Some(d) => Some(Reached::Variable(self.resolve_spec(&d.ty, false), kind, constant)),
                            None => {
                                self.error(Code::UnknownName, id.span, format!("{k} has no field '{}'", id.text));
                                None
                            }
                        }
                    }
                    Reached::Variable(Ty::Unknown, ..) => None,
                    Reached::Variable(t, ..) => {
                        self.error(Code::UnknownName, id.span, format!("'{before}' is {t}: it has no parts to name"));
                        None
                    }
                }
            }
            ExprKind::Index(b, idx) => {
                let at = self.access_walk(b, c, program, path)?;
                let Reached::Variable(Ty::Array { elem, dims }, kind, constant) = at else {
                    self.error(Code::OperandTypes, e.span, format!("'{path}' is not an array: it has no elements"));
                    return None;
                };
                if idx.len() != dims.len() {
                    self.error(
                        Code::OperandTypes,
                        e.span,
                        format!("'{path}' has {} dimension(s), not {}", dims.len(), idx.len()),
                    );
                    return None;
                }
                let mut written = Vec::new();
                for (x, d) in idx.iter().zip(&dims) {
                    let Some(v) = self.const_int(x) else {
                        self.error(
                            Code::NotConstant,
                            x.span,
                            "an access path names one element: its index is a constant integer expression",
                        );
                        return None;
                    };
                    if let Some((lo, hi)) = d
                        && (v < *lo || v > *hi)
                    {
                        self.error(Code::LiteralRange, x.span, format!("the index {v} is outside {lo}..{hi}"));
                        return None;
                    }
                    written.push(v.to_string());
                }
                path.push_str(&format!("[{}]", written.join(",")));
                Some(Reached::Variable(*elem, kind, constant))
            }
            ExprKind::BitAccess(b, lit) => {
                let at = self.access_walk(b, c, program, path)?;
                let Reached::Variable(t, kind, constant) = at else {
                    self.error(Code::OperandTypes, e.span, format!("'{path}' has no bits to name"));
                    return None;
                };
                let (size, n) = lit.part()?;
                let part = match size {
                    PartSize::Bit => (Elem::Bool, 'X'),
                    PartSize::Byte => (Elem::Byte, 'B'),
                    PartSize::Word => (Elem::Word, 'W'),
                    PartSize::Dword => (Elem::Dword, 'D'),
                    PartSize::Lword => (Elem::Lword, 'L'),
                };
                if !(t.is_bit() || t.is_int()) || t.is_bool() {
                    self.error(
                        Code::OperandTypes,
                        e.span,
                        format!("'{path}' is {t}: a part is taken of a bit string or an integer (Ed.3 Table 17)"),
                    );
                    return None;
                }
                path.push_str(&format!(".%{}{n}", part.1));
                Some(Reached::Variable(Ty::Elem(part.0), kind, constant))
            }
            _ => {
                self.error(
                    Code::BadAccessPath,
                    e.span,
                    "an access path is a variable's name: through a resource, a program instance and instances, to a \
                     variable, a field, an element or a part of one (Ed.3 6.8.1)",
                );
                None
            }
        }
    }
}

/// A variable or a part of one as a path, `a[2].x` as `A`, `[2]`, `.X`;
/// an index that is not a literal or a name is `None`, equal to nothing.
fn place_key(e: &Expr) -> Option<Place> {
    let index_key = |i: &Expr| match &i.kind {
        ExprKind::Literal(l) => {
            Some(format!("{}{}", if l.negative { "-" } else { "" }, upper(&l.text.replace('_', ""))))
        }
        ExprKind::Name(id) => Some(upper(&id.text)),
        _ => None,
    };
    Some(match &e.kind {
        ExprKind::Name(id) => vec![Some(upper(&id.text))],
        ExprKind::Paren(b) => place_key(b)?,
        ExprKind::Member(b, id) => {
            let mut k = place_key(b)?;
            k.push(Some(format!(".{}", upper(&id.text))));
            k
        }
        ExprKind::BitAccess(b, l) => {
            let mut k = place_key(b)?;
            k.push(Some(format!(".{}", upper(&l.text))));
            k
        }
        ExprKind::Index(b, idx) => {
            let mut k = place_key(b)?;
            let keys: Option<Vec<String>> = idx.iter().map(index_key).collect();
            k.push(keys.map(|v| format!("[{}]", v.join(","))));
            k
        }
        ExprKind::Deref(b) => {
            let mut k = place_key(b)?;
            k.push(Some("^".to_string()));
            k
        }
        _ => return None,
    })
}

/// The variables, and parts of them, that the value `e` reads itself:
/// through its operators and indices, not a call's arguments.
fn value_places(e: &Expr, out: &mut Vec<Place>) {
    fn indices(e: &Expr, out: &mut Vec<Place>) {
        match &e.kind {
            ExprKind::Index(b, idx) => {
                idx.iter().for_each(|i| value_places(i, out));
                indices(b, out);
            }
            ExprKind::Member(b, _) | ExprKind::BitAccess(b, _) | ExprKind::Deref(b) | ExprKind::Paren(b) => {
                indices(b, out)
            }
            _ => value_places_inner(e, out),
        }
    }
    fn value_places_inner(e: &Expr, out: &mut Vec<Place>) {
        match &e.kind {
            // A call's arguments are its own: LOWER_BOUND(v, 1) reads
            // no element of v.
            ExprKind::Unary(_, b) | ExprKind::Paren(b) => value_places(b, out),
            ExprKind::Binary(_, a, b) => {
                value_places(a, out);
                value_places(b, out);
            }
            _ => {}
        }
    }
    match place_key(e) {
        Some(k) => {
            out.push(k);
            indices(e, out);
        }
        None => value_places_inner(e, out),
    }
}

type Place = Vec<Option<String>>;

/// What the statement `s` assigns, at any depth, as places: the targets
/// of `:=`, `?=` and `REF=`, of a call's `=>` and an inner FOR's variable.
fn stmt_targets(s: &Stmt, out: &mut Vec<(Place, Span)>) {
    fn push(e: &Expr, out: &mut Vec<(Place, Span)>) {
        if let Some(k) = place_key(e) {
            out.push((k, e.span));
        }
    }
    fn outputs(e: &Expr, out: &mut Vec<(Place, Span)>) {
        match &e.kind {
            ExprKind::Call { callee, args } => {
                outputs(callee, out);
                for a in args {
                    match a {
                        Arg::Positional(v) | Arg::Input(_, v) => outputs(v, out),
                        Arg::Output { target, .. } => push(target, out),
                    }
                }
            }
            ExprKind::Member(b, _)
            | ExprKind::BitAccess(b, _)
            | ExprKind::Deref(b)
            | ExprKind::Paren(b)
            | ExprKind::Unary(_, b) => outputs(b, out),
            ExprKind::Index(b, idx) => {
                outputs(b, out);
                idx.iter().for_each(|i| outputs(i, out));
            }
            ExprKind::Binary(_, a, b) => {
                outputs(a, out);
                outputs(b, out);
            }
            _ => {}
        }
    }
    let all = |b: &[Stmt], out: &mut Vec<(Place, Span)>| b.iter().for_each(|s| stmt_targets(s, out));
    match &s.kind {
        StmtKind::Assign { target, value }
        | StmtKind::AssignAttempt { target, value }
        | StmtKind::RefAssign { target, value } => {
            push(target, out);
            outputs(target, out);
            outputs(value, out);
        }
        StmtKind::Call(e) | StmtKind::Eval(e) => outputs(e, out),
        StmtKind::If { branches, else_body } => {
            for (c, b) in branches {
                outputs(c, out);
                all(b, out);
            }
            if let Some(b) = else_body {
                all(b, out);
            }
        }
        StmtKind::Case { selector, arms, else_body } => {
            outputs(selector, out);
            arms.iter().for_each(|a| all(&a.body, out));
            if let Some(b) = else_body {
                all(b, out);
            }
        }
        StmtKind::For { var, from, to, by, body } => {
            out.push((vec![Some(upper(&var.text))], var.span));
            for e in [Some(from), Some(to), by.as_ref()].into_iter().flatten() {
                outputs(e, out);
            }
            all(body, out);
        }
        StmtKind::While { cond, body } | StmtKind::Repeat { body, until: cond } => {
            outputs(cond, out);
            all(body, out);
        }
        StmtKind::Exit
        | StmtKind::Continue
        | StmtKind::Return
        | StmtKind::Empty
        | StmtKind::Label(_)
        | StmtKind::Jmp(_) => {}
    }
}

/// Whether the ranges `seen` take every value of `lo..hi` between them.
fn covers(seen: &[(i128, i128)], lo: i128, hi: i128) -> bool {
    let mut parts: Vec<(i128, i128)> = seen.iter().copied().filter(|&(a, b)| b >= lo && a <= hi).collect();
    parts.sort_unstable();
    let mut next = lo;
    for (a, b) in parts {
        if a > next {
            return false;
        }
        if b >= next {
            match b.checked_add(1) {
                Some(n) => next = n,
                None => return true,
            }
        }
        if next > hi {
            return true;
        }
    }
    next > hi
}

/// Each variable of a POU by its upper-cased name: the place of its
/// declaration among the POU's, its section, and whether that is
/// CONSTANT (initial-expressions).
type SetUpOrder = HashMap<String, (usize, VarKind, bool)>;

fn set_up_order(pou: &Pou) -> SetUpOrder {
    let mut out = HashMap::new();
    let mut at = 0;
    for b in &pou.var_blocks {
        for d in &b.decls {
            for n in &d.names {
                out.insert(upper(&n.text), (at, b.kind, b.constant));
            }
            at += 1;
        }
    }
    out
}

/// Whether a variable of section `b` of a POU of `kind` has its initial
/// value worked out as it is set up, under initial-expressions: one of
/// an instance, set up once, or a FUNCTION's or method's own, at each
/// call - not a CONSTANT, whose value the compiler works out; not a
/// FUNCTION's input, whose initial value its caller is given; not a
/// FUNCTION's output; not a PROGRAM's VAR_GLOBAL, set up with the
/// globals.
fn computed_here(kind: PouKind, b: &VarBlock) -> bool {
    !b.constant
        && match b.kind {
            VarKind::Var | VarKind::Temp => true,
            VarKind::Input | VarKind::Output => !matches!(kind, PouKind::Function | PouKind::Method),
            _ => false,
        }
}

/// The expressions an initial value is made of: itself, or each value
/// of its array's or structure's.
fn init_leaves<'i>(init: &'i Init, out: &mut Vec<&'i Expr>) {
    match init {
        Init::Expr(e) => out.push(e),
        Init::Array { elems, .. } => {
            for el in elems {
                for i in el.value.iter().chain(&el.more) {
                    init_leaves(i, out);
                }
            }
        }
        Init::Struct { fields, .. } => {
            for (_, i) in fields {
                init_leaves(i, out);
            }
        }
    }
}

/// The names `e` reads or writes a variable by: not a function's, nor a
/// field's; `THIS.x` as `x`.
fn names_read<'e>(e: &'e Expr, out: &mut Vec<&'e Ident>) {
    match &e.kind {
        ExprKind::Name(id) => out.push(id),
        ExprKind::Member(b, m) => match &b.kind {
            ExprKind::Name(t) if t.is("THIS") => out.push(m),
            _ => names_read(b, out),
        },
        ExprKind::BitAccess(b, _) | ExprKind::Deref(b) | ExprKind::Paren(b) | ExprKind::Unary(_, b) => {
            names_read(b, out)
        }
        ExprKind::Index(b, idx) => {
            names_read(b, out);
            for i in idx {
                names_read(i, out);
            }
        }
        ExprKind::Binary(_, a, b) => {
            names_read(a, out);
            names_read(b, out);
        }
        ExprKind::Call { callee, args } => {
            if !matches!(callee.kind, ExprKind::Name(_)) {
                names_read(callee, out);
            }
            for a in args {
                match a {
                    Arg::Positional(x) | Arg::Input(_, x) => names_read(x, out),
                    Arg::Output { target, .. } => names_read(target, out),
                }
            }
        }
        ExprKind::Literal(_) | ExprKind::DirectAddress(_) | ExprKind::EnumValue { .. } | ExprKind::Error => {}
    }
}

/// The names `e` calls by: each call's whose callee is a name.
fn callees<'e>(e: &'e Expr, out: &mut Vec<&'e Ident>) {
    match &e.kind {
        ExprKind::Call { callee, args } => {
            match &callee.kind {
                ExprKind::Name(id) => out.push(id),
                _ => callees(callee, out),
            }
            for a in args {
                match a {
                    Arg::Positional(x) | Arg::Input(_, x) => callees(x, out),
                    Arg::Output { target, .. } => callees(target, out),
                }
            }
        }
        ExprKind::Member(b, _)
        | ExprKind::BitAccess(b, _)
        | ExprKind::Deref(b)
        | ExprKind::Paren(b)
        | ExprKind::Unary(_, b) => callees(b, out),
        ExprKind::Index(b, idx) => {
            callees(b, out);
            for i in idx {
                callees(i, out);
            }
        }
        ExprKind::Binary(_, a, b) => {
            callees(a, out);
            callees(b, out);
        }
        ExprKind::Name(_)
        | ExprKind::Literal(_)
        | ExprKind::DirectAddress(_)
        | ExprKind::EnumValue { .. }
        | ExprKind::Error => {}
    }
}

/// `t`'s type class, as `__SYSTEM.TYPE_CLASS` names it (any-input,
/// var-info).
pub(crate) fn type_class(t: &Ty) -> &'static str {
    match t {
        Ty::Elem(e) => match e {
            Elem::Bool => "TYPE_BOOL",
            Elem::Byte => "TYPE_BYTE",
            Elem::Word => "TYPE_WORD",
            Elem::Dword => "TYPE_DWORD",
            Elem::Lword => "TYPE_LWORD",
            Elem::Sint => "TYPE_SINT",
            Elem::Int => "TYPE_INT",
            Elem::Dint => "TYPE_DINT",
            Elem::Lint => "TYPE_LINT",
            Elem::Usint => "TYPE_USINT",
            Elem::Uint => "TYPE_UINT",
            Elem::Udint => "TYPE_UDINT",
            Elem::Ulint => "TYPE_ULINT",
            Elem::Real => "TYPE_REAL",
            Elem::Lreal => "TYPE_LREAL",
            Elem::Time => "TYPE_TIME",
            Elem::Ltime => "TYPE_LTIME",
            Elem::Date => "TYPE_DATE",
            Elem::Ldate => "TYPE_LDATE",
            Elem::Dt => "TYPE_DATEANDTIME",
            Elem::Ldt => "TYPE_LDATEANDTIME",
            Elem::Tod => "TYPE_TIMEOFDAY",
            Elem::Ltod => "TYPE_LTIMEOFDAY",
            Elem::Char => "TYPE_CHAR",
            Elem::Wchar => "TYPE_WCHAR",
            Elem::String => "TYPE_STRING",
            Elem::Wstring => "TYPE_WSTRING",
        },
        Ty::Str { wide: false, .. } => "TYPE_STRING",
        Ty::Str { wide: true, .. } => "TYPE_WSTRING",
        Ty::Array { .. } => "TYPE_ARRAY",
        Ty::Enum(_) => "TYPE_ENUM",
        Ty::Pointer(_) => "TYPE_POINTER",
        Ty::Ref(_) | Ty::Reference(_) => "TYPE_REFERENCE",
        Ty::Itf(_) => "TYPE_INTERFACE",
        _ => "TYPE_USERDEF",
    }
}

/// The nodes of the call graph `edges` that reach themselves: those in a
/// strongly connected component of two or more, and those with an edge
/// to themselves. Tarjan's algorithm, iterative, once over the graph.
fn recursive_nodes(edges: &HashMap<String, Vec<(String, Span)>>) -> Vec<&String> {
    let mut nodes: Vec<&String> = edges.keys().collect();
    for out in edges.values() {
        nodes.extend(out.iter().map(|(t, _)| t));
    }
    nodes.sort();
    nodes.dedup();
    let index_of: HashMap<&String, usize> = nodes.iter().enumerate().map(|(i, n)| (*n, i)).collect();
    let succ: Vec<Vec<usize>> =
        nodes.iter().map(|n| edges.get(*n).into_iter().flatten().map(|(t, _)| index_of[t]).collect()).collect();
    let n = nodes.len();
    let (mut index, mut low, mut on) = (vec![usize::MAX; n], vec![0; n], vec![false; n]);
    let (mut stack, mut next, mut out) = (Vec::new(), 0, Vec::new());
    for root in 0..n {
        if index[root] != usize::MAX {
            continue;
        }
        // (node, the next of its successors to look at)
        let mut work = vec![(root, 0usize)];
        index[root] = next;
        low[root] = next;
        next += 1;
        stack.push(root);
        on[root] = true;
        while let Some(&mut (v, ref mut i)) = work.last_mut() {
            if let Some(&w) = succ[v].get(*i) {
                *i += 1;
                if index[w] == usize::MAX {
                    index[w] = next;
                    low[w] = next;
                    next += 1;
                    stack.push(w);
                    on[w] = true;
                    work.push((w, 0));
                } else if on[w] {
                    low[v] = low[v].min(index[w]);
                }
                continue;
            }
            work.pop();
            if let Some(&(u, _)) = work.last() {
                low[u] = low[u].min(low[v]);
            }
            if low[v] == index[v] {
                let mut scc = Vec::new();
                while let Some(w) = stack.pop() {
                    on[w] = false;
                    scc.push(w);
                    if w == v {
                        break;
                    }
                }
                if scc.len() > 1 || succ[v].contains(&v) {
                    out.extend(scc.into_iter().map(|w| nodes[w]));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod recursion_tests {
    use super::*;

    /// Whether `start` reaches itself, the way it was decided before:
    /// from each node, a search of all it reaches.
    fn reaches_itself(edges: &HashMap<String, Vec<(String, Span)>>, start: &String) -> bool {
        let mut seen: HashSet<&String> = HashSet::new();
        let mut todo: Vec<&String> = edges.get(start).into_iter().flatten().map(|(t, _)| t).collect();
        while let Some(n) = todo.pop() {
            if n == start {
                return true;
            }
            if seen.insert(n) {
                todo.extend(edges.get(n).into_iter().flatten().map(|(t, _)| t));
            }
        }
        false
    }

    #[test]
    fn recursive_nodes_are_those_that_reach_themselves() {
        // Pseudo-random graphs of 1 to 40 nodes, sparse to dense, with
        // calls of themselves, chains and nodes no call leaves.
        let mut seed: u64 = 7;
        let mut rnd = |m: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % m
        };
        let at = Span { file: iecf_diagnostics::FileId(0), start: 0, end: 0 };
        for _ in 0..500 {
            let n = 1 + rnd(40);
            let density = 1 + rnd(4);
            let mut edges: HashMap<String, Vec<(String, Span)>> = HashMap::new();
            for a in 0..n {
                for _ in 0..rnd(density + 1) {
                    edges.entry(format!("N{a}")).or_default().push((format!("N{}", rnd(n)), at));
                }
            }
            let mut got: Vec<&String> = recursive_nodes(&edges);
            got.sort();
            let mut want: Vec<&String> = edges.keys().filter(|k| reaches_itself(&edges, k)).collect();
            want.sort();
            assert_eq!(got, want, "{edges:?}");
        }
    }
}
