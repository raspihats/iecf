//! Expressions: each becomes a C expression of a stated elementary type,
//! with no undefined behaviour - what can overflow, divide by zero or go
//! out of range calls a helper of runtime/iecf.h, which wraps and flags
//! an overflow and faults on division by zero.

use crate::derived::{DTy, Kind};
use crate::names::{Lv, Place, Scope};
use crate::{Gen, R, c_type};
use iecf_diagnostics::{Code, Diagnostic, Span};
use iecf_sema::stdlib::{Dir, unify};
use iecf_sema::types::{Elem, Ty};
use iecf_syntax::ast::*;

const FAULT: &str = "&ctx->fault";
const FLAG: &str = "&ctx->flag";

/// The value of an integer literal as written, without its sign.
fn literal_int(l: &Literal) -> Option<i128> {
    let text = l.text.replace('_', "");
    let text = text.rsplit_once('#').filter(|(b, _)| b.parse::<u32>().is_err()).map_or(text.as_str(), |(_, v)| v);
    let v = if let Some((base, digits)) = text.split_once('#') {
        // A radix outside 2..=36 would panic; the check refuses the base.
        i128::from_str_radix(digits, base.parse().ok().filter(|r| (2..=36).contains(r))?).ok()?
    } else {
        match text.to_ascii_uppercase().as_str() {
            "TRUE" => 1,
            "FALSE" => 0,
            t => t.parse().ok()?,
        }
    };
    Some(if l.negative { -v } else { v })
}

/// The value of a constant integer expression: literals, signs, parentheses
/// and + - * / MOD between them.
pub(crate) fn const_int(e: &Expr) -> Option<i128> {
    match &e.kind {
        ExprKind::Literal(l) if matches!(l.kind, LiteralKind::Int | LiteralKind::Based | LiteralKind::Bool) => {
            literal_int(l)
        }
        ExprKind::Paren(x) => const_int(x),
        ExprKind::Unary(UnaryOp::Neg, x) => const_int(x)?.checked_neg(),
        ExprKind::Unary(UnaryOp::Plus, x) => const_int(x),
        ExprKind::Binary(op, a, b) => {
            let (a, b) = (const_int(a)?, const_int(b)?);
            match op {
                BinaryOp::Add => a.checked_add(b),
                BinaryOp::Sub => a.checked_sub(b),
                BinaryOp::Mul => a.checked_mul(b),
                BinaryOp::Div => a.checked_div(b),
                BinaryOp::Mod => Some(if b == 0 { 0 } else { a.checked_rem(b).unwrap_or(0) }),
                // Bit strings, which are never negative.
                BinaryOp::And if a >= 0 && b >= 0 => Some(a & b),
                BinaryOp::Or if a >= 0 && b >= 0 => Some(a | b),
                BinaryOp::Xor if a >= 0 && b >= 0 => Some(a ^ b),
                _ => None,
            }
        }
        _ => None,
    }
}

/// `T#1h2m3.5s` in nanoseconds (Ed.3 6.3.4: d h m s ms us ns, the last
/// one may have a fraction).
pub(crate) fn duration_ns(text: &str) -> Option<i64> {
    let (_, body) = text.split_once('#')?;
    let body = body.replace('_', "").to_ascii_lowercase();
    let (neg, mut rest) = match body.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, body.as_str()),
    };
    let mut total: i128 = 0;
    while !rest.is_empty() {
        let n = rest.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(rest.len());
        let (num, after) = rest.split_at(n);
        let u = after.find(|c: char| c.is_ascii_digit()).unwrap_or(after.len());
        let (unit, after) = after.split_at(u);
        let scale: i128 = match unit {
            "d" => 86_400_000_000_000,
            "h" => 3_600_000_000_000,
            "m" => 60_000_000_000,
            "s" => 1_000_000_000,
            "ms" => 1_000_000,
            "us" => 1_000,
            "ns" => 1,
            _ => return None,
        };
        let (int, frac) = num.split_once('.').unwrap_or((num, ""));
        let mut v = int.parse::<i128>().ok()? * scale;
        let mut div = 1i128;
        for c in frac.chars() {
            div *= 10;
            v += c.to_digit(10)? as i128 * scale / div;
        }
        total += v;
        rest = after;
    }
    i64::try_from(if neg { -total } else { total }).ok()
}

/// The integer type a type is held in, for the helpers of runtime/iecf.h:
/// itself for the integers and bit strings, DINT for TIME (signed 32-bit
/// milliseconds) and LINT for LTIME (signed 64-bit nanoseconds),
/// docs/dependencies.md. `None` for what this slice does not hold.
pub(crate) fn repr(e: Elem) -> Option<Elem> {
    match e {
        Elem::Time => Some(Elem::Dint),
        Elem::Ltime => Some(Elem::Lint),
        // DATE and DT in seconds since 1970, TOD in ms since midnight.
        Elem::Date | Elem::Tod | Elem::Dt => Some(Elem::Udint),
        // LDATE and LDT in ns since 1970, LTOD in ns since midnight.
        Elem::Ldate | Elem::Ltod | Elem::Ldt => Some(Elem::Lint),
        // A CHAR is its Latin-1 code, a byte; a WCHAR a UTF-16 unit
        // (runtime/iecf.h).
        Elem::Char => Some(Elem::Usint),
        Elem::Wchar => Some(Elem::Uint),
        e if is_intlike(e) => Some(e),
        _ => None,
    }
}

/// A C constant of type `e`, if `v` fits.
pub(crate) fn lit(v: i128, e: Elem) -> Option<String> {
    let r = repr(e)?;
    let (lo, hi) = if r == Elem::Bool { (0, 1) } else { r.int_range()? };
    if v < lo || v > hi {
        return None;
    }
    let t = c_type(e);
    Some(if r.is_signed_int() {
        if v == i64::MIN as i128 {
            format!("(({t})(-INT64_C(9223372036854775807) - 1))")
        } else {
            format!("(({t})INT64_C({v}))")
        }
    } else {
        format!("(({t})UINT64_C({v}))")
    })
}

pub(crate) fn zero(e: Elem) -> String {
    match e {
        Elem::Real => "0.0f".into(),
        Elem::Lreal => "0.0".into(),
        _ => lit(0, e).unwrap_or_else(|| "0".into()),
    }
}

/// Whether this slice holds values of the type: the integers, bit
/// strings, durations, DATE, TOD, DT and reals.
/// A duration, date or time of day: held as an integer in its own unit.
pub(crate) fn is_time_or_date(e: Elem) -> bool {
    matches!(e, Elem::Time | Elem::Ltime | Elem::Date | Elem::Ldate | Elem::Tod | Elem::Ltod | Elem::Dt | Elem::Ldt)
}

pub(crate) fn held(e: Elem) -> bool {
    repr(e).is_some() || e.is_real()
}

/// A real literal as a C constant of `e` (REAL or LREAL): the digits as
/// written, which C reads to the nearest value of the type.
fn real_text(text: &str, e: Elem) -> String {
    let t = text.replace('_', "");
    let t = if t.contains(['.', 'e', 'E']) { t } else { format!("{t}.0") };
    if e == Elem::Real { format!("{t}f") } else { t }
}

/// The C math function under each function of Ed.3 Table 28 that has one.
pub(crate) fn math_function(name: &str) -> Option<&'static str> {
    Some(match name {
        "SQRT" => "sqrt",
        "LN" => "log",
        "LOG" => "log10",
        "EXP" => "exp",
        "SIN" => "sin",
        "COS" => "cos",
        "TAN" => "tan",
        "ASIN" => "asin",
        "ACOS" => "acos",
        "ATAN" => "atan",
        _ => return None,
    })
}

/// The single-precision C function under each of [`math_function`]'s,
/// and EXPT's and ATAN2's: what a REAL's call is with
/// `IECF_REAL_FLOAT_MATH` (runtime/iecf.h `IECF_REAL_FN`).
pub(crate) fn float_function(f: &str) -> &'static str {
    match f {
        "sqrt" => "sqrtf",
        "log" => "logf",
        "log10" => "log10f",
        "exp" => "expf",
        "sin" => "sinf",
        "cos" => "cosf",
        "tan" => "tanf",
        "asin" => "asinf",
        "acos" => "acosf",
        "atan" => "atanf",
        "pow" => "powf",
        _ => "atan2f",
    }
}

/// `TRUNC`, `TRUNC_INT`, `REAL_TRUNC_INT`: the source if named, the target.
pub(crate) fn trunc_names(name: &str) -> Option<(Option<Elem>, Elem)> {
    if name == "TRUNC" {
        return Some((None, Elem::Dint));
    }
    if let Some(to) = name.strip_prefix("TRUNC_") {
        return Some((None, Elem::from_name(to)?));
    }
    let (from, to) = name.split_once("_TRUNC_")?;
    Some((Some(Elem::from_name(from)?), Elem::from_name(to)?))
}

/// `INT` and `DINT` from `INT_TO_DINT`; `(None, DINT)` from `TO_DINT`.
pub(crate) fn conversion_names(name: &str) -> Option<(Option<Elem>, Elem)> {
    if let Some(to) = name.strip_prefix("TO_") {
        return Some((None, Elem::from_name(to)?));
    }
    let mut from = 0;
    while let Some(i) = name[from..].find("_TO_") {
        let (a, b) = (&name[..from + i], &name[from + i + 4..]);
        if let (Some(a), Some(b)) = (Elem::from_name(a), Elem::from_name(b)) {
            return Some((Some(a), b));
        }
        from += i + 1;
    }
    None
}

/// A BCD conversion (Ed.3 Table 22, 3a-4b): whether it goes to BCD, the
/// type its name gives the input, and the result's. `WORD_BCD_TO_INT`,
/// `BCD_TO_INT`, `INT_TO_BCD_WORD`, `TO_BCD_WORD`.
pub(crate) fn bcd_names(name: &str) -> Option<(bool, Option<Elem>, Elem)> {
    if let Some(to) = name.strip_prefix("BCD_TO_") {
        return Some((false, None, Elem::from_name(to)?));
    }
    if let Some(to) = name.strip_prefix("TO_BCD_") {
        return Some((true, None, Elem::from_name(to)?));
    }
    if let Some((a, b)) = name.split_once("_BCD_TO_") {
        return Some((false, Some(Elem::from_name(a)?), Elem::from_name(b)?));
    }
    let (a, b) = name.split_once("_TO_BCD_")?;
    Some((true, Some(Elem::from_name(a)?), Elem::from_name(b)?))
}

/// The endianness functions (Ed.3 Table 37).
pub(crate) fn is_endian(name: &str) -> bool {
    matches!(name, "TO_BIG_ENDIAN" | "FROM_BIG_ENDIAN" | "TO_LITTLE_ENDIAN" | "FROM_LITTLE_ENDIAN")
}

/// MOVE for an endianness function: what it gives of a value it does not
/// convert, a string, a reference, NULL, or one with no part it converts,
/// is MOVE's.
pub(crate) fn as_move(name: &str) -> &str {
    if is_endian(name) { "MOVE" } else { name }
}

/// Whether the endianness functions convert a value of `t` (Ed.3
/// 6.6.2.5.13): ANY_INT and ANY_BIT of 16 bits or more, ANY_REAL, WCHAR,
/// TIME, as Ed.3 lists them ("Other data types are not converted"); with
/// `dates` (the endian-dates extension) LTIME and the dates and times of
/// day too, as PLCnext converts them. Any other, an enumerated value too,
/// is given back as it is.
pub(crate) fn endian_converts(t: Elem, dates: bool) -> bool {
    use Elem::*;
    if matches!(t, Ltime | Date | Tod | Dt | Ldate | Ltod | Ldt) {
        return dates;
    }
    matches!(
        t,
        Int | Dint
            | Lint
            | Uint
            | Udint
            | Ulint
            | Word
            | Dword
            | Lword
            | Real
            | Lreal
            | Wchar
            | Time
            | Ltime
            | Date
            | Tod
            | Dt
            | Ldate
            | Ltod
            | Ldt
    )
}

/// Whether every value of `own` is one of `want`: integers by their
/// ranges, a bit string as the unsigned integer of its width.
fn holds(want: Elem, own: Elem) -> bool {
    let range = |e: Elem| e.unsigned_of().unwrap_or(e).int_range();
    match (range(want), range(own)) {
        (Some((wl, wh)), Some((ol, oh))) => wl <= ol && oh <= wh,
        _ => true,
    }
}

fn is_intlike(e: Elem) -> bool {
    e.is_int() || e.is_bit()
}

/// What a TIME or an LTIME holds, for a message.
pub(crate) fn duration_range(t: Elem) -> &'static str {
    if t == Elem::Ltime {
        "an LTIME holds, about 292 years either way (docs/behaviour/time.md)"
    } else {
        "a TIME holds, T#-24d20h31m23s648ms to T#24d20h31m23s647ms: use LTIME (LT#)"
    }
}

pub(crate) fn expr_duration(l: &Literal) -> Option<i128> {
    let ns: i128 = duration_ns(&l.text)?.into();
    Some(if l.negative { -ns } else { ns })
}

impl Gen<'_> {
    /// A call of the user's FUNCTION: `F_<NAME>(ctx, inputs...)`, every
    /// input given, by its argument or by its initial value.
    pub(crate) fn user_call(&mut self, e: &Expr, callee: &Expr, args: &[Arg], scope: &Scope) -> R<String> {
        // action-call: `fb.act()` or bare `act()` - the action's body
        // run once against the instance; it takes no arguments and
        // gives no value.
        if let Some((owner, action)) = self.types.action_call(e.span) {
            let (owner, action) = (owner.to_string(), action.to_string());
            let this = match &callee.kind {
                ExprKind::Member(base, _) => match self.call_instance(base, scope)? {
                    Some(Place::Block(lv, _)) => format!("&({lv})"),
                    _ => return self.not_yet(base.span, "an action called on this"),
                },
                _ => "self".to_string(),
            };
            let key = self.queue_action(&owner, &action);
            // Its body may fault - and, recursion, a call past the depth
            // limit does: the statement stops after it.
            self.may_fault = true;
            return Ok(format!("A_{key}(ctx, {this})"));
        }
        // `inst.m(...)`, `THIS.m(...)`: the method's C function, given the
        // instance (Ed.3 6.6.5.4.4).
        let (key, this, sig) = match (self.types.method_call(e.span), &callee.kind) {
            (Some(k), ExprKind::Member(base, _)) => {
                let k = k.to_string();
                let a = iecf_sema::split_key(&k).map_or("", |(t, _)| t).to_string();
                // SUPER.m(): the base's, bound statically (Ed.3 6.6.5.7.3).
                if matches!(&base.kind, ExprKind::Name(id) if id.is("SUPER")) {
                    let Some(Place::Block(_, d)) = scope.vars.get("THIS").cloned() else {
                        return self.not_yet(base.span, "SUPER here");
                    };
                    let Some(b) = self.types.base(&d).map(str::to_string) else {
                        return self.not_yet(base.span, "SUPER here");
                    };
                    let sig = self.fn_sig(&k, callee.span)?;
                    (k, Some(format!("&(*self).base{}", self.up_path(&b, &a))), sig)
                } else if self.is_itf(&a) {
                    // Through an interface: checked on a line of its own, NULL
                    // stopping the statement before the call (OO.md D8);
                    // then its table's slot, given the instance (itf.rs).
                    let Some(Ty::Itf(j)) = self.types.expr(base.span).cloned() else {
                        return self.not_yet(base.span, "a method called on this");
                    };
                    if !self.pre_ok {
                        return self.not_yet(e.span, "a method called through an interface here");
                    }
                    let v = self.itf_value(base, &j, scope)?;
                    let t = self.fresh("i");
                    self.str_temps.push(format!("iecf_itf_t {t} = {v};"));
                    self.str_temps.push(format!("if ({t}.self == NULL) iecf_fail(&ctx->fault, IECF_FAULT_NULL);"));
                    self.str_temps.push(crate::enable::STOP.to_string());
                    self.may_fault = false;
                    let m = iecf_sema::split_key(&k).map_or("", |(_, m)| m).to_string();
                    let mut sig = self.fn_sig_q(&k, callee.span, false)?;
                    sig.c_name = format!("((const IT_{j}_t *){t}.table)->m_{m}");
                    sig.eno = false;
                    (k, Some(format!("{t}.self")), sig)
                } else {
                    let (lv, s) = match self.call_instance(base, scope)? {
                        Some(Place::Block(lv, s)) => (lv, s),
                        _ => return self.not_yet(base.span, "a method called on this"),
                    };
                    // Through a reference: checked on a line of its own, a
                    // NULL one stopping the statement before the call
                    // (OO.md D8), which would find no table.
                    let lv = if self.pre_ok && matches!(strip_paren(base).kind, ExprKind::Deref(_)) {
                        let o = self.fresh("o");
                        self.str_temps.push(format!("B_{s}_t *{o} = &({lv});"));
                        self.str_temps.push(crate::enable::STOP.to_string());
                        self.may_fault = false;
                        format!("(*{o})")
                    } else {
                        lv
                    };
                    let poly = self.is_poly(base, &scope.poly);
                    match self.dispatch(&lv, &s, &k, poly, callee.span)? {
                        Some((_, this, sig)) => (k, Some(this), sig),
                        None => {
                            let sig = self.fn_sig(&k, callee.span)?;
                            (k, Some(format!("&({lv}){}", self.up_path(&s, &a))), sig)
                        }
                    }
                }
            }
            (_, ExprKind::Name(id)) => {
                let key = id.text.to_ascii_uppercase();
                if let Some(Place::Fb(..)) = scope.vars.get(&key) {
                    return self.not_yet(e.span, "a function block called inside an expression");
                }
                let sig = self.fn_sig(&key, callee.span)?;
                (key, None, sig)
            }
            _ => return self.not_yet(callee.span, "this call"),
        };
        // Taken before the arguments are written, so a call among them
        // does not take it.
        let want = self.want_eno.take();
        // A call among the arguments has in-out copies of its own.
        let outer_backs = std::mem::take(&mut self.in_out_backs);
        let r = self.user_call_args(e, &key, sig, (this, want), args, scope);
        let backs = std::mem::replace(&mut self.in_out_backs, outer_backs);
        debug_assert!(backs.is_empty() || r.is_err());
        r
    }

    /// action-call: `owner`'s action `name`, queued for `function` to
    /// write as `A_<key>` (lib.rs), deduped as a FUNCTION's is.
    fn queue_action(&mut self, owner: &str, name: &str) -> String {
        let key = iecf_sema::method_key(owner, name);
        self.action_keys.entry(key.clone()).or_insert_with(|| (owner.to_string(), name.to_string()));
        if self.fn_queued.insert(key.clone()) {
            self.fn_queue.push(key.clone());
        }
        key
    }

    fn user_call_args(
        &mut self,
        e: &Expr,
        key: &str,
        sig: crate::FnSig,
        // The instance a method is called on, and the local an EN/ENO
        // call wants ENO in.
        (this, want): (Option<String>, Option<String>),
        args: &[Arg],
        scope: &Scope,
    ) -> R<String> {
        let key = key.to_string();
        let mut given: Vec<Option<&Expr>> = vec![None; sig.inputs.len()];
        // Each output's target, and whether it is taken negated (`NOT q =>`).
        let mut taken: Vec<Option<(&Expr, bool)>> = vec![None; sig.outputs.len()];
        // In order, each parameter where it is declared (Ed.3 6.6.1.4.2):
        // an input or in-out given, an output taken.
        let input_at = |name: &str| sig.inputs.iter().position(|(k, _, _)| k == name);
        let output_at = |name: &str| sig.outputs.iter().position(|(k, _, _)| k == name);
        for (i, a) in args.iter().enumerate() {
            let declared = sig.declared.get(i).map(String::as_str);
            match a {
                Arg::Positional(x) if let Some(j) = declared.and_then(input_at) => given[j] = Some(x),
                Arg::Positional(x) if let Some(j) = declared.and_then(output_at) => taken[j] = Some((x, false)),
                Arg::Input(n, x) if let Some(j) = sig.inputs.iter().position(|(k, _, _)| n.is(k)) => given[j] = Some(x),
                Arg::Output { not, name, target }
                    if let Some(j) = sig.outputs.iter().position(|(k, _, _)| name.is(k)) =>
                {
                    taken[j] = Some((target, *not))
                }
                _ => return self.not_yet(e.span, "this argument of a FUNCTION (EN, ENO)"),
            }
        }
        let mut codes = vec!["ctx".to_string()];
        codes.extend(this);
        if sig.eno {
            codes.push(match want {
                Some(t) => {
                    self.eno_used = true;
                    format!("&{t}")
                }
                None => "&(IEC_BOOL){1}".into(),
            });
        }
        // A STRING, array or structure result: a buffer of the
        // statement's, which the function writes (params.rs).
        let buf = match &sig.ret_data {
            Some(t) => {
                let b = match t.kind {
                    Kind::Str(n, w) => self.buffer(n, w),
                    _ => {
                        let r = self.fresh("d");
                        // Declared where the statement can read it, an
                        // EN call's block around the call or not (enable.rs).
                        self.str_temps.push(format!("{}{};", crate::enable::DECL, self.declare(t, &r)));
                        r
                    }
                };
                codes.push(format!("&{b}"));
                Some(b)
            }
            None => None,
        };
        for ((n, t, default), x) in sig.inputs.iter().zip(given) {
            if let Some(dt) = sig.data.get(n).cloned() {
                codes.push(match (x, default) {
                    (Some(x), Some(_)) => self.data_arg(x, &dt, scope)?,
                    (None, Some(_)) => "NULL".to_string(),
                    // A VAR_IN_OUT CONSTANT: a pointer to the value, as an
                    // input's (params.rs).
                    (Some(x), None) if sig.constant.contains(n) => self.data_arg_cut(x, &dt, scope, false)?,
                    (Some(x), None) => self.data_inout(x, &dt, scope)?,
                    (None, None) => return self.not_yet(e.span, "a call that leaves an in-out unbound"),
                });
                continue;
            }
            // An interface: the instance given, or NULL (itf.rs).
            if let (Some(i), Some(x)) = (sig.in_itfs.get(n).cloned(), x) {
                codes.push(self.itf_value(x, &i, scope)?);
                continue;
            }
            // An instance for an in-out of a block type: its part of that
            // type (Ed.3 6.6.8; the checker allowed a derived one).
            if let (Some(k), Some(x)) = (sig.in_blocks.get(n), x) {
                let Some(Place::Block(xlv, xs)) = self.call_instance(x, scope)? else {
                    return self.not_yet(x.span, "this instance given to an in-out");
                };
                codes.push(format!("&({xlv}){}", self.up_path(&xs, k)));
                continue;
            }
            codes.push(match (x, default) {
                // An input of a subrange: clamped and flagged here, at the
                // call, as a block's input is.
                (Some(x), Some(_)) => {
                    let v = self.value_as(x, *t, scope)?;
                    self.clamp(&v, *t, sig.ranges.get(n).copied())
                }
                (None, Some(d)) => d.clone(),
                (Some(x), None) if sig.constant.contains(n) => {
                    let r = sig.ranges.get(n).copied();
                    self.const_in_out_arg(x, *t, r, scope)?
                }
                (Some(x), None) => self.in_out_arg(x, *t, scope)?,
                (None, None) => return self.not_yet(e.span, "a call that leaves an in-out unbound"),
            });
        }
        self.may_fault = true;
        let effects = self.fn_effects(&key)? || taken.iter().any(Option::is_some);
        if !effects {
            codes.extend(sig.outputs.iter().map(|_| "NULL".to_string()));
            let call = format!("{}({})", sig.c_name, codes.join(", "));
            return match (&sig.ret_data, buf) {
                // An array or a structure: the call a line of its own, the
                // buffer its value.
                (Some(t), Some(b)) if !matches!(t.kind, Kind::Str(..)) => {
                    if !self.pre_ok {
                        return self.not_yet(e.span, "a FUNCTION giving an array or structure here");
                    }
                    self.str_temps.push(format!("{call};"));
                    self.str_temps.push(crate::enable::STOP.to_string());
                    self.may_fault = false;
                    Ok(b)
                }
                _ => Ok(call),
            };
        }
        // With effects - an output taken, an in-out, a global written:
        // the call a line of its own, in the order of the statement's
        // operands (`seq`), into a temporary, its outputs stored after it
        // - after the check that stops the statement if it faulted (Ed.3
        // 6.6.1.4: outputs are set by the call; a statement that faults
        // stores nothing).
        if !self.seq || !self.pre_ok {
            return self.not_yet(e.span, "a call of a FUNCTION with effects (an output taken, an in-out, a VAR_EXTERNAL) outside a statement's own expression");
        }
        let mut outs = Vec::new();
        for ((n, t, _), take) in sig.outputs.iter().zip(&taken) {
            // An ARRAY[*] output: the array it is taken into (flex.rs).
            if let Some(DTy { kind: Kind::Flex(..), .. }) = sig.data.get(n) {
                let Some((target, _)) = take else {
                    return self.not_yet(e.span, "a call that does not take an ARRAY[*] output");
                };
                codes.push(self.flex_arg_as(target, scope, false, true)?);
                outs.push((String::new(), *t, n.clone()));
                continue;
            }
            let o = self.fresh("o");
            match sig.data.get(n) {
                Some(dt) => self.str_temps.push(format!("{};", self.declare(dt, &o))),
                None => self.str_temps.push(format!("{} {o} = {};", c_type(*t), zero(*t))),
            }
            codes.push(format!("&{o}"));
            outs.push((o, *t, n.clone()));
        }
        let r = self.fresh("r");
        let call = format!("{}({});", sig.c_name, codes.join(", "));
        // A conversion that failed before the call - in an operand before
        // it, in an input, in the index of an in-out - leaves the
        // statement undone: the call is not made (docs/dependencies.md).
        match (sig.ret, self.keep.clone()) {
            (Some(t), None) => self.str_temps.push(format!("{} {r} = {call}", c_type(t))),
            (Some(t), Some(k)) => {
                self.str_temps.push(format!("{} {r} = {};", c_type(t), zero(t)));
                self.str_temps.push(format!("if (!{k}) {r} = {call}"));
            }
            // Without a result, a statement of its own (Ed.3 6.6.2.1).
            (None, None) => self.str_temps.push(call),
            (None, Some(k)) => self.str_temps.push(format!("if (!{k}) {call}")),
        }
        self.str_temps.push(crate::enable::STOP.to_string());
        self.may_fault = false;
        // An in-out given a copy is stored back first, as it was written
        // during the call; then the outputs, set at its return.
        let mut stores = std::mem::take(&mut self.in_out_backs);
        for ((o, t, n), take) in outs.iter().zip(&taken) {
            let Some((target, not)) = take else { continue };
            if o.is_empty() {
                continue;
            }
            if let Some(dt) = sig.data.get(n).cloned() {
                stores.push(self.data_output(o, &dt, target, scope)?);
                continue;
            }
            let v = if *not { format!("((IEC_BOOL)!{o})") } else { o.clone() };
            let to = self.elem_of(target)?;
            // Widened as the checker allowed (Ed.3 6.6.1.6, rule 5).
            let v = self.widen(target.span, v, *t, to)?;
            stores.push(self.store_to(target, v, to, scope, "a FUNCTION's output given to this")?);
        }
        // An element's index out of bounds stops the task before any
        // output is stored.
        if self.may_fault {
            self.str_temps.push(crate::enable::STOP.to_string());
        }
        // Undone, the statement stores nothing: not an output, where a
        // conversion in its target failed, nor one after it.
        if let Some(k) = &self.keep {
            for s in &mut stores {
                *s = format!("if (!{k}) {{ {s} }}");
            }
        }
        if self.gating {
            self.gated_stores = stores;
        } else {
            self.str_temps.extend(stores);
        }
        // Its faults are checked on its own lines above.
        self.may_fault = false;
        Ok(match buf {
            Some(b) => b,
            None if sig.ret.is_some() => r,
            None => "0".to_string(),
        })
    }

    /// A FUNCTION's in-out given `x`: a pointer to the variable, of the
    /// in-out's type exactly (the checker allowed it, Ed.3 6.6.1.6 rule
    /// 6). An element by a computed index is found first, on a line of
    /// the statement's own, so an index out of bounds stops the statement
    /// before the function runs on another element; a call with effects
    /// in that index is made there, once, in order (`seq`). A variable at
    /// an address, whose bytes no C pointer of its type may point at (C
    /// output §4), or one of a subrange, which the function could write
    /// outside it, is given a copy (`in_out_copy`).
    pub(crate) fn in_out_arg(&mut self, x: &Expr, t: Elem, scope: &Scope) -> R<String> {
        // A place, not an operand: its index is read where it is used, not
        // on a line of its own (`seq`) - unless it calls a FUNCTION with
        // effects, which must be made once, before the call.
        let effects = self.seq && self.calls_effects(x, scope)?;
        let seq = std::mem::replace(&mut self.seq, effects);
        let r = self.in_out_place(x, t, scope);
        self.seq = seq;
        r
    }

    /// `x` given to a FUNCTION's or method's elementary VAR_IN_OUT
    /// CONSTANT of `t` (the in-out-constant extension): a variable of `t`
    /// itself, by its address, as any in-out; any other value - a
    /// constant's, a literal, an expression, an element, a variable at an
    /// address or of another type - a copy made for the call (a C99
    /// compound literal, alive to the end of the statement), clamped into
    /// a subrange and flagged as an input is, and never stored back.
    pub(crate) fn const_in_out_arg(
        &mut self,
        x: &Expr,
        t: Elem,
        range: Option<(i128, i128)>,
        scope: &Scope,
    ) -> R<String> {
        if let ExprKind::Name(id) = &strip_paren(x).kind
            && let Some(Place::Field(f, own)) = scope.vars.get(&id.text.to_ascii_uppercase())
            && *own == t
            && range.is_none()
        {
            return Ok(format!("&({f})"));
        }
        let v = self.value_as(x, t, scope)?;
        let ct = c_type(t);
        let v = match range {
            // Clamped and flagged into the statement's record, as its
            // other flags are.
            Some((lo, hi)) if t.is_signed_int() => {
                self.may_flag = true;
                format!("(({ct})iecf_clamp_s({FLAG}, (int64_t)({v}), INT64_C({lo}), INT64_C({hi})))")
            }
            Some((lo, hi)) => {
                self.may_flag = true;
                format!("(({ct})iecf_clamp_u({FLAG}, (uint64_t)({v}), UINT64_C({lo}), UINT64_C({hi})))")
            }
            None => v,
        };
        Ok(format!("&({ct}){{{v}}}"))
    }

    fn in_out_place(&mut self, x: &Expr, t: Elem, scope: &Scope) -> R<String> {
        if let ExprKind::Name(id) = &x.kind {
            match scope.vars.get(&id.text.to_ascii_uppercase()) {
                Some(Place::Field(f, own)) if *own == t => return Ok(format!("&({f})")),
                Some(Place::Located { ty, .. }) if *ty == t => return self.in_out_copy(x, t, scope),
                _ => {}
            }
        }
        let saved = std::mem::replace(&mut self.may_fault, false);
        let found = match self.instance_input(x, scope)? {
            Some(p) => Some(p),
            None => self.data_path(x, scope)?,
        };
        let faults = std::mem::replace(&mut self.may_fault, saved);
        match found {
            Some((Lv::C(c), dt)) if dt.scalar() == Some(t) && dt.range.is_none() => {
                if !faults {
                    return Ok(format!("&({c})"));
                }
                if !self.pre_ok {
                    return self.not_yet(x.span, "an in-out given an element by a computed index here");
                }
                let q = self.fresh("q");
                self.str_temps.push(format!("{} *{q} = &({c});", c_type(t)));
                self.str_temps.push(crate::enable::STOP.to_string());
                Ok(q)
            }
            // Through a reference too: it may reach the image.
            Some((lv, dt)) if dt.scalar() == Some(t) => self.in_out_copy_at(x, t, lv, dt.range, faults),
            _ => self.not_yet(x.span, "this VAR_IN_OUT argument"),
        }
    }

    /// `f.a`, an elementary input of an instance - or a PUBLIC variable -
    /// as a place: its field, which an in-out may be given and an output
    /// or ENO taken into, as an assignment may set it from outside (Ed.3
    /// 6.6.7.2.2). An output is
    /// the block's to write (E0015). `None` for anything else.
    pub(crate) fn instance_input(&mut self, x: &Expr, scope: &Scope) -> R<Option<(Lv, crate::derived::DTy)>> {
        let ExprKind::Member(base, m) = &strip_paren(x).kind else { return Ok(None) };
        if !matches!(self.types.expr(base.span), Some(Ty::Fb(_))) {
            return Ok(None);
        }
        let Some(fb) = self.fb_place(base, scope)?.and_then(|p| self.iface(&p)) else { return Ok(None) };
        Ok(match fb.param(&m.text).cloned() {
            Some((name, field, t, Dir::Input)) => Some((
                Lv::C(format!("{}.{field}", fb.lv)),
                crate::derived::DTy { kind: Kind::Elem(t), init: None, range: fb.ranges.get(&name).copied() },
            )),
            _ => None,
        })
    }

    /// An in-out given a copy of `x`, a variable at an address or of a
    /// subrange: its value read before the call, stored back after it as
    /// an output is - clamped into a subrange and flagged, and not at all
    /// if the call faults (docs/dependencies.md). Siemens passes an
    /// elementary in-out so, copied in and back.
    fn in_out_copy(&mut self, x: &Expr, t: Elem, scope: &Scope) -> R<String> {
        if !self.pre_ok {
            return self.not_yet(x.span, "an in-out given a variable at an address or of a subrange here");
        }
        let saved = std::mem::replace(&mut self.may_fault, false);
        let v = self.value(x, scope)?;
        let q = self.fresh("q");
        self.str_temps.push(format!("{} {q} = {v};", c_type(t)));
        let back = self.store_to(x, q.clone(), t, scope, "an in-out given this")?;
        if std::mem::replace(&mut self.may_fault, saved) {
            self.str_temps.push(crate::enable::STOP.to_string());
        }
        self.in_out_backs.push(back);
        Ok(format!("&{q}"))
    }

    /// As `in_out_copy`, for a place already found at `lv`: found once,
    /// on a line of its own (`hoisted`), so an index - and a call with
    /// effects in it - is worked out once, both for the read and for the
    /// store back; one out of bounds (`faults`) stops the statement
    /// before the call.
    fn in_out_copy_at(&mut self, x: &Expr, t: Elem, lv: Lv, range: Option<(i128, i128)>, faults: bool) -> R<String> {
        if !self.pre_ok {
            return self.not_yet(x.span, "an in-out given a variable at an address or of a subrange here");
        }
        let lv = self.hoisted(lv, t);
        let q = self.fresh("q");
        self.str_temps.push(format!("{} {q} = {};", c_type(t), lv.load(t)));
        if faults {
            self.str_temps.push(crate::enable::STOP.to_string());
        }
        let v = self.clamp(&q, t, range);
        self.in_out_backs.push(lv.store(t, &v));
        Ok(format!("&{q}"))
    }

    /// The type of `e`; an enumerated one as the integer it is held in.
    pub(crate) fn ty_of(&mut self, e: &Expr) -> R<Ty> {
        match self.types.expr(e.span) {
            Some(Ty::Enum(k)) => {
                let k = k.clone();
                Ok(Ty::Elem(self.enum_base(&k, e.span)?))
            }
            Some(t) => Ok(t.clone()),
            None => self.not_yet(e.span, "this expression"),
        }
    }

    /// The enumerated value `e` names, if it names one: `idle`, `mode#idle`.
    pub(crate) fn enum_const(&mut self, e: &Expr) -> R<Option<String>> {
        let name = match &e.kind {
            ExprKind::Name(id) => id,
            ExprKind::EnumValue { value, .. } => value,
            ExprKind::Paren(x) => return self.enum_const(x),
            _ => return Ok(None),
        };
        let Some(Ty::Enum(k)) = self.types.expr(e.span).cloned() else { return Ok(None) };
        self.enum_base(&k, e.span)?;
        match self.enum_value(&k, &name.text) {
            Some(v) => Ok(Some(v)),
            None => {
                // A CONSTANT of the enumeration, where no variable is in
                // scope: its own initial value (consts.rs).
                if matches!(e.kind, ExprKind::Name(_))
                    && let Some(d) = self.const_decl(&name.text, name.span)
                    && let Some(Init::Expr(x)) = &d.init
                {
                    let up = name.text.to_ascii_uppercase();
                    if self.const_busy.contains(&up) {
                        return self.const_cycle(e.span);
                    }
                    self.const_busy.push(up);
                    let v = self.enum_const(x);
                    self.const_busy.pop();
                    if let Some(v) = v? {
                        return Ok(Some(v));
                    }
                }
                self.not_yet(e.span, format!("the value {}", name.text))
            }
        }
    }

    /// A variable of a derived type, or an element or field of one: its C
    /// lvalue and type. An index is checked where it is used: out of its
    /// bounds it faults and reads element 0 (runtime/iecf.h).
    pub(crate) fn data_path(&mut self, e: &Expr, scope: &Scope) -> R<Option<(Lv, DTy)>> {
        match &e.kind {
            ExprKind::Name(id) => match scope.vars.get(&id.text.to_ascii_uppercase()) {
                Some(Place::Data(lv, t)) => Ok(Some((lv.clone(), t.clone()))),
                Some(Place::Itf(lv, i)) => Ok(Some((Lv::C(lv.clone()), crate::derived::DTy::itf(i)))),
                // A whole instance, a value as a structure is (inst.rs).
                Some(p) => Ok(crate::inst::whole(p)),
                None => Ok(None),
            },
            ExprKind::Paren(x) => self.data_path(x, scope),
            // A directly represented variable written in a body (Ed.3
            // 6.5.5, deprecated: W0002): its place in the image, as a
            // variable declared there has it.
            ExprKind::DirectAddress(a) => {
                let t = self.elem_of(e)?;
                match self.located(a, t)? {
                    Place::Located { area, size, byte, bit, ty } => Ok(Some((
                        Lv::Bytes {
                            area: crate::names::Area::Image(area),
                            off: format!("{byte}u"),
                            bit: (size == 'X').then_some(bit),
                        },
                        crate::derived::DTy { kind: Kind::Elem(ty), init: None, range: None },
                    ))),
                    // A hierarchical address: through its slot.
                    Place::Data(lv, t) => Ok(Some((lv, t))),
                    _ => Ok(None),
                }
            }
            ExprKind::Member(base, m) => {
                // A function block's input or output of an array, structure
                // or STRING type.
                if matches!(&base.kind, ExprKind::Name(_) | ExprKind::Deref(_) | ExprKind::Paren(_))
                    && let Some(p) = self.fb_place(base, scope)?
                {
                    let Place::Block(lv, block) = &p else { return Ok(None) };
                    let name = m.text.to_ascii_uppercase();
                    let Some(b) = self.blocks.get(block) else { return Ok(None) };
                    let found = b.data.iter().find(|(n, _, _)| *n == name);
                    // An elementary input or output is value()'s.
                    return Ok(found.map(|(n, t, _)| (Lv::C(format!("{lv}.{}", b.field(n))), t.clone())));
                }
                let Some((lv, t)) = self.data_path(base, scope)? else { return Ok(None) };
                // A member of an instance that is an element or a field
                // (inst.rs): an elementary one is value()'s too.
                match (&lv, &t.kind) {
                    (Lv::C(c), Kind::Block(k)) => {
                        let name = m.text.to_ascii_uppercase();
                        let Some(b) = self.blocks.get(k) else { return Ok(None) };
                        let found = b.data.iter().find(|(n, _, _)| *n == name);
                        return Ok(found.map(|(n, t, _)| (Lv::C(format!("{c}.{}", b.field(n))), t.clone())));
                    }
                    (_, Kind::Block(_) | Kind::Std(_)) => return Ok(None),
                    _ => {}
                }
                self.lv_member(&lv, &t, &m.text.to_ascii_uppercase(), m.span).map(Some)
            }
            // `p[i]`, through a pointer as `p^` (ptrs.rs).
            ExprKind::Index(base, _) if self.is_pointer(base) => self.ptr_deref(e, scope),
            ExprKind::Index(base, idx) => {
                let Some((lv, t)) = self.data_path(base, scope)? else {
                    return self.not_yet(e.span, "this index");
                };
                if let (Kind::Flex(_, n), Lv::C(d)) = (&t.kind, &lv) {
                    if idx.len() > *n {
                        return self.not_yet(e.span, "an index of another count of dimensions");
                    }
                    let mut offs = Vec::new();
                    for (k, i) in idx.iter().enumerate() {
                        offs.push(self.flex_index(i, d, k, scope)?);
                    }
                    return self.lv_index(&lv, &t, &offs, e.span).map(Some);
                }
                let Kind::Array(_, bounds) = &t.kind else { return self.not_yet(e.span, "this index") };
                if idx.len() > bounds.len() {
                    return self.not_yet(e.span, "an index of another count of dimensions");
                }
                let mut offs = Vec::new();
                for (i, (lo, hi)) in idx.iter().zip(bounds.clone()) {
                    offs.push(self.index(i, lo, hi, scope)?);
                }
                self.lv_index(&lv, &t, &offs, e.span).map(Some)
            }
            ExprKind::Deref(base) => self.deref_path(base, scope),
            // A part of a bit string (Ed.3 Table 17).
            ExprKind::BitAccess(base, lit) => {
                let whole = match &strip_paren(base).kind {
                    ExprKind::Name(id) => scope.vars.get(&id.text.to_ascii_uppercase()).and_then(elem_lv),
                    _ => self.data_path(base, scope)?.and_then(|(lv, t)| t.scalar().map(|e| (lv, e))),
                };
                // A block's elementary input or output read from outside,
                // `f.q.%X2`: its value, which nothing outside writes (the
                // checker refuses a store to an output; an input set from
                // outside is a target, stmt.rs).
                let whole = match whole {
                    Some(w) => Some(w),
                    None if matches!(&strip_paren(base).kind, ExprKind::Member(b, _)
                        if matches!(self.types.expr(b.span), Some(Ty::Fb(_)))) =>
                    {
                        let of = self.elem_of(base)?;
                        let v = self.value_as(base, of, scope)?;
                        Some((Lv::C(format!("({v})")), of))
                    }
                    None => None,
                };
                let Some((lv, of)) = whole else { return self.not_yet(e.span, "this part of a variable") };
                Ok(Some(part_of(lv, of, lit)))
            }
            // The result of the project's FUNCTION or method that gives
            // an array, a structure or an instance: the statement's
            // buffer the call wrote (params.rs), a part of it read there.
            // SEL, MUX or MOVE of arrays, structures or instances.
            ExprKind::Call { args, .. } if self.types.std_call(e.span).is_some() => self.select_data(e, args, scope),
            ExprKind::Call { callee, args } => match self.called_sig_now(e)?.and_then(|s| s.ret_data) {
                Some(t) if !matches!(t.kind, Kind::Str(..) | Kind::Itf(_)) => {
                    if let Some(b) = self.call_bufs.get(&e.span) {
                        return Ok(Some((Lv::C(b.clone()), t)));
                    }
                    // With EN or ENO: the call in its block (enable.rs).
                    let b = match self.gated(e, args, scope, false)? {
                        Some((b, _)) => b,
                        None => self.user_call(e, callee, args, scope)?,
                    };
                    self.call_bufs.insert(e.span, b.clone());
                    Ok(Some((Lv::C(b), t)))
                }
                _ => Ok(None),
            },
            _ => Ok(None),
        }
    }

    /// SEL, MUX or MOVE of arrays, structures or instances (Ed.3 Table
    /// 32, footnote d): the input selected, where it is - a pointer to
    /// it, so nothing is copied. Every input is computed first, in order,
    /// as any function's: the selector, then each input's place, its
    /// indices checked. MUX's K outside 0..n-1 faults and gives IN0.
    /// An endianness function (Table 37) is MOVE, of an array or a
    /// structure with a part it converts a copy, converted (`endian_in`).
    /// `None` for any other standard function, or elementary inputs.
    fn select_data(&mut self, e: &Expr, args: &[Arg], scope: &Scope) -> R<Option<(Lv, DTy)>> {
        let Some(mut sc) = self.types.std_call(e.span).cloned() else { return Ok(None) };
        let big = is_endian(&sc.name).then(|| u8::from(sc.name.contains("BIG")));
        sc.name = as_move(&sc.name).to_string();
        if !matches!(sc.name.as_str(), "SEL" | "MUX" | "MOVE") {
            return Ok(None);
        }
        let input = |name: &str| sc.inputs.iter().find(|(n, _)| n == name).and_then(|(_, s)| sc.input(args, *s));
        let ins: Vec<&Expr> = match sc.name.as_str() {
            "MOVE" => input("IN").into_iter().collect(),
            "SEL" => [input("IN0"), input("IN1")].into_iter().flatten().collect(),
            _ => sc.inputs.iter().skip(1).filter_map(|(_, s)| sc.input(args, *s)).collect(),
        };
        // Only a whole value: an elementary one is value()'s.
        let result = self.types.expr(e.span).cloned();
        if !matches!(result, Some(Ty::Array { .. } | Ty::Struct(_) | Ty::Fb(_) | Ty::Itf(_) | Ty::Ref(_))) {
            return Ok(None);
        }
        if let Some((b, t)) = self.sel_bufs.get(&e.span) {
            return Ok(Some((Lv::C(b.clone()), t.clone())));
        }
        if !self.pre_ok {
            return self.not_yet(e.span, format!("{} of an array, a structure or an instance here", sc.called));
        }
        let selector = match sc.name.as_str() {
            "SEL" => {
                let Some(g) = input("G") else { return Ok(None) };
                let c = self.value_as(g, Elem::Bool, scope)?;
                let v = self.fresh("g");
                self.str_temps.push(format!("IEC_BOOL {v} = {c};"));
                Some(v)
            }
            "MUX" => {
                let Some(k) = input("K") else { return Ok(None) };
                let c = match self.ty_of(k)? {
                    Ty::Elem(Elem::Ulint) => format!("iecf_mux_k((uint64_t)({}))", self.value(k, scope)?),
                    Ty::Elem(t) if t.is_int() => format!("(int64_t)({})", self.value(k, scope)?),
                    _ => self.value_as(k, Elem::Lint, scope)?,
                };
                let v = self.fresh("k");
                self.str_temps.push(format!("int64_t {v} = {c};"));
                Some(v)
            }
            _ => None,
        };
        // An interface or a reference is a value: each input's, into a
        // temporary, the one selected copied.
        if let Some(r @ (Ty::Itf(_) | Ty::Ref(_))) = &result {
            let mut vals = Vec::new();
            let mut ty = match r {
                Ty::Itf(i) => Some(DTy::itf(i)),
                _ => None,
            };
            for x in &ins {
                let (c, cty) = match r {
                    Ty::Itf(i) => (self.itf_value(x, i, scope)?, "iecf_itf_t"),
                    _ => {
                        if ty.is_none() {
                            ty = self.sel_ref_to(x, scope)?.map(|to| DTy {
                                kind: Kind::Ref(Box::new(to), false),
                                init: None,
                                range: None,
                            });
                        }
                        (self.ref_value(x, scope)?, "iecf_ref_t")
                    }
                };
                let v = self.fresh("v");
                self.str_temps.push(format!("{cty} {v} = {c};"));
                vals.push(v);
            }
            let Some(t) = ty else { return self.not_yet(e.span, format!("{} of NULL alone", sc.called)) };
            let cty = if matches!(r, Ty::Itf(_)) { "iecf_itf_t" } else { "iecf_ref_t" };
            let chosen = self.selected(&sc.name, selector.as_deref(), &vals);
            let s = self.fresh("v");
            self.str_temps.push(format!("{cty} {s} = {chosen};"));
            self.sel_bufs.insert(e.span, (s.clone(), t.clone()));
            return Ok(Some((Lv::C(s), t)));
        }
        let mut ptrs = Vec::new();
        let mut ty: Option<DTy> = None;
        for x in &ins {
            let Some((lv, xt)) = self.data_path(x, scope)? else {
                return self.not_yet(x.span, format!("this input of {}", sc.called));
            };
            // At an address or through a reference no C pointer of its
            // type may point (docs/c-output.md §4): a copy of it.
            let lv = match lv {
                Lv::C(c) => c,
                other => {
                    let tmp = self.fresh("a");
                    self.str_temps.push(format!("{};", self.declare(&xt, &tmp)));
                    let copy = self.copy_data(&Lv::C(tmp.clone()), &other, &xt, x.span)?;
                    self.str_temps.push(copy);
                    tmp
                }
            };
            let p = self.fresh("p");
            self.str_temps.push(format!("{} = &({lv});", self.declare(&xt, &format!("(*{p})"))));
            ptrs.push(p);
            ty.get_or_insert(xt);
        }
        let Some(t) = ty else { return Ok(None) };
        let chosen = self.selected(&sc.name, selector.as_deref(), &ptrs);
        let s = self.fresh("p");
        self.str_temps.push(format!("{} = {chosen};", self.declare(&t, &format!("(*{s})"))));
        let mut lv = format!("(*{s})");
        if let Some(big) = big
            && self.endian_has(&t, 0)
        {
            // An ARRAY[*] has the size the run gives it: converted where
            // it is stored, into an ARRAY[*] (stmt.rs `assign_data`).
            if let Kind::Flex(..) = t.kind {
                let f = &sc.called;
                self.diags.push(iecf_diagnostics::Diagnostic::new(
                    iecf_diagnostics::Code::NotYetSupported,
                    e.span,
                    format!(
                        "{f} of an ARRAY[*] is compiled stored whole into an ARRAY[*] (`b := {f}(a)`), not as a \
                         value given on: that needs a copy whose size only the run knows, and iecf has no storage \
                         of a size the run decides"
                    ),
                ));
                return Err(crate::Skip);
            }
            // A copy, its bytes the input's: an instance in it is copied
            // as it is, as a value holding one always is (copy_data). A
            // `*` part's value is at an address, which the copy shares:
            // each into a buffer of its own, the copy's address pointed
            // at it, and converted there.
            let c = self.fresh("e");
            self.str_temps.push(format!("{};", self.declare(&t, &c)));
            self.str_temps.push(format!("iecf_bytes(&({c}), &{lv}, sizeof ({c}));"));
            for (p, pt) in self.star_parts(&t) {
                let b = self.fresh("s");
                self.str_temps.push(format!("{};", self.declare(&pt, &b)));
                let copy = self.copy_data(&Lv::C(b.clone()), &Lv::Ref(format!("({c}).{p}")), &pt, e.span)?;
                self.str_temps.push(copy);
                self.str_temps.push(format!("({c}).{p} = iecf_ref_c(&({b}));"));
                let swaps = self.endian_in(&Lv::C(b), &pt, big, e.span)?;
                self.str_temps.push(swaps);
            }
            let swaps = self.endian_in(&Lv::C(c.clone()), &t, big, e.span)?;
            self.str_temps.push(swaps);
            lv = c;
        }
        self.sel_bufs.insert(e.span, (lv.clone(), t.clone()));
        Ok(Some((Lv::C(lv), t)))
    }

    /// SEL, MUX or MOVE whose inputs are all NULL: NULL, its selector
    /// computed all the same, as any function's inputs are (MUX's K
    /// outside 0..n-1 faults). `false` for anything else.
    pub(crate) fn null_selection(&mut self, e: &Expr, scope: &Scope) -> R<bool> {
        let e = strip_paren(e);
        let ExprKind::Call { args, .. } = &e.kind else { return Ok(false) };
        let Some(sc) = self.types.std_call(e.span).cloned() else { return Ok(false) };
        let name = as_move(&sc.name);
        if !matches!(name, "SEL" | "MUX" | "MOVE") || !matches!(self.types.expr(e.span), Some(Ty::Null)) {
            return Ok(false);
        }
        let Some(sel) = sc.inputs.first().and_then(|(_, s)| sc.input(args, *s)) else { return Ok(true) };
        if name == "MOVE" {
            return Ok(true);
        }
        if !self.pre_ok {
            return self.not_yet(e.span, format!("{} of NULL alone here", sc.called));
        }
        if name == "SEL" {
            let g = self.value_as(sel, Elem::Bool, scope)?;
            self.str_temps.push(format!("(void)({g});"));
        } else {
            let k = self.value_as(sel, Elem::Lint, scope)?;
            let n = sc.inputs.len() - 1;
            let v = self.fresh("k");
            self.str_temps.push(format!("int64_t {v} = {k};"));
            self.str_temps.push(format!("if ({v} < 0 || {v} >= {n}) iecf_fail(&ctx->fault, IECF_FAULT_MUX);"));
            self.may_fault = true;
        }
        Ok(true)
    }

    /// Which of `xs`, C values of one type, SEL, MUX or MOVE gives, by
    /// its selector: MUX's K outside 0..n-1 faults and gives the first.
    fn selected(&mut self, name: &str, selector: Option<&str>, xs: &[String]) -> String {
        match (name, selector) {
            ("SEL", Some(g)) if xs.len() == 2 => format!("{g} ? {} : {}", xs[1], xs[0]),
            ("MUX", Some(k)) => {
                self.may_fault = true;
                let mut c = format!("(iecf_fail(&ctx->fault, IECF_FAULT_MUX), {})", xs[0]);
                for (i, p) in xs.iter().enumerate().rev() {
                    c = format!("{k} == {i} ? {p} : ({c})");
                }
                c
            }
            _ => xs[0].clone(),
        }
    }

    /// What a reference given to SEL, MUX or MOVE references: a
    /// variable's, or REF()'s.
    fn sel_ref_to(&mut self, x: &Expr, scope: &Scope) -> R<Option<crate::derived::RefTo>> {
        use crate::derived::RefTo;
        let x = strip_paren(x);
        if let ExprKind::Call { callee, args } = &x.kind
            && crate::refs::is_ref_call(callee)
        {
            let [Arg::Positional(y)] = args.as_slice() else { return Ok(None) };
            return Ok(match self.fb_place(y, scope)? {
                Some(Place::Block(_, k)) => Some(RefTo::Block(k)),
                Some(Place::Fb(_, fb)) => Some(RefTo::Std(fb)),
                _ => match self.data_path(y, scope)? {
                    Some((_, t)) => Some(RefTo::Data(t)),
                    // An elementary variable, element or field.
                    None => Some(RefTo::Data(DTy { kind: Kind::Elem(self.elem_of(y)?), init: None, range: None })),
                },
            });
        }
        if matches!(&x.kind, ExprKind::Name(id) if id.is("NULL")) {
            return Ok(None);
        }
        Ok(self.ref_of(x, scope)?.map(|(_, to)| to))
    }

    /// The offset of index `i` in `lo..hi`: a constant, or checked.
    pub(crate) fn index(&mut self, i: &Expr, lo: i64, hi: i64, scope: &Scope) -> R<String> {
        if let Some(v) = const_int(i) {
            if v < lo as i128 || v > hi as i128 {
                return self.not_yet(i.span, format!("the index {v}, outside {lo}..{hi}"));
            }
            return Ok(format!("{}u", v - lo as i128));
        }
        // A bit string, under bit-string-arithmetic: its unsigned integer.
        let t = self.elem_of(i)?;
        let t = t.unsigned_of().unwrap_or(t);
        if !t.is_int() {
            return self.not_yet(i.span, format!("an index of type {}", t.name()));
        }
        if let Some(offset) = self.proven_index(i, lo, hi, scope)? {
            return Ok(offset);
        }
        let v = self.value(i, scope)?;
        self.may_fault = true;
        Ok(if t.is_signed_int() {
            format!("iecf_index({FAULT}, (int64_t)({v}), INT64_C({lo}), INT64_C({hi}))")
        } else {
            format!("iecf_index_u({FAULT}, (uint64_t)({v}), INT64_C({lo}), INT64_C({hi}))")
        })
    }

    /// `e` as a C expression of type `want`, by an implicit conversion
    /// (Ed.3 Figure 11, which only widens) where its own type differs.
    pub(crate) fn value_as(&mut self, e: &Expr, want: Elem, scope: &Scope) -> R<String> {
        if let ExprKind::Binary(BinaryOp::Power, a, b) = &e.kind {
            // A literal base types `2.0 ** n` as a literal; `n` need not be.
            if want.is_real() && matches!(self.ty_of(e)?, Ty::RealLit) {
                return self.power(e.span, want, a, b, scope);
            }
        }
        match self.ty_of(e)? {
            // Literals and the operators between them: worked out here.
            Ty::IntLit(_) if const_int(e).is_some() => {
                let v = const_int(e).unwrap_or_default();
                if want.is_real() {
                    return Ok(real_text(&v.to_string(), want));
                }
                // implicit-narrowing: one outside `want` its low bits, as
                // the checker warned.
                let v = match want.wrapped(v) {
                    Some(w) if self.types.has(iecf_sema::Extension::ImplicitNarrowing) && lit(v, want).is_none() => w,
                    _ => v,
                };
                match lit(v, want) {
                    Some(c) => Ok(c),
                    None => {
                        self.diags.push(Diagnostic::new(
                            Code::LiteralRange,
                            e.span,
                            format!("{v} is outside {}", want.name()),
                        ));
                        Err(crate::Skip)
                    }
                }
            }
            Ty::RealLit if want.is_real() && real_plain(e) => self.real_const(e, want),
            // Anything else of literals alone - a function of them, a
            // quotient of reals - is computed as the program runs, in
            // the type wanted of it; one of integers for a real, as the
            // integer it is, in LINT.
            Ty::IntLit(_) if want.is_real() => {
                let code = self.literal_in(e, Elem::Lint, scope)?;
                self.widen(e.span, code, Elem::Lint, want)
            }
            Ty::IntLit(_) | Ty::RealLit => self.literal_in(e, want, scope),
            Ty::Elem(own) => {
                let code = self.value(e, scope)?;
                self.widen(e.span, code, own, want)
            }
            // A pointer as a number naming its place (pointers, W0017).
            Ty::Pointer(_) if matches!(want, Elem::Ulint | Elem::Lword) => {
                let p = self.ptr_value(e, scope)?;
                Ok(format!("(({})iecf_ptr_number({p}))", c_type(want)))
            }
            Ty::Ref(_) if matches!(want, Elem::Ulint | Elem::Lword) => {
                let r = self.ref_value(e, scope)?;
                Ok(format!("(({})iecf_ref_number({r}))", c_type(want)))
            }
            t => self.not_yet(e.span, format!("a value of type {t}")),
        }
    }

    /// `e`, of literals alone and so of no type of its own, computed in
    /// the type `t`: [`Self::elem_of`] answers `t` for it meanwhile.
    fn literal_in(&mut self, e: &Expr, t: Elem, scope: &Scope) -> R<String> {
        let e = strip_paren(e);
        let was = self.lit_as.replace((e.span, t));
        let code = self.value(e, scope);
        self.lit_as = was;
        code
    }

    /// `code`, a value of `own`, as `want`, which the checker found it
    /// converts to implicitly (Ed.3 Figure 11, which only widens).
    pub(crate) fn widen(&mut self, at: Span, code: String, own: Elem, want: Elem) -> R<String> {
        if own == want {
            Ok(code)
        } else if is_intlike(own) && is_intlike(want) && own != Elem::Bool && !holds(want, own) {
            // Narrower, or of another sign (the implicit-narrowing
            // extension): as the explicit conversion, low bits kept and a
            // number that does not fit flagged.
            self.convert(at, code, own, want)
        } else if (is_intlike(own) && is_intlike(want))
            || ((own.is_int() || own.unsigned_of().is_some()) && want.is_real())
            || (own == Elem::Real && want == Elem::Lreal)
        {
            // Figure 11's implicit conversions keep the value: a cast.
            Ok(format!("(({})({code}))", c_type(want)))
        } else if matches!(
            (own, want),
            (Elem::Time, Elem::Ltime)
                | (Elem::Dt, Elem::Ldt)
                | (Elem::Date, Elem::Ldate)
                | (Elem::Tod, Elem::Ltod)
                | (Elem::Lreal, Elem::Real)
        ) {
            // Figure 11's implicit widening of a duration or date: to
            // nanoseconds; and LREAL to REAL (implicit-narrowing), as
            // LREAL_TO_REAL.
            self.convert(at, code, own, want)
        } else {
            self.not_yet(at, format!("{} as {}", own.name(), want.name()))
        }
    }

    /// The elementary type `e` has, an untyped integer constant counted as
    /// LINT (or ULINT past LINT's range).
    pub(crate) fn elem_of(&mut self, e: &Expr) -> R<Elem> {
        match self.ty_of(e)? {
            Ty::Elem(t) if held(t) => Ok(t),
            Ty::IntLit(_) | Ty::RealLit if self.lit_as.is_some_and(|(s, _)| s == e.span) => {
                Ok(self.lit_as.map_or(Elem::Lreal, |(_, t)| t))
            }
            Ty::RealLit => Ok(Elem::Lreal),
            Ty::IntLit(_) => Ok(match const_int(e) {
                Some(v) if v > i64::MAX as i128 => Elem::Ulint,
                _ => Elem::Lint,
            }),
            t => self.not_yet(e.span, format!("a value of type {t}")),
        }
    }

    /// Whether `e` is a part of something no variable of `scope` is: of
    /// a CONSTANT named in an initial value.
    fn outside_scope(&self, e: &Expr, scope: &Scope) -> bool {
        match &e.kind {
            ExprKind::Name(id) => {
                !scope.vars.contains_key(&id.text.to_ascii_uppercase()) && self.const_decl(&id.text, id.span).is_some()
            }
            ExprKind::Paren(b) | ExprKind::Member(b, _) | ExprKind::Index(b, _) => self.outside_scope(b, scope),
            _ => false,
        }
    }

    /// `e` as a C expression of its own type.
    pub(crate) fn value(&mut self, e: &Expr, scope: &Scope) -> R<String> {
        if !self.seq || matches!(e.kind, ExprKind::Literal(_) | ExprKind::EnumValue { .. } | ExprKind::Paren(_)) {
            return self.value_node(e, scope);
        }
        // Sequenced (`seq`): this operand on a line of its own, after
        // those left of it, checked if it can fault, so nothing right of
        // it runs after a fault.
        let saved = std::mem::replace(&mut self.may_fault, false);
        let code = self.value_node(e, scope)?;
        let faults = std::mem::replace(&mut self.may_fault, saved);
        let t = match (self.ty_of(e)?, self.lit_as) {
            (Ty::Elem(t), _) if held(t) => t,
            (Ty::IntLit(_) | Ty::RealLit, Some((s, t))) if s == e.span => t,
            _ => {
                self.may_fault |= faults;
                return Ok(code);
            }
        };
        let v = self.fresh("s");
        self.str_temps.push(format!("{} {v} = {code};", c_type(t)));
        if faults {
            self.str_temps.push(crate::enable::STOP.to_string());
        }
        Ok(v)
    }

    /// Whether `e` calls a FUNCTION with effects (`seq`), or takes a
    /// FUNCTION's output.
    pub(crate) fn calls_effects(&mut self, e: &Expr, scope: &Scope) -> R<bool> {
        Ok(match &e.kind {
            ExprKind::Call { callee, args } => {
                // A method may write its instance: always with effects.
                let mut any = self.types.method_call(e.span).is_some();
                if let ExprKind::Name(id) = &callee.kind {
                    let key = id.text.to_ascii_uppercase();
                    // `__QUERYINTERFACE(a, b)` writes b (query-interface).
                    any |= key == "__QUERYINTERFACE" || key == "__QUERYPOINTER";
                    // A variable of the name that cannot be called leaves the
                    // call to the function (shadowing, as the checker has it).
                    let callable =
                        matches!(scope.vars.get(&key), Some(Place::Fb(..) | Place::Block(..) | Place::Itf(..)));
                    if !callable
                        && self.types.std_call(e.span).is_none()
                        && self.pous.get(&key).is_some_and(|p| p.kind == PouKind::Function)
                    {
                        // An output taken; ENO is not one (enable.rs).
                        let outs = args.iter().filter(|a| !matches!(a, Arg::Positional(_))).count();
                        any = self.fn_effects(&key)?
                            || args.iter().any(|a| matches!(a, Arg::Output { name, .. } if !name.is("ENO")))
                            || (outs == 0 && args.len() > self.fn_sig(&key, id.span)?.inputs.len());
                    }
                }
                for a in args {
                    let (Arg::Positional(x) | Arg::Input(_, x) | Arg::Output { target: x, .. }) = a;
                    any |= self.calls_effects(x, scope)?;
                }
                any
            }
            ExprKind::Member(b, _) | ExprKind::BitAccess(b, _) | ExprKind::Deref(b) | ExprKind::Paren(b) => {
                self.calls_effects(b, scope)?
            }
            ExprKind::Unary(_, b) => self.calls_effects(b, scope)?,
            ExprKind::Index(b, idx) => {
                let mut any = self.calls_effects(b, scope)?;
                for i in idx {
                    any |= self.calls_effects(i, scope)?;
                }
                any
            }
            ExprKind::Binary(_, a, b) => self.calls_effects(a, scope)? | self.calls_effects(b, scope)?,
            _ => false,
        })
    }

    /// Whether the FUNCTION `key` has effects beyond its result: an
    /// in-out, a VAR_EXTERNAL not CONSTANT, or a call of a FUNCTION that
    /// has (IEC has no recursion).
    pub(crate) fn fn_effects(&mut self, key: &str) -> R<bool> {
        if let Some(e) = self.effects.get(key) {
            return Ok(*e);
        }
        self.effects.insert(key.to_string(), false);
        let Some(pou) = self.pous.get(key).copied() else { return Ok(false) };
        // A method may write its instance's variables (Ed.3 6.6.5.4.3 rule 11).
        if pou.kind == PouKind::Method {
            self.effects.insert(key.to_string(), true);
            return Ok(true);
        }
        // An interface input reaches an instance whose methods it may call.
        let itf = |d: &VarDecl| matches!(self.types.decl(d.span), Some(Ty::Itf(_)));
        let mut own = pou.var_blocks.iter().any(|b| {
            b.kind == VarKind::InOut
                || (b.kind == VarKind::External && !b.constant)
                || (b.kind == VarKind::Input && b.decls.iter().any(itf))
        }) || self.types.implicit_externals(key).iter().any(|(_, constant)| !constant);
        if !own {
            let locals: Vec<String> = pou
                .var_blocks
                .iter()
                .flat_map(|b| b.decls.iter().flat_map(|d| &d.names))
                .map(|n| n.text.to_ascii_uppercase())
                .collect();
            let mut calls = Vec::new();
            for s in &pou.body {
                stmt_calls(s, &mut calls);
            }
            for c in calls {
                if !locals.contains(&c) && self.pous.get(&c).is_some_and(|p| p.kind == PouKind::Function) {
                    own |= self.fn_effects(&c)?;
                }
            }
        }
        self.effects.insert(key.to_string(), own);
        Ok(own)
    }

    fn value_node(&mut self, e: &Expr, scope: &Scope) -> R<String> {
        if let Some(crate::enable::Sub::Val(c)) = self.subst.get(&e.span) {
            return Ok(c.clone());
        }
        if matches!(self.ty_of(e)?, Ty::IntLit(_) | Ty::RealLit) && self.lit_as.is_none_or(|(s, _)| s != e.span) {
            let t = self.elem_of(e)?;
            return self.value_as(e, t, scope);
        }
        // A place's value: its path found once. Finding it writes its
        // indices' lines in a sequenced statement, so a second search
        // would leave the first one's unused (found in OSCAT BASIC's
        // HOLIDAY: `F(HOLIDAYS[i].DAY)` of an in-out, F writing a global).
        // The arms before the path's in the match below come first here.
        let path = match &e.kind {
            ExprKind::Literal(_) => None,
            ExprKind::Index(base, _) if self.is_string(base)? => None,
            ExprKind::Member(..) | ExprKind::Index(..) if self.outside_scope(e, scope) => None,
            ExprKind::Member(..) | ExprKind::Index(..) | ExprKind::Deref(_) | ExprKind::BitAccess(..) => {
                self.data_path(e, scope)?
            }
            _ => None,
        };
        match &e.kind {
            ExprKind::Literal(l) if l.kind == LiteralKind::Time => {
                let t = self.elem_of(e)?;
                if let Some(r) =
                    iecf_sema::datetime::literal_with(&l.text, self.types.has(iecf_sema::Extension::DtLiterals))
                {
                    // The checker refused one it cannot hold (E0020).
                    return match r.ok().and_then(|(_, v)| lit(v.into(), t)) {
                        Some(c) => Ok(c),
                        None => Err(crate::Skip),
                    };
                }
                // As a DT's fraction of a second is (E0020): a TIME
                // counts whole milliseconds (docs/dependencies.md).
                let ns = expr_duration(l);
                if t == Elem::Time && ns.is_some_and(|ns| ns % 1_000_000 != 0) {
                    let m = format!(
                        "{} is not a whole number of milliseconds, which a TIME counts: use LTIME (LT#)",
                        l.text
                    );
                    return self.literal_range(e.span, m);
                }
                let v = ns.map(|ns| if t == Elem::Time { ns / 1_000_000 } else { ns });
                match v.and_then(|v| lit(v, t)) {
                    Some(c) => Ok(c),
                    None => {
                        let m = format!("{} is beyond what {}", l.text, duration_range(t));
                        self.literal_range(e.span, m)
                    }
                }
            }
            ExprKind::Literal(l) if l.kind == LiteralKind::Real => {
                let t = self.elem_of(e)?;
                let text = real_text(&l.text, t);
                Ok(if l.negative { format!("(-{text})") } else { text })
            }
            // `CHAR#'a'`, or 'a' where a CHAR is wanted: its byte; `WCHAR#"a"`,
            // or "a" where a WCHAR is wanted: its UTF-16 unit.
            ExprKind::Literal(l)
                if matches!(l.kind, LiteralKind::String | LiteralKind::WString)
                    && matches!(self.elem_of(e)?, Elem::Char | Elem::Wchar) =>
            {
                let t = self.elem_of(e)?;
                match crate::strings::literal_units(&l.text, t == Elem::Wchar).as_deref() {
                    Ok([b]) => Ok(format!("(({})UINT64_C({b}))", c_type(t))),
                    _ => self.not_yet(e.span, "this character literal"),
                }
            }
            ExprKind::Literal(l) => {
                let t = self.elem_of(e)?;
                match literal_int(l).and_then(|v| lit(v, t)) {
                    Some(c) => Ok(c),
                    None => self.not_yet(e.span, "this literal"),
                }
            }
            // `s[i]`, one character of a STRING (strings.rs).
            ExprKind::Index(base, idx) if self.is_string(base)? => self.string_char(base, &idx[0], scope),
            // A part of a constant, where no variable is in scope: in an
            // initial value (consts.rs).
            ExprKind::Member(..) | ExprKind::Index(..) if self.outside_scope(e, scope) => {
                match self.const_part_value(e, scope)? {
                    Some(v) => Ok(v),
                    None => self.not_yet(e.span, "this part of a constant"),
                }
            }
            ExprKind::Member(..) | ExprKind::Index(..) | ExprKind::Deref(_) | ExprKind::BitAccess(..)
                if path.is_some() =>
            {
                match path {
                    Some((lv, t)) if t.scalar().is_some() => Ok(lv.load(t.scalar().unwrap_or(Elem::Dint))),
                    _ => self.not_yet(e.span, "a whole array or structure here"),
                }
            }
            // A step's X and T, an action's Q (sfc.rs).
            ExprKind::Member(base, m)
                if matches!(&base.kind, ExprKind::Name(id)
                    if scope.vars.contains_key(&format!("{}.{}", id.text.to_ascii_uppercase(), m.text.to_ascii_uppercase()))) =>
            {
                let ExprKind::Name(id) = &base.kind else { return self.not_yet(e.span, "this member") };
                let k = format!("{}.{}", id.text.to_ascii_uppercase(), m.text.to_ascii_uppercase());
                Ok(scope.vars[&k].load())
            }
            ExprKind::Member(base, m) => {
                let fb = self.fb_place(base, scope)?.and_then(|p| self.iface(&p));
                let Some(fb) = fb else { return self.not_yet(e.span, "this member") };
                match fb.param(&m.text) {
                    Some((_, field, _, Dir::Input | Dir::Output)) => Ok(format!("{}.{field}", fb.lv)),
                    _ => self.not_yet(m.span, format!("{}.{}", fb.label, m.text)),
                }
            }
            ExprKind::Paren(x) => self.value(x, scope),
            ExprKind::Name(id) => match scope.vars.get(&id.text.to_ascii_uppercase()) {
                Some(Place::Data(_, t)) if t.scalar().is_none() => {
                    self.not_yet(id.span, "a whole array or structure here")
                }
                Some(p) => Ok(p.load()),
                None => match self.enum_const(e)? {
                    Some(v) => Ok(v),
                    // A CONSTANT, where no variable is in scope: in an
                    // initial value (consts.rs).
                    None => match self.const_value(&id.text, id.span)? {
                        Some(v) => Ok(v),
                        None => self.not_yet(id.span, format!("'{}' here", id.text)),
                    },
                },
            },
            ExprKind::EnumValue { value, .. } => match self.enum_const(e)? {
                Some(v) => Ok(v),
                None => self.not_yet(value.span, format!("the value {}", value.text)),
            },
            ExprKind::DirectAddress(a) => {
                let t = self.elem_of(e)?;
                let p: Place = self.located(a, t)?;
                Ok(p.load())
            }
            ExprKind::Unary(op, x) => {
                let t = self.elem_of(e)?;
                let v = self.value_as(x, t, scope)?;
                let ct = c_type(t);
                Ok(match op {
                    UnaryOp::Plus => v,
                    UnaryOp::Neg if t.is_real() => format!("(({ct})(-({v})))"),
                    UnaryOp::Neg if t.is_signed_int() => {
                        self.may_flag = true;
                        format!("iecf_neg_{}({FLAG}, {v})", t.name())
                    }
                    // A duration, as the integer it is held in.
                    UnaryOp::Neg if t.is_duration() => {
                        self.may_flag = true;
                        let held = if t == Elem::Time { Elem::Dint } else { Elem::Lint };
                        format!("(({ct})iecf_neg_{}({FLAG}, (({})({v}))))", held.name(), c_type(held))
                    }
                    UnaryOp::Neg => return self.not_yet(e.span, format!("negation of {}", t.name())),
                    UnaryOp::Not if t == Elem::Bool => format!("(({ct})!({v}))"),
                    UnaryOp::Not => format!("(({ct})~({v}))"),
                })
            }
            ExprKind::Binary(op, a, b) => self.binary(e, *op, a, b, scope),
            ExprKind::Call { callee, args } => self.call(e, callee, args, scope),
            _ => self.not_yet(e.span, "this expression"),
        }
    }

    fn binary(&mut self, e: &Expr, op: BinaryOp, a: &Expr, b: &Expr, scope: &Scope) -> R<String> {
        if matches!(op, BinaryOp::AndThen | BinaryOp::OrElse) {
            return self.short_circuit(op == BinaryOp::AndThen, a, b, scope);
        }
        // Pointers (ptrs.rs): before references, as `p = NULL` is one.
        if let Some(c) = self.ptr_binary(op, a, b, scope)? {
            return Ok(c);
        }
        use BinaryOp::*;
        // Interfaces: the same instance, or both NULL (Ed.3 6.6.6.5.1).
        let is_itf = |x: &Expr| matches!(self.types.expr(x.span), Some(Ty::Itf(_)));
        if matches!(op, Eq | Ne) && (is_itf(a) || is_itf(b)) {
            let (x, y) = (self.itf_side(a, b, scope)?, self.itf_side(b, a, scope)?);
            return Ok(if op == Eq {
                format!("iecf_itf_eq({x}, {y})")
            } else {
                format!("((IEC_BOOL)!iecf_itf_eq({x}, {y}))")
            });
        }
        let is_ref = |x: &Expr| matches!(self.types.expr(x.span), Some(Ty::Ref(_) | Ty::Null));
        if matches!(op, Eq | Ne) && (is_ref(a) || is_ref(b)) {
            return self.ref_compare(op == Eq, a, b, scope);
        }
        if matches!(op, Eq | Ne | Lt | Le | Gt | Ge) {
            return self.compare(e.span, op, &[a, b], scope);
        }
        if matches!(op, Add | Sub)
            && (crate::dates::is_date(self.elem_of(a)?) || crate::dates::is_date(self.elem_of(b)?))
        {
            return self.date_arith(e.span, op, a, b, scope);
        }
        let t = self.elem_of(e)?;
        if t.is_duration() && matches!(op, Mul | Div) {
            return self.duration_scale(e.span, op, t, a, b, scope);
        }
        if op == Power {
            return self.power(e.span, t, a, b, scope);
        }
        if matches!(op, Add | Sub | Mul | Div)
            && let Some(c) = self.real_chain(e, t, scope)?
        {
            return Ok(c);
        }
        // Proven in range: C's own operator, neither test nor flag (ranges.rs).
        if t.is_int() && matches!(op, Add | Sub | Mul | Div | Mod) && self.int_range(e, t, scope)?.is_some() {
            // A division of operands proven not negative, unsigned: the
            // same quotient, and a cheaper one by a constant, whatever the
            // C compiler infers of their signs.
            let unsigned = matches!(op, Div | Mod)
                && t.is_signed_int()
                && self.int_range(a, t, scope)?.is_some_and(|(lo, _)| lo >= 0)
                && self.int_range(b, t, scope)?.is_some_and(|(lo, _)| lo > 0);
            let (x, y) = (self.value_as(a, t, scope)?, self.value_as(b, t, scope)?);
            let sym = match op {
                Add => "+",
                Sub => "-",
                Mul => "*",
                Div => "/",
                _ => "%",
            };
            if unsigned {
                let u = if t == Elem::Lint { "uint64_t" } else { "uint32_t" };
                return Ok(format!("(({})(({u})({x}) {sym} ({u})({y})))", c_type(t)));
            }
            return Ok(format!("(({})(({x}) {sym} ({y})))", c_type(t)));
        }
        let (x, y) = (self.value_as(a, t, scope)?, self.value_as(b, t, scope)?);
        self.arith(e.span, op, t, x, y)
    }

    /// `a op b op c ...` for a comparison: Table 33's extensible GT, GE,
    /// EQ, LE, LT hold when each neighbouring pair does.
    fn compare(&mut self, at: Span, op: BinaryOp, xs: &[&Expr], scope: &Scope) -> R<String> {
        use BinaryOp::*;
        let mut common: Option<Ty> = None;
        // A bit string beside a number (bit-string-arithmetic): its
        // unsigned integer, as the checker compared it.
        let bits = self.types.has(iecf_sema::Extension::BitStringArithmetic);
        let unsigned = |t: Ty| match t.elem().and_then(Elem::unsigned_of) {
            Some(u) if bits => Ty::Elem(u),
            _ => t,
        };
        let sym = match op {
            Eq => "==",
            Ne => "!=",
            Lt => "<",
            Le => "<=",
            Gt => ">",
            _ => ">=",
        };
        // implicit-narrowing: a ULINT (or LWORD counted as one) and a
        // signed integer, which no type holds both of, by their values.
        if let [a, b] = xs
            && self.types.has(iecf_sema::Extension::ImplicitNarrowing)
        {
            let int = |t: Ty| match t.elem() {
                Some(e) if bits => e.unsigned_of().unwrap_or(e),
                Some(e) => e,
                None => Elem::Bool,
            };
            let (ta, tb) = (int(self.ty_of(a)?), int(self.ty_of(b)?));
            let mixed = |u: Elem, s: Elem| u == Elem::Ulint && s.is_signed_int();
            if mixed(ta, tb) || mixed(tb, ta) {
                let (x, y) = (self.value(a, scope)?, self.value(b, scope)?);
                return Ok(if ta == Elem::Ulint {
                    format!("((IEC_BOOL)(iecf_cmp_ulint_lint((uint64_t)({x}), (int64_t)({y})) {sym} 0))")
                } else {
                    format!("((IEC_BOOL)(0 {sym} iecf_cmp_ulint_lint((uint64_t)({y}), (int64_t)({x}))))")
                });
            }
        }
        for x in xs {
            let t = self.ty_of(x)?;
            common = match common {
                None => Some(t),
                Some(c) => unify(&c, &t).or_else(|| unify(&unsigned(c), &unsigned(t))),
            };
            if common.is_none() {
                return self.not_yet(at, "this comparison");
            }
        }
        if xs.len() == 2 && matches!(common, Some(Ty::Str { .. })) {
            return self.string_compare(sym, xs[0], xs[1], scope);
        }
        // Strings, or the elementary type they are compared in.
        let elem = match common {
            Some(Ty::Str { .. }) => None,
            Some(Ty::Elem(t)) if held(t) => Some(t),
            Some(Ty::IntLit(_)) => Some(self.elem_of(xs[0])?),
            Some(Ty::RealLit) => Some(Elem::Lreal),
            Some(t) => return self.not_yet(at, format!("comparing {t}")),
            None => return self.not_yet(at, "this comparison"),
        };
        // literal-widening: a literal the common type does not hold
        // compares in one that does, as the checker took it.
        let mut elem = elem;
        if let Some(t) = elem.as_mut()
            && self.types.has(iecf_sema::Extension::LiteralWidening)
        {
            for x in xs {
                if let (Ty::IntLit(_), Some(v)) = (self.ty_of(x)?, const_int(x))
                    && let Some(w) = t.widened_for(v)
                {
                    // Of two, the other's every value is on one side of
                    // the literal: the answer is known, the other still
                    // computed (C would call the test always true,
                    // -Wtype-limits).
                    if let [a, b] = xs
                        && let Some((lo, _)) = t.int_range()
                    {
                        let (other, lit_first) = if std::ptr::eq(*a, *x) { (*b, true) } else { (*a, false) };
                        // Whether other < v (else other > v).
                        let below = v > lo;
                        let less = below != lit_first;
                        let r = match op {
                            Eq => false,
                            Ne => true,
                            Lt | Le => less,
                            _ => !less,
                        };
                        let c = self.value(other, scope)?;
                        return Ok(format!("((void)({c}), (IEC_BOOL){})", u8::from(r)));
                    }
                    *t = w;
                }
            }
        }
        if xs.len() == 2 {
            let common = elem.unwrap_or(Elem::Dint);
            let (x, y) = (self.value_as(xs[0], common, scope)?, self.value_as(xs[1], common, scope)?);
            return Ok(format!("((IEC_BOOL)(({x}) {sym} ({y})))"));
        }
        // More than two (Ed.3 Table 33, GT GE EQ LE LT extensible): each
        // neighbouring pair, every input computed once. A middle one is
        // in two pairs, so where one calls a function all of them are
        // computed first, in order (Ed.3 7.3.2), into temporaries.
        let hoist = xs[1..xs.len() - 1].iter().any(|x| has_call(x));
        if hoist && !self.pre_ok {
            return self.not_yet(at, "a comparison of more than two values that calls a function, here");
        }
        let wide = elem.is_none() && {
            let mut w = false;
            for x in xs {
                w |= self.is_wide(x)?;
            }
            w
        };
        let mut codes = Vec::new();
        for x in xs {
            let (c, ty) = match elem {
                Some(t) => (self.value_as(x, t, scope)?, c_type(t)),
                None => (self.string(x, scope)?.0, format!("const {} *", crate::strings::unit(wide))),
            };
            codes.push(if hoist {
                let v = self.fresh("c");
                self.str_temps.push(format!("{ty} {v} = {c};"));
                v
            } else {
                c
            });
        }
        let w = crate::strings::infix(wide);
        let pairs: Vec<String> = codes
            .windows(2)
            .map(|p| match elem {
                Some(_) => format!("((IEC_BOOL)(({}) {sym} ({})))", p[0], p[1]),
                None => format!("((IEC_BOOL)(iecf_{w}scmp({}, {}) {sym} 0))", p[0], p[1]),
            })
            .collect();
        // `&`, not `&&`: every input is computed (as any function's).
        Ok(format!("((IEC_BOOL)({}))", pairs.join(" & ")))
    }

    /// `a ** b` and EXPT: a REAL or LREAL `t` raised to any number, by
    /// C's `pow`; an infinite or NaN result is flagged like any real's.
    fn power(&mut self, at: Span, t: Elem, a: &Expr, b: &Expr, scope: &Scope) -> R<String> {
        if !t.is_real() {
            return self.not_yet(at, format!("** on {}", t.name()));
        }
        let x = self.value_as(a, t, scope)?;
        let y = match self.ty_of(b)? {
            Ty::IntLit(_) | Ty::RealLit => self.value_as(b, Elem::Lreal, scope)?,
            Ty::Elem(bt) if bt.is_real() || bt.is_int() => self.value(b, scope)?,
            other => return self.not_yet(b.span, format!("an exponent of {other}")),
        };
        self.math.insert(("IECF_EXPT".to_string(), "pow"));
        self.may_flag = true;
        Ok(if t == Elem::Real {
            self.math.insert(("IECF_EXPTF".to_string(), "powf"));
            format!("IECF_REAL_FN2({FLAG}, IECF_EXPT, IECF_EXPTF, {x}, {y})")
        } else {
            format!("iecf_lreal_of({FLAG}, IECF_EXPT({x}, (double)({y})))")
        })
    }

    /// `x op y`, both already C of type `t`.
    fn arith(&mut self, at: Span, op: BinaryOp, t: Elem, x: String, y: String) -> R<String> {
        use BinaryOp::*;
        if t.is_duration() && !matches!(op, Add | Sub) {
            return self.not_yet(at, format!("{} * and / on a duration", t.name()));
        }
        let ct = c_type(t);
        if t.is_real() {
            let n = t.name();
            self.may_flag = true;
            return Ok(match op {
                Add => format!("iecf_add_{n}({FLAG}, {x}, {y})"),
                Sub => format!("iecf_sub_{n}({FLAG}, {x}, {y})"),
                Mul => format!("iecf_mul_{n}({FLAG}, {x}, {y})"),
                Div => {
                    self.may_fault = true;
                    format!("iecf_div_{n}({FAULT}, {FLAG}, {x}, {y})")
                }
                _ => return self.not_yet(at, format!("this operator on {n}")),
            });
        }
        // A bit string's + - * / MOD (the bit-string-arithmetic extension):
        // the unsigned integer's of its width, which C holds alike.
        let t = match t.unsigned_of() {
            Some(u) if !matches!(op, And | Or | Xor) => u,
            _ => t,
        };
        let n = repr(t).unwrap_or(t).name();
        let t = repr(t).unwrap_or(t);
        Ok(match op {
            And | Or | Xor => {
                let sym = match op {
                    And => "&",
                    Or => "|",
                    _ => "^",
                };
                format!("(({ct})(({x}) {sym} ({y})))")
            }
            Add | Sub | Mul if t.is_int() => {
                self.may_flag = true;
                let f = match op {
                    Add => "add",
                    Sub => "sub",
                    _ => "mul",
                };
                format!("iecf_{f}_{n}({FLAG}, {x}, {y})")
            }
            Div if t.is_signed_int() => {
                self.may_fault = true;
                self.may_flag = true;
                format!("iecf_div_{n}({FAULT}, {FLAG}, {x}, {y})")
            }
            Div if t.is_int() => {
                self.may_fault = true;
                format!("iecf_div_{n}({FAULT}, {x}, {y})")
            }
            Mod if t.is_int() => format!("iecf_mod_{n}({x}, {y})"),
            _ => return self.not_yet(at, format!("this operator on {n}")),
        })
    }

    pub(crate) fn call(&mut self, e: &Expr, callee: &Expr, args: &[Arg], scope: &Scope) -> R<String> {
        // `__ISVALIDREF(io)` of the block's in-out in a method
        // (method-in-outs): bound by a call of the block.
        if matches!(&callee.kind, ExprKind::Name(id) if id.is("__ISVALIDREF"))
            && let [Arg::Positional(x)] = args
            && let Some(k) = self.types.inout_test(x.span)
        {
            // Its place is `(*p)`, p the pointer a call of the block set.
            let at = match scope.vars.get(k) {
                Some(Place::Field(a, _) | Place::Block(a, _) | Place::Fb(a, _) | Place::Data(Lv::C(a), _)) => Some(a),
                _ => None,
            };
            let Some(p) = at.and_then(|a| a.strip_prefix("(*")).and_then(|a| a.strip_suffix(')')) else {
                return self.not_yet(x.span, "__ISVALIDREF of this in-out");
            };
            return Ok(format!("((IEC_BOOL)({p} != NULL))"));
        }
        // `__ISVALIDREF(r)` of a REFERENCE TO (reference.rs): bound.
        if matches!(&callee.kind, ExprKind::Name(id) if id.is("__ISVALIDREF"))
            && let [Arg::Positional(r)] = args
        {
            let v = self.ref_value(r, scope)?;
            return Ok(format!("((IEC_BOOL)!iecf_ref_is_null({v}))"));
        }
        // `__QUERYINTERFACE(a, b)` (query-interface): `b ?= a` in the
        // expression, and whether b then holds an instance.
        if matches!(&callee.kind, ExprKind::Name(id) if id.is("__QUERYINTERFACE"))
            && let [Arg::Positional(from), Arg::Positional(into)] = args
        {
            let Some(Ty::Itf(want)) = self.types.expr(into.span).cloned() else {
                return self.not_yet(into.span, "__QUERYINTERFACE into this");
            };
            let lv = match self.data_path(into, scope)? {
                Some((Lv::C(c), crate::derived::DTy { kind: crate::derived::Kind::Itf(_), .. })) => c,
                _ => return self.not_yet(into.span, "__QUERYINTERFACE into this"),
            };
            let v = self.itf_value(from, &want, scope)?;
            self.itfs_used.insert(want.clone());
            return Ok(format!("(({lv}) = {v}, (IEC_BOOL)(({lv}).self != NULL))"));
        }
        // `__QUERYPOINTER(a, p)` (query-pointer): `p ?= a`, p a POINTER TO
        // a block - a reference to an instance - and whether p then holds
        // one: the instance a refers to if it is of p's block's type or
        // one derived from it.
        if matches!(&callee.kind, ExprKind::Name(id) if id.is("__QUERYPOINTER"))
            && let [Arg::Positional(from), Arg::Positional(into)] = args
        {
            let t = match self.types.expr(into.span).cloned() {
                Some(Ty::Ref(to)) => match *to {
                    Ty::Fb(t) => t,
                    _ => return self.not_yet(into.span, "__QUERYPOINTER into this"),
                },
                _ => return self.not_yet(into.span, "__QUERYPOINTER into this"),
            };
            let lv = match self.data_path(into, scope)? {
                Some((Lv::C(c), crate::derived::DTy { kind: crate::derived::Kind::Ref(..), .. })) => c,
                _ => return self.not_yet(into.span, "__QUERYPOINTER into this"),
            };
            let v = match self.types.expr(from.span).cloned() {
                Some(Ty::Itf(i)) => {
                    let v = self.itf_value(from, &i, scope)?;
                    self.itfs_used.insert(i);
                    v
                }
                _ => "iecf_itf_null()".to_string(),
            };
            // No instance of a type without its own is in an interface.
            let r = if self.carries_type(&t) {
                format!("iecf_itf_ref({v}, &TY_{t})")
            } else {
                format!("((void)({v}), iecf_ref_null())")
            };
            return Ok(format!("(({lv}) = {r}, (IEC_BOOL)!iecf_ref_is_null({lv}))"));
        }
        // `__VARINFO(x)` (var-info): a structure, given whole only.
        if self.types.var_info(e.span).is_some() {
            return self.not_yet(e.span, "__VARINFO(x) but assigned to a __SYSTEM.VAR_INFO");
        }
        // `SIZEOF(x)` (the pointers extension, ptrs.rs).
        if matches!(&callee.kind, ExprKind::Name(id) if id.is("SIZEOF"))
            && let [Arg::Positional(x)] = args
        {
            return self.sizeof_value(e, x, scope);
        }
        // `TIME()` (the time-function extension): the running task's
        // clock, in milliseconds, wrapping in 32 bits.
        if matches!(&callee.kind, ExprKind::Name(id) if id.is("TIME")) && args.is_empty() {
            return Ok("iecf_time_now(ctx->now_ns)".to_string());
        }
        if let Some((r, _)) = self.gated(e, args, scope, false)? {
            return Ok(r);
        }
        let Some(sc) = self.types.std_call(e.span).cloned() else {
            return self.user_call(e, callee, args, scope);
        };
        if sc.outputs.iter().any(|(_, s)| s.is_some()) {
            if let Some(code) = self.date_split(e, &sc, args, scope)? {
                return Ok(code);
            }
            return self.not_yet(e.span, "outputs of a standard function");
        }
        if sc.name == "LOWER_BOUND" || sc.name == "UPPER_BOUND" {
            return self.array_bound(e, &sc, args, scope);
        }
        let input = |name: &str| sc.inputs.iter().find(|(n, _)| n == name).and_then(|(_, s)| sc.input(args, *s));
        let all: Vec<&Expr> = sc.inputs.iter().filter_map(|(_, s)| sc.input(args, *s)).collect();
        if let Some(code) = self.string_int(e, &sc.name, &all, scope)? {
            return Ok(code);
        }
        if let Some(code) = self.string_from(e, &sc.name, &all, scope)? {
            return Ok(code);
        }
        if let Some(code) = self.date_call(e.span, &sc.name, &all, scope)? {
            let from = if sc.name == "DAY_OF_WEEK" { Elem::Usint } else { self.elem_of(e)? };
            let to = self.elem_of(e)?;
            return self.convert(e.span, code, from, to);
        }
        let result = self.elem_of(e)?;
        let rn = result.name();
        match sc.name.as_str() {
            "ABS" => {
                let x = self.value_as(all[0], result, scope)?;
                if result.is_real() {
                    Ok(format!("iecf_abs_{rn}({x})"))
                } else if result.is_signed_int() {
                    self.may_flag = true;
                    Ok(format!("iecf_abs_{rn}({FLAG}, {x})"))
                } else {
                    Ok(x)
                }
            }
            "MIN" | "MAX" => {
                let f = sc.name.to_ascii_lowercase();
                let hn = repr(result).unwrap_or(result).name();
                let mut acc = self.value_as(all[0], result, scope)?;
                for x in &all[1..] {
                    let v = self.value_as(x, result, scope)?;
                    acc = format!("iecf_{f}_{hn}({acc}, {v})");
                }
                Ok(acc)
            }
            // Tables 29-31, 33: the operators as functions, ADD, MUL,
            // AND, OR, XOR extensible.
            "MUL_TIME" | "MUL_LTIME" | "DIV_TIME" | "DIV_LTIME" => {
                let op = if sc.name.starts_with("MUL") { BinaryOp::Mul } else { BinaryOp::Div };
                self.duration_scale(e.span, op, result, all[0], all[1], scope)
            }
            "MUL" | "DIV" if result.is_duration() && all.len() == 2 => {
                let op = if sc.name == "MUL" { BinaryOp::Mul } else { BinaryOp::Div };
                self.duration_scale(e.span, op, result, all[0], all[1], scope)
            }
            // Table 35's ADD_TIME and the others: + and - of durations.
            "ADD" | "MUL" | "AND" | "OR" | "XOR" | "SUB" | "DIV" | "MOD" | "ADD_TIME" | "ADD_LTIME" | "SUB_TIME"
            | "SUB_LTIME" => {
                let op = match sc.name.as_str() {
                    "ADD" | "ADD_TIME" | "ADD_LTIME" => BinaryOp::Add,
                    "SUB_TIME" | "SUB_LTIME" => BinaryOp::Sub,
                    "MUL" => BinaryOp::Mul,
                    "AND" => BinaryOp::And,
                    "OR" => BinaryOp::Or,
                    "XOR" => BinaryOp::Xor,
                    "SUB" => BinaryOp::Sub,
                    "DIV" => BinaryOp::Div,
                    _ => BinaryOp::Mod,
                };
                let Some((first, rest)) = all.split_first() else { return self.not_yet(e.span, "this call") };
                let mut acc = self.value_as(first, result, scope)?;
                for x in rest {
                    let v = self.value_as(x, result, scope)?;
                    acc = self.arith(e.span, op, result, acc, v)?;
                }
                Ok(acc)
            }
            "GT" | "GE" | "EQ" | "LE" | "LT" | "NE" => {
                let op = match sc.name.as_str() {
                    "GT" => BinaryOp::Gt,
                    "GE" => BinaryOp::Ge,
                    "EQ" => BinaryOp::Eq,
                    "LE" => BinaryOp::Le,
                    "LT" => BinaryOp::Lt,
                    _ => BinaryOp::Ne,
                };
                self.compare(e.span, op, &all, scope)
            }
            "NOT" => {
                let x = self.value_as(all[0], result, scope)?;
                let ct = c_type(result);
                Ok(if result == Elem::Bool { format!("(({ct})!({x}))") } else { format!("(({ct})~({x}))") })
            }
            "MOVE" => self.value_as(all[0], result, scope),
            "EXPT" => {
                let (Some(a), Some(b)) = (input("IN1"), input("IN2")) else {
                    return self.not_yet(e.span, "this EXPT");
                };
                self.power(e.span, result, a, b, scope)
            }
            "SEL" => {
                let (Some(g), Some(a), Some(b)) = (input("G"), input("IN0"), input("IN1")) else {
                    return self.not_yet(e.span, "this SEL");
                };
                let g = self.value_as(g, Elem::Bool, scope)?;
                let (a, b) = (self.value_as(a, result, scope)?, self.value_as(b, result, scope)?);
                let Some(n) = repr(result).or(Some(result).filter(|t| t.is_real())) else {
                    return self.not_yet(e.span, format!("SEL of {rn}"));
                };
                Ok(format!("iecf_sel_{}({g}, {a}, {b})", n.name()))
            }
            "MUX" => {
                // Every input evaluated, as any function's (Ed.3 Table 32).
                let Some((k, ins)) = all.split_first() else { return self.not_yet(e.span, "this MUX") };
                let Some(n) = repr(result).or(Some(result).filter(|t| t.is_real())) else {
                    return self.not_yet(e.span, format!("MUX of {rn}"));
                };
                let k = match self.ty_of(k)? {
                    Ty::Elem(t) if t.is_int() => {
                        let c = self.value(k, scope)?;
                        if t == Elem::Ulint {
                            format!("iecf_mux_k((uint64_t)({c}))")
                        } else {
                            format!("(int64_t)({c})")
                        }
                    }
                    _ => self.value_as(k, Elem::Lint, scope)?,
                };
                let mut vs = Vec::new();
                for x in ins {
                    vs.push(self.value_as(x, result, scope)?);
                }
                self.may_fault = true;
                Ok(format!(
                    "iecf_mux_{}({FAULT}, {k}, {}u, ({}[]){{{}}})",
                    n.name(),
                    vs.len(),
                    c_type(result),
                    vs.join(", ")
                ))
            }
            "LIMIT" => {
                let (Some(mn), Some(i), Some(mx)) = (input("MN"), input("IN"), input("MX")) else {
                    return self.not_yet(e.span, "this LIMIT");
                };
                let (mn, i, mx) = (
                    self.value_as(mn, result, scope)?,
                    self.value_as(i, result, scope)?,
                    self.value_as(mx, result, scope)?,
                );
                Ok(format!("iecf_limit_{}({mn}, {i}, {mx})", repr(result).unwrap_or(result).name()))
            }
            "SHL" | "SHR" | "ROL" | "ROR" => {
                let (Some(i), Some(n)) = (input("IN"), input("N")) else {
                    return self.not_yet(e.span, "this shift");
                };
                // integer-shifts: an unsigned integer as the bit string of
                // its width (C holds them alike), a signed one by its own
                // functions, SHR keeping the sign (runtime/iecf.h).
                let rn = match result {
                    Elem::Usint => "BYTE",
                    Elem::Uint => "WORD",
                    Elem::Udint => "DWORD",
                    Elem::Ulint => "LWORD",
                    t if t.is_bit() || t.is_signed_int() => rn,
                    _ => return self.not_yet(e.span, format!("{} of {rn}", sc.name)),
                };
                let f = sc.name.to_ascii_lowercase();
                let x = self.value_as(i, result, scope)?;
                match (self.ty_of(n)?, const_int(n)) {
                    (Ty::IntLit(_), Some(v)) if v >= 0 => Ok(format!("iecf_{f}_{rn}_u({x}, UINT64_C({v}))")),
                    (Ty::Elem(t), _) if t.is_unsigned_int() || t.unsigned_of().is_some() => {
                        let c = self.value(n, scope)?;
                        Ok(format!("iecf_{f}_{rn}_u({x}, (uint64_t)({c}))"))
                    }
                    _ => {
                        let c = self.value_as(n, Elem::Lint, scope)?;
                        self.may_fault = true;
                        Ok(format!("iecf_{f}_{rn}({FAULT}, {x}, {c})"))
                    }
                }
            }
            // Table 39: validate functions.
            "IS_VALID" => {
                let t = match self.ty_of(all[0])? {
                    Ty::Elem(t) if t.is_real() => t,
                    _ => Elem::Lreal,
                };
                let x = self.value_as(all[0], t, scope)?;
                Ok(format!("((IEC_BOOL)iecf_finite_{}({x}))", t.name()))
            }
            "IS_VALID_BCD" => {
                let t = match self.ty_of(all[0])? {
                    Ty::Elem(t) => t,
                    _ => Elem::Lword,
                };
                let x = self.value_as(all[0], t, scope)?;
                Ok(format!("iecf_is_bcd((uint64_t)({x}))"))
            }
            // Table 37: endianness. The types Ed.3 lists are converted,
            // any other is not (runtime/iecf.h).
            name if is_endian(name) => {
                let x = self.value_as(all[0], result, scope)?;
                let big = u8::from(name.contains("BIG"));
                let converts = endian_converts(result, self.types.has(iecf_sema::Extension::EndianDates))
                    && !matches!(self.types.expr(e.span), Some(Ty::Enum(_)));
                Ok(if converts { format!("iecf_endian_{rn}({x}, {big})") } else { x })
            }
            name if bcd_names(name).is_some() => {
                let (to_bcd, named_from, to) = bcd_names(name).unwrap_or((false, None, Elem::Uint));
                let Some(x) = all.first() else { return self.not_yet(e.span, "this BCD conversion") };
                let from = match (named_from, self.ty_of(x)?) {
                    (Some(f), _) => f,
                    (None, Ty::Elem(t)) => t,
                    (None, Ty::IntLit(_)) if to_bcd => {
                        if const_int(x).is_some_and(|v| v < 0) {
                            Elem::Lint
                        } else {
                            Elem::Ulint
                        }
                    }
                    (None, _) => Elem::Lword,
                };
                let code = self.value_as(x, from, scope)?;
                self.may_flag = true;
                if to_bcd {
                    let digits = to.bits().unwrap_or(16) / 4;
                    let f = if from.is_signed_int() { "s" } else { "u" };
                    let w = if from.is_signed_int() { "int64_t" } else { "uint64_t" };
                    Ok(format!("(({})iecf_to_bcd_{f}({FLAG}, ({w})({code}), {digits}u))", c_type(to)))
                } else {
                    let digits = from.bits().unwrap_or(64) / 4;
                    let v = format!("iecf_from_bcd({FLAG}, (uint64_t)({code}), {digits}u)");
                    // The most it gives, every digit 9: when the type
                    // holds that, it holds every result.
                    let most = 10i128.pow(digits) - 1;
                    if to.int_range().is_some_and(|(_, hi)| most <= hi) {
                        Ok(format!("(({}){v})", c_type(to)))
                    } else {
                        self.convert(e.span, v, Elem::Ulint, to)
                    }
                }
            }
            // ATAN2(Y, X), the angle of the point (X, Y), by C's atan2
            // (Table 28, feature 12).
            "ATAN2" if result.is_real() && all.len() == 2 => {
                self.math.insert(("IECF_ATAN2".to_string(), "atan2"));
                let y = self.value_as(all[0], result, scope)?;
                let x = self.value_as(all[1], result, scope)?;
                self.may_flag = true;
                Ok(if result == Elem::Real {
                    self.math.insert(("IECF_ATAN2F".to_string(), "atan2f"));
                    format!("IECF_REAL_FN2({FLAG}, IECF_ATAN2, IECF_ATAN2F, {y}, {x})")
                } else {
                    format!("iecf_lreal_of({FLAG}, IECF_ATAN2({y}, {x}))")
                })
            }
            name if math_function(name).is_some() && result.is_real() => {
                let f = math_function(name).unwrap_or_default();
                let macro_ = format!("IECF_{name}");
                self.math.insert((macro_.clone(), f));
                let x = self.value_as(all[0], result, scope)?;
                self.may_flag = true;
                Ok(if result == Elem::Real {
                    let float = format!("{macro_}F");
                    self.math.insert((float.clone(), float_function(f)));
                    format!("IECF_REAL_FN({FLAG}, {macro_}, {float}, {x})")
                } else {
                    format!("iecf_lreal_of({FLAG}, {macro_}({x}))")
                })
            }
            name if trunc_names(name).is_some() => {
                let (named_from, to) = trunc_names(name).unwrap_or((None, Elem::Dint));
                let Some(x) = all.first() else { return self.not_yet(e.span, "this TRUNC") };
                let from = match named_from {
                    Some(f) => f,
                    None => self.elem_of(x)?,
                };
                let code = self.value_as(x, from, scope)?;
                self.real_to_int(e.span, code, to, "trunc")
            }
            name => {
                let Some((named_from, to)) = conversion_names(name) else {
                    return self.not_yet(e.span, format!("the standard function {}", sc.called));
                };
                let Some(x) = all.first() else { return self.not_yet(e.span, "this conversion") };
                let from = match (self.ty_of(x)?, named_from) {
                    (Ty::IntLit(_) | Ty::RealLit, None) => return self.value_as(x, to, scope),
                    (Ty::IntLit(_) | Ty::RealLit, Some(f)) => f,
                    (Ty::Elem(t), _) => t,
                    (t, _) => return self.not_yet(x.span, format!("converting {t}")),
                };
                let code = self.value_as(x, from, scope)?;
                self.convert(e.span, code, from, to)
            }
        }
    }

    /// A real `code` to the integer `to`: rounded (`round`) or truncated
    /// (`trunc`). Out of range it is flagged and sets the statement's
    /// `keep`, which leaves the statement undone (stmt.rs).
    pub(crate) fn real_to_int(&mut self, at: Span, code: String, to: Elem, how: &str) -> R<String> {
        if !self.keep_ok {
            return self.not_yet(at, "a real converted to an integer here");
        }
        let k = match &self.keep {
            Some(k) => k.clone(),
            None => {
                let k = self.fresh("k");
                self.keep = Some(k.clone());
                k
            }
        };
        let ct = c_type(to);
        let (lo, hi) = to.int_range().unwrap_or_default();
        self.may_flag = true;
        Ok(if to.is_signed_int() {
            let lo = if lo == i64::MIN as i128 { "INT64_MIN".to_string() } else { format!("INT64_C({lo})") };
            format!("(({ct})iecf_{how}_s({FLAG}, &{k}, (double)({code}), {lo}, INT64_C({hi})))")
        } else {
            format!("(({ct})iecf_{how}_u({FLAG}, &{k}, (double)({code}), UINT64_C({hi})))")
        })
    }

    /// An expression of literals only, in a real type: C's own arithmetic
    /// on constants, as the type.
    fn real_const(&mut self, e: &Expr, want: Elem) -> R<String> {
        let ct = c_type(want);
        if let Some(v) = const_int(e) {
            return Ok(real_text(&v.to_string(), want));
        }
        match &e.kind {
            ExprKind::Literal(l) if l.kind == LiteralKind::Real => {
                let t = real_text(&l.text, want);
                Ok(if l.negative { format!("(-{t})") } else { t })
            }
            ExprKind::Literal(_) => match const_int(e) {
                Some(v) => Ok(real_text(&v.to_string(), want)),
                None => self.not_yet(e.span, "this literal"),
            },
            ExprKind::Paren(x) | ExprKind::Unary(UnaryOp::Plus, x) => self.real_const(x, want),
            ExprKind::Unary(UnaryOp::Neg, x) => Ok(format!("(({ct})(-{}))", self.real_const(x, want)?)),
            ExprKind::Binary(op @ (BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul), a, b) => {
                let sym = match op {
                    BinaryOp::Add => "+",
                    BinaryOp::Sub => "-",
                    _ => "*",
                };
                let (a, b) = (self.real_const(a, want)?, self.real_const(b, want)?);
                Ok(format!("(({ct})({a} {sym} {b}))"))
            }
            _ => self.not_yet(e.span, "this constant expression"),
        }
    }

    /// `code`, of type `from`, as `to`: numbers keep their value or fault
    /// (Ed.3 6.6.2.5.3); a bit string on either side is a binary transfer
    /// (6.6.2.5.4, 6.6.2.5.5).
    pub(crate) fn convert(&mut self, at: Span, code: String, from: Elem, to: Elem) -> R<String> {
        let ct = c_type(to);
        if from == to {
            return Ok(code);
        }
        // TIME and LTIME to and from numbers, the time-number-conversions
        // extension (docs/extensions.md): a TIME as its milliseconds, an
        // LTIME as its nanoseconds, as each is held ([`repr`]), converted
        // as that integer is.
        let number = |e: Elem| is_intlike(e) || e.is_real();
        if (from.is_duration() && number(to)) || (to.is_duration() && number(from)) {
            let held = |e: Elem| if e.is_duration() { repr(e).unwrap_or(e) } else { e };
            let v = self.convert(at, code, held(from), held(to))?;
            return Ok(if to.is_duration() { format!("(({ct})({v}))") } else { v });
        }
        // The dates and times of day to and from numbers, the
        // date-number-conversions extension: as the count each is held
        // in ([`repr`]: seconds since 1970, ms or ns since midnight, ns
        // since 1970), converted as that integer is; into a DATE rounded
        // down to its midnight, into a TOD a count past a day taken
        // modulo the day and flagged (runtime/iecf.h).
        if (from.is_date_like() && number(to)) || (to.is_date_like() && number(from)) {
            let held = |e: Elem| if e.is_date_like() { repr(e).unwrap_or(e) } else { e };
            let v = self.convert(at, code, held(from), held(to))?;
            return Ok(match to {
                Elem::Date => format!("iecf_date_of({v})"),
                Elem::Ldate => {
                    self.may_flag = true;
                    format!("iecf_ldt_ldate({FLAG}, {v})")
                }
                Elem::Tod => {
                    self.may_flag = true;
                    format!("iecf_tod_of({FLAG}, {v})")
                }
                Elem::Ltod => {
                    self.may_flag = true;
                    format!("iecf_ltod_of({FLAG}, {v})")
                }
                t if t.is_date_like() => format!("(({ct})({v}))"),
                _ => v,
            });
        }
        match (from, to) {
            (f, t) if f.is_real() && t.is_int() => return self.real_to_int(at, code, to, "round"),
            (f, t) if f.is_int() && t.is_real() => return Ok(format!("(({ct})({code}))")),
            (Elem::Real, Elem::Lreal) => return Ok(format!("((IEC_LREAL)({code}))")),
            (Elem::Lreal, Elem::Real) => {
                self.may_flag = true;
                return Ok(format!("iecf_real_of({FLAG}, {code})"));
            }
            // codesys-real-conversions: by value, the bit string as the
            // unsigned integer of its width, as CODESYS converts them.
            (Elem::Dword, Elem::Real) | (Elem::Lword, Elem::Lreal)
                if self.types.has(iecf_sema::Extension::CodesysRealConversions) =>
            {
                return Ok(format!("(({ct})({code}))"));
            }
            (Elem::Real, Elem::Dword) | (Elem::Lreal, Elem::Lword)
                if self.types.has(iecf_sema::Extension::CodesysRealConversions) =>
            {
                let u = to.unsigned_of().unwrap_or(to);
                let v = self.real_to_int(at, code, u, "round")?;
                return Ok(format!("(({ct})({v}))"));
            }
            (Elem::Dword, Elem::Real) => return Ok(format!("iecf_bits_real({code})")),
            (Elem::Lword, Elem::Lreal) => return Ok(format!("iecf_bits_lreal({code})")),
            (Elem::Real, Elem::Dword) => return Ok(format!("iecf_real_bits({code})")),
            (Elem::Lreal, Elem::Lword) => return Ok(format!("iecf_lreal_bits({code})")),
            // The rest between a bit string and a real, which Figure 11
            // leaves out: by value, as the unsigned integer of the bit
            // string's width (the bit-string-arithmetic extension).
            (f, t) if f.unsigned_of().is_some() && t.is_real() => return Ok(format!("(({ct})({code}))")),
            (f, t) if f.is_real() && t.unsigned_of().is_some() => {
                let u = t.unsigned_of().unwrap_or(t);
                let v = self.real_to_int(at, code, u, "round")?;
                return Ok(format!("(({ct})({v}))"));
            }
            // A CHAR's code, a binary transfer (Ed.3 Table 25, Figure 11).
            (Elem::Char, Elem::Byte | Elem::Word | Elem::Dword | Elem::Lword | Elem::Usint)
            | (Elem::Byte, Elem::Char) => return Ok(format!("(({ct})({code}))")),
            // A WCHAR's unit, the same; CHAR_TO_WCHAR its Latin-1 code as
            // the unit (Table 27, row 8).
            (Elem::Wchar, Elem::Word | Elem::Dword | Elem::Lword) | (Elem::Word | Elem::Char, Elem::Wchar) => {
                return Ok(format!("(({ct})({code}))"));
            }
            // WCHAR_TO_CHAR: a unit above U+00FF gives '$00', flagged
            // (Table 27, row 6; runtime/iecf.h).
            (Elem::Wchar, Elem::Char) => {
                self.may_flag = true;
                return Ok(format!("iecf_wchar_char({FLAG}, {code})"));
            }
            // A time of day and a duration (date-number-conversions): the
            // milliseconds, or nanoseconds; a duration into a time of day
            // the day dropped, as CODESYS's TIME_TO_TOD.
            (Elem::Tod, Elem::Time) | (Elem::Ltod, Elem::Ltime) => return Ok(format!("(({ct})({code}))")),
            (Elem::Time, Elem::Tod) => return Ok(format!("iecf_tod_ms((int64_t)({code}))")),
            (Elem::Ltime, Elem::Ltod) => return Ok(format!("iecf_ltod_ns((int64_t)({code}))")),
            (Elem::Dt, Elem::Tod) => return Ok(format!("iecf_dt_tod({code})")),
            (Elem::Dt, Elem::Date) => return Ok(format!("iecf_dt_date({code})")),
            _ => {}
        }
        // The long and short durations and dates (Ed.3 Table 22, Figure
        // 11): widening exact; narrowing rounds down, and one the short
        // type cannot hold gives its default, flagged (runtime/iecf.h).
        let f = match (from, to) {
            (Elem::Time, Elem::Ltime) => Some(("iecf_time_ltime", false)),
            (Elem::Ltime, Elem::Time) => Some(("iecf_ltime_time", true)),
            (Elem::Dt, Elem::Ldt) | (Elem::Date, Elem::Ldate) => Some(("iecf_dt_ldt", false)),
            (Elem::Tod, Elem::Ltod) => Some(("iecf_tod_ltod", false)),
            (Elem::Dt, Elem::Ldate) => Some(("iecf_dt_ldate", false)),
            (Elem::Dt, Elem::Ltod) => Some(("iecf_dt_ltod", false)),
            (Elem::Ldt, Elem::Dt) => Some(("iecf_ldt_dt", true)),
            (Elem::Ldt | Elem::Ldate, Elem::Date) => Some(("iecf_ldt_date", true)),
            (Elem::Ldt, Elem::Ldate) => Some(("iecf_ldt_ldate", true)),
            (Elem::Ldt, Elem::Ltod) => Some(("iecf_ldt_ltod", false)),
            (Elem::Ldt | Elem::Ltod, Elem::Tod) => Some(("iecf_ldt_tod", false)),
            _ => None,
        };
        match f {
            Some((f, true)) => {
                self.may_flag = true;
                return Ok(format!("{f}({FLAG}, {code})"));
            }
            Some((f, false)) => return Ok(format!("{f}({code})")),
            None => {}
        }
        if !(is_intlike(from) && is_intlike(to)) {
            return self.not_yet(at, format!("{}_TO_{}", from.name(), to.name()));
        }
        if from.is_int() && to.is_int() {
            let (flo, fhi) = from.int_range().unwrap_or_default();
            let (tlo, thi) = to.int_range().unwrap_or_default();
            if tlo <= flo && fhi <= thi {
                return Ok(format!("(({ct})({code}))"));
            }
            // Out of range: the low bits, flagged (iecf.h).
            self.may_flag = true;
            let bits = match (from.is_signed_int(), to.is_signed_int()) {
                (true, true) => format!("iecf_s_in({FLAG}, (int64_t)({code}), INT64_C({tlo}), INT64_C({thi}))"),
                (true, false) => format!("iecf_su_in({FLAG}, (int64_t)({code}), UINT64_C({thi}))"),
                (false, false) => format!("iecf_u_in({FLAG}, (uint64_t)({code}), UINT64_C({thi}))"),
                (false, true) => format!("iecf_us_in({FLAG}, (uint64_t)({code}), INT64_C({thi}))"),
            };
            return Ok(match to {
                Elem::Sint => format!("iecf_to_i8((uint8_t)({bits}))"),
                Elem::Int => format!("iecf_to_i16((uint16_t)({bits}))"),
                Elem::Dint => format!("iecf_to_i32((uint32_t)({bits}))"),
                Elem::Lint => format!("iecf_to_i64({bits})"),
                _ => format!("(({ct})({bits}))"),
            });
        }
        // A binary transfer: the low bytes, or zeros added on the left.
        if from == Elem::Bool {
            return Ok(format!("(({ct})({code}))"));
        }
        // A bit string to BOOL: TRUE for any value but 0, as CODESYS and
        // TwinCAT (docs/extensions.md).
        if to == Elem::Bool {
            return Ok(format!("((IEC_BOOL)(({code}) != 0u))"));
        }
        let bits = |e: Elem| match e {
            Elem::Sint | Elem::Usint | Elem::Byte => 8,
            Elem::Int | Elem::Uint | Elem::Word => 16,
            Elem::Dint | Elem::Udint | Elem::Dword => 32,
            _ => 64,
        };
        Ok(if to.is_signed_int() {
            let w = bits(to);
            format!("iecf_to_i{w}((uint{w}_t)({code}))")
        } else {
            format!("(({ct})({code}))")
        })
    }
}

/// The names `s` calls, anywhere in it (`fn_effects`).
/// `e` without the parentheses around it.
/// Whether `e` is real literals, integer constants, signs and + - *
/// between them: what [`Gen::real_const`] writes as C's own constant.
fn real_plain(e: &Expr) -> bool {
    const_int(e).is_some()
        || match &e.kind {
            ExprKind::Literal(l) => l.kind == LiteralKind::Real,
            ExprKind::Paren(x) | ExprKind::Unary(UnaryOp::Plus | UnaryOp::Neg, x) => real_plain(x),
            ExprKind::Binary(BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul, a, b) => real_plain(a) && real_plain(b),
            _ => false,
        }
}

pub(crate) fn strip_paren(e: &Expr) -> &Expr {
    match &e.kind {
        ExprKind::Paren(x) => strip_paren(x),
        _ => e,
    }
}

fn stmt_calls(s: &Stmt, out: &mut Vec<String>) {
    let mut e = |x: &Expr| expr_calls(x, out);
    match &s.kind {
        StmtKind::Assign { target, value }
        | StmtKind::RefAssign { target, value }
        | StmtKind::AssignAttempt { target, value } => {
            e(target);
            e(value);
        }
        StmtKind::Call(x) | StmtKind::Eval(x) => e(x),
        StmtKind::If { branches, else_body } => {
            for (c, b) in branches {
                expr_calls(c, out);
                b.iter().for_each(|s| stmt_calls(s, out));
            }
            else_body.iter().flatten().for_each(|s| stmt_calls(s, out));
        }
        StmtKind::Case { selector, arms, else_body } => {
            expr_calls(selector, out);
            arms.iter().flat_map(|a| &a.body).for_each(|s| stmt_calls(s, out));
            else_body.iter().flatten().for_each(|s| stmt_calls(s, out));
        }
        StmtKind::For { from, to, by, body, .. } => {
            expr_calls(from, out);
            expr_calls(to, out);
            by.iter().for_each(|b| expr_calls(b, out));
            body.iter().for_each(|s| stmt_calls(s, out));
        }
        StmtKind::While { cond, body } | StmtKind::Repeat { body, until: cond } => {
            expr_calls(cond, out);
            body.iter().for_each(|s| stmt_calls(s, out));
        }
        StmtKind::Exit
        | StmtKind::Continue
        | StmtKind::Return
        | StmtKind::Empty
        | StmtKind::Label(_)
        | StmtKind::Jmp(_) => {}
    }
}

/// An elementary variable's place, and its type.
pub(crate) fn elem_lv(p: &Place) -> Option<(Lv, Elem)> {
    match p {
        Place::Field(f, t) => Some((Lv::C(f.clone()), *t)),
        Place::Located { area, size, byte, bit, ty } => Some((
            Lv::Bytes {
                area: crate::names::Area::Image(*area),
                off: format!("{byte}u"),
                bit: (*size == 'X').then_some(*bit),
            },
            *ty,
        )),
        Place::Data(lv, t) => t.scalar().map(|e| (lv.clone(), e)),
        _ => None,
    }
}

/// The part `lit` names of the bit string `of` at `lv` (Ed.3 Table 17):
/// numbered from the least significant, a BOOL, BYTE, WORD or DWORD.
pub(crate) fn part_of(lv: Lv, of: Elem, lit: &Literal) -> (Lv, DTy) {
    use iecf_syntax::ast::PartSize;
    let (size, n) = lit.part().unwrap_or((PartSize::Bit, 0));
    let t = match size {
        PartSize::Bit => Elem::Bool,
        PartSize::Byte => Elem::Byte,
        PartSize::Word => Elem::Word,
        PartSize::Dword => Elem::Dword,
        PartSize::Lword => Elem::Lword,
    };
    let shift = (n as u32) * size.bits();
    (Lv::Part { base: Box::new(lv), of, shift }, DTy { kind: Kind::Elem(t), init: None, range: None })
}

/// Whether `e` calls anything: a function, a method, a block.
pub(crate) fn has_call(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Call { .. } => true,
        ExprKind::Member(b, _) | ExprKind::BitAccess(b, _) | ExprKind::Deref(b) | ExprKind::Paren(b) => has_call(b),
        ExprKind::Unary(_, b) => has_call(b),
        ExprKind::Index(b, idx) => has_call(b) || idx.iter().any(has_call),
        ExprKind::Binary(_, a, b) => has_call(a) || has_call(b),
        _ => false,
    }
}

fn expr_calls(e: &Expr, out: &mut Vec<String>) {
    match &e.kind {
        ExprKind::Call { callee, args } => {
            if let ExprKind::Name(id) = &callee.kind {
                out.push(id.text.to_ascii_uppercase());
            }
            for a in args {
                let (Arg::Positional(x) | Arg::Input(_, x) | Arg::Output { target: x, .. }) = a;
                expr_calls(x, out);
            }
        }
        ExprKind::Member(b, _) | ExprKind::BitAccess(b, _) | ExprKind::Deref(b) | ExprKind::Paren(b) => {
            expr_calls(b, out)
        }
        ExprKind::Unary(_, b) => expr_calls(b, out),
        ExprKind::Index(b, idx) => {
            expr_calls(b, out);
            idx.iter().for_each(|i| expr_calls(i, out));
        }
        ExprKind::Binary(_, a, b) => {
            expr_calls(a, out);
            expr_calls(b, out);
        }
        _ => {}
    }
}

impl Gen<'_> {
    /// `a AND_THEN b`, `a OR_ELSE b` (the short-circuit extension): `b`
    /// evaluated only when `a` does not decide. C's `&&` and `||` when
    /// `b` is an expression alone; when its calls or buffers are written
    /// before the statement, those lines go inside `if (a)`, the value in
    /// a temporary.
    fn short_circuit(&mut self, and: bool, a: &Expr, b: &Expr, scope: &Scope) -> R<String> {
        let x = self.value(a, scope)?;
        let mark = self.str_temps.len();
        let y = self.value(b, scope)?;
        if self.str_temps.len() == mark {
            let op = if and { "&&" } else { "||" };
            return Ok(format!("((IEC_BOOL)(({x}) {op} ({y})))"));
        }
        if !self.pre_ok {
            return self.not_yet(b.span, "this right operand of AND_THEN or OR_ELSE here");
        }
        let lines: Vec<String> = self.str_temps.drain(mark..).collect();
        let t = self.fresh("sc");
        self.str_temps.push(format!("IEC_BOOL {t} = {x};"));
        self.str_temps.push(format!("if ({}{t}) {{", if and { "" } else { "!" }));
        self.str_temps.extend(lines.into_iter().map(|l| format!("    {l}")));
        self.str_temps.push(format!("    {t} = {y};"));
        self.str_temps.push("}".to_string());
        Ok(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(duration_ns("T#10ms"), Some(10_000_000));
        assert_eq!(duration_ns("time#1h2m3s"), Some(3_723_000_000_000));
        assert_eq!(duration_ns("T#1.5s"), Some(1_500_000_000));
        assert_eq!(duration_ns("t#-2_500ms"), Some(-2_500_000_000));
        assert_eq!(duration_ns("T#1d"), Some(86_400_000_000_000));
        assert_eq!(duration_ns("T#5x"), None);
    }

    #[test]
    fn literals() {
        assert_eq!(lit(-5, Elem::Int).as_deref(), Some("((IEC_INT)INT64_C(-5))"));
        assert_eq!(lit(40000, Elem::Int), None);
        assert_eq!(
            lit(i64::MIN as i128, Elem::Lint).as_deref(),
            Some("((IEC_LINT)(-INT64_C(9223372036854775807) - 1))")
        );
        assert_eq!(
            lit(18_000_000_000_000_000_000, Elem::Ulint).as_deref(),
            Some("((IEC_ULINT)UINT64_C(18000000000000000000))")
        );
        assert_eq!(lit(1, Elem::Bool).as_deref(), Some("((IEC_BOOL)UINT64_C(1))"));
    }

    #[test]
    fn conversions_by_name() {
        assert_eq!(conversion_names("INT_TO_DINT"), Some((Some(Elem::Int), Elem::Dint)));
        assert_eq!(conversion_names("TO_UINT"), Some((None, Elem::Uint)));
        assert_eq!(conversion_names("TIME_OF_DAY_TO_DT"), Some((Some(Elem::Tod), Elem::Dt)));
        assert_eq!(conversion_names("SHL"), None);
    }
}
