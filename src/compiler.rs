//! The elisp → fusevm lowering. elisp does not run on a bespoke interpreter; it
//! compiles to `fusevm::Chunk` and executes on fusevm. Heap objects ride as
//! `Value::Obj` handles; the ElispHost (via fusevm's extension handler) supplies
//! the semantics and the (dynamic) binding environment.
//!
//! Lowering conventions:
//! - literals → `LoadInt`/`LoadFloat`/`LoadConst`/`LoadUndef`/`LoadTrue`
//! - `(quote X)` → `LoadConst(X)`
//! - call `(f a b)` → `LoadConst(f)`, args…, `Extended(CALL, argc)`
//! - elisp truthiness ≠ fusevm truthiness, so conditionals emit
//!   `Extended(TRUTHY)` before `JumpIfFalse` (the strykelang pattern)
//! - `lambda`/`defun` compile the body to a sub-chunk stored in a heap closure;
//!   calling it runs that chunk on a nested fusevm VM
//! - `let`/`let*` lower to dynamic bind/unbind ops around the body
//!
//! Macros (backquote among them, see `crate::backquote`) are expanded before
//! lowering, by `host::macroexpand_all`.

use crate::host;
use crate::host::{ops, ElispHost, FnKind, Obj};
use fusevm::{Chunk, ChunkBuilder, Op, Value};
use std::rc::Rc;

/// The primitives GNU Emacs 30.2's byte compiler turns into a bytecode op, which
/// calls the C function directly and never consults the symbol's function cell.
/// A call to one of these from *byte-compiled* Lisp therefore ignores any advice
/// on the symbol, while a call to anything else honours it — and Emacs ships its
/// preloaded Lisp byte-compiled, so this is the behaviour the prelude must have.
///
/// Not derived from bytecode.c (its opcode table is not in the installed tree)
/// but measured, one name at a time, on the 30.2 in `emacs-version`: byte-compile
/// `(lambda (a…) (NAME a…))`, `advice-add` NAME with an `:around` that records a
/// flag, call it, and read the flag. The 30 names it answered "advice fires" for
/// — `assoc` `eql` `safe-length` `symbol-function` `set` `append` `vectorp`
/// `natnump` `sequencep` `bufferp` `arrayp` `markerp` `functionp` `fboundp`
/// `boundp` `put` `buffer-string` `format` `message` `intern` `vector` `throw`
/// `signal` `error` `mapcar` `add-to-list` `assoc-default` `byte-code-function-p`
/// `called-interactively-p` `beginning-of-line` — are deliberately absent below.
///
/// Sorted; `is_open_coded` binary-searches it.
const OPEN_CODED: &[&str] = &[
    "%",
    "*",
    "+",
    "-",
    "/",
    "/=",
    "1+",
    "1-",
    "<",
    "<=",
    "=",
    ">",
    ">=",
    "aref",
    "aset",
    "assq",
    "bobp",
    "bolp",
    "buffer-substring",
    "car",
    "car-safe",
    "cdr",
    "cdr-safe",
    "char-after",
    "concat",
    "cons",
    "consp",
    "current-buffer",
    "current-column",
    "delete-region",
    "downcase",
    "elt",
    "end-of-line",
    "eobp",
    "eolp",
    "eq",
    "equal",
    "following-char",
    "forward-char",
    "forward-line",
    "fset",
    "funcall",
    "get",
    "goto-char",
    "indent-to",
    "insert",
    "integerp",
    "length",
    "list",
    "listp",
    "match-beginning",
    "match-end",
    "max",
    "member",
    "memq",
    "min",
    "narrow-to-region",
    "nconc",
    "not",
    "nreverse",
    "nth",
    "nthcdr",
    "null",
    "numberp",
    "point",
    "point-max",
    "point-min",
    "preceding-char",
    "set-buffer",
    "setcar",
    "setcdr",
    "skip-chars-forward",
    "string-equal",
    "string-lessp",
    "string<",
    "string=",
    "stringp",
    "substring",
    "symbol-value",
    "symbolp",
    "upcase",
    "widen",
];

/// Whether `name` is in [`OPEN_CODED`].
fn is_open_coded(name: &str) -> bool {
    OPEN_CODED.binary_search(&name).is_ok()
}

pub fn compile_top(h: &mut ElispHost, form: &Value) -> Result<Chunk, String> {
    let mut b = ChunkBuilder::new();
    compile_form(h, &mut b, form)?;
    Ok(b.build())
}

pub fn compile_program(h: &mut ElispHost, forms: &[Value]) -> Result<Chunk, String> {
    let mut b = ChunkBuilder::new();
    if forms.is_empty() {
        b.emit(Op::LoadUndef, 0);
    }
    for (i, form) in forms.iter().enumerate() {
        emit_line_marker(h, &mut b, form);
        compile_form(h, &mut b, form)?;
        if i + 1 < forms.len() {
            b.emit(Op::Pop, 0);
        }
    }
    Ok(b.build())
}

/// Emit a DAP statement marker for `form` when debug mode is on. The line rides
/// in the chunk's line table for the marker op; the `DBG_LINE` handler
/// (`host::ext_dispatch`) reads it back and calls `dap::check_line`. Stack-
/// neutral, and emitted only under `--dap` (zero bytes in an ordinary run).
fn emit_line_marker(h: &ElispHost, b: &mut ChunkBuilder, form: &Value) {
    if crate::host::debug_mode() {
        if let Some(line) = h.form_line(form) {
            b.emit(Op::Extended(ops::DBG_LINE, 0), line);
        }
    }
}

fn compile_form(h: &mut ElispHost, b: &mut ChunkBuilder, form: &Value) -> Result<(), String> {
    match form {
        Value::Int(n) => {
            b.emit(Op::LoadInt(*n), 0);
        }
        Value::Float(f) => {
            b.emit(Op::LoadFloat(*f), 0);
        }
        // A transient `Value::Str` only reaches here from a caller that built a
        // form in Rust; the reader promotes every source literal to a string
        // CELL, which arrives as `Value::Obj` and is loaded as a constant below.
        Value::Str(_) => {
            let cell = h.promote_string(form.clone());
            load_const(b, cell);
        }
        Value::Undef | Value::Bool(false) => {
            b.emit(Op::LoadUndef, 0);
        }
        Value::Bool(true) => {
            b.emit(Op::LoadTrue, 0);
        }
        Value::Obj(_) => match h.obj(form) {
            Some(Obj::Symbol(s)) => {
                if s.name.starts_with(':') {
                    load_const(b, form.clone());
                } else {
                    load_const(b, form.clone());
                    b.emit(Op::Extended(ops::GETVAR, 0), 0);
                }
            }
            Some(Obj::Cons(..)) => compile_call(h, b, form)?,
            _ => load_const(b, form.clone()),
        },
        other => load_const(b, other.clone()),
    }
    Ok(())
}

fn compile_call(h: &mut ElispHost, b: &mut ChunkBuilder, form: &Value) -> Result<(), String> {
    let Some(elems) = h.list_vec(form) else {
        return compile_dotted_call_signal(h, b, form);
    };
    let head = elems[0].clone();
    let name = match h.obj(&head) {
        Some(Obj::Symbol(s)) => Some(s.name.clone()),
        _ => None,
    };
    // Emacs checks a special form's declared arity in `eval_sub`, when the form
    // RUNS — `(if nil (let))` is nil, and only evaluating the `(let)` signals.
    // So a miscounted form is still lowered; it is lowered to the signal.
    if let Some(n) = name.as_deref() {
        if let Some(argc) = special_form_arity_error(n, elems.len() - 1) {
            compile_wrong_nargs_signal(h, b, &head, argc)?;
            return Ok(());
        }
        // `when`/`unless` are subr.el macros over `(cond &rest body)`: with no
        // COND the expander signals `((1 . 1) 0)`, again only when the form runs.
        if matches!(n, "when" | "unless") && elems.len() == 1 {
            let template = h.cons(Value::Int(1), Value::Int(1));
            compile_wrong_nargs_signal(h, b, &template, 0)?;
            return Ok(());
        }
    }
    match name.as_deref() {
        Some("quote") => load_const(b, elems.get(1).cloned().unwrap_or(Value::Undef)),
        Some("function") => {
            // `#'(lambda ...)` is the closure, not the literal lambda form — so
            // compile a lambda argument like `lambda` does; otherwise (a symbol)
            // load it as a constant for the CALL handler to resolve.
            let arg = elems.get(1).cloned().unwrap_or(Value::Undef);
            let arg_elems = match h.obj(&arg) {
                Some(Obj::Cons(..)) => h.list_vec(&arg),
                _ => None,
            };
            let is_lambda = arg_elems
                .as_ref()
                .and_then(|e| e.first())
                .map(|f| h.sym_name(f).as_deref() == Some("lambda"))
                .unwrap_or(false);
            if is_lambda {
                let raw = eval_lambda_raw(h, &arg);
                compile_lambda(h, b, &arg_elems.unwrap(), false, raw)?;
            } else {
                load_const(b, arg);
            }
        }
        Some("lambda") => {
            let raw = eval_lambda_raw(h, form);
            compile_lambda(h, b, &elems, false, raw)?
        }
        Some("progn") => compile_progn(h, b, &elems[1..])?,
        // eval.c `Finteractive`: nil, its arguments never evaluated.
        Some("interactive") => {
            b.emit(Op::LoadUndef, 0);
        }
        Some("prog1") => compile_prog1(h, b, &elems[1..])?,
        Some("if") => compile_if(h, b, &elems[1..])?,
        Some("when") => compile_when(h, b, &elems[1..], true)?,
        Some("unless") => compile_when(h, b, &elems[1..], false)?,
        Some("and") => compile_andor(h, b, &elems[1..], true)?,
        Some("or") => compile_andor(h, b, &elems[1..], false)?,
        Some("while") => compile_while(h, b, &elems[1..])?,
        Some("cond") => compile_cond(h, b, &elems[1..])?,
        Some("let") => compile_let(h, b, &elems[1..], false)?,
        Some("let*") => compile_let(h, b, &elems[1..], true)?,
        Some("setq") => compile_setq(h, b, &elems[1..])?,
        Some("defun") => {
            let raw = eval_lambda_raw(h, form);
            compile_defun(h, b, &elems, false, raw)?
        }
        Some("defmacro") => {
            let raw = eval_lambda_raw(h, form);
            compile_defun(h, b, &elems, true, raw)?
        }
        Some("defvar") => compile_defvar(h, b, &elems, false)?,
        Some("defconst") => compile_defvar(h, b, &elems, true)?,
        Some("catch") => compile_catch(h, b, &elems)?,
        Some("unwind-protect") => compile_unwind(h, b, &elems)?,
        Some("condition-case") => compile_condition_case(h, b, &elems)?,
        Some(kw) if is_unsupported_special(kw) => {
            return Err(format!(
                "special form `{kw}` not yet lowered (buffer milestone)"
            ));
        }
        _ => {
            // Fast path: lower core arithmetic/comparison on un-redefined
            // primitives to native fusevm ops, so hot loops are JIT/AOT-able
            // instead of dispatching to the host on every operation.
            if let Some(n) = &name {
                if h.is_primitive_fn(n) && try_native_op(h, b, n, &elems[1..])? {
                    return Ok(());
                }
            }
            // Push the operator. A `(lambda ...)` form in head position is
            // compiled to a closure (so `((lambda (x) x) 5)` works); any other
            // head is loaded as-is for the CALL handler to resolve.
            let head_elems = match h.obj(&head) {
                Some(Obj::Cons(..)) => h.list_vec(&head),
                _ => None,
            };
            let head_is_lambda = head_elems
                .as_ref()
                .and_then(|e| e.first())
                .map(|f| h.sym_name(f).as_deref() == Some("lambda"))
                .unwrap_or(false);
            let argc = elems.len() - 1;
            if argc > u8::MAX as usize {
                return Err("too many arguments".to_string());
            }
            // Emacs checks a subr's arity before it evaluates the argument
            // forms, so the guard has to precede the argument code.
            if !head_is_lambda && needs_arity_guard(h, &head, argc) {
                load_const(b, head.clone());
                b.emit(Op::Extended(ops::CHECK_ARITY, argc as u8), 0);
            }
            if head_is_lambda {
                compile_lambda(h, b, &head_elems.unwrap(), false, None)?;
            } else {
                // Inside the prelude, a call to one of the primitives Emacs's
                // byte compiler open-codes loads the subr itself, not the
                // symbol — see `OPEN_CODED`.
                let direct = name
                    .as_deref()
                    .filter(|n| host::prelude_compiling() && is_open_coded(n))
                    .and_then(|n| h.primitive_fn_value(n));
                load_const(b, direct.unwrap_or(head));
            }
            for arg in &elems[1..] {
                compile_form(h, b, arg)?;
            }
            b.emit(Op::Extended(ops::CALL, argc as u8), 0);
        }
    }
    Ok(())
}

/// Whether a call to `head` with `argc` arguments should carry the
/// pre-argument arity guard (`CHECK_ARITY`).
///
/// The guard's *verdict* is always retaken at run time — `fset`/`defalias` can
/// retarget the symbol after this compiles, and Emacs honours the cell that is
/// live at the call, not the one that was live at compile time. All that is
/// decided here is whether emitting it can ever pay, which keeps it off the two
/// shapes that make up almost every call:
///
/// - the symbol already names a subr that accepts `argc` — there is nothing to
///   signal unless it is later retargeted at a *narrower* subr;
/// - the symbol already names a closure — Emacs evaluates a closure's arguments
///   before checking its arity too, so the guard would never fire.
///
/// It is emitted in three cases: when the call is already wrong against the live
/// cell; when the symbol names nothing yet — a forward reference, or a symbol
/// that `fset` will point at a subr; and when `fset` has already pointed the
/// symbol at a subr once, since it can be pointed at a *narrower* one before the
/// call runs.
///
/// Neither of the last two is hypothetical. After
/// `(fset 'f (symbol-function 'car))`, Emacs signals on `(f 1 2)` without
/// evaluating either argument, and `f` is unbound when the call compiles; and a
/// second `(fset 'f (symbol-function 'cdr))` narrows a cell that was wide enough
/// when it did.
/// `(NAME, MIN, MAX)` for the special forms elisprs lowers, where `MAX` is
/// `None` for Emacs's `UNEVALLED` (no upper bound).
///
/// A special form is a subr like any other, so `eval_sub` checks its argument
/// count against the `DEFUN` declaration before it runs — `(let)` signals
/// `(wrong-number-of-arguments let 0)` rather than binding nothing. elisprs
/// lowers these by NAME in [`compile_call`] and so skipped that check entirely:
/// every form below either evaluated to a wrong answer or, for `let`/`let*`,
/// panicked the interpreter thread while macro-expanding `elems[2..]` of a
/// one-element list.
///
/// The numbers are the arities Emacs itself reports, not the C source read by
/// eye:
///
/// ```text
///   (subr-arity (indirect-function 'let))   => (1 . unevalled)
///   (subr-arity (indirect-function 'if))    => (2 . unevalled)
///   (subr-arity (indirect-function 'quote)) => (1 . unevalled)
/// ```
///
/// Forms with `MIN` 0 and no maximum (`progn`, `cond`, `and`, `or`,
/// `save-excursion`, `save-restriction`, `save-current-buffer`, `interactive`)
/// can never be miscounted and are deliberately absent.
///
/// `quote` and `function` carry a MAX although their `DEFUN` says `UNEVALLED`:
/// both reject a second argument from inside their own C body
/// (`Fquote` signals when `XCDR (args)` is non-nil), which is why
/// `(quote a b)` is `(wrong-number-of-arguments quote 2)`.
///
/// `setq` is not here because its rule is parity, not a bound — see
/// [`special_form_arity_error`].
pub(crate) const SPECIAL_FORM_ARITY: &[(&str, usize, Option<usize>)] = &[
    ("quote", 1, Some(1)),
    ("function", 1, Some(1)),
    ("if", 2, None),
    ("let", 1, None),
    ("let*", 1, None),
    ("while", 1, None),
    ("prog1", 1, None),
    ("catch", 1, None),
    ("unwind-protect", 1, None),
    ("condition-case", 2, None),
    ("defvar", 1, None),
    ("defconst", 2, None),
];

/// Lower `(signal 'wrong-number-of-arguments (list HEAD ARGC))` in place of a
/// special form whose argument count its `DEFUN` rejects.
///
/// Emitting the signal rather than returning `Err` is what matches Emacs: the
/// check lives in `eval_sub`, so a miscounted form in a branch that never runs
/// never signals (`(if nil (let))` is nil under both the interpreter and the
/// byte compiler). A compile-time error would reject whole files Emacs loads.
/// A call form whose argument list ends in a non-nil atom, `(car 1 . 2)`.
///
/// eval.c `eval_sub` looks the head up first, so an undefined function is
/// `(void-function HEAD)`; anything callable then reaches `list_length` (or,
/// for a special form or macro, the first `XCDR`) on the arguments, which
/// signals `(wrong-type-argument listp TAIL)` with TAIL the final cdr. Neither
/// happens until the form runs, so the form is lowered to that signal rather
/// than rejected at compile time, where no `condition-case` could catch it.
fn compile_dotted_call_signal(
    h: &mut ElispHost,
    b: &mut ChunkBuilder,
    form: &Value,
) -> Result<(), String> {
    let (head, mut tail) = match h.obj(form) {
        Some(Obj::Cons(car, cdr)) => (car.clone(), cdr.clone()),
        _ => return Err("malformed call form".to_string()),
    };
    while let Some(Obj::Cons(_, cdr)) = h.obj(&tail) {
        tail = cdr.clone();
    }
    let quote = h.intern("quote");
    let quoted = |h: &mut ElispHost, v: Value| h.list_from(vec![quote.clone(), v]);
    let signal = h.intern("signal");
    let listp = h.intern("listp");
    let wta = h.intern("wrong-type-argument");
    let wta = quoted(h, wta);
    let data = h.list_from(vec![listp, tail]);
    let data = quoted(h, data);
    let wrong_type = h.list_from(vec![signal.clone(), wta, data]);
    let signal_form = if matches!(h.obj(&head), Some(Obj::Symbol(_))) {
        let void = h.intern("void-function");
        let void = quoted(h, void);
        let data = h.list_from(vec![head.clone()]);
        let data = quoted(h, data);
        let void_signal = h.list_from(vec![signal, void, data]);
        let fboundp = h.intern("fboundp");
        let quoted_head = quoted(h, head);
        let test = h.list_from(vec![fboundp, quoted_head]);
        let if_sym = h.intern("if");
        h.list_from(vec![if_sym, test, wrong_type, void_signal])
    } else {
        wrong_type
    };
    compile_form(h, b, &signal_form)
}

fn compile_wrong_nargs_signal(
    h: &mut ElispHost,
    b: &mut ChunkBuilder,
    head: &Value,
    argc: usize,
) -> Result<(), String> {
    let quote = h.intern("quote");
    let quoted = |h: &mut ElispHost, v: Value| h.list_from(vec![quote.clone(), v]);
    let cond = h.intern("wrong-number-of-arguments");
    let cond = quoted(h, cond);
    let data = h.list_from(vec![head.clone(), Value::Int(argc as i64)]);
    let data = quoted(h, data);
    let signal = h.intern("signal");
    let form = h.list_from(vec![signal, cond, data]);
    compile_form(h, b, &form)
}

/// The argument count a special form would be rejected for, or `None` when the
/// call is well-formed.
///
/// `setq` is the odd one out: its `DEFUN` is `(0 . unevalled)`, and it rejects
/// an ODD count from inside `Fsetq` — `(setq a)` is
/// `(wrong-number-of-arguments setq 1)` while `(setq)` is fine.
pub(crate) fn special_form_arity_error(name: &str, argc: usize) -> Option<usize> {
    if name == "setq" {
        return (argc % 2 == 1).then_some(argc);
    }
    let (_, min, max) = SPECIAL_FORM_ARITY.iter().find(|(n, ..)| *n == name)?;
    (argc < *min || max.is_some_and(|m| argc > m)).then_some(argc)
}

fn needs_arity_guard(h: &ElispHost, head: &Value, argc: usize) -> bool {
    // `nil` and `t` are symbols without a function cell: `(nil 1 (f))` signals
    // `void-function` before `(f)` runs, like any other void head.
    if matches!(head, Value::Undef | Value::Bool(_)) {
        return true;
    }
    if !matches!(h.obj(head), Some(Obj::Symbol(_))) {
        return false;
    }
    let kind = h.fn_kind(head);
    matches!(kind, FnKind::Vacant) || kind.rejects_before_args(argc) || h.is_subr_aliased(head)
}

/// Lower a call to a native fusevm op sequence when the operator is a core
/// numeric primitive with a compatible arity. Returns `Ok(true)` if lowered.
/// (`/`, `%`, `mod` stay on the host to preserve elisp integer-division and
/// remainder semantics; native arithmetic also skips the host's wrong-type
/// signaling — an accepted fast-path trade-off for numbers.)
fn try_native_op(
    h: &mut ElispHost,
    b: &mut ChunkBuilder,
    name: &str,
    args: &[Value],
) -> Result<bool, String> {
    let binop = |h: &mut ElispHost, b: &mut ChunkBuilder, op: Op| -> Result<(), String> {
        compile_form(h, b, &args[0])?;
        compile_form(h, b, &args[1])?;
        b.emit(op, 0);
        Ok(())
    };
    match name {
        "+" | "*" | "-" => {
            let (ident, op) = match name {
                "+" => (0, Op::Add),
                "*" => (1, Op::Mul),
                _ => (0, Op::Sub),
            };
            // Which shapes may use the native opcodes:
            //
            //   0 args      the identity constant, no operand to check.
            //   (- X)       `Op::Negate' type-checks X itself.
            //   2 args      both operands are evaluated before the op runs.
            //
            // Everything else goes to the n-ary builtin, which the VM calls with
            // all arguments already evaluated:
            //
            //   (+ X)       a lone operand emitted bare skips the type check
            //               altogether, so `(+ t)' quietly returned `t' instead
            //               of signalling `wrong-type-argument'.
            //   3+ args     a chain of binary ops interleaves evaluation with
            //               folding, so a type error in argument N aborts before
            //               argument N+1 is ever evaluated. Emacs evaluates
            //               *every* argument first and folds afterwards, so
            //               `(* 1 t (setq n 9))' must still leave `n' at 9.
            let native = matches!((name, args.len()), (_, 0) | (_, 2) | ("-", 1));
            if !native {
                return Ok(false);
            }
            if args.is_empty() {
                b.emit(Op::LoadInt(ident), 0);
            } else if name == "-" && args.len() == 1 {
                compile_form(h, b, &args[0])?;
                b.emit(Op::Negate, 0);
            } else {
                compile_form(h, b, &args[0])?;
                for a in &args[1..] {
                    compile_form(h, b, a)?;
                    b.emit(op.clone(), 0);
                }
            }
        }
        // Lower to native Add/Sub with a constant 1 (not Inc/Dec): Add/Sub are
        // float-contagious like elisp `+`/`-`, so (1+ 1.0) => 2.0, whereas the
        // integer Inc/Dec opcodes would truncate the float.
        "1+" if args.len() == 1 => {
            compile_form(h, b, &args[0])?;
            b.emit(Op::LoadInt(1), 0);
            b.emit(Op::Add, 0);
        }
        "1-" if args.len() == 1 => {
            compile_form(h, b, &args[0])?;
            b.emit(Op::LoadInt(1), 0);
            b.emit(Op::Sub, 0);
        }
        // The comparisons. `native_cmp_op` is the ONE definition of which names
        // these are, shared with `lowers_to_native_bool` so the two cannot drift
        // — saying "this pushes a Bool" when the lowering did not would drop a
        // conversion that IS needed.
        _ if native_cmp_op(name).is_some() && args.len() == NATIVE_CMP_ARITY => {
            binop(h, b, native_cmp_op(name).expect("checked"))?
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// Arity at which a comparison lowers natively; both operands are evaluated
/// before the op runs, so the type check the host would do is not skipped.
const NATIVE_CMP_ARITY: usize = 2;

/// The fusevm comparison op `name` lowers to, if any.
///
/// These are the only ops elisprs emits that push a `Value::Bool` rather than
/// an elisp value, which is what makes [`lowers_to_native_bool`] answerable.
fn native_cmp_op(name: &str) -> Option<Op> {
    Some(match name {
        "<" => Op::NumLt,
        ">" => Op::NumGt,
        "<=" => Op::NumLe,
        ">=" => Op::NumGe,
        "=" => Op::NumEq,
        _ => return None,
    })
}

/// Whether `form` lowers to one of those comparisons — i.e. whether compiling it
/// leaves a `Value::Bool` on the stack rather than an arbitrary elisp value.
///
/// Mirrors the three conditions the lowering itself applies, in
/// `compile_call` and `try_native_op`: the operator resolves to a primitive
/// (a user `defun` shadowing `<` must NOT take this path), the name is one
/// `native_cmp_op` knows, and the arity is the native one.
fn lowers_to_native_bool(h: &mut ElispHost, form: &Value) -> bool {
    let Some(elems) = h.list_vec(form) else {
        return false;
    };
    if elems.len() != NATIVE_CMP_ARITY + 1 {
        return false;
    }
    let Some(name) = h.sym_name(&elems[0]) else {
        return false;
    };
    native_cmp_op(&name).is_some() && h.is_primitive_fn(&name)
}

/// Compile CONDITION so that a fusevm boolean is left on the stack.
///
/// `TRUTHY` maps an arbitrary elisp value to `Bool(non-nil)`. When the
/// condition's own lowering already produced a `Value::Bool` — exactly the
/// native comparisons — that conversion is the identity, and emitting it costs
/// a host round-trip on every evaluation of the condition, which for a `while`
/// test is every iteration.
///
/// It also cost the JIT. fusevm requires a boolean to be consumed by the very
/// next op (`bool_is_consumed_in_place`, jit.rs): with `TRUTHY` sitting between
/// the comparison and the branch, the comparison was refused, and with it the
/// whole loop body — every elisprs loop reported `trace-eligible=false`. Eliding
/// the redundant op is what makes the body eligible.
fn compile_condition(h: &mut ElispHost, b: &mut ChunkBuilder, cond: &Value) -> Result<(), String> {
    let already_bool = lowers_to_native_bool(h, cond);
    compile_form(h, b, cond)?;
    if !already_bool {
        b.emit(Op::Extended(ops::TRUTHY, 0), 0);
    }
    Ok(())
}

fn is_unsupported_special(kw: &str) -> bool {
    matches!(
        kw,
        "save-excursion" | "save-current-buffer" | "save-restriction"
    )
}

// ── nonlocal-exit lowering: rewrite to intrinsic calls with lambda thunks ──

fn lambda_of(h: &mut ElispHost, body: &[Value]) -> Value {
    let mut items = vec![h.intern("lambda"), Value::Undef]; // (lambda () body...)
    items.extend_from_slice(body);
    h.list_from(items)
}
fn call_of(h: &mut ElispHost, name: &str, args: Vec<Value>) -> Value {
    let mut items = vec![h.intern(name)];
    items.extend(args);
    h.list_from(items)
}
fn quote_of(h: &mut ElispHost, v: Value) -> Value {
    let q = h.intern("quote");
    h.list_from(vec![q, v])
}

fn compile_catch(h: &mut ElispHost, b: &mut ChunkBuilder, elems: &[Value]) -> Result<(), String> {
    let tag = elems.get(1).cloned().unwrap_or(Value::Undef);
    let thunk = lambda_of(h, elems.get(2..).unwrap_or(&[]));
    let form = call_of(h, "--catch--", vec![tag, thunk]);
    compile_form(h, b, &form)
}

fn compile_unwind(h: &mut ElispHost, b: &mut ChunkBuilder, elems: &[Value]) -> Result<(), String> {
    let body_form = elems.get(1).cloned().unwrap_or(Value::Undef);
    let body = lambda_of(h, &[body_form]);
    let cleanup = lambda_of(h, elems.get(2..).unwrap_or(&[]));
    let form = call_of(h, "--unwind--", vec![body, cleanup]);
    compile_form(h, b, &form)
}

fn compile_condition_case(
    h: &mut ElispHost,
    b: &mut ChunkBuilder,
    elems: &[Value],
) -> Result<(), String> {
    let var = elems.get(1).cloned().unwrap_or(Value::Undef);
    let body_form = elems.get(2).cloned().unwrap_or(Value::Undef);
    let body = lambda_of(h, &[body_form]);
    let mut pairs = Vec::new();
    for hc in elems.get(3..).unwrap_or(&[]) {
        let parts = h.list_vec(hc).ok_or("condition-case: malformed handler")?;
        let cond = quote_of(h, parts.first().cloned().unwrap_or(Value::Undef));
        let hthunk = lambda_of(h, parts.get(1..).unwrap_or(&[]));
        pairs.push(call_of(h, "list", vec![cond, hthunk]));
    }
    let handlers_form = call_of(h, "list", pairs);
    let qvar = quote_of(h, var);
    let form = call_of(h, "--condition-case--", vec![qvar, body, handlers_form]);
    compile_form(h, b, &form)
}

fn compile_body_chunk(h: &mut ElispHost, forms: &[Value]) -> Result<Chunk, String> {
    let mut bb = ChunkBuilder::new();
    compile_progn(h, &mut bb, forms)?;
    Ok(bb.build())
}

/// The body forms a closure *prints*, with Emacs's normalization of the empty
/// body: `(lambda ())` prints as `#[nil (nil) (t)]`, never `#[nil () (t)]`, and
/// the same holds for `defun` and `defmacro`. Only the printed source is
/// affected — an empty compiled body already evaluates to nil.
fn printable_body(forms: &[Value]) -> Vec<Value> {
    if forms.is_empty() {
        vec![Value::Undef]
    } else {
        forms.to_vec()
    }
}

/// The as-written body the `eval` walk recorded for this `(lambda ...)` form,
/// if it came from there (see `ElispHost::eval_lambda_raw`).
fn eval_lambda_raw(h: &mut ElispHost, form: &Value) -> Option<Vec<Value>> {
    match form {
        Value::Obj(id) => h.eval_lambda_raw.remove(id),
        _ => None,
    }
}

/// eval.c `Ffunction`: a lambda body that starts with `(:documentation FORM)`
/// has FORM evaluated when the closure is made, and its value is the
/// docstring. Answers FORM and the body forms after it.
fn documentation_form(h: &mut ElispHost, body: &[Value]) -> Option<(Value, Vec<Value>)> {
    let first = h.list_vec(body.first()?)?;
    (first.len() >= 2 && h.sym_name(&first[0]).as_deref() == Some(":documentation"))
        .then(|| (first[1].clone(), body[1..].to_vec()))
}

fn compile_lambda(
    h: &mut ElispHost,
    b: &mut ChunkBuilder,
    elems: &[Value],
    is_macro: bool,
    raw_body: Option<Vec<Value>>,
) -> Result<(), String> {
    if let Some((doc_form, rest)) = documentation_form(h, elems.get(2..).unwrap_or(&[])) {
        let mut plain = vec![h.intern("lambda"), elems[1].clone()];
        plain.extend(rest);
        let closure = h.list_from(plain);
        let form = call_of(h, "--closure-doc--", vec![doc_form, closure]);
        return compile_form(h, b, &form);
    }
    let arglist = elems.get(1).cloned().unwrap_or(Value::Undef);
    let params = h.parse_params(&arglist)?;
    let body = compile_body_chunk(h, elems.get(2..).unwrap_or(&[]))?;
    // Keep the source: Emacs's interpreted closure prints as `#[ARGLIST BODY ENV]`,
    // and the compiled `Chunk` cannot be turned back into forms.
    let src = Rc::new(crate::host::ClosureSrc {
        arglist: arglist.clone(),
        body: printable_body(elems.get(2..).unwrap_or(&[])),
        raw_body: raw_body.map(|r| printable_body(&r)),
    });
    let template = h.alloc(Obj::Closure {
        params: Rc::new(params),
        body: Rc::new(body),
        is_macro,
        env: None,
        // A template carries no mode; `instantiate_closure` stamps the mode
        // in force where the `lambda` is evaluated.
        dynamic: false,
        src,
    });
    load_const(b, template);
    // Capture the current lexical environment into a fresh closure at runtime.
    b.emit(Op::Extended(ops::MAKE_CLOSURE, 0), 0);
    Ok(())
}

fn compile_defun(
    h: &mut ElispHost,
    b: &mut ChunkBuilder,
    elems: &[Value],
    is_macro: bool,
    raw_body: Option<Vec<Value>>,
) -> Result<(), String> {
    let name = elems.get(1).cloned().ok_or("defun: missing name")?;
    if !matches!(h.obj(&name), Some(Obj::Symbol(_))) {
        return Err("defun: name must be a symbol".to_string());
    }
    if !is_macro {
        if let Some(rest) = elems.get(3..) {
            if documentation_form(h, rest).is_some() {
                let mut lam = vec![h.intern("lambda"), elems[2].clone()];
                lam.extend_from_slice(rest);
                let lam = h.list_from(lam);
                let qname = quote_of(h, name);
                let form = call_of(h, "defalias", vec![qname, lam]);
                return compile_form(h, b, &form);
            }
        }
    }
    let arglist = elems.get(2).cloned().unwrap_or(Value::Undef);
    let params = h.parse_params(&arglist)?;
    let body = compile_body_chunk(h, elems.get(3..).unwrap_or(&[]))?;
    // A macro made by the `eval` walk captures nothing, so `Ffunction` keeps
    // its body as written; a function settles its source when MAKE_CLOSURE
    // instantiates it (`host::eval_closure_source`).
    let raw_body = raw_body.map(|r| printable_body(&r));
    let (shown, raw_body) = match (is_macro, raw_body) {
        (true, Some(raw)) => (raw, None),
        (_, raw) => (printable_body(elems.get(3..).unwrap_or(&[])), raw),
    };
    let src = Rc::new(crate::host::ClosureSrc {
        arglist: arglist.clone(),
        body: shown,
        raw_body,
    });
    let template = h.alloc(Obj::Closure {
        params: Rc::new(params),
        body: Rc::new(body),
        is_macro,
        env: None,
        // A template carries no mode; `instantiate_closure` stamps the mode
        // in force where the `lambda` is evaluated.
        dynamic: false,
        src,
    });
    load_const(b, name); // symbol
    load_const(b, template); // definition template
    if !is_macro {
        // A defun captures its defining lexical env; a macro does not.
        b.emit(Op::Extended(ops::MAKE_CLOSURE, 0), 0);
    }
    b.emit(Op::Extended(ops::FSET, 0), 0); // sets function cell, leaves the symbol
    Ok(())
}

/// `defvar` and `defconst` differ in exactly one way, and it is not the
/// declaration: both mark the variable special, but `defvar`'s initializer runs
/// only when the variable is still void, while `defconst` always assigns. A
/// user's `(setq foo 5)` therefore survives a later `(defvar foo 9)` — which is
/// what makes it safe to `setq` a library's variable before loading it — and
/// does not survive `(defconst foo 9)`.
fn compile_defvar(
    h: &mut ElispHost,
    b: &mut ChunkBuilder,
    elems: &[Value],
    constant: bool,
) -> Result<(), String> {
    let name = elems.get(1).cloned().ok_or("defvar: missing name")?;
    // A value-less `(defvar SYM)` in user code declares SYM dynamic only for
    // the rest of its scope, decided when it runs. The prelude stands for
    // Emacs's byte-compiled preloaded files, where it is a compile-time
    // declaration, so there it keeps marking the symbol special.
    if !constant && elems.len() == 2 && !crate::host::prelude_compiling() {
        let declare = h.intern("--defvar-declare--");
        let quote = h.intern("quote");
        let qname = h.list_from(vec![quote, name]);
        let form = h.list_from(vec![declare, qname]);
        return compile_form(h, b, &form);
    }
    // defvar/defconst declare a dynamically-scoped (special) variable.
    h.set_special(&name);
    // eval.c `internal--define-uninitialized-variable`: a docstring goes on
    // the symbol's `variable-documentation` property, unevaluated.
    if let Some(doc) = elems
        .get(3)
        .filter(|d| !matches!(d, Value::Undef | Value::Bool(false)))
    {
        let put = h.intern("put");
        let quote = h.intern("quote");
        let prop = h.intern("variable-documentation");
        let qname = h.list_from(vec![quote.clone(), name.clone()]);
        let qprop = h.list_from(vec![quote.clone(), prop]);
        let qdoc = h.list_from(vec![quote, doc.clone()]);
        let form = h.list_from(vec![put, qname, qprop, qdoc]);
        compile_form(h, b, &form)?;
        b.emit(Op::Pop, 0);
    }
    if let Some(init) = elems.get(2) {
        load_const(b, name.clone());
        compile_form(h, b, init)?;
        let op = if constant {
            ops::SETVAR
        } else {
            ops::DEFVAR_INIT
        };
        b.emit(Op::Extended(op, 0), 0);
        b.emit(Op::Pop, 0);
    }
    load_const(b, name);
    Ok(())
}

/// The `(signal SYMBOL 'DATA)` form `Flet` raises for a malformed binding
/// BD, or None when BD is a symbol or a well-formed `(VAR [VALUE])`.
fn malformed_binding_signal(h: &mut ElispHost, bd: &Value) -> Option<Value> {
    if matches!(h.obj(bd), Some(Obj::Symbol(_))) || h.constant_symbol_name(bd).is_some() {
        return None;
    }
    let (error, data) = match h.obj(bd) {
        Some(Obj::Cons(_, rest)) => {
            let rest = rest.clone();
            match h.obj(&rest) {
                Some(Obj::Cons(_, more)) if host::el_nil(more) => return None,
                Some(Obj::Cons(..)) => {
                    let msg = h.new_string("`let' bindings can have only one value-form");
                    // `signal_error`: a proper-list ARG is spliced, any other nested.
                    let tail = match h.list_vec(bd) {
                        Some(items) => h.list_from(items),
                        None => h.list_from(vec![bd.clone()]),
                    };
                    ("error", h.cons(msg, tail))
                }
                _ if host::el_nil(&rest) => return None,
                _ => {
                    let p = h.intern("listp");
                    ("wrong-type-argument", h.list_from(vec![p, rest]))
                }
            }
        }
        _ => {
            let p = h.intern("listp");
            ("wrong-type-argument", h.list_from(vec![p, bd.clone()]))
        }
    };
    let signal = h.intern("signal");
    let quote = h.intern("quote");
    let error = h.intern(error);
    let quoted_error = h.list_from(vec![quote.clone(), error]);
    let quoted_data = h.list_from(vec![quote, data]);
    Some(h.list_from(vec![signal, quoted_error, quoted_data]))
}

fn parse_binding(h: &mut ElispHost, bd: &Value) -> Result<(Value, Value), String> {
    // A constant in binding position is accepted here and rejected by the
    // runtime binder. Emacs evaluates every init before it attempts the first
    // write — `(let ((a (setq x 1)) (nil 2)) …)` sets x and *then* signals
    // `setting-constant` — and rejecting at compile time would additionally put
    // the error outside any enclosing `condition-case`, which catches it.
    if h.constant_symbol_name(bd).is_some() {
        return Ok((bd.clone(), Value::Undef));
    }
    if matches!(h.obj(bd), Some(Obj::Symbol(_))) {
        return Ok((bd.clone(), Value::Undef));
    }
    // eval.c `Flet`/`FletX` read a binding as `Fcdr (Fcdr (elt))` before
    // evaluating its value form, so a malformed one signals at runtime, in
    // binding order, after the earlier inits have run: a non-list where a cdr
    // is taken is `(wrong-type-argument listp X)`, and a second value form is
    // `signal_error ("`let' bindings can have only one value-form", elt)`. The
    // binding's init is compiled as that signal.
    if let Some(signal) = malformed_binding_signal(h, bd) {
        return Ok((Value::Undef, signal));
    }
    let parts = h.list_vec(bd).ok_or("let: malformed binding")?;
    let sym = parts.first().cloned().ok_or("let: empty binding")?;
    if !matches!(h.obj(&sym), Some(Obj::Symbol(_))) && h.constant_symbol_name(&sym).is_none() {
        return Err("let: binding name must be a symbol".to_string());
    }
    Ok((sym, parts.get(1).cloned().unwrap_or(Value::Undef)))
}

fn compile_let(
    h: &mut ElispHost,
    b: &mut ChunkBuilder,
    elems: &[Value],
    sequential: bool,
) -> Result<(), String> {
    let bindings = h
        .list_vec(elems.first().unwrap_or(&Value::Undef))
        .unwrap_or_default();
    let parsed: Vec<(Value, Value)> = bindings
        .iter()
        .map(|bd| parse_binding(h, bd))
        .collect::<Result<_, _>>()?;
    let n = parsed.len();
    if sequential {
        // let*: open one scope, then bind each var before the next init is evaluated
        b.emit(Op::Extended(ops::SCOPE_OPEN, 0), 0);
        for (sym, init) in &parsed {
            compile_form(h, b, init)?;
            load_const(b, sym.clone());
            b.emit(Op::Extended(ops::SPECBIND, 0), 0);
        }
    } else {
        // let: evaluate all inits in the outer scope, then bind together
        for (sym, init) in &parsed {
            compile_form(h, b, init)?;
            load_const(b, sym.clone());
        }
        b.emit(Op::ExtendedWide(ops::LETBIND, n), 0);
    }
    compile_progn(h, b, elems.get(1..).unwrap_or(&[]))?;
    b.emit(Op::ExtendedWide(ops::UNBIND, n), 0);
    Ok(())
}

fn compile_progn(h: &mut ElispHost, b: &mut ChunkBuilder, forms: &[Value]) -> Result<(), String> {
    if forms.is_empty() {
        b.emit(Op::LoadUndef, 0);
        return Ok(());
    }
    for (i, f) in forms.iter().enumerate() {
        // Statement marker so breakpoints/stepping fire inside function bodies,
        // `progn`, `let` bodies, etc. — not just at top-level forms.
        emit_line_marker(h, b, f);
        compile_form(h, b, f)?;
        if i + 1 < forms.len() {
            b.emit(Op::Pop, 0);
        }
    }
    Ok(())
}

fn compile_prog1(h: &mut ElispHost, b: &mut ChunkBuilder, forms: &[Value]) -> Result<(), String> {
    if forms.is_empty() {
        b.emit(Op::LoadUndef, 0);
        return Ok(());
    }
    compile_form(h, b, &forms[0])?; // value kept
    for f in &forms[1..] {
        compile_form(h, b, f)?;
        b.emit(Op::Pop, 0);
    }
    Ok(())
}

fn compile_if(h: &mut ElispHost, b: &mut ChunkBuilder, parts: &[Value]) -> Result<(), String> {
    let cond = parts.first().cloned().unwrap_or(Value::Undef);
    let then = parts.get(1).cloned().unwrap_or(Value::Undef);
    compile_condition(h, b, &cond)?;
    let jf = b.emit(Op::JumpIfFalse(0), 0);
    compile_form(h, b, &then)?;
    let jend = b.emit(Op::Jump(0), 0);
    let else_pos = b.current_pos();
    b.patch_jump(jf, else_pos);
    compile_progn(h, b, parts.get(2..).unwrap_or(&[]))?;
    let end_pos = b.current_pos();
    b.patch_jump(jend, end_pos);
    Ok(())
}

fn compile_when(
    h: &mut ElispHost,
    b: &mut ChunkBuilder,
    parts: &[Value],
    polarity: bool,
) -> Result<(), String> {
    let cond = parts.first().cloned().unwrap_or(Value::Undef);
    compile_condition(h, b, &cond)?;
    let jmp = if polarity {
        b.emit(Op::JumpIfFalse(0), 0)
    } else {
        b.emit(Op::JumpIfTrue(0), 0)
    };
    compile_progn(h, b, parts.get(1..).unwrap_or(&[]))?;
    let jend = b.emit(Op::Jump(0), 0);
    let skip_pos = b.current_pos();
    b.patch_jump(jmp, skip_pos);
    b.emit(Op::LoadUndef, 0);
    let end_pos = b.current_pos();
    b.patch_jump(jend, end_pos);
    Ok(())
}

fn compile_andor(
    h: &mut ElispHost,
    b: &mut ChunkBuilder,
    forms: &[Value],
    is_and: bool,
) -> Result<(), String> {
    if forms.is_empty() {
        b.emit(if is_and { Op::LoadTrue } else { Op::LoadUndef }, 0);
        return Ok(());
    }
    let mut end_jumps = Vec::new();
    for (i, f) in forms.iter().enumerate() {
        compile_form(h, b, f)?;
        if i + 1 < forms.len() {
            b.emit(Op::Dup, 0);
            b.emit(Op::Extended(ops::TRUTHY, 0), 0);
            let j = if is_and {
                b.emit(Op::JumpIfFalse(0), 0)
            } else {
                b.emit(Op::JumpIfTrue(0), 0)
            };
            end_jumps.push(j);
            b.emit(Op::Pop, 0);
        }
    }
    let end_pos = b.current_pos();
    for j in end_jumps {
        b.patch_jump(j, end_pos);
    }
    Ok(())
}

fn compile_while(h: &mut ElispHost, b: &mut ChunkBuilder, parts: &[Value]) -> Result<(), String> {
    let start = b.current_pos();
    compile_condition(h, b, parts.first().unwrap_or(&Value::Undef))?;
    let jexit = b.emit(Op::JumpIfFalse(0), 0);
    compile_progn(h, b, parts.get(1..).unwrap_or(&[]))?;
    b.emit(Op::Pop, 0); // discard each iteration's body value
    b.emit(Op::Jump(start), 0);
    let exit = b.current_pos();
    b.patch_jump(jexit, exit);
    b.emit(Op::LoadUndef, 0); // while returns nil
    Ok(())
}

fn compile_cond(h: &mut ElispHost, b: &mut ChunkBuilder, clauses: &[Value]) -> Result<(), String> {
    let mut end_jumps = Vec::new();
    for clause in clauses {
        let parts = h.list_vec(clause).ok_or("cond: malformed clause")?;
        if parts.is_empty() {
            continue;
        }
        compile_form(h, b, &parts[0])?; // test value on stack
        if parts.len() == 1 {
            // no body: value is the test value if non-nil
            b.emit(Op::Dup, 0);
            b.emit(Op::Extended(ops::TRUTHY, 0), 0);
            let jnext = b.emit(Op::JumpIfFalse(0), 0);
            let jend = b.emit(Op::Jump(0), 0); // truthy: keep test value
            end_jumps.push(jend);
            let next = b.current_pos();
            b.patch_jump(jnext, next);
            b.emit(Op::Pop, 0); // falsy: drop test value, continue
        } else {
            // The test value is consumed, so the same elision applies; the
            // one-body form above must keep its `Dup`ped value and cannot.
            if !lowers_to_native_bool(h, &parts[0]) {
                b.emit(Op::Extended(ops::TRUTHY, 0), 0);
            }
            let jnext = b.emit(Op::JumpIfFalse(0), 0);
            compile_progn(h, b, &parts[1..])?;
            let jend = b.emit(Op::Jump(0), 0);
            end_jumps.push(jend);
            let next = b.current_pos();
            b.patch_jump(jnext, next);
        }
    }
    b.emit(Op::LoadUndef, 0); // no clause matched
    let end = b.current_pos();
    for j in end_jumps {
        b.patch_jump(j, end);
    }
    Ok(())
}

fn compile_setq(h: &mut ElispHost, b: &mut ChunkBuilder, parts: &[Value]) -> Result<(), String> {
    if parts.is_empty() {
        b.emit(Op::LoadUndef, 0);
        return Ok(());
    }
    let mut i = 0;
    while i + 1 < parts.len() {
        // eval.c `Fsetq` evaluates the value first and leaves the target to
        // `Fset`, so `(setq nil 1)` is `setting-constant` and `(setq 1 2)` is
        // `(wrong-type-argument symbolp 1)` -- both at run time.
        let sym = parts[i].clone();
        load_const(b, sym);
        compile_form(h, b, &parts[i + 1])?;
        b.emit(Op::Extended(ops::SETVAR, 0), 0);
        i += 2;
        if i + 1 < parts.len() {
            b.emit(Op::Pop, 0);
        }
    }
    Ok(())
}

fn load_const(b: &mut ChunkBuilder, v: Value) {
    let c = b.add_constant(v);
    b.emit(Op::LoadConst(c), 0);
}
